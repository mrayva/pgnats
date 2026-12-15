//! Configuration variables (GUCs) for the pgnats extension.
//!
//! The request-timeout cap lives here so it is visible to both the SQL-facing
//! `nats_request_*` wrappers and `NatsClient::request`.

use std::time::Duration;

use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting};

/// Upper bound, in milliseconds, for the wait on every `nats_request_*` call.
///
/// A request with an explicit `timeout` greater than this value is clamped down
/// to it; a request with a `NULL` timeout is bounded by it as well. This closes
/// the availability hole where an attacker-controlled `Option<i32>` timeout
/// (up to ~24 days) could park a backend in `rt.block_on` indefinitely.
///
/// Superuser-only (`PGC_SUSET`): a USAGE-granted publisher cannot raise its own
/// cap. The value is a positive integer of milliseconds (default 60000, i.e.
/// 60 seconds).
pub static REQUEST_TIMEOUT_MAX_MS: GucSetting<i32> = GucSetting::<i32>::new(60_000);

/// Bytes of pending callback payloads the subscriber worker may queue, in kB.
///
/// The worker runs callbacks one at a time. A burst that arrives faster waits
/// in this queue; a message that would push it past this size is dropped
/// (Core NATS is at-most-once) and the worker logs how many were dropped. Each
/// queued message counts its payload plus 64 bytes, so this is a hard bound
/// on queued memory whatever the message size. Read when the subscriber
/// worker starts. Default 256 MB.
pub static SUBSCRIPTION_QUEUE_SIZE_KB: GucSetting<i32> = GucSetting::<i32>::new(256 * 1024);

/// [`SUBSCRIPTION_QUEUE_SIZE_KB`] in bytes. Must be called on a PostgreSQL thread.
pub fn subscription_queue_bytes() -> usize {
    (SUBSCRIPTION_QUEUE_SIZE_KB.get().max(1) as usize).saturating_mul(1024)
}

/// Register the extension's custom GUCs. Called from `_PG_init`.
pub(crate) fn init() {
    GucRegistry::define_int_guc(
        c"pgnats.request_timeout_max_ms",
        c"Maximum timeout for nats_request_* functions, in milliseconds.",
        c"Upper bound (in milliseconds) applied to the timeout argument of every nats_request_* call. \
         Explicit timeouts larger than this value are clamped down to it, and a NULL timeout is bounded \
         by it as well, so a request cannot block a backend beyond this limit. Timeouts less than or \
         equal to zero are rejected. Only superusers can change this value.",
        &REQUEST_TIMEOUT_MAX_MS,
        1,
        i32::MAX,
        GucContext::Suset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c"pgnats.subscription_queue_size",
        c"Memory for messages waiting for their subscription callbacks.",
        c"A burst of messages faster than the subscriber worker runs callbacks waits in this queue \
         (payload plus 64 bytes each). A message that would exceed this size is dropped, and the \
         worker logs how many were dropped. Takes effect when the subscriber worker starts.",
        &SUBSCRIPTION_QUEUE_SIZE_KB,
        64,
        i32::MAX,
        GucContext::Sighup,
        GucFlags::UNIT_KB,
    );
}

/// Resolve a user-supplied `timeout` (milliseconds) into a concrete, bounded
/// [`Duration`], honoring [`REQUEST_TIMEOUT_MAX_MS`].
///
/// * `None` → the cap (a request with no explicit timeout is still bounded).
/// * `Some(t)` with `t <= 0` → rejected with an error.
/// * `Some(t)` with `0 < t < max` → `t`.
/// * `Some(t)` with `t >= max` → clamped to the cap.
///
/// Must be called on the active PostgreSQL backend thread (it reads a GUC).
pub fn resolve_request_timeout(timeout: Option<i32>) -> anyhow::Result<Duration> {
    // The GUC is registered with a minimum of 1, but clamp defensively anyway.
    let max_ms = REQUEST_TIMEOUT_MAX_MS.get().max(1) as u64;

    let ms = match timeout {
        Some(t) if t <= 0 => {
            anyhow::bail!(
                "nats_request timeout must be a positive number of milliseconds (got {t})"
            );
        }
        Some(t) => (t as u64).min(max_ms),
        None => max_ms,
    };

    Ok(Duration::from_millis(ms))
}
