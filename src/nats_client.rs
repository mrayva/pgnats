use std::{collections::HashMap, io::Cursor, time::Duration};

use async_nats::{
    jetstream::{
        kv::Store,
        object_store::{ObjectInfo, ObjectStore},
        Context,
    },
    Client, Request,
};

use futures::StreamExt;
use tokio::io::{AsyncReadExt, BufReader};

use crate::{
    config::{Config, NatsTlsOptions},
    utils::{extract_headers, resolve_config_path, FromBytes, ToBytes},
};

// Kept under async-nats's own default max-in-flight-acks semaphore
// capacity (5,000, jetstream::context::ContextBuilder's
// semaphore_capacity default) - draining here is what returns permits to
// that semaphore, so this bound has to be reached well before the
// semaphore itself would be exhausted, or publish_stream_async() would
// block waiting on a permit nothing is freeing. See
// NatsClient::publish_stream_async()'s doc for what happens if it isn't.
//
// 3,000, not 1,000: this is a stop-and-wait batch size (fire this many,
// join_all() the whole batch, repeat), and bigger batches amortize that
// join_all()'s own fixed cost over more messages - measured directly, 2M
// real rows single connection: 1,000 -> 210,637 rows/s, 2,000 -> 224,921,
// 3,000 -> 230,443-235,183, 4,800 -> 233,754 (flat past 3,000, not worth
// the reduced headroom under the 5,000 semaphore cap). A true sliding
// window (await only the single oldest ack once full, instead of the
// whole batch) was also tried and measured *worse* (~179,500 rows/s) -
// the per-await overhead this stack pays on nearly every message in that
// design outweighs the stop-and-wait bubble it was meant to remove.
const PENDING_STREAM_ACK_LIMIT: usize = 3_000;

/// Awaits a batch of pipelined JetStream acks concurrently, reporting every
/// failure (not just the first) so a caller sees the full extent of a bad
/// batch instead of just its first row.
async fn drain_stream_acks(
    pending: Vec<async_nats::jetstream::context::PublishAckFuture>,
) -> anyhow::Result<u64> {
    let count = pending.len() as u64;

    let results = futures::future::join_all(
        pending
            .into_iter()
            .map(std::future::IntoFuture::into_future),
    )
    .await;

    let errors: Vec<String> = results
        .into_iter()
        .enumerate()
        .filter_map(|(i, r)| r.err().map(|e| format!("#{i}: {e}")))
        .collect();

    if !errors.is_empty() {
        anyhow::bail!(
            "{} of {} pipelined JetStream publishes failed to ack: {}",
            errors.len(),
            count,
            errors.join("; ")
        );
    }

    Ok(count)
}

/// How long closing a connection (backend exit, config change) waits for
/// async-nats to write messages that are still buffered; see
/// [`NatsClient::invalidate_connection`].
const FLUSH_ON_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Size of each shared buffer the batched publish path copies subjects and
/// payloads into ([`NatsClient::publish_arena`]).
const PUBLISH_ARENA_CHUNK: usize = 64 * 1024;

/// A core NATS publish: the message as `nats_publish_*` received it, ready to
/// hand to the client. Held in [`NatsClient::buffered_publishes`] when
/// `pgnats.publish_batch_size` is above 1.
pub(crate) struct OutgoingPublish {
    subject: async_nats::Subject,
    payload: bytes::Bytes,
    reply: Option<String>,
    headers: Option<async_nats::HeaderMap>,
}

impl OutgoingPublish {
    /// Copies `subject` and `message` into `arena` and takes them out as
    /// slices of it: messages share the arena's allocation (one per
    /// [`PUBLISH_ARENA_CHUNK`]) instead of allocating two buffers each, which
    /// the client's I/O thread would then free one by one.
    fn new_in(
        arena: &mut bytes::BytesMut,
        subject: &str,
        message: impl ToBytes,
        reply: Option<impl ToString>,
        headers: Option<serde_json::Value>,
    ) -> anyhow::Result<Self> {
        // Reuses the arena's allocation once every slice of it is dropped,
        // otherwise allocates a new chunk.
        if arena.capacity() < subject.len() + 256 {
            arena.reserve(PUBLISH_ARENA_CHUNK.max(subject.len() + 256));
        }
        arena.extend_from_slice(subject.as_bytes());
        if let Err(e) = message.append_to(arena) {
            arena.clear();
            return Err(e);
        }
        let mut payload = arena.split().freeze();
        let subject_bytes = payload.split_to(subject.len());
        // SAFETY: `subject_bytes` is a copy of `subject`, a `&str`, so valid UTF-8.
        let subject = unsafe { async_nats::Subject::from_bytes_unchecked(subject_bytes) };
        Ok(Self {
            subject,
            payload,
            reply: reply.map(|r| r.to_string()),
            headers: headers.map(extract_headers).transpose()?,
        })
    }

    /// The checks async-nats makes when a message is published (subject and
    /// reply framing, payload size), made before the message is buffered, so
    /// a bad row fails its own `nats_publish_*` call rather than whichever
    /// later call sends the buffer.
    fn check(&self, conn: &Client) -> anyhow::Result<()> {
        // async-nats's publish-subject rule (is_valid_publish_subject, not
        // public): not empty, and no space, tab, CR or LF.
        fn valid_subject(s: &str) -> bool {
            !s.is_empty() && !s.bytes().any(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        }
        anyhow::ensure!(
            valid_subject(self.subject.as_str()),
            "invalid subject: {:?}",
            self.subject.as_str()
        );
        if let Some(reply) = &self.reply {
            anyhow::ensure!(valid_subject(reply), "invalid reply subject: {reply:?}");
        }

        // async-nats counts the serialized header block too (HeaderMap::wire_len,
        // not public): "NATS/1.0\r\n", "<key>: <value>\r\n" per value, "\r\n".
        let headers_len = self
            .headers
            .as_ref()
            .filter(|h| !h.is_empty())
            .map_or(0, |h| {
                h.iter().fold(12, |len, (k, vs)| {
                    len + vs
                        .iter()
                        .map(|v| AsRef::<[u8]>::as_ref(k).len() + v.as_str().len() + 4)
                        .sum::<usize>()
                })
            });
        let size = headers_len + self.payload.len();
        let max = conn.max_payload();
        anyhow::ensure!(
            size <= max,
            "message too large: {size} bytes, the server's max_payload is {max}"
        );
        Ok(())
    }
}

/// Sends `msgs` in order as one command to the client's connection task
/// (`Client::publish_batch`, from the async-nats fork in Cargo.toml): one
/// channel send and one wake-up of the connection task for the whole buffer.
/// On a failure none is sent; a failure here means the connection is closed.
async fn send_publishes(conn: &Client, msgs: Vec<OutgoingPublish>) -> anyhow::Result<()> {
    let batch = msgs
        .into_iter()
        .map(|msg| async_nats::message::OutboundMessage {
            subject: msg.subject,
            reply: msg.reply.map(Into::into),
            payload: msg.payload,
            headers: msg.headers,
        })
        .collect();
    conn.publish_batch(batch).await?;
    Ok(())
}

/// The result of a background send (see [`NatsClient::send_buffered_in_background`]).
async fn background_send_result(
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    handle
        .await
        .map_err(|e| anyhow::anyhow!("sending buffered publishes failed: {e}"))?
        .map_err(|e| e.context("sending publishes buffered by an earlier statement failed"))
}

/// What [`NatsClient::buffer_publish`] did with a message.
pub(crate) enum Buffered {
    /// Buffered.
    Added,
    /// Buffered, and the buffer is full: send it ([`NatsClient::send_buffered`]).
    Full,
    /// Not buffered yet: there is no connection to check it against.
    NotConnected(OutgoingPublish),
}

pub struct NatsClient {
    connection: Option<Client>,
    jetstream: Option<Context>,
    cached_buckets: HashMap<String, Store>,
    cached_object_stores: HashMap<String, ObjectStore>,
    current_config: Option<Config>,
    config_fetcher: fn() -> Config,
    // Acks pipelined by publish_stream_async(), awaited (and verified) by
    // flush_stream_acks(). async_nats's own PublishAckFuture::drop() hands
    // pending acks off to a background "acker" task that silently discards
    // both the actual result and any error (see spawn_acker() in
    // async-nats's jetstream/context.rs: `timeout(..., subscription).await.ok()`
    // then unconditionally drops the permit) - that's exactly what
    // publish_stream() does today by discarding the future it gets back.
    // Keeping the future alive here instead is what makes a later flush
    // able to see a real failure rather than silently losing the row.
    pending_stream_acks: Vec<async_nats::jetstream::context::PublishAckFuture>,
    // Publishes held back by pgnats.publish_batch_size, oldest first. Sent by
    // send_buffered() before any other operation, so they keep their order.
    buffered_publishes: Vec<OutgoingPublish>,
    // The shared buffer buffered publishes are copied into (see
    // `OutgoingPublish::new_in`); empty between messages.
    publish_arena: bytes::BytesMut,
    // A send of buffered publishes started at the end of a statement or
    // transaction, where nothing may block (send_buffered_in_background).
    // Awaited, and its error reported, by the next operation.
    background_send: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl NatsClient {
    pub fn new(config: Option<Config>, config_fetcher: fn() -> Config) -> Self {
        Self {
            current_config: config,
            config_fetcher,
            connection: None,
            jetstream: None,
            cached_buckets: HashMap::new(),
            cached_object_stores: HashMap::new(),
            pending_stream_acks: Vec::new(),
            buffered_publishes: Vec::new(),
            publish_arena: bytes::BytesMut::new(),
            background_send: None,
        }
    }

    pub async fn publish(
        &mut self,
        subject: impl ToString,
        message: impl ToBytes,
        reply: Option<impl ToString>,
        headers: Option<serde_json::Value>,
    ) -> anyhow::Result<()> {
        let subject = subject.to_string();
        let message: Vec<u8> = message.to_bytes()?;
        let conn = self.get_connection().await?;
        let headers = headers.map(extract_headers).transpose()?;

        if let Some(reply) = reply {
            let reply = reply.to_string();

            if let Some(headers) = headers {
                conn.publish_with_reply_and_headers(subject, reply, headers, message.into())
                    .await?;
            } else {
                conn.publish_with_reply(subject, reply, message.into())
                    .await?;
            }
        } else if let Some(headers) = headers {
            conn.publish_with_headers(subject, headers, message.into())
                .await?;
        } else {
            conn.publish(subject, message.into()).await?;
        }

        Ok(())
    }

    /// [`Self::publish`] for `pgnats.publish_batch_size` = `batch_size` > 1,
    /// without waiting: checks the message and adds it to the buffer. The
    /// caller then sends the buffer if it is full ([`Buffered::Full`]), or
    /// connects first ([`Buffered::NotConnected`], see
    /// [`Self::connect_and_buffer`]), and arranges for the rest to be sent
    /// when the statement ends (`ctx::send_buffered_at_statement_end`).
    pub(crate) fn buffer_publish(
        &mut self,
        subject: &str,
        message: impl ToBytes,
        reply: Option<impl ToString>,
        headers: Option<serde_json::Value>,
        batch_size: usize,
    ) -> anyhow::Result<Buffered> {
        let msg =
            OutgoingPublish::new_in(&mut self.publish_arena, subject, message, reply, headers)?;
        let Some(conn) = self.connection.as_ref() else {
            return Ok(Buffered::NotConnected(msg));
        };
        msg.check(conn)?;
        self.buffered_publishes.push(msg);
        Ok(if self.buffered_publishes.len() >= batch_size {
            Buffered::Full
        } else {
            Buffered::Added
        })
    }

    /// The rest of [`Self::buffer_publish`] when there was no connection yet:
    /// connects, then checks and buffers `msg`, sending the buffer if full.
    pub(crate) async fn connect_and_buffer(
        &mut self,
        msg: OutgoingPublish,
        batch_size: usize,
    ) -> anyhow::Result<()> {
        msg.check(self.connected().await?)?;
        self.buffered_publishes.push(msg);
        if self.buffered_publishes.len() >= batch_size {
            self.send_buffered().await?;
        }
        Ok(())
    }

    /// Sends the buffered publishes, after waiting for any background send
    /// (whose error, if any, is returned).
    pub async fn send_buffered(&mut self) -> anyhow::Result<()> {
        let earlier = match self.background_send.take() {
            Some(handle) => background_send_result(handle).await,
            None => Ok(()),
        };
        let now = if self.buffered_publishes.is_empty() {
            Ok(())
        } else {
            let msgs = std::mem::take(&mut self.buffered_publishes);
            match self.connected().await {
                Ok(conn) => send_publishes(conn, msgs).await,
                Err(e) => Err(e),
            }
        };
        earlier.and(now)
    }

    /// Starts sending the buffered publishes on the runtime without waiting,
    /// for where the backend must not block: statement end (a memory-context
    /// callback) and the end of a transaction. Chained after any earlier
    /// background send, and awaited by the next operation, so order holds.
    /// Without a connection the buffer is kept for the next operation.
    pub fn send_buffered_in_background(&mut self, rt: &tokio::runtime::Runtime) {
        if self.buffered_publishes.is_empty() {
            return;
        }
        let Some(conn) = self.connection.clone() else {
            return;
        };
        let msgs = std::mem::take(&mut self.buffered_publishes);
        let earlier = self.background_send.take();
        self.background_send = Some(rt.spawn(async move {
            let earlier = match earlier {
                Some(handle) => background_send_result(handle).await,
                None => Ok(()),
            };
            let now = send_publishes(&conn, msgs).await;
            earlier.and(now)
        }));
    }

    /// Send a request to `subject` and await a single reply, bounded by `timeout`.
    ///
    /// The deadline is authoritative: `send_request` is wrapped in
    /// [`tokio::time::timeout`], so a responder that never replies cannot block
    /// the backend beyond `timeout` (which the caller derives from
    /// `pgnats.request_timeout_max_ms`). On expiry a clear error is returned.
    pub async fn request(
        &mut self,
        subject: impl ToString,
        message: impl ToBytes,
        timeout: Duration,
    ) -> anyhow::Result<Vec<u8>> {
        let subject = subject.to_string();
        let message: Vec<u8> = message.to_bytes()?;

        let request = Request::new().payload(message.into());

        let result = tokio::time::timeout(
            timeout,
            self.get_connection()
                .await?
                .send_request(subject.clone(), request),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "nats_request timed out for subject '{subject}' after {timeout:?} without a reply"
            )
        })??;

        Ok(result.payload.to_vec())
    }

    /// Publishes and waits for this message's actual JetStream ack.
    ///
    /// `Context::publish()`/`publish_with_headers()` don't themselves wait
    /// for the ack - they return a `PublishAckFuture` that must be awaited
    /// a second time to get it. This used to be discarded here (`let _ =
    /// js.publish(...).await?`), which only confirmed the message was
    /// handed to the connection, not that the stream accepted it -
    /// dropping a `PublishAckFuture` hands it to async-nats's own
    /// background "acker" task (see `spawn_acker` in
    /// `async-nats::jetstream::context`), which waits for the ack (or
    /// times out) and then unconditionally discards the result either way.
    /// A failed or timed-out ack was therefore never surfaced here despite
    /// this function's own doc promising "JetStream persistence and
    /// delivery guarantees."
    pub async fn publish_stream(
        &mut self,
        subject: impl ToString,
        message: impl ToBytes,
        headers: Option<serde_json::Value>,
    ) -> anyhow::Result<()> {
        let subject = subject.to_string();
        let message: Vec<u8> = message.to_bytes()?;
        let headers = headers.map(extract_headers).transpose()?;
        let js = self.get_jetstream().await?;

        let ack = if let Some(headers) = headers {
            js.publish_with_headers(subject, headers, message.into())
                .await?
        } else {
            js.publish(subject, message.into()).await?
        };
        ack.await?;

        Ok(())
    }

    /// Like [`Self::publish_stream`], but returns as soon as the message is
    /// handed to the connection instead of waiting for this one message's
    /// JetStream ack. The ack is not discarded, though - it's queued in
    /// `pending_stream_acks` so [`Self::flush_stream_acks`] can verify it
    /// later. Callers must flush before treating the publish as durable;
    /// nothing here calls flush automatically.
    ///
    /// async-nats gates in-flight (unacked) publishes on its own semaphore,
    /// default capacity 5,000 - `Context::publish()`'s returned
    /// `PublishAckFuture` only releases its permit when it's either awaited
    /// or dropped (dropping hands it to async-nats's own background
    /// "acker" task, which awaits it on our behalf). Holding every future
    /// in `pending_stream_acks` without ever awaiting or dropping any of
    /// them - which is what this function did before this comment was
    /// added - starves that release path entirely: past the semaphore's
    /// capacity, every subsequent publish blocks forever on
    /// `acquire_owned().await`, and that block happens inside a foreign
    /// Rust future `block_on()`'d from C, which is not a point Postgres's
    /// own interrupt handling can reach - confirmed directly, not
    /// theoretical: `pg_cancel_backend`/`pg_terminate_backend` both failed
    /// to stop a backend wedged this way, and recovering it took `kill -9`
    /// on the backend process, which is a hard, unclean stop. Draining well
    /// under that 5,000 capacity here is what keeps this function from
    /// ever being able to reach that state.
    pub async fn publish_stream_async(
        &mut self,
        subject: impl ToString,
        message: impl ToBytes,
        headers: Option<serde_json::Value>,
    ) -> anyhow::Result<()> {
        let subject = subject.to_string();
        let message: Vec<u8> = message.to_bytes()?;
        let headers = headers.map(extract_headers).transpose()?;
        let js = self.get_jetstream().await?;

        let ack = if let Some(headers) = headers {
            js.publish_with_headers(subject, headers, message.into())
                .await?
        } else {
            js.publish(subject, message.into()).await?
        };

        self.queue_ack(ack).await
    }

    /// Like [`Self::put_value`], but pipelined the same way
    /// [`Self::publish_stream_async`] is - queues the ack instead of
    /// waiting for it, shares the same `pending_stream_acks` queue and
    /// [`Self::flush_stream_acks`].
    ///
    /// `kv::Store::put()` is, itself, nothing more than
    /// `self.stream.context.publish(subject, value).await?.await?` -  the
    /// exact same `Context::publish()` this uses for
    /// `publish_stream_async()`, just with the subject built from the
    /// bucket's key-value prefix instead of a caller-given subject. `Store`
    /// doesn't expose a way to get the first await's `PublishAckFuture`
    /// without also driving the second, so this rebuilds that subject
    /// itself from `Store`'s own public `prefix`/`put_prefix` fields (the
    /// same two `put()` reads) and publishes through this client's own
    /// already-held `Context` rather than `Store`'s private one - both are
    /// contexts on the same underlying connection, so this is equivalent,
    /// not a workaround.
    ///
    /// Two things `Store::put()` does that this does *not*: it doesn't
    /// validate the key (`kv::is_valid_key()` isn't reachable from outside
    /// the crate - only its regex-backed rules are lost, not enforcement:
    /// a key that's empty or has a leading/trailing `.` would build a
    /// syntactically different subject than intended instead of failing
    /// fast, so callers must pre-sanitize keys the same way this session's
    /// subject-building already does for stream subjects), and it doesn't
    /// support `use_jetstream_prefix` (JetStream domains) - both fine for
    /// the common case (this deployment included) but worth knowing if
    /// either ever changes.
    pub async fn put_value_async(
        &mut self,
        bucket: impl ToString,
        key: impl AsRef<str>,
        data: impl ToBytes,
    ) -> anyhow::Result<()> {
        let data: Vec<u8> = data.to_bytes()?;
        let subject = {
            let store = self.get_or_create_bucket(bucket).await?;
            let mut subject = String::with_capacity(store.prefix.len() + key.as_ref().len());
            subject.push_str(store.put_prefix.as_ref().unwrap_or(&store.prefix));
            subject.push_str(key.as_ref());
            subject
        };
        let js = self.get_jetstream().await?;
        let ack = js.publish(subject, data.into()).await?;

        self.queue_ack(ack).await
    }

    async fn queue_ack(
        &mut self,
        ack: async_nats::jetstream::context::PublishAckFuture,
    ) -> anyhow::Result<()> {
        self.pending_stream_acks.push(ack);

        if self.pending_stream_acks.len() >= PENDING_STREAM_ACK_LIMIT {
            let pending = std::mem::take(&mut self.pending_stream_acks);
            drain_stream_acks(pending).await?;
        }

        Ok(())
    }

    /// Awaits every ack queued by [`Self::publish_stream_async`]/
    /// [`Self::put_value_async`] on this connection since the last flush
    /// (whether that was an explicit call here or an automatic drain once
    /// `PENDING_STREAM_ACK_LIMIT` was reached), concurrently. Returns the
    /// number flushed by *this* call - not a running total, and not
    /// necessarily every publish since the backend connected, since an
    /// automatic drain may already have flushed and cleared earlier ones.
    /// Drops every queued ack without awaiting it (transaction abort; see
    /// `ctx::discard_pending_acks_on_abort`).
    pub fn discard_stream_acks(&mut self) {
        self.pending_stream_acks.clear();
    }

    pub async fn flush_stream_acks(&mut self) -> anyhow::Result<u64> {
        let pending = std::mem::take(&mut self.pending_stream_acks);
        drain_stream_acks(pending).await
    }

    /// Blocks until every plain (non-JetStream) publish handed to this
    /// connection so far has been written to the socket *at the point this
    /// call actually runs*.
    ///
    /// `Client::publish()` only awaits handing the message to async-nats's
    /// internal command channel - it returns `Ok(())` the moment the
    /// connection actor task accepts the message, not once it's actually on
    /// the wire. `Client::flush()` resolves only after async-nats's
    /// connection actor observes `poll_flush()` return `Ready(Ok(()))`
    /// (confirmed by reading async-nats 0.45's own `lib.rs` run loop - flush
    /// observers are drained only in that branch), so this is a genuine
    /// wait-for-actual-socket-write, not just another buffered command.
    ///
    /// **Real, measured caveat - read before relying on this for
    /// durability**: calling this once after a large, fast batch (e.g. one
    /// call per row from a tight Postgres loop publishing 200k rows) does
    /// *not* reliably prevent loss under heavy burst + system load,
    /// confirmed by direct reproduction against the exact stall condition
    /// this function was written to fix (a real `nats_sidecar` benchmark: a
    /// heavy 32-process teardown immediately followed by a high-burst
    /// single-consumer run) - 2 of 5 trials with a single trailing flush
    /// still stalled short, no better than the 1 of 5 baseline with no
    /// flush at all. Only flushing after *every single publish* eliminated
    /// the stall in reproduction (0 of 3 trials), at a real, severe cost -
    /// ~50-80x slower than unflushed publishing, measured directly (200k
    /// rows: 0.25-0.4s unflushed vs 20s with a flush after every row).
    /// Flushing every 500 rows, which costs essentially nothing extra
    /// (0.43s for 200k rows, same ballpark as unflushed), still stalled in
    /// 1 of 3 trials - not a safe middle ground either, at least not at
    /// that granularity. **This means the loss isn't only "data sitting
    /// unflushed when the SQL function returns" - it happens somewhere
    /// during a large in-flight burst itself**, and this function on its
    /// own, called only after a batch, is not a complete fix for that
    /// specific pathological condition. It is still a real, correct
    /// primitive - "did this client actually write what it published so
    /// far" - useful on its own terms (e.g. before a commit, under
    /// ordinary/non-pathological load), just not a proven cure for silent
    /// loss under this specific extreme stress shape without flushing far
    /// more often than is affordable by default.
    ///
    /// This does not confirm nats-server received or routed the message
    /// (core NATS publish has no ack, unlike JetStream's
    /// [`Self::flush_stream_acks`]) - only that this client actually wrote
    /// it to its own socket.
    pub async fn flush(&mut self) -> anyhow::Result<()> {
        let conn = self.get_connection().await?;
        conn.flush().await?;
        Ok(())
    }

    pub async fn invalidate_connection(&mut self) {
        // Send what is still buffered on this connection first, under the
        // same rules as the flush below: bounded, and skipped when the client
        // is not connected (those messages could not be sent anyway).
        let connected = self.connection.as_ref().is_some_and(|conn| {
            conn.connection_state() == async_nats::connection::State::Connected
        });
        if connected {
            let _ = tokio::time::timeout(FLUSH_ON_CLOSE_TIMEOUT, self.send_buffered()).await;
        }
        self.buffered_publishes.clear();
        self.background_send = None;

        let connection = { self.connection.take() };

        {
            self.cached_buckets.clear();
            self.cached_object_stores.clear();
            let _ = self.jetstream.take();
            let _ = self.current_config.take();
        }

        if let Some(conn) = connection {
            // Client::drain() only queues a drain command for async-nats's
            // connection task and returns at once; it does not wait for that
            // task to write what is still buffered. On backend exit the
            // runtime is gone right after this, so without an explicit,
            // awaited flush the last messages a session published could be
            // lost (measured: 2-7 of every 300 short psql sessions that each
            // published 30 messages lost all of them). Bounded so that exit
            // or a config change is not held up for long by a stalled server,
            // and skipped when the client is not connected: those messages
            // could not be sent anyway, and a flush would wait for a reconnect.
            if conn.connection_state() == async_nats::connection::State::Connected {
                let _ = tokio::time::timeout(FLUSH_ON_CLOSE_TIMEOUT, conn.flush()).await;
            }
            let _ = conn.drain().await;
        }
    }

    /// Whether `new_config` differs from the configuration the cached
    /// connection was made with, i.e. whether
    /// [`Self::check_and_invalidate_connection`] would do anything.
    pub fn config_changed(&self, new_config: &Config) -> bool {
        self.current_config.as_ref().map(|c| &c.nats_opt) != Some(&new_config.nats_opt)
    }

    pub async fn check_and_invalidate_connection(&mut self, new_config: Config) {
        let (changed, new_config) = {
            let config = &self.current_config;

            let changed = config.as_ref().map(|c| &c.nats_opt) != Some(&new_config.nats_opt);

            (changed, new_config)
        };

        if changed {
            self.invalidate_connection().await;

            self.current_config = Some(new_config);
        }
    }

    pub async fn put_value(
        &mut self,
        bucket: impl ToString,
        key: impl AsRef<str>,
        data: impl ToBytes,
    ) -> anyhow::Result<u64> {
        let bucket = self.get_or_create_bucket(bucket).await?;
        let data: Vec<u8> = data.to_bytes()?;
        let version = bucket.put(key, data.into()).await?;

        Ok(version)
    }

    pub async fn get_value<T: FromBytes>(
        &mut self,
        bucket: impl ToString,
        key: impl Into<String>,
    ) -> anyhow::Result<Option<T>> {
        let bucket = self.get_or_create_bucket(bucket).await?;

        bucket
            .get(key)
            .await?
            .map(|d| d.to_vec())
            .map(T::from_bytes)
            .transpose()
    }

    pub async fn delete_value(
        &mut self,
        bucket: impl ToString,
        key: impl AsRef<str>,
    ) -> anyhow::Result<()> {
        let bucket = self.get_or_create_bucket(bucket).await?;
        bucket.delete(key).await?;

        Ok(())
    }

    pub async fn get_server_info(&mut self) -> anyhow::Result<async_nats::ServerInfo> {
        let connection = self.get_connection().await?;
        Ok(connection.server_info())
    }

    pub async fn get_file(
        &mut self,
        store: impl ToString,
        name: impl AsRef<str> + Send,
    ) -> anyhow::Result<Vec<u8>> {
        let store = self.get_or_create_object_store(store).await?;
        let mut file = store.get(name).await?;

        // Object metadata is supplied by the broker. Do not allocate based on
        // its claimed size before any object bytes have arrived.
        let mut content = Vec::new();
        let _ = file.read_to_end(&mut content).await?;

        Ok(content)
    }

    pub async fn put_file(
        &mut self,
        store: impl ToString,
        name: impl AsRef<str>,
        content: Vec<u8>,
    ) -> anyhow::Result<()> {
        let store = self.get_or_create_object_store(store).await?;
        let mut reader = BufReader::new(Cursor::new(content));
        let _ = store.put(name.as_ref(), &mut reader).await?;

        Ok(())
    }

    pub async fn delete_file(
        &mut self,
        store: impl ToString,
        name: impl AsRef<str>,
    ) -> anyhow::Result<()> {
        let store = self.get_or_create_object_store(store).await?;
        store.delete(name).await.map_err(|e| e.into())
    }

    pub async fn get_file_info(
        &mut self,
        store: impl ToString,
        name: impl AsRef<str>,
    ) -> anyhow::Result<ObjectInfo> {
        let store = self.get_or_create_object_store(store).await?;
        store.info(name).await.map_err(|e| e.into())
    }

    pub async fn get_file_list(&mut self, store: impl ToString) -> anyhow::Result<Vec<ObjectInfo>> {
        let store = self.get_or_create_object_store(store).await?;
        let mut vec = vec![];
        let mut list = store.list().await?;

        while let Some(object) = list.next().await {
            vec.push(object?);
        }

        Ok(vec)
    }
}

impl NatsClient {
    /// The connection, for an operation: buffered publishes are sent first,
    /// so they reach NATS before anything this operation does.
    async fn get_connection(&mut self) -> anyhow::Result<&Client> {
        if self.has_buffered() {
            self.send_buffered_boxed().await?;
        }
        self.connected().await
    }

    /// Whether buffered publishes (or a background send) are waiting.
    fn has_buffered(&self) -> bool {
        !self.buffered_publishes.is_empty() || self.background_send.is_some()
    }

    /// [`Self::send_buffered`] behind a box: kept out of line so that every
    /// operation's future stays as small as it was without buffering.
    #[cold]
    fn send_buffered_boxed(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>> {
        Box::pin(self.send_buffered())
    }

    /// The connection, connecting if needed, without sending buffered publishes.
    #[allow(clippy::expect_used)]
    async fn connected(&mut self) -> anyhow::Result<&Client> {
        if self.connection.is_none() {
            self.initialize_connection().await?;
        }

        Ok(self
            .connection
            .as_ref()
            .expect("unreachable, must be initialized"))
    }

    #[allow(clippy::expect_used)]
    async fn get_jetstream(&mut self) -> anyhow::Result<&Context> {
        if self.has_buffered() {
            self.send_buffered_boxed().await?;
        }
        if self.connection.is_none() {
            self.initialize_connection().await?;
        }

        Ok(self
            .jetstream
            .as_ref()
            .expect("unreachable, must be initialized"))
    }

    #[allow(clippy::expect_used)]
    async fn get_or_create_bucket(&mut self, bucket: impl ToString) -> anyhow::Result<&Store> {
        let bucket = bucket.to_string();

        if !self.cached_buckets.contains_key(&bucket) {
            let new_store = {
                let jetstream = self.get_jetstream().await?;

                if let Ok(store) = jetstream.get_key_value(&bucket).await {
                    store
                } else {
                    jetstream
                        .create_key_value(async_nats::jetstream::kv::Config {
                            bucket: bucket.clone(),
                            ..Default::default()
                        })
                        .await?
                }
            };

            let _ = self.cached_buckets.insert(bucket.clone(), new_store);
        }

        Ok(self
            .cached_buckets
            .get(&bucket)
            .expect("unreachable, must be initialized"))
    }

    #[allow(clippy::expect_used)]
    async fn get_or_create_object_store(
        &mut self,
        store: impl ToString,
    ) -> anyhow::Result<&ObjectStore> {
        let bucket = store.to_string();

        if !self.cached_object_stores.contains_key(&bucket) {
            let new_store = {
                let jetstream = self.get_jetstream().await?;

                if let Ok(store) = jetstream.get_object_store(&bucket).await {
                    store
                } else {
                    jetstream
                        .create_object_store(async_nats::jetstream::object_store::Config {
                            bucket: bucket.clone(),
                            ..Default::default()
                        })
                        .await?
                }
            };

            let _ = self.cached_object_stores.insert(bucket.clone(), new_store);
        }

        Ok(self
            .cached_object_stores
            .get(&bucket)
            .expect("unreachable, must be initialized"))
    }

    async fn initialize_connection(&mut self) -> anyhow::Result<()> {
        let config = self.current_config.get_or_insert_with(self.config_fetcher);

        let mut opts = async_nats::ConnectOptions::new().client_capacity(config.nats_opt.capacity);

        if let Some(tls) = &config.nats_opt.tls {
            match tls {
                NatsTlsOptions::Tls { ca } => {
                    opts = opts
                        .require_tls(true)
                        .add_root_certificates(resolve_config_path(ca)?)
                }
                NatsTlsOptions::MutualTls { ca, cert, key } => {
                    opts = opts
                        .require_tls(true)
                        .add_root_certificates(resolve_config_path(ca)?)
                        .add_client_certificate(
                            resolve_config_path(cert)?,
                            resolve_config_path(key)?,
                        );
                }
            }
        }

        let connection = opts
            .connect(format!(
                "{0}:{1}",
                config.nats_opt.host, config.nats_opt.port
            ))
            .await
            .inspect_err(|_| {
                self.current_config = None;
            })?;

        let mut jetstream = async_nats::jetstream::new(connection.clone());
        jetstream.set_timeout(std::time::Duration::from_secs(5));

        self.connection = Some(connection);
        self.jetstream = Some(jetstream);

        Ok(())
    }
}
