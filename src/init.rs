use pgrx::prelude::*;

use crate::ctx::CTX;

#[pg_guard]
pub extern "C-unwind" fn _PG_init() {
    crate::guc::init();

    #[cfg(all(feature = "sub", not(feature = "pg_test")))]
    crate::bgw::init_background_worker_launcher();

    #[cfg(any(test, feature = "pg_test"))]
    crate::pg_tests::bgw_tests::init_test_shared_memory();

    // The exit callback is not registered here: with shared_preload_libraries
    // this runs in the postmaster, and every child process clears inherited
    // exit callbacks (on_exit_reset()) when it starts, so it would never run
    // in a backend. register_exit_callback() does it in each process instead.
}

/// Registers [`extension_exit_callback`] in this process. Called once per
/// process, when it first creates its NATS context (see `ctx::create_context`).
pub(crate) fn register_exit_callback() {
    // SAFETY:
    // Registers a process-exit callback. Function pointer has static lifetime
    // and does not capture Rust-managed state.
    unsafe {
        pg_sys::on_proc_exit(Some(extension_exit_callback), pg_sys::Datum::from(0));
    }
}

#[pg_guard]
pub extern "C-unwind" fn _PG_fini() {
    CTX.with_borrow_mut(|ctx| {
        ctx.rt.block_on(async {
            let res = ctx.nats_connection.invalidate_connection().await;
            tokio::task::yield_now().await;
            res
        })
    })
}

/// Flushes and closes this process's NATS connection at exit, so messages
/// published just before a session ends are not lost (async-nats writes them
/// from its own threads; without this, the process could exit first).
/// Uses try_with/try_borrow_mut so an exit while the context is unavailable
/// (already torn down, or borrowed by the code that raised the exit) skips
/// the flush instead of panicking.
unsafe extern "C-unwind" fn extension_exit_callback(_: i32, _: pg_sys::Datum) {
    let _ = CTX.try_with(|cell| {
        if let Ok(mut ctx) = cell.try_borrow_mut() {
            let ctx = &mut *ctx;
            ctx.rt.block_on(async {
                ctx.nats_connection.invalidate_connection().await;
                tokio::task::yield_now().await;
            })
        }
    });
}
