#!/usr/bin/env python3
"""Publishes the result of an arbitrary SQL query to NATS, one message per
row, encoded with a chosen pg_zerialize binary format, with the subject
built from the per-row values of chosen columns. Optionally does this for
every format in one run and prints a performance comparison across them.

Unlike zerialize_e2e_test.sh/.sql (a fixed regression fixture wired into
CI, with deliberately crafted edge-case rows), this is a general-purpose
tool for ad hoc testing against any table/view/query: point it at a real
table, pick the columns that should form the subject, pick one or more
formats, and it publishes every row.

Example (matching a real NYSE trades table with mixed-case columns),
benchmarking all 7 formats against the same query in one run:

    ./nats_publish_from_sql.py \\
        --sql 'SELECT * FROM nyse_eqy_us_all_trade_20260105' \\
        --subject-columns 'Exchange,Symbol' \\
        --format all \\
        --limit 100000 \\
        --verify

That publishes each row's whole tuple, encoded per format, to a subject
built from that row's own Exchange/Symbol values plus the format as the
last token (e.g. "N.AAPL.msgpack" - see --no-subject-format-suffix to
omit it), once per requested format. With --verify, each format's run
also proves nats_tool can receive and decode every one of its messages,
by spinning up a consumer and cross-checking its decoded output against
pg_zerialize's own <format>_to_jsonb decode of the same rows (as an
unordered multiset -- subjects built from arbitrary, possibly non-unique
column values can't be used to correlate individual rows back to a
source identity in the general case, so content, not position, is what's
verified) -- and timing how long that took, for a throughput comparison
across formats.

Streaming, not materializing: --sql is wrapped in a single query that
computes each row's payload once (row_to_<fmt>) and both publishes it and
(with --verify) projects its jsonb reference from that same evaluation -
nothing about --sql is copied into a temp table first, so this scales to
a query returning millions of rows without duplicating them server-side.
How that query is run differs by mode, since only --verify actually needs
row data back in Python:

  - Without --verify: one plain execute() wrapping the whole thing in
    SELECT count(*), sum/avg/min/max(payload size) FROM (...) - Postgres
    does the counting and the payload-size aggregation, this script never
    touches a row. Fast and simple, but no progress feedback while it
    runs, and a failure partway through can't report how many rows had
    already published by then (only that some number of the earlier ones
    did - NATS publish is not transactional, see below).
  - With --verify: fetched row-by-row via psycopg's cursor.stream()
    (libpq single-row mode - no real server-side DECLARE CURSOR, no
    held-open transaction), since the reference list has to end up in
    Python either way for the comparison. This is also what
    --progress-every reports against, and where payload-size stats are
    accumulated in Python instead of via a separate query.

A subject-column value containing whitespace, '.', or a NATS wildcard
character ('*'/'>') would otherwise corrupt the subject's token structure
(see build_subject_expr()'s docstring). By default (--on-bad-subject-value
normalize) those characters are collapsed to '_' and every row publishes -
real-world data commonly has this (NYSE symbols like "AAM WS", tickers
like "BRK.A"), and only the subject is affected, never the payload. Pass
--on-bad-subject-value reject for the opposite: abort the whole run at the
first bad value instead - but note that's only caught at the row it occurs
on, so rows the server already evaluated by then have already been
published, since NATS publish side effects aren't transactional/
rollback-able. If you need a hard guarantee that nothing gets published
unless the whole result set is clean, filter/validate the source data
before pointing this at it either way.

--batch-size N (opt-in, default 1 = off) groups up to N rows *within each
subject* into one columnar NATS message - {"col1":[v,v,...],"col2":[v,v,...]}
instead of a row object. Two ways to build that batch document, chosen with
--batch-encoding:

  - "native" (default): pg_zerialize's rows_to_<fmt>_columnar(anyarray) -
    deforms each row's tuple directly in C++ and writes columns straight
    into the target format, no jsonb intermediate. Requires pg_zerialize
    >= 1.12. On 1.13 and later it uses <fmt>_columnar_agg(names, c1, c2,
    ...) instead, which builds the same document from the column values
    without a row value and an array per row; with --batch-grouping pages,
    1.14's tid_block(ctid) gives each row's page.
  - "jsonb": jsonb_build_object()+jsonb_agg() then <fmt>_from_jsonb() - the
    original implementation, kept for comparison. Column alignment across
    the batch (col1[i] and col2[i] belonging to the same source row) is
    guaranteed by giving every column's jsonb_agg() the same explicit
    ORDER BY - see build_batched_publish_query()'s docstring for why
    that's load-bearing, not cosmetic.

Where this helps and where it doesn't - measured, not assumed, and the
honest result cuts differently than a first look at the encoder-level cost
suggests: profiling zerialize's writers directly (no SQL/jsonb involved,
see the sibling investigation this tool grew out of) showed formats with a
fixed per-document cost - Ion's mandatory local symbol table, FlexBuffers'
key/value deduplication - lose that overhead almost entirely once
amortized across a batch (Ion: ~5x smaller, ~2-8x faster in that isolated
test). Real batching through this tool's original jsonb-based SQL path
told a different story: --batch-size 100 against 200k real rows cut
payload size 2.2-4.6x across every format (confirmed real, not estimated),
but *reduced* publish throughput for every format except Ion, which came
out roughly breakeven - the window function + GROUP BY +
jsonb_build_object()/jsonb_agg() machinery needed to actually build a
batch in SQL had real, substantial cost of its own, and for formats with
less fixed per-document overhead to amortize away (msgpack, cbor, beve
especially), that construction cost outweighed the encoder-level saving.

--batch-encoding native (the default) closes that gap: pg_zerialize's
native columnar encoder does the same column-array construction in C++,
via heap_deform_tuple, with no jsonb round-trip at all. Measured against
the same 200k real rows, batch=100: every format got *faster*, not just
smaller - msgpack 1.8x, ion 4.9x (2.2x vs the old jsonb-batched path),
bson 1.5x, zera 2.0x, beve 2.0x, flexbuffers 2.4x. Pass --batch-encoding
jsonb to reproduce the old (size-win-only) behavior for comparison.

Column *name* length matters too, specifically in row mode (--batch-size
1, the default): every message re-serializes every field's key string,
with no batch to amortize it across - so a schema with verbose column
names pays that cost on every single row, every single message. Measured
directly (see scripts/nyse_trade_short_cols_view.sql), 20,000 real NYSE
rows, row mode, --format all, comparing the real column names (some up
to 38 characters, e.g. "Trade Reporting Facility TRF Timestamp") against
a view aliasing every column to 2 letters:

  format       bytes/row (long->short)  size cut  publish rate gain
  -----------  -----------------------  --------  -----------------
  msgpack      358B -> 131B              2.73x     +26%
  cbor         362B -> 131B              2.76x     +19%
  zera         648B -> 425B              1.53x     +7%
  flexbuffers  539B -> 296B              1.82x     +15%
  ion          399B -> 160B              2.49x     +20%
  bson         413B -> 183B              2.26x     +15%
  beve         369B -> 141B              2.62x     +13%

msgpack/cbor benefited the most - neither deduplicates keys within a
document at all, so shrinking key strings has maximal proportional
impact. zera and flexbuffers benefited the least - both already intern/
deduplicate keys internally, so a chunk of their per-row overhead lives
elsewhere (shape/type metadata) and doesn't scale with raw key-string
length. Throughput gains are real but consistently smaller than the
byte savings, the same pattern --workers' own numbers below show: row-
mode publish throughput is dominated by the per-message publish() round
trip itself, not encoding cost, so a smaller payload helps without being
the whole story.

--workers N (opt-in, default 1 = off) tests connection-level parallelism
alongside per-message encoding cost: splits --sql's rows across N
independent Postgres connections, each publishing its own physical
page-range share concurrently. Without --verify, each worker uses the
same one-round-trip server-side aggregation build_count_query()/
build_batched_count_query() already use for the single-connection path -
no row data shipped back to Python - since an earlier version of this
path streamed every row back for row-by-row Python-side counting even
without --verify, which is GIL-bound across worker threads and was a real
(now-fixed) cause of its scaling falling off: confirmed directly via a
controlled isolation test (server-side count-only vs Python-side row
iteration, same query, same worker counts) that this GIL bottleneck
explained most of an earlier gap. Also chased down a second real
bottleneck one layer down: pgnats's per-backend NATS connection runs on
its own thread_local Tokio runtime, which defaulted to one OS worker
thread per CPU core (25 threads/backend on a 24-core box) - with many
concurrent backends that's real oversubscription, and was measurably
causing aggregate throughput to *decline* past ~24 workers. Fixed
upstream in pgnats (src/ctx.rs, worker_threads(2) instead of the
per-core default) - see that commit for why new_current_thread() (the
seemingly obvious fix) was tried first and made things ~9x worse, not
better.

Real scaling, not just theoretical - measured against real NYSE rows,
msgpack: unbatched, 2M rows: 1 worker 670k rows/s, 2 workers 967k/s,
4 workers 1.47M/s, 8 workers 2.15M/s, 16 workers 2.46M/s, continuing
(post-fix) up to ~3.0M/s around 64 workers before plateauing - the
individual-row publish() round trip is the limit here, not encoding or
NATS. Combined with --batch-size (native encoding, 500), 30M rows: the
real unlock - up to ~7.3M rows/s (90 workers), since batching collapses
the number of individual publish() calls (and their per-call latency)
by ~500x while parallelism still scales the reduced call count across
connections. For scale: raw `nats bench pub` (no Postgres involved) on
this same server measured a single client at 4.56M msgs/sec (340B
messages) and 16 clients aggregating 9.1M msgs/sec / 6.2 GiB/sec at
~25KB messages (matching this pipeline's actual batched payload size) -
even the best combined result here (--workers 90 --batch-size 500) only
uses roughly 484MB/s of that, meaning NATS itself is nowhere near
saturated; Postgres-side per-call/per-row cost is still the real ceiling.
Combinable with --batch-size (each worker batches its own share the
same way the single-connection path would) and --verify (one shared
nats_tool consumer per format; each worker streams and contributes its
own slice of the decoded reference list, merged before comparing).

--jetstream (opt-in, off by default) publishes via JetStream
(nats_publish_binary_stream) instead of core NATS pub/sub
(nats_publish_binary) - persisted, replayable messages rather than
fire-and-forget - and, with --verify, consumes via nats_tool's js_grub
mode instead of grub. Everything above (row mode, --batch-size/
--batch-encoding, --workers) works the same way underneath; --jetstream
only changes the transport.

Requires --subject-prefix. This tool creates one JetStream stream per
--format, covering a subject *pattern* built the same way
default_topic() already builds the --verify consumer's subscribe topic
for core mode: one '*' per --subject-columns column plus the format as
the last token (e.g. --subject-prefix trades --subject-columns
'Sequence Number' --format msgpack -> stream pattern
'trades.*.msgpack', matching concrete published subjects like
'trades.156341.msgpack'). Confirmed directly against a real nats-server
(not assumed) that a stream subject pattern whose *first* token is a
bare wildcard is rejected outright - "subjects that overlap with
jetstream api require no-ack to be true" - so a --subject-prefix isn't
optional here the way it is for core NATS mode; --subject-columns alone
(no prefix) would produce a pattern like '*.msgpack', which JetStream
refuses to create a stream for.

The stream itself is created (or updated, if it already exists) by
shelling out to `nats_tool pub --js --create_stream` once per format
before publishing starts, reusing nats_tool's own tested JetStream
stream-create/update logic (js_stream_utils.hpp) rather than
reimplementing the JS API's create/update/info request-response
protocol here. Consumers are ephemeral-named (a random suffix per run)
to avoid colliding with a leftover durable consumer from an earlier run
of this tool against the same stream.

--jetstream-async (opt-in, requires --jetstream, pgnats >= 1.1.1)
switches the publish_fn to nats_publish_binary_stream_async(), which
returns as soon as a message is handed to the connection instead of
blocking on that one message's ack, plus one nats_publish_stream_flush()
call per connection at the end to verify every queued ack (included in
the reported publish time - an async publish isn't durable until
flushed). This matters because nats_publish_binary_stream() (used
without --jetstream-async) turned out to be effectively round-trip-bound
per message: measured directly, a single connection went from 4,427
rows/s (blocking, genuinely awaiting each ack) to 207,900 rows/s
(pipelined via --jetstream-async) publishing the identical 500,000 real
rows, all still fully acked and durable (0 loss both ways) - a ~47x gain
on one connection alone, well past this tool's own best *64-connection*
blocking-mode aggregate (~142k rows/s) from before this flag existed.
Requires pgnats >= 1.1.1: earlier versions don't have
nats_publish_binary_stream_async()/nats_publish_stream_flush() (and,
worth knowing regardless of this flag, pgnats < 1.1.1's
nats_publish_binary_stream() silently discarded a message's ack instead
of checking it - a failed or timed-out JetStream publish was never
surfaced as an error before that fix).

Requires: psycopg (v3) - already available in this environment. Connects
using standard libpq environment variables (PGHOST/PGPORT/PGUSER/
PGPASSWORD/PGDATABASE/...), same as psql; override with --dsn if needed.
"""

import argparse
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

import psycopg
from psycopg import sql

FORMATS = ("msgpack", "cbor", "zera", "flexbuffers", "ion", "bson", "beve", "arrow")

# A NATS subject token can't contain whitespace or the wildcard characters
# '*'/'>' (they'd change what the token means to a subscriber), and '.'
# specifically can't appear in a *column value* used to build a subject
# because '.' is this tool's own token separator - a value containing one
# silently splits into an extra token, corrupting the subject's structure
# with no error at all. Real-world data hits both: NYSE trade data has
# symbols with embedded spaces (warrant/rights tickers like "AAM WS") and,
# separately, class-of-share tickers with embedded dots (e.g. "BRK.A") are
# common enough elsewhere to matter. Postgres's ~ operator understands \s
# in ARE (advanced regex) mode, its default, so this same pattern is
# pushed server-side as part of the per-row subject expression itself (see
# build_subject_expr()) rather than checked in Python.
BAD_SUBJECT_TOKEN_PATTERN = r"[\s.*>]"

STATS_LINE_RE = re.compile(r"Stats: (\d+) events/sec")


def parse_args():
    p = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    p.add_argument("--sql", default=None,
                    help="Arbitrary SELECT statement producing the row set to publish "
                         "(e.g. 'SELECT * FROM my_table WHERE ...'). Required unless "
                         "--source-table is given instead.")
    p.add_argument("--source-table", default=None,
                    help="Skip --sql's own per-run materialize-into-throwaway-table step "
                         "(materialize_partitioned(): a real 'CREATE UNLOGGED TABLE ... AS "
                         "SELECT' + COUNT(*), then a DROP TABLE at the end - genuine Postgres "
                         "I/O, cache-state-dependent, can be tens of seconds on a 100M+ row "
                         "table) and ctid-partition this ALREADY-EXISTING table directly "
                         "instead, for repeated benchmark runs against the same static dataset. "
                         "Equivalent to '--sql SELECT * FROM <name>' but never creates or drops "
                         "any table - the table must already exist with the right columns "
                         "(build it once, e.g. 'CREATE UNLOGGED TABLE snap AS SELECT ... FROM "
                         "...'). Mutually exclusive with --sql. Must be a plain identifier "
                         "(no schema-qualification/quoting) - validated below.")
    p.add_argument("--subject-columns", required=True,
                    help="Comma-separated column names (must be present in --sql's result). "
                         "Each row's subject is these columns' own values, dot-joined, "
                         "in the given order (e.g. 'Exchange,Symbol' -> subject 'N.AAPL').")
    p.add_argument("--format", required=True,
                    help="Comma-separated pg_zerialize binary format(s), case-insensitive, or "
                         f"'all' for every one of: {', '.join(FORMATS)}. More than one runs "
                         "each format in turn against the same --sql and prints a performance "
                         "comparison at the end.")
    p.add_argument("--subject-prefix", default="",
                    help="Literal token(s) prepended to every subject, e.g. 'trades' -> "
                         "'trades.N.AAPL'. Omit for no prefix.")
    p.add_argument("--subject-format-suffix", action=argparse.BooleanOptionalAction, default=True,
                    help="Append the format name as the last subject token, e.g. "
                         "'N.AAPL.msgpack' (default: on). Lets consumers subscribe by format "
                         "(e.g. '*.*.msgpack'), and is what keeps multiple formats run via "
                         "--format from colliding on the same subjects.")
    p.add_argument("--on-bad-subject-value", choices=("normalize", "reject"), default="normalize",
                    help="How to handle a subject-column value containing whitespace, '.', or a "
                         "NATS wildcard character ('*'/'>'). 'normalize' (default) collapses runs "
                         "of them to a single '_' and publishes every row - real-world data "
                         "commonly has this (e.g. NYSE symbols like 'AAM WS', or class-of-share "
                         "tickers like 'BRK.A'); the payload is never affected, only the subject. "
                         "'reject' aborts the whole run at the first bad value instead (see the "
                         "module docstring for what that means for rows already published by "
                         "then).")
    p.add_argument("--limit", type=int, default=None,
                    help="Cap the number of rows published (applied to --sql's result). "
                         "Strongly recommended for large tables.")
    p.add_argument("--batch-size", type=int, default=1,
                    help="Group up to N rows into a single columnar NATS message instead of "
                         "one message per row (opt-in, default: 1 = off). Rows are batched "
                         "*within* each subject (partitioned by --subject-columns) so a batch "
                         "never mixes rows that would otherwise get different subjects - a "
                         "batch's message is {\"col1\":[v,v,...], \"col2\":[v,v,...], ...} "
                         "rather than a row object, built via jsonb_build_object()+jsonb_agg() "
                         "then <fmt>_from_jsonb(). Measured (see module docstring for numbers): "
                         "cuts payload size 2-5x across every format (see --batch-encoding for "
                         "whether it's also a throughput win).")
    p.add_argument("--batch-encoding", choices=("native", "jsonb"), default="native",
                    help="Only meaningful with --batch-size > 1. 'native' (default) uses "
                         "pg_zerialize's rows_to_<fmt>_columnar(anyarray) - deforms each row's "
                         "tuple directly in C++, no jsonb intermediate - measured as a real "
                         "throughput win (1.5-4.9x faster), not just a smaller-payload one. "
                         "'jsonb' uses the original jsonb_build_object()+jsonb_agg()+"
                         "<fmt>_from_jsonb() construction, kept for comparison - measured as a "
                         "payload-size win only (2.2-4.6x smaller) but a publish-throughput "
                         "*loss* for every format except Ion, since the GROUP BY/jsonb "
                         "construction cost outweighs the encoder-level saving. Requires "
                         "pg_zerialize >= 1.12 for 'native'.")
    p.add_argument("--batch-grouping", choices=("exact", "pages"), default="exact",
                    help="Only meaningful with --batch-size > 1, native --batch-encoding and the "
                         "parallel path (--workers > 1 or --target-rate). 'exact' (default) cuts "
                         "each subject's rows into batches of exactly --batch-size, which needs "
                         "row_number() OVER (PARTITION BY subject) - a sort of every row. 'pages' "
                         "skips that sort: it batches each subject's rows by physical page range "
                         "(ctid), with a page width per subject sized from a 1%% sample so that "
                         "batches hold roughly 2/3 to all of --batch-size rows (per-page variance "
                         "can add a few %%). Subjects too rare to fill a batch within one chunk "
                         "of ~400 pages send one smaller batch per chunk, so expect somewhat more "
                         "messages than 'exact' (+17%% on 60M rows with the real NYSE exchange "
                         "mix). Each worker runs its range as a series of such chunks. Rows keep "
                         "physical order within a batch. Measured on those 60M rows, msgpack, "
                         "--batch-size 500: 1.3-1.5x the rows/s of 'exact' at 4-24 workers "
                         "(24.3M vs 17.6M rows/s at 24).")
    p.add_argument("--workers", type=int, default=1,
                    help="Split --sql's rows across N parallel SQL connections instead of one "
                         "(opt-in, default: 1 = off), each publishing its own share "
                         "concurrently - tests whether publish throughput scales with "
                         "connection-level parallelism, not just per-message encoding cost. "
                         "Requires materializing --sql's rows into a throwaway UNLOGGED table "
                         "first (dropped when the run ends) - --sql has no guaranteed row order "
                         "on its own, so partitioning it directly across independent connections "
                         "isn't safe. Rows are then split into N roughly-equal, non-overlapping "
                         "physical page (ctid) ranges, one per worker. Combinable with "
                         "--batch-size (each worker batches its own share) and --verify (one "
                         "shared consumer per format; each worker's decoded reference rows are "
                         "merged before comparing). Don't push this past roughly the host's own "
                         "logical core count: each worker is a Postgres backend connection, and "
                         "pgnats gives each backend its own small tokio runtime (see pgnats's "
                         "own src/ctx.rs) - past the core count that's pure thread oversubscription "
                         "with no upside. Measured directly on a 24-logical-core host (batched, "
                         "115M-row NYSE table): --workers 24 (mean 12.78M rows/s across 2 "
                         "reversed-order trials) was AT LEAST as fast as --workers 64 (mean 11.51M "
                         "rows/s across 5 trials, with more variance including a slower outlier) - "
                         "going past the core count bought nothing and added risk, not headroom.")
    p.add_argument("--target-rate", type=float, default=None,
                    help="Cap the AGGREGATE publish rate at N rows/sec instead of publishing as "
                         "fast as --workers can go (opt-in, default: off = today's unthrottled "
                         "behavior, unchanged). Decouples the offered input rate to a downstream "
                         "consumer from whatever throughput a given --workers count happens to "
                         "achieve on a given run - the latter drifts run to run (page cache state, "
                         "CPU contention) enough that comparing two runs' loss/zero-loss behavior "
                         "at 'the same --workers' is not actually comparing them at the same input "
                         "rate. Implemented by splitting each worker's own row range into "
                         "--rate-chunks-per-worker further sub-ranges and sleeping between them to "
                         "hold the achieved rate to the target - NOT by streaming rows back to "
                         "Python per-row (that path is deliberately avoided elsewhere in this tool, "
                         "see run_parallel_worker()'s own comment on why it's GIL-bound and slow); "
                         "each chunk still uses the same one-round-trip aggregate-count query the "
                         "unthrottled path does, just scoped to a smaller row range. Forces the "
                         "--workers > 1 parallel/materialized code path even when --workers is left "
                         "at its default of 1, since that path owns the chunking machinery this "
                         "needs. Not combinable with --verify (v1 scope - the fleet-benchmark use "
                         "case this exists for never uses --verify; streaming+pacing together adds "
                         "real complexity for no known need yet).")
    p.add_argument("--rate-chunks-per-worker", type=int, default=20,
                    help="Only meaningful with --target-rate. How many smaller physical-page "
                         "sub-ranges each worker's own share is split into for pacing (default: "
                         "20). Higher = smoother/more accurate rate control (checks and corrects "
                         "more often) at the cost of more round trips; lower = coarser control "
                         "with less overhead. 20 chunks over a multi-second run checks roughly "
                         "every few hundred milliseconds to a few seconds depending on table size "
                         "and worker count - tune down for a short --limit-ed run, up for very "
                         "smooth long-run pacing.")
    p.add_argument("--jetstream", action="store_true",
                    help="Publish via JetStream (nats_publish_binary_stream) instead of core "
                         "NATS pub/sub (nats_publish_binary), and (with --verify) consume via "
                         "nats_tool's js_grub mode instead of grub. Requires --subject-prefix - "
                         "see the module docstring for why a JetStream stream's subject pattern "
                         "can't start with a bare wildcard token.")
    p.add_argument("--jetstream-async", action="store_true",
                    help="With --jetstream, publish via nats_publish_binary_stream_async "
                         "(pgnats >= 1.1.1) instead of the blocking nats_publish_binary_stream - "
                         "pipelines publishes without waiting for each one's individual ack, then "
                         "verifies all of them at once via a single nats_publish_stream_flush() "
                         "call per connection at the end (included in the reported publish time, "
                         "since that flush is what actually proves durability - an unflushed async "
                         "publish is not confirmed). Requires --jetstream.")
    p.add_argument("--js-stream-prefix", default=None,
                    help="Base name for the JetStream stream(s) this creates, one per --format "
                         "(<PREFIX>_<FORMAT>, e.g. 'TRADES_MSGPACK'). Default: --subject-prefix, "
                         "uppercased with non-alphanumeric runs collapsed to '_'. Only meaningful "
                         "with --jetstream.")
    p.add_argument("--js-create-timeout-secs", type=int, default=15,
                    help="Max seconds to wait for the one-time JetStream stream create/update "
                         "call per format (default: 15). Only meaningful with --jetstream.")
    p.add_argument("--dsn", default="",
                    help="libpq connection string/URI. Default: read standard PG* env vars, same as psql.")
    p.add_argument("--progress-every", type=int, default=10000,
                    help="Print a running count every N published rows, 0 to disable (default: "
                         "10000). Only applies with --verify: without it, publishing is a "
                         "single statement with no row-by-row visibility into progress.")
    p.add_argument("--verify", action="store_true",
                    help="After publishing, spin up a nats_tool consumer, cross-check its "
                         "decoded output against pg_zerialize's own decode of the same rows, "
                         "and time how long full delivery took.")
    p.add_argument("--nats-tool", default=os.path.expanduser("~/nats_asio/build/bin/nats_tool"),
                    help="Path to nats_tool (used only with --verify).")
    p.add_argument("--nats-topic", default=None,
                    help="Override the --verify consumer's subscribe topic (only meaningful "
                         "with a single --format). Default is derived from --subject-prefix/"
                         "--subject-columns/--subject-format-suffix per format.")
    p.add_argument("--timeout-secs", type=int, default=60,
                    help="Max seconds to wait for --verify delivery to complete/the consumer "
                         "to finish, per format (default: 60).")
    p.add_argument("--connect-wait-secs", type=int, default=15,
                    help="Max seconds to wait for the --verify consumer to confirm it "
                         "subscribed before publishing starts, per format (default: 15).")
    p.add_argument("--keep-dump", action="store_true",
                    help="Don't delete each --verify consumer's dump file on exit; print its path.")
    p.add_argument("--metrics-json", default=None,
                    help="Write the collected per-format metrics as JSON to this path.")
    return p.parse_args()


def parse_formats(raw):
    tokens = [t.strip().lower() for t in raw.split(",") if t.strip()]
    if not tokens:
        sys.exit("error: --format must name at least one format")
    if any(t == "all" for t in tokens):
        return list(FORMATS)
    seen = set()
    formats = []
    for t in tokens:
        if t not in FORMATS:
            sys.exit(f"error: --format '{t}' is not one of: {', '.join(FORMATS)} (or 'all')")
        if t not in seen:
            seen.add(t)
            formats.append(t)
    return formats


def validate_sql(raw_sql):
    stripped = raw_sql.strip().rstrip(";").strip()
    if not stripped:
        sys.exit("error: --sql is empty")
    head = stripped[:32].lstrip().upper()
    if not (head.startswith("SELECT") or head.startswith("WITH")):
        sys.exit("error: --sql must be a SELECT (or WITH ... SELECT) statement, "
                 f"got: {stripped[:40]!r}...")
    return stripped


def parse_subject_columns(raw):
    cols = [c.strip() for c in raw.split(",")]
    cols = [c for c in cols if c]
    if not cols:
        sys.exit("error: --subject-columns must name at least one column")
    return cols


def build_subject_expr(subject_columns, prefix, fmt, format_suffix, on_bad_value, composite_column=None):
    """Builds the per-row subject expression.

    `composite_column`, when given, addresses each subject column as a
    field of that composite column (e.g. "(_e2e_row).\"Exchange\"")
    instead of a bare top-level column reference - used by the --workers
    parallel-publish path, whose per-worker query only has the whole
    original row available as a single composite column, not as
    individually-projected columns (see materialize_partitioned()).

    Safety, one of two modes (--on-bad-subject-value):

    - "normalize" (default): runs of whitespace/'.'/wildcard characters in
      a column value are collapsed to a single '_' (regexp_replace with
      the 'g' flag) before being used as a subject token. Lossy for the
      subject only - the published payload is always the row's real,
      untouched data - but means real-world data (e.g. NYSE symbols like
      "AAM WS" with an embedded space, or class-of-share tickers like
      "BRK.A") doesn't abort the whole run. Rare, accepted tradeoff: two
      distinct values that normalize to the same token (e.g. "AAM WS" and
      "AAM_WS", if both existed) become indistinguishable *by subject* -
      their payloads on NATS remain correct and distinct either way.
    - "reject": each value is checked in-line against
      BAD_SUBJECT_TOKEN_PATTERN and, on a match, deliberately casts an
      error-describing string to integer - not a real conversion, just the
      simplest way to make Postgres raise a real, readable ERROR (aborting
      the query at that row) without a helper function or a separate
      validation pass. See the module docstring for what that means for
      rows the server already streamed past by the time it hits a bad one.
    """
    parts = []
    for col in subject_columns:
        if composite_column:
            ident = sql.SQL("({}).{}").format(sql.Identifier(composite_column), sql.Identifier(col))
        else:
            ident = sql.Identifier(col)
        if on_bad_value == "normalize":
            parts.append(
                sql.SQL(
                    "CASE WHEN {ident} IS NULL THEN '_NULL_' "
                    "ELSE regexp_replace({ident}::text, {pattern}, '_', 'g') END"
                ).format(ident=ident, pattern=sql.Literal(BAD_SUBJECT_TOKEN_PATTERN + "+"))
            )
        else:
            parts.append(
                sql.SQL(
                    "CASE WHEN {ident} IS NULL THEN '_NULL_' "
                    "WHEN {ident}::text ~ {pattern} "
                    "THEN ((('bad subject value for column ' || {name} || ': ' || {ident}::text))::integer)::text "
                    "ELSE {ident}::text END"
                ).format(
                    ident=ident,
                    pattern=sql.Literal(BAD_SUBJECT_TOKEN_PATTERN),
                    name=sql.Literal(col),
                )
            )
    if format_suffix:
        parts.append(sql.Literal(fmt))
    expr = sql.SQL(" || '.' || ").join(parts)
    if prefix:
        expr = sql.SQL("{} || '.' || ").format(sql.Literal(prefix)) + expr
    return expr


def default_topic(subject_columns, prefix, fmt, format_suffix):
    tokens = ["*" for _ in subject_columns]
    if format_suffix:
        tokens.append(fmt)
    topic = ".".join(tokens)
    return f"{prefix}.{topic}" if prefix else topic


_NON_ALNUM_RUN_RE = re.compile(r"[^A-Za-z0-9]+")


def js_stream_name(stream_prefix, subject_prefix, fmt):
    """One JetStream stream name per --format per run, e.g.
    'TRADES_MSGPACK_A1B2C3D4' for stream_prefix=None/subject_prefix=
    'trades'/fmt='msgpack'. Stream names can't contain '.' (NATS reserves
    it as JetStream's own subject separator, same reasoning as
    BAD_SUBJECT_TOKEN_PATTERN above), so this collapses any run of
    non-alphanumeric characters to a single '_' rather than passing
    --subject-prefix through unchanged.

    The uuid suffix matters, not just cosmetic uniqueness: JetStream
    persists messages, and a fresh consumer's default DeliverPolicy
    replays the *entire* stream from the beginning (js_grub has no
    delivery-policy flag to ask for only-new-messages) - confirmed
    directly, not assumed: reusing a deterministic stream name across two
    --verify runs made the second run's consumer receive both runs' rows,
    reported as spurious "extra" mismatches even though nothing was
    actually wrong. run_one_format()/run_one_format_parallel() also
    delete the stream in their `finally` block once done, but the suffix
    is real insurance against a stream surviving an interrupted run
    (SIGKILL, crash) and silently polluting the next one.
    """
    base = stream_prefix if stream_prefix else subject_prefix
    unique = f"{base}_{fmt}_{uuid.uuid4().hex[:8]}"
    return _NON_ALNUM_RUN_RE.sub("_", unique).upper().strip("_")


def _js_api_request(nats_tool, subject, payload_obj, timeout_secs):
    """One request/reply round trip against a `$JS.API.*` subject via
    `nats_tool req`, parsing the reply JSON out of its stdout. `nats_tool
    req` prints each reply as one line shaped "[<reply-subject>] <json>"
    (confirmed directly: "[_INBOX.Uj0sRgQ3100] {...}"), interleaved with
    its own "[2026-... ] [console] [info] ..." log lines - rather than
    assume the exact reply-subject prefix is always "_INBOX" (an
    implementation detail of nats_tool's own inbox naming that could
    change), this instead skips lines that look like nats_tool's own
    timestamped log lines and tries to JSON-parse the "<...>] " remainder
    of every other line, taking the first one that parses. Raises
    RuntimeError with a diagnostic message on timeout, no reply, or no
    parseable line - callers treat that as a real failure (see
    ensure_js_stream()), not a silently-empty result.
    """
    try:
        proc = subprocess.run(
            [nats_tool, "req", "--topic", subject, "--data", json.dumps(payload_obj)],
            capture_output=True, text=True, timeout=timeout_secs,
        )
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"nats_tool req {subject!r} timed out after {timeout_secs}s")
    out = proc.stdout or ""
    for line in out.splitlines():
        if re.match(r"^\[\d{4}-\d{2}-\d{2}", line):
            continue
        _, bracket, body = line.partition("] ")
        if not bracket:
            continue
        try:
            return json.loads(body)
        except json.JSONDecodeError:
            continue
    raise RuntimeError(f"no parseable reply received for {subject!r} within {timeout_secs}s "
                        f"(nats_tool output: {out.strip()[:300]!r})")


def ensure_js_stream(nats_tool, stream_name, subject_pattern, timeout_secs):
    """One-time JetStream stream create/update, via direct `$JS.API.STREAM.*`
    admin requests (STREAM.INFO, then CREATE or UPDATE) - the exact same
    protocol nats_tool's own `pub --js --create_stream` uses internally
    (js_stream_utils.hpp::ensure_stream_for_subject), reimplemented here
    rather than shelled out to, specifically to avoid that path's side
    effect: `pub --create_stream` also publishes its one message to the
    stream's own data subject as an ordinary side effect of being pub
    mode, which - confirmed directly, not a theoretical concern - a
    --verify consumer subscribing to that same wildcarded subject pattern
    then legitimately receives and decodes (garbage, since it's not a
    real <fmt>-encoded payload), reported as one spurious "extra"
    mismatch. A pure admin request against $JS.API.STREAM.* never touches
    the data subject at all, so there's nothing for a consumer to see.

    `subject_pattern` is a wildcarded subject *pattern* (e.g.
    'trades.*.msgpack', the same shape default_topic() already builds),
    not one row's literal subject - see the module docstring for why a
    bare leading wildcard token is rejected by JetStream itself.

    Returns (ok: bool, message: str) - the caller decides what to do with
    a failure rather than this raising past its own boundary, matching
    this tool's existing "return an error, don't raise" convention for
    expected-failure-mode operations.
    """
    try:
        info = _js_api_request(nats_tool, f"$JS.API.STREAM.INFO.{stream_name}", {}, timeout_secs)
    except RuntimeError as e:
        return False, str(e)

    exists = "config" in info and "error" not in info
    if exists:
        subjects = info["config"].get("subjects", [])
        if subject_pattern in subjects or f"{subject_pattern}.>" in subjects:
            return True, f"stream '{stream_name}' already covers '{subject_pattern}'"
        config = dict(info["config"])
        config["subjects"] = subjects + [subject_pattern]
        create_subject = f"$JS.API.STREAM.UPDATE.{stream_name}"
        verb = "update"
    else:
        config = {
            "name": stream_name, "subjects": [subject_pattern], "retention": "limits",
            "storage": "file", "max_msgs": -1, "max_bytes": -1, "max_age": 0,
            "max_msg_size": -1, "discard": "old", "num_replicas": 1,
        }
        create_subject = f"$JS.API.STREAM.CREATE.{stream_name}"
        verb = "create"

    try:
        response = _js_api_request(nats_tool, create_subject, config, timeout_secs)
    except RuntimeError as e:
        return False, str(e)

    if "error" in response:
        err = response["error"]
        return False, f"failed to {verb} stream '{stream_name}': {err.get('description', err)}"
    return True, f"stream '{stream_name}' {verb}d for '{subject_pattern}'"


def delete_js_stream(nats_tool, stream_name, timeout_secs):
    """Best-effort cleanup counterpart to ensure_js_stream() - called from
    run_one_format()'s/run_one_format_parallel()'s `finally` block once a
    --jetstream run is done, the same way --workers unconditionally drops
    its own throwaway materialized table. Never raises: a failed delete
    (server unreachable, stream already gone) just leaves the stream
    behind for manual cleanup rather than masking whatever real error is
    already propagating out of the `finally` block's caller.
    """
    try:
        response = _js_api_request(nats_tool, f"$JS.API.STREAM.DELETE.{stream_name}", {}, timeout_secs)
    except RuntimeError as e:
        print(f"  WARNING: failed to delete JetStream stream '{stream_name}': {e}", file=sys.stderr)
        return
    if "error" in response:
        print(f"  WARNING: failed to delete JetStream stream '{stream_name}': "
              f"{response['error'].get('description', response['error'])}", file=sys.stderr)


# JSON's number type doesn't distinguish int from float, but pg_zerialize's
# own <fmt>_to_jsonb() and zerialize's translate<JSON> (what nats_tool's
# --json decode uses) don't always agree on which one to render a
# whole-number double as - e.g. a `double precision` column holding exactly
# 36 comes back as the bare integer "36" from <fmt>_to_jsonb() but as "36.0"
# from nats_tool. Both correctly hold the same IEEE-754 value; only the
# JSON text differs. Comparing canonical strings without normalizing this
# first reports a false mismatch for every whole-number double column -
# confirmed directly against real NYSE trade data (Trade Price). 2**53 is
# the largest magnitude a float can represent every integer up to exactly,
# so this only folds int into float where doing so can't itself lose
# precision and manufacture a *false* match.
_MAX_EXACT_FLOAT_INT = 2**53


def _normalize_numbers(obj):
    if isinstance(obj, dict):
        return {k: _normalize_numbers(v) for k, v in obj.items()}
    if isinstance(obj, list):
        return [_normalize_numbers(v) for v in obj]
    if isinstance(obj, int) and not isinstance(obj, bool) and abs(obj) <= _MAX_EXACT_FLOAT_INT:
        return float(obj)
    return obj


def canonical(obj):
    return json.dumps(_normalize_numbers(obj), sort_keys=True, ensure_ascii=False)


def canonical_dumped_line(line, jetstream):
    """js_grub's --dump line shape wraps the decoded value in JetStream
    delivery metadata - {"subject":...,"stream":...,"seq":...,"payload":
    <decoded value>} (message_output.hpp's json_prefix_fields/
    json_suffix_fields, deliberately different from core grub's bare
    decoded-value-per-line, since a JetStream message genuinely carries
    that extra metadata a core NATS message doesn't) - confirmed directly
    against a real js_grub run, not assumed from source. Unwrap it before
    comparing against the reference list, which only ever holds the
    decoded row/batch value itself.
    """
    obj = json.loads(line)
    if jetstream:
        obj = obj.get("payload")
    return canonical(obj)


def start_consumer(nats_tool, topic, fmt, dump_path, log_file, jetstream=False,
                    js_stream=None, js_consumer=None):
    if jetstream:
        # js_grub has no --max_msgs (js_grubber.hpp's constructor doesn't
        # take one - it never auto-unsubscribes by count, same as grub in
        # practice): shutdown is SIGTERM-only either way, see the
        # consumer.terminate() comment below. --consumer/--durable use the
        # same ephemeral-per-run name - see run_one_format()'s comment on
        # why this doesn't reuse a fixed durable name across runs.
        cmd = [
            nats_tool, "js_grub",
            "--topic", topic,
            "--stream", js_stream,
            "--consumer", js_consumer,
            "--durable", js_consumer,
            "--auto_ack",
            "--format", fmt,
            "--json",
            "--stats_interval", "1",
            "--dump", dump_path,
        ]
    else:
        cmd = [
            nats_tool, "grub",
            "--topic", topic,
            "--format", fmt,
            "--json",
            "--stats_interval", "1",
            # grub mode never self-exits on message count anyway (only auto-
            # unsubscribes - see the shutdown comment below), and an exact
            # count isn't known ahead of time in this streaming design, so this
            # is just a large placeholder - BUT it has to be present and > 0:
            # mode_runners.hpp's on_connected only logs "subscribed to ..." at
            # all (what wait_for_subscribed() polls for) when max_msgs > 0.
            "--max_msgs", str(2**31 - 1),
            "--dump", dump_path,
        ]
    return subprocess.Popen(cmd, stdout=log_file, stderr=subprocess.STDOUT)


def wait_for_subscribed(log_path, timeout_secs, jetstream=False):
    # js_grub logs "JetStream subscription active: ..." on ready, never
    # "subscribed to ..." (that's core grub's own ready line) - confirmed
    # directly against a running js_grub process, not assumed from source.
    marker = "JetStream subscription active" if jetstream else "subscribed to"
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        try:
            with open(log_path) as f:
                if marker in f.read():
                    return True
        except FileNotFoundError:
            pass
        time.sleep(0.2)
    return False


def wait_for_received_count(log_path, expected, timeout_secs):
    """Polls the consumer's log for cumulative "Stats: N events/sec" lines
    (summed across intervals - each line is a per-interval delta, not a
    running total) until `expected` messages have been observed or
    `timeout_secs` elapses. Returns (received_so_far, elapsed_secs).

    This is what makes the --verify timing a real measurement instead of a
    fixed sleep: without it, a small dataset would always report roughly
    "N rows / whatever the fixed wait was", dominated by that wait rather
    than actual delivery time.
    """
    start = time.monotonic()
    deadline = start + timeout_secs
    seen_lines = 0
    total = 0
    while total < expected and time.monotonic() < deadline:
        try:
            with open(log_path) as f:
                lines = f.readlines()
        except FileNotFoundError:
            lines = []
        for line in lines[seen_lines:]:
            m = STATS_LINE_RE.search(line)
            if m:
                total += int(m.group(1))
        seen_lines = len(lines)
        if total >= expected:
            break
        time.sleep(0.15)
    return total, time.monotonic() - start


def build_publish_query(user_sql, limit, fmt, subject_expr, verify, publish_fn="nats_publish_binary"):
    # payload (row_to_<fmt>) is computed exactly once per row here and
    # reused below for the jsonb reference (--verify only), the payload
    # size, and the actual publish call, rather than invoking the encoder
    # more than once.
    limit_clause = sql.SQL(" LIMIT {}").format(sql.Literal(limit)) if limit else sql.SQL("")
    src = sql.SQL("SELECT *, {}(src) AS _e2e_payload FROM ({}) AS src{}").format(
        sql.Identifier(f"row_to_{fmt}"), sql.SQL(user_sql), limit_clause
    )
    cols = []
    if verify:
        cols.append(sql.SQL("{}(t._e2e_payload) AS _e2e_ref").format(sql.Identifier(f"{fmt}_to_jsonb")))
    cols.append(sql.SQL("octet_length(t._e2e_payload) AS _e2e_bytes"))
    cols.append(sql.SQL("{}({}, t._e2e_payload) AS _e2e_pub").format(sql.Identifier(publish_fn), subject_expr))
    select_list = sql.SQL(", ").join(cols)
    return sql.SQL("SELECT {} FROM ({}) AS t").format(select_list, src)


def build_count_query(publish_query):
    # No row data is needed back for the plain-publish (no --verify) path -
    # just how many were published and the payload-size distribution - so
    # that path doesn't stream row-by-row at all: one statement, one round
    # trip, Postgres does the counting and the aggregation.
    return sql.SQL(
        "SELECT count(*), sum(_e2e_bytes), avg(_e2e_bytes), min(_e2e_bytes), max(_e2e_bytes) "
        "FROM ({}) AS pub"
    ).format(publish_query)


def introspect_columns(conn, user_sql):
    # --batch-size needs the full column list up front to build a
    # jsonb_build_object(col1, jsonb_agg(col1), col2, jsonb_agg(col2), ...)
    # expression - LIMIT 0 evaluates no rows, just gets column names back
    # via cursor.description. --limit isn't relevant here (and can't be
    # combined with a second LIMIT 0 in one query) - this only needs
    # column names, not a correctly-capped row count.
    query = sql.SQL("SELECT * FROM ({}) AS t0 LIMIT 0").format(sql.SQL(user_sql))
    with conn.cursor() as cur:
        cur.execute(query)
        return [d.name for d in cur.description]


def build_batched_publish_query(user_sql, limit, fmt, subject_columns, all_columns, subject_expr, batch_size, verify,
                                 publish_fn="nats_publish_binary"):
    """Groups up to `batch_size` rows *within each subject* (partitioned by
    subject_columns, so a batch never spans rows that would get different
    subjects) into one columnar document:
    {"col1": [v, v, ...], "col2": [v, v, ...], ...} instead of a row object -
    see build_subject_expr()'s and the module docstring's notes on why, and
    the numbers behind it.

    Column alignment matters here: jsonb_agg(col1 ORDER BY _e2e_seq) and
    jsonb_agg(col2 ORDER BY _e2e_seq) are two independent aggregate calls in
    the same GROUP BY, and Postgres does not otherwise guarantee they see
    rows in the same order - without an explicit, *identical* ORDER BY on
    every column's aggregate, col1[i] and col2[i] could silently end up
    belonging to two different source rows. _e2e_seq (a stable per-subject
    row_number()) is that shared order key.
    """
    # LIMIT must apply strictly before the window function below, not after
    # it (window functions are computed before LIMIT in SQL's logical
    # processing order) - an outer "... FROM (<user_sql>) AS src LIMIT n"
    # would instead run row_number() OVER the *entire*, unlimited --sql
    # result first and only take the first n of that, which for a large
    # source table means a full sort of every row before LIMIT ever gets a
    # chance to matter. Confirmed directly: this was a real, catastrophic
    # bug during testing (row_number() OVER a 115M-row table instead of a
    # 20,000-row --limit), not just a theoretical concern - fixed by
    # nesting the LIMIT one level deeper than build_publish_query's
    # (unbatched) same-looking pattern needs, since that path has no window
    # function forcing full materialization to begin with.
    limited = sql.SQL("SELECT * FROM ({}) AS src0{}").format(
        sql.SQL(user_sql), sql.SQL(" LIMIT {}").format(sql.Literal(limit)) if limit else sql.SQL("")
    )
    subject_col_list = sql.SQL(", ").join(sql.Identifier(c) for c in subject_columns)

    numbered = sql.SQL(
        "SELECT *, row_number() OVER (PARTITION BY {}) AS _e2e_seq FROM ({}) AS src"
    ).format(subject_col_list, limited)

    batched = sql.SQL(
        "SELECT *, ((_e2e_seq - 1) / {}) AS _e2e_batch_id FROM ({}) AS numbered"
    ).format(sql.Literal(batch_size), numbered)

    agg_pairs = [
        sql.SQL("{}, jsonb_agg({} ORDER BY _e2e_seq)").format(sql.Literal(col), sql.Identifier(col))
        for col in all_columns
    ]
    columnar_expr = sql.SQL("jsonb_build_object({})").format(sql.SQL(", ").join(agg_pairs))

    grouped = sql.SQL(
        "SELECT {subj}, count(*) AS _e2e_batch_rows, {from_jsonb}({columnar}) AS _e2e_payload "
        "FROM ({batched}) AS b GROUP BY {subj}, _e2e_batch_id"
    ).format(
        subj=subject_col_list,
        from_jsonb=sql.Identifier(f"{fmt}_from_jsonb"),
        columnar=columnar_expr,
        batched=batched,
    )

    cols = []
    if verify:
        cols.append(sql.SQL("{}(g._e2e_payload) AS _e2e_ref").format(sql.Identifier(f"{fmt}_to_jsonb")))
    cols.append(sql.SQL("octet_length(g._e2e_payload) AS _e2e_bytes"))
    cols.append(sql.SQL("g._e2e_batch_rows"))
    cols.append(sql.SQL("{}({}, g._e2e_payload) AS _e2e_pub").format(sql.Identifier(publish_fn), subject_expr))
    select_list = sql.SQL(", ").join(cols)
    return sql.SQL("SELECT {} FROM ({}) AS g").format(select_list, grouped)


def _columnar_agg_call(fmt, columns, ref, order_by=None):
    """pg_zerialize >= 1.13's <fmt>_columnar_agg(names text[], VARIADIC "any"):
    the same document as rows_to_<fmt>_columnar(array_agg(row)), built from
    the column values without forming a row value and an array per row.
    `ref` qualifies the columns (a FROM-item alias)."""
    return sql.SQL("{fn}(ARRAY[{names}]::text[], {vals}{order})").format(
        fn=sql.Identifier(f"{fmt}_columnar_agg"),
        names=sql.SQL(", ").join(sql.Literal(c) for c in columns),
        vals=sql.SQL(", ").join(sql.SQL("{}.{}").format(sql.Identifier(ref), sql.Identifier(c)) for c in columns),
        order=sql.SQL(" ORDER BY {}").format(order_by) if order_by is not None else sql.SQL(""),
    )


def build_native_columnar_publish_query(user_sql, limit, fmt, subject_columns, subject_expr, batch_size, verify,
                                         publish_fn="nats_publish_binary", columns=None):
    """Same grouping/partitioning as build_batched_publish_query() (batches
    within each subject, never spanning rows that'd get different
    subjects), but builds the batch document via pg_zerialize's native
    rows_to_<fmt>_columnar(anyarray) instead of jsonb_build_object()+
    jsonb_agg()+<fmt>_from_jsonb() - no jsonb intermediate, no per-column
    aggregate calls, and (unlike the jsonb path) no need to know the
    column list up front, since it aggregates whole rows, not per-column
    jsonb_agg()s.

    Column alignment falls out for free here: array_agg(_e2e_row ORDER BY
    _e2e_seq) is a single aggregate over the whole row, not N independent
    per-column aggregates, so there's no possibility of two columns
    disagreeing on row order the way jsonb_agg(col1)/jsonb_agg(col2) could
    without matching explicit ORDER BYs. The same holds for
    <fmt>_columnar_agg(names, c1, c2, ... ORDER BY _e2e_seq), used instead
    when `columns` (--sql's column names) is given, on pg_zerialize >= 1.13.

    `src` (the FROM-item alias) is referenced bare in the SELECT list to
    get each row's whole-row composite value - valid whether the
    underlying FROM-item is a real table or an arbitrary derived subquery,
    exactly like `SELECT t FROM some_table t` yields t's whole-row value.
    """
    limited = sql.SQL("SELECT * FROM ({}) AS src0{}").format(
        sql.SQL(user_sql), sql.SQL(" LIMIT {}").format(sql.Literal(limit)) if limit else sql.SQL("")
    )
    subject_col_list = sql.SQL(", ").join(sql.Identifier(c) for c in subject_columns)

    use_agg = columns is not None and fmt != "arrow"
    numbered = sql.SQL(
        "SELECT *{row}, row_number() OVER (PARTITION BY {}) AS _e2e_seq FROM ({}) AS src"
    ).format(subject_col_list, limited, row=sql.SQL("") if use_agg else sql.SQL(", src AS _e2e_row"))

    batched = sql.SQL(
        "SELECT *, ((_e2e_seq - 1) / {}) AS _e2e_batch_id FROM ({}) AS numbered"
    ).format(sql.Literal(batch_size), numbered)

    # pg_arrow's rows_to_arrow(anyarray) is a single, format-name-less function (unlike
    # pg_zerialize's per-format rows_to_<fmt>_columnar) - Arrow has no per-format variants, it's
    # a completely separate extension that just happens to fit this same "aggregate whole rows,
    # get bytea back" shape. arrow_to_jsonb (also pg_arrow's own) fits the {fmt}_to_jsonb verify
    # convention exactly, so --verify works unchanged for fmt="arrow" too.
    rows_to_fmt_columnar_name = "rows_to_arrow" if fmt == "arrow" else f"rows_to_{fmt}_columnar"
    to_jsonb_name = "arrow_to_jsonb" if fmt == "arrow" else f"{fmt}_to_jsonb"

    if use_agg:
        payload = _columnar_agg_call(fmt, columns, "b", order_by=sql.SQL("_e2e_seq"))
    else:
        payload = sql.SQL("{}(array_agg(_e2e_row ORDER BY _e2e_seq))").format(
            sql.Identifier(rows_to_fmt_columnar_name))
    grouped = sql.SQL(
        "SELECT {subj}, count(*) AS _e2e_batch_rows, {payload} AS _e2e_payload "
        "FROM ({batched}) AS b GROUP BY {subj}, _e2e_batch_id"
    ).format(
        subj=subject_col_list,
        payload=payload,
        batched=batched,
    )

    cols = []
    if verify:
        cols.append(sql.SQL("{}(g._e2e_payload) AS _e2e_ref").format(sql.Identifier(to_jsonb_name)))
    cols.append(sql.SQL("octet_length(g._e2e_payload) AS _e2e_bytes"))
    cols.append(sql.SQL("g._e2e_batch_rows"))
    cols.append(sql.SQL("{}({}, g._e2e_payload) AS _e2e_pub").format(sql.Identifier(publish_fn), subject_expr))
    select_list = sql.SQL(", ").join(cols)
    return sql.SQL("SELECT {} FROM ({}) AS g").format(select_list, grouped)


class PagePlan:
    """How --batch-grouping pages cuts batches: `widths` maps a subject (tuple of
    its columns' text values) to its batch width in pages, `default_width` is
    used for subjects not listed (rare or unsampled ones) and equals
    `chunk_pages`, the statement size. Every width divides chunk_pages."""

    def __init__(self, widths, default_width, chunk_pages):
        self.widths = widths
        self.default_width = default_width
        self.chunk_pages = chunk_pages

    def describe(self):
        listed = ", ".join(
            f"{'/'.join('NULL' if v is None else v for v in k)}={w}"
            for k, w in sorted(self.widths.items(), key=lambda kv: kv[1])[:6]
        )
        more = f", ... ({len(self.widths)} listed)" if len(self.widths) > 6 else ""
        return (f"chunks of {self.chunk_pages} page(s); batch width in pages per subject: {listed}{more}; "
                f"other subjects: {self.default_width}")


def build_native_page_batched_publish_query(table_name, page_lo, page_hi, fmt, subject_columns,
                                            subject_expr, plan, verify,
                                            publish_fn="nats_publish_binary", columns=None,
                                            use_tid_block=False):
    """--batch-grouping pages: like build_native_columnar_publish_query(), but a
    batch is one subject's rows within a range of physical pages (that subject's
    width in `plan`) instead of exactly --batch-size rows, so no row_number()
    window - and no sort of every row - is needed; it is one hash aggregate over
    the chunk's ctid range.

    Rows reach rows_to_<fmt>_columnar() as `LATERAL (SELECT t.*) src`, an
    anonymous record with the table's column names. Encoding is equally fast
    for the table's own row type (array_agg(t)), but with that form the
    planner sometimes picks a sort + GroupAggregate over the hash aggregate
    (measured: 6.1 s vs 4.2 s for 10M rows at work_mem 4MB); the anonymous
    record kept the hash plan in every case tried.

    With `columns` (the table's column names, pg_zerialize >= 1.13) the batch
    is built by <fmt>_columnar_agg(names, t.c1, t.c2, ...) straight from the
    table's columns instead, with no per-row record or array. With
    `use_tid_block` (pg_zerialize >= 1.14) a row's page is tid_block(ctid)
    rather than (ctid::text::point)[0], which prints the tid and parses it.
    """
    use_agg = columns is not None and fmt != "arrow"
    ref = sql.Identifier("t" if use_agg else "src")
    subject_cols = sql.SQL(", ").join(
        sql.SQL("{r}.{c} AS {c}").format(r=ref, c=sql.Identifier(c)) for c in subject_columns
    )
    group_cols = sql.SQL(", ").join(sql.SQL("{}.{}").format(ref, sql.Identifier(c)) for c in subject_columns)
    rows_to_fmt_columnar_name = "rows_to_arrow" if fmt == "arrow" else f"rows_to_{fmt}_columnar"
    to_jsonb_name = "arrow_to_jsonb" if fmt == "arrow" else f"{fmt}_to_jsonb"

    width_expr = sql.Literal(plan.default_width)
    width_join = sql.SQL("")
    ordered = sorted(plan.widths.items(), key=lambda kv: kv[1])
    if ordered and len(ordered) <= PAGE_CASE_MAX_SUBJECTS:
        # Per-subject width as a CASE, busiest subjects (narrowest widths) first
        # so most rows match early; measured faster than joining a VALUES list
        # for the NYSE exchange mix (26.1M vs 20.2-24.3M rows/s, 60M rows, 24
        # workers). NULL subjects never match and use the default width.
        whens = sql.SQL(" ").join(
            sql.SQL("WHEN {cond} THEN {w}").format(
                cond=sql.SQL(" AND ").join(
                    sql.SQL("{r}.{c}::text = {v}").format(r=ref, c=sql.Identifier(c), v=sql.Literal(v))
                    for c, v in zip(subject_columns, key)
                ),
                w=sql.Literal(w),
            )
            for key, w in ordered
        )
        width_expr = sql.SQL("(CASE {} ELSE {} END)").format(whens, sql.Literal(plan.default_width))
    elif ordered:
        # Many subjects: a CASE would test them one by one for every row, so
        # hash-join a VALUES list instead (constant cost per row). NULL
        # subjects never match and use the default width.
        key_names = [sql.Identifier(f"_k{i}") for i in range(len(subject_columns))]
        values = sql.SQL(", ").join(
            sql.SQL("({})").format(sql.SQL(", ").join([sql.Literal(v) for v in key] + [sql.Literal(w)]))
            for key, w in ordered
        )
        on = sql.SQL(" AND ").join(
            sql.SQL("m.{k} = {r}.{c}::text").format(k=k, r=ref, c=sql.Identifier(c))
            for k, c in zip(key_names, subject_columns)
        )
        width_join = sql.SQL(" LEFT JOIN (VALUES {values}) AS m({keys}, _w) ON {on}").format(
            values=values, keys=sql.SQL(", ").join(key_names), on=on
        )
        width_expr = sql.SQL("coalesce(m._w, {})").format(sql.Literal(plan.default_width))

    if use_agg:
        payload = _columnar_agg_call(fmt, columns, "t")
        lateral = sql.SQL("")
    else:
        payload = sql.SQL("{}(array_agg(src))").format(sql.Identifier(rows_to_fmt_columnar_name))
        lateral = sql.SQL(" CROSS JOIN LATERAL (SELECT t.*) src")
    # Both forms give the same batch: pages are >= 0, so integer division
    # floors like floor() does on the float form.
    page_batch = (sql.SQL("tid_block(t.ctid) / {}") if use_tid_block
                  else sql.SQL("floor((t.ctid::text::point)[0] / {})"))
    grouped = sql.SQL(
        "SELECT {subj}, count(*) AS _e2e_batch_rows, {payload} AS _e2e_payload "
        "FROM {table} t{lateral}{width_join} WHERE {filter} "
        "GROUP BY {group_cols}, {page_batch}"
    ).format(
        subj=subject_cols,
        payload=payload,
        lateral=lateral,
        table=sql.Identifier(table_name),
        width_join=width_join,
        filter=_ctid_filter(page_lo, page_hi),
        group_cols=group_cols,
        page_batch=page_batch.format(width_expr),
    )

    cols = []
    if verify:
        cols.append(sql.SQL("{}(g._e2e_payload) AS _e2e_ref").format(sql.Identifier(to_jsonb_name)))
    cols.append(sql.SQL("octet_length(g._e2e_payload) AS _e2e_bytes"))
    cols.append(sql.SQL("g._e2e_batch_rows"))
    cols.append(sql.SQL("{}({}, g._e2e_payload) AS _e2e_pub").format(sql.Identifier(publish_fn), subject_expr))
    select_list = sql.SQL(", ").join(cols)
    return sql.SQL("SELECT {} FROM ({}) AS g").format(select_list, grouped)


# Target statement size for --batch-grouping pages, in pages. One statement over
# a whole worker range has to hold every row of it in its hash aggregate until
# the scan ends; with many workers those working sets contend for the shared CPU
# cache and memory bandwidth. Measured on 60M rows (24-thread Ryzen 9 7900X),
# whole range vs ~400-page chunks: 12.9M -> 19.0M rows/s at 12 workers, 16.9M ->
# 28.2M at 24; 200-page chunks were slower again (per-statement overhead).
PAGE_CHUNK_TARGET_PAGES = 400

# Up to this many subjects with their own width, look widths up with a CASE;
# beyond it, with a hash-joined VALUES list (see the page batching builder).
PAGE_CASE_MAX_SUBJECTS = 32


def plan_page_batches(conn, table_name, subject_columns, batch_size, total_rows):
    """PagePlan for --batch-grouping pages, from a 1% page sample.

    The busiest subject gets `base` = batch_size / (rows per page x its share)
    pages per batch. The chunk is base x M pages, M the number from
    _CHUNK_MULTIPLES (all with many divisors) that brings the chunk closest to
    PAGE_CHUNK_TARGET_PAGES. Every other subject gets base x d pages, d the
    largest divisor of M that still fits batch_size rows by its own share, so
    widths divide the chunk (chunk edges never split a batch) and batches hold
    roughly 2/3 to all of batch_size. Subjects whose width would reach the
    chunk size are left out of the list and use it as the default."""
    subject_list = sql.SQL(", ").join(sql.SQL("{}::text").format(sql.Identifier(c)) for c in subject_columns)
    with conn.cursor() as cur:
        cur.execute(
            sql.SQL(
                "SELECT {s}, count(*) FROM {t} TABLESAMPLE SYSTEM (1) REPEATABLE (42) GROUP BY {s}"
            ).format(t=sql.Identifier(table_name), s=subject_list)
        )
        sample = [(tuple(r[:-1]), int(r[-1])) for r in cur.fetchall()]
        cur.execute(
            sql.SQL("SELECT pg_relation_size({tl}) / current_setting('block_size')::bigint").format(
                tl=sql.Literal(table_name)
            )
        )
        total_pages = int(cur.fetchone()[0] or 0)
    sampled_rows = sum(n for _, n in sample)
    if not total_rows or not total_pages or not sampled_rows:
        return PagePlan({}, PAGE_CHUNK_TARGET_PAGES, PAGE_CHUNK_TARGET_PAGES)
    rows_per_page = int(total_rows) / total_pages

    def ideal_width(n):
        return batch_size / (rows_per_page * n / sampled_rows)

    base = max(1, int(ideal_width(max(n for _, n in sample))))
    multiple = min(_CHUNK_MULTIPLES, key=lambda m: abs(math.log(base * m / PAGE_CHUNK_TARGET_PAGES)))
    chunk_pages = base * multiple
    divisors = [d for d in range(1, multiple + 1) if multiple % d == 0]
    widths = {}
    for key, n in sample:
        if any(v is None for v in key):
            continue
        d = max(d for d in divisors if d == 1 or base * d <= ideal_width(n))
        if d < multiple:
            widths[key] = base * d
    return PagePlan(widths, chunk_pages, chunk_pages)


# Chunk sizes, in multiples of the busiest subject's batch width: numbers with
# many divisors, so each subject's width can sit close to its ideal.
_CHUNK_MULTIPLES = (1, 2, 4, 6, 8, 10, 12, 16, 20, 24, 30, 36, 48, 60, 120, 180, 240, 360, 720)


def page_chunk_bounds(lo, hi, chunk_pages, total_pages):
    """Splits one worker's page range [lo, hi) (hi None = open-ended, i.e. up
    to the table's end, `total_pages`) into chunks cut at multiples of
    `chunk_pages`, so chunk edges fall on batch edges (every width in the plan
    divides chunk_pages) and don't split batches - only a worker's own range
    edges can. The last chunk keeps an open-ended hi when the range does, so
    pages added after total_pages was read are still covered."""
    bounds = []
    start = lo
    while True:
        end = (start // chunk_pages + 1) * chunk_pages
        if hi is not None and end >= hi:
            bounds.append((start, hi))
            return bounds
        if hi is None and end >= total_pages:
            bounds.append((start, None))
            return bounds
        bounds.append((start, end))
        start = end


def build_batched_count_query(publish_query):
    # Same reasoning as build_count_query(), extended with sum(_e2e_batch_rows)
    # since count(*) here counts *batches* (messages), not rows.
    return sql.SQL(
        "SELECT count(*), sum(_e2e_batch_rows), sum(_e2e_bytes), min(_e2e_bytes), max(_e2e_bytes) "
        "FROM ({}) AS pub"
    ).format(publish_query)


def fmt_secs(s):
    return f"{s:.3f}s" if s is not None else "-"


def fmt_rate(rows, secs):
    if not secs or secs <= 0:
        return "-"
    return f"{rows / secs:,.0f}/s"


def fmt_bytes(n):
    if n is None:
        return "-"
    for unit in ("B", "KB", "MB", "GB"):
        if n < 1024:
            return f"{n:,.0f}{unit}"
        n /= 1024
    return f"{n:,.0f}TB"


def materialize_partitioned(conn, user_sql, limit, table_name):
    """Materializes --sql (capped at `limit` rows) into a throwaway UNLOGGED
    table, an exact 1:1 flat copy of --sql's own columns (same names,
    same types) - deliberately *not* wrapped into a single composite
    column: CREATE TABLE AS can't store a column of pseudo-type "record"
    (confirmed directly - "column has pseudo-type record" - since record
    has no fixed on-disk representation outside one query's execution),
    which a bare `src AS whole_row` projection produces whenever src is a
    derived subquery rather than a real table scan.

    Needed at all (rather than partitioning --sql directly) so --workers'
    independently-opened connections can each claim a disjoint, gap-free,
    overlap-free slice of the same row set: --sql has no guaranteed row
    order on its own (the same issue build_native_columnar_publish_query's
    docstring notes for LIMIT), so two separate executions of the same
    unordered query aren't guaranteed to agree on which rows go where.
    Partitioning is done by physical ctid page range afterwards (see
    ctid_page_bounds()) rather than an injected row-id column, so the
    materialized table's columns exactly match --sql's, with nothing to
    strip back out before serializing. UNLOGGED (skips WAL) since this is
    a disposable benchmark artifact, dropped by the caller when the run
    ends.
    """
    limit_clause = sql.SQL(" LIMIT {}").format(sql.Literal(limit)) if limit else sql.SQL("")
    query = sql.SQL(
        "CREATE UNLOGGED TABLE {table} AS SELECT * FROM ({user_sql}) AS s0{limit}"
    ).format(table=sql.Identifier(table_name), user_sql=sql.SQL(user_sql), limit=limit_clause)
    with conn.cursor() as cur:
        cur.execute(query)
        cur.execute(sql.SQL("SELECT count(*) FROM {}").format(sql.Identifier(table_name)))
        return cur.fetchone()[0]


def get_relation_pages(conn, table_name):
    """Standalone page-count lookup (same query ctid_page_bounds() itself uses internally) -
    kept as its own function rather than having ctid_page_bounds() return it too, so
    --target-rate's own chunking (see split_page_range()/run_rate_limited_worker()) doesn't
    need to change that function's existing, already-relied-upon return shape."""
    with conn.cursor() as cur:
        cur.execute(
            sql.SQL("SELECT pg_relation_size({t}) / current_setting('block_size')::bigint").format(
                t=sql.Literal(table_name)
            )
        )
        pages = cur.fetchone()[0] or 0
    return max(pages, 1)


def split_page_range(lo, hi, n):
    """Splits the CONCRETE page range [lo, hi) into n roughly-equal, non-overlapping, gap-free
    sub-ranges - the same arithmetic ctid_page_bounds() uses to split the whole table across
    workers, generalized so --target-rate's own pacing chunks (one worker's own range split
    further, for sleeping between chunks - see run_rate_limited_worker()) can reuse it instead
    of duplicating the rounding logic. Every returned bound is concrete (no open-ended/None
    upper bound, unlike ctid_page_bounds()'s own last-worker convention) - the caller decides
    whether to open-end its own last piece.
    """
    width = hi - lo
    return [(lo + (i * width) // n, lo + ((i + 1) * width) // n) for i in range(n)]


def ctid_page_bounds(conn, table_name, workers):
    """Splits the materialized table's block range into `workers` roughly
    equal, non-overlapping, gap-free page ranges - pg_relation_size() is
    exact immediately after CREATE TABLE AS (no ANALYZE/stats needed,
    unlike relpages). Returns a list of (lo_page, hi_page_or_None) tuples,
    one per worker, in worker-id order; the last worker's upper bound is
    None (open-ended) so it also catches anything at/after the final
    computed boundary.
    """
    with conn.cursor() as cur:
        cur.execute(
            sql.SQL("SELECT pg_relation_size({t}) / current_setting('block_size')::bigint").format(
                t=sql.Literal(table_name)
            )
        )
        pages = cur.fetchone()[0] or 0
    pages = max(pages, 1)
    bounds = []
    for i in range(workers):
        lo = (i * pages) // workers
        hi = ((i + 1) * pages) // workers
        bounds.append((lo, hi if i < workers - 1 else None))
    return bounds


def build_worker_source_sql(conn, table_name, page_lo, page_hi):
    """Renders (to text, via psycopg's own identifier/literal quoting) the
    ctid-bounded slice of the materialized table that one worker owns -
    "SELECT * FROM <table> t WHERE t.ctid >= ... [AND t.ctid < ...]" -
    ready to plug into build_publish_query()/build_batched_publish_query()/
    build_native_columnar_publish_query() as their `user_sql` argument,
    exactly the same shape as the top-level --sql string those already
    accept. Rendering to text once up front (rather than composing
    sql.SQL(user_sql) around a Composed object) keeps the per-worker query
    construction identical to the single-connection path's, so batching
    logic doesn't need a parallel-aware variant.
    """
    composed = sql.SQL("SELECT * FROM {table} t WHERE {filter}").format(
        table=sql.Identifier(table_name), filter=_ctid_filter(page_lo, page_hi)
    )
    return composed.as_string(conn)


def _ctid_filter(page_lo, page_hi):
    """`t.ctid >= (lo,0) [AND t.ctid < (hi,0)]` for one worker's page range."""
    ctid_filter = sql.SQL("t.ctid >= {lo}::text::tid").format(lo=sql.Literal(f"({page_lo},0)"))
    if page_hi is not None:
        ctid_filter = sql.SQL("{lo} AND t.ctid < {hi}::text::tid").format(
            lo=ctid_filter, hi=sql.Literal(f"({page_hi},0)")
        )
    return ctid_filter


# --batch-grouping pages relies on the hash aggregate feeding each batch its
# rows in scan (physical) order. The planner often prefers sort +
# GroupAggregate here instead (it can't estimate the page expression, so it
# expects one group per row), and PostgreSQL's sort is not stable: measured,
# every batch of a 396-page chunk came out with its rows shuffled. That plan
# is also slower (about 67 ms vs 58 ms per chunk), so the workers turn sort
# plans off, and parallel plans, whose partial aggregates would interleave
# rows the same way.
PAGE_WORKER_SESSION_SETTINGS = (("enable_sort", "off"), ("max_parallel_workers_per_gather", "0"))


def _worker_session_settings(args, batching):
    if batching and args.batch_grouping == "pages":
        return PAGE_WORKER_SESSION_SETTINGS
    return None


def _select_publish_fn(args):
    if args.jetstream and args.jetstream_async:
        return "nats_publish_binary_stream_async"
    if args.jetstream:
        return "nats_publish_binary_stream"
    return "nats_publish_binary"


def build_worker_publish_query(conn, args, fmt, subject_columns, subject_expr, all_columns,
                                table_name, page_lo, page_hi, batching, verify):
    worker_sql = build_worker_source_sql(conn, table_name, page_lo, page_hi)
    publish_fn = _select_publish_fn(args)
    if batching and args.batch_grouping == "pages":
        return build_native_page_batched_publish_query(
            table_name, page_lo, page_hi, fmt, subject_columns, subject_expr,
            args.page_plan, verify, publish_fn=publish_fn, columns=args.agg_columns,
            use_tid_block=args.use_tid_block
        )
    if batching and args.batch_encoding == "native":
        return build_native_columnar_publish_query(
            worker_sql, None, fmt, subject_columns, subject_expr, args.batch_size, verify,
            publish_fn=publish_fn, columns=args.agg_columns
        )
    if batching:
        return build_batched_publish_query(
            worker_sql, None, fmt, subject_columns, all_columns, subject_expr, args.batch_size, verify,
            publish_fn=publish_fn
        )
    return build_publish_query(worker_sql, None, fmt, subject_expr, verify, publish_fn=publish_fn)


def _unpack_worker_row(row, batching, verify):
    """The worker query's column shape varies with (batching, verify) -
    (ref?, bytes, batch_rows?, _pub) - see build_publish_query()/
    build_batched_publish_query()/build_native_columnar_publish_query()'s
    own `cols` construction, which this mirrors positionally rather than
    by name (psycopg rows are plain tuples).
    """
    idx = 0
    ref = None
    if verify:
        ref = row[idx]
        idx += 1
    nbytes = row[idx]
    idx += 1
    batch_rows = row[idx] if batching else 1
    return ref, nbytes, batch_rows


def _open_worker_connection(dsn, session_settings):
    conn = psycopg.connect(dsn, autocommit=True)
    with conn.cursor() as cur:
        for name, value in session_settings or ():
            cur.execute("SELECT set_config(%s, %s, false)", (name, value))
    return conn


def run_parallel_worker(dsn, query, batching, verify, worker_id, jetstream_async=False,
                        session_settings=None):
    """Runs in its own thread with its own connection (opened here, not
    shared) - the real parallelism is N separate Postgres backend
    processes doing the encode+publish work concurrently; the Python
    thread mostly just blocks on that connection's socket.

    Without --verify, no row data is needed back in Python at all - just
    counts/byte totals - so this uses the same one-round-trip server-side
    aggregation as the single-connection path's build_count_query()/
    build_batched_count_query() (see run_one_format()), rather than
    streaming every row back to be counted in Python. This isn't just a
    tidiness win: confirmed directly that shipping every row back to
    Python for row-by-row counting is GIL-bound across worker threads (a
    controlled isolation test - server-side count-only vs Python-side
    row iteration, same query, same worker counts - showed the row-
    iteration version topping out at ~2.7x aggregate throughput at 16
    workers while the count-only version reached ~4.6x), and was the
    dominant cause of --workers' earlier sub-linear scaling - a bug in
    this benchmark tool's own measurement path, not a real Postgres/NATS
    limitation. With --verify, the decoded reference rows genuinely have
    to reach Python (there's no way around that), so this still streams
    (cursor.stream()) row-by-row in that case, same as the
    single-connection path.
    """
    # `query` is one query, or (--batch-grouping pages) a list of chunk queries
    # run in order on this connection - see page_chunk_bounds().
    queries = query if isinstance(query, list) else [query]
    conn = _open_worker_connection(dsn, session_settings)
    try:
        t0 = time.perf_counter()
        reference = [] if verify else None
        rows = 0
        batches = 0
        total_bytes = 0
        with conn.cursor() as cur:
            for q in queries:
                if verify:
                    for row in cur.stream(q):
                        ref, nbytes, batch_rows = _unpack_worker_row(row, batching, verify)
                        reference.append(canonical(ref))
                        total_bytes += nbytes
                        rows += batch_rows
                        batches += 1
                else:
                    count_query = build_batched_count_query(q) if batching else build_count_query(q)
                    cur.execute(count_query)
                    if batching:
                        q_batches, q_rows, q_bytes, _min_b, _max_b = cur.fetchone()
                        q_rows = int(q_rows) if q_rows is not None else 0
                    else:
                        q_rows, q_bytes, _avg_b, _min_b, _max_b = cur.fetchone()
                        q_rows = q_rows or 0
                        q_batches = q_rows
                    rows += q_rows
                    batches += q_batches or 0
                    total_bytes += int(q_bytes) if q_bytes is not None else 0
            if jetstream_async:
                # Not durable until flushed - see run_one_format()'s same
                # comment. Included in "elapsed" for the same reason.
                cur.execute("SELECT nats_publish_stream_flush()")
        return {"worker_id": worker_id, "rows": rows, "batches": batches, "total_bytes": total_bytes,
                "elapsed": time.perf_counter() - t0, "reference": reference}
    finally:
        conn.close()


def run_rate_limited_worker(dsn, chunk_queries, batching, worker_id, target_rows_per_sec,
                            session_settings=None):
    """--target-rate variant of run_parallel_worker(): walks `chunk_queries` (one worker's own
    row range, pre-split into smaller physical-page sub-ranges by run_one_format_parallel() -
    see split_page_range()) in order, sleeping between chunks to hold this worker's own SHARE
    of the aggregate target rate. Each chunk still goes through the exact same one-round-trip
    count-aggregate query the unthrottled path uses (build_count_query()/
    build_batched_count_query()) - NOT per-row streaming - for the same GIL-bound reason
    run_parallel_worker()'s own docstring explains; this only adds a sleep between an otherwise
    unmodified sequence of those same aggregate calls, now scoped to sub-ranges instead of one
    whole-worker range. --verify is not supported here (see --target-rate's own --help text).
    """
    conn = _open_worker_connection(dsn, session_settings)
    try:
        wall_t0 = time.perf_counter()
        total_rows = 0
        total_batches = 0
        total_bytes = 0
        with conn.cursor() as cur:
            for chunk_query in chunk_queries:
                chunk_t0 = time.perf_counter()
                count_query = build_batched_count_query(chunk_query) if batching else build_count_query(chunk_query)
                cur.execute(count_query)
                if batching:
                    batches, rows, nbytes, _min_b, _max_b = cur.fetchone()
                    rows = int(rows) if rows is not None else 0
                else:
                    rows, nbytes, _avg_b, _min_b, _max_b = cur.fetchone()
                    rows = rows or 0
                    batches = rows
                nbytes = int(nbytes) if nbytes is not None else 0
                total_rows += rows
                total_batches += batches
                total_bytes += nbytes

                chunk_elapsed = time.perf_counter() - chunk_t0
                if target_rows_per_sec and rows:
                    target_elapsed = rows / target_rows_per_sec
                    if target_elapsed > chunk_elapsed:
                        time.sleep(target_elapsed - chunk_elapsed)
        return {"worker_id": worker_id, "rows": total_rows, "batches": total_batches,
                "total_bytes": total_bytes, "elapsed": time.perf_counter() - wall_t0, "reference": None}
    finally:
        conn.close()


def run_one_format_parallel(conn, args, fmt, subject_columns, all_columns):
    """--workers > 1 path: materializes --sql once (see
    materialize_partitioned()), then fans out N independent connections
    each publishing its own disjoint physical-page-range share
    concurrently, timed as one wall-clock window (not summed per-worker
    time) so the result reflects real elapsed-time throughput, the way a
    caller waiting on the whole run would experience it. Combinable with
    --batch-size (each worker runs the same batched/columnar query the
    single-connection path would, just restricted to its own slice) and
    --verify (one shared nats_tool consumer per format, same as the
    single-connection path; each worker streams and contributes its own
    slice of the decoded reference list, merged before comparing).
    """
    metrics = {"format": fmt, "error": None, "workers": args.workers}
    batching = args.batch_size > 1
    # --source-table: reuse the caller's own persistent table directly (never created or dropped
    # by this run) instead of the usual throwaway nats_bench_parallel_<uuid> copy - see
    # --source-table's own --help text for why.
    owns_table = not args.source_table
    table_name = args.source_table or f"nats_bench_parallel_{uuid.uuid4().hex[:12]}"
    subject_expr = build_subject_expr(
        subject_columns, args.subject_prefix, fmt, args.subject_format_suffix, args.on_bad_subject_value
    )

    js_stream = js_consumer = None
    dump_dir = dump_path = log_path = None
    consumer = None
    try:
        if args.jetstream:
            js_stream = js_stream_name(args.js_stream_prefix, args.subject_prefix, fmt)
            js_consumer = f"e2e_{fmt}_{uuid.uuid4().hex[:8]}"
            js_topic_pattern = default_topic(
                subject_columns, args.subject_prefix, fmt, args.subject_format_suffix
            )
            print(f"== [{fmt}] 0. Ensuring JetStream stream {js_stream!r} covers {js_topic_pattern!r} ==")
            ok, out = ensure_js_stream(args.nats_tool, js_stream, js_topic_pattern, args.js_create_timeout_secs)
            if not ok:
                metrics["error"] = f"failed to ensure JetStream stream {js_stream!r}: {out.strip()[-500:]}"
                return metrics
            print(f"  stream ready")

        if owns_table:
            print(f"== [{fmt}] 1. Materializing --sql's rows ({args.workers} workers) ==")
            total_rows = materialize_partitioned(conn, args.sql_stripped, args.limit, table_name)
        else:
            print(f"== [{fmt}] 1. Using existing --source-table {table_name!r} ({args.workers} workers) ==")
            with conn.cursor() as cur:
                cur.execute(sql.SQL("SELECT count(*) FROM {}").format(sql.Identifier(table_name)))
                total_rows = cur.fetchone()[0]
        bounds = ctid_page_bounds(conn, table_name, args.workers)
        print(f"  {total_rows} row(s) {'materialized' if owns_table else 'found'}, partitioning by "
              f"physical page range across {args.workers} worker(s)")
        if batching and args.batch_grouping == "pages":
            args.page_plan = plan_page_batches(conn, table_name, subject_columns, args.batch_size, total_rows)
            print(f"  batching by page range: {args.page_plan.describe()}")

        step = 2
        if args.verify:
            dump_dir = tempfile.mkdtemp(prefix=f"nats_e2e_{fmt}_")
            dump_path = os.path.join(dump_dir, f"{fmt}.jsonl")
            log_path = os.path.join(dump_dir, f"{fmt}.log")
            topic = args.nats_topic or default_topic(
                subject_columns, args.subject_prefix, fmt, args.subject_format_suffix
            )
            print(f"== [{fmt}] {step}. Starting nats_tool consumer (topic={topic!r}) ==")
            step += 1
            with open(log_path, "w") as log_file:
                consumer = start_consumer(args.nats_tool, topic, fmt, dump_path, log_file,
                                           jetstream=args.jetstream, js_stream=js_stream, js_consumer=js_consumer)
            if not wait_for_subscribed(log_path, args.connect_wait_secs, jetstream=args.jetstream):
                print(f"  WARNING: consumer did not confirm subscription within "
                      f"{args.connect_wait_secs}s -- proceeding anyway", file=sys.stderr)
            else:
                print("  consumer subscribed")

        encoding_note = f", {args.batch_encoding} batch encoding" if batching else ""
        rate_note = f", target rate {args.target_rate:.0f} rows/s" if args.target_rate else ""
        print(f"== [{fmt}] {step}. Publishing ({args.workers} parallel connections{encoding_note}{rate_note}) ==")
        step += 1

        if args.target_rate:
            # See --target-rate's own --help text and run_rate_limited_worker()'s docstring:
            # each worker's own (lo, hi) range gets split FURTHER into --rate-chunks-per-worker
            # smaller sub-ranges, one build_worker_publish_query() call each (identical query
            # shape to the unthrottled path below, just scoped smaller) - only the LAST worker's
            # LAST chunk stays open-ended (None), preserving ctid_page_bounds()'s own "catch
            # anything past the final rounded boundary" guarantee for the table as a whole.
            if args.verify:
                metrics["error"] = "--target-rate cannot be combined with --verify (see --target-rate's own --help text)"
                return metrics
            total_pages = get_relation_pages(conn, table_name)
            per_worker_target = args.target_rate / args.workers
            worker_chunk_lists = []
            for lo, hi in bounds:
                concrete_hi = hi if hi is not None else total_pages
                sub_bounds = split_page_range(lo, concrete_hi, args.rate_chunks_per_worker)
                if hi is None and sub_bounds:
                    last_lo, _ = sub_bounds[-1]
                    sub_bounds[-1] = (last_lo, None)
                worker_chunk_lists.append([
                    build_worker_publish_query(conn, args, fmt, subject_columns, subject_expr, all_columns,
                                                table_name, sub_lo, sub_hi, batching, False)
                    for sub_lo, sub_hi in sub_bounds
                ])
            t0 = time.perf_counter()
            with ThreadPoolExecutor(max_workers=args.workers) as ex:
                futures = [
                    ex.submit(run_rate_limited_worker, args.dsn, chunk_queries, batching, i, per_worker_target,
                              session_settings=_worker_session_settings(args, batching))
                    for i, chunk_queries in enumerate(worker_chunk_lists)
                ]
                worker_results = [f.result() for f in futures]
            wall_secs = time.perf_counter() - t0
        else:
            if batching and args.batch_grouping == "pages":
                total_pages = get_relation_pages(conn, table_name)
                worker_queries = [
                    [
                        build_worker_publish_query(conn, args, fmt, subject_columns, subject_expr, all_columns,
                                                    table_name, c_lo, c_hi, batching, args.verify)
                        for c_lo, c_hi in page_chunk_bounds(
                            lo, hi, args.page_plan.chunk_pages, total_pages
                        )
                    ]
                    for lo, hi in bounds
                ]
            else:
                worker_queries = [
                    build_worker_publish_query(conn, args, fmt, subject_columns, subject_expr, all_columns,
                                                table_name, lo, hi, batching, args.verify)
                    for lo, hi in bounds
                ]
            t0 = time.perf_counter()
            with ThreadPoolExecutor(max_workers=args.workers) as ex:
                futures = [
                    ex.submit(run_parallel_worker, args.dsn, q, batching, args.verify, i,
                              jetstream_async=args.jetstream_async,
                              session_settings=_worker_session_settings(args, batching))
                    for i, q in enumerate(worker_queries)
                ]
                worker_results = [f.result() for f in futures]
            wall_secs = time.perf_counter() - t0

        for w in sorted(worker_results, key=lambda w: w["worker_id"]):
            print(f"  worker {w['worker_id']}: {w['rows']} row(s) in {fmt_secs(w['elapsed'])} "
                  f"({fmt_rate(w['rows'], w['elapsed'])})")

        published = sum(w["rows"] for w in worker_results)
        batches = sum(w["batches"] for w in worker_results)
        total_bytes = sum(w["total_bytes"] for w in worker_results)
        batch_note = f" as {batches} batch(es), {args.batch_encoding} encoding" if batching else ""
        print(f"  published {published} row(s){batch_note} across {args.workers} worker(s) in "
              f"{fmt_secs(wall_secs)} ({fmt_rate(published, wall_secs)} aggregate, {fmt_bytes(total_bytes)} total)")

        metrics.update(
            rows=published, batches=batches, publish_secs=wall_secs,
            total_bytes=total_bytes,
            avg_bytes=(total_bytes / published) if published else None,
            batch_encoding=(args.batch_encoding if batching else None),
        )
        if published != total_rows:
            metrics["error"] = (f"expected {total_rows} row(s) across all workers, published "
                                 f"{published} (partitioning bug or a worker failed)")
            return metrics
        if published == 0:
            metrics["error"] = "--sql produced zero rows, nothing was published"
            return metrics

        if not args.verify:
            return metrics

        print(f"== [{fmt}] {step}. Waiting for delivery ==")
        step += 1
        # nats_tool's own stats count messages (batches), not rows.
        received_by_stats, receive_secs = wait_for_received_count(log_path, batches, args.timeout_secs)
        metrics["receive_secs"] = receive_secs
        if received_by_stats < batches:
            print(f"  WARNING: only observed {received_by_stats}/{batches} via consumer "
                  f"stats within {args.timeout_secs}s -- proceeding to compare anyway",
                  file=sys.stderr)
        else:
            print(f"  all {batches} batch(es) observed received in {fmt_secs(receive_secs)} "
                  f"({fmt_rate(published, receive_secs)})")

        # Same shutdown reasoning as the single-connection path: grub mode
        # never self-exits, and SIGTERM (not kill()) is what triggers the
        # dump file's flush-on-clean-exit.
        consumer.terminate()
        try:
            consumer.wait(timeout=args.timeout_secs)
        except subprocess.TimeoutExpired:
            consumer.kill()
            consumer.wait(timeout=5)
            print(f"  WARNING: consumer did not exit cleanly within {args.timeout_secs}s "
                  "after SIGTERM (force-killed) -- its dump file may be incomplete", file=sys.stderr)

        reference = []
        for w in worker_results:
            reference.extend(w["reference"])
        received = []
        if os.path.exists(dump_path):
            with open(dump_path) as f:
                for line in f:
                    line = line.strip()
                    if line:
                        received.append(canonical_dumped_line(line, args.jetstream))

        unit = "batch(es)" if batching else "row(s)"
        print(f"== [{fmt}] {step}. Comparing ==")
        print(f"  reference: {len(reference)} {unit}, received: {len(received)} {unit}")

        exp_sorted = sorted(reference)
        act_sorted = sorted(received)
        if exp_sorted == act_sorted:
            print(f"  PASS: all {len(reference)} {unit} ({published} row(s)) received and "
                  "decoded correctly (unordered content match)")
            metrics["verify_result"] = "PASS"
            return metrics

        exp_counts = Counter(reference)
        act_counts = Counter(received)
        missing = exp_counts - act_counts
        extra = act_counts - exp_counts
        print(f"  FAIL: {sum(missing.values())} {unit} missing/mismatched, "
              f"{sum(extra.values())} unexpected {unit} received")
        for i, s in enumerate(list(missing.elements())[:3]):
            print(f"    missing[{i}]: {s[:300]}")
        for i, s in enumerate(list(extra.elements())[:3]):
            print(f"    extra[{i}]:   {s[:300]}")
        metrics["verify_result"] = "FAIL"
        metrics["error"] = f"{sum(missing.values())} missing, {sum(extra.values())} unexpected"
        return metrics
    except psycopg.Error as e:
        metrics["error"] = f"publish failed: {e}"
        return metrics
    finally:
        if owns_table:
            with conn.cursor() as cur:
                cur.execute(sql.SQL("DROP TABLE IF EXISTS {}").format(sql.Identifier(table_name)))
        if consumer and consumer.poll() is None:
            consumer.kill()
        if dump_dir:
            if args.keep_dump:
                print(f"  (dump kept at {dump_dir})")
            else:
                shutil.rmtree(dump_dir, ignore_errors=True)
        if js_stream:
            delete_js_stream(args.nats_tool, js_stream, args.js_create_timeout_secs)


def run_one_format(conn, args, fmt, subject_columns, all_columns):
    """Publishes --sql once, encoded as `fmt`, optionally verifying via
    nats_tool. Never raises for an expected failure mode (bad SQL, bad
    subject data, verify mismatch, etc) - returns a dict with an "error"
    key set instead, so one format's failure doesn't stop a multi-format
    --format run from reporting the others.

    `all_columns` is only used when --batch-size > 1 (introspected once in
    main(), not per format - the column list doesn't depend on fmt).
    """
    if args.workers > 1 or args.target_rate:
        # --target-rate forces the parallel path even at the default --workers=1: rate pacing
        # is implemented entirely in terms of that path's own materialize+ctid-chunk machinery
        # (see run_one_format_parallel()'s own --target-rate branch) - a single "worker" is a
        # valid (if less parallel) way to run it, not a special case that path needs to handle.
        return run_one_format_parallel(conn, args, fmt, subject_columns, all_columns)

    metrics = {"format": fmt, "error": None}
    batching = args.batch_size > 1
    subject_expr = build_subject_expr(
        subject_columns, args.subject_prefix, fmt, args.subject_format_suffix, args.on_bad_subject_value
    )
    publish_fn = _select_publish_fn(args)
    if batching and args.batch_encoding == "native":
        publish_query = build_native_columnar_publish_query(
            args.sql_stripped, args.limit, fmt, subject_columns,
            subject_expr, args.batch_size, args.verify, publish_fn=publish_fn,
            columns=args.agg_columns
        )
    elif batching:
        publish_query = build_batched_publish_query(
            args.sql_stripped, args.limit, fmt, subject_columns, all_columns,
            subject_expr, args.batch_size, args.verify, publish_fn=publish_fn
        )
    else:
        publish_query = build_publish_query(args.sql_stripped, args.limit, fmt, subject_expr, args.verify,
                                             publish_fn=publish_fn)

    dump_dir = tempfile.mkdtemp(prefix=f"nats_e2e_{fmt}_")
    dump_path = os.path.join(dump_dir, f"{fmt}.jsonl")
    log_path = os.path.join(dump_dir, f"{fmt}.log")
    consumer = None
    js_stream = js_consumer = None

    try:
        if args.jetstream:
            js_stream = js_stream_name(args.js_stream_prefix, args.subject_prefix, fmt)
            js_consumer = f"e2e_{fmt}_{uuid.uuid4().hex[:8]}"
            js_topic_pattern = default_topic(
                subject_columns, args.subject_prefix, fmt, args.subject_format_suffix
            )
            print(f"== [{fmt}] 0. Ensuring JetStream stream {js_stream!r} covers {js_topic_pattern!r} ==")
            ok, out = ensure_js_stream(args.nats_tool, js_stream, js_topic_pattern, args.js_create_timeout_secs)
            if not ok:
                metrics["error"] = f"failed to ensure JetStream stream {js_stream!r}: {out.strip()[-500:]}"
                return metrics
            print(f"  stream ready")

        if args.verify:
            topic = args.nats_topic or default_topic(
                subject_columns, args.subject_prefix, fmt, args.subject_format_suffix
            )
            print(f"== [{fmt}] 1. Starting nats_tool consumer (topic={topic!r}) ==")
            with open(log_path, "w") as log_file:
                consumer = start_consumer(args.nats_tool, topic, fmt, dump_path, log_file,
                                           jetstream=args.jetstream, js_stream=js_stream, js_consumer=js_consumer)
            if not wait_for_subscribed(log_path, args.connect_wait_secs, jetstream=args.jetstream):
                print(f"  WARNING: consumer did not confirm subscription within "
                      f"{args.connect_wait_secs}s -- proceeding anyway", file=sys.stderr)
            else:
                print("  consumer subscribed")

        reference = None
        published = 0   # rows
        batches = 0      # NATS messages - == published unless batching
        total_bytes = min_bytes = max_bytes = None
        t0 = time.perf_counter()
        if args.verify:
            print(f"== [{fmt}] 2. Streaming --sql and publishing ==")
            reference = []
            total_bytes = 0
            try:
                with conn.cursor() as cur:
                    if batching:
                        for ref, nbytes, batch_rows, _pub in cur.stream(publish_query):
                            reference.append(canonical(ref))
                            total_bytes += nbytes
                            min_bytes = nbytes if min_bytes is None else min(min_bytes, nbytes)
                            max_bytes = nbytes if max_bytes is None else max(max_bytes, nbytes)
                            prev = published
                            published += batch_rows
                            batches += 1
                            if args.progress_every and published // args.progress_every > prev // args.progress_every:
                                print(f"  ...{published} rows published so far ({batches} batches)")
                    else:
                        for ref, nbytes, _pub in cur.stream(publish_query):
                            reference.append(canonical(ref))
                            total_bytes += nbytes
                            min_bytes = nbytes if min_bytes is None else min(min_bytes, nbytes)
                            max_bytes = nbytes if max_bytes is None else max(max_bytes, nbytes)
                            published += 1
                            batches += 1
                            if args.progress_every and published % args.progress_every == 0:
                                print(f"  ...{published} published so far")
            except psycopg.Error as e:
                metrics["error"] = f"publish failed after {published} row(s): {e}"
                return metrics
        else:
            print(f"== [{fmt}] 1. Publishing ==")
            try:
                with conn.cursor() as cur:
                    if batching:
                        cur.execute(build_batched_count_query(publish_query))
                        batches, published, total_bytes, min_bytes, max_bytes = cur.fetchone()
                        # sum(bigint) comes back as numeric (Decimal in
                        # psycopg), unlike count(*)'s bigint (plain int) -
                        # normalize both to int for downstream arithmetic.
                        published = int(published) if published is not None else 0
                        total_bytes = int(total_bytes) if total_bytes is not None else None
                    else:
                        cur.execute(build_count_query(publish_query))
                        published, total_bytes, _avg_bytes, min_bytes, max_bytes = cur.fetchone()
                        batches = published
            except psycopg.Error as e:
                metrics["error"] = f"publish failed: {e}"
                return metrics

        if args.jetstream_async:
            # A nats_publish_binary_stream_async() publish isn't durable
            # until flushed - include the flush in publish_secs, since
            # that's the point actual durability is bought, not when the
            # publish calls themselves returned (see --jetstream-async's
            # help).
            try:
                with conn.cursor() as cur:
                    cur.execute("SELECT nats_publish_stream_flush()")
            except psycopg.Error as e:
                metrics["error"] = f"flush failed after publishing {published} row(s): {e}"
                return metrics

        publish_secs = time.perf_counter() - t0
        batch_note = f" as {batches} batch(es), {args.batch_encoding} encoding" if batching else ""
        print(f"  published {published} row(s){batch_note} in {fmt_secs(publish_secs)} "
              f"({fmt_rate(published, publish_secs)}, {fmt_bytes(total_bytes)} total)")

        metrics.update(
            rows=published, batches=batches, publish_secs=publish_secs,
            total_bytes=total_bytes,
            avg_bytes=(total_bytes / published) if published else None,
            min_bytes=min_bytes, max_bytes=max_bytes,
            batch_encoding=(args.batch_encoding if batching else None),
        )

        if published == 0:
            metrics["error"] = "--sql produced zero rows, nothing was published"
            return metrics

        if not args.verify:
            return metrics

        print(f"== [{fmt}] 3. Waiting for delivery ==")
        # nats_tool's own stats count messages (batches), not rows.
        received_by_stats, receive_secs = wait_for_received_count(
            log_path, batches, args.timeout_secs
        )
        metrics["receive_secs"] = receive_secs
        if received_by_stats < batches:
            print(f"  WARNING: only observed {received_by_stats}/{batches} via consumer "
                  f"stats within {args.timeout_secs}s -- proceeding to compare anyway",
                  file=sys.stderr)
        else:
            print(f"  all {batches} batch(es) observed received in {fmt_secs(receive_secs)} "
                  f"({fmt_rate(published, receive_secs)})")

        # grub mode has no self-exit: it only auto-unsubscribes after
        # --max_msgs (not used here) and otherwise keeps running - the only
        # way to stop it is SIGINT/SIGTERM (see the comment at
        # nats_tool.cpp's signal_set setup). That's also what triggers the
        # dump file's flush-on-clean-exit (its ofstream is only
        # auto-flushed every 100 messages otherwise - see
        # message_output.hpp's dump_file_writer), so terminate() (SIGTERM,
        # not kill()/SIGKILL) rather than just killing it once satisfied.
        consumer.terminate()
        try:
            consumer.wait(timeout=args.timeout_secs)
        except subprocess.TimeoutExpired:
            consumer.kill()
            consumer.wait(timeout=5)
            print(f"  WARNING: consumer did not exit cleanly within {args.timeout_secs}s "
                  "after SIGTERM (force-killed) -- its dump file may be incomplete", file=sys.stderr)

        received = []
        if os.path.exists(dump_path):
            with open(dump_path) as f:
                for line in f:
                    line = line.strip()
                    if line:
                        received.append(canonical_dumped_line(line, args.jetstream))

        unit = "batch(es)" if batching else "row(s)"
        print(f"== [{fmt}] 4. Comparing ==")
        print(f"  reference: {len(reference)} {unit}, received: {len(received)} {unit}")

        exp_sorted = sorted(reference)
        act_sorted = sorted(received)
        if exp_sorted == act_sorted:
            print(f"  PASS: all {len(reference)} {unit} ({published} row(s)) received and "
                  "decoded correctly (unordered content match)")
            metrics["verify_result"] = "PASS"
            return metrics

        exp_counts = Counter(reference)
        act_counts = Counter(received)
        missing = exp_counts - act_counts
        extra = act_counts - exp_counts
        print(f"  FAIL: {sum(missing.values())} {unit} missing/mismatched, "
              f"{sum(extra.values())} unexpected {unit} received")
        for i, s in enumerate(list(missing.elements())[:3]):
            print(f"    missing[{i}]: {s[:300]}")
        for i, s in enumerate(list(extra.elements())[:3]):
            print(f"    extra[{i}]:   {s[:300]}")
        metrics["verify_result"] = "FAIL"
        metrics["error"] = f"{sum(missing.values())} missing, {sum(extra.values())} unexpected"
        return metrics
    finally:
        if consumer and consumer.poll() is None:
            consumer.kill()
        if args.keep_dump:
            print(f"  (dump kept at {dump_dir})")
        else:
            shutil.rmtree(dump_dir, ignore_errors=True)
        if js_stream:
            delete_js_stream(args.nats_tool, js_stream, args.js_create_timeout_secs)


def print_comparison(results, verify, batching):
    print("\n== Format comparison ==")
    headers = ["format", "rows"]
    if batching:
        headers += ["batches"]
    headers += ["avg bytes/row", "publish", "publish rate"]
    if verify:
        headers += ["receive", "receive rate", "verify"]
    rows = []
    for r in results:
        if r.get("error") and r.get("rows") is None:
            rows.append([r["format"], "ERROR: " + r["error"]])
            continue
        row = [r["format"], str(r["rows"])]
        if batching:
            row += [str(r.get("batches", "-"))]
        row += [
            fmt_bytes(r["avg_bytes"]),
            fmt_secs(r["publish_secs"]),
            fmt_rate(r["rows"], r["publish_secs"]),
        ]
        if verify:
            row += [
                fmt_secs(r.get("receive_secs")),
                fmt_rate(r["rows"], r.get("receive_secs")),
                r.get("verify_result") or ("ERROR" if r.get("error") else "-"),
            ]
        rows.append(row)

    widths = [len(h) for h in headers]
    for row in rows:
        for i, cell in enumerate(row):
            if i < len(widths):
                widths[i] = max(widths[i], len(cell))
    def fmt_row(cells):
        return "  ".join(c.ljust(widths[i]) if i < len(widths) else c for i, c in enumerate(cells))
    print(fmt_row(headers))
    print(fmt_row(["-" * w for w in widths]))
    for row in rows:
        print(fmt_row(row))


def main():
    args = parse_args()
    formats = parse_formats(args.format)

    if bool(args.sql) == bool(args.source_table):
        sys.exit("error: exactly one of --sql or --source-table is required")
    if args.source_table:
        if not re.fullmatch(r"[a-zA-Z_][a-zA-Z0-9_]*", args.source_table):
            sys.exit(f"error: --source-table {args.source_table!r} must be a plain identifier "
                      "(no schema-qualification/quoting/special characters)")
        if args.workers <= 1 and not args.target_rate:
            sys.exit("error: --source-table is only supported via the parallel path "
                      "(--workers > 1 or --target-rate) - see materialize_partitioned()'s own "
                      "single call site")
        if args.limit is not None:
            sys.exit("error: --limit is not supported with --source-table (materialize_partitioned() "
                      "is what applies --limit; skipped entirely in this mode) - pre-limit the "
                      "source table itself instead")
        args.sql = f"SELECT * FROM {args.source_table}"

    args.sql_stripped = validate_sql(args.sql)
    subject_columns = parse_subject_columns(args.subject_columns)

    if (args.verify or args.jetstream) and not os.access(args.nats_tool, os.X_OK):
        reason = "--verify" if args.verify else "--jetstream"
        sys.exit(f"error: {reason} given but nats_tool not found/executable at {args.nats_tool} "
                 "(build ~/nats_asio first, or pass --nats-tool)"
                 + (" (--jetstream shells out to nats_tool pub --create_stream even without "
                    "--verify, to ensure the JetStream stream exists before publishing)"
                    if args.jetstream and not args.verify else ""))
    if args.nats_topic and len(formats) > 1:
        sys.exit("error: --nats-topic can't be used with more than one --format "
                 "(each format needs its own topic to avoid collisions)")
    if args.batch_size < 1:
        sys.exit("error: --batch-size must be >= 1")
    if args.workers < 1:
        sys.exit("error: --workers must be >= 1")
    if args.target_rate is not None and args.target_rate <= 0:
        sys.exit("error: --target-rate must be > 0")
    if args.target_rate is not None and args.verify:
        sys.exit("error: --target-rate cannot be combined with --verify (see --target-rate's own --help text)")
    if args.rate_chunks_per_worker < 1:
        sys.exit("error: --rate-chunks-per-worker must be >= 1")
    if args.jetstream and not args.subject_prefix:
        sys.exit("error: --jetstream requires --subject-prefix - a JetStream stream's subject "
                 "pattern can't start with a bare wildcard token (confirmed directly against "
                 "nats-server: \"subjects that overlap with jetstream api require no-ack to be "
                 "true\"), and --subject-columns alone always produces one (e.g. '*.msgpack'). "
                 "See --jetstream's help for the full explanation.")
    if args.jetstream_async and not args.jetstream:
        sys.exit("error: --jetstream-async requires --jetstream")
    if args.batch_grouping == "pages":
        if args.batch_size <= 1 or args.batch_encoding != "native":
            sys.exit("error: --batch-grouping pages requires --batch-size > 1 and --batch-encoding native")
        if args.workers <= 1 and not args.target_rate:
            sys.exit("error: --batch-grouping pages requires the parallel path (--workers > 1 or "
                     "--target-rate), which partitions a real table by page range")

    conn = psycopg.connect(args.dsn, autocommit=True)

    # Native batching uses pg_zerialize's column aggregates from 1.13 and
    # tid_block() from 1.14 when the installed version has them.
    with conn.cursor() as cur:
        cur.execute("SELECT extversion FROM pg_extension WHERE extname = 'pg_zerialize'")
        row = cur.fetchone()
    zerialize_version = tuple(int(x) for x in row[0].split(".")) if row else ()
    args.agg_columns = None
    if args.batch_size > 1 and args.batch_encoding == "native" and zerialize_version >= (1, 13):
        args.agg_columns = introspect_columns(conn, args.sql_stripped)
    args.use_tid_block = zerialize_version >= (1, 14)
    if args.batch_size > 1 and args.batch_encoding == "native":
        print(f"pg_zerialize {'.'.join(map(str, zerialize_version)) or '(not installed)'}: batches via "
              + ("<fmt>_columnar_agg" if args.agg_columns is not None else "rows_to_<fmt>_columnar")
              + (", pages via tid_block()" if args.batch_grouping == "pages" and args.use_tid_block else ""))

    all_columns = None
    if args.batch_size > 1 and args.batch_encoding == "jsonb":
        all_columns = introspect_columns(conn, args.sql_stripped)
        missing = [c for c in subject_columns if c not in all_columns]
        if missing:
            sys.exit(f"error: --subject-columns {missing} not found in --sql's result columns "
                     f"{all_columns}")

    if len(formats) > 1:
        # Whichever format runs first pays three one-time costs that have
        # nothing to do with that format's encoder: (1) pulling --sql's rows
        # into Postgres's shared_buffers/the OS page cache from disk, (2)
        # this backend's first-ever call into pg_zerialize.so (dlopen/
        # relocation/static-init, charged once per process), and (3) - the
        # biggest of the three, confirmed directly at ~6.5ms for the first
        # nats_publish_text()/nats_publish_binary() call in a fresh session
        # vs ~0.1ms after - pgnats lazily establishing its NATS connection
        # on first use. All three were conflated at first as "msgpack is
        # slower than the others" purely because it happened to run first in
        # one comparison; rerunning the same comparison with a different
        # format listed first shifted the "slowest" result to whichever one
        # moved to the front, proving none of it was intrinsic to any one
        # format. Warming all three here - one plain data read, one
        # throwaway pg_zerialize call (msgpack chosen arbitrarily; every
        # format lives in the same .so, so any one call loads it for all of
        # them), one throwaway nats_publish_text() to a disposable subject -
        # means every format's timing starts from the same warm state, not
        # whichever position it happened to run in.
        print("Warming cache, pg_zerialize.so, and the NATS connection (before timing any format)...")
        limit_clause = sql.SQL(" LIMIT {}").format(sql.Literal(args.limit)) if args.limit else sql.SQL("")
        with conn.cursor() as cur:
            cur.execute(sql.SQL("SELECT count(*) FROM ({}) AS t{}").format(
                sql.SQL(args.sql_stripped), limit_clause
            ))
            cur.fetchone()
            cur.execute(sql.SQL("SELECT octet_length(row_to_msgpack(t)) FROM ({}) AS t LIMIT 1").format(
                sql.SQL(args.sql_stripped)
            ))
            cur.fetchone()
            cur.execute("SELECT nats_publish_text('_e2e_warmup.discard', 'warmup')")
            cur.fetchone()

    results = []
    any_error = False
    for i, fmt in enumerate(formats):
        if len(formats) > 1:
            print(f"\n### format {i + 1}/{len(formats)}: {fmt} ###")
        r = run_one_format(conn, args, fmt, subject_columns, all_columns)
        results.append(r)
        if r.get("error"):
            any_error = True
            print(f"  ERROR: {r['error']}", file=sys.stderr)

    if len(formats) > 1:
        print_comparison(results, args.verify, args.batch_size > 1)

    if args.metrics_json:
        with open(args.metrics_json, "w") as f:
            json.dump(results, f, indent=2)
        print(f"\nMetrics written to {args.metrics_json}")

    sys.exit(1 if any_error else 0)


if __name__ == "__main__":
    main()
