use std::{
    cell::{Cell, RefCell},
    future::Future,
    pin::{pin, Pin},
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use pgrx::{pg_sys, PgXactCallbackEvent};

use crate::{
    config::{fetch_config, Config},
    constants::FDW_EXTENSION_NAME,
    nats_client::NatsClient,
};

thread_local! {
    pub static CTX: RefCell<Context> = RefCell::new(create_context());
    // Whether this transaction already has the commit/abort hooks from
    // `register_xact_end_hooks`.
    static XACT_HOOKS_REGISTERED: Cell<bool> = const { Cell::new(false) };
    // The last authorization result, for the statement/command/role it was
    // computed in (see `ensure_authorized`).
    static AUTHORIZED: RefCell<Option<(AuthKey, Config)>> = const { RefCell::new(None) };
    // The portal memory context that already has `statement_end_send` (see
    // `send_buffered_at_statement_end`), or null.
    static STATEMENT_END_SEND_CONTEXT: Cell<pg_sys::MemoryContext> =
        const { Cell::new(std::ptr::null_mut()) };
}

/// What an authorization result depends on, within one transaction: the
/// statement, the command within it (any catalog change in this transaction,
/// such as `ALTER SERVER` or `REVOKE`, advances the command counter), and the
/// current role (`SET ROLE`, `SECURITY DEFINER` functions).
#[derive(Clone, Copy, PartialEq, Eq)]
struct AuthKey {
    statement_start: pg_sys::TimestampTz,
    command_id: pg_sys::CommandId,
    user_id: pg_sys::Oid,
}

/// How often a wait on NATS stops to let PostgreSQL service a query cancel,
/// `statement_timeout` or `pg_terminate_backend()`.
const INTERRUPT_CHECK_INTERVAL: Duration = Duration::from_millis(50);

/// `rt.block_on(fut)`, but a pending query cancel, `statement_timeout` or
/// `pg_terminate_backend()` stops the wait. Every SQL-callable function waits
/// on NATS through this: a plain `block_on` cannot be interrupted, so a
/// backend waiting on an unreachable server (a flush, or a publish once the
/// client's send buffer is full) could only be stopped by SIGKILL, which
/// restarts the whole cluster.
///
/// `fut` is polled first with no timer (twice, see [`UntilTick`]), so an
/// operation that completes at once (the usual publish) costs nothing extra.
/// While it stays pending, the
/// wait returns to this, the backend's own thread, every
/// [`INTERRUPT_CHECK_INTERVAL`] to run `CHECK_FOR_INTERRUPTS()`. If an
/// interrupt is due, PostgreSQL raises its usual error, which unwinds as a
/// Rust panic: `fut` is dropped (the operation is abandoned, as on any
/// error) and the error is reported by the SQL function's wrapper.
pub(crate) fn block_on_interruptible<F: Future>(rt: &tokio::runtime::Runtime, fut: F) -> F::Output {
    let mut fut = pin!(fut);

    loop {
        let ready = rt.block_on(UntilTick {
            fut: fut.as_mut(),
            tick: None,
        });

        match ready {
            Some(output) => return output,
            None => pgrx::check_for_interrupts(),
        }
    }
}

/// Resolves to `Some(output)` when the inner future does, or to `None` after
/// [`INTERRUPT_CHECK_INTERVAL`]. The timer is created only once the inner
/// future has returned `Pending` twice in a row.
struct UntilTick<'a, F: Future> {
    fut: Pin<&'a mut F>,
    tick: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<F: Future> Future for UntilTick<'_, F> {
    type Output = Option<F::Output>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        if let Poll::Ready(output) = self.fut.as_mut().poll(cx) {
            return Poll::Ready(Some(output));
        }

        if self.tick.is_none() {
            // Poll once more before arming the timer: a future that only
            // yielded (every publish ends with `tokio::task::yield_now()`) is
            // ready now, and creating and cancelling a timer on each call
            // would roughly double the cost of a publish. A spurious poll is
            // always allowed.
            if let Poll::Ready(output) = self.fut.as_mut().poll(cx) {
                return Poll::Ready(Some(output));
            }
        }

        let tick = self
            .tick
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(INTERRUPT_CHECK_INTERVAL)));

        tick.as_mut().poll(cx).map(|()| None)
    }
}

/// Arranges for this backend's buffered publishes (`pgnats.publish_batch_size`)
/// to be sent when the current statement ends, whether it succeeds or fails.
///
/// PostgreSQL has no statement-end callback for extensions, but the running
/// portal's memory context is deleted when its statement is done, and an
/// error deletes it too (during abort cleanup). A reset callback on it
/// (`PortalContext`, registered once per portal) starts the send there. It
/// runs during cleanup, where nothing may block or raise an error, so it only
/// hands the messages to a task on the runtime
/// (`NatsClient::send_buffered_in_background`); the next pgnats call waits
/// for that task, so messages keep their order. Outside a portal (a
/// background worker), the commit/abort hooks, the next pgnats call and
/// backend exit send the buffer instead.
pub(crate) fn send_buffered_at_statement_end() {
    register_xact_end_hooks();

    // SAFETY: a backend global, read on the backend thread.
    let portal_context = unsafe { pg_sys::PortalContext };
    if portal_context.is_null() || STATEMENT_END_SEND_CONTEXT.get() == portal_context {
        return;
    }

    // SAFETY: the callback struct is allocated in the context it is registered
    // on, so it lives exactly as long as the registration; PostgreSQL calls it
    // once, when that context is reset or deleted.
    unsafe {
        let callback = pg_sys::MemoryContextAlloc(
            portal_context,
            std::mem::size_of::<pg_sys::MemoryContextCallback>(),
        )
        .cast::<pg_sys::MemoryContextCallback>();
        callback.write(pg_sys::MemoryContextCallback {
            func: Some(statement_end_send),
            arg: portal_context.cast(),
            next: std::ptr::null_mut(),
        });
        pg_sys::MemoryContextRegisterResetCallback(portal_context, callback);
    }
    STATEMENT_END_SEND_CONTEXT.set(portal_context);
}

/// The memory-context callback from [`send_buffered_at_statement_end`]: starts
/// sending the buffered publishes. Runs during cleanup (also after an error),
/// so it must not block, raise an error or unwind into PostgreSQL.
unsafe extern "C-unwind" fn statement_end_send(arg: *mut std::ffi::c_void) {
    let _ = std::panic::catch_unwind(|| {
        let _ = STATEMENT_END_SEND_CONTEXT.try_with(|registered| {
            if registered.get().cast() == arg {
                registered.set(std::ptr::null_mut());
            }
        });
        send_buffered_in_background();
    });
}

/// Starts sending buffered publishes without waiting, if the context exists
/// and is not in use. Safe at statement and transaction end: never blocks,
/// never raises an error.
fn send_buffered_in_background() {
    let _ = CTX.try_with(|ctx| {
        if let Ok(mut ctx) = ctx.try_borrow_mut() {
            let ctx = &mut *ctx;
            ctx.nats_connection.send_buffered_in_background(&ctx.rt);
        }
    });
}

/// Makes a rollback discard the acks this transaction pipelined with
/// `nats_publish_binary_stream_async`/`nats_put_binary_async`. Without it, a
/// failed ack from a rolled-back transaction stays queued and fails a later,
/// unrelated transaction's `nats_publish_stream_flush()` (or the automatic
/// drain in a later async publish).
///
/// Call before queueing an ack. On commit the queue is left alone: acks may be
/// flushed after the commit, as documented. A rollback to a savepoint does not
/// discard anything; only the top-level abort does.
pub(crate) fn discard_pending_acks_on_abort() {
    register_xact_end_hooks();
}

/// Registers, once per transaction, the hooks that run at its end: both clear
/// the cached authorization and start sending buffered publishes (as
/// published before the transaction ended, these are not transactional), and
/// an abort also discards queued acks. pgrx's
/// transaction callbacks fire once and are then cleared, so the hooks reset
/// the flag for the next transaction to register again.
fn register_xact_end_hooks() {
    if XACT_HOOKS_REGISTERED.get() {
        return;
    }

    // Both hooks run after commit/abort and must not panic.
    let _ = pgrx::register_xact_callback(PgXactCallbackEvent::Abort, || {
        XACT_HOOKS_REGISTERED.set(false);
        let _ = AUTHORIZED.try_with(|cached| cached.try_borrow_mut().map(|mut c| c.take()));
        // Dropping the ack futures only hands them to async-nats's acker over
        // a channel (no runtime needed).
        let _ = CTX.try_with(|ctx| {
            if let Ok(mut ctx) = ctx.try_borrow_mut() {
                ctx.nats_connection.discard_stream_acks();
            }
        });
        send_buffered_in_background();
    });
    let _ = pgrx::register_xact_callback(PgXactCallbackEvent::Commit, || {
        XACT_HOOKS_REGISTERED.set(false);
        let _ = AUTHORIZED.try_with(|cached| cached.try_borrow_mut().map(|mut c| c.take()));
        send_buffered_in_background();
    });

    XACT_HOOKS_REGISTERED.set(true);
}

/// Checks that the current role may use the broker configuration
/// (`fetch_authorized_config`: superuser, or USAGE on the foreign server) and
/// leaves that configuration in `AUTHORIZED`.
///
/// That check runs SPI queries, which cost far more than a publish: done on
/// every call it made a per-row `nats_publish_*` ~190x slower (0.23 s -> 44 s
/// for 500,000 rows). So the result is reused while its inputs cannot have
/// changed: within one statement, command and role ([`AuthKey`]), and never
/// past the end of the transaction. A failed check is never cached.
///
/// Compared with checking on every call, a change committed by *another*
/// session (a REVOKE, a role losing superuser) takes effect at this session's
/// next statement instead of partway through a running one.
fn ensure_authorized() {
    // SAFETY: plain reads of backend state, on the backend thread.
    let key = unsafe {
        AuthKey {
            statement_start: pg_sys::GetCurrentStatementStartTimestamp(),
            command_id: pg_sys::GetCurrentCommandId(false),
            user_id: pg_sys::GetUserId(),
        }
    };

    if AUTHORIZED.with_borrow(|cached| cached.as_ref().is_some_and(|(k, _)| *k == key)) {
        return;
    }

    // Raises an error (and caches nothing) if access is denied.
    let config = crate::config::fetch_authorized_config(FDW_EXTENSION_NAME);
    register_xact_end_hooks();
    AUTHORIZED.set(Some((key, config)));
}

pub struct Context {
    pub nats_connection: NatsClient,
    pub rt: tokio::runtime::Runtime,
}

pub(crate) fn with_authorized_context<R>(f: impl FnOnce(&mut Context) -> R) -> R {
    ensure_authorized();
    CTX.with_borrow_mut(|ctx| {
        // Refresh before using any cached handle. A new server/configuration must
        // not authorize use of credentials retained from the previous server.
        let changed = AUTHORIZED.with_borrow(|cached| {
            cached
                .as_ref()
                .map(|(_, config)| config)
                .filter(|config| ctx.nats_connection.config_changed(config))
                .cloned()
        });
        if let Some(config) = changed {
            block_on_interruptible(
                &ctx.rt,
                ctx.nats_connection.check_and_invalidate_connection(config),
            );
        }
        f(ctx)
    })
}

// The extension is useless without tokio runtime. It has to panic if the runtime cannot be initialized.
// pgrx will handle the panic properly.
//
// worker_threads(2), not the default (one thread per CPU core): this
// runtime is thread_local per Postgres backend (CTX above), and
// new_multi_thread()'s default spun up 25 OS threads per backend on this
// 24-core dev box (confirmed via /proc/<pid>/task) - with many concurrent
// backends each paying that cost, real oversubscription (e.g. 16 backends
// x 25 threads = 400 OS threads competing for 24 cores), measurably
// hurting aggregate publish throughput under connection-level
// parallelism. Switching to new_current_thread() (0 background threads)
// was tried first and made things far worse, not better - single-
// connection throughput dropped ~9x - because nothing then drives the
// async-nats client's write/flush loop between our synchronous
// block_on() calls, so each publish() effectively pays a full
// synchronous flush. A small fixed worker_threads(N) keeps that
// background-thread-driven reactor behavior (so throughput is unaffected
// at low concurrency) while still cutting the oversubscription at high
// connection counts.
//
// Lowering to worker_threads(1) was tried and REJECTED (2026-09-10), not
// just left alone: `nats_publish_from_sql.py --source-table
// nyse_bench_snapshot_price_exchange --batch-size 500 --workers 64`
// (the same config the pub_workers=24+ plateau was found on - see
// pgnats-publish-throughput memory) showed no measurable difference
// between worker_threads(1) and (2) once run-order drift was controlled
// for: two trials each, in REVERSED order (2,1,1,2), gave a monotonically
// INCREASING sequence regardless of which config ran (11.31M -> 11.92M ->
// 12.58M -> 12.77M rows/s) - the apparent per-pair gap flips sign between
// the two pairs, meaning it's pure warm-up/cache drift (the same
// run-order confound this project's own benchmark methodology already
// documents elsewhere), not a real worker_threads effect. Kept at 2.
#[allow(clippy::expect_used)]
fn create_context() -> Context {
    // First use of NATS in this process: from now on it has a connection to
    // flush and close at exit.
    crate::init::register_exit_callback();
    Context {
        nats_connection: NatsClient::new(None, || fetch_config(FDW_EXTENSION_NAME)),
        rt: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Failed to initialize Tokio runtime"),
    }
}
