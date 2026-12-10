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

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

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
pub(crate) struct LockedFile(File);

impl Deref for LockedFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn open_locked(path: &Path, readonly: bool) -> Result<LockedFile> {
    let file = OpenOptions::new()
        .read(true)
        .write(!readonly)
        .open(path)
        .context(error::AccessFile { path })?;
    let ctx_lock = error::LockFile { path };
    if readonly {
        file.try_lock_shared().context(ctx_lock)?;
    } else {
        file.try_lock().context(ctx_lock)?;
    }
    Ok(LockedFile(file))
}

/// Reads `buf.len()` bytes from `file` at `offset`, zero-filling any trailing
/// bytes that lie past EOF.
pub(crate) fn read_at_zero_eof(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        let Some(cur_offset) = offset.checked_add(filled as u64) else {
            return Err(ErrorKind::InvalidInput.into());
        };
        match file.read_at(&mut buf[filled..], cur_offset) {
            Ok(0) => {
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
    while collected < max_len && idx < bufs.len() && count < MAX_IOV {
        let slice = &mut bufs[idx][off..];
        let take = (max_len - collected).min(slice.len());
        if take > 0 {
            iovs[count].write(iovec {
                iov_base: slice.as_mut_ptr().cast(),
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
    while collected < max_len && idx < bufs.len() && count < MAX_IOV {
        let slice = &bufs[idx][off..];
        let take = (max_len - collected).min(slice.len());
        if take > 0 {
            iovs[count].write(iovec {
                iov_base: slice.as_ptr().cast_mut().cast(),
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
    file: &File,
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
        read_at_zero_eof(file, slice, offset)?;
        cursor.advance_mut(bufs, len);
        return Ok(());
    }
    let mut iovs = [const { MaybeUninit::<iovec>::uninit() }; MAX_IOV];
    while len > 0 {
        cursor.skip_empty_mut(bufs);
        let (count, collected) = collect_iovecs_mut(bufs, *cursor, len, &mut iovs);
        if count == 0 {
            break;
        }
        let res = if count == 1 {
            let slice = &mut bufs[cursor.idx][cursor.off..cursor.off + collected];
            file.read_at(slice, offset)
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
    file: &File,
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
        file.write_all_at(slice, offset)?;
        cursor.advance_read(bufs, len);
        return Ok(());
    }
    let mut iovs = [const { MaybeUninit::<iovec>::uninit() }; MAX_IOV];
    while len > 0 {
        cursor.skip_empty_read(bufs);
        let (count, collected) = collect_iovecs_ref(bufs, *cursor, len, &mut iovs);
        if count == 0 {
            break;
        }
        let res = if count == 1 {
            let slice = &bufs[cursor.idx][cursor.off..cursor.off + collected];
            file.write_at(slice, offset)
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
    file: &File,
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
    file: &File,
    bufs: &mut [IoSliceMut<'_>],
    offset: u64,
    filled: usize,
) -> io::Result<()> {
    if let [single] = bufs {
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

    let mut iovs = [const { MaybeUninit::<iovec>::uninit() }; MAX_IOV];
    while remaining > 0 {
        cursor.skip_empty_mut(bufs);
        let (count, collected) = collect_iovecs_mut(bufs, cursor, remaining, &mut iovs);
        if count == 0 {
            break;
        }
        let res = if count == 1 {
            let slice = &mut bufs[cursor.idx][cursor.off..cursor.off + collected];
            file.read_at(slice, cur_offset)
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
    file: &File,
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
        return file.write_all_at(&single[written..], cur_offset);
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
