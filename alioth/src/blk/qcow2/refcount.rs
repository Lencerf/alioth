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

use std::io::{self, ErrorKind};
use std::mem::offset_of;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;

#[cfg(target_os = "linux")]
use libc::off_t;
use zerocopy::{FromZeros, IntoBytes};

use crate::blk::qcow2::cache::TableCache;
use crate::blk::qcow2::format::{
    QCOW2_MAX_HOST_OFFSET, QCOW2_MAX_REFCOUNT_TABLE_BYTES, QCOW2_REFCOUNT_TABLE_OFFSET_MASK,
    Qcow2Hdr,
};
use crate::blk::{self, AlignedBuf, LockedFile, Result, error};
use crate::utils::endian::Bu64;

const REFCOUNT_BLOCK_CACHE_CAPACITY: usize = 16;

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Preallocator {
    end: u64,
    chunk: u64,
    supported: bool,
    alloc_events: u64,
}

#[cfg(target_os = "linux")]
impl Preallocator {
    fn new(file_len: u64, cluster_size: u64, supported: bool) -> Self {
        Self {
            end: file_len,
            chunk: (1 << 20).max(cluster_size.saturating_mul(4)),
            supported,
            alloc_events: 0,
        }
    }

    fn reset(&mut self, len: u64) {
        self.end = len;
    }

    fn maybe_preallocate(&mut self, file: &LockedFile, count: u64, end: u64) {
        self.alloc_events = self.alloc_events.saturating_add(count);
        if self.supported && self.alloc_events >= 4 && end > self.end {
            let start = self.end;
            let needed = end - start;
            let chunk = needed.max(self.chunk);
            if let (Ok(off), Ok(len)) = (off_t::try_from(start), off_t::try_from(chunk)) {
                // Preallocate unwritten extents so concurrent O_DIRECT writes do
                // not serialize on exclusive inode extending locks.
                let ret = unsafe { libc::fallocate(file.as_raw_fd(), 0, off, len) };
                if ret == 0 {
                    self.end = start.saturating_add(chunk);
                    self.chunk = self.chunk.saturating_mul(2).min(16 << 20);
                } else {
                    self.supported = false;
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
struct Preallocator;

#[cfg(not(target_os = "linux"))]
impl Preallocator {
    fn new(_file_len: u64, _cluster_size: u64, _supported: bool) -> Self {
        Self
    }

    fn reset(&mut self, _len: u64) {}

    fn maybe_preallocate(&mut self, _file: &LockedFile, _count: u64, _end: u64) {}
}

#[derive(Debug)]
pub(super) struct RefcountTable {
    table: Vec<u64>,
    table_offset: u64,
    table_clusters: u32,
    cluster_bits: u32,
    cluster_size: u64,
    refcount_order: u32,
    rb_entries: u64,
    max_refcount: u64,
    cache: TableCache<AlignedBuf>,
    free_cluster_index: u64,
    virgin_offset: u64,
    max_allocated_end: u64,
    prealloc: Preallocator,
}

impl RefcountTable {
    pub(super) fn load(
        file: &LockedFile,
        file_len: u64,
        sparse_tail_zero: bool,
        table_offset: u64,
        table_clusters: u32,
        cluster_bits: u32,
        refcount_order: u32,
    ) -> Result<Self> {
        let cluster_size = 1u64 << cluster_bits;
        let cluster_mask = cluster_size - 1;
        if table_clusters == 0 || table_offset == 0 || (table_offset & cluster_mask) != 0 {
            return error::CorruptImage {
                reason: "invalid refcount table offset or size",
            }
            .fail();
        }
        let Some(table_bytes) = (table_clusters as u64).checked_mul(cluster_size) else {
            return error::CorruptImage {
                reason: "refcount table byte size overflow",
            }
            .fail();
        };
        if table_bytes > QCOW2_MAX_REFCOUNT_TABLE_BYTES {
            return error::CorruptImage {
                reason: "refcount table exceeds maximum size",
            }
            .fail();
        }
        let entries = (table_bytes / size_of::<Bu64>() as u64) as usize;
        let mut raw = vec![Bu64::new_zeroed(); entries];
        blk::read_at_zero_eof_locked(file, raw.as_mut_bytes(), table_offset)?;

        let mut table = Vec::with_capacity(entries);
        for entry in raw {
            let val = entry.to_ne();
            if val != 0
                && ((val & !QCOW2_REFCOUNT_TABLE_OFFSET_MASK) != 0 || (val & cluster_mask) != 0)
            {
                return error::CorruptImage {
                    reason: "unaligned or invalid refcount table entry",
                }
                .fail();
            }
            table.push(val);
        }

        if table.first().copied().unwrap_or(0) == 0 {
            return error::CorruptImage {
                reason: "missing initial refcount block",
            }
            .fail();
        }

        let rb_entries = (cluster_size * 8) >> refcount_order;
        let max_refcount = if refcount_order == 6 {
            u64::MAX
        } else {
            (1u64 << (1u32 << refcount_order)) - 1
        };

        Ok(Self {
            table,
            table_offset,
            table_clusters,
            cluster_bits,
            cluster_size,
            refcount_order,
            rb_entries,
            max_refcount,
            cache: TableCache::new(REFCOUNT_BLOCK_CACHE_CAPACITY),
            free_cluster_index: 1,
            virgin_offset: file_len.next_multiple_of(cluster_size),
            max_allocated_end: file_len,
            prealloc: Preallocator::new(file_len, cluster_size, sparse_tail_zero),
        })
    }

    pub(super) fn max_allocated_end(&self) -> u64 {
        self.max_allocated_end
    }

    pub(super) fn reset_preallocated_end(&mut self, len: u64) {
        self.prealloc.reset(len);
    }

    fn mark_allocated(&mut self, file: &LockedFile, offset: u64, count: u64) -> bool {
        let is_virgin = offset >= self.virgin_offset;
        let end = offset.saturating_add(count.saturating_mul(self.cluster_size));
        if end > self.virgin_offset {
            self.virgin_offset = end;
        }
        if end > self.max_allocated_end {
            self.max_allocated_end = end;
        }
        self.prealloc.maybe_preallocate(file, count, end);
        is_virgin
    }

    #[cfg(test)]
    pub(super) fn table_clusters(&self) -> u32 {
        self.table_clusters
    }

    #[cfg(test)]
    pub(super) fn dirty_block_count(&self) -> usize {
        self.cache.dirty_count()
    }

    pub(super) fn flush(&mut self, file: &LockedFile) -> io::Result<()> {
        self.cache
            .flush_dirty(|off, buf| blk::write_all_at_locked(file, buf, off))
    }

    fn load_block(&mut self, file: &LockedFile, rb_offset: u64) -> io::Result<&mut [u8]> {
        let cluster_size = self.cluster_size as usize;
        let block = self.cache.get_or_load(
            rb_offset,
            || {
                let mut buf = AlignedBuf::new_zeroed(cluster_size);
                blk::read_at_zero_eof_locked(file, &mut buf, rb_offset)?;
                Ok::<_, io::Error>(buf)
            },
            |evict_off, evict_buf| blk::write_all_at_locked(file, evict_buf, evict_off),
        )?;
        Ok(block.as_mut())
    }

    pub(super) fn get_refcount(
        &mut self,
        file: &LockedFile,
        cluster_index: u64,
    ) -> io::Result<u64> {
        let rt_idx = (cluster_index / self.rb_entries) as usize;
        let rb_idx = (cluster_index % self.rb_entries) as usize;
        let Some(&rb_offset) = self.table.get(rt_idx) else {
            return Ok(0);
        };
        if rb_offset == 0 {
            return Ok(0);
        }
        let order = self.refcount_order;
        let block = self.load_block(file, rb_offset)?;
        Ok(read_entry(block, rb_idx, order))
    }

    /// Adjusts the reference count of `cluster_index` by `delta` in the
    /// writeback refcount block cache.
    pub(super) fn update_refcount(
        &mut self,
        file: &LockedFile,
        cluster_index: u64,
        delta: i64,
    ) -> io::Result<u64> {
        let rt_idx = (cluster_index / self.rb_entries) as usize;
        let rb_idx = (cluster_index % self.rb_entries) as usize;
        let rb_offset = self.table.get(rt_idx).copied().unwrap_or(0);
        if rb_offset == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "refcount block missing for cluster refcount update",
            ));
        }
        let order = self.refcount_order;
        let max_rc = self.max_refcount;
        let block = self.load_block(file, rb_offset)?;
        let old_rc = read_entry(block, rb_idx, order);
        let new_rc = if delta >= 0 {
            let add = delta as u64;
            let Some(sum) = old_rc.checked_add(add) else {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "qcow2 refcount overflow",
                ));
            };
            if sum > max_rc {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "qcow2 refcount exceeds refcount_bits limit",
                ));
            }
            sum
        } else {
            let sub = delta.unsigned_abs();
            let Some(diff) = old_rc.checked_sub(sub) else {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "qcow2 refcount underflow",
                ));
            };
            diff
        };
        write_entry(block, rb_idx, order, new_rc);
        self.cache.mark_dirty(rb_offset);
        if new_rc == 0 && cluster_index > 0 && cluster_index < self.free_cluster_index {
            self.free_cluster_index = cluster_index;
        }
        Ok(new_rc)
    }

    /// Allocates a single free host cluster, sets its refcount to 1 in the
    /// writeback refcount block cache, and returns its host byte offset.
    pub(super) fn alloc_cluster(&mut self, file: &LockedFile) -> io::Result<u64> {
        self.alloc_cluster_checked(file).map(|(off, _)| off)
    }

    /// Like [`Self::alloc_cluster`], and also returns `true` when the allocated
    /// cluster lies strictly at or past the high-water virgin offset (never
    /// previously written in this file).
    pub(super) fn alloc_cluster_checked(&mut self, file: &LockedFile) -> io::Result<(u64, bool)> {
        let mut c = self.free_cluster_index.max(1);
        loop {
            let Some(host_off) = c.checked_shl(self.cluster_bits) else {
                return Err(io::Error::other("qcow2 host cluster offset overflow"));
            };
            if host_off >= QCOW2_MAX_HOST_OFFSET {
                return Err(io::Error::other("qcow2 image exceeded maximum host offset"));
            }
            let rt_idx = (c / self.rb_entries) as usize;
            let rb_idx = (c % self.rb_entries) as usize;

            if rt_idx >= self.table.len() {
                self.grow_table(file, rt_idx)?;
                c = self.free_cluster_index.max(1);
                continue;
            }

            let rb_offset = self.table[rt_idx];
            if rb_offset == 0 {
                return self.alloc_in_new_block(file, rt_idx);
            }

            let order = self.refcount_order;
            let rb_entries_u64 = self.rb_entries;
            let rb_entries = rb_entries_u64 as usize;
            let cluster_bits = self.cluster_bits;
            let block = self.load_block(file, rb_offset)?;
            if let Some(free_idx) = (rb_idx..rb_entries).find(|&i| read_entry(block, i, order) == 0)
            {
                let alloc_c = rt_idx as u64 * rb_entries_u64 + free_idx as u64;
                let Some(alloc_off) = alloc_c.checked_shl(cluster_bits) else {
                    return Err(io::Error::other("qcow2 host cluster offset overflow"));
                };
                if alloc_off >= QCOW2_MAX_HOST_OFFSET {
                    return Err(io::Error::other("qcow2 image exceeded maximum host offset"));
                }
                write_entry(block, free_idx, order, 1);
                self.cache.mark_dirty(rb_offset);
                self.free_cluster_index = alloc_c + 1;
                let is_virgin = self.mark_allocated(file, alloc_off, 1);
                return Ok((alloc_off, is_virgin));
            }

            c = (rt_idx as u64 + 1) * self.rb_entries;
        }
    }

    /// Allocates `count` physically contiguous free host clusters if available
    /// directly in the active refcount block, returning the first host byte
    /// offset or `None` if a contiguous run is not immediately available.
    #[cfg(target_os = "linux")]
    pub(super) fn alloc_contiguous_clusters(
        &mut self,
        file: &LockedFile,
        count: usize,
    ) -> io::Result<Option<u64>> {
        if count == 0 {
            return Ok(None);
        }
        if count == 1 {
            return self.alloc_cluster(file).map(Some);
        }
        let c = self.free_cluster_index.max(1);
        let rt_idx = (c / self.rb_entries) as usize;
        let rb_idx = (c % self.rb_entries) as usize;
        if rt_idx >= self.table.len() {
            return Ok(None);
        }
        let rb_offset = self.table[rt_idx];
        if rb_offset == 0 {
            return Ok(None);
        }
        let rb_entries = self.rb_entries as usize;
        let Some(end_idx) = rb_idx.checked_add(count) else {
            return Ok(None);
        };
        if end_idx > rb_entries {
            return Ok(None);
        }
        let Some(end_off) = (c + count as u64).checked_shl(self.cluster_bits) else {
            return Ok(None);
        };
        if end_off >= QCOW2_MAX_HOST_OFFSET {
            return Ok(None);
        }
        let order = self.refcount_order;
        let cluster_bits = self.cluster_bits;
        let block = self.load_block(file, rb_offset)?;
        if !(rb_idx..end_idx).all(|i| read_entry(block, i, order) == 0) {
            return Ok(None);
        }
        for i in rb_idx..end_idx {
            write_entry(block, i, order, 1);
        }
        self.cache.mark_dirty(rb_offset);
        self.free_cluster_index = c + count as u64;
        let alloc_off = c << cluster_bits;
        self.mark_allocated(file, alloc_off, count as u64);
        Ok(Some(alloc_off))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn free_clusters(
        &mut self,
        file: &LockedFile,
        host_offset: u64,
        count: usize,
    ) -> io::Result<()> {
        let first = host_offset >> self.cluster_bits;
        for i in 0..count as u64 {
            self.update_refcount(file, first + i, -1)?;
        }
        Ok(())
    }

    /// Allocates a new refcount block for `table[rt_idx] == 0` and immediately
    /// allocates one data/metadata cluster from it.
    fn alloc_in_new_block(&mut self, file: &LockedFile, rt_idx: usize) -> io::Result<(u64, bool)> {
        let block_start = rt_idx as u64 * self.rb_entries;
        let rb_cluster = block_start.max(1);
        let data_cluster = rb_cluster + 1;
        let Some(data_off) = data_cluster.checked_shl(self.cluster_bits) else {
            return Err(io::Error::other("qcow2 host cluster offset overflow"));
        };
        if data_off >= QCOW2_MAX_HOST_OFFSET {
            return Err(io::Error::other("qcow2 image exceeded maximum host offset"));
        }

        let rb_offset = rb_cluster << self.cluster_bits;
        let mut block = AlignedBuf::new_zeroed(self.cluster_size as usize);
        write_entry(
            &mut block,
            (rb_cluster - block_start) as usize,
            self.refcount_order,
            1,
        );
        write_entry(
            &mut block,
            (data_cluster - block_start) as usize,
            self.refcount_order,
            1,
        );
        blk::write_all_at_locked(file, &block, rb_offset)?;
        self.cache
            .insert_with_evict(rb_offset, block, false, |evict_off, evict_buf| {
                blk::write_all_at_locked(file, evict_buf, evict_off)
            })?;

        self.table[rt_idx] = rb_offset;
        let entry = Bu64::from(rb_offset);
        blk::write_all_at_locked(
            file,
            entry.as_bytes(),
            self.table_offset + rt_idx as u64 * size_of::<Bu64>() as u64,
        )?;
        self.free_cluster_index = data_cluster + 1;
        self.mark_allocated(file, rb_offset, 1);
        let is_virgin = self.mark_allocated(file, data_off, 1);
        Ok((data_off, is_virgin))
    }

    /// Relocates and expands the refcount table so it covers at least
    /// `required_rt_idx`, freeing the old refcount table clusters afterward.
    fn grow_table(&mut self, file: &LockedFile, required_rt_idx: usize) -> io::Result<()> {
        self.flush(file)?;
        let entries_per_cluster = (self.cluster_size / size_of::<Bu64>() as u64) as usize;
        let old_rt_entries = self.table.len();
        let old_rt_offset = self.table_offset;
        let old_rt_clusters = self.table_clusters;
        let first_free_cluster = old_rt_entries as u64 * self.rb_entries;

        let min_entries = (required_rt_idx + 1).max(old_rt_entries + 1);
        let mut new_rt_clusters = (old_rt_clusters as u64)
            .saturating_mul(2)
            .max((min_entries as u64).div_ceil(entries_per_cluster as u64));

        let new_rb_count = loop {
            let Some(new_rt_bytes) = new_rt_clusters.checked_mul(self.cluster_size) else {
                return Err(io::Error::other("qcow2 refcount table size overflow"));
            };
            if new_rt_bytes > QCOW2_MAX_REFCOUNT_TABLE_BYTES {
                return Err(io::Error::other(
                    "qcow2 refcount table exceeds maximum size",
                ));
            }
            // `k` refcount blocks must cover `new_rt_clusters + k` clusters.
            let k = new_rt_clusters.div_ceil(self.rb_entries - 1).max(1);
            let needed_entries = old_rt_entries as u64 + k;
            let new_rt_entries = new_rt_clusters * entries_per_cluster as u64;
            if new_rt_entries >= needed_entries {
                break k;
            }
            new_rt_clusters = needed_entries.div_ceil(entries_per_cluster as u64);
        };

        let total_new_clusters = new_rt_clusters + new_rb_count;
        let Some(end_off) =
            (first_free_cluster + total_new_clusters).checked_mul(self.cluster_size)
        else {
            return Err(io::Error::other("qcow2 refcount table offset overflow"));
        };
        if end_off > QCOW2_MAX_HOST_OFFSET {
            return Err(io::Error::other("qcow2 image exceeded maximum host offset"));
        }

        let new_rt_entries = (new_rt_clusters * entries_per_cluster as u64) as usize;
        let mut new_table = vec![0u64; new_rt_entries];
        new_table[..old_rt_entries].copy_from_slice(&self.table);

        // Write the new refcount blocks covering the new refcount table and themselves.
        for i in 0..new_rb_count {
            let rb_cluster = first_free_cluster + new_rt_clusters + i;
            let rb_offset = rb_cluster << self.cluster_bits;
            new_table[old_rt_entries + i as usize] = rb_offset;

            let mut block = AlignedBuf::new_zeroed(self.cluster_size as usize);
            let block_start = (old_rt_entries as u64 + i) * self.rb_entries;
            let used_end =
                (first_free_cluster + total_new_clusters).min(block_start + self.rb_entries);
            for c in block_start..used_end {
                write_entry(
                    &mut block,
                    (c - block_start) as usize,
                    self.refcount_order,
                    1,
                );
            }
            blk::write_all_at_locked(file, &block, rb_offset)?;
            self.cache
                .insert_with_evict(rb_offset, block, false, |evict_off, evict_buf| {
                    blk::write_all_at_locked(file, evict_buf, evict_off)
                })?;
        }

        // Write the new refcount table contiguously starting at `first_free_cluster`.
        let new_rt_offset = first_free_cluster << self.cluster_bits;
        let raw_table: Vec<Bu64> = new_table.iter().copied().map(Bu64::from).collect();
        blk::write_all_at_locked(file, raw_table.as_bytes(), new_rt_offset)?;

        // Update refcount_table_offset and refcount_table_clusters in the header.
        const RT_OFFSET_POS: u64 = offset_of!(Qcow2Hdr, refcount_table_offset) as u64;
        const _: () = assert!(
            offset_of!(Qcow2Hdr, refcount_table_offset) + 8
                == offset_of!(Qcow2Hdr, refcount_table_clusters)
        );
        let mut hdr_patch = [0u8; 12];
        hdr_patch[..8].copy_from_slice(&new_rt_offset.to_be_bytes());
        hdr_patch[8..12].copy_from_slice(&(new_rt_clusters as u32).to_be_bytes());
        blk::write_all_at_locked(file, &hdr_patch, RT_OFFSET_POS)?;

        self.table = new_table;
        self.table_offset = new_rt_offset;
        self.table_clusters = new_rt_clusters as u32;
        self.free_cluster_index = first_free_cluster + total_new_clusters;
        self.mark_allocated(file, new_rt_offset, total_new_clusters);

        // Release old refcount table clusters so they are not leaked.
        let old_first = old_rt_offset >> self.cluster_bits;
        for c in old_first..old_first + old_rt_clusters as u64 {
            self.update_refcount(file, c, -1)?;
        }
        Ok(())
    }
}

pub(super) fn read_entry(block: &[u8], idx: usize, order: u32) -> u64 {
    match order {
        0 => ((block[idx / 8] >> (idx % 8)) & 0x1) as u64,
        1 => ((block[idx / 4] >> ((idx % 4) * 2)) & 0x3) as u64,
        2 => ((block[idx / 2] >> ((idx % 2) * 4)) & 0xf) as u64,
        3 => block[idx] as u64,
        4 => u16::from_be_bytes([block[idx * 2], block[idx * 2 + 1]]) as u64,
        5 => {
            let off = idx * 4;
            u32::from_be_bytes(block[off..off + 4].try_into().unwrap()) as u64
        }
        6 => {
            let off = idx * 8;
            u64::from_be_bytes(block[off..off + 8].try_into().unwrap())
        }
        _ => unreachable!("validated refcount_order {order}"),
    }
}

pub(super) fn write_entry(block: &mut [u8], idx: usize, order: u32, val: u64) -> (usize, usize) {
    match order {
        0 => {
            let off = idx / 8;
            let shift = idx % 8;
            block[off] = (block[off] & !(1 << shift)) | (((val as u8) & 1) << shift);
            (off, 1)
        }
        1 => {
            let off = idx / 4;
            let shift = (idx % 4) * 2;
            block[off] = (block[off] & !(0x3 << shift)) | (((val as u8) & 0x3) << shift);
            (off, 1)
        }
        2 => {
            let off = idx / 2;
            let shift = (idx % 2) * 4;
            block[off] = (block[off] & !(0xf << shift)) | (((val as u8) & 0xf) << shift);
            (off, 1)
        }
        3 => {
            block[idx] = val as u8;
            (idx, 1)
        }
        4 => {
            let off = idx * 2;
            block[off..off + 2].copy_from_slice(&(val as u16).to_be_bytes());
            (off, 2)
        }
        5 => {
            let off = idx * 4;
            block[off..off + 4].copy_from_slice(&(val as u32).to_be_bytes());
            (off, 4)
        }
        6 => {
            let off = idx * 8;
            block[off..off + 8].copy_from_slice(&val.to_be_bytes());
            (off, 8)
        }
        _ => unreachable!("validated refcount_order {order}"),
    }
}
