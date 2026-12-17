use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    mem::ManuallyDrop,
    rc::Rc,
    sync::Arc,
};

use pgrx::{
    pg_guard, pg_sys, spi::OwnedPreparedStatement, PgBuiltInOids, PgOid, PgSqlErrorCode,
    PgTryBuilder, Spi,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum PgInstanceStatus {
    Master,
    Replica,
}

#[derive(Debug)]
pub enum CallError {
    NotFound,
    Other(anyhow::Error),
}

pub fn fetch_status() -> PgInstanceStatus {
    // SAFETY: Calling Postgres backend function which takes no arguments,
    // has no side effects, and does not rely on any Rust-managed memory.
    // Safe as long as we are running inside a valid Postgres backend process.
    if unsafe { pgrx::pg_sys::RecoveryInProgress() } {
        PgInstanceStatus::Replica
    } else {
        PgInstanceStatus::Master
    }
}

pub fn fetch_subject_with_callbacks(table_name: &str) -> anyhow::Result<Vec<(String, String)>> {
    PgTryBuilder::new(|| {
        Spi::connect_mut(|client| {
            let sql = format!("SELECT subject, callback FROM {table_name}");
            let tuples = client.select(&sql, None, &[])?;
            let subject_callbacks: Vec<(String, String)> = tuples
                .into_iter()
                .filter_map(|tuple| {
                    let subject = tuple.get_by_name::<String, _>("subject");
                    let fn_oid = tuple.get_by_name::<String, _>("callback");

                    match (subject, fn_oid) {
                        (Ok(Some(subject)), Ok(Some(fn_oid))) => Some((subject, fn_oid)),
                        _ => None,
                    }
                })
                .collect();

            Ok(subject_callbacks)
        })
    })
    .catch_others(|e| match e {
        pgrx::pg_sys::panic::CaughtError::PostgresError(err) => Err(anyhow::anyhow!(
            "Code '{}': {}. ({:?})",
            err.sql_error_code(),
            err.message(),
            err.hint()
        )),
        _ => Err(anyhow::anyhow!("{e:?}")),
    })
    .execute()
}

pub fn insert_subject_callback(
    table_name: &str,
    subject: &str,
    fn_name: &str,
) -> anyhow::Result<()> {
    PgTryBuilder::new(|| {
        Spi::connect_mut(|client| {
            let sql = format!("INSERT INTO {table_name} VALUES ($1, $2)");
            let _ = client.update(&sql, None, &[subject.into(), fn_name.into()])?;

            Ok(())
        })
    })
    .catch_others(|e| match e {
        pgrx::pg_sys::panic::CaughtError::PostgresError(err) => Err(anyhow::anyhow!(
            "Code '{}': {}. ({:?})",
            err.sql_error_code(),
            err.message(),
            err.hint()
        )),
        _ => Err(anyhow::anyhow!("{e:?}")),
    })
    .execute()
}

pub fn delete_subject_callback(
    table_name: &str,
    subject: &str,
    callback: &str,
) -> anyhow::Result<()> {
    PgTryBuilder::new(|| {
        Spi::connect_mut(|client| {
            let sql = format!("DELETE FROM {table_name} WHERE subject = $1 AND callback = $2",);
            let _ = client.update(&sql, None, &[subject.into(), callback.into()])?;

            Ok(())
        })
    })
    .catch_others(|e| match e {
        pgrx::pg_sys::panic::CaughtError::PostgresError(err) => Err(anyhow::anyhow!(
            "Code '{}': {}. ({:?})",
            err.sql_error_code(),
            err.message(),
            err.hint()
        )),
        _ => Err(anyhow::anyhow!("{e:?}")),
    })
    .execute()
}

// Verified callbacks: subscription text -> the saved plan of
// `SELECT schema.function($1)` for the function that passed
// `resolve_bytea_name`. Resolving runs two catalog queries, and parsing and
// planning the call runs on every message otherwise: together they cost more
// than a simple callback itself.
//
// Any change to pg_proc, pg_namespace, pg_authid or pg_database (owner,
// superuser flag, rename, drop, a new function that could shadow the name)
// bumps CATALOG_GENERATION through a syscache invalidation callback, and a
// stale generation empties the cache. Every call is preceded by
// `AcceptInvalidationMessages` (transaction start, or `run_in_subtransaction`
// in a batch), so a committed change is seen before the next callback runs:
// the same guarantee as re-checking every time. A saved plan is also
// revalidated by PostgreSQL's plan cache when something it depends on changes.
//
// The cache is never dropped: freeing plans from a thread-local destructor at
// process exit would run SPI after PostgreSQL has started shutting down.
/// A verified callback and the saved plan that calls it.
pub(crate) struct ResolvedCallback {
    plan: OwnedPreparedStatement,
    /// The function takes `bytea[]` (all of a batch's payloads for its
    /// subject in one call) instead of one `bytea` per message.
    takes_array: bool,
}

type CallbackPlans = (u64, HashMap<String, Rc<ResolvedCallback>>);

thread_local! {
    static RESOLVED_CALLBACKS: ManuallyDrop<RefCell<CallbackPlans>> =
        ManuallyDrop::new(RefCell::new((0, HashMap::new())));
    static CATALOG_GENERATION: Cell<u64> = const { Cell::new(0) };
    static INVALIDATION_REGISTERED: Cell<bool> = const { Cell::new(false) };
}

#[pg_guard]
unsafe extern "C-unwind" fn bump_catalog_generation(
    _arg: pg_sys::Datum,
    _cacheid: std::ffi::c_int,
    _hashvalue: u32,
) {
    // Never fails and never borrows the cache, so no invalidation is lost.
    let _ = CATALOG_GENERATION.try_with(|g| g.set(g.get().wrapping_add(1)));
}

fn register_catalog_invalidation() {
    if INVALIDATION_REGISTERED.get() {
        return;
    }
    for cache_id in [
        pg_sys::SysCacheIdentifier::PROCOID,
        pg_sys::SysCacheIdentifier::NAMESPACEOID,
        pg_sys::SysCacheIdentifier::AUTHOID,
        pg_sys::SysCacheIdentifier::DATABASEOID,
    ] {
        // SAFETY: called on the worker's main thread; the callback is a
        // `'static` function that only updates a thread-local counter.
        unsafe {
            pg_sys::CacheRegisterSyscacheCallback(
                cache_id as i32,
                Some(bump_catalog_generation),
                pg_sys::Datum::from(0),
            );
        }
    }
    INVALIDATION_REGISTERED.set(true);
}

fn cached_callback_plan(callback: &str) -> Option<Rc<ResolvedCallback>> {
    let generation = CATALOG_GENERATION.get();
    // The removed plans are freed after the borrow ends: SPI_freeplan does
    // not call back into this cache, but keep it out of the borrow anyway.
    let (plan, _stale) = RESOLVED_CALLBACKS.with(|cache| {
        let (cached_generation, plans) = &mut *cache.borrow_mut();
        let mut stale = HashMap::new();
        if *cached_generation != generation {
            stale = std::mem::take(plans);
            *cached_generation = generation;
        }
        (plans.get(callback).cloned(), stale)
    });
    plan
}

fn remember_callback_plan(callback: &str, plan: Rc<ResolvedCallback>, generation: u64) {
    RESOLVED_CALLBACKS.with(|cache| {
        let (cached_generation, plans) = &mut *cache.borrow_mut();
        // Only keep it if no invalidation arrived while it was being resolved.
        if *cached_generation == generation && CATALOG_GENERATION.get() == generation {
            plans.insert(callback.to_string(), plan);
        }
    });
}

/// Looks up (or verifies, plans and caches) the callback. Must run inside an
/// SPI connection.
fn resolve_callback(
    client: &pgrx::spi::SpiClient<'_>,
    callback: &str,
) -> Result<Rc<ResolvedCallback>, CallError> {
    if let Some(resolved) = cached_callback_plan(callback) {
        return Ok(resolved);
    }
    register_catalog_invalidation();
    let generation = CATALOG_GENERATION.get();
    // Resolve text as a PostgreSQL function signature, never as SQL: one
    // bytea, or else one bytea[]. Recheck ownership for persisted
    // subscriptions and owner changes.
    let mut found = None;
    for (arg_type, takes_array) in [("pg_catalog.bytea", false), ("pg_catalog.bytea[]", true)] {
        let signature = format!("{callback}({arg_type})");
        let oid = Spi::get_one_with_args::<pgrx::pg_sys::Oid>(
            "SELECT pg_catalog.to_regprocedure($1)::pg_catalog.oid",
            &[signature.into()],
        )
        .map_err(|err| CallError::Other(err.into()))?;
        if let Some(oid) = oid {
            found = Some((oid, takes_array));
            break;
        }
    }
    let (oid, takes_array) = found.ok_or(CallError::NotFound)?;
    let name = crate::utils::resolve_bytea_name(oid)
        .map_err(CallError::Other)?
        .ok_or(CallError::NotFound)?;
    let sql = format!("SELECT {name}($1)");
    let arg_type = if takes_array {
        PgBuiltInOids::BYTEAARRAYOID
    } else {
        PgBuiltInOids::BYTEAOID
    };
    let resolved = Rc::new(ResolvedCallback {
        plan: client
            .prepare_mut(sql.as_str(), &[PgOid::BuiltIn(arg_type)])
            .map_err(|err| CallError::Other(err.into()))?
            .keep(),
        takes_array,
    });
    remember_callback_plan(callback, resolved.clone(), generation);
    Ok(resolved)
}

/// Runs `body`, turning a PostgreSQL error into a `CallError`. The caller
/// must then abort the (sub)transaction it ran in.
fn catch_call<T>(
    body: impl FnOnce() -> Result<T, CallError> + std::panic::UnwindSafe,
) -> Result<T, CallError> {
    PgTryBuilder::new(body)
        .catch_others(|e| match e {
            pgrx::pg_sys::panic::CaughtError::PostgresError(err) => {
                if err.sql_error_code() == PgSqlErrorCode::ERRCODE_UNDEFINED_FUNCTION {
                    Err(CallError::NotFound)
                } else {
                    Err(CallError::Other(anyhow::anyhow!(
                        "Code '{}': {}. ({:?})",
                        err.sql_error_code(),
                        err.message(),
                        err.hint()
                    )))
                }
            }
            _ => Err(CallError::Other(anyhow::anyhow!("{e:?}"))),
        })
        .execute()
}

/// Whether the callback takes `bytea[]`. Resolves and caches it.
pub fn callback_takes_array(callback: &str) -> Result<bool, CallError> {
    catch_call(|| Spi::connect_mut(|client| Ok(resolve_callback(client, callback)?.takes_array)))
}

/// Calls the callback with one message: as `bytea`, or as a one-element
/// `bytea[]` for an array callback.
pub fn call_function(callback: &str, data: &[u8]) -> Result<(), CallError> {
    catch_call(|| {
        Spi::connect_mut(|client| {
            let resolved = resolve_callback(client, callback)?;
            let result = if resolved.takes_array {
                client.update(&resolved.plan, None, &[vec![data].into()])
            } else {
                client.update(&resolved.plan, None, &[data.into()])
            };
            let _ = result.map_err(|err| CallError::Other(err.into()))?;
            Ok(())
        })
    })
}

/// Calls an array callback once with several messages' payloads, in order.
pub fn call_function_array(callback: &str, payloads: &[Arc<[u8]>]) -> Result<(), CallError> {
    catch_call(|| {
        Spi::connect_mut(|client| {
            let resolved = resolve_callback(client, callback)?;
            if !resolved.takes_array {
                return Err(CallError::Other(anyhow::anyhow!(
                    "callback '{callback}' does not take bytea[]"
                )));
            }
            let array: Vec<&[u8]> = payloads.iter().map(|p| &**p).collect();
            let _ = client
                .update(&resolved.plan, None, &[array.into()])
                .map_err(|err| CallError::Other(err.into()))?;
            Ok(())
        })
    })
}

/// Runs `body` in a transaction of its own: commits when it returns `Ok`, and
/// aborts, undoing everything it wrote, when it returns `Err` or when the
/// commit itself fails (a deferred constraint, for example).
///
/// `body` must catch its own PostgreSQL errors (as `call_function` does): an
/// error caught inside a transaction leaves it unusable for anything but abort.
pub fn run_in_transaction(body: impl FnOnce() -> Result<(), CallError>) -> Result<(), CallError> {
    // SAFETY: called on the worker's main thread, outside any transaction.
    unsafe {
        pg_sys::SetCurrentStatementStartTimestamp();
        pg_sys::StartTransactionCommand();
        pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot());
    }

    if let Err(err) = body() {
        // SAFETY: the error was caught and flushed; aborting cleans up what
        // the failed call left behind (SPI stack, snapshots, locks).
        unsafe { pg_sys::AbortCurrentTransaction() };
        return Err(err);
    }

    let committed = PgTryBuilder::new(|| {
        // SAFETY: the body succeeded, so the snapshot it was given is on top.
        unsafe {
            pg_sys::PopActiveSnapshot();
            pg_sys::CommitTransactionCommand();
        }
        Ok(())
    })
    .catch_others(|e| match e {
        pgrx::pg_sys::panic::CaughtError::PostgresError(err) => {
            Err(CallError::Other(anyhow::anyhow!(
                "commit failed: Code '{}': {}",
                err.sql_error_code(),
                err.message()
            )))
        }
        _ => Err(CallError::Other(anyhow::anyhow!("commit failed: {e:?}"))),
    })
    .execute();

    if committed.is_err() {
        // SAFETY: as after a failed body; this is what PostgresMain does after
        // an error raised during commit.
        unsafe { pg_sys::AbortCurrentTransaction() };
    }
    committed
}

/// Runs `body` in a subtransaction of the current transaction: released when
/// it returns `Ok`, rolled back (undoing only its own writes) when it returns
/// `Err`. Used to run several callbacks in one transaction without letting a
/// failed one undo, or be committed with, the others.
///
/// Pending invalidations are applied first, so a catalog change committed by
/// another session is seen before the call, as it is at transaction start.
pub fn run_in_subtransaction<T>(
    body: impl FnOnce() -> Result<T, CallError>,
) -> Result<T, CallError> {
    // SAFETY: called on the worker's main thread inside a transaction; the
    // memory context and resource owner are restored as PL/pgSQL does around
    // its exception blocks.
    unsafe {
        pg_sys::AcceptInvalidationMessages();
        let cxt = pg_sys::CurrentMemoryContext;
        let owner = pg_sys::CurrentResourceOwner;
        pg_sys::BeginInternalSubTransaction(std::ptr::null());
        pg_sys::MemoryContextSwitchTo(cxt);

        let result = body();
        if result.is_ok() {
            pg_sys::ReleaseCurrentSubTransaction();
        } else {
            pg_sys::RollbackAndReleaseCurrentSubTransaction();
        }

        pg_sys::MemoryContextSwitchTo(cxt);
        pg_sys::CurrentResourceOwner = owner;
        result
    }
}
