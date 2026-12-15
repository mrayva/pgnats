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
