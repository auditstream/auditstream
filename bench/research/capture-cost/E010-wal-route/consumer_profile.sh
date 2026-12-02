#!/usr/bin/env bash
# E010, consumer profile: where the time of wal_route.sh's SQL consumer goes. In wal_route.sh's dry runs
# the consumer cost 70-75 us of server CPU per event, while one decoding pass over the same WAL cost
# 0.55-2.25 us and the insert of the staged messages about 6.5 us.
#
# The consumer here is wal_route.sh's drain, plus a log row per batch: the slot's restart and confirmed
# points before the read, the changes read, and the time of the read (decoding and insert) and of the
# advance. Its mode: 'inline', the read of wal_route.sh's first dry runs, whose CTE m PostgreSQL inlines
# into the INSERT; 'mat', the same with m MATERIALIZED; 'parse', decoding and jsonb parsing, no insert;
# 'none', decoding only. Each test writes a backlog of msg_plain_1 transactions first, then drains it:
#   A  inline: the same backlog of 100,000 transactions in batches of 1,000, 10,000 and 100,000 changes
#      and in one read;
#   R  none, P  parse: 100,000 transactions, batches of 10,000 and one read;
#   M  mat: 100,000 transactions, batches of 1,000 and 10,000 and one read;
#   B  mat: backlogs of 50,000, 200,000 and 400,000 transactions in batches of 10,000;
#   C  mat: backlogs of 100,000 and 400,000 transactions in batches of 10,000, with a running-transactions
#      record written every 100 ms while the backlog is written.
# A read decodes from the slot's restart point, which moves only past a running-transactions record that
# a read decoded. If the restart point stays at the start of the backlog, the cost per event grows with
# the number of batches (A, M) and with the backlog (B), and does not in C. The first dry run (A, R, B
# and C all inline) left about 41 us per event in the insert of a single read: A against R.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-native:19-e010 CAPTURE_COST_TMPFS=12g \
#          CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <E010 dir> <label> memory ./consumer_profile.sh [rounds]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-3}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
[ "$(psql "$U" -XAtc 'SHOW wal_level')" = logical ] || { echo "needs wal_level=logical"; exit 1; }

q -c "CREATE EXTENSION auditstream_research" -c "CREATE EXTENSION amcheck" -c "CREATE ROLE app LOGIN PASSWORD 'app'" \
  -c "REVOKE ALL ON FUNCTION rx_capture_msg() FROM PUBLIC"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in real msg; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
# auditstream.changes, for h_wal's layout; t_real is not written.
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), trigger arguments: $args"
q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_msg FOR EACH ROW EXECUTE FUNCTION rx_capture_msg$args"

q <<'SQL'
CREATE TABLE public.h_wal (LIKE auditstream.changes INCLUDING DEFAULTS INCLUDING IDENTITY INCLUDING CONSTRAINTS)
  PARTITION BY RANGE (occurred_at);
CREATE TABLE public.h_wal_default PARTITION OF public.h_wal DEFAULT;
ALTER TABLE public.h_wal ADD PRIMARY KEY (id, occurred_at);
DO $$
DECLARE d text;
BEGIN
  FOR d IN SELECT pg_catalog.pg_get_indexdef(i.indexrelid) FROM pg_catalog.pg_index i
            WHERE i.indrelid = 'auditstream.changes'::regclass AND NOT i.indisprimary LOOP
    EXECUTE pg_catalog.regexp_replace(d, '^CREATE (UNIQUE )?INDEX \S+ ON (ONLY )?auditstream\.changes ', 'CREATE \1INDEX ON public.h_wal ');
  END LOOP;
END $$;
CREATE UNIQUE INDEX h_wal_event_key ON public.h_wal (event_id, occurred_at);
CREATE PUBLICATION auditstream_messages;
SELECT 'slot created at ' || lsn FROM pg_catalog.pg_create_logical_replication_slot('auditstream', 'pgoutput');
CREATE TABLE public.drain_log (test text, k int, restart_lsn pg_lsn, confirmed pg_lsn, upto pg_lsn, got bigint, n bigint,
                               read_ms float8, advance_ms float8);
-- wal_route.sh's drain without follow, with a log row per batch, in one of the modes above.
CREATE PROCEDURE public.drain_profile(test text, batch int, mode text, INOUT events bigint DEFAULT 0)
LANGUAGE plpgsql AS $$
DECLARE upto pg_lsn; n bigint; got bigint; k int := 0; r pg_lsn; c pg_lsn; t0 timestamptz; t1 timestamptz; t2 timestamptz;
BEGIN
  LOOP
    PERFORM pg_catalog.pg_log_standby_snapshot();
    PERFORM pg_catalog.pg_logical_emit_message(false, 'flush', '', true);
    COMMIT;
    SELECT s.restart_lsn, s.confirmed_flush_lsn INTO r, c FROM pg_catalog.pg_replication_slots s WHERE s.slot_name = 'auditstream';
    t0 := pg_catalog.clock_timestamp();
    IF mode = 'inline' THEN
      WITH b AS MATERIALIZED (
        SELECT lsn, data FROM pg_catalog.pg_logical_slot_peek_binary_changes('auditstream', NULL, batch,
          'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')),
      m AS (
        SELECT pg_catalog.convert_from(pg_catalog.substr(b.data, 27), 'UTF8')::jsonb AS j
          FROM b WHERE pg_catalog.get_byte(b.data, 0) = 77
           AND pg_catalog.substr(b.data, 11, 12) = '\x617564697473747265616d00'::bytea),
      i AS (
        INSERT INTO public.h_wal (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op,
                                  record_id, before, after, changed, actor, context, actor_source, db_user, schema_version)
        SELECT (j->>'event_id')::uuid, (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db',
               j->>'schema_name', j->>'table_name', (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before',
               j->'after', ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')), j->'actor', j->'context',
               j->>'actor_source', j->>'db_user', 1
          FROM m
        ON CONFLICT DO NOTHING RETURNING 1)
      SELECT (SELECT max(lsn) FROM b), (SELECT count(*) FROM b), (SELECT count(*) FROM i) INTO upto, got, n;
    ELSIF mode = 'mat' THEN
      WITH b AS MATERIALIZED (
        SELECT lsn, data FROM pg_catalog.pg_logical_slot_peek_binary_changes('auditstream', NULL, batch,
          'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')),
      m AS MATERIALIZED (
        SELECT pg_catalog.convert_from(pg_catalog.substr(b.data, 27), 'UTF8')::jsonb AS j
          FROM b WHERE pg_catalog.get_byte(b.data, 0) = 77
           AND pg_catalog.substr(b.data, 11, 12) = '\x617564697473747265616d00'::bytea),
      i AS (
        INSERT INTO public.h_wal (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op,
                                  record_id, before, after, changed, actor, context, actor_source, db_user, schema_version)
        SELECT (j->>'event_id')::uuid, (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db',
               j->>'schema_name', j->>'table_name', (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before',
               j->'after', ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')), j->'actor', j->'context',
               j->>'actor_source', j->>'db_user', 1
          FROM m
        ON CONFLICT DO NOTHING RETURNING 1)
      SELECT (SELECT max(lsn) FROM b), (SELECT count(*) FROM b), (SELECT count(*) FROM i) INTO upto, got, n;
    ELSIF mode = 'parse' THEN
      WITH b AS MATERIALIZED (
        SELECT lsn, data FROM pg_catalog.pg_logical_slot_peek_binary_changes('auditstream', NULL, batch,
          'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')),
      m AS MATERIALIZED (
        SELECT pg_catalog.convert_from(pg_catalog.substr(b.data, 27), 'UTF8')::jsonb AS j
          FROM b WHERE pg_catalog.get_byte(b.data, 0) = 77
           AND pg_catalog.substr(b.data, 11, 12) = '\x617564697473747265616d00'::bytea)
      SELECT (SELECT max(lsn) FROM b), (SELECT count(*) FROM b), (SELECT count(j) FROM m) INTO upto, got, n;
    ELSE
      SELECT max(lsn), count(*), count(*) FILTER (WHERE pg_catalog.get_byte(data, 0) = 77
                                                   AND pg_catalog.substr(data, 11, 12) = '\x617564697473747265616d00'::bytea)
        INTO upto, got, n
        FROM pg_catalog.pg_logical_slot_peek_binary_changes('auditstream', NULL, batch,
          'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true');
    END IF;
    COMMIT;
    t1 := pg_catalog.clock_timestamp();
    PERFORM pg_catalog.pg_replication_slot_advance('auditstream', upto);
    COMMIT;
    t2 := pg_catalog.clock_timestamp();
    k := k + 1;
    events := events + n;
    INSERT INTO public.drain_log VALUES (test, k, r, c, upto, got, n,
      extract(epoch FROM t1 - t0) * 1000, extract(epoch FROM t2 - t1) * 1000);
    COMMIT;
    EXIT WHEN got < batch;
  END LOOP;
END $$;
CREATE TABLE public.ticker_stop (at timestamptz);
CREATE PROCEDURE public.ticker(ms int)
LANGUAGE plpgsql AS $$
BEGIN
  LOOP
    PERFORM pg_catalog.pg_log_standby_snapshot();
    COMMIT;
    EXIT WHEN EXISTS (SELECT 1 FROM public.ticker_stop);
    PERFORM pg_catalog.pg_sleep(ms / 1000.0);
  END LOOP;
END $$;
SQL
printf '\\set id random(1, 100000)\nUPDATE public.t_msg SET v = v + 1 WHERE id = :id;\n' > msg_plain_1.sql
q -c "VACUUM ANALYZE" -c CHECKPOINT

# How often each form of the read evaluates the jsonb cast: occurrences of convert_from in the plan.
for mat in "" "MATERIALIZED "; do
  n=$(psql "$U" -XAt -v ON_ERROR_STOP=1 <<SQL | grep -o 'convert_from' | wc -l
EXPLAIN (VERBOSE, COSTS OFF)
WITH b AS MATERIALIZED (
  SELECT lsn, data FROM pg_catalog.pg_logical_slot_peek_binary_changes('auditstream', NULL, 10000,
    'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')),
m AS ${mat}(
  SELECT pg_catalog.convert_from(pg_catalog.substr(b.data, 27), 'UTF8')::jsonb AS j
    FROM b WHERE pg_catalog.get_byte(b.data, 0) = 77
     AND pg_catalog.substr(b.data, 11, 12) = '\\x617564697473747265616d00'::bytea),
i AS (
  INSERT INTO public.h_wal (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op,
                            record_id, before, after, changed, actor, context, actor_source, db_user, schema_version)
  SELECT (j->>'event_id')::uuid, (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db',
         j->>'schema_name', j->>'table_name', (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before',
         j->'after', ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')), j->'actor', j->'context',
         j->>'actor_source', j->>'db_user', 1
    FROM m
  ON CONFLICT DO NOTHING RETURNING 1)
SELECT (SELECT max(lsn) FROM b), (SELECT count(*) FROM b), (SELECT count(*) FROM i);
SQL
)
  echo "# plan of the read with 'm AS ${mat}(...)': convert_from appears $n times"
done
slot() { psql "$U" -XAt -F' ' -c "SELECT restart_lsn, confirmed_flush_lsn, pg_catalog.pg_wal_lsn_diff(confirmed_flush_lsn, restart_lsn) FROM pg_catalog.pg_replication_slots WHERE slot_name = 'auditstream'"; }
# Empties h_wal and brings the slot's restart point to its confirmed point: a checkpoint, then a drain
# that reads the checkpoint's running-transactions record and the one it writes itself.
reset() {
  q -c "TRUNCATE public.h_wal" -c CHECKPOINT >/dev/null
  psql "$U" -XAt -c "CALL public.drain_profile('reset', 10000, 'none')" >/dev/null
  psql "$U" -XAt -c "CALL public.drain_profile('reset', 10000, 'none')" >/dev/null
  q -c "DELETE FROM public.drain_log WHERE test = 'reset'" >/dev/null
}
write() { # transactions, ticker (0 or 1)
  local tick=
  if [ "$2" = 1 ]; then
    q -c "TRUNCATE public.ticker_stop"
    psql "$U" -XAt -c "CALL public.ticker(100)" >/dev/null & tick=$!
  fi
  taskset -c "${CAPTURE_COST_CLIENT_CPUS:-2-3}" pgbench -n -M prepared -c "$clients" -j 2 -t $(($1 / clients)) -f msg_plain_1.sql "$APP_URL" >/dev/null 2>&1
  if [ -n "$tick" ]; then q -c "INSERT INTO public.ticker_stop VALUES (now())"; wait "$tick"; fi
}
tests=(
  "A-1000|100000|1000|inline|0" "A-10000|100000|10000|inline|0" "A-100000|100000|100000|inline|0" "A-all|100000|2147483647|inline|0"
  "R-10000|100000|10000|none|0" "R-all|100000|2147483647|none|0"
  "P-10000|100000|10000|parse|0" "P-all|100000|2147483647|parse|0"
  "M-1000|100000|1000|mat|0" "M-10000|100000|10000|mat|0" "M-all|100000|2147483647|mat|0"
  "B-50k|50000|10000|mat|0" "B-200k|200000|10000|mat|0" "B-400k|400000|10000|mat|0"
  "C-100k|100000|10000|mat|1" "C-400k|400000|10000|mat|1"
)
declare -A CPU
echo "# per test and round: transactions, events drained, history rows (insert tests), server CPU per event, batches,"
echo "# read ms of the first and last batch and in all, advance ms in all, and the slot before the first and last"
echo "# read: confirmed minus restart, in bytes; 'restart points' is the number of distinct restart points read from;"
echo "# 'lag after': confirmed minus restart once the drain has returned"
printf '# %-9s %5s %7s %7s %7s %9s %7s %9s %9s %10s %10s %12s %12s %8s %12s\n' test round tx events rows "us/event" batches "read 1st" "read last" "read all" "adv. all" "lag 1st" "lag last" "restarts" "lag after"
for r in $(seq "$rounds"); do
  for t in "${tests[@]}"; do
    IFS='|' read -r name tx batch mode tick <<<"$t"
    reset
    write "$tx" "$tick"
    c0=$(container_usec)
    events=$(psql "$U" -XAt -c "CALL public.drain_profile('$name.$r', $batch, '$mode')")
    c1=$(container_usec)
    rows=$(psql "$U" -XAtc "SELECT count(*) FROM public.h_wal")
    after=$(slot | cut -d' ' -f3)
    us=$(awk -v a="$c0" -v b="$c1" -v n="$events" 'BEGIN { printf "%.2f", (b - a) / n }')
    CPU[$name]+="$us "
    psql "$U" -XAt -F' ' -c "SELECT count(*), round((array_agg(read_ms ORDER BY k))[1]::numeric, 1), round((array_agg(read_ms ORDER BY k DESC))[1]::numeric, 1),
        round(sum(read_ms)::numeric), round(sum(advance_ms)::numeric),
        (array_agg(pg_catalog.pg_wal_lsn_diff(confirmed, restart_lsn) ORDER BY k))[1], (array_agg(pg_catalog.pg_wal_lsn_diff(confirmed, restart_lsn) ORDER BY k DESC))[1],
        count(DISTINCT restart_lsn)
      FROM public.drain_log WHERE test = '$name.$r'" | {
      read -r nb r1 rl ra aa l1 ll rs
      printf '  %-9s %5s %7s %7s %7s %9s %7s %9s %9s %10s %10s %12s %12s %8s %12s\n' "$name" "$r" "$tx" "$events" "$rows" "$us" "$nb" "$r1" "$rl" "$ra" "$aa" "$l1" "$ll" "$rs" "$after"
    }
  done
  psql "$U" -XAt -v ON_ERROR_STOP=1 -c "SELECT count(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
    JOIN pg_am a ON a.oid = c.relam JOIN pg_inherits h ON h.inhrelid = i.indrelid
    CROSS JOIN LATERAL (SELECT bt_index_check(c.oid, true)) x
    WHERE h.inhparent = 'public.h_wal'::regclass AND a.amname = 'btree'" >/dev/null && echo "# round $r: amcheck of h_wal ok"
done
echo "# slot at the end: restart, confirmed, confirmed minus restart: $(slot)"
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), wal_level=logical, writer: $clients clients as app; median of $rounds rounds"
printf '%-10s %12s   %s\n' test "us/event" "by round"
for t in "${tests[@]}"; do
  name=${t%%|*}
  printf '%-10s %12s   %s\n' "$name" "$(echo "${CPU[$name]}" | med)" "${CPU[$name]}"
done
echo "# per batch of the last round of A-10000 and C-400k (k, confirmed minus restart, read ms, advance ms):"
psql "$U" -XAt -F' ' -c "SELECT test, k, pg_catalog.pg_wal_lsn_diff(confirmed, restart_lsn), round(read_ms::numeric, 1), round(advance_ms::numeric, 1)
  FROM public.drain_log WHERE test IN ('A-10000.$rounds', 'C-400k.$rounds') AND (k <= 3 OR k % 20 = 0 OR got < 10000) ORDER BY test, k" | sed 's/^/#   /'
echo "# server log lines with WARNING or leak: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c -i -E 'warning|leak' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|leak' || true; } | head -20 | sed 's/^/#   /'
