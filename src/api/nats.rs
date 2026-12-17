#[cfg(feature = "sub")]
use pgrx::pg_sys;
use pgrx::{name, pg_extern};

use super::conv::map_server_info;
use crate::{impl_nats_publish, impl_nats_request, utils::resolve_bytea_name};

#[cfg(feature = "kv")]
use crate::{impl_nats_get, impl_nats_put};

impl_nats_publish! {
    /// Publishes a raw binary message to the specified NATS subject.
    ///
    /// # Arguments
    /// * `subject` - NATS subject to publish to
    /// * `payload` - Binary data to publish (`bytea`, borrowed)
    /// * `reply_to` *(optional)* – Subject to which any reply should be sent
    /// * `headers` *(optional)* – Key-value headers to include in the message, as `jsonb`
    ///
    /// # Returns
    /// * `Ok(())` - On successful *handoff* to this connection, not proof it
    ///   reached nats-server. Under a high call rate (e.g. once per row from
    ///   a tight loop), the underlying client can enqueue faster than it
    ///   writes to the socket - call [`nats_publish_flush`] to wait for
    ///   actual delivery before treating a batch as durable.
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_publish_binary('events.raw', E'\\xDEADBEEF'::bytea);
    /// ```
    ///
    /// # JetStream Version
    /// The stream version [`nats_publish_binary_stream`] provides JetStream
    /// persistence and delivery guarantees.
    binary, &[u8]
}

impl_nats_publish! {
    /// Publishes a UTF-8 text message to the specified NATS subject.
    ///
    /// # Arguments
    /// * `subject` - NATS subject to publish to
    /// * `payload` - Text message to publish (`text`, borrowed)
    /// * `reply_to` *(optional)* – Subject to which any reply should be sent
    /// * `headers` *(optional)* – Key-value headers to include in the message, as `jsonb`
    ///
    /// # Returns
    /// * `Ok(())` - On successful *handoff* to this connection, not proof it
    ///   reached nats-server. Under a high call rate, call
    ///   [`nats_publish_flush`] to wait for actual delivery.
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_publish_text('alerts', 'System temperature critical');
    /// ```
    ///
    /// # JetStream Version
    /// The stream version [`nats_publish_text_stream`] provides JetStream
    /// persistence and delivery guarantees.
    text, &str
}

impl_nats_publish! {
    /// Publishes a JSON payload to the specified NATS subject.
    ///
    /// # Arguments
    /// * `subject` - NATS subject to publish to
    /// * `payload` - JSON data to publish as `pgrx::Json`
    /// * `reply_to` *(optional)* – Subject to which any reply should be sent
    /// * `headers` *(optional)* – Key-value headers to include in the message, as `jsonb`
    ///
    /// # Returns
    /// * `Ok(())` - On successful *handoff* to this connection, not proof it
    ///   reached nats-server. Under a high call rate, call
    ///   [`nats_publish_flush`] to wait for actual delivery.
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_publish_json('events', '{"type": "login", "user": "admin"}'::json);
    /// ```
    ///
    /// # JetStream Version
    /// The stream version [`nats_publish_json_stream`] provides JetStream
    /// persistence and delivery guarantees.
    json, pgrx::Json
}

impl_nats_publish! {
    /// Publishes a binary-encoded JSON (JSONB) payload to the specified NATS subject.
    ///
    /// # Arguments
    /// * `subject` - NATS subject to publish to
    /// * `payload` - Binary JSON data to publish as `pgrx::JsonB`
    /// * `reply_to` *(optional)* – Subject to which any reply should be sent
    /// * `headers` *(optional)* – Key-value headers to include in the message, as `jsonb`
    ///
    /// # Returns
    /// * `Ok(())` - On successful *handoff* to this connection, not proof it
    ///   reached nats-server. Under a high call rate, call
    ///   [`nats_publish_flush`] to wait for actual delivery.
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_publish_jsonb('large.events', '{"data": "...", "meta": {...}}'::jsonb);
    /// ```
    ///
    /// # JetStream Version
    /// The stream version [`nats_publish_jsonb_stream`] provides JetStream
    /// persistence and delivery guarantees.
    jsonb, pgrx::JsonB
}

/// Blocks until every plain (non-JetStream) publish made on this backend
/// connection *up to the moment this call actually runs* has been written
/// to the socket.
///
/// [`nats_publish_binary`]/[`nats_publish_text`]/[`nats_publish_json`]/
/// [`nats_publish_jsonb`] return `Ok(())` as soon as the message is handed
/// to this connection's internal command channel - not once it's actually
/// sent. Under a high enough call rate (e.g. once per row from a tight
/// Postgres loop), the connection's own write/flush loop can fall behind,
/// and a "successfully" published message can sit unsent in an internal
/// buffer with nothing surfacing that fact - core NATS publish has no ack,
/// so unlike the JetStream path ([`nats_publish_stream_flush`]) there is no
/// way to detect this after the fact short of forcing a flush.
///
/// **Real, measured limitation - this is not a complete fix for silent loss
/// under heavy burst load, read before relying on it for durability.**
/// Calling this once after a large fast batch does not reliably prevent
/// loss under extreme burst + system load: reproduced directly against a
/// real `nats_sidecar` benchmark stall condition (a heavy 32-instance
/// teardown immediately followed by a high-burst single-consumer publish),
/// a single trailing flush still stalled short in 2 of 5 trials - no better
/// than 1 of 5 with no flush at all. Only flushing after *every single
/// publish* reliably prevented the stall in reproduction (0 of 3 trials),
/// at a real, severe cost: ~50-80x slower than unflushed publishing
/// (measured: 200k rows in 0.25-0.4s unflushed vs 20s with a flush after
/// every row). A coarser middle ground (flushing every 500 rows, which
/// costs next to nothing extra - 0.43s for 200k rows) still stalled in 1 of
/// 3 trials, so it is not a safe default granularity either. In short: the
/// loss this function detects/waits-out is real, but it can accumulate
/// *during* a large in-flight burst, not just linger unflushed after the
/// batch ends - so a single call at the end of a big batch is a genuine
/// improvement over never flushing, but not a proven guarantee against loss
/// under this specific extreme shape of load. For that, flush far more
/// often (per-row, at real throughput cost) or investigate further; for
/// ordinary, non-pathological publish rates this is a reasonable place to
/// get a real "did this actually go out" checkpoint (e.g. before a commit).
///
/// This does not confirm nats-server received or routed the message, only
/// that this client actually wrote it to its own socket - core NATS publish
/// has no server-side ack to wait for beyond that.
///
/// # SQL Usage
/// ```sql
/// SELECT nats_publish_binary('events.raw', payload) FROM big_table;
/// SELECT nats_publish_flush();  -- confirms this client actually sent everything above
/// ```
#[pg_extern]
pub fn nats_publish_flush() -> anyhow::Result<()> {
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, async { ctx.nats_connection.flush().await })
    })
}

/// Publishes a raw binary message to a JetStream stream *without* waiting
/// for that message's individual acknowledgment - for pipelined,
/// high-throughput publishing where the per-message round trip of
/// [`nats_publish_binary_stream`] is the bottleneck.
///
/// This is not fire-and-forget: the message still requires an existing
/// stream covering the subject, and its ack is queued on this backend
/// connection to be checked later. **It is not durable until you call
/// [`nats_publish_stream_flush`]** - nothing here awaits, retries, or
/// verifies the ack on its own, and pending acks do not survive past the
/// backend session. Call `nats_publish_stream_flush()` before your
/// transaction commits (or before treating the publish as done at all) to
/// get the actual delivery guarantee.
///
/// If the transaction rolls back, its queued acks are discarded unchecked
/// (the messages themselves were already sent; a rollback cannot recall
/// them), so their failures cannot fail a later transaction. A commit
/// keeps them queued for a later flush. Rolling back to a savepoint
/// discards nothing.
///
/// # Arguments
/// * `subject` - NATS subject to publish to (must be covered by an existing stream)
/// * `payload` - Binary data to publish as `Vec<u8>`
/// * `headers` *(optional)* – Key-value headers to include in the message, as `jsonb`
///
/// # SQL Usage
/// ```sql
/// SELECT nats_publish_binary_stream_async('events.raw', payload) FROM big_table;
/// SELECT nats_publish_stream_flush();  -- required for durability
/// ```
#[pg_extern]
pub fn nats_publish_binary_stream_async(
    subject: &str,
    payload: Vec<u8>,
    headers: ::pgrx::default!(Option<pgrx::JsonB>, "NULL"),
) -> anyhow::Result<()> {
    crate::ctx::discard_pending_acks_on_abort();
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, async {
            let res = ctx
                .nats_connection
                .publish_stream_async(subject, payload, headers.map(|h| h.0))
                .await;
            tokio::task::yield_now().await;
            res
        })
    })
}

/// Awaits every JetStream acknowledgment queued by
/// [`nats_publish_binary_stream_async`] on this backend connection since
/// the last flush, concurrently, and errors (aborting the calling
/// transaction) if any of them failed - including one whose ack timed out,
/// or whose subject was never actually covered by a stream. This is the
/// only place [`nats_publish_binary_stream_async`]'s durability guarantee
/// is actually checked; skipping it means those publishes were sent but
/// never verified.
///
/// # Returns
/// * The number of acks flushed
///
/// # SQL Usage
/// ```sql
/// SELECT nats_publish_stream_flush();
/// ```
#[pg_extern]
pub fn nats_publish_stream_flush() -> anyhow::Result<i64> {
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, async {
            ctx.nats_connection.flush_stream_acks().await
        })
    })
    .map(|v| v.try_into().unwrap_or(i64::MAX))
}

impl_nats_request! {
    /// Performs a binary request/response operation with NATS
    ///
    /// # Arguments
    /// * `subject` - NATS subject to send request to
    /// * `payload` - Binary request data as `Vec<u8>`
    /// * `timeout` - Optional maximum duration to wait for response in ms.
    ///   A value `<= 0` is rejected; a value greater than
    ///   `pgnats.request_timeout_max_ms` is clamped to that cap; `NULL` is
    ///   bounded by the cap as well (see `pgnats.request_timeout_max_ms`).
    ///
    /// # Returns
    /// * `Ok(Vec<u8>)` - Binary response data on success
    ///
    /// # SQL Usage
    /// ```sql
    /// -- Simple binary request (timeout in milliseconds)
    /// SELECT nats_request_binary('service.call', E'\\x01'::bytea, 5000);
    /// ```
    binary, Vec<u8>
}

impl_nats_request! {
    /// Performs a text request/response operation with NATS
    ///
    /// # Arguments
    /// * `subject` - NATS subject to send request to
    /// * `payload` - Text request data as `String`
    /// * `timeout` - Optional maximum duration to wait for response in ms.
    ///   A value `<= 0` is rejected; a value greater than
    ///   `pgnats.request_timeout_max_ms` is clamped to that cap; `NULL` is
    ///   bounded by the cap as well (see `pgnats.request_timeout_max_ms`).
    ///
    /// # Returns
    /// * `Ok(String)` - Text response on success
    ///
    /// # SQL Usage
    /// ```sql
    /// -- Simple text request (timeout in milliseconds)
    /// SELECT nats_request_text('api.get', '{"id":42}', 1000);
    /// ```
    text, String
}

impl_nats_request! {
    /// Performs a JSON request/response operation with NATS
    ///
    /// # Arguments
    /// * `subject` - NATS subject to send request to
    /// * `payload` - JSON request data as `pgrx::Json`
    /// * `timeout` - Optional maximum duration to wait for response in ms.
    ///   A value `<= 0` is rejected; a value greater than
    ///   `pgnats.request_timeout_max_ms` is clamped to that cap; `NULL` is
    ///   bounded by the cap as well (see `pgnats.request_timeout_max_ms`).
    ///
    /// # Returns
    /// * `Ok(pgrx::Json)` - JSON response on success
    ///
    /// # SQL Usage
    /// ```sql
    /// -- Basic JSON request (timeout in milliseconds)
    /// SELECT nats_request_json('api.users', '{"action":"get"}'::json, 2000);
    /// ```
    json, pgrx::Json
}

impl_nats_request! {
    /// Performs a binary JSON (JSONB) request/response operation with NATS
    ///
    /// # Arguments
    /// * `subject` - NATS subject to send request to
    /// * `payload` - Binary JSON request data as `pgrx::JsonB`
    /// * `timeout` - Optional maximum duration to wait for response in ms.
    ///   A value `<= 0` is rejected; a value greater than
    ///   `pgnats.request_timeout_max_ms` is clamped to that cap; `NULL` is
    ///   bounded by the cap as well (see `pgnats.request_timeout_max_ms`).
    ///
    /// # Returns
    /// * `Ok(pgrx::JsonB)` - Binary JSON response on success
    ///
    /// # SQL Usage
    /// ```sql
    /// -- Simple JSONB request (timeout in milliseconds)
    /// SELECT nats_request_jsonb('data.export', '{"format":"parquet"}'::jsonb, 10000);
    /// ```
    jsonb, pgrx::JsonB
}

#[cfg(feature = "kv")]
impl_nats_put! {
    /// Stores a raw binary value in the KV bucket under the specified key.
    ///
    /// # Arguments
    /// * `bucket` - Name of the KV bucket
    /// * `key` - Key to store the value under
    /// * `data` - Binary data to store as `Vec<u8>`
    ///
    /// # Returns
    /// * `Ok(i64)` - The revision number of the stored value on success.
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_put_binary('config_files', 'server_cert', E'\\xDEADBEEF'::bytea);
    /// ```
    binary, Vec<u8>
}

/// Like [`nats_put_binary`], but pipelined the same way
/// [`nats_publish_binary_stream_async`] is: returns as soon as the put is
/// handed to the connection instead of waiting for its ack. Shares that
/// same function's queue and durability caveat - **not durable until
/// [`nats_publish_stream_flush`] is called** - and the same auto-drain
/// safety net (`PENDING_STREAM_ACK_LIMIT`).
///
/// Two things the synchronous `nats_put_binary` does that this does not:
/// it doesn't validate the key before publishing (an empty key, or one
/// with a leading/trailing `.`, builds a different subject than intended
/// instead of failing fast - pre-sanitize keys the same way this session
/// already does for stream subjects), and it doesn't support JetStream
/// domains. Both are fine for the common case, including this
/// deployment's.
///
/// # Arguments
/// * `bucket` - Name of the KV bucket
/// * `key` - Key to store the value under
/// * `data` - Binary data to store as `Vec<u8>`
///
/// # SQL Usage
/// ```sql
/// SELECT nats_put_binary_async('config_files', 'server_cert', payload) FROM big_table;
/// SELECT nats_publish_stream_flush();  -- required for durability
/// ```
#[cfg(feature = "kv")]
#[pg_extern]
pub fn nats_put_binary_async(bucket: String, key: &str, data: Vec<u8>) -> anyhow::Result<()> {
    crate::ctx::discard_pending_acks_on_abort();
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, async {
            let res = ctx.nats_connection.put_value_async(bucket, key, data).await;
            tokio::task::yield_now().await;
            res
        })
    })
}

#[cfg(feature = "kv")]
impl_nats_put! {
    /// Stores a UTF-8 text value in the KV bucket under the specified key.
    ///
    /// # Arguments
    /// * `bucket` - Name of the KV bucket
    /// * `key` - Key to store the value under
    /// * `data` - Text data to store as `&str`
    ///
    /// # Returns
    /// * `Ok(i64)` - The revision number of the stored value on success.
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_put_text('templates', 'welcome_email', `Hello, ${name}`);
    /// ```
    text, &str
}

#[cfg(feature = "kv")]
impl_nats_put! {
    /// Stores a JSON value in the KV bucket under the specified key.
    ///
    /// # Arguments
    /// * `bucket` - Name of the KV bucket
    /// * `key` - Key to store the value under
    /// * `data` - JSON data to store as `pgrx::Json`
    ///
    /// # Returns
    /// * `Ok(i64)` - The revision number of the stored value on success.
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_put_json('user_profiles', 'user123', '{"prefs": {...}}'::json);
    /// ```
    json, pgrx::Json
}

#[cfg(feature = "kv")]
impl_nats_put! {
    /// Stores a binary-encoded JSON (JSONB) value in the KV bucket under the specified key.
    ///
    /// # Arguments
    /// * `bucket` - Name of the KV bucket
    /// * `key` - Key to store the value under
    /// * `data` - Binary JSON data to store as `pgrx::JsonB`
    ///
    /// # Returns
    /// * `Ok(i64)` - The revision number of the stored value on success.
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_put_jsonb('large_docs', 'spec_v2', large_document::jsonb);
    /// ```
    jsonb, pgrx::JsonB
}

#[cfg(feature = "kv")]
impl_nats_get! {
    /// Retrieves a raw binary value from the KV bucket by the specified key.
    ///
    /// # Arguments
    /// * `bucket` - Name of the KV bucket
    /// * `key` - Key to retrieve the value from
    ///
    /// # Returns
    /// * `Ok(Some(Vec<u8>))` - If value exists
    /// * `Ok(None)` - If key doesn't exist
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_get_binary('config_files', 'server_cert');
    /// ```
    binary, Vec<u8>
}

#[cfg(feature = "kv")]
impl_nats_get! {
    /// Retrieves a UTF-8 text value from the KV bucket by the specified key.
    ///
    /// # Arguments
    /// * `bucket` - Name of the KV bucket
    /// * `key` - Key to retrieve the value from
    ///
    /// # Returns
    /// * `Ok(Some(String))` - If value exists
    /// * `Ok(None)` - If key doesn't exist
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_get_text('templates', 'welcome_email') AS template;
    /// ```
    text, String
}

#[cfg(feature = "kv")]
impl_nats_get! {
    /// Retrieves a JSON value from the KV bucket by the specified key.
    ///
    /// # Arguments
    /// * `bucket` - Name of the KV bucket
    /// * `key` - Key to retrieve the value from
    ///
    /// # Returns
    /// * `Ok(Some(pgrx::Json))` - If value exists
    /// * `Ok(None)` - If key doesn't exist
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_get_json('user_profiles', 'user123');
    /// ```
    json, pgrx::Json
}

#[cfg(feature = "kv")]
impl_nats_get! {
    /// Retrieves a binary-encoded JSON (JSONB) value from the KV bucket by the specified key.
    ///
    /// # Arguments
    /// * `bucket` - Name of the KV bucket
    /// * `key` - Key to retrieve the value from
    ///
    /// # Returns
    /// * `Ok(Some(pgrx::JsonB))` - If value exists
    /// * `Ok(None)` - If key doesn't exist
    ///
    /// # SQL Usage
    /// ```sql
    /// SELECT nats_get_jsonb('large_docs', 'spec_v2');
    /// ```
    jsonb, pgrx::JsonB
}

/// Deletes a value from the NATS KV bucket by the specified key.
///
/// # Arguments
/// * `bucket` - The name of the KV bucket
/// * `key` - The key associated with the value to be deleted
///
/// # Returns
/// * `Ok(())` - If the deletion was successful
///
/// # SQL Usage
/// ```sql
/// SELECT nats_delete_value('user_profiles', 'inactive_user_123');
/// ```
#[cfg(feature = "kv")]
#[pg_extern]
pub fn nats_delete_value(bucket: String, key: &str) -> anyhow::Result<()> {
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, ctx.nats_connection.delete_value(bucket, key))
    })
}

/// Retrieves information about the NATS server connection.
///
/// # Returns
/// * `Ok(ServerInfo)` - Contains details about the NATS server if successful
///
/// # SQL Usage
/// ```sql
/// SELECT nats_get_server_info();
/// ```
#[allow(clippy::type_complexity)]
#[pg_extern]
pub fn nats_get_server_info() -> anyhow::Result<
    pgrx::iter::TableIterator<
        'static,
        (
            name!(server_id, String),
            name!(server_name, String),
            name!(host, String),
            name!(port, i32),
            name!(version, String),
            name!(auth_required, bool),
            name!(tls_requiered, bool),
            name!(max_payload, i64),
            name!(proto, i8),
            name!(client_id, i64),
            name!(go, String),
            name!(nonce, String),
            name!(connect_urls, pgrx::JsonB),
            name!(client_ip, String),
            name!(headers, bool),
            name!(lame_duck_mode, bool),
        ),
    >,
> {
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, ctx.nats_connection.get_server_info())
            .map(|v| map_server_info(std::iter::once(v)))
    })
}

/// Retrieves a file's content from the NATS object store by its name.
///
/// # Arguments
/// * `store` - The name of the object store
/// * `name` - The name of the file to retrieve
///
/// # Returns
/// * `Ok(Vec<u8>)` - The file content as a byte array if successful
///
/// # SQL Usage
/// ```sql
/// SELECT nats_get_file('documents', 'report.pdf');
/// ```
#[pg_extern]
#[cfg(feature = "object_store")]
pub fn nats_get_file(store: String, name: &str) -> anyhow::Result<Vec<u8>> {
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, ctx.nats_connection.get_file(store, name))
    })
}

/// Uploads a file to the NATS object store.
///
/// # Arguments
/// * `store` - The name of the object store
/// * `name` - The name under which to store the file
/// * `content` - The file content as a byte array
///
/// # Returns
/// * `Ok(())` - If the upload was successful
///
/// # SQL Usage
/// ```sql
/// SELECT nats_put_file('documents', 'report.pdf', 'binary data'::bytea);
/// ```
#[pg_extern]
#[cfg(feature = "object_store")]
pub fn nats_put_file(store: String, name: &str, content: Vec<u8>) -> anyhow::Result<()> {
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(
            &ctx.rt,
            ctx.nats_connection.put_file(store, name, content),
        )
    })
}

/// Deletes a file from the NATS object store.
///
/// # Arguments
/// * `store` - The name of the object store
/// * `name` - The name of the file to delete
///
/// # Returns
/// * `Ok(())` - If the deletion was successful
///
/// # SQL Usage
/// ```sql
/// SELECT nats_delete_file('documents', 'old_report.pdf');
/// ```
#[pg_extern]
#[cfg(feature = "object_store")]
pub fn nats_delete_file(store: String, name: &str) -> anyhow::Result<()> {
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, ctx.nats_connection.delete_file(store, name))
    })
}

/// Retrieves metadata information for a specific file in the NATS object store.
///
/// # Arguments
/// * `store` - The name of the object store
/// * `name` - The name of the file
///
/// # Returns
/// * `Ok(_)` - A row with file metadata if successful
///
/// # SQL Usage
/// ```sql
/// SELECT * FROM nats_get_file_info('documents', 'report.pdf');
/// ```
#[allow(clippy::type_complexity)]
#[pg_extern]
#[cfg(feature = "object_store")]
pub fn nats_get_file_info(
    store: String,
    name: &str,
) -> anyhow::Result<
    pgrx::iter::TableIterator<
        'static,
        (
            name!(name, String),
            name!(description, Option<String>),
            name!(metadata, pgrx::JsonB),
            name!(headers, Option<pgrx::JsonB>),
            name!(options, Option<pgrx::JsonB>),
            name!(bucket, String),
            name!(nuid, String),
            name!(size, i64),
            name!(chunks, i64),
            name!(modified, Option<String>),
            name!(digest, Option<String>),
            name!(delete, bool),
        ),
    >,
> {
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, ctx.nats_connection.get_file_info(store, name))
            .map(|v| super::conv::map_object_info(std::iter::once(v)))
    })
}

/// Retrieves a list of all files in the specified NATS object store.
///
/// # Arguments
/// * `store` - The name of the object store
///
/// # Returns
/// * `Ok(_)` - Iterator with metadata for all files
///
/// # SQL Usage
/// ```sql
/// SELECT * FROM nats_get_file_list('documents');
#[allow(clippy::type_complexity)]
#[pg_extern]
#[cfg(feature = "object_store")]
pub fn nats_get_file_list(
    store: String,
) -> anyhow::Result<
    pgrx::iter::TableIterator<
        'static,
        (
            name!(name, String),
            name!(description, Option<String>),
            name!(metadata, pgrx::JsonB),
            name!(headers, Option<pgrx::JsonB>),
            name!(options, Option<pgrx::JsonB>),
            name!(bucket, String),
            name!(nuid, String),
            name!(size, i64),
            name!(chunks, i64),
            name!(modified, Option<String>),
            name!(digest, Option<String>),
            name!(delete, bool),
        ),
    >,
> {
    crate::ctx::with_authorized_context(|ctx| {
        crate::ctx::block_on_interruptible(&ctx.rt, ctx.nats_connection.get_file_list(store))
            .map(super::conv::map_object_info)
    })
}

/// Submit a subscription control message to the launcher.
///
/// A backend submit uses the interruptible, bounded retry path. A reentrant
/// submit made from inside a callback (the subscriber worker's main thread)
/// uses a single nonblocking `try_send`: it never sleeps or retries, so a full
/// launcher bus returns a clear overload error (SQLSTATE 53400) instead of
/// re-entering the cycle that caused the original deadlock. In both cases the
/// subscription is *submitted*, not installed before the call returns.
#[cfg(feature = "sub")]
fn submit_to_launcher(msg: crate::bgw::launcher::message::LauncherMessage) -> anyhow::Result<()> {
    use crate::bgw::launcher::{
        enqueue_result, send_message_to_launcher_nonblocking, send_message_to_launcher_with_retry,
    };

    if crate::bgw::subscriber::on_worker_main_thread() {
        enqueue_result(send_message_to_launcher_nonblocking(
            &crate::bgw::LAUNCHER_MESSAGE_BUS,
            msg,
        ))
    } else {
        enqueue_result(send_message_to_launcher_with_retry(
            &crate::bgw::LAUNCHER_MESSAGE_BUS,
            msg,
            std::time::Duration::from_secs(5),
        ))
    }
}

/// Subscribes to a NATS subject and associates it with a PostgreSQL callback function.
///
/// Multiple callback functions can be subscribed to the same subject — each will be invoked
/// independently when a matching message is received.
///
/// # Arguments
/// * `subject` - The NATS subject to subscribe to (e.g., "events.user.created")
/// * `fn_oid` - The OID of the PostgreSQL function to invoke when a message is received
///
/// # Returns
/// * `Ok(())` - If the subscription request was successfully sent
///
/// # SQL Usage
/// ```sql
/// SELECT nats_subscribe('events.user.created', 'schema.handle_user_created'::regproc);
/// SELECT nats_subscribe('events.user.created', 'schema.log_user_created'::regproc);
/// ```
///
/// # Warning
/// The specified PostgreSQL function **must accept a single argument of type `bytea`**,
/// which will contain the message payload received from NATS, **or of type `bytea[]`**:
/// with `pgnats.subscription_batch_size` above 1, such a function is called once per
/// subject and batch with all of the batch's payloads for that subject, in arrival order.
#[pg_extern]
#[cfg(feature = "sub")]
pub fn nats_subscribe(subject: String, fn_oid: pg_sys::Oid) -> anyhow::Result<()> {
    crate::security::require_superuser();
    // SAFETY: Calling Postgres backend function which takes no arguments,
    // has no side effects, and does not rely on any Rust-managed memory.
    // Safe as long as we are running inside a valid Postgres backend process.
    if unsafe { pgrx::pg_sys::RecoveryInProgress() } {
        anyhow::bail!("Subscriptions are not allowed in replica mode");
    }

    let fn_name = resolve_bytea_name(fn_oid)?
        .ok_or_else(|| anyhow::anyhow!("Failed to get function name"))?;

    submit_to_launcher(crate::bgw::launcher::message::LauncherMessage::Subscribe {
        // SAFETY: `MyDatabaseId` is a Postgres backend global which is initialized
        // before extension code is executed. Postgres backends are single-threaded,
        // and this variable is immutable after initialization.
        db_oid: unsafe { pgrx::pg_sys::MyDatabaseId }.to_u32(),
        subject,
        fn_name,
    })
}

/// Unsubscribes from a NATS subject and removes the associated PostgreSQL callback function.
///
/// Only the specified callback function will be removed from the subject. Other callbacks
/// subscribed to the same subject will remain active.
///
/// # Arguments
/// * `subject` - The NATS subject to unsubscribe from
/// * `fn_oid` - The OID of the previously registered PostgreSQL function
///
/// # Returns
/// * `Ok(())` - If the unsubscription request was successfully sent
///
/// # SQL Usage
/// ```sql
/// SELECT nats_unsubscribe('events.user.created', 'schema.handle_user_created'::regproc);
/// ```
#[pg_extern]
#[cfg(feature = "sub")]
pub fn nats_unsubscribe(subject: String, fn_oid: pg_sys::Oid) -> anyhow::Result<()> {
    crate::security::require_superuser();
    // SAFETY: Calling Postgres backend function which takes no arguments,
    // has no side effects, and does not rely on any Rust-managed memory.
    // Safe as long as we are running inside a valid Postgres backend process.
    if unsafe { pgrx::pg_sys::RecoveryInProgress() } {
        anyhow::bail!("Subscriptions are not allowed in replica mode");
    }

    let fn_name = resolve_bytea_name(fn_oid)?
        .ok_or_else(|| anyhow::anyhow!("Failed to get function name"))?;

    submit_to_launcher(
        crate::bgw::launcher::message::LauncherMessage::Unsubscribe {
            // SAFETY: `MyDatabaseId` is a Postgres backend global which is initialized
            // before extension code is executed. Postgres backends are single-threaded,
            // and this variable is immutable after initialization.
            db_oid: unsafe { pgrx::pg_sys::MyDatabaseId }.to_u32(),
            subject,
            fn_name,
        },
    )
}
