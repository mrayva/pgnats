# CHANGELOG

## [2.2.0-fork.1] - unreleased

Merges upstream luxms/pgnats 2.2.0 (security review F-001 to F-006, GHSA-6prf-2g74-m883,
PostgreSQL 15+ on the Luxms pgrx 0.20.1 fork) into this fork, keeping the fork's
additions (fork 1.1.1 to 1.1.5 below; those fork releases branched off upstream 1.1.0).

### Added

* `pgnats.publish_batch_size` (default 1, off): a backend collects that many
  `nats_publish_*` messages and hands them to the NATS client together, sending
  the rest when the statement ends, before any other pgnats call, and at
  commit, abort and exit. Each message is still checked when published. A full
  buffer goes to the client as one command, so its I/O thread wakes once per
  batch: with 16, about 31% more messages per second for one backend and 27%
  for 24 (64: 35%). See
  [publish batching](docs/src/configuration.md#publish-batching).
* `pgnats.subscription_batch_size` (default 1, off): the subscriber worker runs
  the callbacks of up to that many queued messages in one transaction, each call
  in its own subtransaction, so a failed callback still undoes only its own
  writes. One commit, and one WAL flush, per batch instead of per message: an
  inserting callback went from 4.7 to 2.7 µs per message at 16-64 on a disk
  whose flush takes 1 µs, more on real disks. See
  [subscription callback batching](docs/src/configuration.md#subscription-callback-batching).
* Array callbacks: `nats_subscribe` also accepts a function taking `bytea[]`.
  With `pgnats.subscription_batch_size` above 1, it is called once per subject
  in each batch with that subject's payloads in arrival order (one-element
  arrays when batching is off), so it can store them with one set-based
  statement. An inserting callback used 0.5 µs of worker CPU per message at a
  batch size of 64, against 2.4-2.5 µs as a `bytea` callback. Batches are now
  dispatched grouped by subject. See
  [array callbacks](docs/src/configuration.md#array-callbacks).
* The subscriber worker now reloads its configuration on SIGHUP
  (`pg_reload_conf()`).
* Subscription callbacks reuse a saved plan of `SELECT callback($1)` instead of
  parsing and planning it for every message; it is rebuilt when the function or
  its owner changes, as the callback name cache already was. An inserting
  callback went from 8.5 to 4.7 µs per message, one that writes nothing from
  5.9 to 2.5.
* Depends on async-nats 0.50.0 from a fork
  ([mrayva/nats.rs](https://github.com/mrayva/nats.rs/tree/async-nats-0.50.0-publish-batch),
  `[patch.crates-io]` in `Cargo.toml`) that adds `Client::publish_batch`; the
  rest of async-nats is unchanged.
* Batched publishes copy their subjects and payloads into one shared 64 KiB
  buffer instead of allocating two buffers per message, and
  `nats_publish_binary`/`nats_publish_text` read their arguments in place
  instead of copying them first: about 3-4% more messages per second at
  batch size 64, no measurable change at 16 or with batching off.

### Fixed

* After `DROP EXTENSION pgnats` and `CREATE EXTENSION pgnats` (with its
  foreign server) within about a second, the subscriber worker kept calling
  the callbacks subscribed to the old extension, which were no longer in the
  new, empty subscriptions table, next to any subscribed afterwards: every
  message ran through both. The worker checks for a dropped extension about
  once a second and never saw it missing. It now remembers the extension's OID
  and, when it changes, drops the subscriptions it holds and loads them again
  from the table.

* A subscription callback that raised an error after writing had its writes
  committed anyway, with "resource was not closed" and "transaction left
  non-empty SPI stack" warnings: the worker caught the error and then committed
  the transaction. A failed callback is now rolled back, and a commit that fails
  is rolled back and logged instead of ending the worker.

* `pgnats.so` could fail to load with "cannot allocate memory in static TLS
  block". mimalloc's default initial-exec thread-locals made the whole
  library need glibc's small static TLS reserve for dlopen()ed libraries,
  which it filled with a few bytes to spare next to the PostgreSQL 18
  packages' own libraries; 32 more bytes of thread-locals made it fail.
  mimalloc is now built with `local_dynamic_tls`, so pgnats.so no longer
  needs static TLS (and the test harness no longer sets `GLIBC_TUNABLES`).

* Messages published just before a session ends are no longer lost. The exit
  callback that flushes and closes a backend's NATS connection was registered in
  `_PG_init`, which with `shared_preload_libraries` runs in the postmaster, whose
  exit callbacks every backend clears at startup, so it never ran; and it only
  queued async-nats's drain without waiting for buffered messages to be written.
  About 1 in 100 short sessions that published 30 messages and exited lost all of
  them. Each process now registers the callback when it first uses NATS, and it
  waits up to 2 seconds for buffered messages to be written (skipped when the
  client is not connected, so exit and shutdown are not delayed while NATS is down).

* Query cancel, `statement_timeout` and `pg_terminate_backend()` now stop every pgnats
  call that waits on NATS, within about 50 ms. Before, a backend waiting on an
  unreachable server (`nats_publish_flush()`, a request, a JetStream or KV call, or a
  plain publish once the client's send buffer filled) ignored all three until NATS came
  back, and SIGKILL, which restarts the whole cluster, was the only way out. Upstream
  2.2.0 only bounded requests (`pgnats.request_timeout_max_ms`); the bound remains.
* A rollback now discards the acks its transaction queued with
  `nats_publish_binary_stream_async`/`nats_put_binary_async`. Before, a failed ack
  from a rolled-back transaction failed a later, unrelated transaction's
  `nats_publish_stream_flush()`.
* Reuse the foreign-server authorization (superuser, or USAGE) within a statement.
  Upstream 2.2.0 checks it with SPI queries on every call, which made a per-row
  `nats_publish_*` about 190x slower than before (44 s instead of 0.23 s for 500,000
  rows); the merged build takes about 0.2 s. The check still runs again for each
  statement, after any catalog change in the transaction, and whenever the current role
  changes, so a `REVOKE` committed by another session applies from this session's next
  statement rather than in the middle of a running one.
* Subscriptions no longer drop messages in bursts, and deliver them in milliseconds.
  Upstream 2.2.0 capped the worker's callback queue at 256 messages, while the worker
  slept up to 1 s between rounds and nothing woke it when a message arrived; a burst of
  1,000 delivered 256. The fork before this merge had no cap, but also the 1 s sleep.
  Now the worker wakes on each arrival, and the queue is capped by memory instead,
  `pgnats.subscription_queue_size` (default 256MB per worker), which still bounds
  memory under a flood (upstream finding C) for any message size. Measured against fork
  1.1.5 on bursts up to 1,000,000 messages: no losses for either, about the same or
  higher throughput, and median latency 4 ms instead of 520 ms.
* Check a callback's owner and schema once per function, not once per message.
  Upstream 2.2.0 ran two catalog queries for every message, which made callbacks about
  20x slower (about 2,600/s instead of 53,000/s). The result is cached and cleared by
  PostgreSQL's catalog invalidation whenever a function, schema, role or database
  changes, so an owner or superuser change still applies from the next message.
* Queue a configuration change that arrives while a database's subscriber worker is
  still starting (the fork's 1.1.x launcher fix), on top of upstream's pending-control
  queue, which covered subscribe/unsubscribe only.
* Keep reporting a subscription whose NATS stream has ended to the worker (fork 1.1.x),
  now over upstream's reliable control lane.

### Upgrading

* From upstream 2.2.0, or fork 1.1.5: `pgnats--2.2.0--2.2.0-fork.1.sql` /
  `pgnats--1.1.5--2.2.0-fork.1.sql` add the fork's four functions. Older versions of
  either line chain to these.
* Subscribing, unsubscribing and FDW configuration now require a superuser, callbacks must
  be owned by a superuser in a superuser-controlled schema, and other roles need
  `GRANT USAGE ON FOREIGN SERVER ...` to use pgnats at all (upstream 2.1.0).

## [2.2.0] - 2026-12-09

### Security

* Fix a permanent deadlock in the subscription API (GHSA-6prf-2g74-m883): the launcher no longer holds `pgnats_launcher_message_bus` across a blocking `shm_mq` send, and delivery is nonblocking and resumable.
* Bound per-worker mailbox and queue memory; reject overload with SQLSTATE `53400` instead of blocking or silently dropping control messages.
* Run subscription callbacks through a bounded lane with a separate reliable control lane, so a callback flood cannot starve subscribe/unsubscribe; Core NATS callbacks are at-most-once.
* Make re-entrant `nats_subscribe`/`nats_unsubscribe` from a callback nonblocking; overload returns an error instead of re-entering the deadlock.
* Bound `nats_request_*` waits with the new `pgnats.request_timeout_max_ms` setting (default 60 s, superuser-only); non-positive timeouts are rejected and larger values are clamped.
* Recover subscriber workers after a kill or configuration change and resubscribe without silent loss.

### Fixed

* Recover from partial `shm_mq` writes by retrying the same payload (`nowait`, `force_flush`) and popping only after success.
* Keep unrelated databases responsive while a callback is slow or blocked.
* Drain the launcher bus without head-of-line blocking and release the lock before sending.

### Added

* Deterministic black-box regression suite (`tests/deadlock`, `t00`–`t09`) covering the deadlock, saturation, partial sends, worker kill, callback flood, request timeout and missing-worker cases.

## [2.1.0] - 2026-12-04

### Fixed

* Adopt Luxms pgrx `v0.20.1.1` to accept packaged PostgreSQL compiler metadata and diagnostic flags while preserving ABI checks.
* Install matching Clang 17 and ICU development headers for MosOS packaging.
* Select `xid8` from the installed server's `TransactionId` width, fixing Astra builds that enabled it for Postgres Pro Standard (#34).
* Isolate Cargo output and PGRX configuration for each vendor, PostgreSQL version, and XID width across Astra, RPM, and ALT packages.

### Security

* Apply the separate rust-in-peace source review: enforce administrative and foreign-server permissions, and validate callback identity and ownership.
* Harden shared-memory queue boundaries, object buffering and cached connection reloads.
* Add a threat model, deployment guidance and regression coverage; see `docs/security/rust-in-peace-review.md`.

## [2.0.0] - 2026-12-03

### Security

* Update `rustls-webpki`, `webpki-roots`, `url`, and Tokio to address certificate trust, URL stack exhaustion, and I/O safety advisories.
* Force the serial `curve25519-dalek` backend on x86_64 to avoid RUSTSEC-2026-0620 while NATS authentication depends on the 4.x series. Version-only scanners still flag this dependency; builds must retain the Cargo configuration's backend flag.

### Changed

* Upgrade the Luxms pgrx fork and cargo-pgrx to 0.20.1, requiring Rust 1.99.1.
* Require PostgreSQL 15 or newer, default to PostgreSQL 15, and remove PostgreSQL 14 compatibility paths. Supported build features cover PostgreSQL 15–18.
* Build the CI cargo-pgrx tool from the same revision as the extension's lockfile.
* Add the extension upgrade path from 1.1.1 to 2.0.0; the SQL API and schema are unchanged.

## [fork 1.1.5] - 2026-08-23

### Added

* `nats_publish_flush()` - blocks until every plain (non-JetStream) publish
  made on this backend connection *up to that point* has been written to
  the socket. Root-caused via a real `nats_sidecar` benchmark stall:
  `async-nats`'s `Client::publish()` only awaits handing the message to its
  internal command channel, not writing it to the wire - under a high call
  rate (one `nats_publish_binary`/etc. call per row from a tight Postgres
  loop) the connection's write/flush loop can fall behind, and a
  "successfully" published message (`Ok(())`) can sit unsent in an internal
  buffer with nothing before this release able to detect it. Same class of
  gap the JetStream path already had a fix for (`nats_publish_stream_flush`)
  - core NATS still has no publish ack, so this confirms the client actually
  wrote the message, not that the server received it.
  `nats_publish_binary`/`nats_publish_text`/`nats_publish_json`/
  `nats_publish_jsonb` are unchanged by default - this is opt-in.

  **Measured, not just asserted: this does not fully close the original
  stall on its own.** Reproduced directly against the real stress condition
  that surfaced it (a heavy 32-`nats_sidecar`-instance teardown immediately
  followed by a high-burst single-consumer publish): a single flush call
  after a 200k-row batch still stalled short in 2 of 5 trials, no better
  than 1 of 5 with no flush at all - the loss can accumulate *during* a
  large in-flight burst, not just linger unflushed after the batch ends.
  Only flushing after *every single publish* reliably prevented the stall
  in reproduction (0 of 3 trials), at a real, severe cost: ~50-80x slower
  (200k rows, 0.25-0.4s unflushed vs 20s flushed every row). A coarser
  middle ground (flush every 500 rows, ~free at 0.43s for 200k rows) still
  stalled in 1 of 3 trials - not a safe default granularity either. Shipped
  anyway because it's a real, correctly-implemented primitive useful on its
  own terms for ordinary (non-pathological-burst) durability checkpoints
  (e.g. before a commit) - see its own doc comment
  (`src/api/nats.rs::nats_publish_flush`) for the full measured picture
  before relying on it as a complete fix for this specific extreme load
  shape.

## [fork 1.1.4] - 2026-08-17

### Changed

* Raised the async publish/put paths' stop-and-wait batch size
  (`PENDING_STREAM_ACK_LIMIT`) from 1,000 to 3,000. `join_all()`-ing a
  batch of pending acks has a fixed cost that's amortized over more
  messages with a bigger batch. Measured, 2M real rows, single
  connection: 1,000 -> 210,637 rows/s, 2,000 -> 224,921, 3,000 ->
  230,443-235,183, 4,800 -> 233,754 (flat past 3,000, not worth trading
  away headroom under async-nats's 5,000 in-flight-ack semaphore for
  no further gain). Same measured gain on both the stream and KV async
  paths, since they share this batching mechanism.

  Also tried and rejected (not shipped, not in this diff): a true
  sliding window - await only the single oldest ack once the window
  fills, instead of the whole batch - on the theory that it would avoid
  blocking on a batch's own tail latency. Measured *worse* (~179,500
  rows/s, reproduced twice): the per-await overhead this stack pays
  on nearly every message in that design outweighs the bubble it
  was meant to remove. Batch size is the lever that works here, not
  batch *granularity*.

## [fork 1.1.3] - 2026-08-17

### Changed

* pgnats's own Rust-side heap allocations (subject `String`s, payload
  `Vec<u8>`s, ack-tracking structures - not Postgres's `palloc`, which is
  untouched) now go through `mimalloc` instead of the system allocator.
  A `perf record -g` profile of the 1.1.1 async publish path (12M rows)
  showed ~11% of total CPU time in glibc allocator internals
  (`_int_malloc`/`_int_free_chunk`/`realloc`/`malloc_consolidate`/...) -
  consistent with the many small, short-lived per-row allocations the
  async publish/put paths make. Same tradeoff nats_asio already makes for
  its own build (`NATS_ASIO_USE_MIMALLOC`).

  Measured, single connection, real rows, both fully acked: stream async
  publish 207,900 -> 216,163 rows/s (+4%), KV async put 194,932 ->
  217,014 rows/s (**+11%**) - roughly tracking the allocator's measured
  share of the profile.

## [fork 1.1.2] - 2026-08-17

### Added (New Features)

* `nats_put_binary_async(bucket, key, data)`: pipelined KV put, mirroring
  1.1.1's `nats_publish_binary_stream_async()` - queues the ack instead
  of waiting for it, sharing the same `pending_stream_acks` queue,
  `PENDING_STREAM_ACK_LIMIT` auto-drain, and `nats_publish_stream_flush()`
  as the stream-publish async path (no separate flush function needed;
  `kv::Store::put()` turned out to be nothing more than
  `context.publish(subject, value).await?.await?` under the hood - the
  same mechanism, just with the subject built from the bucket's
  key-value prefix). Not durable until `nats_publish_stream_flush()` is
  called. Doesn't validate the key or support JetStream domains the way
  `nats_put_binary()` does - pre-sanitize keys.

  Measured: 500,000 real rows, single connection, fully acked -
  194,932 rows/s, vs ~2,467 rows/s per connection for the existing
  synchronous `nats_put_binary()` (~2,467/s single-connection derived
  from a 16-connection/41,505 rows/s aggregate measurement) - roughly
  **79x** on one connection, and past native `nats bench kv put`'s own
  16-client aggregate ceiling (41,382 msgs/s), which has no async/
  pipelined put mode to compare against directly.

## [fork 1.1.1] - 2026-08-17

### Fixed

* `nats_publish_binary_stream()` / `nats_publish_json_stream()` /
  `nats_publish_jsonb_stream()` / `nats_publish_text_stream()` now actually
  wait for and check the message's JetStream ack. Previously, the
  `PublishAckFuture` returned by `async_nats::jetstream::Context::publish()`
  was discarded (`let _ = js.publish(...).await?`) - that only confirmed
  the message was handed to the connection, not that the stream accepted
  it. Dropping a `PublishAckFuture` hands it to async-nats's own background
  "acker" task, which waits for the ack (or times out) and then
  unconditionally discards the result either way - so a failed or
  timed-out ack was never surfaced to the caller, despite these
  functions' own docs promising "JetStream persistence and delivery
  guarantees." A publish that genuinely fails now raises a real error
  and aborts the calling transaction, instead of silently succeeding.

### Added (New Features)

* `nats_publish_binary_stream_async(subject, payload, headers)`: pipelined
  JetStream publish. Returns as soon as the message is handed to the
  connection (gated only by async-nats's own max-in-flight-acks semaphore,
  default 5,000) instead of blocking on that one message's ack the way
  `nats_publish_binary_stream()` does - useful when the per-message round
  trip is the bottleneck for high-throughput row-mode publishing. The ack
  is queued on the backend connection, not discarded.
* `nats_publish_stream_flush()`: awaits every ack queued by
  `nats_publish_binary_stream_async()` on the current backend connection,
  concurrently, and raises an error naming every publish that failed to
  ack (not just the first). **A publish made with
  `nats_publish_binary_stream_async()` is not durable until this is
  called** - nothing flushes it automatically.

## [1.1.1] - 2026-10-14

### Security

* Upgrade `async-nats` to 0.47 and refresh `rustls` and `rustls-webpki` to fix TLS handshake and certificate/CRL validation vulnerabilities.
* Update `tokio-postgres` and retain the `postgres-protocol` fixes for malformed PostgreSQL responses and excessive SCRAM iteration counts.
* Update both affected `rand` dependency versions and `time` to fix unsoundness and stack-exhaustion vulnerabilities.
* Update the test HTTP server to use patched `h2`, update `anyhow`, and use the Git CLI for build metadata to remove vulnerable `git2` code.

### Changed

* Raise the minimum supported Rust version to 1.88, as required by the updated dependencies.
* Add the extension upgrade path from 1.1.0 to 1.1.1; the SQL API and schema are unchanged.

## [1.1.0] - 2025-12-15

### Changed

* Changed `pgnats_version()` signature: The function providing version information has been updated to return a detailed table of build metadata instead of a single text string.

  * Old Signature: `pgnats_version() RETURNS TEXT`

  * New Signature: `pgnats_version() RETURNS TABLE (version TEXT, commit_date TEXT, short_commit TEXT, branch TEXT, last_tag TEXT)`

* Changed `nats_subscribe()` and `nats_unsubscribe()` signatures: The second parameter changed from function name (`TEXT`) to function OID (`OID`). Use `regproc` cast for convenience: `SELECT nats_subscribe('subject', 'my_function'::regproc);`

  * Old Signature: `nats_subscribe(subject TEXT, fn_name TEXT)`

  * New Signature: `nats_subscribe(subject TEXT, fn_oid OID)`

### Added (New Features)

* When a subscribed PostgreSQL function is dropped, this event trigger automatically removes the corresponding entry from the `pgnats.subscriptions` table, preventing background worker errors.
