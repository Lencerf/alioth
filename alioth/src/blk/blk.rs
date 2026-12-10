// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#[path = "qcow2/qcow2.rs"]
pub mod qcow2;

use std::alloc::{self, Layout};
use std::fmt::{self, Debug};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, IoSlice, IoSliceMut};
#[cfg(target_os = "linux")]
use std::mem;
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::slice;

#[cfg(target_os = "macos")]
use libc::F_NOCACHE;
#[cfg(target_os = "linux")]
use libc::{AT_EMPTY_PATH, O_DIRECT, STATX_DIOALIGN, statx as Statx};
use libc::{iovec, off_t};
use serde::Deserialize;
use serde_aco::Help;
use snafu::{ResultExt, Snafu};

use crate::blk::qcow2::{
    QCOW2_MAX_CLUSTER_BITS, QCOW2_MAX_REFCOUNT_ORDER, QCOW2_MIN_CLUSTER_BITS, Qcow2Compression,
    Qcow2IncompatibleFeatures,
};
use crate::errors::{DebugTrace, trace_error};

pub const SECTOR_SIZE: usize = 1 << 9;

/// Minimum alignment for page-aligned internal block buffers (`O_DIRECT`-ready).
pub(crate) const DIRECT_ALIGN: usize = 4096;

/// Heap buffer aligned to at least [`DIRECT_ALIGN`] bytes.
pub(crate) struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
    layout: Layout,
}

// SAFETY: `AlignedBuf` uniquely owns its heap allocation, like `Box<[u8]>`.
unsafe impl Send for AlignedBuf {}
// SAFETY: Shared references only allow immutable slice reads, like `Box<[u8]>`.
unsafe impl Sync for AlignedBuf {}

impl Default for AlignedBuf {
    fn default() -> Self {
        Self::new_zeroed(0)
    }
}

impl Debug for AlignedBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlignedBuf")
            .field("len", &self.len)
            .field("align", &self.layout.align())
            .finish()
    }
}

impl AlignedBuf {
    pub(crate) fn new_zeroed(len: usize) -> Self {
        Self::new_zeroed_aligned(len, DIRECT_ALIGN)
    }

    pub(crate) fn new_zeroed_aligned(len: usize, align: usize) -> Self {
        let align = align.max(DIRECT_ALIGN);
        debug_assert!(align.is_power_of_two());
        if len == 0 {
            return Self {
                ptr: NonNull::dangling(),
                len: 0,
                layout: Layout::from_size_align(0, align).unwrap(),
            };
        }
        let alloc_len = len.next_multiple_of(align);
        let layout = Layout::from_size_align(alloc_len, align).unwrap();
        // SAFETY: `layout.size() > 0` and `align` is a non-zero power of two.
        let ptr = unsafe { alloc::alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(ptr) else {
            alloc::handle_alloc_error(layout);
        };
        Self { ptr, len, layout }
    }
}

impl Deref for AlignedBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: `self.ptr` points to `self.len` initialized bytes owned by `self`.
            unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
        }
    }
}

impl DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        if self.len == 0 {
            &mut []
        } else {
            // SAFETY: `self.ptr` points to `self.len` initialized bytes uniquely owned by `self`.
            unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
        }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if self.layout.size() > 0 {
            // SAFETY: `self.ptr` was allocated with `self.layout` via `alloc_zeroed`.
            unsafe { alloc::dealloc(self.ptr.as_ptr(), self.layout) };
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Help)]
pub enum ImageFormat {
    /// Raw disk image.
    #[default]
    #[serde(alias = "raw")]
    Raw,
    /// QEMU Copy-On-Write v2/v3 disk image.
    #[serde(alias = "qcow2")]
    Qcow2,
}

#[trace_error]
#[derive(Snafu, DebugTrace)]
#[snafu(module, visibility(pub), context(suffix(false)))]
pub enum Error {
    #[snafu(display("Cannot access file {path:?}"))]
    AccessFile { path: Box<Path>, error: io::Error },
    #[snafu(display("Failed to lock file {path:?}"))]
    LockFile {
        path: Box<Path>,
        error: TryLockError,
    },
    #[snafu(display("Error from OS"), context(false))]
    System { error: io::Error },
    #[snafu(display("Invalid qcow2 magic number: expected {magic:x?}, found {found:x?}"))]
    InvalidMagic { magic: [u8; 4], found: [u8; 4] },
    #[snafu(display("Unsupported qcow2 version {version}"))]
    UnsupportedVersion { version: u32 },
    #[snafu(display(
        "Cluster bits {bits} not in [{QCOW2_MIN_CLUSTER_BITS}, {QCOW2_MAX_CLUSTER_BITS}]"
    ))]
    InvalidClusterBits { bits: u32 },
    #[snafu(display("Invalid qcow2 header length {length}"))]
    InvalidHeaderLength { length: u32 },
    #[snafu(display("Unsupported qcow2 encryption method {method}"))]
    UnsupportedEncryption { method: u32 },
    #[snafu(display("Unsupported qcow2 incompatible features: {features:?}"))]
    UnsupportedFeatures { features: Qcow2IncompatibleFeatures },
    #[snafu(display("Unsupported qcow2 compression type: {compression:?}"))]
    UnsupportedCompression { compression: Qcow2Compression },
    #[snafu(display("Invalid qcow2 refcount order {order}, max is {QCOW2_MAX_REFCOUNT_ORDER}"))]
    InvalidRefcountOrder { order: u32 },
    #[snafu(display("Writable qcow2 images with internal snapshots are not supported"))]
    SnapshotsNotSupported,
    #[snafu(display("Unsupported qcow2 backing file format {format:?}"))]
    UnsupportedBackingFormat { format: String },
    #[snafu(display("Backing file chain exceeds maximum depth {depth}"))]
    BackingDepthExceeded { depth: usize },
    #[snafu(display("Corrupt qcow2 image: {reason}"))]
    CorruptImage { reason: &'static str },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An open [`File`] holding an advisory flock that is explicitly released on
/// drop (avoiding transient lock retention across concurrent `fork`/`exec`).
#[derive(Debug)]
pub(crate) struct LockedFile {
    file: File,
    /// Required byte alignment for direct I/O (`1` when buffered or unrestricted).
    dio_align: usize,
}

impl LockedFile {
    pub(crate) fn dio_align(&self) -> usize {
        self.dio_align
    }
}

impl Deref for LockedFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(target_os = "linux")]
fn query_dio_align(file: &File) -> usize {
    // SAFETY: zeroed `statx` is valid; `c""` with `AT_EMPTY_PATH` queries `file`.
    let mut stx: Statx = unsafe { mem::zeroed() };
    let ret = unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            AT_EMPTY_PATH,
            STATX_DIOALIGN,
            &mut stx,
        )
    };
    if ret == 0 && (stx.stx_mask & STATX_DIOALIGN) != 0 {
        let align = stx.stx_dio_mem_align.max(stx.stx_dio_offset_align) as usize;
        if align > 0 && align.is_power_of_two() {
            return align.max(SECTOR_SIZE);
        }
    }
    DIRECT_ALIGN
}

#[cfg(target_os = "linux")]
fn open_file(path: &Path, readonly: bool, direct: bool) -> io::Result<(File, usize)> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(!readonly);
    if direct {
        opts.custom_flags(O_DIRECT);
    }
    let file = opts.open(path)?;
    let dio_align = if direct { query_dio_align(&file) } else { 1 };
    Ok((file, dio_align))
}

#[cfg(target_os = "macos")]
fn open_file(path: &Path, readonly: bool, direct: bool) -> io::Result<(File, usize)> {
    let file = OpenOptions::new().read(true).write(!readonly).open(path)?;
    if direct {
        // SAFETY: `file` is a valid open descriptor and `F_NOCACHE` takes an integer flag.
        let ret = unsafe { libc::fcntl(file.as_raw_fd(), F_NOCACHE, 1) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((file, 1))
}

pub(crate) fn open_locked(path: &Path, readonly: bool, direct: bool) -> Result<LockedFile> {
    let (file, dio_align) =
        open_file(path, readonly, direct).context(error::AccessFile { path })?;
    let ctx_lock = error::LockFile { path };
    if readonly {
        file.try_lock_shared().context(ctx_lock)?;
    } else {
        file.try_lock().context(ctx_lock)?;
    }
    Ok(LockedFile { file, dio_align })
}

pub(crate) fn is_aligned_slice(offset: u64, ptr: *const u8, len: usize, align: usize) -> bool {
    if align <= 1 {
        return true;
    }
    let mask = align - 1;
    (offset & mask as u64) == 0 && (ptr as usize & mask) == 0 && (len & mask) == 0
}

fn is_aligned_cursor_ref(
    offset: u64,
    bufs: &[IoSlice<'_>],
    mut cursor: BufCursor,
    mut len: usize,
    align: usize,
) -> bool {
    if align <= 1 {
        return true;
    }
    let mask = align - 1;
    if (offset & mask as u64) != 0 || (len & mask) != 0 {
        return false;
    }
    while len > 0 && cursor.idx < bufs.len() {
        let slice = &bufs[cursor.idx][cursor.off..];
        let take = len.min(slice.len());
        if take > 0 && ((slice.as_ptr() as usize & mask) != 0 || (take & mask) != 0) {
            return false;
        }
        len -= take;
        cursor.idx += 1;
        cursor.off = 0;
    }
    true
}

fn is_aligned_cursor_mut(
    offset: u64,
    bufs: &[IoSliceMut<'_>],
    mut cursor: BufCursor,
    mut len: usize,
    align: usize,
) -> bool {
    if align <= 1 {
        return true;
    }
    let mask = align - 1;
    if (offset & mask as u64) != 0 || (len & mask) != 0 {
        return false;
    }
    while len > 0 && cursor.idx < bufs.len() {
        let slice = &bufs[cursor.idx][cursor.off..];
        let take = len.min(slice.len());
        if take > 0 && ((slice.as_ptr() as usize & mask) != 0 || (take & mask) != 0) {
            return false;
        }
        len -= take;
        cursor.idx += 1;
        cursor.off = 0;
    }
    true
}

/// Reads into an already `align`-aligned `buf` at `offset` until either
/// `buf.len()` bytes have been read or EOF is reached, returning the count read.
fn read_aligned_until_eof(
    file: &File,
    buf: &mut [u8],
    offset: u64,
    align: usize,
) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let Some(cur_offset) = offset.checked_add(filled as u64) else {
            return Err(ErrorKind::InvalidInput.into());
        };
        match file.read_at(&mut buf[filled..], cur_offset) {
            Ok(0) => return Ok(filled),
            Ok(n) => {
                filled += n;
                if filled < buf.len() && align > 1 && (n & (align - 1)) != 0 {
                    let end = offset
                        .checked_add(filled as u64)
                        .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
                    if end >= file.metadata()?.len() {
                        return Ok(filled);
                    }
                    // Rare interrupted unaligned short read before EOF: fall back to a
                    // fresh aligned bounce read for the tail.
                    let rest_len = buf.len() - filled;
                    let mask = align as u64 - 1;
                    let aligned_off = end & !mask;
                    let lead = (end - aligned_off) as usize;
                    let aligned_len = lead
                        .checked_add(rest_len)
                        .and_then(|v| v.checked_next_multiple_of(align))
                        .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
                    let mut tmp = AlignedBuf::new_zeroed_aligned(aligned_len, align);
                    let got = read_aligned_until_eof(file, &mut tmp, aligned_off, align)?;
                    let avail = got.saturating_sub(lead).min(rest_len);
                    buf[filled..filled + avail].copy_from_slice(&tmp[lead..lead + avail]);
                    return Ok(filled + avail);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Reads up to `buf.len()` bytes from `file` at `offset` (bouncing through an
/// aligned buffer when `file` uses `O_DIRECT` and the request is unaligned),
/// returning the number of bytes read before EOF.
pub(crate) fn read_at_locked_count(
    file: &LockedFile,
    buf: &mut [u8],
    offset: u64,
) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let align = file.dio_align();
    if is_aligned_slice(offset, buf.as_ptr(), buf.len(), align) {
        return read_aligned_until_eof(file, buf, offset, align);
    }
    let mask = align as u64 - 1;
    let aligned_off = offset & !mask;
    let lead = (offset - aligned_off) as usize;
    let aligned_len = lead
        .checked_add(buf.len())
        .and_then(|v| v.checked_next_multiple_of(align))
        .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
    let mut tmp = AlignedBuf::new_zeroed_aligned(aligned_len, align);
    let got = read_aligned_until_eof(file, &mut tmp, aligned_off, align)?;
    let avail = got.saturating_sub(lead).min(buf.len());
    buf[..avail].copy_from_slice(&tmp[lead..lead + avail]);
    Ok(avail)
}

/// Reads `buf.len()` bytes from `file` at `offset`, zero-filling any trailing
/// bytes past EOF. Handles `O_DIRECT` alignment transparently.
pub(crate) fn read_at_zero_eof_locked(
    file: &LockedFile,
    buf: &mut [u8],
    offset: u64,
) -> io::Result<()> {
    let got = read_at_locked_count(file, buf, offset)?;
    if got < buf.len() {
        buf[got..].fill(0);
    }
    Ok(())
}

/// Reads exactly `buf.len()` bytes from `file` at `offset`, returning
/// [`ErrorKind::UnexpectedEof`] if EOF is reached early. Handles `O_DIRECT`
/// alignment transparently.
pub(crate) fn read_exact_at_locked(
    file: &LockedFile,
    buf: &mut [u8],
    offset: u64,
) -> io::Result<()> {
    let got = read_at_locked_count(file, buf, offset)?;
    if got < buf.len() {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// Writes all of `buf` to `file` at `offset`, bouncing with read-modify-write
/// when `file` uses `O_DIRECT` and the request is unaligned.
pub(crate) fn write_all_at_locked(file: &LockedFile, buf: &[u8], offset: u64) -> io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let align = file.dio_align();
    if is_aligned_slice(offset, buf.as_ptr(), buf.len(), align) {
        return file.write_all_at(buf, offset);
    }
    let mask = align as u64 - 1;
    let aligned_off = offset & !mask;
    let lead = (offset - aligned_off) as usize;
    let aligned_len = lead
        .checked_add(buf.len())
        .and_then(|v| v.checked_next_multiple_of(align))
        .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
    let mut tmp = AlignedBuf::new_zeroed_aligned(aligned_len, align);
    if lead > 0 || lead + buf.len() < aligned_len {
        let got = read_aligned_until_eof(file, &mut tmp, aligned_off, align)?;
        if got < aligned_len {
            tmp[got..].fill(0);
        }
    }
    tmp[lead..lead + buf.len()].copy_from_slice(buf);
    file.write_all_at(&tmp, aligned_off)
}

/// Completes reading `buf.len()` bytes at `offset`, assuming `filled` bytes
/// have already been read into `buf[..filled]`, and zero-pads an unaligned
/// trailing sector past EOF.
///
/// The device capacity is the file size rounded up to whole 512-byte
/// sectors, so an in-bounds sector-aligned read covering an unaligned tail
/// legitimately extends up to `SECTOR_SIZE - 1` bytes past EOF. EOF with a
/// full sector or more unread, which includes EOF at the start of the
/// request, remains an [`ErrorKind::UnexpectedEof`] error.
pub(crate) fn read_exact_zero_tail(
    file: &File,
    buf: &mut [u8],
    offset: u64,
    mut filled: usize,
) -> io::Result<()> {
    while filled < buf.len() {
        let Some(cur_offset) = offset.checked_add(filled as u64) else {
            return Err(ErrorKind::InvalidInput.into());
        };
        match file.read_at(&mut buf[filled..], cur_offset) {
            Ok(0) => {
                if buf.len() - filled >= SECTOR_SIZE {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                buf[filled..].fill(0);
                return Ok(());
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Maximum number of `iovec` entries passed to a single `preadv`/`pwritev` call.
pub(crate) const MAX_IOV: usize = 256;

/// Tracks a byte position across a scatter-gather slice array (`IoSlice` / `IoSliceMut`).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct BufCursor {
    pub idx: usize,
    pub off: usize,
}

impl BufCursor {
    fn skip_empty_read(&mut self, bufs: &[IoSlice<'_>]) {
        while self.idx < bufs.len() && self.off >= bufs[self.idx].len() {
            self.idx += 1;
            self.off = 0;
        }
    }

    fn skip_empty_mut(&mut self, bufs: &[IoSliceMut<'_>]) {
        while self.idx < bufs.len() && self.off >= bufs[self.idx].len() {
            self.idx += 1;
            self.off = 0;
        }
    }

    pub(crate) fn advance_read(&mut self, bufs: &[IoSlice<'_>], mut n: usize) {
        while n > 0 && self.idx < bufs.len() {
            let rem = bufs[self.idx].len() - self.off;
            if n < rem {
                self.off += n;
                return;
            }
            n -= rem;
            self.idx += 1;
            self.off = 0;
        }
    }

    pub(crate) fn advance_mut(&mut self, bufs: &[IoSliceMut<'_>], mut n: usize) {
        while n > 0 && self.idx < bufs.len() {
            let rem = bufs[self.idx].len() - self.off;
            if n < rem {
                self.off += n;
                return;
            }
            n -= rem;
            self.idx += 1;
            self.off = 0;
        }
    }

    pub(crate) fn fill_zero(&mut self, bufs: &mut [IoSliceMut<'_>], mut len: usize) {
        while len > 0 && self.idx < bufs.len() {
            let slice = &mut bufs[self.idx][self.off..];
            let take = len.min(slice.len());
            slice[..take].fill(0);
            len -= take;
            if take == slice.len() {
                self.idx += 1;
                self.off = 0;
            } else {
                self.off += take;
            }
        }
    }

    pub(crate) fn copy_from_slice(&mut self, bufs: &mut [IoSliceMut<'_>], mut src: &[u8]) {
        while !src.is_empty() && self.idx < bufs.len() {
            let slice = &mut bufs[self.idx][self.off..];
            let take = src.len().min(slice.len());
            slice[..take].copy_from_slice(&src[..take]);
            src = &src[take..];
            if take == slice.len() {
                self.idx += 1;
                self.off = 0;
            } else {
                self.off += take;
            }
        }
    }

    pub(crate) fn copy_to_slice(&mut self, bufs: &[IoSlice<'_>], mut dst: &mut [u8]) {
        while !dst.is_empty() && self.idx < bufs.len() {
            let slice = &bufs[self.idx][self.off..];
            let take = dst.len().min(slice.len());
            dst[..take].copy_from_slice(&slice[..take]);
            dst = &mut dst[take..];
            if take == slice.len() {
                self.idx += 1;
                self.off = 0;
            } else {
                self.off += take;
            }
        }
    }
}

fn collect_iovecs_mut(
    bufs: &mut [IoSliceMut<'_>],
    cursor: BufCursor,
    max_len: usize,
    iovs: &mut [MaybeUninit<iovec>; MAX_IOV],
) -> (usize, usize) {
    let mut count = 0;
    let mut collected = 0;
    let mut idx = cursor.idx;
    let mut off = cursor.off;
    while collected < max_len && idx < bufs.len() {
        let slice = &mut bufs[idx][off..];
        let take = (max_len - collected).min(slice.len());
        if take > 0 {
            let ptr = slice.as_mut_ptr();
            if count > 0 {
                // SAFETY: `iovs[count - 1]` was initialized in a previous iteration.
                let prev = unsafe { iovs[count - 1].assume_init_mut() };
                if (prev.iov_base as usize).checked_add(prev.iov_len) == Some(ptr as usize) {
                    prev.iov_len += take;
                    collected += take;
                    idx += 1;
                    off = 0;
                    continue;
                }
            }
            if count == MAX_IOV {
                break;
            }
            iovs[count].write(iovec {
                iov_base: ptr.cast(),
                iov_len: take,
            });
            count += 1;
            collected += take;
        }
        idx += 1;
        off = 0;
    }
    (count, collected)
}

fn collect_iovecs_ref(
    bufs: &[IoSlice<'_>],
    cursor: BufCursor,
    max_len: usize,
    iovs: &mut [MaybeUninit<iovec>; MAX_IOV],
) -> (usize, usize) {
    let mut count = 0;
    let mut collected = 0;
    let mut idx = cursor.idx;
    let mut off = cursor.off;
    while collected < max_len && idx < bufs.len() {
        let slice = &bufs[idx][off..];
        let take = (max_len - collected).min(slice.len());
        if take > 0 {
            let ptr = slice.as_ptr();
            if count > 0 {
                // SAFETY: `iovs[count - 1]` was initialized in a previous iteration.
                let prev = unsafe { iovs[count - 1].assume_init_mut() };
                if (prev.iov_base as usize).checked_add(prev.iov_len) == Some(ptr as usize) {
                    prev.iov_len += take;
                    collected += take;
                    idx += 1;
                    off = 0;
                    continue;
                }
            }
            if count == MAX_IOV {
                break;
            }
            iovs[count].write(iovec {
                iov_base: ptr.cast_mut().cast(),
                iov_len: take,
            });
            count += 1;
            collected += take;
        }
        idx += 1;
        off = 0;
    }
    (count, collected)
}

fn pread_iov_once(file: &File, iov: &iovec, offset: u64) -> io::Result<usize> {
    let off = off_t::try_from(offset).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    // SAFETY: `file` is a valid open descriptor and `iov` points to caller-owned
    // mutable memory valid for the duration of the syscall.
    let ret = unsafe { libc::pread(file.as_raw_fd(), iov.iov_base, iov.iov_len, off) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret as usize)
    }
}

fn pwrite_iov_once(file: &File, iov: &iovec, offset: u64) -> io::Result<usize> {
    let off = off_t::try_from(offset).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    // SAFETY: `file` is a valid open descriptor and `iov` points to caller-owned
    // readable memory valid for the duration of the syscall.
    let ret = unsafe { libc::pwrite(file.as_raw_fd(), iov.iov_base, iov.iov_len, off) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret as usize)
    }
}

/// Reads `len` bytes from `file` at `offset` directly into a contiguous mutable
/// buffer `[ptr, ptr + len)`, zero-filling any trailing bytes past EOF.
///
/// # Safety
///
/// `[ptr, ptr + len)` must be valid writable memory for the duration of the call,
/// and if `align > 1`, `offset`, `ptr`, and `len` must be `align`-aligned.
pub(crate) unsafe fn pread_raw_zero_eof(
    file: &File,
    ptr: *mut u8,
    len: usize,
    offset: u64,
    align: usize,
) -> io::Result<()> {
    let mut filled = 0usize;
    while filled < len {
        let cur_offset = offset
            .checked_add(filled as u64)
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        let off =
            off_t::try_from(cur_offset).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
        let ret =
            unsafe { libc::pread(file.as_raw_fd(), ptr.add(filled).cast(), len - filled, off) };
        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let n = ret as usize;
        if n == 0 {
            unsafe { ptr::write_bytes(ptr.add(filled), 0, len - filled) };
            return Ok(());
        }
        filled += n;
        if filled < len && align > 1 && (n & (align - 1)) != 0 {
            let end = offset
                .checked_add(filled as u64)
                .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
            if end >= file.metadata()?.len() {
                unsafe { ptr::write_bytes(ptr.add(filled), 0, len - filled) };
                return Ok(());
            }
            return Err(io::Error::from(ErrorKind::InvalidInput));
        }
    }
    Ok(())
}

/// Writes `len` bytes from a contiguous readable buffer `[ptr, ptr + len)` to
/// `file` at `offset`.
///
/// # Safety
///
/// `[ptr, ptr + len)` must be valid readable memory for the duration of the call.
pub(crate) unsafe fn pwrite_raw_all(
    file: &File,
    ptr: *const u8,
    len: usize,
    offset: u64,
) -> io::Result<()> {
    let mut written = 0usize;
    while written < len {
        let cur_offset = offset
            .checked_add(written as u64)
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        let off =
            off_t::try_from(cur_offset).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
        let ret = unsafe {
            libc::pwrite(
                file.as_raw_fd(),
                ptr.add(written).cast(),
                len - written,
                off,
            )
        };
        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let n = ret as usize;
        if n == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        written += n;
    }
    Ok(())
}

fn preadv_once(file: &File, iovs: &[MaybeUninit<iovec>], offset: u64) -> io::Result<usize> {
    let off = off_t::try_from(offset).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    // SAFETY: `file` is a valid open descriptor and `iovs` are initialized
    // `iovec` entries pointing to caller-owned mutable buffers valid for
    // the duration of the syscall.
    let ret = unsafe {
        libc::preadv(
            file.as_raw_fd(),
            iovs.as_ptr().cast::<iovec>(),
            iovs.len() as _,
            off,
        )
    };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret as usize)
    }
}

fn pwritev_once(file: &File, iovs: &[MaybeUninit<iovec>], offset: u64) -> io::Result<usize> {
    let off = off_t::try_from(offset).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    // SAFETY: `file` is a valid open descriptor and `iovs` are initialized
    // `iovec` entries pointing to caller-owned readable buffers valid for
    // the duration of the syscall.
    let ret = unsafe {
        libc::pwritev(
            file.as_raw_fd(),
            iovs.as_ptr().cast::<iovec>(),
            iovs.len() as _,
            off,
        )
    };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret as usize)
    }
}

/// Reads `len` bytes from `file` at `offset` into `bufs` starting at `cursor`,
/// zero-filling any trailing bytes past EOF, and advances `cursor` by `len`.
pub(crate) fn preadv_zero_eof_cursor(
    file: &LockedFile,
    bufs: &mut [IoSliceMut<'_>],
    cursor: &mut BufCursor,
    mut len: usize,
    mut offset: u64,
) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    cursor.skip_empty_mut(bufs);
    if cursor.idx < bufs.len() && bufs[cursor.idx].len() - cursor.off >= len {
        let slice = &mut bufs[cursor.idx][cursor.off..cursor.off + len];
        read_at_zero_eof_locked(file, slice, offset)?;
        cursor.advance_mut(bufs, len);
        return Ok(());
    }
    let align = file.dio_align();
    if !is_aligned_cursor_mut(offset, bufs, *cursor, len, align) {
        let mask = align as u64 - 1;
        let aligned_off = offset & !mask;
        let lead = (offset - aligned_off) as usize;
        let aligned_len = lead
            .checked_add(len)
            .and_then(|v| v.checked_next_multiple_of(align))
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        let mut tmp = AlignedBuf::new_zeroed_aligned(aligned_len, align);
        let got = read_aligned_until_eof(file, &mut tmp, aligned_off, align)?;
        if got < aligned_len {
            tmp[got..].fill(0);
        }
        cursor.copy_from_slice(bufs, &tmp[lead..lead + len]);
        return Ok(());
    }
    let mut iovs = [const { MaybeUninit::<iovec>::uninit() }; MAX_IOV];
    while len > 0 {
        cursor.skip_empty_mut(bufs);
        let (count, _) = collect_iovecs_mut(bufs, *cursor, len, &mut iovs);
        if count == 0 {
            break;
        }
        let res = if count == 1 {
            // SAFETY: `count == 1` guarantees `iovs[0]` was initialized.
            pread_iov_once(file, unsafe { iovs[0].assume_init_ref() }, offset)
        } else {
            preadv_once(file, &iovs[..count], offset)
        };
        match res {
            Ok(0) => {
                cursor.fill_zero(bufs, len);
                return Ok(());
            }
            Ok(n) => {
                cursor.advance_mut(bufs, n);
                len -= n;
                offset = offset
                    .checked_add(n as u64)
                    .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
                if len > 0 && align > 1 && (n & (align - 1)) != 0 {
                    if offset >= file.metadata()?.len() {
                        cursor.fill_zero(bufs, len);
                        return Ok(());
                    }
                    return preadv_zero_eof_cursor(file, bufs, cursor, len, offset);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes `len` bytes from `bufs` starting at `cursor` to `file` at `offset`,
/// advancing `cursor` by `len`.
pub(crate) fn pwritev_all_cursor(
    file: &LockedFile,
    bufs: &[IoSlice<'_>],
    cursor: &mut BufCursor,
    mut len: usize,
    mut offset: u64,
) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    cursor.skip_empty_read(bufs);
    if cursor.idx < bufs.len() && bufs[cursor.idx].len() - cursor.off >= len {
        let slice = &bufs[cursor.idx][cursor.off..cursor.off + len];
        write_all_at_locked(file, slice, offset)?;
        cursor.advance_read(bufs, len);
        return Ok(());
    }
    let align = file.dio_align();
    if !is_aligned_cursor_ref(offset, bufs, *cursor, len, align) {
        let mask = align as u64 - 1;
        let aligned_off = offset & !mask;
        let lead = (offset - aligned_off) as usize;
        let aligned_len = lead
            .checked_add(len)
            .and_then(|v| v.checked_next_multiple_of(align))
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        let mut tmp = AlignedBuf::new_zeroed_aligned(aligned_len, align);
        if lead > 0 || lead + len < aligned_len {
            let got = read_aligned_until_eof(file, &mut tmp, aligned_off, align)?;
            if got < aligned_len {
                tmp[got..].fill(0);
            }
        }
        cursor.copy_to_slice(bufs, &mut tmp[lead..lead + len]);
        return file.write_all_at(&tmp, aligned_off);
    }
    let mut iovs = [const { MaybeUninit::<iovec>::uninit() }; MAX_IOV];
    while len > 0 {
        cursor.skip_empty_read(bufs);
        let (count, _) = collect_iovecs_ref(bufs, *cursor, len, &mut iovs);
        if count == 0 {
            break;
        }
        let res = if count == 1 {
            // SAFETY: `count == 1` guarantees `iovs[0]` was initialized.
            pwrite_iov_once(file, unsafe { iovs[0].assume_init_ref() }, offset)
        } else {
            pwritev_once(file, &iovs[..count], offset)
        };
        match res {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => {
                cursor.advance_read(bufs, n);
                len -= n;
                offset = offset
                    .checked_add(n as u64)
                    .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
                if len > 0 && align > 1 && (n & (align - 1)) != 0 {
                    return pwritev_all_cursor(file, bufs, cursor, len, offset);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Completes a vectored read starting at `offset` after `filled` bytes have
/// already been read, zero-filling any trailing bytes past EOF.
#[cfg(target_os = "linux")]
pub(crate) fn read_at_zero_eof_vectored(
    file: &LockedFile,
    bufs: &mut [IoSliceMut<'_>],
    offset: u64,
    filled: usize,
) -> io::Result<()> {
    let total: usize = bufs.iter().map(|s| s.len()).sum();
    if filled >= total {
        return Ok(());
    }
    let Some(cur_offset) = offset.checked_add(filled as u64) else {
        return Err(ErrorKind::InvalidInput.into());
    };
    let mut cursor = BufCursor::default();
    cursor.advance_mut(bufs, filled);
    preadv_zero_eof_cursor(file, bufs, &mut cursor, total - filled, cur_offset)
}

/// Completes a vectored read at `offset` after `filled` bytes have already
/// been read, zero-padding an unaligned trailing sector (< `SECTOR_SIZE`) past EOF.
pub(crate) fn read_exact_zero_tail_vectored(
    file: &LockedFile,
    bufs: &mut [IoSliceMut<'_>],
    offset: u64,
    filled: usize,
) -> io::Result<()> {
    let align = file.dio_align();
    if align <= 1
        && let [single] = bufs
    {
        return read_exact_zero_tail(file, single, offset, filled);
    }
    let total: usize = bufs.iter().map(|s| s.len()).sum();
    if filled >= total {
        return Ok(());
    }
    let mut remaining = total - filled;
    let mut cursor = BufCursor::default();
    cursor.advance_mut(bufs, filled);
    let mut cur_offset = offset
        .checked_add(filled as u64)
        .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;

    if !is_aligned_cursor_mut(cur_offset, bufs, cursor, remaining, align) {
        let mask = align as u64 - 1;
        let aligned_off = cur_offset & !mask;
        let lead = (cur_offset - aligned_off) as usize;
        let aligned_len = lead
            .checked_add(remaining)
            .and_then(|v| v.checked_next_multiple_of(align))
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        let mut tmp = AlignedBuf::new_zeroed_aligned(aligned_len, align);
        let got = read_aligned_until_eof(file, &mut tmp, aligned_off, align)?;
        let avail = got.saturating_sub(lead).min(remaining);
        let unread = remaining - avail;
        if unread >= SECTOR_SIZE {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        cursor.copy_from_slice(bufs, &tmp[lead..lead + avail]);
        if unread > 0 {
            cursor.fill_zero(bufs, unread);
        }
        return Ok(());
    }

    let mut iovs = [const { MaybeUninit::<iovec>::uninit() }; MAX_IOV];
    while remaining > 0 {
        cursor.skip_empty_mut(bufs);
        let (count, _) = collect_iovecs_mut(bufs, cursor, remaining, &mut iovs);
        if count == 0 {
            break;
        }
        let res = if count == 1 {
            // SAFETY: `count == 1` guarantees `iovs[0]` was initialized.
            pread_iov_once(file, unsafe { iovs[0].assume_init_ref() }, cur_offset)
        } else {
            preadv_once(file, &iovs[..count], cur_offset)
        };
        match res {
            Ok(0) => {
                if remaining >= SECTOR_SIZE {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                cursor.fill_zero(bufs, remaining);
                return Ok(());
            }
            Ok(n) => {
                cursor.advance_mut(bufs, n);
                remaining -= n;
                cur_offset = cur_offset
                    .checked_add(n as u64)
                    .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
                if remaining > 0 && align > 1 && (n & (align - 1)) != 0 {
                    if cur_offset >= file.metadata()?.len() {
                        if remaining >= SECTOR_SIZE {
                            return Err(ErrorKind::UnexpectedEof.into());
                        }
                        cursor.fill_zero(bufs, remaining);
                        return Ok(());
                    }
                    return read_exact_zero_tail_vectored(file, bufs, offset, total - remaining);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Completes a vectored write at `offset` after `written` bytes have already
/// been written.
pub(crate) fn write_all_vectored_at(
    file: &LockedFile,
    bufs: &[IoSlice<'_>],
    offset: u64,
    written: usize,
) -> io::Result<()> {
    if let [single] = bufs {
        if written >= single.len() {
            return Ok(());
        }
        let Some(cur_offset) = offset.checked_add(written as u64) else {
            return Err(ErrorKind::InvalidInput.into());
        };
        return write_all_at_locked(file, &single[written..], cur_offset);
    }
    let total: usize = bufs.iter().map(|s| s.len()).sum();
    if written >= total {
        return Ok(());
    }
    let Some(cur_offset) = offset.checked_add(written as u64) else {
        return Err(ErrorKind::InvalidInput.into());
    };
    let mut cursor = BufCursor::default();
    cursor.advance_read(bufs, written);
    pwritev_all_cursor(file, bufs, &mut cursor, total - written, cur_offset)
}
