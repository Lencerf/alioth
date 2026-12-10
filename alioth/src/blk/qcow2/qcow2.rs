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

mod cache;
mod format;
mod refcount;

pub use format::*;

use std::fmt::{self, Debug};
use std::fs::File;
use std::io::{self, ErrorKind, IoSlice, IoSliceMut};
use std::mem::{self, offset_of};
use std::path::Path;

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
use miniz_oxide::inflate::core::{self, DecompressorOxide};
use snafu::ResultExt;
use zerocopy::{FromBytes, FromZeros, IntoBytes};

use crate::blk::qcow2::cache::TableCache;
use crate::blk::qcow2::refcount::RefcountTable;
use crate::blk::{self, AlignedBuf, BufCursor, LockedFile, Result, SECTOR_SIZE, error};
use crate::utils::endian::Bu64;

const L2_CACHE_CAPACITY: usize = 64;
const MAX_BACKING_DEPTH: usize = 16;

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
pub enum AsyncWritePrep {
    /// All clusters in the range are already allocated (`rc1 == 1`) and
    /// physically contiguous at `host_offset`.
    Direct { host_offset: u64 },
    /// Full-cluster sparse write: `count` contiguous host clusters were
    /// allocated at `host_offset` and await L2 commit after data write.
    AllocFull {
        first_guest_cluster: u64,
        count: usize,
        host_offset: u64,
    },
    /// Sub-cluster sparse write into a virgin cluster beyond the original host
    /// file EOF on a regular file: write only the guest buffers at
    /// `host_offset + in_cluster` (untouched cluster regions remain sparse holes).
    AllocSubClusterDirect {
        guest_cluster: u64,
        in_cluster: usize,
        host_offset: u64,
    },
    /// Sub-cluster sparse write into a single unallocated/plain-zero cluster
    /// on a standalone image (no backing file) that requires full-cluster zeroing.
    AllocSubCluster {
        guest_cluster: u64,
        in_cluster: usize,
        host_offset: u64,
    },
}

enum Backing {
    Raw { file: LockedFile, size: u64 },
    Qcow2(Box<Qcow2>),
}

impl Backing {
    fn size(&self) -> u64 {
        match self {
            Backing::Raw { size, .. } => *size,
            Backing::Qcow2(img) => img.size(),
        }
    }

    fn read_vectored_bytes(
        &mut self,
        bufs: &mut [IoSliceMut<'_>],
        cursor: &mut BufCursor,
        len: usize,
        offset: u64,
    ) -> io::Result<()> {
        match self {
            Backing::Raw { file, .. } => {
                blk::preadv_zero_eof_cursor(file, bufs, cursor, len, offset)
            }
            Backing::Qcow2(img) => img.read_vectored_bytes(bufs, cursor, len, offset),
        }
    }
}

struct Qcow2Inner {
    file: LockedFile,
    sparse_tail_zero: bool,
    version: u32,
    cluster_bits: u32,
    cluster_size: u64,
    cluster_mask: u64,
    virtual_size: u64,
    l1_table_offset: u64,
    l1_table: Vec<u64>,
    l2_entries: u64,
    l2_cache: TableCache<AlignedBuf>,
    backing: Option<Backing>,
    decompressor: Option<Box<DecompressorOxide>>,
    cluster_buf: AlignedBuf,
    compressed_buf: Vec<u8>,
}

pub struct Qcow2 {
    inner: Qcow2Inner,
    refcounts: Option<RefcountTable>,
}

impl Drop for Qcow2 {
    fn drop(&mut self) {
        if let Err(e) = self.flush_metadata() {
            log::error!("qcow2: failed to flush metadata on drop: {e}");
        }
    }
}

impl Debug for Qcow2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Qcow2")
            .field("readonly", &self.readonly())
            .field("version", &self.inner.version)
            .field("cluster_size", &self.inner.cluster_size)
            .field("virtual_size", &self.inner.virtual_size)
            .field("has_backing", &self.inner.backing.is_some())
            .finish()
    }
}

impl Qcow2 {
    pub fn open(path: &Path, readonly: bool) -> Result<Self> {
        Self::open_direct(path, readonly, false)
    }

    pub fn open_direct(path: &Path, readonly: bool, direct: bool) -> Result<Self> {
        Self::open_with_depth(path, readonly, direct, 0)
    }

    fn open_with_depth(path: &Path, readonly: bool, direct: bool, depth: usize) -> Result<Self> {
        if depth > MAX_BACKING_DEPTH {
            return error::BackingDepthExceeded {
                depth: MAX_BACKING_DEPTH,
            }
            .fail();
        }

        let file = blk::open_locked(path, readonly, direct)?;
        let mut hdr = Qcow2Hdr::new_zeroed();
        blk::read_exact_at_locked(&file, &mut hdr.as_mut_bytes()[..QCOW2_V2_HDR_SIZE], 0)?;
        if hdr.magic != QCOW2_MAGIC {
            return error::InvalidMagic {
                magic: QCOW2_MAGIC,
                found: hdr.magic,
            }
            .fail();
        }

        let version = hdr.version.to_ne();
        if version != 2 && version != 3 {
            return error::UnsupportedVersion { version }.fail();
        }

        let cluster_bits = hdr.cluster_bits.to_ne();
        if !(QCOW2_MIN_CLUSTER_BITS..=QCOW2_MAX_CLUSTER_BITS).contains(&cluster_bits) {
            return error::InvalidClusterBits { bits: cluster_bits }.fail();
        }
        let cluster_size = 1u64 << cluster_bits;
        let cluster_mask = cluster_size - 1;

        let crypt_method = hdr.crypt_method.to_ne();
        if crypt_method != 0 {
            return error::UnsupportedEncryption {
                method: crypt_method,
            }
            .fail();
        }

        let (header_length, refcount_order) = if version == 2 {
            (QCOW2_V2_HDR_SIZE as u32, 4)
        } else {
            blk::read_exact_at_locked(
                &file,
                &mut hdr.as_mut_bytes()[QCOW2_V2_HDR_SIZE..QCOW2_V3_MIN_HDR_SIZE],
                QCOW2_V2_HDR_SIZE as u64,
            )?;
            let header_length = hdr.header_length.to_ne();
            if (header_length as usize) < QCOW2_V3_MIN_HDR_SIZE
                || !header_length.is_multiple_of(8)
                || header_length as u64 > cluster_size
            {
                return error::InvalidHeaderLength {
                    length: header_length,
                }
                .fail();
            }
            if (header_length as usize) > QCOW2_V3_MIN_HDR_SIZE {
                let extra_end = (header_length as usize).min(size_of::<Qcow2Hdr>());
                blk::read_exact_at_locked(
                    &file,
                    &mut hdr.as_mut_bytes()[QCOW2_V3_MIN_HDR_SIZE..extra_end],
                    QCOW2_V3_MIN_HDR_SIZE as u64,
                )?;
            }

            let incompat_raw = hdr.incompatible_features.to_ne();
            let allowed = if readonly {
                Qcow2IncompatibleFeatures::DIRTY.bits()
            } else {
                0
            };
            if incompat_raw & !allowed != 0 {
                return error::UnsupportedFeatures {
                    features: Qcow2IncompatibleFeatures::from_bits_retain(incompat_raw & !allowed),
                }
                .fail();
            }

            if (header_length as usize) > offset_of!(Qcow2Hdr, compression_type)
                && hdr.compression_type != Qcow2Compression::DEFLATE
            {
                return error::UnsupportedCompression {
                    compression: hdr.compression_type,
                }
                .fail();
            }

            let refcount_order = hdr.refcount_order.to_ne();
            if refcount_order > QCOW2_MAX_REFCOUNT_ORDER {
                return error::InvalidRefcountOrder {
                    order: refcount_order,
                }
                .fail();
            }

            // Per spec, an implementation writing to an image with unknown
            // auto-clear feature bits must clear them first.
            if !readonly && hdr.autoclear_features.to_ne() != 0 {
                let zero = Bu64::from(0);
                blk::write_all_at_locked(
                    &file,
                    zero.as_bytes(),
                    offset_of!(Qcow2Hdr, autoclear_features) as u64,
                )?;
            }

            (header_length, refcount_order)
        };

        if !readonly && hdr.nb_snapshots.to_ne() != 0 {
            return error::SnapshotsNotSupported.fail();
        }

        let backing_file_offset = hdr.backing_file_offset.to_ne();
        let backing_file_size = hdr.backing_file_size.to_ne();
        let backing_format =
            parse_backing_format(&file, header_length, backing_file_offset, cluster_size)?;
        let backing = open_backing(
            &file,
            path,
            header_length,
            backing_file_offset,
            backing_file_size,
            cluster_size,
            backing_format.as_deref(),
            direct,
            depth,
        )?;

        let virtual_size = hdr.size.to_ne();
        let l2_entries = cluster_size / size_of::<Bu64>() as u64;
        let num_guest_clusters = virtual_size.div_ceil(cluster_size);
        let required_l1 = num_guest_clusters.div_ceil(l2_entries);
        let l1_size = hdr.l1_size.to_ne() as u64;
        let l1_table_offset = hdr.l1_table_offset.to_ne();

        if l1_size < required_l1 {
            return error::CorruptImage {
                reason: "L1 table is too small for virtual disk size",
            }
            .fail();
        }
        let Some(l1_bytes) = l1_size.checked_mul(size_of::<Bu64>() as u64) else {
            return error::CorruptImage {
                reason: "L1 table size overflow",
            }
            .fail();
        };
        if l1_bytes > QCOW2_MAX_L1_TABLE_BYTES {
            return error::CorruptImage {
                reason: "L1 table exceeds maximum size",
            }
            .fail();
        }

        let l1_table = if l1_size == 0 {
            Vec::new()
        } else {
            if l1_table_offset == 0
                || (l1_table_offset & cluster_mask) != 0
                || l1_table_offset >= QCOW2_MAX_HOST_OFFSET
            {
                return error::CorruptImage {
                    reason: "invalid L1 table offset",
                }
                .fail();
            }
            let mut raw = vec![Bu64::new_zeroed(); l1_size as usize];
            blk::read_at_zero_eof_locked(&file, raw.as_mut_bytes(), l1_table_offset)?;
            let mut table = Vec::with_capacity(l1_size as usize);
            for entry in raw {
                let val = entry.to_ne();
                let l2_off = Qcow2L1(val).l2_offset();
                if l2_off != 0 && (l2_off & cluster_mask) != 0 {
                    return error::CorruptImage {
                        reason: "unaligned L2 table offset in L1 table",
                    }
                    .fail();
                }
                table.push(val);
            }
            table
        };

        let meta = file.metadata().context(error::AccessFile { path })?;
        let sparse_tail_zero = meta.is_file();
        let file_len = meta.len();

        let refcounts = if readonly {
            None
        } else {
            Some(RefcountTable::load(
                &file,
                file_len,
                sparse_tail_zero,
                hdr.refcount_table_offset.to_ne(),
                hdr.refcount_table_clusters.to_ne(),
                cluster_bits,
                refcount_order,
            )?)
        };

        Ok(Self {
            inner: Qcow2Inner {
                file,
                sparse_tail_zero,
                version,
                cluster_bits,
                cluster_size,
                cluster_mask,
                virtual_size,
                l1_table_offset,
                l1_table,
                l2_entries,
                l2_cache: TableCache::new(L2_CACHE_CAPACITY),
                backing,
                decompressor: None,
                cluster_buf: AlignedBuf::default(),
                compressed_buf: Vec::new(),
            },
            refcounts,
        })
    }

    pub fn size(&self) -> u64 {
        self.inner.virtual_size
    }

    pub fn readonly(&self) -> bool {
        self.refcounts.is_none()
    }

    pub fn cluster_size(&self) -> u64 {
        self.inner.cluster_size
    }

    pub fn cluster_bits(&self) -> u32 {
        self.inner.cluster_bits
    }

    pub fn file(&self) -> &File {
        &self.inner.file
    }

    pub fn dio_align(&self) -> usize {
        self.inner.file.dio_align()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn locked_file(&self) -> &LockedFile {
        &self.inner.file
    }

    /// Prepares an asynchronous `io_uring` write for `[guest_offset, guest_offset + len)`.
    ///
    /// Handles three async cases:
    /// 1. Already-allocated contiguous `rc1 == 1` extent (`AsyncWritePrep::Direct`).
    /// 2. Full-cluster aligned sparse/zero allocation when `direct_iov_aligned` is true
    ///    (`AsyncWritePrep::AllocFull`).
    /// 3. Sub-cluster sparse/zero allocation on a standalone image with no backing file
    ///    (`AsyncWritePrep::AllocSubCluster`).
    #[cfg(target_os = "linux")]
    pub fn prepare_async_write(
        &mut self,
        guest_offset: u64,
        len: usize,
        direct_iov_aligned: bool,
    ) -> io::Result<Option<AsyncWritePrep>> {
        let Some(refcounts) = self.refcounts.as_mut() else {
            return Ok(None);
        };
        self.inner
            .prepare_async_write(refcounts, guest_offset, len, direct_iov_aligned)
    }

    /// Commits L2 mappings after an asynchronous allocating data write completes.
    #[cfg(target_os = "linux")]
    pub fn commit_async_alloc(
        &mut self,
        first_guest_cluster: u64,
        count: usize,
        host_offset: u64,
    ) -> io::Result<()> {
        let Some(refcounts) = self.refcounts.as_mut() else {
            return Err(ErrorKind::PermissionDenied.into());
        };
        self.inner
            .commit_async_alloc(refcounts, first_guest_cluster, count, host_offset)
    }

    /// Releases previously allocated clusters if an asynchronous allocating write fails.
    #[cfg(target_os = "linux")]
    pub fn abort_async_alloc(&mut self, host_offset: u64, count: usize) -> io::Result<()> {
        if let Some(rc) = self.refcounts.as_mut() {
            rc.free_clusters(&self.inner.file, host_offset, count)?;
        }
        Ok(())
    }

    /// Translates a guest I/O range `[guest_offset, guest_offset + len)` to a
    /// direct host file offset if every cluster in the range is a standard
    /// allocated cluster (with `rc1 == 1` when `write` is true) and all
    /// clusters in the range are physically contiguous in the host file.
    pub fn map_contiguous_extent(
        &mut self,
        guest_offset: u64,
        len: usize,
        write: bool,
    ) -> io::Result<Option<u64>> {
        self.inner
            .map_contiguous_extent(self.refcounts.as_mut(), guest_offset, len, write)
    }

    /// Reads into scatter-gather buffers `bufs` at guest `offset`, zero-padding
    /// an unaligned trailing sector past `virtual_size`.
    pub fn read_vectored_at(&mut self, bufs: &mut [IoSliceMut<'_>], offset: u64) -> io::Result<()> {
        self.inner
            .read_vectored_at(self.refcounts.as_mut(), bufs, offset)
    }

    fn read_vectored_bytes(
        &mut self,
        bufs: &mut [IoSliceMut<'_>],
        cursor: &mut BufCursor,
        remaining: usize,
        cur: u64,
    ) -> io::Result<()> {
        self.inner
            .read_vectored_bytes(self.refcounts.as_mut(), bufs, cursor, remaining, cur)
    }

    /// Writes from scatter-gather buffers `bufs` at guest `offset`.
    pub fn write_vectored_at(&mut self, bufs: &[IoSlice<'_>], offset: u64) -> io::Result<()> {
        let Some(refcounts) = self.refcounts.as_mut() else {
            return Err(ErrorKind::PermissionDenied.into());
        };
        self.inner.write_vectored_at(refcounts, bufs, offset)
    }

    /// Reads `buf.len()` bytes at guest `offset`, zero-padding an unaligned
    /// trailing sector past `virtual_size` (matching raw virtio-blk behavior).
    pub fn read_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.read_vectored_at(&mut [IoSliceMut::new(buf)], offset)
    }

    pub fn write_at(&mut self, src: &[u8], cur: u64) -> io::Result<()> {
        self.write_vectored_at(&[IoSlice::new(src)], cur)
    }

    /// Persists all dirty cached refcount blocks and L2 tables to the host file,
    /// writing refcount blocks before L2 tables so on-disk L2 entries never
    /// point to clusters with zero on-disk refcount.
    pub fn flush_metadata(&mut self) -> io::Result<()> {
        let Some(refcounts) = self.refcounts.as_mut() else {
            return Ok(());
        };
        self.inner.flush_metadata(refcounts)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.flush_metadata()?;
        self.inner.file.sync_data()
    }
}

impl Qcow2Inner {
    /// Checks whether `guest_cluster` is unallocated or a plain zero cluster
    /// (zero bit set, no preallocated host cluster).
    #[cfg(target_os = "linux")]
    fn is_unallocated_or_plain_zero(
        &mut self,
        refcounts: &mut RefcountTable,
        guest_cluster: u64,
    ) -> io::Result<bool> {
        let l1_idx = (guest_cluster / self.l2_entries) as usize;
        let l2_idx = (guest_cluster % self.l2_entries) as usize;
        let Some(&raw_l1) = self.l1_table.get(l1_idx) else {
            return Ok(false);
        };
        let l2_offset = Qcow2L1(raw_l1).l2_offset();
        if l2_offset == 0 {
            return Ok(true);
        }
        let l2_entry = Qcow2L2(self.read_l2_entry(Some(refcounts), l2_offset, l2_idx)?);
        if l2_entry.compressed() {
            return Ok(false);
        }
        let std_desc = Qcow2StdDesc(l2_entry.desc());
        Ok(std_desc.cluster_offset() == 0)
    }

    #[cfg(target_os = "linux")]
    fn prepare_async_write(
        &mut self,
        refcounts: &mut RefcountTable,
        guest_offset: u64,
        len: usize,
        direct_iov_aligned: bool,
    ) -> io::Result<Option<AsyncWritePrep>> {
        if len == 0 {
            return Ok(None);
        }
        let Some(end) = guest_offset.checked_add(len as u64) else {
            return Ok(None);
        };
        if end > self.virtual_size {
            return Ok(None);
        }
        let first_cluster = guest_offset >> self.cluster_bits;
        let last_cluster = (end - 1) >> self.cluster_bits;

        // 1. Fast path: already allocated contiguous rc1 == 1 extent.
        if let Some(host_offset) =
            self.map_contiguous_extent(Some(refcounts), guest_offset, len, true)?
        {
            if !direct_iov_aligned {
                return Ok(None);
            }
            return Ok(Some(AsyncWritePrep::Direct { host_offset }));
        }

        // 2. Full-cluster sparse allocation (zero-RMW, direct from guest buffers).
        if direct_iov_aligned
            && (guest_offset & self.cluster_mask) == 0
            && (len as u64 & self.cluster_mask) == 0
        {
            let count = (len as u64 >> self.cluster_bits) as usize;
            for gc in first_cluster..first_cluster + count as u64 {
                if !self.is_unallocated_or_plain_zero(refcounts, gc)? {
                    return Ok(None);
                }
            }
            let first_l1 = (first_cluster / self.l2_entries) as usize;
            let last_l1 = (last_cluster / self.l2_entries) as usize;
            for l1_idx in first_l1..=last_l1 {
                self.ensure_l2_table(refcounts, l1_idx)?;
            }
            if let Some(host_offset) = refcounts.alloc_contiguous_clusters(&self.file, count)? {
                return Ok(Some(AsyncWritePrep::AllocFull {
                    first_guest_cluster: first_cluster,
                    count,
                    host_offset,
                }));
            }
            return Ok(None);
        }

        // 3. Sub-cluster sparse allocation on a standalone image (no backing file):
        //    untouched cluster bytes are zeroes. For virgin clusters beyond the
        //    original host EOF on a regular file with DIO-aligned guest buffers,
        //    write only the guest slice directly (leaving the rest as zero holes).
        if first_cluster == last_cluster
            && self.backing.is_none()
            && self.cluster_size as usize >= self.file.dio_align()
            && self.is_unallocated_or_plain_zero(refcounts, first_cluster)?
        {
            let l1_idx = (first_cluster / self.l2_entries) as usize;
            self.ensure_l2_table(refcounts, l1_idx)?;
            let (host_offset, is_virgin) = refcounts.alloc_cluster_checked(&self.file)?;
            let in_cluster = (guest_offset & self.cluster_mask) as usize;
            if is_virgin && self.sparse_tail_zero && direct_iov_aligned {
                return Ok(Some(AsyncWritePrep::AllocSubClusterDirect {
                    guest_cluster: first_cluster,
                    in_cluster,
                    host_offset,
                }));
            }
            return Ok(Some(AsyncWritePrep::AllocSubCluster {
                guest_cluster: first_cluster,
                in_cluster,
                host_offset,
            }));
        }

        Ok(None)
    }

    #[cfg(target_os = "linux")]
    fn commit_async_alloc(
        &mut self,
        refcounts: &mut RefcountTable,
        first_guest_cluster: u64,
        count: usize,
        host_offset: u64,
    ) -> io::Result<()> {
        for i in 0..count {
            let gc = first_guest_cluster + i as u64;
            let l1_idx = (gc / self.l2_entries) as usize;
            let l2_idx = (gc % self.l2_entries) as usize;
            let l2_offset = Qcow2L1(self.l1_table[l1_idx]).l2_offset();
            let entry = (host_offset + i as u64 * self.cluster_size) | QCOW2_OFLAG_COPIED;
            self.write_l2_entry(refcounts, l2_offset, l2_idx, entry)?;
        }
        Ok(())
    }

    fn map_contiguous_extent(
        &mut self,
        mut refcounts: Option<&mut RefcountTable>,
        guest_offset: u64,
        len: usize,
        write: bool,
    ) -> io::Result<Option<u64>> {
        if len == 0 {
            return Ok(None);
        }
        let Some(end) = guest_offset.checked_add(len as u64) else {
            return Ok(None);
        };
        if end > self.virtual_size {
            return Ok(None);
        }
        let first_cluster = guest_offset >> self.cluster_bits;
        let last_cluster = (end - 1) >> self.cluster_bits;
        let first_l1 = (first_cluster / self.l2_entries) as usize;
        let last_l1 = (last_cluster / self.l2_entries) as usize;

        // Common case: entire request falls within a single L2 table (512 MiB for 64 KiB clusters).
        if first_l1 == last_l1 {
            let l2_offset = Qcow2L1(self.l1_table.get(first_l1).copied().unwrap_or(0)).l2_offset();
            if l2_offset == 0 {
                return Ok(None);
            }
            let start_idx = (first_cluster % self.l2_entries) as usize;
            let count = (last_cluster - first_cluster) as usize + 1;
            let cluster_mask = self.cluster_mask;
            let cluster_size = self.cluster_size;
            let table = self.load_l2_table(refcounts, l2_offset)?;
            let entries = <[Bu64]>::ref_from_bytes(table).unwrap();
            let first_entry = Qcow2L2(entries[start_idx].to_ne());
            let Some(base_cluster_offset) =
                decode_direct_cluster_offset(first_entry, cluster_mask, write)?
            else {
                return Ok(None);
            };
            let mut expected = base_cluster_offset;
            for entry in &entries[start_idx + 1..start_idx + count] {
                expected += cluster_size;
                let e = Qcow2L2(entry.to_ne());
                match decode_direct_cluster_offset(e, cluster_mask, write)? {
                    Some(off) if off == expected => {}
                    _ => return Ok(None),
                }
            }
            return Ok(Some(base_cluster_offset + (guest_offset & cluster_mask)));
        }

        let Some(base_cluster_offset) =
            self.direct_cluster_offset(refcounts.as_deref_mut(), first_cluster, write)?
        else {
            return Ok(None);
        };
        let mut expected = base_cluster_offset;
        for guest_cluster in (first_cluster + 1)..=last_cluster {
            expected += self.cluster_size;
            match self.direct_cluster_offset(refcounts.as_deref_mut(), guest_cluster, write)? {
                Some(off) if off == expected => {}
                _ => return Ok(None),
            }
        }
        Ok(Some(
            base_cluster_offset + (guest_offset & self.cluster_mask),
        ))
    }

    /// Returns the host cluster offset if `guest_cluster` is a standard
    /// non-zero allocated cluster (and uniquely owned `rc1 == 1` if `write`).
    fn direct_cluster_offset(
        &mut self,
        refcounts: Option<&mut RefcountTable>,
        guest_cluster: u64,
        write: bool,
    ) -> io::Result<Option<u64>> {
        let l1_idx = (guest_cluster / self.l2_entries) as usize;
        let l2_idx = (guest_cluster % self.l2_entries) as usize;
        let l1_entry = Qcow2L1(self.l1_table.get(l1_idx).copied().unwrap_or(0));
        let l2_offset = l1_entry.l2_offset();
        if l2_offset == 0 {
            return Ok(None);
        }
        let l2_entry = Qcow2L2(self.read_l2_entry(refcounts, l2_offset, l2_idx)?);
        decode_direct_cluster_offset(l2_entry, self.cluster_mask, write)
    }

    fn read_vectored_at(
        &mut self,
        refcounts: Option<&mut RefcountTable>,
        bufs: &mut [IoSliceMut<'_>],
        offset: u64,
    ) -> io::Result<()> {
        let total_len = bufs
            .iter()
            .try_fold(0usize, |acc, s| acc.checked_add(s.len()))
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        if total_len == 0 {
            return Ok(());
        }
        if offset >= self.virtual_size {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let avail = (self.virtual_size - offset).min(total_len as u64) as usize;
        if total_len - avail >= SECTOR_SIZE {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let mut cursor = BufCursor::default();
        self.read_vectored_bytes(refcounts, bufs, &mut cursor, avail, offset)?;
        if avail < total_len {
            cursor.fill_zero(bufs, total_len - avail);
        }
        Ok(())
    }

    fn read_vectored_bytes(
        &mut self,
        mut refcounts: Option<&mut RefcountTable>,
        bufs: &mut [IoSliceMut<'_>],
        cursor: &mut BufCursor,
        mut remaining: usize,
        mut cur: u64,
    ) -> io::Result<()> {
        while remaining > 0 {
            let guest_cluster = cur >> self.cluster_bits;
            let in_cluster = (cur & self.cluster_mask) as usize;
            let chunk_len = remaining.min(self.cluster_size as usize - in_cluster);

            let l1_idx = (guest_cluster / self.l2_entries) as usize;
            let l2_idx = (guest_cluster % self.l2_entries) as usize;
            let l1_entry = Qcow2L1(self.l1_table.get(l1_idx).copied().unwrap_or(0));
            let l2_offset = l1_entry.l2_offset();

            if l2_offset == 0 {
                self.read_backing_vectored(bufs, cursor, chunk_len, cur)?;
                cur += chunk_len as u64;
                remaining -= chunk_len;
                continue;
            }

            let l2_entry =
                Qcow2L2(self.read_l2_entry(refcounts.as_deref_mut(), l2_offset, l2_idx)?);
            if l2_entry.compressed() {
                self.decompress_cluster(Qcow2CmprDesc(l2_entry.desc()))?;
                cursor.copy_from_slice(bufs, &self.cluster_buf[in_cluster..in_cluster + chunk_len]);
                cur += chunk_len as u64;
                remaining -= chunk_len;
                continue;
            }

            let std_desc = Qcow2StdDesc(l2_entry.desc());
            let cluster_offset = std_desc.cluster_offset();
            if std_desc.zero() {
                cursor.fill_zero(bufs, chunk_len);
                cur += chunk_len as u64;
                remaining -= chunk_len;
            } else if !l2_entry.rc1() && cluster_offset == 0 {
                self.read_backing_vectored(bufs, cursor, chunk_len, cur)?;
                cur += chunk_len as u64;
                remaining -= chunk_len;
            } else {
                if (cluster_offset & self.cluster_mask) != 0 {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "unaligned host cluster offset in L2 table",
                    ));
                }
                // Coalesce consecutive physically contiguous allocated clusters
                // into a single `preadv` syscall.
                let host_start = cluster_offset + in_cluster as u64;
                let mut run_len = chunk_len;
                let mut next_cluster = guest_cluster + 1;
                let mut expected_host = cluster_offset + self.cluster_size;
                while run_len < remaining {
                    match self.direct_cluster_offset(
                        refcounts.as_deref_mut(),
                        next_cluster,
                        false,
                    )? {
                        Some(off) if off == expected_host => {
                            let add = (remaining - run_len).min(self.cluster_size as usize);
                            run_len += add;
                            next_cluster += 1;
                            expected_host += self.cluster_size;
                        }
                        _ => break,
                    }
                }
                blk::preadv_zero_eof_cursor(&self.file, bufs, cursor, run_len, host_start)?;
                cur += run_len as u64;
                remaining -= run_len;
            }
        }
        Ok(())
    }

    fn write_vectored_at(
        &mut self,
        refcounts: &mut RefcountTable,
        bufs: &[IoSlice<'_>],
        offset: u64,
    ) -> io::Result<()> {
        let total_len = bufs
            .iter()
            .try_fold(0usize, |acc, s| acc.checked_add(s.len()))
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        if total_len == 0 {
            return Ok(());
        }
        let capacity_bytes = self
            .virtual_size
            .div_ceil(SECTOR_SIZE as u64)
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        if offset
            .checked_add(total_len as u64)
            .is_none_or(|end| end > capacity_bytes)
        {
            return Err(ErrorKind::InvalidInput.into());
        }

        let mut cursor = BufCursor::default();
        let mut remaining = total_len;
        let mut cur = offset;
        while remaining > 0 {
            let guest_cluster = cur >> self.cluster_bits;
            let in_cluster = (cur & self.cluster_mask) as usize;
            let chunk_len = remaining.min(self.cluster_size as usize - in_cluster);

            // Fast path: coalesce physically contiguous already-allocated rc1=1 clusters.
            if let Some(cluster_offset) =
                self.direct_cluster_offset(Some(refcounts), guest_cluster, true)?
            {
                let host_start = cluster_offset + in_cluster as u64;
                let mut run_len = chunk_len;
                let mut next_cluster = guest_cluster + 1;
                let mut expected_host = cluster_offset + self.cluster_size;
                while run_len < remaining {
                    match self.direct_cluster_offset(Some(refcounts), next_cluster, true)? {
                        Some(off) if off == expected_host => {
                            let add = (remaining - run_len).min(self.cluster_size as usize);
                            run_len += add;
                            next_cluster += 1;
                            expected_host += self.cluster_size;
                        }
                        _ => break,
                    }
                }
                blk::pwritev_all_cursor(&self.file, bufs, &mut cursor, run_len, host_start)?;
                cur += run_len as u64;
                remaining -= run_len;
                continue;
            }

            let l1_idx = (guest_cluster / self.l2_entries) as usize;
            let l2_idx = (guest_cluster % self.l2_entries) as usize;
            let l2_offset = self.ensure_l2_table(refcounts, l1_idx)?;
            let old_l2 = Qcow2L2(self.read_l2_entry(Some(refcounts), l2_offset, l2_idx)?);
            self.write_cluster_chunk_vectored(
                refcounts,
                l2_offset,
                l2_idx,
                old_l2,
                guest_cluster,
                in_cluster,
                bufs,
                &mut cursor,
                chunk_len,
            )?;

            cur += chunk_len as u64;
            remaining -= chunk_len;
        }
        Ok(())
    }

    fn flush_metadata(&mut self, refcounts: &mut RefcountTable) -> io::Result<()> {
        if self.sparse_tail_zero {
            let target_end = refcounts.max_allocated_end();
            let cur_len = self.file.metadata()?.len();
            if cur_len != target_end {
                self.file.set_len(target_end)?;
                refcounts.reset_preallocated_end(target_end);
            }
        }
        refcounts.flush(&self.file)?;
        let file = &self.file;
        self.l2_cache
            .flush_dirty(|off, table| blk::write_all_at_locked(file, table, off))
    }

    fn read_backing_vectored(
        &mut self,
        bufs: &mut [IoSliceMut<'_>],
        cursor: &mut BufCursor,
        len: usize,
        offset: u64,
    ) -> io::Result<()> {
        let Some(backing) = self.backing.as_mut() else {
            cursor.fill_zero(bufs, len);
            return Ok(());
        };
        let backing_size = backing.size();
        if offset >= backing_size {
            cursor.fill_zero(bufs, len);
            return Ok(());
        }
        let to_read = (backing_size - offset).min(len as u64) as usize;
        backing.read_vectored_bytes(bufs, cursor, to_read, offset)?;
        if to_read < len {
            cursor.fill_zero(bufs, len - to_read);
        }
        Ok(())
    }

    fn load_l2_table(
        &mut self,
        refcounts: Option<&mut RefcountTable>,
        l2_offset: u64,
    ) -> io::Result<&mut AlignedBuf> {
        let cluster_size = self.cluster_size as usize;
        let file = &self.file;
        self.l2_cache.get_or_load(
            l2_offset,
            || {
                let mut buf = AlignedBuf::new_zeroed(cluster_size);
                blk::read_at_zero_eof_locked(file, &mut buf, l2_offset)?;
                Ok::<_, io::Error>(buf)
            },
            |evict_off, evict_table| {
                if let Some(rc) = refcounts {
                    rc.flush(file)?;
                }
                blk::write_all_at_locked(file, evict_table, evict_off)
            },
        )
    }

    fn read_l2_entry(
        &mut self,
        refcounts: Option<&mut RefcountTable>,
        l2_offset: u64,
        l2_idx: usize,
    ) -> io::Result<u64> {
        let table = self.load_l2_table(refcounts, l2_offset)?;
        Ok(<[Bu64]>::ref_from_bytes(table).unwrap()[l2_idx].to_ne())
    }

    fn write_l2_entry(
        &mut self,
        refcounts: &mut RefcountTable,
        l2_offset: u64,
        l2_idx: usize,
        val: u64,
    ) -> io::Result<()> {
        let table = self.load_l2_table(Some(refcounts), l2_offset)?;
        <[Bu64]>::mut_from_bytes(table).unwrap()[l2_idx] = Bu64::from(val);
        self.l2_cache.mark_dirty(l2_offset);
        Ok(())
    }

    fn ensure_l2_table(&mut self, refcounts: &mut RefcountTable, l1_idx: usize) -> io::Result<u64> {
        let Some(&raw_l1) = self.l1_table.get(l1_idx) else {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "guest cluster exceeds L1 table size",
            ));
        };
        let l1_entry = Qcow2L1(raw_l1);
        let l2_offset = l1_entry.l2_offset();
        if l2_offset != 0 {
            if !l1_entry.rc1() {
                let l2_cluster = l2_offset >> self.cluster_bits;
                let rc = refcounts.get_refcount(&self.file, l2_cluster)?;
                if rc != 1 {
                    return Err(io::Error::new(
                        ErrorKind::Unsupported,
                        "shared L2 tables require copy-on-write snapshot support",
                    ));
                }
                let updated = l2_offset | QCOW2_OFLAG_COPIED;
                let raw = Bu64::from(updated);
                blk::write_all_at_locked(
                    &self.file,
                    raw.as_bytes(),
                    self.l1_table_offset + l1_idx as u64 * size_of::<Bu64>() as u64,
                )?;
                self.l1_table[l1_idx] = updated;
            }
            return Ok(l2_offset);
        }

        let new_l2_offset = refcounts.alloc_cluster(&self.file)?;
        // Persist refcount update for the new L2 cluster before L1 points to it.
        refcounts.flush(&self.file)?;
        let zeroed = AlignedBuf::new_zeroed(self.cluster_size as usize);
        blk::write_all_at_locked(&self.file, &zeroed, new_l2_offset)?;
        let file = &self.file;
        self.l2_cache.insert_with_evict(
            new_l2_offset,
            zeroed,
            false,
            |evict_off, evict_table| blk::write_all_at_locked(file, evict_table, evict_off),
        )?;

        let new_l1 = new_l2_offset | QCOW2_OFLAG_COPIED;
        let raw = Bu64::from(new_l1);
        blk::write_all_at_locked(
            &self.file,
            raw.as_bytes(),
            self.l1_table_offset + l1_idx as u64 * size_of::<Bu64>() as u64,
        )?;
        self.l1_table[l1_idx] = new_l1;
        Ok(new_l2_offset)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_cluster_chunk_vectored(
        &mut self,
        refcounts: &mut RefcountTable,
        l2_offset: u64,
        l2_idx: usize,
        old_l2: Qcow2L2,
        guest_cluster: u64,
        in_cluster: usize,
        bufs: &[IoSlice<'_>],
        cursor: &mut BufCursor,
        chunk_len: usize,
    ) -> io::Result<()> {
        let cluster_size = self.cluster_size as usize;
        let is_full_cluster = in_cluster == 0 && chunk_len == cluster_size;

        if !old_l2.compressed() {
            let std_desc = Qcow2StdDesc(old_l2.desc());
            let old_offset = std_desc.cluster_offset();
            if old_offset != 0 {
                if (old_offset & self.cluster_mask) != 0 {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "unaligned host cluster offset in L2 table",
                    ));
                }
                let unique = if old_l2.rc1() {
                    true
                } else {
                    let rc = refcounts.get_refcount(&self.file, old_offset >> self.cluster_bits)?;
                    if rc == 0 {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "allocated cluster has zero refcount",
                        ));
                    }
                    rc == 1
                };
                if unique {
                    if std_desc.zero() {
                        if is_full_cluster {
                            blk::pwritev_all_cursor(
                                &self.file, bufs, cursor, chunk_len, old_offset,
                            )?;
                        } else {
                            self.ensure_cluster_buf();
                            self.cluster_buf.fill(0);
                            cursor.copy_to_slice(
                                bufs,
                                &mut self.cluster_buf[in_cluster..in_cluster + chunk_len],
                            );
                            blk::write_all_at_locked(&self.file, &self.cluster_buf, old_offset)?;
                        }
                        return self.write_l2_entry(
                            refcounts,
                            l2_offset,
                            l2_idx,
                            old_offset | QCOW2_OFLAG_COPIED,
                        );
                    }
                    if !old_l2.rc1() {
                        self.write_l2_entry(
                            refcounts,
                            l2_offset,
                            l2_idx,
                            old_offset | QCOW2_OFLAG_COPIED,
                        )?;
                    }
                    return blk::pwritev_all_cursor(
                        &self.file,
                        bufs,
                        cursor,
                        chunk_len,
                        old_offset + in_cluster as u64,
                    );
                }
            }
        }

        if is_full_cluster {
            let new_offset = refcounts.alloc_cluster(&self.file)?;
            blk::pwritev_all_cursor(&self.file, bufs, cursor, chunk_len, new_offset)?;
            self.write_l2_entry(
                refcounts,
                l2_offset,
                l2_idx,
                new_offset | QCOW2_OFLAG_COPIED,
            )?;
            return self.release_old_cluster(refcounts, old_l2);
        }

        let is_plain_zero_or_unalloc = self.backing.is_none()
            && !old_l2.compressed()
            && Qcow2StdDesc(old_l2.desc()).cluster_offset() == 0;
        if is_plain_zero_or_unalloc {
            let (new_offset, is_virgin) = refcounts.alloc_cluster_checked(&self.file)?;
            if self.sparse_tail_zero && is_virgin {
                blk::pwritev_all_cursor(
                    &self.file,
                    bufs,
                    cursor,
                    chunk_len,
                    new_offset + in_cluster as u64,
                )?;
            } else {
                self.ensure_cluster_buf();
                self.cluster_buf.fill(0);
                cursor.copy_to_slice(
                    bufs,
                    &mut self.cluster_buf[in_cluster..in_cluster + chunk_len],
                );
                blk::write_all_at_locked(&self.file, &self.cluster_buf, new_offset)?;
            }
            self.write_l2_entry(
                refcounts,
                l2_offset,
                l2_idx,
                new_offset | QCOW2_OFLAG_COPIED,
            )?;
            return self.release_old_cluster(refcounts, old_l2);
        }

        self.populate_cluster_buf_for_rmw(old_l2, guest_cluster)?;
        cursor.copy_to_slice(
            bufs,
            &mut self.cluster_buf[in_cluster..in_cluster + chunk_len],
        );
        let new_offset = refcounts.alloc_cluster(&self.file)?;
        blk::write_all_at_locked(&self.file, &self.cluster_buf, new_offset)?;
        self.write_l2_entry(
            refcounts,
            l2_offset,
            l2_idx,
            new_offset | QCOW2_OFLAG_COPIED,
        )?;
        self.release_old_cluster(refcounts, old_l2)
    }

    fn populate_cluster_buf_for_rmw(
        &mut self,
        old_l2: Qcow2L2,
        guest_cluster: u64,
    ) -> io::Result<()> {
        self.ensure_cluster_buf();
        if old_l2.compressed() {
            self.decompress_cluster(Qcow2CmprDesc(old_l2.desc()))?;
        } else {
            let std_desc = Qcow2StdDesc(old_l2.desc());
            if std_desc.zero() {
                self.cluster_buf.fill(0);
            } else if std_desc.cluster_offset() == 0 {
                let guest_cluster_off = guest_cluster << self.cluster_bits;
                let mut tmp = mem::take(&mut self.cluster_buf);
                let len = tmp.len();
                let mut bufs = [IoSliceMut::new(&mut tmp)];
                let mut cursor = BufCursor::default();
                let res =
                    self.read_backing_vectored(&mut bufs, &mut cursor, len, guest_cluster_off);
                self.cluster_buf = tmp;
                res?;
            } else {
                blk::read_at_zero_eof_locked(
                    &self.file,
                    &mut self.cluster_buf,
                    std_desc.cluster_offset(),
                )?;
            }
        }
        Ok(())
    }

    fn release_old_cluster(
        &mut self,
        refcounts: &mut RefcountTable,
        old_l2: Qcow2L2,
    ) -> io::Result<()> {
        if old_l2.compressed() {
            let (coffset, csize) = Qcow2CmprDesc(old_l2.desc()).offset_size(self.cluster_bits);
            let first_c = coffset >> self.cluster_bits;
            let last_c = (coffset + csize - 1) >> self.cluster_bits;
            for c in first_c..=last_c {
                refcounts.update_refcount(&self.file, c, -1)?;
            }
        } else {
            let old_offset = Qcow2StdDesc(old_l2.desc()).cluster_offset();
            if old_offset != 0 {
                refcounts.update_refcount(&self.file, old_offset >> self.cluster_bits, -1)?;
            }
        }
        Ok(())
    }

    fn ensure_cluster_buf(&mut self) {
        let cluster_size = self.cluster_size as usize;
        if self.cluster_buf.len() != cluster_size {
            self.cluster_buf = AlignedBuf::new_zeroed(cluster_size);
        }
    }

    fn decompress_cluster(&mut self, desc: Qcow2CmprDesc) -> io::Result<()> {
        let (coffset, csize) = desc.offset_size(self.cluster_bits);
        let csize = csize as usize;
        if self.compressed_buf.len() < csize {
            self.compressed_buf.resize(csize, 0);
        }
        let read_len =
            blk::read_at_locked_count(&self.file, &mut self.compressed_buf[..csize], coffset)?;
        if read_len == 0 {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "compressed cluster lies past EOF",
            ));
        }

        self.ensure_cluster_buf();
        let decompressor = self
            .decompressor
            .get_or_insert_with(|| Box::new(DecompressorOxide::new()));
        decompressor.init();
        let flags = TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
        let (status, _, out_len) = core::decompress(
            decompressor,
            &self.compressed_buf[..read_len],
            &mut self.cluster_buf,
            0,
            flags,
        );
        let cluster_size = self.cluster_size as usize;
        if status != TINFLStatus::Done
            && !(status == TINFLStatus::HasMoreOutput && out_len == cluster_size)
        {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("qcow2 deflate decompression failed: {status:?}"),
            ));
        }
        if out_len < cluster_size {
            self.cluster_buf[out_len..].fill(0);
        }
        Ok(())
    }
}

fn parse_backing_format(
    file: &LockedFile,
    header_length: u32,
    backing_file_offset: u64,
    cluster_size: u64,
) -> Result<Option<String>> {
    let mut pos = header_length as u64;
    let limit = if backing_file_offset != 0 {
        backing_file_offset.min(cluster_size)
    } else {
        cluster_size
    };
    let mut backing_format = None;

    while pos + size_of::<Qcow2ExtHdr>() as u64 <= limit {
        let mut ext_hdr = Qcow2ExtHdr::new_zeroed();
        blk::read_at_zero_eof_locked(file, ext_hdr.as_mut_bytes(), pos)?;
        let ext_type = Qcow2ExtType::from(ext_hdr.magic.to_ne());
        if ext_type == Qcow2ExtType::END {
            break;
        }
        let ext_len = ext_hdr.length.to_ne() as u64;
        let data_pos = pos + size_of::<Qcow2ExtHdr>() as u64;
        let Some(data_end) = data_pos.checked_add(ext_len) else {
            return error::CorruptImage {
                reason: "header extension length overflow",
            }
            .fail();
        };
        if data_end > limit {
            return error::CorruptImage {
                reason: "header extension exceeds header cluster",
            }
            .fail();
        }
        if ext_type == Qcow2ExtType::BACKING_FILE_FORMAT {
            let mut fmt_bytes = vec![0u8; ext_len as usize];
            blk::read_exact_at_locked(file, &mut fmt_bytes, data_pos)?;
            let Ok(fmt) = String::from_utf8(fmt_bytes) else {
                return error::CorruptImage {
                    reason: "backing file format extension is not valid UTF-8",
                }
                .fail();
            };
            backing_format = Some(fmt);
        }
        let Some(padded) = ext_len.checked_next_multiple_of(8) else {
            return error::CorruptImage {
                reason: "header extension padding overflow",
            }
            .fail();
        };
        pos = data_pos + padded;
    }

    Ok(backing_format)
}

#[allow(clippy::too_many_arguments)]
fn open_backing(
    file: &LockedFile,
    overlay_path: &Path,
    header_length: u32,
    backing_file_offset: u64,
    backing_file_size: u32,
    cluster_size: u64,
    backing_format: Option<&str>,
    direct: bool,
    depth: usize,
) -> Result<Option<Backing>> {
    if backing_file_offset == 0 {
        return Ok(None);
    }
    if backing_file_size == 0 || backing_file_size > QCOW2_MAX_BACKING_FILE_SIZE {
        return error::CorruptImage {
            reason: "invalid backing file name size",
        }
        .fail();
    }
    let Some(name_end) = backing_file_offset.checked_add(backing_file_size as u64) else {
        return error::CorruptImage {
            reason: "backing file name offset overflow",
        }
        .fail();
    };
    if backing_file_offset < header_length as u64 || name_end > cluster_size {
        return error::CorruptImage {
            reason: "backing file name lies outside header cluster",
        }
        .fail();
    }

    let mut name_bytes = vec![0u8; backing_file_size as usize];
    blk::read_exact_at_locked(file, &mut name_bytes, backing_file_offset)?;
    let Ok(name) = String::from_utf8(name_bytes) else {
        return error::CorruptImage {
            reason: "backing file name is not valid UTF-8",
        }
        .fail();
    };

    let backing_path = Path::new(&name);
    let resolved = if backing_path.is_relative() {
        overlay_path
            .parent()
            .map(|parent| parent.join(backing_path))
            .unwrap_or_else(|| backing_path.to_path_buf())
    } else {
        backing_path.to_path_buf()
    };

    match backing_format {
        Some("qcow2") => {
            let img = Qcow2::open_with_depth(&resolved, true, direct, depth + 1)?;
            Ok(Some(Backing::Qcow2(Box::new(img))))
        }
        Some("raw") | None => {
            let backing_file = blk::open_locked(&resolved, true, direct)?;
            let size = backing_file
                .metadata()
                .context(error::AccessFile {
                    path: resolved.as_path(),
                })?
                .len();
            Ok(Some(Backing::Raw {
                file: backing_file,
                size,
            }))
        }
        Some(other) => error::UnsupportedBackingFormat {
            format: other.to_owned(),
        }
        .fail(),
    }
}

#[inline]
fn decode_direct_cluster_offset(
    l2_entry: Qcow2L2,
    cluster_mask: u64,
    write: bool,
) -> io::Result<Option<u64>> {
    if l2_entry.compressed() {
        return Ok(None);
    }
    let std_desc = Qcow2StdDesc(l2_entry.desc());
    if std_desc.zero() {
        return Ok(None);
    }
    let cluster_offset = std_desc.cluster_offset();
    if cluster_offset == 0 {
        return Ok(None);
    }
    if (cluster_offset & cluster_mask) != 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "unaligned host cluster offset in L2 table",
        ));
    }
    if write && !l2_entry.rc1() {
        return Ok(None);
    }
    Ok(Some(cluster_offset))
}

#[cfg(test)]
#[path = "qcow2_test.rs"]
mod tests;
