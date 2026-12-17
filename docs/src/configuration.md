# Configuration

To configure the NATS connection, you need to create a Foreign Server:

```sql
CREATE SERVER nats_fdw_server FOREIGN DATA WRAPPER pgnats_fdw OPTIONS (
    --  IP/hostname of the NATS message server (default: 127.0.0.1)
    host 'localhost',

    -- TCP port for NATS connections (default: 4222)
    port '4222',

    -- Internal command buffer size in messages (default: 128)
    capacity '128',

    -- Path to the CA (Certificate Authority) certificate used to verify the NATS server certificate (default: unset, required for TLS)
    tls_ca_path '/path/ca',

    --  Path to the client certificate for mutual TLS authentication (default: unset; optional unless server requires client auth)
    tls_cert_path '/path/cert',

    -- Path to the client private key corresponding to nats.tls.cert (default: unset; required if nats.tls.cert is set)
    tls_key_path '/path/key',

    -- Name of the NATS subject for sending role change notifications (e.g., when the Postgres instance transitions between master and replica)
    notify_subject 'my.subject'

    -- URL of the Patroni REST API used to retrieve the current Postgres instance name.
    -- This is required when sending role change notifications (e.g., when the Postgres instance transitions between master and replica)
    patroni_url 'http://localhost:8008/patroni'
);
```

## Request timeout cap

The `nats_request_*` functions cap how long they wait for a reply so a request
cannot block a backend indefinitely. The cap is a superuser-only GUC:

| GUC | Default | Meaning |
|---|---|---|
| `pgnats.request_timeout_max_ms` | `60000` | Upper bound, in milliseconds, for every `nats_request_*` call |

```sql
-- Show the current cap.
SHOW pgnats.request_timeout_max_ms;

-- Superusers can raise or lower it (session-scoped via set_config).
SET pgnats.request_timeout_max_ms = 30000;
```

Only superusers can change this value, so a role granted `USAGE` on the foreign
server cannot raise its own request-timeout cap. Timeouts are interpreted as
follows: `<= 0` is rejected, values above the cap are clamped down to it, and a
`NULL` timeout is bounded by the cap as well.

> [!NOTE]
> Waits on NATS are interruptible: `pg_cancel_backend`, `statement_timeout` and
> `pg_terminate_backend` stop a request (or any other pgnats call, such as a
> publish or flush while the server is unreachable) within about 50 ms. The cap
> above still bounds how long a request waits when nobody cancels it.

## Subscription callback queue

Each database's subscriber worker runs callbacks one at a time, as soon as
messages arrive. Messages that arrive faster than the callbacks run wait in a
queue whose memory is capped:

| GUC | Default | Meaning |
|---|---|---|
| `pgnats.subscription_queue_size` | `256MB` | Memory for messages waiting for their callbacks, per worker (payload plus 64 bytes each) |

A message that would exceed the cap is dropped (Core NATS is at-most-once), and
the worker logs how many were dropped. Set it in `postgresql.conf` or with
`ALTER SYSTEM`; a worker reads it when it starts.

```sql
ALTER SYSTEM SET pgnats.subscription_queue_size = '1GB';
SELECT pg_reload_conf();
```

## Subscription callback batching

By default the subscriber worker runs each callback call in a transaction of
its own and commits it. A callback that writes therefore costs one commit, and
one WAL flush, per message. The worker can instead run the callbacks of several
queued messages in one transaction:

| GUC | Default | Meaning |
|---|---|---|
| `pgnats.subscription_batch_size` | `1` | Queued messages whose callbacks share one transaction; `1` turns batching off |

```sql
ALTER SYSTEM SET pgnats.subscription_batch_size = 32;
SELECT pg_reload_conf();
```

The worker only takes messages that are already queued and never waits for a
batch to fill, so batching adds no latency. Each callback call still runs in its
own subtransaction: a callback that fails undoes only its own writes, logs a
warning as before, and the other calls in the batch commit. The setting is read
when the worker starts and on configuration reload.

Measured with 300,000 messages of 40 bytes (one subscriber worker; this disk
flushes WAL in about 1 µs, so a real disk gains more from batching):

| Callback | `1` | `16` | `64` |
|---|---|---|---|
| `INSERT` the payload into a table | 4.7 µs/msg (212k/s) | 2.7–3.2 µs/msg (≈340k/s) | 2.7 µs/msg (374k/s) |
| No writes (`SELECT nextval(...)`) | 2.5 µs/msg (407k/s) | 2.0 µs/msg (497k/s) | 2.0 µs/msg (501k/s) |

Before this release (each call parsed and planned anew), the same callbacks
took 8.5 and 5.9 µs per message.

Trade-offs:

* A crash, or a commit that fails (a deferred constraint, say), loses every
  callback write of the uncommitted batch; the worker logs how many messages
  the rolled-back batch held. Delivery is at-most-once either way.
* Other sessions see a batch's writes together, at its commit.
* Every writing subtransaction takes a transaction ID. Past 64 of them in one
  transaction, PostgreSQL's per-backend subtransaction cache overflows, and
  snapshot checks in other sessions get slower while the batch runs. Keep
  `subscription_batch_size` × callbacks per subject at 64 or less.

### Array callbacks

A callback can take `bytea[]` instead of `bytea`. With
`subscription_batch_size` above 1, it is then called once per subject in each
batch, with all of that subject's payloads in arrival order, so it can handle
them as a set, with one `INSERT ... SELECT ... FROM unnest($1)` instead of one
`INSERT` per message:

```sql
CREATE FUNCTION public.store_events(payloads bytea[]) RETURNS void
    LANGUAGE sql AS $$ INSERT INTO events(body) SELECT unnest(payloads) $$;
SELECT nats_subscribe('events.>', 'public.store_events'::regproc);
```

Same benchmark as above, worker CPU per message for an inserting callback:

| Callback | `16` | `64` | `256` |
|---|---|---|---|
| `bytea`, one `INSERT` per message | — | 2.4–2.5 µs | — |
| `bytea[]`, one `INSERT ... SELECT unnest(...)` per call | 0.8 µs | 0.5 µs | 0.4–0.6 µs |

With batching off (`1`), an array callback is called with a one-element array
per message (about 5 µs per message, a little slower than a `bytea` callback).

How a batch is dispatched:

* Its messages are grouped by subject: subjects in the order of their first
  message, each subject's payloads in arrival order. Messages on different
  subjects can therefore run in a different order than they arrived; the
  order within a subject is kept.
* For each subject, each of its callbacks runs in its own subtransaction: an
  array callback once, with all the payloads, a `bytea` callback once per
  payload. Both kinds can subscribe to the same subject.
* A failing array call undoes all of its own writes for that subject and
  batch; to keep the good messages, handle bad ones inside the function.
* An array callback uses one subtransaction per call, not per message, so it
  is not limited by the 64-subtransaction advice above.

## Publish batching

By default every `nats_publish_*` call hands its message to the NATS client at
once. A session that publishes many messages per statement (one per row of a
query, say) can have them handed over in batches instead:

| GUC | Default | Meaning |
|---|---|---|
| `pgnats.publish_batch_size` | `1` | Messages a backend collects before sending them together; `1` turns batching off |

```sql
SET pgnats.publish_batch_size = 16;
SELECT nats_publish_binary('trades.' || exchange, row_to_msgpack(t)) FROM trades t;
```

Above 1, each publish is checked at once (subject, reply subject, payload size
including headers, header values), so a bad row still fails its own statement,
and then buffered. The buffer is sent when it is full, when the statement ends
(also when it fails or is cancelled), before any other pgnats call in the
session (so order is kept with `nats_publish_flush()`, requests, JetStream and
KV calls), and at commit, abort and backend exit. Publishing stays
non-transactional, as without batching: a rollback does not take messages back.

A full buffer goes to the NATS client as one command, so the client's I/O
thread wakes up once per batch instead of once per message. Measured with one
`nats_publish_binary` per row (messages per second, batching off → `16` → `64`):

| Backends publishing | `1` (off) | `16` | `64` |
|---|---|---|---|
| 1 | 1.62M | 2.13M (+31%) | 2.13M (+31%) |
| 24 | 8.06M | 10.20M (+27%) | 10.90M (+35%) |

Values from 16 to 64 cover most of the gain; larger ones (`256`) add nothing.
Use it for bulk publishing.

The foreign server's `capacity` option (default 128) bounds the client's
command queue in commands, and a batch is one command. While NATS is slow or
unreachable, a backend can therefore queue up to `capacity` ×
`publish_batch_size` messages (8192 at 128 × 64) before a publish blocks,
instead of `capacity`.

Trade-offs:

* Messages wait for their statement to end. A statement that publishes and
  then keeps running (a long procedure, `pg_sleep`) sends its last messages
  late.
* An error sending the end-of-statement batch (the connection was lost, say) is
  reported by the session's next pgnats call, as "sending publishes buffered by
  an earlier statement failed".

Any user can set it, for a session, role or database.

## Notification payload example

```json
{
  "status": "Master",
  "listen_adresses": ["127.0.0.1", "127.0.0.2"],
  "port": 5432,
  "name": "pg-instance-01"
}
```

```json
{
  "status": "Replica",
  "listen_adresses": ["127.0.0.1"],
  "port": 5432,
  "name": null
}
```
