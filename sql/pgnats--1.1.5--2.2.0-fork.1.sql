-- Fork 1.1.5 -> 2.2.0-fork.1 (merge of upstream 2.2.0): no schema changes.
-- Fork 1.1.5 already has the fork's four functions, and upstream's 2.0.0-2.2.0
-- scripts change no SQL objects. They are recreated here (as no-ops) so that this
-- script and pgnats--2.2.0--2.2.0-fork.1.sql leave identical schemas.
--
-- Install the rebuilt library and restart PostgreSQL before updating the
-- extension. Subscribing, unsubscribing and FDW configuration now require a
-- superuser; callbacks must be owned by a superuser in a superuser-controlled
-- schema; other roles need USAGE on the foreign server (see CHANGELOG.md).

CREATE OR REPLACE FUNCTION "nats_publish_flush"() RETURNS VOID
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'nats_publish_flush_wrapper';

CREATE OR REPLACE FUNCTION "nats_publish_binary_stream_async"(
	"subject" TEXT,
	"payload" bytea,
	"headers" jsonb DEFAULT NULL
) RETURNS VOID
LANGUAGE c
AS 'MODULE_PATHNAME', 'nats_publish_binary_stream_async_wrapper';

CREATE OR REPLACE FUNCTION "nats_publish_stream_flush"() RETURNS bigint
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'nats_publish_stream_flush_wrapper';

CREATE OR REPLACE FUNCTION "nats_put_binary_async"(
	"bucket" TEXT,
	"key" TEXT,
	"data" bytea
) RETURNS VOID
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'nats_put_binary_async_wrapper';
