-- Upstream 2.2.0 -> this fork: add the fork's four functions. Otherwise the
-- schema is identical to upstream 2.2.0.
--
-- CREATE OR REPLACE because PostgreSQL may reach this script from installs that
-- already have some of them: from fork 1.1.0 or 1.1.1 the shortest upgrade path
-- runs through upstream's 1.1.1 -> 2.0.0 -> 2.1.0 -> 2.2.0 scripts, and the fork's
-- own 1.1.1 already created the two stream functions.
--
-- Install the rebuilt library and restart PostgreSQL before updating the
-- extension. Review callback ownership and foreign-server USAGE grants for the
-- stricter checks upstream 2.1.0 introduced (see CHANGELOG.md).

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
