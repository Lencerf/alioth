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

use std::fs::{self, File};
use std::io::{ErrorKind, IoSlice, IoSliceMut, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use flume::Receiver;
#[cfg(target_os = "linux")]
use io_uring::IoUring;
use rstest::rstest;
use tempfile::TempDir;
use zerocopy::{FromZeros, IntoBytes};

use crate::blk::qcow2::{QCOW2_MAGIC, Qcow2Compression, Qcow2Hdr};
use crate::blk::{self, Error as BlkError, ImageFormat};
use crate::mem::mapped::{Ram, RamBus};
use crate::utils::endian::Bu64;
use crate::virtio::dev::blk::{
    BlkFileSpec, Block, BlockFeature, Request, RequestType, SECTOR_SIZE, SEG_MAX, Status,
};
use crate::virtio::dev::{DevSpec, StartParam, Virtio, WakeEvent, WorkerCtl, WorkerParam};
use crate::virtio::queue::QueueReg;
use crate::virtio::queue::split::SplitQueue;
use crate::virtio::queue::tests::GuestQueue;
#[cfg(target_os = "linux")]
use crate::virtio::queue::{Queue, Status as QStatus};
use crate::virtio::tests::{self, DATA_ADDR, FakeIrqSender};
use crate::virtio::worker::WorkerApi;
#[cfg(target_os = "linux")]
use crate::virtio::worker::io_uring::{BufferAction, VirtioIoUring};
use crate::virtio::{Error as VirtioError, Result as VirtioResult, VirtioFeature};

const TIMEOUT: Duration = Duration::from_secs(5);
const REQ_ADDR: u64 = DATA_ADDR;
const STATUS_ADDR: u64 = DATA_ADDR + 0x100;
const BUF_ADDR: u64 = DATA_ADDR + 0x1000;

struct BlkWorker {
    ram_bus: Arc<RamBus>,
    regs: Arc<[QueueReg]>,
    ctl: WorkerCtl<FakeIrqSender>,
    irq_rx: Receiver<u16>,
    handle: JoinHandle<()>,
}

impl BlkWorker {
    fn spawn(path: &Path, readonly: bool, api: WorkerApi) -> Self {
        Self::spawn_with_format(path, ImageFormat::Raw, readonly, api)
    }

    fn spawn_with_format(path: &Path, format: ImageFormat, readonly: bool, api: WorkerApi) -> Self {
        Self::try_spawn(path, format, readonly, false, api).unwrap()
    }

    fn try_spawn(
        path: &Path,
        format: ImageFormat,
        readonly: bool,
        direct: bool,
        api: WorkerApi,
    ) -> VirtioResult<Self> {
        let dev = BlkFileSpec {
            path: Box::from(path),
            format,
            readonly,
            direct,
            api,
        }
        .build("blk")?;
        let ram_bus = Arc::new(tests::fixture_ram_bus());
        let regs: Arc<[QueueReg]> = Arc::from(tests::fixture_queues(1));
        let (event_tx, event_rx) = flume::unbounded();
        let (report_tx, report_rx) = flume::unbounded();
        let (handle, notifier) = dev
            .spawn_worker(WorkerParam {
                event_rx,
                report_tx,
                memory: ram_bus.clone(),
                queue_regs: regs.clone(),
            })
            .unwrap();
        let (irq_tx, irq_rx) = flume::unbounded();
        let ctl = WorkerCtl::new("blk".into(), event_tx, notifier, report_rx);
        let param = StartParam {
            feature: VirtioFeature::VERSION_1.bits(),
            irq_sender: Arc::new(FakeIrqSender { q_tx: irq_tx }),
            notifiers: None,
        };
        assert!(ctl.wake(WakeEvent::Start { param }));
        Ok(Self {
            ram_bus,
            regs,
            ctl,
            irq_rx,
            handle,
        })
    }

    fn run<F>(&self, f: F)
    where
        F: FnOnce(&mut BlkSession<'_>),
    {
        let ram = self.ram_bus.load();
        let reg = &self.regs[0];
        let guest_q = GuestQueue::new(SplitQueue::new(reg, &ram, false).unwrap().unwrap(), reg);
        let mut session = BlkSession {
            worker: self,
            ram: &ram,
            guest_q,
        };
        f(&mut session);
    }

    fn shutdown(self) {
        assert!(self.ctl.wake(WakeEvent::Shutdown));
        self.handle.join().unwrap();
    }
}

struct BlkSession<'a> {
    worker: &'a BlkWorker,
    ram: &'a Ram,
    guest_q: GuestQueue<SplitQueue>,
}

impl BlkSession<'_> {
    fn read(&mut self, sector: u64, len: usize) -> (Status, u32, Vec<u8>) {
        let req = Request {
            type_: RequestType::IN,
            reserved: 0,
            sector,
        };
        self.ram.write(REQ_ADDR, req.as_bytes()).unwrap();
        self.ram.write(BUF_ADDR, &vec![0x5a; len]).unwrap();
        self.ram.write(STATUS_ADDR, &[0xff]).unwrap();

        let id = self.guest_q.add_desc(
            &[(REQ_ADDR, size_of::<Request>() as u32)],
            &[(BUF_ADDR, len as u32), (STATUS_ADDR, 1)],
        );
        assert!(self.worker.ctl.wake(WakeEvent::Notify { q_index: 0 }));
        assert_eq!(self.worker.irq_rx.recv_timeout(TIMEOUT), Ok(0));
        let used = self.guest_q.get_used().unwrap();
        assert_eq!(used.id, id);

        let mut status = [0u8; 1];
        self.ram.read(STATUS_ADDR, &mut status).unwrap();
        let mut buf = vec![0u8; len];
        self.ram.read(BUF_ADDR, &mut buf).unwrap();
        (Status::from(status[0]), used.len, buf)
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> (Status, u32) {
        let req = Request {
            type_: RequestType::OUT,
            reserved: 0,
            sector,
        };
        self.ram.write(REQ_ADDR, req.as_bytes()).unwrap();
        self.ram.write(BUF_ADDR, data).unwrap();
        self.ram.write(STATUS_ADDR, &[0xff]).unwrap();

        let id = self.guest_q.add_desc(
            &[
                (REQ_ADDR, size_of::<Request>() as u32),
                (BUF_ADDR, data.len() as u32),
            ],
            &[(STATUS_ADDR, 1)],
        );
        assert!(self.worker.ctl.wake(WakeEvent::Notify { q_index: 0 }));
        assert_eq!(self.worker.irq_rx.recv_timeout(TIMEOUT), Ok(0));
        let used = self.guest_q.get_used().unwrap();
        assert_eq!(used.id, id);

        let mut status = [0u8; 1];
        self.ram.read(STATUS_ADDR, &mut status).unwrap();
        (Status::from(status[0]), used.len)
    }

    fn read_sg(&mut self, sector: u64, seg_lens: &[usize]) -> (Status, u32, Vec<u8>) {
        let req = Request {
            type_: RequestType::IN,
            reserved: 0,
            sector,
        };
        self.ram.write(REQ_ADDR, req.as_bytes()).unwrap();
        self.ram.write(STATUS_ADDR, &[0xff]).unwrap();

        // Place segments at non-contiguous guest RAM addresses (separated by a 64-byte guard gap).
        let mut writable = Vec::with_capacity(seg_lens.len() + 1);
        let mut addr = BUF_ADDR;
        for &len in seg_lens {
            self.ram.write(addr, &vec![0x5a; len]).unwrap();
            writable.push((addr, len as u32));
            addr += (len as u64).next_multiple_of(64) + 64;
        }
        writable.push((STATUS_ADDR, 1));

        let id = self
            .guest_q
            .add_desc(&[(REQ_ADDR, size_of::<Request>() as u32)], &writable);
        assert!(self.worker.ctl.wake(WakeEvent::Notify { q_index: 0 }));
        assert_eq!(self.worker.irq_rx.recv_timeout(TIMEOUT), Ok(0));
        let used = self.guest_q.get_used().unwrap();
        assert_eq!(used.id, id);

        let mut status = [0u8; 1];
        self.ram.read(STATUS_ADDR, &mut status).unwrap();
        let total: usize = seg_lens.iter().sum();
        let mut out = Vec::with_capacity(total);
        for &(seg_addr, seg_len) in &writable[..seg_lens.len()] {
            let mut seg = vec![0u8; seg_len as usize];
            self.ram.read(seg_addr, &mut seg).unwrap();
            out.extend_from_slice(&seg);
        }
        (Status::from(status[0]), used.len, out)
    }

    fn write_sg(&mut self, sector: u64, segs: &[&[u8]]) -> (Status, u32) {
        let req = Request {
            type_: RequestType::OUT,
            reserved: 0,
            sector,
        };
        self.ram.write(REQ_ADDR, req.as_bytes()).unwrap();
        self.ram.write(STATUS_ADDR, &[0xff]).unwrap();

        let mut readable = Vec::with_capacity(segs.len() + 1);
        readable.push((REQ_ADDR, size_of::<Request>() as u32));
        let mut addr = BUF_ADDR;
        for seg in segs {
            self.ram.write(addr, seg).unwrap();
            readable.push((addr, seg.len() as u32));
            addr += (seg.len() as u64).next_multiple_of(64) + 64;
        }

        let id = self.guest_q.add_desc(&readable, &[(STATUS_ADDR, 1)]);
        assert!(self.worker.ctl.wake(WakeEvent::Notify { q_index: 0 }));
        assert_eq!(self.worker.irq_rx.recv_timeout(TIMEOUT), Ok(0));
        let used = self.guest_q.get_used().unwrap();
        assert_eq!(used.id, id);

        let mut status = [0u8; 1];
        self.ram.read(STATUS_ADDR, &mut status).unwrap();
        (Status::from(status[0]), used.len)
    }

    fn flush(&mut self) -> (Status, u32) {
        let req = Request {
            type_: RequestType::FLUSH,
            reserved: 0,
            sector: 0,
        };
        self.ram.write(REQ_ADDR, req.as_bytes()).unwrap();
        self.ram.write(STATUS_ADDR, &[0xff]).unwrap();

        let id = self.guest_q.add_desc(
            &[(REQ_ADDR, size_of::<Request>() as u32)],
            &[(STATUS_ADDR, 1)],
        );
        assert!(self.worker.ctl.wake(WakeEvent::Notify { q_index: 0 }));
        assert_eq!(self.worker.irq_rx.recv_timeout(TIMEOUT), Ok(0));
        let used = self.guest_q.get_used().unwrap();
        assert_eq!(used.id, id);

        let mut status = [0u8; 1];
        self.ram.read(STATUS_ADDR, &mut status).unwrap();
        (Status::from(status[0]), used.len)
    }
}

#[rstest]
#[case::mio(WorkerApi::Mio)]
#[cfg_attr(target_os = "linux", case::io_uring(WorkerApi::IoUring))]
fn worker_aligned_and_empty_bounds(#[case] api: WorkerApi) {
    let dir = TempDir::new().unwrap();
    let aligned_path = dir.path().join("aligned.img");
    File::create(&aligned_path)
        .unwrap()
        .write_all(&[0x11; SECTOR_SIZE])
        .unwrap();

    let empty_path = dir.path().join("empty.img");
    File::create(&empty_path).unwrap();

    let worker = BlkWorker::spawn(&aligned_path, false, api);
    worker.run(|s| {
        let (status, written, buf) = s.read(0, SECTOR_SIZE);
        assert_eq!(status, Status::OK);
        assert_eq!(written, SECTOR_SIZE as u32 + 1);
        assert!(buf.iter().all(|&b| b == 0x11));

        // Out-of-bounds read starting before EOF on an aligned image must fail.
        let (status, written, _) = s.read(0, SECTOR_SIZE * 2);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);

        // Overflowing sector fails cleanly.
        let (status, written, _) = s.read(u64::MAX, SECTOR_SIZE);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);

        // Unaligned data buffer length fails.
        let (status, written, _) = s.read(0, 461);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);

        // Out-of-bounds write must fail and not extend the file.
        let (status, written) = s.write(1, &[0x22; SECTOR_SIZE]);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);
    });
    worker.shutdown();
    assert_eq!(
        fs::metadata(&aligned_path).unwrap().len(),
        SECTOR_SIZE as u64
    );

    let worker = BlkWorker::spawn(&empty_path, true, api);
    worker.run(|s| {
        let (status, written, _) = s.read(0, SECTOR_SIZE);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);
    });
    worker.shutdown();
}

#[rstest]
#[case(0, 0)]
#[case(1, 1)]
#[case(461, 1)]
#[case(512, 1)]
#[case(513, 2)]
#[case(1000, 2)]
#[case(1024, 2)]
fn capacity_is_rounded_up_to_whole_sectors(#[case] file_len: usize, #[case] expected: u64) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("disk.img");
    File::create(&path)
        .unwrap()
        .write_all(&vec![0xa5; file_len])
        .unwrap();
    let block = Block::new(
        BlkFileSpec {
            path: Box::from(path.as_path()),
            format: ImageFormat::Raw,
            readonly: true,
            direct: false,
            api: WorkerApi::default(),
        },
        "test",
    )
    .unwrap();
    assert_eq!(block.config.capacity, expected);
    assert_eq!(block.config.seg_max, SEG_MAX);
    assert_ne!(block.feature() & BlockFeature::SEG_MAX.bits(), 0);
    assert_ne!(block.feature() & VirtioFeature::INDIRECT_DESC.bits(), 0);
}

#[test]
fn read_exact_zero_tail_cases() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("unaligned.img");
    File::create(&path)
        .unwrap()
        .write_all(&[0xa5; 461])
        .unwrap();
    let file = File::open(&path).unwrap();

    // Full-sector read covers the 461 real bytes and zero-pads the rest.
    let mut buf = [0x5a; SECTOR_SIZE];
    blk::read_exact_zero_tail(&file, &mut buf, 0, 0).unwrap();
    assert!(buf[..461].iter().all(|&b| b == 0xa5));
    assert!(buf[461..].iter().all(|&b| b == 0));

    // Completing after an initial partial read (e.g. io_uring short read before EOF).
    let mut buf = [0x5a; SECTOR_SIZE];
    buf[..200].fill(0xa5);
    blk::read_exact_zero_tail(&file, &mut buf, 0, 200).unwrap();
    assert!(buf[..461].iter().all(|&b| b == 0xa5));
    assert!(buf[461..].iter().all(|&b| b == 0));

    // Completing when the initial read already reached EOF.
    let mut buf = [0x5a; SECTOR_SIZE];
    buf[..461].fill(0xa5);
    blk::read_exact_zero_tail(&file, &mut buf, 0, 461).unwrap();
    assert!(buf[..461].iter().all(|&b| b == 0xa5));
    assert!(buf[461..].iter().all(|&b| b == 0));

    // Read starting beyond EOF is an error.
    let mut buf = [0u8; SECTOR_SIZE];
    let err = blk::read_exact_zero_tail(&file, &mut buf, SECTOR_SIZE as u64, 0).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::UnexpectedEof);

    // Read starting before EOF but extending a full sector or more past EOF is an error.
    let mut buf = [0u8; SECTOR_SIZE * 2];
    let err = blk::read_exact_zero_tail(&file, &mut buf, 0, 0).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::UnexpectedEof);

    // Overflowing offset is rejected.
    let mut buf = [0u8; SECTOR_SIZE];
    let err = blk::read_exact_zero_tail(&file, &mut buf, u64::MAX, 1).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
}

#[rstest]
#[case::mio(WorkerApi::Mio)]
#[cfg_attr(target_os = "linux", case::io_uring(WorkerApi::IoUring))]
fn worker_unaligned_tail_reads(#[case] api: WorkerApi) {
    let dir = TempDir::new().unwrap();
    let short_path = dir.path().join("short.img");
    File::create(&short_path)
        .unwrap()
        .write_all(&[0xa5; 461])
        .unwrap();

    let multi_path = dir.path().join("multi.img");
    let mut multi_data = vec![0xa5; SECTOR_SIZE];
    multi_data.extend_from_slice(&[0x3c; 488]);
    File::create(&multi_path)
        .unwrap()
        .write_all(&multi_data)
        .unwrap();

    let worker = BlkWorker::spawn(&short_path, true, api);
    worker.run(|s| {
        // Single-sector read zero-pads the unaligned tail.
        let (status, written, buf) = s.read(0, SECTOR_SIZE);
        assert_eq!(status, Status::OK);
        assert_eq!(written, SECTOR_SIZE as u32 + 1);
        assert!(buf[..461].iter().all(|&b| b == 0xa5));
        assert!(buf[461..].iter().all(|&b| b == 0));

        // Read starting before EOF and crossing beyond capacity fails.
        let (status, written, _) = s.read(0, SECTOR_SIZE * 2);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);

        // Read starting at/beyond capacity fails.
        let (status, written, _) = s.read(1, SECTOR_SIZE);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);
    });
    worker.shutdown();

    let worker = BlkWorker::spawn(&multi_path, true, api);
    worker.run(|s| {
        // Multi-sector read covering an unaligned tail.
        let (status, written, buf) = s.read(0, SECTOR_SIZE * 2);
        assert_eq!(status, Status::OK);
        assert_eq!(written, (SECTOR_SIZE * 2) as u32 + 1);
        assert!(buf[..SECTOR_SIZE].iter().all(|&b| b == 0xa5));
        assert!(buf[SECTOR_SIZE..1000].iter().all(|&b| b == 0x3c));
        assert!(buf[1000..].iter().all(|&b| b == 0));

        // Last-sector read.
        let (status, written, buf) = s.read(1, SECTOR_SIZE);
        assert_eq!(status, Status::OK);
        assert_eq!(written, SECTOR_SIZE as u32 + 1);
        assert!(buf[..488].iter().all(|&b| b == 0x3c));
        assert!(buf[488..].iter().all(|&b| b == 0));

        // Out-of-bounds multi-sector read starting in the last valid sector.
        let (status, written, _) = s.read(1, SECTOR_SIZE * 2);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);
    });
    worker.shutdown();
}

#[rstest]
#[case::mio(WorkerApi::Mio)]
#[cfg_attr(target_os = "linux", case::io_uring(WorkerApi::IoUring))]
fn worker_unaligned_write_extends_last_sector(#[case] api: WorkerApi) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("rw_unaligned.img");
    File::create(&path)
        .unwrap()
        .write_all(&[0xa5; 461])
        .unwrap();

    let worker = BlkWorker::spawn(&path, false, api);
    worker.run(|s| {
        let (status, written) = s.write(0, &[0x77; SECTOR_SIZE]);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1);

        let (status, written, buf) = s.read(0, SECTOR_SIZE);
        assert_eq!(status, Status::OK);
        assert_eq!(written, SECTOR_SIZE as u32 + 1);
        assert!(buf.iter().all(|&b| b == 0x77));

        let (status, written) = s.write(1, &[0x88; SECTOR_SIZE]);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);
    });
    worker.shutdown();
    assert_eq!(fs::metadata(&path).unwrap().len(), SECTOR_SIZE as u64);
}

#[cfg(target_os = "linux")]
#[rstest]
#[case::unknown_type(RequestType(0xff), 0, Status::UNSUPP)]
#[case::sector_out_of_range(RequestType::IN, 1, Status::IOERR)]
fn io_uring_request_changed_in_flight(
    #[case] type_: RequestType,
    #[case] sector: u64,
    #[case] expected: Status,
) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("disk.img");
    File::create(&path)
        .unwrap()
        .write_all(&[0x11; SECTOR_SIZE])
        .unwrap();
    let spec = BlkFileSpec {
        path: Box::from(path.as_path()),
        format: ImageFormat::Raw,
        readonly: true,
        direct: false,
        api: WorkerApi::IoUring,
    };
    let mut block = Block::new(spec, "blk").unwrap();

    let ram_bus = Arc::new(tests::fixture_ram_bus());
    let ram = ram_bus.load();
    let regs = tests::fixture_queues(1);
    let reg = &regs[0];
    let mut guest_q = GuestQueue::new(SplitQueue::new(reg, &ram, false).unwrap().unwrap(), reg);
    let mut queue = Queue::<SplitQueue>::new(reg, ram_bus.clone(), false)
        .unwrap()
        .unwrap();

    let req = Request {
        type_: RequestType::IN,
        reserved: 0,
        sector: 0,
    };
    ram.write(REQ_ADDR, req.as_bytes()).unwrap();
    ram.write(STATUS_ADDR, &[0xff]).unwrap();
    let id = guest_q.add_desc(
        &[(REQ_ADDR, size_of::<Request>() as u32)],
        &[(BUF_ADDR, SECTOR_SIZE as u32), (STATUS_ADDR, 1)],
    );

    let mut ring = IoUring::new(1).unwrap();
    let (irq_tx, irq_rx) = flume::unbounded();
    let irq_sender = FakeIrqSender { q_tx: irq_tx };
    queue
        .handle_desc(0, &irq_sender, |chain| {
            let action = VirtioIoUring::handle_desc(&mut block, 0, chain).unwrap();
            let BufferAction::Sqe(sqe) = action else {
                panic!("the read is not submitted: {action:?}");
            };
            unsafe { ring.submission().push(&sqe) }.unwrap();
            ring.submit_and_wait(1).unwrap();
            let cqe = ring.completion().next().unwrap();

            // The driver changes the header while the read is in flight.
            let req = Request {
                type_,
                reserved: 0,
                sector,
            };
            ram.write(REQ_ADDR, req.as_bytes()).unwrap();

            let len = block.complete_desc(0, chain, &cqe).unwrap();
            Ok(QStatus::Done { len })
        })
        .unwrap();

    assert_eq!(irq_rx.try_recv(), Ok(0));
    let used = guest_q.get_used().unwrap();
    assert_eq!((used.id, used.len), (id, 1));
    let mut status = [0u8; 1];
    ram.read(STATUS_ADDR, &mut status).unwrap();
    assert_eq!(Status::from(status[0]), expected);
}

fn create_empty_qcow2(path: &Path, cluster_bits: u32, virtual_size: u64) {
    let cluster_size = 1u64 << cluster_bits;
    let l2_entries = cluster_size / 8;
    let l1_size = virtual_size.div_ceil(cluster_size).div_ceil(l2_entries) as u32;
    let l1_offset = if l1_size > 0 { 3 * cluster_size } else { 0 };

    let mut hdr = Qcow2Hdr::new_zeroed();
    hdr.magic = QCOW2_MAGIC;
    hdr.version = 3.into();
    hdr.cluster_bits = cluster_bits.into();
    hdr.size = virtual_size.into();
    hdr.l1_size = l1_size.into();
    hdr.l1_table_offset = l1_offset.into();
    hdr.refcount_table_offset = cluster_size.into();
    hdr.refcount_table_clusters = 1.into();
    hdr.refcount_order = 4.into();
    hdr.header_length = (size_of::<Qcow2Hdr>() as u32).into();
    hdr.compression_type = Qcow2Compression::DEFLATE;

    let f = File::create(path).unwrap();
    f.write_all_at(hdr.as_bytes(), 0).unwrap();
    f.write_all_at(Bu64::from(2 * cluster_size).as_bytes(), cluster_size)
        .unwrap();
    let mut rb0 = vec![0u8; cluster_size as usize];
    let used_clusters = if l1_size > 0 { 4 } else { 3 };
    for c in 0..used_clusters {
        rb0[c * 2..c * 2 + 2].copy_from_slice(&1u16.to_be_bytes());
    }
    f.write_all_at(&rb0, 2 * cluster_size).unwrap();
    if l1_size > 0 {
        f.write_all_at(&vec![0u8; l1_size as usize * 8], l1_offset)
            .unwrap();
    }
}

#[rstest]
#[case::mio(WorkerApi::Mio)]
#[cfg_attr(target_os = "linux", case::io_uring(WorkerApi::IoUring))]
fn worker_qcow2_read_write_flush(#[case] api: WorkerApi) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("disk.qcow2");
    // 4 KiB clusters, 32 KiB virtual disk (64 sectors).
    create_empty_qcow2(&path, 12, 32 * 1024);

    let worker = BlkWorker::spawn_with_format(&path, ImageFormat::Qcow2, false, api);
    worker.run(|s| {
        // Unallocated read returns zeros.
        let (status, written, buf) = s.read(0, 4096);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 4096 + 1);
        assert!(buf.iter().all(|&b| b == 0));

        // First write to cluster 0 allocates cluster (cold path on io_uring).
        let first_data = [0x3cu8; 1024];
        let (status, written) = s.write(2, &first_data);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1);

        // Subsequent single-cluster read/write inside cluster 0 hits fast path on io_uring.
        let (status, written, buf) = s.read(2, 1024);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1024 + 1);
        assert_eq!(buf, first_data);

        let overwrite = [0x7au8; 512];
        let (status, written) = s.write(3, &overwrite);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1);

        // Multi-cluster spanning write across clusters 1, 2, 3 (sectors 7..25 = 9 KiB).
        let span: Vec<u8> = (0..9 * 1024).map(|i| (i % 199) as u8).collect();
        let (status, written) = s.write(7, &span);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1);

        // Flush persisted data.
        let (status, written) = s.flush();
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1);

        // Multi-cluster spanning read back.
        let (status, written, buf) = s.read(7, span.len());
        assert_eq!(status, Status::OK);
        assert_eq!(written, span.len() as u32 + 1);
        assert_eq!(buf, span);

        // Out-of-bounds read/write rejected.
        let (status, written, _) = s.read(64, SECTOR_SIZE);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);
        let (status, written) = s.write(63, &[0x11; SECTOR_SIZE * 2]);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);
    });
    worker.shutdown();

    // Reopen readonly and verify persistence + RO write rejection.
    let worker = BlkWorker::spawn_with_format(&path, ImageFormat::Qcow2, true, api);
    worker.run(|s| {
        let (status, _, buf) = s.read(2, 1024);
        assert_eq!(status, Status::OK);
        assert!(buf[..512].iter().all(|&b| b == 0x3c));
        assert!(buf[512..].iter().all(|&b| b == 0x7a));

        let (status, written) = s.write(0, &[0x99; SECTOR_SIZE]);
        assert_eq!(status, Status::IOERR);
        assert_eq!(written, 1);
    });
    worker.shutdown();
}

#[rstest]
#[case::mio(WorkerApi::Mio)]
#[cfg_attr(target_os = "linux", case::io_uring(WorkerApi::IoUring))]
fn worker_qcow2_unaligned_tail(#[case] api: WorkerApi) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("short.qcow2");
    create_empty_qcow2(&path, 12, 461);

    let worker = BlkWorker::spawn_with_format(&path, ImageFormat::Qcow2, false, api);
    worker.run(|s| {
        let (status, written) = s.write(0, &[0x55; SECTOR_SIZE]);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1);

        let (status, written, buf) = s.read(0, SECTOR_SIZE);
        assert_eq!(status, Status::OK);
        assert_eq!(written, SECTOR_SIZE as u32 + 1);
        assert!(buf[..461].iter().all(|&b| b == 0x55));
        assert!(buf[461..].iter().all(|&b| b == 0));
    });
    worker.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn worker_qcow2_io_uring_mixed_batch_barrier() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("batch.qcow2");
    create_empty_qcow2(&path, 12, 16 * 1024);

    let worker = BlkWorker::spawn_with_format(&path, ImageFormat::Qcow2, false, WorkerApi::IoUring);
    worker.run(|s| {
        // Pre-allocate cluster 0 so requests targeting cluster 0 take the SQE fast path.
        let (status, _) = s.write(0, &[0x11; 4096]);
        assert_eq!(status, Status::OK);

        // Queue a single batch combining:
        // 1) hot-path Read on cluster 0 (Sqe)
        // 2) hot-path Write on cluster 0 (Sqe)
        // 3) cold-path allocating Write on cluster 1 (triggers BufferAction::Break until SQEs drain)
        // 4) Flush (drains and submits Fsync Sqe)
        // 5) hot-path Read on cluster 1 (sees newly written data)
        let slots = [
            (DATA_ADDR, DATA_ADDR + 0x2000, DATA_ADDR + 0x8000),
            (DATA_ADDR + 0x0100, DATA_ADDR + 0x3000, DATA_ADDR + 0x8001),
            (DATA_ADDR + 0x0200, DATA_ADDR + 0x4000, DATA_ADDR + 0x8002),
            (DATA_ADDR + 0x0300, DATA_ADDR + 0x5000, DATA_ADDR + 0x8003),
            (DATA_ADDR + 0x0400, DATA_ADDR + 0x6000, DATA_ADDR + 0x8004),
        ];

        let r0 = Request {
            type_: RequestType::IN,
            reserved: 0,
            sector: 0,
        };
        let r1 = Request {
            type_: RequestType::OUT,
            reserved: 0,
            sector: 1,
        };
        let r2 = Request {
            type_: RequestType::OUT,
            reserved: 0,
            sector: 8, // cluster 1 (unallocated)
        };
        let r3 = Request {
            type_: RequestType::FLUSH,
            reserved: 0,
            sector: 0,
        };
        let r4 = Request {
            type_: RequestType::IN,
            reserved: 0,
            sector: 8,
        };

        s.ram.write(slots[0].0, r0.as_bytes()).unwrap();
        s.ram.write(slots[1].0, r1.as_bytes()).unwrap();
        s.ram.write(slots[1].1, &[0x22; SECTOR_SIZE]).unwrap();
        s.ram.write(slots[2].0, r2.as_bytes()).unwrap();
        s.ram.write(slots[2].1, &[0x33; SECTOR_SIZE]).unwrap();
        s.ram.write(slots[3].0, r3.as_bytes()).unwrap();
        s.ram.write(slots[4].0, r4.as_bytes()).unwrap();
        for &(_, _, st) in &slots {
            s.ram.write(st, &[0xff]).unwrap();
        }

        let id0 = s.guest_q.add_desc(
            &[(slots[0].0, size_of::<Request>() as u32)],
            &[(slots[0].1, SECTOR_SIZE as u32), (slots[0].2, 1)],
        );
        let id1 = s.guest_q.add_desc(
            &[
                (slots[1].0, size_of::<Request>() as u32),
                (slots[1].1, SECTOR_SIZE as u32),
            ],
            &[(slots[1].2, 1)],
        );
        let id2 = s.guest_q.add_desc(
            &[
                (slots[2].0, size_of::<Request>() as u32),
                (slots[2].1, SECTOR_SIZE as u32),
            ],
            &[(slots[2].2, 1)],
        );
        let id3 = s.guest_q.add_desc(
            &[(slots[3].0, size_of::<Request>() as u32)],
            &[(slots[3].2, 1)],
        );
        let id4 = s.guest_q.add_desc(
            &[(slots[4].0, size_of::<Request>() as u32)],
            &[(slots[4].1, SECTOR_SIZE as u32), (slots[4].2, 1)],
        );

        assert!(s.worker.ctl.wake(WakeEvent::Notify { q_index: 0 }));

        let mut completed = Vec::new();
        while completed.len() < 5 {
            if let Some(used) = s.guest_q.get_used() {
                completed.push(used.id);
            } else {
                assert_eq!(s.worker.irq_rx.recv_timeout(TIMEOUT), Ok(0));
            }
        }
        assert!(completed.contains(&id0));
        assert!(completed.contains(&id1));
        assert!(completed.contains(&id2));
        assert!(completed.contains(&id3));
        assert!(completed.contains(&id4));

        for &(_, _, st) in &slots {
            let mut b = [0u8; 1];
            s.ram.read(st, &mut b).unwrap();
            assert_eq!(Status::from(b[0]), Status::OK);
        }
        let mut buf0 = [0u8; SECTOR_SIZE];
        s.ram.read(slots[0].1, &mut buf0).unwrap();
        assert!(buf0.iter().all(|&b| b == 0x11));

        let mut buf4 = [0u8; SECTOR_SIZE];
        s.ram.read(slots[4].1, &mut buf4).unwrap();
        assert!(buf4.iter().all(|&b| b == 0x33));
    });
    worker.shutdown();
}

#[rstest]
#[case::mio(WorkerApi::Mio)]
#[cfg_attr(target_os = "linux", case::io_uring(WorkerApi::IoUring))]
fn worker_qcow2_qemu_img_end_to_end(#[case] api: WorkerApi) {
    if !Command::new("qemu-img")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }

    let dir = TempDir::new().unwrap();
    let base_raw = dir.path().join("base.raw");
    let size = 256 * 1024; // 256 KiB (4 x 64 KiB clusters)
    let mut truth: Vec<u8> = (0..size).map(|i| ((i / 512) ^ 0x5a) as u8).collect();
    fs::write(&base_raw, &truth).unwrap();

    let base_qcow2 = dir.path().join("base.qcow2");
    assert!(
        Command::new("qemu-img")
            .args([
                "convert",
                "-f",
                "raw",
                "-O",
                "qcow2",
                "-c",
                base_raw.to_str().unwrap(),
                base_qcow2.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success()
    );

    let overlay = dir.path().join("overlay.qcow2");
    assert!(
        Command::new("qemu-img")
            .args([
                "create",
                "-f",
                "qcow2",
                "-b",
                "base.qcow2",
                "-F",
                "qcow2",
                overlay.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success()
    );

    let worker = BlkWorker::spawn_with_format(&overlay, ImageFormat::Qcow2, false, api);
    worker.run(|s| {
        // Read through compressed backing file.
        let (status, _, buf) = s.read(0, 4096);
        assert_eq!(status, Status::OK);
        assert_eq!(buf, &truth[..4096]);

        // COW partial write in cluster 0.
        let p0 = vec![0xaa; 2048];
        let (status, _) = s.write(2, &p0);
        assert_eq!(status, Status::OK);
        truth[1024..3072].copy_from_slice(&p0);

        // Hot-path overwrite in already-allocated cluster 0.
        let p1 = vec![0xbb; 1024];
        let (status, _) = s.write(4, &p1);
        assert_eq!(status, Status::OK);
        truth[2048..3072].copy_from_slice(&p1);

        // Multi-cluster write spanning cluster 1 -> cluster 2 (64 KiB boundary).
        let span = vec![0xcc; 8192];
        let (status, _) = s.write(252, &span); // offset 126 KiB .. 134 KiB
        assert_eq!(status, Status::OK);
        truth[252 * 512..252 * 512 + 8192].copy_from_slice(&span);

        let (status, _) = s.flush();
        assert_eq!(status, Status::OK);
    });
    worker.shutdown();

    let expected_raw = dir.path().join("expected.raw");
    fs::write(&expected_raw, &truth).unwrap();

    let check = Command::new("qemu-img")
        .args(["check", "--output=json"])
        .arg(&overlay)
        .output()
        .unwrap();
    let check_out = String::from_utf8_lossy(&check.stdout);
    assert!(check.status.success(), "{check_out}");
    assert!(
        check_out.contains("\"check-errors\": 0")
            && !check_out.contains("\"corruptions\"")
            && !check_out.contains("\"leaks\""),
        "unexpected qemu-img check output: {check_out}"
    );

    let cmp = Command::new("qemu-img")
        .args(["compare", "-f", "qcow2", "-F", "raw"])
        .arg(&overlay)
        .arg(&expected_raw)
        .output()
        .unwrap();
    assert!(
        cmp.status.success(),
        "qemu-img compare failed: {}",
        String::from_utf8_lossy(&cmp.stdout)
    );
}

#[rstest]
#[case::mio(WorkerApi::Mio)]
#[cfg_attr(target_os = "linux", case::io_uring(WorkerApi::IoUring))]
fn worker_scatter_gather_raw(#[case] api: WorkerApi) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("sg_raw.img");
    let total_size = 64 * 1024;
    File::create(&path)
        .unwrap()
        .write_all(&vec![0u8; total_size])
        .unwrap();

    let worker = BlkWorker::spawn(&path, false, api);
    worker.run(|s| {
        // 16 x 4 KiB scatter-gather write (64 KiB total).
        let payload: Vec<u8> = (0..total_size)
            .map(|i| ((i * 13 + 7) & 0xff) as u8)
            .collect();
        let w_segs: Vec<&[u8]> = payload.chunks(4096).collect();
        let (status, written) = s.write_sg(0, &w_segs);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1);

        // Read back using uneven sub-sector segment lengths summing to 64 KiB.
        let r_lens = [
            128, 384, 256, 768, 4096, 8192, 1024, 3072, 16384, 15360, 15872,
        ];
        assert_eq!(r_lens.iter().sum::<usize>(), total_size);
        let (status, written, buf) = s.read_sg(0, &r_lens);
        assert_eq!(status, Status::OK);
        assert_eq!(written, total_size as u32 + 1);
        assert_eq!(buf, payload);
    });
    worker.shutdown();

    // Multi-segment read across an unaligned trailing sector (461 bytes).
    let short_path = dir.path().join("sg_short.img");
    let short_data: Vec<u8> = (0..461).map(|i| (i & 0xff) as u8).collect();
    File::create(&short_path)
        .unwrap()
        .write_all(&short_data)
        .unwrap();
    let worker = BlkWorker::spawn(&short_path, true, api);
    worker.run(|s| {
        let (status, written, buf) = s.read_sg(0, &[200, 200, 112]);
        assert_eq!(status, Status::OK);
        assert_eq!(written, SECTOR_SIZE as u32 + 1);
        assert_eq!(&buf[..461], &short_data[..]);
        assert!(buf[461..].iter().all(|&b| b == 0));
    });
    worker.shutdown();
}

#[rstest]
#[case::mio(WorkerApi::Mio)]
#[cfg_attr(target_os = "linux", case::io_uring(WorkerApi::IoUring))]
fn worker_scatter_gather_qcow2(#[case] api: WorkerApi) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("sg.qcow2");
    // 4 KiB clusters, 64 KiB virtual disk (16 clusters).
    create_empty_qcow2(&path, 12, 64 * 1024);

    let mut truth = vec![0u8; 64 * 1024];
    let worker = BlkWorker::spawn_with_format(&path, ImageFormat::Qcow2, false, api);
    worker.run(|s| {
        // 1. Full-cluster sparse scatter-gather write across 3 clusters (12 KiB) via 6 segments.
        let data1: Vec<u8> = (0..12 * 1024).map(|i| ((i * 7 + 3) & 0xff) as u8).collect();
        let segs1: Vec<&[u8]> = data1.chunks(2048).collect();
        let (status, written) = s.write_sg(8, &segs1); // clusters 1, 2, 3
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1);
        truth[4096..16 * 1024].copy_from_slice(&data1);

        // 2. Contiguous multi-cluster scatter-gather read (hits Readv SQE on IoUring!).
        let (status, written, buf) = s.read_sg(8, &[1024, 3072, 4096, 2048, 2048]);
        assert_eq!(status, Status::OK);
        assert_eq!(written, (12 * 1024) as u32 + 1);
        assert_eq!(buf, data1);

        // 3. Contiguous multi-cluster scatter-gather overwrite (hits Writev SQE on IoUring!).
        let data2: Vec<u8> = (0..8192).map(|i| ((i ^ 0x55) & 0xff) as u8).collect();
        let (status, written) =
            s.write_sg(10, &[&data2[..1536], &data2[1536..5632], &data2[5632..]]);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 1);
        truth[10 * 512..10 * 512 + 8192].copy_from_slice(&data2);

        // 4. Create fragmented clusters: allocate cluster 7 before cluster 6.
        let c7 = vec![0x77u8; 4096];
        let (status, _) = s.write(7 * 8, &c7);
        assert_eq!(status, Status::OK);
        truth[7 * 4096..8 * 4096].copy_from_slice(&c7);

        let c6 = vec![0x66u8; 4096];
        let (status, _) = s.write(6 * 8, &c6);
        assert_eq!(status, Status::OK);
        truth[6 * 4096..7 * 4096].copy_from_slice(&c6);

        // Scatter-gather write & read spanning fragmented clusters 6..=7.
        let frag_w: Vec<u8> = (0..4096).map(|i| ((i * 11) & 0xff) as u8).collect();
        let (status, _) = s.write_sg(
            6 * 8 + 4,
            &[&frag_w[..1024], &frag_w[1024..2560], &frag_w[2560..]],
        );
        assert_eq!(status, Status::OK);
        truth[6 * 4096 + 2048..7 * 4096 + 2048].copy_from_slice(&frag_w);

        let (status, written, buf) = s.read_sg(6 * 8, &[1024, 2048, 3072, 2048]);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 8192 + 1);
        assert_eq!(buf, &truth[6 * 4096..8 * 4096]);

        // Full scatter-gather read across sparse + contiguous + fragmented clusters.
        let (status, written, buf) = s.read_sg(0, &[8192, 16384, 8192, 16384, 16384]);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 64 * 1024 + 1);
        assert_eq!(buf, truth);

        let (status, _) = s.flush();
        assert_eq!(status, Status::OK);
    });
    worker.shutdown();

    if Command::new("qemu-img")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let check = Command::new("qemu-img")
            .args(["check", "--output=json"])
            .arg(&path)
            .output()
            .unwrap();
        let check_out = String::from_utf8_lossy(&check.stdout);
        assert!(check.status.success(), "{check_out}");
        assert!(
            check_out.contains("\"check-errors\": 0")
                && !check_out.contains("\"corruptions\"")
                && !check_out.contains("\"leaks\""),
            "unexpected qemu-img check output: {check_out}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn io_uring_qcow2_contiguous_multi_cluster_submits_sqe() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("extent.qcow2");
    create_empty_qcow2(&path, 12, 32 * 1024);

    // Pre-allocate clusters 0 and 1 contiguously, and clusters 3 then 2 fragmented.
    let worker = BlkWorker::spawn_with_format(&path, ImageFormat::Qcow2, false, WorkerApi::Mio);
    worker.run(|s| {
        assert_eq!(s.write(0, &[0x11; 8192]).0, Status::OK);
        assert_eq!(s.write(24, &[0x33; 4096]).0, Status::OK);
        assert_eq!(s.write(16, &[0x22; 4096]).0, Status::OK);
        assert_eq!(s.flush().0, Status::OK);
    });
    worker.shutdown();

    let mut block = Block::new(
        BlkFileSpec {
            path: Box::from(path.as_path()),
            format: ImageFormat::Qcow2,
            readonly: false,
            direct: false,
            api: WorkerApi::IoUring,
        },
        "blk",
    )
    .unwrap();
    let ram_bus = Arc::new(tests::fixture_ram_bus());
    let ram = ram_bus.load();
    let regs = tests::fixture_queues(1);
    let reg = &regs[0];
    let mut guest_q = GuestQueue::new(SplitQueue::new(reg, &ram, false).unwrap().unwrap(), reg);
    let mut queue = Queue::<SplitQueue>::new(reg, ram_bus.clone(), false)
        .unwrap()
        .unwrap();
    let (irq_tx, _irq_rx) = flume::unbounded();
    let irq_sender = FakeIrqSender { q_tx: irq_tx };

    // Multi-segment read spanning contiguous clusters 0..=1 must submit a single Readv SQE.
    let req = Request {
        type_: RequestType::IN,
        reserved: 0,
        sector: 0,
    };
    ram.write(REQ_ADDR, req.as_bytes()).unwrap();
    ram.write(STATUS_ADDR, &[0xff]).unwrap();
    guest_q.add_desc(
        &[(REQ_ADDR, size_of::<Request>() as u32)],
        &[
            (BUF_ADDR, 3072),
            (BUF_ADDR + 0x2000, 5120),
            (STATUS_ADDR, 1),
        ],
    );
    let mut ring = IoUring::new(2).unwrap();
    queue
        .handle_desc(0, &irq_sender, |chain| {
            let action = VirtioIoUring::handle_desc(&mut block, 0, chain).unwrap();
            let BufferAction::Sqe(sqe) = action else {
                panic!("expected contiguous multi-cluster Readv SQE, got {action:?}");
            };
            unsafe { ring.submission().push(&sqe) }.unwrap();
            ring.submit_and_wait(1).unwrap();
            let cqe = ring.completion().next().unwrap();
            let len = block.complete_desc(0, chain, &cqe).unwrap();
            Ok(QStatus::Done { len })
        })
        .unwrap();
    let used = guest_q.get_used().unwrap();
    assert_eq!(used.len, 8192 + 1);

    // Multi-segment read spanning fragmented clusters 2..=3 must complete synchronously via Written.
    let req = Request {
        type_: RequestType::IN,
        reserved: 0,
        sector: 16,
    };
    ram.write(REQ_ADDR, req.as_bytes()).unwrap();
    ram.write(STATUS_ADDR, &[0xff]).unwrap();
    guest_q.add_desc(
        &[(REQ_ADDR, size_of::<Request>() as u32)],
        &[
            (BUF_ADDR, 4096),
            (BUF_ADDR + 0x2000, 4096),
            (STATUS_ADDR, 1),
        ],
    );
    queue
        .handle_desc(0, &irq_sender, |chain| {
            let action = VirtioIoUring::handle_desc(&mut block, 0, chain).unwrap();
            let BufferAction::Written(len) = action else {
                panic!(
                    "expected synchronous Written fallback for fragmented extent, got {action:?}"
                );
            };
            Ok(QStatus::Done { len })
        })
        .unwrap();
    let used = guest_q.get_used().unwrap();
    assert_eq!(used.len, 8192 + 1);
    let mut p0 = [0u8; 4096];
    let mut p1 = [0u8; 4096];
    ram.read(BUF_ADDR, &mut p0).unwrap();
    ram.read(BUF_ADDR + 0x2000, &mut p1).unwrap();
    assert!(p0.iter().all(|&b| b == 0x22));
    assert!(p1.iter().all(|&b| b == 0x33));
}

#[rstest]
#[case::raw_mio(ImageFormat::Raw, WorkerApi::Mio)]
#[case::qcow2_mio(ImageFormat::Qcow2, WorkerApi::Mio)]
#[cfg_attr(
    target_os = "linux",
    case::raw_io_uring(ImageFormat::Raw, WorkerApi::IoUring)
)]
#[cfg_attr(
    target_os = "linux",
    case::qcow2_io_uring(ImageFormat::Qcow2, WorkerApi::IoUring)
)]
fn worker_direct_io_aligned_and_unaligned(#[case] format: ImageFormat, #[case] api: WorkerApi) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("direct_disk.img");
    let total_size = 32 * 1024;
    match format {
        ImageFormat::Raw => {
            File::create(&path)
                .unwrap()
                .write_all(&vec![0u8; total_size])
                .unwrap();
        }
        ImageFormat::Qcow2 => create_empty_qcow2(&path, 12, total_size as u64),
    }

    let worker = match BlkWorker::try_spawn(&path, format, false, true, api) {
        Ok(w) => w,
        Err(VirtioError::Blk { source, .. })
            if matches!(
                *source,
                BlkError::AccessFile { ref error, .. }
                    if error.kind() == ErrorKind::InvalidInput
            ) =>
        {
            // Older kernels disallow O_DIRECT on tmpfs.
            return;
        }
        Err(e) => panic!("unexpected direct spawn error: {e:?}"),
    };

    let mut truth = vec![0u8; total_size];
    worker.run(|s| {
        // Page-aligned multi-cluster write and read (exercises zero-copy O_DIRECT path).
        let aligned_data: Vec<u8> = (0..8192).map(|i| ((i * 5 + 1) & 0xff) as u8).collect();
        let (status, _) = s.write(0, &aligned_data);
        assert_eq!(status, Status::OK);
        truth[..8192].copy_from_slice(&aligned_data);

        let (status, written, buf) = s.read(0, 8192);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 8192 + 1);
        assert_eq!(buf, aligned_data);

        // Unaligned scatter-gather segments (64B gap in read_sg/write_sg makes segments non-page-aligned
        // and sub-sector lengths exercise the O_DIRECT bounce path).
        let sg_data: Vec<u8> = (0..8192).map(|i| ((i * 9 + 3) & 0xff) as u8).collect();
        let (status, _) = s.write_sg(
            16,
            &[&sg_data[..128], &sg_data[128..4096], &sg_data[4096..]],
        );
        assert_eq!(status, Status::OK);
        truth[8192..16384].copy_from_slice(&sg_data);

        let (status, written, buf) = s.read_sg(0, &[256, 3840, 4096, 1024, 7168]);
        assert_eq!(status, Status::OK);
        assert_eq!(written, 16384 + 1);
        assert_eq!(buf, &truth[..16384]);

        let (status, _) = s.flush();
        assert_eq!(status, Status::OK);
    });
    worker.shutdown();

    if format == ImageFormat::Qcow2
        && Command::new("qemu-img")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    {
        let check = Command::new("qemu-img")
            .args(["check", "--output=json"])
            .arg(&path)
            .output()
            .unwrap();
        let check_out = String::from_utf8_lossy(&check.stdout);
        assert!(check.status.success(), "{check_out}");
        assert!(
            check_out.contains("\"check-errors\": 0")
                && !check_out.contains("\"corruptions\"")
                && !check_out.contains("\"leaks\""),
            "unexpected qemu-img check output: {check_out}"
        );
    }
}

#[test]
fn vectored_contiguous_iov_coalescing() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("contig.raw");
    let expected: Vec<u8> = (0..8192).map(|i| ((i * 13 + 7) & 0xff) as u8).collect();
    fs::write(&path, vec![0u8; expected.len()]).unwrap();

    let locked = blk::open_locked(&path, false, false).unwrap();
    let (w0, w1) = expected.split_at(4096);
    blk::write_all_vectored_at(&locked, &[IoSlice::new(w0), IoSlice::new(w1)], 0, 0).unwrap();

    let mut actual = vec![0u8; expected.len()];
    let (r0, r1) = actual.split_at_mut(4096);
    blk::read_exact_zero_tail_vectored(
        &locked,
        &mut [IoSliceMut::new(r0), IoSliceMut::new(r1)],
        0,
        0,
    )
    .unwrap();
    assert_eq!(actual, expected);
}

#[cfg(target_os = "linux")]
#[test]
fn io_uring_qcow2_concurrent_async_alloc_and_collision() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("async_alloc.qcow2");
    // 4 KiB clusters, 64 KiB virtual disk (16 unallocated clusters).
    create_empty_qcow2(&path, 12, 64 * 1024);

    let mut block = Block::new(
        BlkFileSpec {
            path: Box::from(path.as_path()),
            format: ImageFormat::Qcow2,
            readonly: false,
            direct: false,
            api: WorkerApi::IoUring,
        },
        "blk",
    )
    .unwrap();
    let ram_bus = Arc::new(tests::fixture_ram_bus());
    let ram = ram_bus.load();
    let regs = tests::fixture_queues(1);
    let reg = &regs[0];
    let mut guest_q = GuestQueue::new(SplitQueue::new(reg, &ram, false).unwrap().unwrap(), reg);
    let mut queue = Queue::<SplitQueue>::new(reg, ram_bus.clone(), false)
        .unwrap()
        .unwrap();
    let (irq_tx, _irq_rx) = flume::unbounded();
    let irq_sender = FakeIrqSender { q_tx: irq_tx };

    // Request 0: full-cluster sparse write spanning clusters 0..=1 (8 KiB).
    let req0_addr = REQ_ADDR;
    let buf0_addr = BUF_ADDR;
    let st0_addr = STATUS_ADDR;
    let payload0: Vec<u8> = (0..8192).map(|i| ((i * 7 + 1) & 0xff) as u8).collect();
    ram.write(
        req0_addr,
        Request {
            type_: RequestType::OUT,
            reserved: 0,
            sector: 0,
        }
        .as_bytes(),
    )
    .unwrap();
    ram.write(buf0_addr, &payload0).unwrap();
    ram.write(st0_addr, &[0xff]).unwrap();
    let id0 = guest_q.add_desc(
        &[
            (req0_addr, size_of::<Request>() as u32),
            (buf0_addr, 4096),
            (buf0_addr + 4096, 4096),
        ],
        &[(st0_addr, 1)],
    );

    // Request 1: sub-cluster sparse write in cluster 3 (offset 3*4096 + 512, len 1024).
    let req1_addr = REQ_ADDR + 0x40;
    let buf1_addr = BUF_ADDR + 0x4000;
    let st1_addr = STATUS_ADDR + 0x10;
    let payload1 = vec![0xa5u8; 1024];
    ram.write(
        req1_addr,
        Request {
            type_: RequestType::OUT,
            reserved: 0,
            sector: 3 * 8 + 1,
        }
        .as_bytes(),
    )
    .unwrap();
    ram.write(buf1_addr, &payload1).unwrap();
    ram.write(st1_addr, &[0xff]).unwrap();
    let id1 = guest_q.add_desc(
        &[
            (req1_addr, size_of::<Request>() as u32),
            (buf1_addr, payload1.len() as u32),
        ],
        &[(st1_addr, 1)],
    );

    // Request 2: read overlapping in-flight allocating cluster 3 -> must return Break!
    let req2_addr = REQ_ADDR + 0x80;
    let buf2_addr = BUF_ADDR + 0x8000;
    let st2_addr = STATUS_ADDR + 0x20;
    ram.write(
        req2_addr,
        Request {
            type_: RequestType::IN,
            reserved: 0,
            sector: 3 * 8,
        }
        .as_bytes(),
    )
    .unwrap();
    ram.write(buf2_addr, &[0xeeu8; 4096]).unwrap();
    ram.write(st2_addr, &[0xff]).unwrap();
    guest_q.add_desc(
        &[(req2_addr, size_of::<Request>() as u32)],
        &[(buf2_addr, 4096), (st2_addr, 1)],
    );

    let mut ring = IoUring::new(8).unwrap();
    let mut submitted = 0usize;
    let mut saw_break = false;
    queue
        .handle_desc(0, &irq_sender, |chain| {
            let id = chain.id();
            match VirtioIoUring::handle_desc(&mut block, 0, chain).unwrap() {
                BufferAction::Sqe(sqe) => {
                    let sqe = sqe.user_data(id as u64);
                    unsafe { ring.submission().push(&sqe) }.unwrap();
                    submitted += 1;
                    Ok(QStatus::Deferred)
                }
                BufferAction::Break => {
                    saw_break = true;
                    Ok(QStatus::Break)
                }
                other => panic!("unexpected action for chain {id}: {other:?}"),
            }
        })
        .unwrap();
    assert_eq!(
        submitted, 2,
        "both full and sub-cluster sparse writes must submit SQEs concurrently"
    );
    assert!(
        saw_break,
        "overlapping read on in-flight allocating cluster must Break"
    );

    // Complete both async allocation SQEs.
    ring.submit_and_wait(2).unwrap();
    let cqes: Vec<_> = ring.completion().collect();
    assert_eq!(cqes.len(), 2);
    for cqe in cqes {
        let id = cqe.user_data() as u16;
        assert!(id == id0 || id == id1);
        queue
            .handle_deferred(id, 0, &irq_sender, |chain| {
                block.complete_desc(0, chain, &cqe)
            })
            .unwrap();
    }
    let mut st0 = [0u8; 1];
    let mut st1 = [0u8; 1];
    ram.read(st0_addr, &mut st0).unwrap();
    ram.read(st1_addr, &mut st1).unwrap();
    assert_eq!(st0[0], Status::OK.into());
    assert_eq!(st1[0], Status::OK.into());

    // Now request 2 (read of cluster 3) must proceed via Readv SQE and see zeros + payload1 + zeros.
    queue
        .handle_desc(0, &irq_sender, |chain| {
            let BufferAction::Sqe(sqe) = VirtioIoUring::handle_desc(&mut block, 0, chain).unwrap()
            else {
                panic!("expected Read SQE after cluster 3 commit");
            };
            unsafe { ring.submission().push(&sqe) }.unwrap();
            ring.submit_and_wait(1).unwrap();
            let cqe = ring.completion().next().unwrap();
            let len = block.complete_desc(0, chain, &cqe).unwrap();
            Ok(QStatus::Done { len })
        })
        .unwrap();
    let mut read_back = vec![0u8; 4096];
    ram.read(buf2_addr, &mut read_back).unwrap();
    let mut expected = vec![0u8; 4096];
    expected[512..1536].copy_from_slice(&payload1);
    assert_eq!(read_back, expected);

    // Flush metadata and verify full data + qemu-img check.
    let req3_addr = REQ_ADDR + 0xc0;
    let st3_addr = STATUS_ADDR + 0x30;
    ram.write(
        req3_addr,
        Request {
            type_: RequestType::FLUSH,
            reserved: 0,
            sector: 0,
        }
        .as_bytes(),
    )
    .unwrap();
    ram.write(st3_addr, &[0xff]).unwrap();
    guest_q.add_desc(
        &[(req3_addr, size_of::<Request>() as u32)],
        &[(st3_addr, 1)],
    );
    queue
        .handle_desc(0, &irq_sender, |chain| {
            let BufferAction::Sqe(sqe) = VirtioIoUring::handle_desc(&mut block, 0, chain).unwrap()
            else {
                panic!("expected Fsync SQE for Flush");
            };
            unsafe { ring.submission().push(&sqe) }.unwrap();
            ring.submit_and_wait(1).unwrap();
            let cqe = ring.completion().next().unwrap();
            let len = block.complete_desc(0, chain, &cqe).unwrap();
            Ok(QStatus::Done { len })
        })
        .unwrap();
    drop(block);

    if Command::new("qemu-img")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let check = Command::new("qemu-img")
            .args(["check", "--output=json"])
            .arg(&path)
            .output()
            .unwrap();
        let check_out = String::from_utf8_lossy(&check.stdout);
        assert!(check.status.success(), "{check_out}");
        assert!(
            check_out.contains("\"check-errors\": 0")
                && !check_out.contains("\"corruptions\"")
                && !check_out.contains("\"leaks\""),
            "unexpected qemu-img check output: {check_out}"
        );
    }
}
