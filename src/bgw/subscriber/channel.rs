//! Worker message lanes: a reliable control lane and a byte-budgeted callback
//! lane (findings C and J), plus the wake-up signal that lets the worker sleep
//! until there is work.
//!
//! The launcher delivers *control* messages (subscribe / unsubscribe /
//! new-config / shutdown) over the worker's `shm_mq`; the worker forwards them
//! onto the reliable `control` lane. NATS subscription tasks deliver *callback
//! payloads* onto the `callback` lane. Keeping the two apart lets the worker
//! serve control before a bounded batch of callbacks, so a callback flood
//! cannot starve control (J).
//!
//! # Delivery guarantees
//!
//! - **Control** is reliable: `send_control` never blocks (the upstream
//!   launcher mailbox already bounds the control rate, so the unbounded lane
//!   cannot grow without bound) and never drops an admitted message.
//! - **Callbacks** queue until their bytes reach the budget,
//!   `pgnats.subscription_queue_size` (default 256 MB; each message counts its
//!   payload plus `CALLBACK_OVERHEAD_BYTES`). Only a message that does not fit
//!   is dropped and counted (Core NATS is at-most-once); the worker logs drops.
//!   The budget is a hard bound on queued memory (C), in bytes, so it holds
//!   for any message size. `send_callback` never blocks, so the NATS
//!   subscription buffers in front of it stay empty.
//!
//! # Waking the worker
//!
//! The worker sleeps in `WaitLatchOrSocket` on its latch and on the read end
//! of a socket pair. Every enqueue writes one byte to the other end (coalesced
//! by a flag), so the worker wakes as soon as a message arrives. The write is
//! a plain `write(2)` from a tokio thread: no PostgreSQL function is called
//! off the worker's main thread.

use std::{
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{channel, Receiver, Sender},
        Arc,
    },
};

use tokio::sync::mpsc as tokio_mpsc;

pub use tokio::sync::mpsc::error::TryRecvError;

use super::message::InternalWorkerMessage;

/// Bytes charged per queued callback on top of its payload: the message
/// itself, its `Arc` headers and the queue slot.
pub const CALLBACK_OVERHEAD_BYTES: usize = 64;

/// Maximum callbacks processed before the worker re-checks the control lane.
pub const CALLBACK_BATCH_SIZE: usize = 64;

/// Maximum wall-clock time (ms) for one callback batch before re-checking
/// control, so a single slow callback cannot hold the control lane hostage.
pub const CALLBACK_BATCH_TIME_SLICE_MS: u64 = 50;

/// Maximum wall-clock time (ms) the worker spends servicing control + callbacks
/// per outer loop iteration, so periodic extension-status / migration checks
/// still run during a continuous callback flood.
pub const OUTER_SERVICE_BUDGET_MS: u64 = 250;

/// Shared counters for the worker message lanes.
#[derive(Debug, Default)]
pub struct WorkerMetrics {
    /// Callback payloads dropped: by the byte budget, or by async-nats when a
    /// subscription buffer was full (reported through a bounded event queue,
    /// so that part is a lower bound).
    dropped_callbacks: AtomicU64,
}

impl WorkerMetrics {
    pub(crate) fn record_drop(&self) {
        self.dropped_callbacks.fetch_add(1, Ordering::Relaxed);
    }

    /// Cumulative number of callback payloads dropped.
    pub fn dropped_callbacks(&self) -> u64 {
        self.dropped_callbacks.load(Ordering::Relaxed)
    }
}

struct WakeShared {
    tx: UnixStream,
    /// Set by the first enqueue after the worker last consumed wake-ups, so a
    /// burst writes one byte instead of one per message.
    pending: AtomicBool,
}

/// Wakes the worker main loop. Cloneable, callable from any thread.
#[derive(Clone)]
pub struct WorkerWaker {
    shared: Arc<WakeShared>,
}

impl WorkerWaker {
    pub fn wake(&self) {
        // AcqRel pairs with the swap in `WakeReceiver::reset`: if this swap
        // sees `true`, the worker's later reset reads this release, so the
        // message enqueued before it is visible to the worker's next drain.
        if !self.shared.pending.swap(true, Ordering::AcqRel) {
            // Nonblocking; WouldBlock means wake-ups are already queued.
            let _ = (&self.shared.tx).write(&[1u8]);
        }
    }
}

/// Worker side of the wake-up signal.
pub struct WakeReceiver {
    rx: UnixStream,
    shared: Arc<WakeShared>,
}

impl WakeReceiver {
    /// Descriptor to wait on (readable when a wake-up is pending).
    pub fn fd(&self) -> RawFd {
        self.rx.as_raw_fd()
    }

    /// Consume pending wake-ups. Call after waking and before draining the
    /// lanes, so a message enqueued after the drain wakes the worker again.
    pub fn reset(&self) {
        let mut buf = [0u8; 64];
        loop {
            match (&self.rx).read(&mut buf) {
                Ok(0) => break,
                Ok(n) if n < buf.len() => break,
                Ok(_) => continue,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        self.shared.pending.swap(false, Ordering::AcqRel);
    }
}

fn wake_pair() -> std::io::Result<(WorkerWaker, WakeReceiver)> {
    let (tx, rx) = UnixStream::pair()?;
    tx.set_nonblocking(true)?;
    rx.set_nonblocking(true)?;
    let shared = Arc::new(WakeShared {
        tx,
        pending: AtomicBool::new(false),
    });
    Ok((
        WorkerWaker {
            shared: shared.clone(),
        },
        WakeReceiver { rx, shared },
    ))
}

/// Bytes a queued callback counts against the budget.
fn callback_cost(msg: &InternalWorkerMessage) -> usize {
    let len = match msg {
        InternalWorkerMessage::CallbackCall { data, .. } => data.len(),
        _ => 0,
    };
    len.saturating_add(CALLBACK_OVERHEAD_BYTES)
}

/// Pending callback bytes and their limit, shared by senders and the worker.
struct ByteBudget {
    used: AtomicUsize,
    limit: usize,
}

impl ByteBudget {
    /// Reserve `cost` bytes. A message larger than the whole budget is still
    /// admitted into an empty queue, so it is not dropped for its size alone.
    fn try_reserve(&self, cost: usize) -> bool {
        let mut used = self.used.load(Ordering::Acquire);
        loop {
            let fits = used
                .checked_add(cost)
                .is_some_and(|total| total <= self.limit);
            if !fits && used != 0 {
                return false;
            }
            match self.used.compare_exchange_weak(
                used,
                used.saturating_add(cost),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(current) => used = current,
            }
        }
    }

    fn release(&self, cost: usize) {
        self.used.fetch_sub(cost, Ordering::AcqRel);
    }
}

/// Receive half of the callback lane, owned by the worker main loop.
pub struct CallbackReceiver {
    inner: tokio_mpsc::UnboundedReceiver<InternalWorkerMessage>,
    budget: Arc<ByteBudget>,
    depth: Arc<AtomicUsize>,
}

impl CallbackReceiver {
    /// Nonblocking receive; returns the message's bytes to the budget.
    pub fn try_recv(&mut self) -> Result<InternalWorkerMessage, TryRecvError> {
        let msg = self.inner.try_recv()?;
        self.depth.fetch_sub(1, Ordering::Relaxed);
        self.budget.release(callback_cost(&msg));
        Ok(msg)
    }

    /// Current number of pending callback payloads.
    pub fn depth(&self) -> usize {
        self.depth.load(Ordering::Relaxed)
    }
}

/// Send halves of the worker message lanes, cloneable for the NATS tasks.
#[derive(Clone)]
pub struct WorkerChannels {
    control: Sender<InternalWorkerMessage>,
    callback: tokio_mpsc::UnboundedSender<InternalWorkerMessage>,
    budget: Arc<ByteBudget>,
    depth: Arc<AtomicUsize>,
    waker: WorkerWaker,
    metrics: Arc<WorkerMetrics>,
}

/// Receive halves, owned by the worker main loop.
pub struct WorkerReceivers {
    pub(super) control: Receiver<InternalWorkerMessage>,
    pub(super) callback: CallbackReceiver,
    pub(super) wake: WakeReceiver,
}

impl WorkerChannels {
    /// `budget_bytes`: pending callback bytes before new ones are dropped
    /// (`pgnats.subscription_queue_size`).
    pub fn new(budget_bytes: usize) -> std::io::Result<(Self, WorkerReceivers)> {
        let (control_tx, control_rx) = channel();
        let (callback_tx, callback_rx) = tokio_mpsc::unbounded_channel();
        let (waker, wake) = wake_pair()?;
        let budget = Arc::new(ByteBudget {
            used: AtomicUsize::new(0),
            limit: budget_bytes.max(1),
        });
        let depth = Arc::new(AtomicUsize::new(0));

        Ok((
            Self {
                control: control_tx,
                callback: callback_tx,
                budget: budget.clone(),
                depth: depth.clone(),
                waker,
                metrics: Arc::new(WorkerMetrics::default()),
            },
            WorkerReceivers {
                control: control_rx,
                callback: CallbackReceiver {
                    inner: callback_rx,
                    budget,
                    depth,
                },
                wake,
            },
        ))
    }

    /// Enqueue a control message. Reliable and nonblocking.
    pub fn send_control(&self, msg: InternalWorkerMessage) {
        // Unbounded lane: `send` never blocks, and the lane is drained in full
        // every outer worker iteration. Its inputs are finite — the launcher's
        // shm_mq (bounded by the per-worker mailbox), one Subscribe per catalog
        // row in restore_state, and one UnsubscribeSubject on a subscribe
        // failure — so it cannot grow without bound. A hard capacity would make
        // control delivery fallible; reliability is why this lane is unbounded.
        if self.control.send(msg).is_ok() {
            self.waker.wake();
        }
    }

    /// Enqueue a callback payload unless the byte budget is used up, in which
    /// case it is dropped and counted. Returns `true` when enqueued. Never
    /// blocks.
    pub fn try_send_callback(&self, msg: InternalWorkerMessage) -> bool {
        let cost = callback_cost(&msg);
        if !self.budget.try_reserve(cost) {
            self.metrics.record_drop();
            return false;
        }
        // Count before sending so the worker's decrement can never underflow.
        self.depth.fetch_add(1, Ordering::Relaxed);
        if self.callback.send(msg).is_ok() {
            self.waker.wake();
            true
        } else {
            self.depth.fetch_sub(1, Ordering::Relaxed);
            self.budget.release(cost);
            false
        }
    }

    pub fn metrics(&self) -> &Arc<WorkerMetrics> {
        &self.metrics
    }
}

impl WorkerReceivers {
    pub fn callback_depth(&self) -> usize {
        self.callback.depth()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::bgw::subscriber::message::InternalWorkerMessage;

    fn callback(subject: &str, data: &[u8]) -> InternalWorkerMessage {
        InternalWorkerMessage::CallbackCall {
            subject: Arc::from(subject),
            data: Arc::from(data),
        }
    }

    /// Wake-up bytes queued for the worker (consumes them).
    fn take_wake_bytes(rx: &WorkerReceivers) -> usize {
        let mut buf = [0u8; 16];
        (&rx.wake.rx).read(&mut buf).unwrap_or(0)
    }

    #[test]
    fn test_callback_lane_is_bounded_by_bytes_and_counts_drops() {
        // Room for exactly four 36-byte payloads (36 + 64 overhead = 100).
        let (tx, mut rx) = WorkerChannels::new(400).unwrap();
        let payload = [7u8; 36];
        for _ in 0..4 {
            assert!(tx.try_send_callback(callback("s", &payload)));
        }
        assert_eq!(rx.callback_depth(), 4);

        // The next one does not fit: dropped and counted, never blocking.
        assert!(!tx.try_send_callback(callback("s", &payload)));
        assert_eq!(tx.metrics().dropped_callbacks(), 1);

        // Draining returns the bytes; the next one fits again, in order.
        assert!(rx.callback.try_recv().is_ok());
        assert!(tx.try_send_callback(callback("s", &[2])));
        for _ in 0..3 {
            assert!(rx.callback.try_recv().is_ok());
        }
        assert!(matches!(
            rx.callback.try_recv(),
            Ok(InternalWorkerMessage::CallbackCall { data, .. }) if data.as_ref() == [2]
        ));
        assert_eq!(rx.callback_depth(), 0);
        assert_eq!(tx.budget.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_oversized_message_only_enters_empty_queue() {
        let (tx, mut rx) = WorkerChannels::new(100).unwrap();
        assert!(tx.try_send_callback(callback("s", &[0u8; 1000])));
        // Anything else waits for the queue to empty.
        assert!(!tx.try_send_callback(callback("s", &[1])));
        assert!(rx.callback.try_recv().is_ok());
        assert!(tx.try_send_callback(callback("s", &[1])));
    }

    #[test]
    fn test_send_callback_to_closed_worker_returns_bytes() {
        let (tx, rx) = WorkerChannels::new(1 << 20).unwrap();
        drop(rx);
        assert!(!tx.try_send_callback(callback("s", &[1])));
        assert_eq!(tx.budget.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_enqueue_wakes_worker_once_per_reset() {
        let (tx, rx) = WorkerChannels::new(1 << 20).unwrap();
        assert_eq!(take_wake_bytes(&rx), 0);

        // A burst writes one wake-up byte.
        for _ in 0..10 {
            assert!(tx.try_send_callback(callback("s", &[1])));
        }
        assert_eq!(take_wake_bytes(&rx), 1);

        // Until the worker resets, further enqueues write nothing more.
        assert!(tx.try_send_callback(callback("s", &[1])));
        assert_eq!(take_wake_bytes(&rx), 0);

        // After a reset, the next enqueue (control too) wakes again.
        rx.wake.reset();
        tx.send_control(InternalWorkerMessage::UnsubscribeSubject {
            subject: Arc::from("s"),
            reason: String::new(),
        });
        assert_eq!(take_wake_bytes(&rx), 1);
    }

    #[test]
    fn test_control_lane_is_reliable() {
        let (tx, rx) = WorkerChannels::new(1 << 20).unwrap();
        tx.send_control(InternalWorkerMessage::Subscribe {
            register: true,
            subject: "sub".into(),
            fn_name: "fn".into(),
        });
        assert!(matches!(
            rx.control.try_recv(),
            Ok(InternalWorkerMessage::Subscribe { .. })
        ));
    }
}
