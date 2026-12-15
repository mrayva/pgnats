use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
};

use pgrx::{pg_guard, pg_sys, PgSqlErrorCode, PgTryBuilder, Spi};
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

// Verified callbacks: subscription text -> quoted `schema.function` that passed
// `resolve_bytea_name`. Resolving runs two catalog queries; doing that for
// every message made callbacks ~20x slower than before the security checks.
//
// Any change to pg_proc, pg_namespace, pg_authid or pg_database (owner,
// superuser flag, rename, drop, a new function that could shadow the name)
// bumps CATALOG_GENERATION through a syscache invalidation callback, and a
// stale generation empties the cache. Each callback runs in its own
// transaction, and starting a transaction applies pending invalidations, so a
// committed change is seen before the next callback runs: the same guarantee
// as re-checking every time.
thread_local! {
    static RESOLVED_CALLBACKS: RefCell<(u64, HashMap<String, String>)> =
        RefCell::new((0, HashMap::new()));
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

fn cached_callback_name(callback: &str) -> Option<String> {
    let generation = CATALOG_GENERATION.get();
    RESOLVED_CALLBACKS.with_borrow_mut(|(cached_generation, names)| {
        if *cached_generation != generation {
            names.clear();
            *cached_generation = generation;
        }
        names.get(callback).cloned()
    })
}

fn remember_callback_name(callback: &str, name: &str, generation: u64) {
    RESOLVED_CALLBACKS.with_borrow_mut(|(cached_generation, names)| {
        // Only keep it if no invalidation arrived while it was being resolved.
        if *cached_generation == generation && CATALOG_GENERATION.get() == generation {
            names.insert(callback.to_string(), name.to_string());
        }
    });
}

pub fn call_function(callback: &str, data: &[u8]) -> Result<(), CallError> {
    PgTryBuilder::new(|| {
        Spi::connect_mut(|client| {
            let name = match cached_callback_name(callback) {
                Some(name) => name,
                None => {
                    register_catalog_invalidation();
                    let generation = CATALOG_GENERATION.get();
                    // Resolve text as a PostgreSQL function signature, never as
                    // SQL. Recheck ownership for persisted subscriptions and
                    // owner changes.
                    let signature = format!("{callback}(pg_catalog.bytea)");
                    let oid = Spi::get_one_with_args::<pgrx::pg_sys::Oid>(
                        "SELECT pg_catalog.to_regprocedure($1)::pg_catalog.oid",
                        &[signature.into()],
                    )
                    .map_err(|err| CallError::Other(err.into()))?
                    .ok_or(CallError::NotFound)?;
                    let name = crate::utils::resolve_bytea_name(oid)
                        .map_err(CallError::Other)?
                        .ok_or(CallError::NotFound)?;
                    remember_callback_name(callback, &name, generation);
                    name
                }
            };
            let sql = format!("SELECT {name}($1)");
            let _ = client
                .update(&sql, None, &[data.into()])
                .map_err(|err| CallError::Other(err.into()))?;
            Ok(())
        })
    })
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
