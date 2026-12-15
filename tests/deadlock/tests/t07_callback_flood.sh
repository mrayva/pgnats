#!/usr/bin/env bash
# t07_callback_flood.sh — bounded memory + control processing resumes.
#
# Findings C/J: the callback mpsc is unbounded (memory growth), and a callback
# flood delays control messages (subscribe/unsubscribe/config) because both
# travel on the same FIFO channel. The fix bounds the callback lane and serves
# control before a bounded callback batch.
#
# Deterministic: publish a large burst to a slow callback, then subscribe a new
# subject and require it to be *installed* (worker-side) within a deadline. The
# byte-bounded callback queue (pgnats.subscription_queue_size, set to 4MB here)
# must also keep the worker's RSS growth over the flood below a bound tied to
# that size (Core NATS is at-most-once; excess messages are dropped, not
# buffered).
#
# Pre-fix v2.1.0: the control subscribe is processed only after the whole
#                  callback backlog (FIFO) — it misses the deadline (HANG), and
#                  the unbounded channel grows memory without bound.
# Fixed branch:  control is served before callbacks; installed promptly and
#                memory stays bounded.

set -uo pipefail
source "$(dirname "$0")/../lib.sh"
TEST_NAME="t07_callback_flood"

FLOOD="${FLOOD:-2000}"
DEADLINE="${DEADLINE:-15}"

# Callback queue size for this test (pgnats.subscription_queue_size, kB). The
# flood payload is sized so the whole backlog (FLOOD × MSG_SIZE ≈ 32MB) is far
# larger than the queue, while the queue's worst-case footprint stays small and
# measurable.
QUEUE_KB=4096
MSG_SIZE=16384  # bytes per flood payload

# RSS growth bound (kB): 4x the queue's worst case, for Arc/subject/NATS-client/
# allocator overhead. An unbounded queue would hold the whole ~32MB backlog and
# blow this bound.
RSS_BOUND_KB=$(( QUEUE_KB * 4 ))

start_cluster
trap 'stop_cluster' EXIT
# Read by the subscriber worker when it starts, which setup_extension triggers.
psql_run -c "ALTER SYSTEM SET pgnats.subscription_queue_size = '${QUEUE_KB}kB';" -c "SELECT pg_reload_conf();" >/dev/null
setup_extension

psql_run <<'SQL' >/dev/null
CREATE OR REPLACE FUNCTION public.slow_cb(bytea) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
  PERFORM pg_sleep(0.01);
END $$;
SQL
sleep 2

psql_run -c "SELECT nats_subscribe('flood.sub', 'slow_cb(bytea)'::regprocedure::oid);" >/dev/null
wait_for_subscription 'flood.sub' 15 \
    || { dump_wait_events; finish FAIL "subscription flood.sub never installed"; }

WORKER_PID="$(psql_q -c "SELECT pid FROM pg_stat_activity WHERE backend_type LIKE 'pgnats_bgw_subscriber_%' ORDER BY pid LIMIT 1;")"
rss_before="$(awk '/VmRSS/{print $2}' "/proc/$WORKER_PID/status" 2>/dev/null || echo 0)"
log "worker $WORKER_PID RSS before flood: ${rss_before} kB"

# Burst publish; the worker processes callbacks at ~100/s (pg_sleep 10ms), so
# the queue fills and the excess is dropped (at-most-once).
psql_run -c "SELECT nats_publish_text('flood.sub', repeat('x', $MSG_SIZE) || i::text) FROM generate_series(1, $FLOOD) AS i;" >/dev/null &
FLOOD_PID=$!

# Issue a control subscribe immediately; it must be *installed* within the
# deadline (worker-side observable, not just the enqueue returning).
psql_run -c "SELECT nats_subscribe('control.sub', 'pg_catalog.md5(bytea)'::regprocedure::oid);" >/dev/null

installed=""
local_deadline=$(( $(date +%s) + DEADLINE ))
while [ "$(date +%s)" -lt "$local_deadline" ]; do
    installed="$(psql_q -c "SELECT count(*) FROM pgnats.subscriptions WHERE subject = 'control.sub';")"
    if [ "${installed:-0}" -gt 0 ]; then break; fi
    sleep 0.3
done

# Sample the peak RSS while the flood is still draining (control installed
# quickly, so the bounded lane is still full here).
rss_peak="$(awk '/VmRSS/{print $2}' "/proc/$WORKER_PID/status" 2>/dev/null || echo 0)"

wait "$FLOOD_PID" 2>/dev/null || true
sleep 1
rss_after="$(awk '/VmRSS/{print $2}' "/proc/$WORKER_PID/status" 2>/dev/null || echo 0)"

# Peak growth over the flood (RSS stays elevated after free due to allocator
# arenas, so this reflects the peak footprint).
rss_growth=$(( (rss_peak > rss_after ? rss_peak : rss_after) - rss_before ))
if [ "$rss_growth" -lt 0 ]; then rss_growth=0; fi
log "worker RSS before=${rss_before} peak=${rss_peak} after=${rss_after} growth=${rss_growth} kB (bound ${RSS_BOUND_KB} kB)"

control_ok=0
[ "${installed:-0}" -gt 0 ] && control_ok=1
memory_ok=0
[ "$rss_growth" -le "$RSS_BOUND_KB" ] && memory_ok=1

if [ "$control_ok" -eq 1 ] && [ "$memory_ok" -eq 1 ]; then
    finish PASS "control installed within ${DEADLINE}s under $FLOOD-callback flood; RSS growth ${rss_growth} kB <= ${RSS_BOUND_KB} kB"
elif [ "$control_ok" -eq 0 ]; then
    dump_wait_events
    finish HANG "control subscribe not installed within ${DEADLINE}s (control starved by callback flood)"
else
    finish FAIL "control installed but RSS growth ${rss_growth} kB exceeds bound ${RSS_BOUND_KB} kB (unbounded callback lane?)"
fi
