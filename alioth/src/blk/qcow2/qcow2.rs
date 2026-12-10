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
use std::io::{self, ErrorKind};
use std::mem::{self, offset_of};
use std::os::unix::fs::FileExt;
use std::path::Path;

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
use miniz_oxide::inflate::core::{self, DecompressorOxide};
use snafu::ResultExt;
use zerocopy::{FromZeros, IntoBytes};

use crate::blk::qcow2::cache::TableCache;
use crate::blk::qcow2::refcount::RefcountTable;
use crate::blk::{self, LockedFile, Result, SECTOR_SIZE, error};
use crate::utils::endian::Bu64;

const L2_CACHE_CAPACITY: usize = 64;
const MAX_BACKING_DEPTH: usize = 16;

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

    fn read_bytes(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        match self {
            Backing::Raw { file, .. } => blk::read_at_zero_eof(file, buf, offset),
            Backing::Qcow2(img) => img.read_bytes(buf, offset),
        }
    }
}

struct Qcow2Inner {
    file: LockedFile,
    version: u32,
    cluster_bits: u32,
    cluster_size: u64,
    cluster_mask: u64,
    virtual_size: u64,
    l1_table_offset: u64,
    l1_table: Vec<u64>,
    l2_entries: u64,
    l2_cache: TableCache<Box<[Bu64]>>,
    backing: Option<Backing>,
    decompressor: Option<Box<DecompressorOxide>>,
    cluster_buf: Vec<u8>,
    compressed_buf: Vec<u8>,
}

pub struct Qcow2 {
    inner: Qcow2Inner,
    refcounts: Option<RefcountTable>,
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
        Self::open_with_depth(path, readonly, 0)
    }

    fn open_with_depth(path: &Path, readonly: bool, depth: usize) -> Result<Self> {
        if depth > MAX_BACKING_DEPTH {
            return error::BackingDepthExceeded {
                depth: MAX_BACKING_DEPTH,
            }
            .fail();
        }

        let file = blk::open_locked(path, readonly)?;
        let mut hdr = Qcow2Hdr::new_zeroed();
        file.read_exact_at(&mut hdr.as_mut_bytes()[..QCOW2_V2_HDR_SIZE], 0)?;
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
            file.read_exact_at(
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
                file.read_exact_at(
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
                file.write_all_at(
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
            blk::read_at_zero_eof(&file, raw.as_mut_bytes(), l1_table_offset)?;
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

        let refcounts = if readonly {
            None
        } else {
            Some(RefcountTable::load(
                &file,
                hdr.refcount_table_offset.to_ne(),
                hdr.refcount_table_clusters.to_ne(),
                cluster_bits,
                refcount_order,
            )?)
        };

        Ok(Self {
            inner: Qcow2Inner {
                file,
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
                cluster_buf: Vec::new(),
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

    pub fn file(&self) -> &File {
        &self.inner.file
    }

    /// Translates a guest I/O range `[guest_offset, guest_offset + len)` to a
    /// direct host file offset if it lies wholly within a single standard
    /// allocated cluster that can be accessed directly (without decompression,
    /// backing fallback, COW, or cluster allocation).
    pub fn map_single_cluster(
        &mut self,
        guest_offset: u64,
        len: usize,
        write: bool,
    ) -> io::Result<Option<u64>> {
        self.inner.map_single_cluster(guest_offset, len, write)
    }

    /// Reads `buf.len()` bytes at guest `offset`, zero-padding an unaligned
    /// trailing sector past `virtual_size` (matching raw virtio-blk behavior).
    pub fn read_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.inner.read_at(buf, offset)
    }

    fn read_bytes(&mut self, dst: &mut [u8], cur: u64) -> io::Result<()> {
        self.inner.read_bytes(dst, cur)
    }

    pub fn write_at(&mut self, src: &[u8], cur: u64) -> io::Result<()> {
        let Some(refcounts) = self.refcounts.as_mut() else {
            return Err(ErrorKind::PermissionDenied.into());
        };
        self.inner.write_at(refcounts, src, cur)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.inner.file.sync_data()
    }
}

impl Qcow2Inner {
    fn map_single_cluster(
        &mut self,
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
        let in_cluster = guest_offset & self.cluster_mask;
        if in_cluster + len as u64 > self.cluster_size {
            return Ok(None);
        }
        let guest_cluster = guest_offset >> self.cluster_bits;
        let l1_idx = (guest_cluster / self.l2_entries) as usize;
        let l2_idx = (guest_cluster % self.l2_entries) as usize;
        let l1_entry = Qcow2L1(self.l1_table.get(l1_idx).copied().unwrap_or(0));
        let l2_offset = l1_entry.l2_offset();
        if l2_offset == 0 {
            return Ok(None);
        }
        let l2_entry = Qcow2L2(self.read_l2_entry(l2_offset, l2_idx)?);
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
        if (cluster_offset & self.cluster_mask) != 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "unaligned host cluster offset in L2 table",
            ));
        }
        if write && !l2_entry.rc1() {
            return Ok(None);
        }
        Ok(Some(cluster_offset + in_cluster))
    }

    fn read_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        if offset >= self.virtual_size {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let avail = (self.virtual_size - offset).min(buf.len() as u64) as usize;
        if buf.len() - avail >= SECTOR_SIZE {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        buf[avail..].fill(0);
        self.read_bytes(&mut buf[..avail], offset)
    }

    /// Reads `buf.len()` bytes starting at guest `offset`, assuming the caller
    /// already bounded the range against `virtual_size`.
    fn read_bytes(&mut self, mut dst: &mut [u8], mut cur: u64) -> io::Result<()> {
        while !dst.is_empty() {
            let guest_cluster = cur >> self.cluster_bits;
            let in_cluster = (cur & self.cluster_mask) as usize;
            let chunk_len = dst.len().min(self.cluster_size as usize - in_cluster);
            let (chunk, rest) = dst.split_at_mut(chunk_len);

            let l1_idx = (guest_cluster / self.l2_entries) as usize;
            let l2_idx = (guest_cluster % self.l2_entries) as usize;
            let l1_entry = Qcow2L1(self.l1_table.get(l1_idx).copied().unwrap_or(0));
            let l2_offset = l1_entry.l2_offset();

            if l2_offset == 0 {
                self.read_backing(chunk, cur)?;
            } else {
                let l2_entry = Qcow2L2(self.read_l2_entry(l2_offset, l2_idx)?);
                if l2_entry.compressed() {
                    self.decompress_cluster(Qcow2CmprDesc(l2_entry.desc()))?;
                    chunk.copy_from_slice(&self.cluster_buf[in_cluster..in_cluster + chunk_len]);
                } else {
                    let std_desc = Qcow2StdDesc(l2_entry.desc());
                    let cluster_offset = std_desc.cluster_offset();
                    if std_desc.zero() {
                        chunk.fill(0);
                    } else if !l2_entry.rc1() && cluster_offset == 0 {
                        self.read_backing(chunk, cur)?;
                    } else {
                        if (cluster_offset & self.cluster_mask) != 0 {
                            return Err(io::Error::new(
                                ErrorKind::InvalidData,
                                "unaligned host cluster offset in L2 table",
                            ));
                        }
                        blk::read_at_zero_eof(
                            &self.file,
                            chunk,
                            cluster_offset + in_cluster as u64,
                        )?;
                    }
                }
            }

            cur += chunk_len as u64;
            dst = rest;
        }
        Ok(())
    }

    fn write_at(
        &mut self,
        refcounts: &mut RefcountTable,
        mut src: &[u8],
        mut cur: u64,
    ) -> io::Result<()> {
        if src.is_empty() {
            return Ok(());
        }
        let capacity_bytes = self
            .virtual_size
            .div_ceil(SECTOR_SIZE as u64)
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
        if cur
            .checked_add(src.len() as u64)
            .is_none_or(|end| end > capacity_bytes)
        {
            return Err(ErrorKind::InvalidInput.into());
        }

        while !src.is_empty() {
            let guest_cluster = cur >> self.cluster_bits;
            let in_cluster = (cur & self.cluster_mask) as usize;
            let chunk_len = src.len().min(self.cluster_size as usize - in_cluster);
            let (chunk, rest) = src.split_at(chunk_len);

            let l1_idx = (guest_cluster / self.l2_entries) as usize;
            let l2_idx = (guest_cluster % self.l2_entries) as usize;
            let l2_offset = self.ensure_l2_table(refcounts, l1_idx)?;
            let old_l2 = Qcow2L2(self.read_l2_entry(l2_offset, l2_idx)?);

            self.write_cluster_chunk(
                refcounts,
                l2_offset,
                l2_idx,
                old_l2,
                guest_cluster,
                in_cluster,
                chunk,
            )?;

            cur += chunk_len as u64;
            src = rest;
        }
        Ok(())
    }

    fn read_backing(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let Some(backing) = self.backing.as_mut() else {
            buf.fill(0);
            return Ok(());
        };
        let backing_size = backing.size();
        if offset >= backing_size {
            buf.fill(0);
            return Ok(());
        }
        let to_read = (backing_size - offset).min(buf.len() as u64) as usize;
        backing.read_bytes(&mut buf[..to_read], offset)?;
        buf[to_read..].fill(0);
        Ok(())
    }

    fn read_l2_entry(&mut self, l2_offset: u64, l2_idx: usize) -> io::Result<u64> {
        let l2_entries = self.l2_entries as usize;
        let file = &self.file;
        let table = self.l2_cache.get_or_load(l2_offset, || {
            let mut buf = vec![Bu64::new_zeroed(); l2_entries].into_boxed_slice();
            blk::read_at_zero_eof(file, buf.as_mut_bytes(), l2_offset)?;
            Ok::<_, io::Error>(buf)
        })?;
        Ok(table[l2_idx].to_ne())
    }

    fn write_l2_entry(&mut self, l2_offset: u64, l2_idx: usize, val: u64) -> io::Result<()> {
        let raw = Bu64::from(val);
        self.file.write_all_at(
            raw.as_bytes(),
            l2_offset + l2_idx as u64 * size_of::<Bu64>() as u64,
        )?;
        if let Some(table) = self.l2_cache.get_mut(l2_offset) {
            table[l2_idx] = raw;
        }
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
                self.file.write_all_at(
                    raw.as_bytes(),
                    self.l1_table_offset + l1_idx as u64 * size_of::<Bu64>() as u64,
                )?;
                self.l1_table[l1_idx] = updated;
            }
            return Ok(l2_offset);
        }

        let new_l2_offset = refcounts.alloc_cluster(&self.file)?;
        let zeroed = vec![Bu64::new_zeroed(); self.l2_entries as usize].into_boxed_slice();
        self.file.write_all_at(zeroed.as_bytes(), new_l2_offset)?;
        self.l2_cache.insert(new_l2_offset, zeroed);

        let new_l1 = new_l2_offset | QCOW2_OFLAG_COPIED;
        let raw = Bu64::from(new_l1);
        self.file.write_all_at(
            raw.as_bytes(),
            self.l1_table_offset + l1_idx as u64 * size_of::<Bu64>() as u64,
        )?;
        self.l1_table[l1_idx] = new_l1;
        Ok(new_l2_offset)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_cluster_chunk(
        &mut self,
        refcounts: &mut RefcountTable,
        l2_offset: u64,
        l2_idx: usize,
        old_l2: Qcow2L2,
        guest_cluster: u64,
        in_cluster: usize,
        chunk: &[u8],
    ) -> io::Result<()> {
        let cluster_size = self.cluster_size as usize;
        let is_full_cluster = in_cluster == 0 && chunk.len() == cluster_size;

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
                        // Preallocated zero cluster: overwrite full cluster and clear zero bit.
                        if is_full_cluster {
                            self.file.write_all_at(chunk, old_offset)?;
                        } else {
                            self.ensure_cluster_buf();
                            self.cluster_buf.fill(0);
                            self.cluster_buf[in_cluster..in_cluster + chunk.len()]
                                .copy_from_slice(chunk);
                            self.file.write_all_at(&self.cluster_buf, old_offset)?;
                        }
                        return self.write_l2_entry(
                            l2_offset,
                            l2_idx,
                            old_offset | QCOW2_OFLAG_COPIED,
                        );
                    }
                    if !old_l2.rc1() {
                        self.write_l2_entry(l2_offset, l2_idx, old_offset | QCOW2_OFLAG_COPIED)?;
                    }
                    return self
                        .file
                        .write_all_at(chunk, old_offset + in_cluster as u64);
                }
            }
        }

        // Allocate a fresh host cluster (unallocated, plain zero, compressed, or shared COW).
        if !is_full_cluster {
            self.ensure_cluster_buf();
            if old_l2.compressed() {
                self.decompress_cluster(Qcow2CmprDesc(old_l2.desc()))?;
            } else {
                let std_desc = Qcow2StdDesc(old_l2.desc());
                if std_desc.zero() {
                    self.cluster_buf.fill(0);
                } else if std_desc.cluster_offset() == 0 {
                    let guest_cluster_off = guest_cluster << self.cluster_bits;
                    // Read backing data for the entire cluster; avoid aliasing `self.cluster_buf`.
                    let mut tmp = mem::take(&mut self.cluster_buf);
                    let res = self.read_backing(&mut tmp, guest_cluster_off);
                    self.cluster_buf = tmp;
                    res?;
                } else {
                    blk::read_at_zero_eof(
                        &self.file,
                        &mut self.cluster_buf,
                        std_desc.cluster_offset(),
                    )?;
                }
            }
            self.cluster_buf[in_cluster..in_cluster + chunk.len()].copy_from_slice(chunk);
        }

        let new_offset = refcounts.alloc_cluster(&self.file)?;
        if is_full_cluster {
            self.file.write_all_at(chunk, new_offset)?;
        } else {
            self.file.write_all_at(&self.cluster_buf, new_offset)?;
        }
        self.write_l2_entry(l2_offset, l2_idx, new_offset | QCOW2_OFLAG_COPIED)?;

        // Release old host cluster reference(s) now that L2 points to the new cluster.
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
            self.cluster_buf.resize(cluster_size, 0);
        }
    }

    fn decompress_cluster(&mut self, desc: Qcow2CmprDesc) -> io::Result<()> {
        let (coffset, csize) = desc.offset_size(self.cluster_bits);
        let csize = csize as usize;
        if self.compressed_buf.len() < csize {
            self.compressed_buf.resize(csize, 0);
        }
        let mut read_len = 0;
        while read_len < csize {
            let Some(pos) = coffset.checked_add(read_len as u64) else {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "compressed cluster offset overflow",
                ));
            };
            match self
                .file
                .read_at(&mut self.compressed_buf[read_len..csize], pos)
            {
                Ok(0) => break,
                Ok(n) => read_len += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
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
    file: &File,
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
        blk::read_at_zero_eof(file, ext_hdr.as_mut_bytes(), pos)?;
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
            file.read_exact_at(&mut fmt_bytes, data_pos)?;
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
    file: &File,
    overlay_path: &Path,
    header_length: u32,
    backing_file_offset: u64,
    backing_file_size: u32,
    cluster_size: u64,
    backing_format: Option<&str>,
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
    file.read_exact_at(&mut name_bytes, backing_file_offset)?;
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
            let img = Qcow2::open_with_depth(&resolved, true, depth + 1)?;
            Ok(Some(Backing::Qcow2(Box::new(img))))
        }
        Some("raw") | None => {
            let backing_file = blk::open_locked(&resolved, true)?;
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

#[cfg(test)]
#[path = "qcow2_test.rs"]
mod tests;
