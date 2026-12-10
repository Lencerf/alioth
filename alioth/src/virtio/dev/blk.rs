// Copyright 2024 Google LLC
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

#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::io::{self, IoSlice, IoSliceMut, Read};
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;

#[cfg(target_os = "linux")]
use io_uring::cqueue::Entry as Cqe;
#[cfg(target_os = "linux")]
use io_uring::opcode;
#[cfg(target_os = "linux")]
use io_uring::squeue::Entry as Sqe;
#[cfg(target_os = "linux")]
use io_uring::types::{Fd, Fixed, FsyncFlags};
#[cfg(target_os = "linux")]
use libc::iovec;
use mio::Registry;
use mio::event::Event;
use serde::Deserialize;
use serde_aco::Help;
use snafu::ResultExt;
use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes};

#[cfg(target_os = "linux")]
use crate::blk::AlignedBuf;
#[cfg(target_os = "linux")]
use crate::blk::BufCursor;
#[cfg(target_os = "linux")]
use crate::blk::qcow2::AsyncWritePrep;
use crate::blk::qcow2::Qcow2;
use crate::blk::{self, ImageFormat, LockedFile, SECTOR_SIZE};
use crate::sync::notifier::Notifier;
use crate::virtio::dev::{DevSpec, Virtio, WorkerParam};
use crate::virtio::queue::{DescChain, QUEUE_SIZE_MAX, Status as QStatus, VirtQueue};
use crate::virtio::worker::WorkerApi;
#[cfg(target_os = "linux")]
use crate::virtio::worker::io_uring::{ActiveIoUring, BufferAction, IoUring, VirtioIoUring};
use crate::virtio::worker::mio::{ActiveMio, Mio, VirtioMio};
use crate::virtio::{DeviceId, FEATURE_BUILT_IN, IrqSender, Result, VirtioFeature, error};
use crate::{bitflags, consts, impl_mmio_for_zerocopy};

/// Maximum number of scatter-gather data segments in a single request.
///
/// A virtio-blk descriptor chain also carries 1 header descriptor and 1 status
/// descriptor, so a non-indirect chain in a queue of size `QUEUE_SIZE_MAX`
/// supports up to `QUEUE_SIZE_MAX - 2` data segments.
pub const SEG_MAX: u32 = QUEUE_SIZE_MAX as u32 - 2;

consts! {
    pub struct RequestType(u32) {
        IN = 0;
        OUT = 1;
        FLUSH = 4;
        GET_ID = 8;
        GET_LIFETIME = 10;
        DISCARD = 11;
        WRITE_ZEROES = 13;
        SECURE_ERASE = 14;
    }
}

consts! {
    pub struct Status(u8) {
        OK = 0;
        IOERR = 1;
        UNSUPP = 2;
    }
}

#[repr(C)]
#[derive(Debug, FromBytes, Immutable, IntoBytes)]
pub struct Request {
    type_: RequestType,
    reserved: u32,
    sector: u64,
}

pub const VIRTIO_BLK_ID_SIZE: usize = 20;

bitflags! {
    pub struct BlockFeature(u128) {
        SIZE_MAX = 1 << 1;
        SEG_MAX = 1 << 2;
        GEOMETRY = 1 << 4;
        RO = 1 << 5;
        BLK_SIZE = 1 << 6;
        FLUSH = 1 << 9;
        TOPOLOGY = 1 << 10;
        CONFIG_WCE = 1 << 11;
        MQ = 1 << 12;
        DISCARD = 1 << 13;
        WRITE_ZEROS = 1 << 14;
        LIFETIME = 1 << 15;
        SECURE_ERASE = 1 << 16;
    }
}

#[derive(Debug, Default, FromZeros, Immutable, IntoBytes)]
#[repr(C)]
pub struct BlockConfig {
    capacity: u64,
    size_max: u32,
    seg_max: u32,

    // geometry
    cylinders: u16,
    heads: u8,
    sectors: u8,

    blk_size: u32,

    // topology
    physical_block_exp: u8,
    alignment_offset: u8,
    min_io_size: u16,
    opt_io_size: u32,

    writeback: u8,
    unused0: u8,
    num_queues: u16,
    max_discard_sectors: u32,
    max_discard_seg: u32,
    discard_sector_alignment: u32,
    max_write_zeroes_sectors: u32,
    max_write_zeroes_seg: u32,
    write_zeroes_may_unmap: u8,
    _unused1: [u8; 3],
    max_secure_erase_sectors: u32,
    max_secure_erase_seg: u32,
    secure_erase_sector_alignment: u32,
}
impl_mmio_for_zerocopy!(BlockConfig);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Help)]
pub struct BlkFileSpec {
    /// Path to a disk image.
    pub path: Box<Path>,
    /// Disk image format. [default: raw]
    #[serde(default)]
    pub format: ImageFormat,
    /// Set the device as readonly. [default: false]
    #[serde(default)]
    pub readonly: bool,
    /// Bypass the host page cache (O_DIRECT on Linux, F_NOCACHE on macOS). [default: false]
    #[serde(default)]
    pub direct: bool,
    /// System API for asynchronous IO.
    #[serde(default)]
    pub api: WorkerApi,
}

impl DevSpec for BlkFileSpec {
    type Device = Block;

    fn build(self, name: impl Into<Arc<str>>) -> Result<Block> {
        Block::new(self, name)
    }
}

#[derive(Debug)]
enum BlkBackend {
    Raw(LockedFile),
    Qcow2(Box<Qcow2>),
}

impl BlkBackend {
    fn open(path: &Path, format: ImageFormat, readonly: bool, direct: bool) -> Result<(Self, u64)> {
        match format {
            ImageFormat::Raw => {
                let file = blk::open_locked(path, readonly, direct)?;
                let len = file.metadata().context(error::AccessFile { path })?.len();
                Ok((BlkBackend::Raw(file), len))
            }
            ImageFormat::Qcow2 => {
                let img = Qcow2::open_direct(path, readonly, direct)?;
                let len = img.size();
                Ok((BlkBackend::Qcow2(Box::new(img)), len))
            }
        }
    }

    fn read_vectored_at(&mut self, bufs: &mut [IoSliceMut<'_>], offset: u64) -> io::Result<()> {
        match self {
            BlkBackend::Raw(file) => blk::read_exact_zero_tail_vectored(file, bufs, offset, 0),
            BlkBackend::Qcow2(img) => img.read_vectored_at(bufs, offset),
        }
    }

    fn write_vectored_at(&mut self, bufs: &[IoSlice<'_>], offset: u64) -> io::Result<()> {
        match self {
            BlkBackend::Raw(file) => blk::write_all_vectored_at(file, bufs, offset, 0),
            BlkBackend::Qcow2(img) => img.write_vectored_at(bufs, offset),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            BlkBackend::Raw(file) => file.sync_data(),
            BlkBackend::Qcow2(img) => img.flush(),
        }
    }
}

#[cfg(target_os = "linux")]
const ALLOC_BUF_POOL_MAX: usize = 64;

#[cfg(target_os = "linux")]
#[derive(Debug)]
enum Qcow2InFlight {
    Read {
        host_offset: u64,
        total_len: u32,
    },
    Write {
        host_offset: u64,
        total_len: u32,
    },
    AllocFull {
        first_guest_cluster: u64,
        count: usize,
        host_offset: u64,
        total_len: u32,
    },
    AllocSubClusterDirect {
        guest_cluster: u64,
        host_offset: u64,
        write_offset: u64,
        total_len: u32,
    },
    AllocSubCluster {
        guest_cluster: u64,
        host_offset: u64,
        in_cluster: usize,
        data_len: usize,
        buf: AlignedBuf,
    },
    Flush,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct InFlightTable {
    fast: Box<[Option<Qcow2InFlight>]>,
    overflow: HashMap<u16, Qcow2InFlight>,
    count: usize,
}

#[cfg(target_os = "linux")]
impl InFlightTable {
    fn new() -> Self {
        Self {
            fast: (0..QUEUE_SIZE_MAX as usize).map(|_| None).collect(),
            overflow: HashMap::new(),
            count: 0,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    fn insert(&mut self, id: u16, op: Qcow2InFlight) {
        let prev = if let Some(slot) = self.fast.get_mut(id as usize) {
            slot.replace(op)
        } else {
            self.overflow.insert(id, op)
        };
        if prev.is_none() {
            self.count += 1;
        }
    }

    #[inline]
    fn remove(&mut self, id: u16) -> Option<Qcow2InFlight> {
        let prev = if let Some(slot) = self.fast.get_mut(id as usize) {
            slot.take()
        } else {
            self.overflow.remove(&id)
        };
        if prev.is_some() {
            self.count -= 1;
        }
        prev
    }

    fn clear(&mut self) {
        if self.count == 0 {
            return;
        }
        for slot in self.fast.iter_mut() {
            *slot = None;
        }
        self.overflow.clear();
        self.count = 0;
    }
}

#[derive(Debug, Clone, Copy)]
struct IovInfo {
    total_len: usize,
    align_or: usize,
    contiguous: bool,
}

impl IovInfo {
    #[inline]
    fn is_aligned(&self, offset: u64, align: usize) -> bool {
        if align <= 1 {
            return true;
        }
        let mask = align - 1;
        (offset & mask as u64) == 0 && (self.align_or & mask) == 0
    }
}

#[inline]
fn inspect_iov_mut(bufs: &[IoSliceMut<'_>]) -> Option<IovInfo> {
    let first = bufs.first()?;
    let mut total_len = first.len();
    let first_ptr = first.as_ptr() as usize;
    let mut align_or = first_ptr | total_len;
    let mut expected_end = first_ptr.wrapping_add(total_len);
    let mut contiguous = true;
    for s in &bufs[1..] {
        let ptr = s.as_ptr() as usize;
        let len = s.len();
        total_len = total_len.checked_add(len)?;
        align_or |= ptr | len;
        if ptr != expected_end {
            contiguous = false;
        }
        expected_end = ptr.wrapping_add(len);
    }
    Some(IovInfo {
        total_len,
        align_or,
        contiguous,
    })
}

#[inline]
fn inspect_iov_ref(bufs: &[IoSlice<'_>]) -> Option<IovInfo> {
    let first = bufs.first()?;
    let mut total_len = first.len();
    let first_ptr = first.as_ptr() as usize;
    let mut align_or = first_ptr | total_len;
    let mut expected_end = first_ptr.wrapping_add(total_len);
    let mut contiguous = true;
    for s in &bufs[1..] {
        let ptr = s.as_ptr() as usize;
        let len = s.len();
        total_len = total_len.checked_add(len)?;
        align_or |= ptr | len;
        if ptr != expected_end {
            contiguous = false;
        }
        expected_end = ptr.wrapping_add(len);
    }
    Some(IovInfo {
        total_len,
        align_or,
        contiguous,
    })
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
enum UringFd {
    Raw(Fd),
    Fixed(Fixed),
}

#[cfg(target_os = "linux")]
fn build_read_sqe(fd: UringFd, data: &mut [IoSliceMut<'_>], info: IovInfo, offset: u64) -> Sqe {
    if info.contiguous
        && let Ok(len) = u32::try_from(info.total_len)
    {
        let ptr = data[0].as_mut_ptr();
        match fd {
            UringFd::Raw(fd) => opcode::Read::new(fd, ptr, len).offset(offset).build(),
            UringFd::Fixed(fd) => opcode::Read::new(fd, ptr, len).offset(offset).build(),
        }
    } else {
        match fd {
            UringFd::Raw(fd) => {
                opcode::Readv::new(fd, data.as_ptr() as *const iovec, data.len() as u32)
                    .offset(offset)
                    .build()
            }
            UringFd::Fixed(fd) => {
                opcode::Readv::new(fd, data.as_ptr() as *const iovec, data.len() as u32)
                    .offset(offset)
                    .build()
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn build_write_sqe(fd: UringFd, data: &[IoSlice<'_>], info: IovInfo, offset: u64) -> Sqe {
    if info.contiguous
        && let Ok(len) = u32::try_from(info.total_len)
    {
        let ptr = data[0].as_ptr();
        match fd {
            UringFd::Raw(fd) => opcode::Write::new(fd, ptr, len).offset(offset).build(),
            UringFd::Fixed(fd) => opcode::Write::new(fd, ptr, len).offset(offset).build(),
        }
    } else {
        match fd {
            UringFd::Raw(fd) => {
                opcode::Writev::new(fd, data.as_ptr() as *const iovec, data.len() as u32)
                    .offset(offset)
                    .build()
            }
            UringFd::Fixed(fd) => {
                opcode::Writev::new(fd, data.as_ptr() as *const iovec, data.len() as u32)
                    .offset(offset)
                    .build()
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn build_write_buf_sqe(fd: UringFd, ptr: *const u8, len: u32, offset: u64) -> Sqe {
    match fd {
        UringFd::Raw(fd) => opcode::Write::new(fd, ptr, len).offset(offset).build(),
        UringFd::Fixed(fd) => opcode::Write::new(fd, ptr, len).offset(offset).build(),
    }
}

#[cfg(target_os = "linux")]
fn build_fsync_sqe(fd: UringFd) -> Sqe {
    match fd {
        UringFd::Raw(fd) => opcode::Fsync::new(fd).flags(FsyncFlags::DATASYNC).build(),
        UringFd::Fixed(fd) => opcode::Fsync::new(fd).flags(FsyncFlags::DATASYNC).build(),
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct UringState {
    fixed_fd: Option<u32>,
    qcow2_in_flight: InFlightTable,
    in_flight_allocs: Vec<(u64, u64)>,
    alloc_buf_pool: Vec<AlignedBuf>,
}

#[cfg(target_os = "linux")]
impl UringState {
    fn new() -> Self {
        Self {
            fixed_fd: None,
            qcow2_in_flight: InFlightTable::new(),
            in_flight_allocs: Vec::new(),
            alloc_buf_pool: Vec::new(),
        }
    }
}

enum BlkRequest<'d, 'm> {
    Done {
        written: u32,
    },
    In {
        data: &'d mut [IoSliceMut<'m>],
        info: IovInfo,
        offset: u64,
        status: &'d mut u8,
    },
    Out {
        data: &'d [IoSlice<'m>],
        info: IovInfo,
        offset: u64,
        status: &'d mut u8,
    },
    Flush {
        status: &'d mut u8,
    },
}

#[derive(Debug)]
pub struct Block {
    name: Arc<str>,
    config: Arc<BlockConfig>,
    disk: BlkBackend,
    feature: BlockFeature,
    api: WorkerApi,
    #[cfg(target_os = "linux")]
    uring: UringState,
}

impl Block {
    pub fn new(spec: BlkFileSpec, name: impl Into<Arc<str>>) -> Result<Self> {
        let (disk, len) = BlkBackend::open(&spec.path, spec.format, spec.readonly, spec.direct)?;
        let config = BlockConfig {
            // The device capacity is the virtual disk size rounded up to whole
            // 512-byte sectors, so an unaligned tail (e.g. a 461-byte file)
            // still appears as a full, NUL-padded sector instead of silently
            // truncating the last bytes. `read_exact_zero_tail` / `Qcow2::read_at`
            // serve the bytes beyond the virtual size as zeroes.
            capacity: len.div_ceil(SECTOR_SIZE as u64),
            seg_max: SEG_MAX,
            num_queues: 1,
            ..Default::default()
        };
        let config = Arc::new(config);
        let mut feature = BlockFeature::FLUSH | BlockFeature::SEG_MAX;
        if spec.readonly {
            feature |= BlockFeature::RO;
        }
        Ok(Block {
            name: name.into(),
            disk,
            config,
            feature,
            api: spec.api,
            #[cfg(target_os = "linux")]
            uring: UringState::new(),
        })
    }

    #[cfg(target_os = "linux")]
    #[inline]
    fn uring_fd(&self) -> UringFd {
        if let Some(idx) = self.uring.fixed_fd {
            UringFd::Fixed(Fixed(idx))
        } else {
            let raw = match &self.disk {
                BlkBackend::Raw(file) => file.as_raw_fd(),
                BlkBackend::Qcow2(img) => img.file().as_raw_fd(),
            };
            UringFd::Raw(Fd(raw))
        }
    }

    #[cfg(target_os = "linux")]
    #[inline]
    fn overlaps_in_flight_alloc(
        in_flight_allocs: &[(u64, u64)],
        first_cluster: u64,
        last_cluster: u64,
    ) -> bool {
        !in_flight_allocs.is_empty()
            && in_flight_allocs
                .iter()
                .any(|&(a, b)| first_cluster <= b && last_cluster >= a)
    }

    #[cfg(target_os = "linux")]
    fn remove_in_flight_alloc(
        in_flight_allocs: &mut Vec<(u64, u64)>,
        first_cluster: u64,
        last_cluster: u64,
    ) {
        if let Some(pos) = in_flight_allocs
            .iter()
            .position(|&(a, b)| a == first_cluster && b == last_cluster)
        {
            in_flight_allocs.swap_remove(pos);
        }
    }

    /// Returns the offset of the data of `request` in the disk image, or
    /// logs and returns `None` if `len` bytes from its sector are not whole
    /// sectors within the capacity of the device.
    fn check_range(&self, request: &Request, len: usize) -> Option<u64> {
        let capacity = self.config.capacity;
        let sector = request.sector;
        let nb_sectors = (len / SECTOR_SIZE) as u64;
        if len.is_multiple_of(SECTOR_SIZE)
            && u32::try_from(len.saturating_add(1)).is_ok()
            && sector <= capacity
            && nb_sectors <= capacity - sector
            && let Some(offset) = sector.checked_mul(SECTOR_SIZE as u64)
        {
            Some(offset)
        } else {
            log::error!(
                "{}: {:?} out of range: sector={sector:#x}, len={len:#x}, capacity={capacity:#x}",
                self.name,
                request.type_,
            );
            None
        }
    }

    fn handle_desc<'d, 'm>(&self, desc: &'d mut DescChain<'m>) -> Result<BlkRequest<'d, 'm>> {
        let [hdr, data_out @ ..] = &desc.readable[..] else {
            return error::InvalidBuffer.fail();
        };
        let Ok(request) = Request::read_from_bytes(hdr) else {
            return error::InvalidBuffer.fail();
        };
        let [data_in @ .., status_buf] = &mut desc.writable[..] else {
            return error::InvalidBuffer.fail();
        };
        let [status] = &mut status_buf[..] else {
            return error::InvalidBuffer.fail();
        };
        match request.type_ {
            RequestType::IN => {
                if data_in.is_empty() || data_in.len() > SEG_MAX as usize {
                    return error::InvalidBuffer.fail();
                }
                let Some(info) = inspect_iov_mut(data_in) else {
                    *status = Status::IOERR.into();
                    return Ok(BlkRequest::Done { written: 1 });
                };
                let Some(offset) = self.check_range(&request, info.total_len) else {
                    *status = Status::IOERR.into();
                    return Ok(BlkRequest::Done { written: 1 });
                };
                Ok(BlkRequest::In {
                    data: data_in,
                    info,
                    offset,
                    status,
                })
            }
            RequestType::OUT => {
                if self.feature.contains(BlockFeature::RO) {
                    log::error!("{}: attempt to write to a read-only device", self.name);
                    *status = Status::IOERR.into();
                    return Ok(BlkRequest::Done { written: 1 });
                }
                if data_out.is_empty() || data_out.len() > SEG_MAX as usize {
                    return error::InvalidBuffer.fail();
                }
                let Some(info) = inspect_iov_ref(data_out) else {
                    *status = Status::IOERR.into();
                    return Ok(BlkRequest::Done { written: 1 });
                };
                let Some(offset) = self.check_range(&request, info.total_len) else {
                    *status = Status::IOERR.into();
                    return Ok(BlkRequest::Done { written: 1 });
                };
                Ok(BlkRequest::Out {
                    data: data_out,
                    info,
                    offset,
                    status,
                })
            }
            RequestType::FLUSH => Ok(BlkRequest::Flush { status }),
            RequestType::GET_ID => {
                let mut name_bytes = self.name.as_bytes();
                let count = name_bytes.read_vectored(data_in)? as u32;
                *status = Status::OK.into();
                Ok(BlkRequest::Done { written: 1 + count })
            }
            unknown => {
                log::error!("{}: unimplemented op: {unknown:#x?}", self.name);
                *status = Status::UNSUPP.into();
                Ok(BlkRequest::Done { written: 1 })
            }
        }
    }
}

impl Virtio for Block {
    type Config = BlockConfig;
    type Feature = BlockFeature;

    fn id(&self) -> DeviceId {
        DeviceId::BLOCK
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn num_queues(&self) -> u16 {
        self.config.num_queues
    }

    fn config(&self) -> Arc<BlockConfig> {
        self.config.clone()
    }

    fn feature(&self) -> u128 {
        self.feature.bits() | FEATURE_BUILT_IN | VirtioFeature::INDIRECT_DESC.bits()
    }

    fn spawn_worker<S>(self, param: WorkerParam<S>) -> Result<(JoinHandle<()>, Arc<Notifier>)>
    where
        S: IrqSender,
    {
        match self.api {
            #[cfg(target_os = "linux")]
            WorkerApi::IoUring => IoUring::spawn_worker(self, param),
            WorkerApi::Mio => Mio::spawn_worker(self, param),
        }
    }

    fn adaptive_poll(&self) -> bool {
        true
    }
}

impl Block {
    fn handle_queue_mio<Q, S>(
        &mut self,
        index: u16,
        active_mio: &mut ActiveMio<'_, Q, S>,
        polled: bool,
    ) -> Result<()>
    where
        Q: VirtQueue,
        S: IrqSender,
    {
        let Some(Some(queue)) = active_mio.queues.get_mut(index as usize) else {
            log::error!("{}: invalid queue index {index}", self.name);
            return Ok(());
        };
        let handle = |chain: &mut DescChain| {
            let written_len = match Block::handle_desc(self, chain) {
                Err(e) => {
                    log::error!("{}: handle descriptor: {e}", self.name);
                    0
                }
                Ok(BlkRequest::Done { written }) => written,
                Ok(BlkRequest::In {
                    data,
                    info,
                    offset,
                    status,
                }) => {
                    let res = if info.contiguous
                        && let BlkBackend::Qcow2(img) = &mut self.disk
                    {
                        match img.map_contiguous_extent(offset, info.total_len, false) {
                            Ok(Some(host_offset))
                                if info.is_aligned(host_offset, img.dio_align()) =>
                            {
                                // SAFETY: `info.contiguous` guarantees `[ptr, ptr + total_len)`
                                // is covered by the live guest RAM slices in `data`.
                                unsafe {
                                    blk::pread_raw_zero_eof(
                                        img.file(),
                                        data[0].as_mut_ptr(),
                                        info.total_len,
                                        host_offset,
                                        img.dio_align(),
                                    )
                                }
                            }
                            Ok(_) => img.read_vectored_at(data, offset),
                            Err(e) => Err(e),
                        }
                    } else {
                        self.disk.read_vectored_at(data, offset)
                    };
                    match res {
                        Ok(_) => {
                            *status = Status::OK.into();
                            info.total_len as u32 + 1
                        }
                        Err(e) => {
                            log::error!("{}: read: {e}", self.name);
                            *status = Status::IOERR.into();
                            1
                        }
                    }
                }
                Ok(BlkRequest::Out {
                    data,
                    info,
                    offset,
                    status,
                }) => {
                    let res = if info.contiguous
                        && let BlkBackend::Qcow2(img) = &mut self.disk
                    {
                        match img.map_contiguous_extent(offset, info.total_len, true) {
                            Ok(Some(host_offset))
                                if info.is_aligned(host_offset, img.dio_align()) =>
                            {
                                // SAFETY: `info.contiguous` guarantees `[ptr, ptr + total_len)`
                                // is covered by the live guest RAM slices in `data`.
                                unsafe {
                                    blk::pwrite_raw_all(
                                        img.file(),
                                        data[0].as_ptr(),
                                        info.total_len,
                                        host_offset,
                                    )
                                }
                            }
                            Ok(_) => img.write_vectored_at(data, offset),
                            Err(e) => Err(e),
                        }
                    } else {
                        self.disk.write_vectored_at(data, offset)
                    };
                    match res {
                        Ok(_) => *status = Status::OK.into(),
                        Err(e) => {
                            log::error!("{}: write: {e}", self.name);
                            *status = Status::IOERR.into();
                        }
                    }
                    1
                }
                Ok(BlkRequest::Flush { status }) => {
                    match self.disk.flush() {
                        Ok(_) => *status = Status::OK.into(),
                        Err(e) => {
                            log::error!("{}: flush: {e}", self.name);
                            *status = Status::IOERR.into();
                        }
                    }
                    1
                }
            };
            Ok(QStatus::Done { len: written_len })
        };
        if polled {
            queue.handle_desc_polled(index, active_mio.irq_sender, handle)
        } else {
            queue.handle_desc(index, active_mio.irq_sender, handle)
        }
    }
}

impl VirtioMio for Block {
    fn reset(&mut self, _registry: &Registry) {
        if let BlkBackend::Qcow2(img) = &mut self.disk
            && let Err(e) = img.flush_metadata()
        {
            log::error!("{}: flush metadata on reset: {e}", self.name);
        }
    }

    fn activate<Q, S>(
        &mut self,
        _feature: u128,
        _active_mio: &mut ActiveMio<'_, Q, S>,
    ) -> Result<()>
    where
        Q: VirtQueue,
        S: IrqSender,
    {
        Ok(())
    }

    fn handle_event<'a, Q, S>(
        &mut self,
        _event: &Event,
        _active_mio: &mut ActiveMio<'_, Q, S>,
    ) -> Result<()>
    where
        Q: VirtQueue,
        S: IrqSender,
    {
        Ok(())
    }

    fn handle_queue<Q, S>(&mut self, index: u16, active_mio: &mut ActiveMio<'_, Q, S>) -> Result<()>
    where
        Q: VirtQueue,
        S: IrqSender,
    {
        self.handle_queue_mio(index, active_mio, false)
    }

    fn handle_queue_polled<Q, S>(
        &mut self,
        index: u16,
        active_mio: &mut ActiveMio<'_, Q, S>,
    ) -> Result<()>
    where
        Q: VirtQueue,
        S: IrqSender,
    {
        self.handle_queue_mio(index, active_mio, true)
    }
}

#[cfg(target_os = "linux")]
impl VirtioIoUring for Block {
    fn activate<Q, S>(&mut self, _feature: u128, ring: &mut ActiveIoUring<'_, Q, S>) -> Result<()>
    where
        S: IrqSender,
        Q: VirtQueue,
    {
        let fd = match &self.disk {
            BlkBackend::Raw(file) => file.as_fd(),
            BlkBackend::Qcow2(img) => img.file().as_fd(),
        };
        self.uring.fixed_fd = ring.register_file(fd);
        Ok(())
    }

    fn reset(&mut self) {
        self.uring.fixed_fd = None;
        self.uring.qcow2_in_flight.clear();
        self.uring.in_flight_allocs.clear();
        if let BlkBackend::Qcow2(img) = &mut self.disk
            && let Err(e) = img.flush_metadata()
        {
            log::error!("{}: flush metadata on reset: {e}", self.name);
        }
    }

    fn handle_desc(&mut self, _q_index: u16, chain: &mut DescChain) -> Result<BufferAction> {
        let chain_id = chain.id();
        let fd = self.uring_fd();
        let req = Block::handle_desc(self, chain)?;
        match (&mut self.disk, req) {
            (_, BlkRequest::Done { written }) => Ok(BufferAction::Written(written)),
            (
                BlkBackend::Raw(file),
                BlkRequest::In {
                    data,
                    info,
                    offset,
                    status,
                },
            ) => {
                if info.is_aligned(offset, file.dio_align()) {
                    Ok(BufferAction::Sqe(build_read_sqe(fd, data, info, offset)))
                } else {
                    match blk::read_exact_zero_tail_vectored(file, data, offset, 0) {
                        Ok(()) => {
                            *status = Status::OK.into();
                            Ok(BufferAction::Written(info.total_len as u32 + 1))
                        }
                        Err(e) => {
                            log::error!("{}: read: {e}", self.name);
                            *status = Status::IOERR.into();
                            Ok(BufferAction::Written(1))
                        }
                    }
                }
            }
            (
                BlkBackend::Raw(file),
                BlkRequest::Out {
                    data,
                    info,
                    offset,
                    status,
                },
            ) => {
                if info.is_aligned(offset, file.dio_align()) {
                    Ok(BufferAction::Sqe(build_write_sqe(fd, data, info, offset)))
                } else {
                    match blk::write_all_vectored_at(file, data, offset, 0) {
                        Ok(()) => *status = Status::OK.into(),
                        Err(e) => {
                            log::error!("{}: write: {e}", self.name);
                            *status = Status::IOERR.into();
                        }
                    }
                    Ok(BufferAction::Written(1))
                }
            }
            (BlkBackend::Raw(_), BlkRequest::Flush { .. }) => {
                Ok(BufferAction::Sqe(build_fsync_sqe(fd)))
            }
            (
                BlkBackend::Qcow2(img),
                BlkRequest::In {
                    data,
                    info,
                    offset,
                    status,
                },
            ) => {
                let total_len = info.total_len;
                if total_len > 0 && !self.uring.in_flight_allocs.is_empty() {
                    let first_c = offset >> img.cluster_bits();
                    let last_c = (offset + total_len as u64 - 1) >> img.cluster_bits();
                    if Self::overlaps_in_flight_alloc(&self.uring.in_flight_allocs, first_c, last_c)
                    {
                        return Ok(BufferAction::Break);
                    }
                }
                match img.map_contiguous_extent(offset, total_len, false) {
                    Ok(Some(host_offset)) if info.is_aligned(host_offset, img.dio_align()) => {
                        self.uring.qcow2_in_flight.insert(
                            chain_id,
                            Qcow2InFlight::Read {
                                host_offset,
                                total_len: total_len as u32,
                            },
                        );
                        Ok(BufferAction::Sqe(build_read_sqe(
                            fd,
                            data,
                            info,
                            host_offset,
                        )))
                    }
                    Ok(_) => {
                        // Drain any in-flight SQEs before running a synchronous
                        // fragmented/backing/compressed/unaligned read so ordering is preserved.
                        if !self.uring.qcow2_in_flight.is_empty() {
                            return Ok(BufferAction::Break);
                        }
                        match img.read_vectored_at(data, offset) {
                            Ok(()) => {
                                *status = Status::OK.into();
                                Ok(BufferAction::Written(total_len as u32 + 1))
                            }
                            Err(e) => {
                                log::error!("{}: read: {e}", self.name);
                                *status = Status::IOERR.into();
                                Ok(BufferAction::Written(1))
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("{}: read map: {e}", self.name);
                        *status = Status::IOERR.into();
                        Ok(BufferAction::Written(1))
                    }
                }
            }
            (
                BlkBackend::Qcow2(img),
                BlkRequest::Out {
                    data,
                    info,
                    offset,
                    status,
                },
            ) => {
                let total_len = info.total_len;
                if total_len > 0 && !self.uring.in_flight_allocs.is_empty() {
                    let first_c = offset >> img.cluster_bits();
                    let last_c = (offset + total_len as u64 - 1) >> img.cluster_bits();
                    if Self::overlaps_in_flight_alloc(&self.uring.in_flight_allocs, first_c, last_c)
                    {
                        return Ok(BufferAction::Break);
                    }
                }
                let dio_aligned = info.is_aligned(offset, img.dio_align());
                match img.prepare_async_write(offset, total_len, dio_aligned) {
                    Ok(Some(AsyncWritePrep::Direct { host_offset })) => {
                        self.uring.qcow2_in_flight.insert(
                            chain_id,
                            Qcow2InFlight::Write {
                                host_offset,
                                total_len: total_len as u32,
                            },
                        );
                        Ok(BufferAction::Sqe(build_write_sqe(
                            fd,
                            data,
                            info,
                            host_offset,
                        )))
                    }
                    Ok(Some(AsyncWritePrep::AllocFull {
                        first_guest_cluster,
                        count,
                        host_offset,
                    })) => {
                        self.uring
                            .in_flight_allocs
                            .push((first_guest_cluster, first_guest_cluster + count as u64 - 1));
                        self.uring.qcow2_in_flight.insert(
                            chain_id,
                            Qcow2InFlight::AllocFull {
                                first_guest_cluster,
                                count,
                                host_offset,
                                total_len: total_len as u32,
                            },
                        );
                        Ok(BufferAction::Sqe(build_write_sqe(
                            fd,
                            data,
                            info,
                            host_offset,
                        )))
                    }
                    Ok(Some(AsyncWritePrep::AllocSubClusterDirect {
                        guest_cluster,
                        in_cluster,
                        host_offset,
                    })) => {
                        let write_offset = host_offset + in_cluster as u64;
                        self.uring
                            .in_flight_allocs
                            .push((guest_cluster, guest_cluster));
                        self.uring.qcow2_in_flight.insert(
                            chain_id,
                            Qcow2InFlight::AllocSubClusterDirect {
                                guest_cluster,
                                host_offset,
                                write_offset,
                                total_len: total_len as u32,
                            },
                        );
                        Ok(BufferAction::Sqe(build_write_sqe(
                            fd,
                            data,
                            info,
                            write_offset,
                        )))
                    }
                    Ok(Some(AsyncWritePrep::AllocSubCluster {
                        guest_cluster,
                        in_cluster,
                        host_offset,
                    })) => {
                        let cluster_size = img.cluster_size() as usize;
                        let mut buf = self
                            .uring
                            .alloc_buf_pool
                            .pop()
                            .filter(|b| b.len() == cluster_size)
                            .unwrap_or_else(|| AlignedBuf::new_zeroed(cluster_size));
                        let mut cursor = BufCursor::default();
                        cursor.copy_to_slice(data, &mut buf[in_cluster..in_cluster + total_len]);
                        let sqe =
                            build_write_buf_sqe(fd, buf.as_ptr(), cluster_size as u32, host_offset);
                        self.uring
                            .in_flight_allocs
                            .push((guest_cluster, guest_cluster));
                        self.uring.qcow2_in_flight.insert(
                            chain_id,
                            Qcow2InFlight::AllocSubCluster {
                                guest_cluster,
                                host_offset,
                                in_cluster,
                                data_len: total_len,
                                buf,
                            },
                        );
                        Ok(BufferAction::Sqe(sqe))
                    }
                    Ok(None) => {
                        // Drain in-flight SQEs before mutating L1/L2/refcount metadata or running bounce I/O.
                        if !self.uring.qcow2_in_flight.is_empty() {
                            return Ok(BufferAction::Break);
                        }
                        match img.write_vectored_at(data, offset) {
                            Ok(()) => *status = Status::OK.into(),
                            Err(e) => {
                                log::error!("{}: write: {e}", self.name);
                                *status = Status::IOERR.into();
                            }
                        }
                        Ok(BufferAction::Written(1))
                    }
                    Err(e) => {
                        log::error!("{}: write map: {e}", self.name);
                        *status = Status::IOERR.into();
                        Ok(BufferAction::Written(1))
                    }
                }
            }
            (BlkBackend::Qcow2(img), BlkRequest::Flush { status }) => {
                // Ensure all previously submitted writes finish before flushing.
                if !self.uring.qcow2_in_flight.is_empty() {
                    return Ok(BufferAction::Break);
                }
                if let Err(e) = img.flush_metadata() {
                    log::error!("{}: flush metadata: {e}", self.name);
                    *status = Status::IOERR.into();
                    return Ok(BufferAction::Written(1));
                }
                self.uring
                    .qcow2_in_flight
                    .insert(chain_id, Qcow2InFlight::Flush);
                Ok(BufferAction::Sqe(build_fsync_sqe(fd)))
            }
        }
    }

    fn complete_desc(&mut self, q_index: u16, chain: &mut DescChain, cqe: &Cqe) -> Result<u32> {
        let result = cqe.result();
        let status_code = if result >= 0 {
            Status::OK
        } else {
            let err = io::Error::from_raw_os_error(-result);
            log::error!("{}: queue-{q_index} io error: {err}", self.name);
            Status::IOERR
        };

        if let BlkBackend::Qcow2(img) = &mut self.disk {
            let Some(op) = self.uring.qcow2_in_flight.remove(chain.id()) else {
                return error::InvalidBuffer.fail();
            };
            let [data_in @ .., status_buf] = &mut chain.writable[..] else {
                return error::InvalidBuffer.fail();
            };
            let [status] = &mut status_buf[..] else {
                return error::InvalidBuffer.fail();
            };
            return match op {
                Qcow2InFlight::Read {
                    host_offset,
                    total_len,
                } => {
                    let Ok(filled) = usize::try_from(result) else {
                        *status = Status::IOERR.into();
                        return Ok(1);
                    };
                    if filled < total_len as usize
                        && let Err(e) = blk::read_at_zero_eof_vectored(
                            img.locked_file(),
                            data_in,
                            host_offset,
                            filled,
                        )
                    {
                        log::error!("{}: queue-{q_index} read: {e}", self.name);
                        *status = Status::IOERR.into();
                        return Ok(1);
                    }
                    *status = Status::OK.into();
                    Ok(total_len + 1)
                }
                Qcow2InFlight::Write {
                    host_offset,
                    total_len,
                } => {
                    let Ok(written) = usize::try_from(result) else {
                        *status = Status::IOERR.into();
                        return Ok(1);
                    };
                    if written < total_len as usize {
                        let [_, data_out @ ..] = &chain.readable[..] else {
                            return error::InvalidBuffer.fail();
                        };
                        if let Err(e) = blk::write_all_vectored_at(
                            img.locked_file(),
                            data_out,
                            host_offset,
                            written,
                        ) {
                            log::error!("{}: queue-{q_index} write: {e}", self.name);
                            *status = Status::IOERR.into();
                            return Ok(1);
                        }
                    }
                    *status = Status::OK.into();
                    Ok(1)
                }
                Qcow2InFlight::AllocFull {
                    first_guest_cluster,
                    count,
                    host_offset,
                    total_len,
                } => {
                    Self::remove_in_flight_alloc(
                        &mut self.uring.in_flight_allocs,
                        first_guest_cluster,
                        first_guest_cluster + count as u64 - 1,
                    );
                    let Ok(written) = usize::try_from(result) else {
                        let _ = img.abort_async_alloc(host_offset, count);
                        *status = Status::IOERR.into();
                        return Ok(1);
                    };
                    if written < total_len as usize {
                        let [_, data_out @ ..] = &chain.readable[..] else {
                            let _ = img.abort_async_alloc(host_offset, count);
                            return error::InvalidBuffer.fail();
                        };
                        if let Err(e) = blk::write_all_vectored_at(
                            img.locked_file(),
                            data_out,
                            host_offset,
                            written,
                        ) {
                            log::error!("{}: queue-{q_index} alloc write: {e}", self.name);
                            let _ = img.abort_async_alloc(host_offset, count);
                            *status = Status::IOERR.into();
                            return Ok(1);
                        }
                    }
                    if let Err(e) = img.commit_async_alloc(first_guest_cluster, count, host_offset)
                    {
                        log::error!("{}: queue-{q_index} alloc commit: {e}", self.name);
                        let _ = img.abort_async_alloc(host_offset, count);
                        *status = Status::IOERR.into();
                        return Ok(1);
                    }
                    *status = Status::OK.into();
                    Ok(1)
                }
                Qcow2InFlight::AllocSubClusterDirect {
                    guest_cluster,
                    host_offset,
                    write_offset,
                    total_len,
                } => {
                    Self::remove_in_flight_alloc(
                        &mut self.uring.in_flight_allocs,
                        guest_cluster,
                        guest_cluster,
                    );
                    let Ok(written) = usize::try_from(result) else {
                        let _ = img.abort_async_alloc(host_offset, 1);
                        *status = Status::IOERR.into();
                        return Ok(1);
                    };
                    if written < total_len as usize {
                        let [_, data_out @ ..] = &chain.readable[..] else {
                            let _ = img.abort_async_alloc(host_offset, 1);
                            return error::InvalidBuffer.fail();
                        };
                        if let Err(e) = blk::write_all_vectored_at(
                            img.locked_file(),
                            data_out,
                            write_offset,
                            written,
                        ) {
                            log::error!("{}: queue-{q_index} sub-cluster write: {e}", self.name);
                            let _ = img.abort_async_alloc(host_offset, 1);
                            *status = Status::IOERR.into();
                            return Ok(1);
                        }
                    }
                    if let Err(e) = img.commit_async_alloc(guest_cluster, 1, host_offset) {
                        log::error!("{}: queue-{q_index} sub-cluster commit: {e}", self.name);
                        let _ = img.abort_async_alloc(host_offset, 1);
                        *status = Status::IOERR.into();
                        return Ok(1);
                    }
                    *status = Status::OK.into();
                    Ok(1)
                }
                Qcow2InFlight::AllocSubCluster {
                    guest_cluster,
                    host_offset,
                    in_cluster,
                    data_len,
                    mut buf,
                } => {
                    Self::remove_in_flight_alloc(
                        &mut self.uring.in_flight_allocs,
                        guest_cluster,
                        guest_cluster,
                    );
                    let mut ok = false;
                    if let Ok(written) = usize::try_from(result) {
                        let write_ok = if written < buf.len() {
                            blk::write_all_at_locked(
                                img.locked_file(),
                                &buf[written..],
                                host_offset + written as u64,
                            )
                        } else {
                            Ok(())
                        };
                        match write_ok {
                            Ok(()) => {
                                if let Err(e) =
                                    img.commit_async_alloc(guest_cluster, 1, host_offset)
                                {
                                    log::error!(
                                        "{}: queue-{q_index} sub-cluster commit: {e}",
                                        self.name
                                    );
                                } else {
                                    ok = true;
                                }
                            }
                            Err(e) => {
                                log::error!(
                                    "{}: queue-{q_index} sub-cluster write: {e}",
                                    self.name
                                );
                            }
                        }
                    }
                    if !ok {
                        let _ = img.abort_async_alloc(host_offset, 1);
                    }
                    if self.uring.alloc_buf_pool.len() < ALLOC_BUF_POOL_MAX {
                        buf[in_cluster..in_cluster + data_len].fill(0);
                        self.uring.alloc_buf_pool.push(buf);
                    }
                    *status = if ok { Status::OK } else { Status::IOERR }.into();
                    Ok(1)
                }
                Qcow2InFlight::Flush => {
                    *status = status_code.into();
                    Ok(1)
                }
            };
        }

        match Block::handle_desc(self, chain)? {
            // The header is read from guest memory again, so a driver that
            // changed it while the request was in flight can end up here.
            // The status is already set.
            BlkRequest::Done { written } => Ok(written),
            BlkRequest::Flush { status } => {
                *status = status_code.into();
                Ok(1)
            }
            BlkRequest::In {
                data,
                info,
                offset,
                status,
            } => {
                let BlkBackend::Raw(file) = &self.disk else {
                    unreachable!()
                };
                let Ok(filled) = usize::try_from(result) else {
                    *status = Status::IOERR.into();
                    return Ok(1);
                };
                if filled < info.total_len
                    && let Err(e) = blk::read_exact_zero_tail_vectored(file, data, offset, filled)
                {
                    log::error!("{}: queue-{q_index} read: {e}", self.name);
                    *status = Status::IOERR.into();
                    return Ok(1);
                }
                *status = Status::OK.into();
                Ok(info.total_len as u32 + 1)
            }
            BlkRequest::Out {
                data,
                info,
                offset,
                status,
            } => {
                let BlkBackend::Raw(file) = &self.disk else {
                    unreachable!()
                };
                let Ok(written) = usize::try_from(result) else {
                    *status = Status::IOERR.into();
                    return Ok(1);
                };
                if written < info.total_len
                    && let Err(e) = blk::write_all_vectored_at(file, data, offset, written)
                {
                    log::error!("{}: queue-{q_index} write: {e}", self.name);
                    *status = Status::IOERR.into();
                    return Ok(1);
                }
                *status = Status::OK.into();
                Ok(1)
            }
        }
    }
}

#[cfg(test)]
#[path = "blk_test.rs"]
mod tests;
