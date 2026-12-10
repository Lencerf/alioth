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

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::Arc;
use std::sync::atomic::{self, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{hint, io, iter};

use io_uring::cqueue::Entry as Cqe;
use io_uring::squeue::Entry as Sqe;
use io_uring::{IoUring as Ring, SubmissionQueue, opcode, types};

use crate::sync::notifier::Notifier;
use crate::virtio::dev::{
    ActiveBackend, Backend, BackendEvent, Context, StartParam, TOKEN_WARKER, Virtio, Worker,
    WorkerParam, WorkerState,
};
use crate::virtio::queue::{DescChain, Queue, Status, VirtQueue};
use crate::virtio::{IrqSender, Result};

/// Maximum adaptive busy-polling window before sleeping in `io_uring_enter`.
const POLL_MAX_NS: u64 = 128_000;
/// Shorter polling cap when many requests are already in flight so the worker
/// does not starve host I/O or crypto threads on large sequential workloads.
const POLL_HIGH_QD_NS: u64 = 25_000;
const POLL_INIT_NS: u64 = 8_000;
/// Maximum CQE batch size and coalescing window before injecting a queue IRQ
/// under high concurrency (low queue depth and idle queues flush immediately).
const IRQ_COALESCE_BATCH: u16 = 8;
const IRQ_COALESCE_NS: u64 = 12_000;

#[derive(Debug)]
pub enum BufferAction {
    Sqe(Sqe),
    Written(u32),
    Break,
}

pub trait VirtioIoUring: Virtio {
    fn activate<Q, S>(&mut self, feature: u128, ring: &mut ActiveIoUring<'_, Q, S>) -> Result<()>
    where
        Q: VirtQueue,
        S: IrqSender;

    fn handle_desc(&mut self, q_index: u16, chain: &mut DescChain) -> Result<BufferAction>;

    fn complete_desc(&mut self, q_index: u16, chain: &mut DescChain, cqe: &Cqe) -> Result<u32>;

    fn reset(&mut self) {}
}

const TOKEN_QUEUE: u64 = 1 << 62;
const TOKEN_DESCRIPTOR: u64 = (1 << 62) | (1 << 61);
const TOKEN_CANCEL: u64 = 1 << 60;

/// How long to wait for in-flight requests when leaving the event loop.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub struct IoUring {
    notifier: Arc<Notifier>,
    notifier_token: u64,
}

impl IoUring {
    fn submit_notifier(&self, sq: &mut SubmissionQueue) -> Result<()> {
        let fd = types::Fd(self.notifier.as_fd().as_raw_fd());
        let poll = opcode::PollAdd::new(fd, libc::EPOLLIN as _).multi(true);
        let entry = poll.build().user_data(self.notifier_token);
        unsafe { sq.push(&entry) }.unwrap();
        Ok(())
    }

    pub fn spawn_worker<D, S>(
        dev: D,
        param: WorkerParam<S>,
    ) -> Result<(JoinHandle<()>, Arc<Notifier>)>
    where
        D: VirtioIoUring,
        S: IrqSender,
    {
        let notifier = Notifier::new()?;
        let ring = IoUring {
            notifier: Arc::new(notifier),
            notifier_token: 0,
        };
        Worker::spawn(dev, ring, param)
    }
}

impl BackendEvent for Cqe {
    fn token(&self) -> u64 {
        self.user_data()
    }
}

const RING_SIZE: u16 = 256;
const QUEUE_RESERVE_SIZE: u16 = 1;

fn create_ring() -> io::Result<Ring> {
    Ring::builder()
        .setup_single_issuer()
        .setup_defer_taskrun()
        .setup_taskrun_flag()
        .setup_no_sqarray()
        .build(RING_SIZE as u32)
        .or_else(|_| {
            Ring::builder()
                .setup_single_issuer()
                .setup_defer_taskrun()
                .setup_taskrun_flag()
                .build(RING_SIZE as u32)
        })
        .or_else(|_| Ring::new(RING_SIZE as u32))
}

impl<D> Backend<D> for IoUring
where
    D: VirtioIoUring,
{
    fn register_notifier(&mut self, token: u64) -> Result<Arc<Notifier>> {
        self.notifier_token = token;
        Ok(self.notifier.clone())
    }

    fn reset(&self, dev: &mut D) -> Result<()> {
        dev.reset();
        Ok(())
    }

    fn event_loop<S, Q>(
        &mut self,
        context: &mut Context<D, S>,
        queues: &mut [Option<Queue<Q>>],
        param: &StartParam<S>,
    ) -> Result<()>
    where
        S: IrqSender,
        Q: VirtQueue,
    {
        let submit_counts = iter::repeat_n(0, queues.len()).collect();
        // One entry for the worker notifier, and a reserve for each queue
        // that submit_buffers() may take even if no shared entry is left.
        let num_queues = queues.iter().flatten().count() as u16;
        let mut active_ring = ActiveIoUring {
            ring: create_ring()?,
            shared_count: RING_SIZE - 1 - num_queues * QUEUE_RESERVE_SIZE,
            irq_sender: &*param.irq_sender,
            notifiers: param.notifiers.as_deref().unwrap_or(&[]),
            queues,
            submit_counts,
        };
        self.submit_notifier(&mut active_ring.ring.submission())?;
        context.dev.activate(param.feature, &mut active_ring)?;

        if let Some(notifiers) = &param.notifiers {
            let sq = &mut active_ring.ring.submission();
            for (index, notifier) in notifiers.iter().enumerate() {
                if context.dev.notifier_offloaded(index as u16)? {
                    continue;
                }
                submit_queue_notifier(index as u16, notifier, sq)?;
                active_ring.shared_count -= 1;
            }
        }

        let ret = active_ring.run(context);
        let drained = active_ring.drain();
        ret.and(drained)
    }
}

pub struct ActiveIoUring<'a, Q, S>
where
    Q: VirtQueue,
{
    ring: Ring,
    pub queues: &'a mut [Option<Queue<Q>>],
    pub irq_sender: &'a S,
    pub notifiers: &'a [Notifier],
    shared_count: u16,
    submit_counts: Box<[u16]>,
}

fn submit_queue_notifier(index: u16, notifier: &Notifier, sq: &mut SubmissionQueue) -> Result<()> {
    let token = index as u64 | TOKEN_QUEUE;

    let fd = types::Fd(notifier.as_fd().as_raw_fd());
    let poll = opcode::PollAdd::new(fd, libc::EPOLLIN as _).multi(true);
    let entry = poll.build().user_data(token);
    unsafe { sq.push(&entry) }.unwrap();
    Ok(())
}

impl<Q, S> ActiveIoUring<'_, Q, S>
where
    Q: VirtQueue,
    S: IrqSender,
{
    /// Registers a single file descriptor in the ring's fixed-file table so
    /// subsequent SQEs can use `types::Fixed(0)` without per-op fd lookup.
    pub fn register_file(&self, fd: BorrowedFd<'_>) -> Option<u32> {
        self.ring
            .submitter()
            .register_files(&[fd.as_raw_fd()])
            .ok()
            .map(|()| 0)
    }

    fn has_ready_work<D>(
        &mut self,
        context: &Context<D, S>,
        broke: &[bool],
        needs_submit: &mut [bool],
    ) -> bool
    where
        D: VirtioIoUring,
    {
        let mut ready = !self.ring.completion().is_empty()
            || self.ring.submission().taskrun()
            || context.has_wake_event();
        for (i, q) in self.queues.iter().enumerate() {
            if !broke[i]
                && let Some(queue) = q
                && queue.desc_avail()
            {
                needs_submit[i] = true;
                ready = true;
            }
        }
        ready
    }

    fn run<D>(&mut self, context: &mut Context<D, S>) -> Result<()>
    where
        D: VirtioIoUring,
    {
        let adaptive_poll = context.dev.adaptive_poll();
        let n_queues = self.queues.len();
        let mut pending_irq_delta = vec![0u16; n_queues];
        let mut irq_deadlines: Vec<Option<Instant>> = vec![None; n_queues];
        let mut needs_submit = vec![false; n_queues];
        let mut broke = vec![false; n_queues];
        let mut poll_ns: u64 = 0;
        let mut notifications_disabled = false;

        // Submit initial poll notifiers and wait for the first event.
        self.ring.submit_and_wait(1)?;

        loop {
            let mut did_cqe = false;
            let mut wake_pending = context.has_wake_event();
            let mut synced_ram = false;

            {
                let mut cq = self.ring.completion();
                for entry in &mut cq {
                    did_cqe = true;
                    let token = entry.user_data();
                    if token == TOKEN_WARKER {
                        wake_pending = true;
                    } else if token & TOKEN_DESCRIPTOR == TOKEN_DESCRIPTOR {
                        let buffer_key = token as u32;
                        let q_index = buffer_key as u16;
                        let chain_id = (buffer_key >> 16) as u16;
                        if let Some(submit_count) = self.submit_counts.get_mut(q_index as usize) {
                            if *submit_count > QUEUE_RESERVE_SIZE {
                                self.shared_count += 1;
                            }
                            *submit_count = submit_count.saturating_sub(1);
                        }
                        if let Some(Some(queue)) = self.queues.get_mut(q_index as usize) {
                            let delta = queue.finish_deferred(chain_id, |chain| {
                                context.dev.complete_desc(q_index, chain, &entry)
                            })?;
                            let qi = q_index as usize;
                            if delta > 0 {
                                pending_irq_delta[qi] = pending_irq_delta[qi].saturating_add(delta);
                            }
                            needs_submit[qi] = true;
                            broke[qi] = false;
                        } else {
                            log::error!("{}: invalid queue index {q_index}", context.dev.name());
                        }
                    } else if token & TOKEN_QUEUE == TOKEN_QUEUE {
                        let index = token as u16;
                        if let Some(slot) = needs_submit.get_mut(index as usize) {
                            *slot = true;
                            broke[index as usize] = false;
                        }
                    } else {
                        unreachable!()
                    }
                }
            }

            if wake_pending {
                // Always flush pending IRQs before handling lifecycle wake events.
                for (q_index, delta) in pending_irq_delta.iter_mut().enumerate() {
                    if *delta > 0 {
                        if let Some(Some(queue)) = self.queues.get(q_index) {
                            queue.flush_deferred_irq(q_index as u16, *delta, self.irq_sender);
                        }
                        *delta = 0;
                        irq_deadlines[q_index] = None;
                    }
                }
                context.sync_ram(self)?;
                synced_ram = true;
                context.handle_wake_events(self)?;
                if context.state != WorkerState::Running {
                    return Ok(());
                }
            }

            let mut submitted_any = false;
            for q_index in 0..n_queues {
                if needs_submit[q_index] {
                    needs_submit[q_index] = false;
                    if !synced_ram {
                        context.sync_ram(self)?;
                        synced_ram = true;
                    }
                    let (progressed, did_break) = self.submit_buffers_inner(
                        &mut context.dev,
                        q_index as u16,
                        notifications_disabled,
                    )?;
                    submitted_any |= progressed;
                    broke[q_index] = did_break;
                }
            }

            // Submit newly queued SQEs before deciding whether to coalesce IRQs so
            // synchronous buffered completions can batch into a single IRQ.
            if adaptive_poll && !self.ring.submission().is_empty() {
                self.ring.submit()?;
            }

            // Flush coalesced queue IRQs when a batch is full, the queue is at low
            // depth/idle (0 ns penalty for QD=1), non-polling, or the short window expired.
            let mut now_cached: Option<Instant> = None;
            let mut has_pending_irq = false;
            for q_index in 0..n_queues {
                let delta = pending_irq_delta[q_index];
                if delta == 0 {
                    continue;
                }
                let should_flush = if !adaptive_poll || delta >= IRQ_COALESCE_BATCH {
                    true
                } else {
                    let q_in_flight = self.submit_counts[q_index];
                    let has_more_io = !self.ring.completion().is_empty()
                        || (!broke[q_index]
                            && self.queues[q_index].as_ref().is_some_and(Queue::desc_avail));
                    if delta == 1 && q_in_flight < 4 && !has_more_io {
                        true
                    } else {
                        let now = *now_cached.get_or_insert_with(Instant::now);
                        let dl = *irq_deadlines[q_index]
                            .get_or_insert_with(|| now + Duration::from_nanos(IRQ_COALESCE_NS));
                        now >= dl
                    }
                };
                if should_flush {
                    if let Some(Some(queue)) = self.queues.get(q_index) {
                        queue.flush_deferred_irq(q_index as u16, delta, self.irq_sender);
                    }
                    pending_irq_delta[q_index] = 0;
                    irq_deadlines[q_index] = None;
                } else {
                    has_pending_irq = true;
                }
            }

            if adaptive_poll {
                let in_flight: u16 = self.submit_counts.iter().copied().sum();
                let poll_cap = if in_flight > 4 {
                    POLL_HIGH_QD_NS
                } else {
                    POLL_MAX_NS
                };
                if did_cqe || submitted_any {
                    poll_ns = if poll_ns == 0 {
                        POLL_INIT_NS.min(poll_cap)
                    } else {
                        (poll_ns * 2).min(poll_cap)
                    };
                    if !notifications_disabled {
                        for q in self.queues.iter().flatten() {
                            q.enable_notification(false);
                        }
                        notifications_disabled = true;
                    }
                    if self.has_ready_work(context, &broke, &mut needs_submit) {
                        if self.ring.submission().taskrun() {
                            self.ring.submit()?;
                        }
                        continue;
                    }
                }

                let cur_poll_ns = poll_ns.min(poll_cap);
                if cur_poll_ns > 0 || has_pending_irq {
                    let mut deadline = Instant::now() + Duration::from_nanos(cur_poll_ns);
                    for dl in irq_deadlines.iter().flatten() {
                        if *dl < deadline {
                            deadline = *dl;
                        }
                    }
                    let mut found = false;
                    let mut spins = 0u32;
                    loop {
                        if self.has_ready_work(context, &broke, &mut needs_submit) {
                            found = true;
                            break;
                        }
                        spins = spins.wrapping_add(1);
                        if spins & 0x1f == 0 && Instant::now() >= deadline {
                            break;
                        }
                        hint::spin_loop();
                    }
                    if found {
                        if self.ring.submission().taskrun() {
                            self.ring.submit()?;
                        }
                        continue;
                    }
                    // If we broke out because an IRQ coalescing deadline expired,
                    // flush those IRQs now and re-check before sleeping.
                    if has_pending_irq {
                        for (q_index, delta) in pending_irq_delta.iter_mut().enumerate() {
                            if *delta > 0 {
                                if let Some(Some(queue)) = self.queues.get(q_index) {
                                    queue.flush_deferred_irq(
                                        q_index as u16,
                                        *delta,
                                        self.irq_sender,
                                    );
                                }
                                *delta = 0;
                                irq_deadlines[q_index] = None;
                            }
                        }
                        continue;
                    }
                }

                // Never sleep while holding an unsent coalesced IRQ.
                for (q_index, delta) in pending_irq_delta.iter_mut().enumerate() {
                    if *delta > 0 {
                        if let Some(Some(queue)) = self.queues.get(q_index) {
                            queue.flush_deferred_irq(q_index as u16, *delta, self.irq_sender);
                        }
                        *delta = 0;
                        irq_deadlines[q_index] = None;
                    }
                }

                let prev_poll_ns = cur_poll_ns;
                poll_ns = 0;

                if notifications_disabled {
                    for q in self.queues.iter().flatten() {
                        q.enable_notification(true);
                    }
                    atomic::fence(Ordering::SeqCst);
                    notifications_disabled = false;
                    if self.has_ready_work(context, &broke, &mut needs_submit) {
                        if self.ring.submission().taskrun() {
                            self.ring.submit()?;
                        }
                        poll_ns = prev_poll_ns.max(POLL_INIT_NS).min(poll_cap);
                        continue;
                    }
                }

                let sleep_start = Instant::now();
                self.ring.submit_and_wait(1)?;
                let waited_ns = sleep_start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                if prev_poll_ns > 0 && waited_ns <= poll_cap {
                    // Event arrived shortly after our poll window expired (e.g. NVMe
                    // completion latency); adapt poll_ns upward to catch the next one.
                    poll_ns = prev_poll_ns
                        .saturating_add(waited_ns)
                        .saturating_add(16_000)
                        .min(poll_cap);
                }
                continue;
            }

            self.ring.submit_and_wait(1)?;
        }
    }

    /// Cancels in-flight descriptor requests and waits for all of them to
    /// complete.
    ///
    /// Requests like reading from a tap device may never complete by
    /// themselves, and closing the ring does not wait for the kernel to
    /// finish them. Without draining, the kernel could still write into
    /// guest memory after the worker drops the chains and the snapshots they
    /// hold, i.e. after the memory may be unmapped and reused.
    ///
    /// The results are discarded. The device is being reset or shut down,
    /// so the guest does not expect the chains back.
    ///
    /// Some requests cannot be cancelled, e.g. block I/O on a hung NFS
    /// mount. Waiting is bounded by [`DRAIN_TIMEOUT`] so that a reset or a
    /// VM shutdown does not hang forever. If requests are still in flight
    /// after that, or draining fails, the chains and their snapshots are
    /// leaked instead: the memory stays mapped even after it is removed from
    /// the guest.
    fn drain(&mut self) -> Result<()> {
        let ret = self.try_drain();
        match &ret {
            Ok(0) => {}
            Ok(n) => log::error!(
                "{n} io_uring requests still in flight after {DRAIN_TIMEOUT:?}, leaking guest memory"
            ),
            Err(e) => {
                log::error!("failed to drain io_uring requests, leaking guest memory: {e:?}")
            }
        }
        if !matches!(ret, Ok(0)) {
            for queue in self.queues.iter_mut().flatten() {
                queue.leak_deferred();
            }
        }
        self.submit_counts.fill(0);
        ret.map(|_| ())
    }

    /// Returns the number of requests still in flight at the deadline.
    fn try_drain(&mut self) -> Result<usize> {
        let mut in_flight: usize = self.submit_counts.iter().map(|c| *c as usize).sum();
        if in_flight == 0 {
            return Ok(0);
        }
        // Cancel every request in the ring at once. This also ends the
        // polls on the notifiers, which is fine since the loop is done.
        let cancel = opcode::AsyncCancel2::new(types::CancelBuilder::any())
            .build()
            .user_data(TOKEN_CANCEL);
        while unsafe { self.ring.submission().push(&cancel) }.is_err() {
            self.ring.submit()?;
        }
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while in_flight > 0 {
            let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let timeout = types::Timespec::from(timeout);
            let args = types::SubmitArgs::new().timespec(&timeout);
            match self.ring.submitter().submit_with_args(1, &args) {
                Ok(_) => {}
                Err(e) if matches!(e.raw_os_error(), Some(libc::ETIME | libc::EINTR)) => {}
                Err(e) => return Err(e.into()),
            }
            let done = (self.ring.completion())
                .filter(|cqe| cqe.user_data() & TOKEN_DESCRIPTOR == TOKEN_DESCRIPTOR)
                .count();
            in_flight = in_flight.saturating_sub(done);
        }
        Ok(in_flight)
    }

    fn submit_buffers<D>(&mut self, dev: &mut D, q_index: u16) -> Result<()>
    where
        D: VirtioIoUring,
    {
        let _ = self.submit_buffers_inner(dev, q_index, false)?;
        Ok(())
    }

    fn submit_buffers_inner<D>(
        &mut self,
        dev: &mut D,
        q_index: u16,
        polled: bool,
    ) -> Result<(bool, bool)>
    where
        D: VirtioIoUring,
    {
        let Some(Some(q)) = self.queues.get_mut(q_index as usize) else {
            log::error!("{}: invalid queue index {q_index}", dev.name());
            return Ok((false, false));
        };
        let submit_count = self.submit_counts.get_mut(q_index as usize).unwrap();
        let mut sq = self.ring.submission();
        let mut progressed = false;
        let mut did_break = false;

        let handle = |chain: &mut DescChain| {
            if *submit_count >= QUEUE_RESERVE_SIZE && self.shared_count == 0 {
                log::debug!("{}: queue-{q_index}: no more free entries", dev.name());
                did_break = true;
                return Ok(Status::Break);
            };
            match dev.handle_desc(q_index, chain)? {
                BufferAction::Sqe(sqe) => {
                    let buffer_key = ((chain.id() as u64) << 16) | q_index as u64;
                    let sqe = sqe.user_data(buffer_key | TOKEN_DESCRIPTOR);
                    if unsafe { sq.push(&sqe) }.is_err() {
                        log::error!("{}: queue-{q_index}: unexpected full queue", dev.name());
                        did_break = true;
                        return Ok(Status::Break);
                    }
                    *submit_count += 1;
                    if *submit_count > QUEUE_RESERVE_SIZE {
                        self.shared_count -= 1;
                    }
                    progressed = true;
                    Ok(Status::Deferred)
                }
                BufferAction::Written(len) => {
                    progressed = true;
                    Ok(Status::Done { len })
                }
                BufferAction::Break => {
                    did_break = true;
                    Ok(Status::Break)
                }
            }
        };

        if polled {
            q.handle_desc_polled(q_index, self.irq_sender, handle)?;
        } else {
            q.handle_desc(q_index, self.irq_sender, handle)?;
        }
        Ok((progressed, did_break))
    }
}

impl<D, Q, S> ActiveBackend<D> for ActiveIoUring<'_, Q, S>
where
    D: VirtioIoUring,
    Q: VirtQueue,
    S: IrqSender,
{
    type Event = Cqe;
    type Q = Q;

    fn queues(&mut self) -> &mut [Option<Queue<Q>>] {
        self.queues
    }

    fn handle_event(&mut self, dev: &mut D, event: &Self::Event) -> Result<()> {
        let token = event.user_data();
        if token & TOKEN_DESCRIPTOR == TOKEN_DESCRIPTOR {
            let buffer_key = token as u32;
            let q_index = buffer_key as u16;
            let chain_id = (buffer_key >> 16) as u16;
            // Account for the completion first, so that drain() never waits
            // for a request that has already completed.
            if let Some(submit_count) = self.submit_counts.get_mut(q_index as usize) {
                if *submit_count > QUEUE_RESERVE_SIZE {
                    self.shared_count += 1;
                }
                *submit_count = submit_count.saturating_sub(1);
            }
            let Some(Some(queue)) = self.queues.get_mut(q_index as usize) else {
                log::error!("{}: invalid queue index {q_index}", dev.name());
                return Ok(());
            };
            queue.handle_deferred(chain_id, q_index, self.irq_sender, |chain| {
                dev.complete_desc(q_index, chain, event)
            })?;

            self.submit_buffers(dev, q_index)
        } else if token & TOKEN_QUEUE == TOKEN_QUEUE {
            let index = token as u16;
            self.submit_buffers(dev, index)
        } else {
            unreachable!()
        }
    }

    fn handle_queue(&mut self, dev: &mut D, index: u16) -> Result<()> {
        self.submit_buffers(dev, index)
    }
}

#[cfg(test)]
#[path = "io_uring_test.rs"]
mod tests;
