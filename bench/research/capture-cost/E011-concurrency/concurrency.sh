#!/usr/bin/env bash
# E011: consistency of the three capture paths under concurrent writes and concurrent DDL. Each path
# gets the same load: 8 clients on 1,000 rows, transactions that update a row with an actor comment,
# update a second row in a savepoint that is rolled back 2 times in 10, update 5 neighbouring rows
# (deadlocks happen and pgbench retries them), and roll back 1 time in 10. Meanwhile another session
# keeps changing the history: an index on the current partition created and dropped concurrently, a
# CHECK on the parent added and dropped, a partition for next month created and dropped.
#
# Each UPDATE adds 1 to v, so for every row the committed events must carry after.v = 1, 2, ..., v_final,
# each once, with before.v = after.v - 1: no event lost, none duplicated, none from a rolled-back
# statement or transaction.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-native:19-e010 \
#          CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <this dir> <label> memory ./concurrency.sh [seconds]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
seconds=${1:-60}; clients=8
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
[ "$(psql "$U" -XAtc 'SHOW wal_level')" = logical ] || { echo "needs wal_level=logical"; exit 1; }

q -c "CREATE EXTENSION auditstream_research" -c "CREATE EXTENSION amcheck" -c "CREATE ROLE app LOGIN PASSWORD 'app'"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in real native msg; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 1000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), trigger arguments: $args"
q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_native FOR EACH ROW EXECUTE FUNCTION rx_capture$args" \
  -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_msg FOR EACH ROW EXECUTE FUNCTION rx_capture_msg$args"
q <<'SQL'
CREATE TABLE public.h_wal (LIKE auditstream.changes INCLUDING DEFAULTS INCLUDING IDENTITY INCLUDING CONSTRAINTS)
  PARTITION BY RANGE (occurred_at);
CREATE TABLE public.h_wal_default PARTITION OF public.h_wal DEFAULT;
CREATE UNIQUE INDEX h_wal_event_key ON public.h_wal (event_id, occurred_at);
CREATE PUBLICATION auditstream_messages;
SQL
psql "$U" -XAt -c "SELECT '# slot created at ' || lsn FROM pg_catalog.pg_create_logical_replication_slot('auditstream', 'pgoutput')"
leaf=$(psql "$U" -XAtc "SELECT c.oid::regclass FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE i.inhparent = 'auditstream.changes'::regclass AND c.relname = 'changes_' || to_char(now() AT TIME ZONE 'UTC', 'YYYY_MM')")
next_from=$(psql "$U" -XAtc "SELECT to_char(date_trunc('month', now() AT TIME ZONE 'UTC') + interval '60 months', 'YYYY-MM-DD')")
next_to=$(psql "$U" -XAtc "SELECT to_char(date_trunc('month', now() AT TIME ZONE 'UTC') + interval '61 months', 'YYYY-MM-DD')")
[ -n "$leaf" ] || { echo "no partition for the current month"; exit 1; }
echo "# current partition: $leaf; the DDL session creates and drops a partition for [$next_from, $next_to)"
q -c "VACUUM ANALYZE" -c CHECKPOINT

user=$(printf '%s' '{"type":"user","id":"usr_42"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')
for t in real native msg; do
  cat > "$t.sql" <<SQL
\\set a random(1, 995)
\\set b random(1, 1000)
\\set r random(1, 10)
BEGIN;
UPDATE public.t_$t SET v = v + 1 WHERE id = :a /*auditstream='$user'*/;
SAVEPOINT s;
UPDATE public.t_$t SET v = v + 1 WHERE id = :b;
\\if :r <= 2
ROLLBACK TO SAVEPOINT s;
\\endif
UPDATE public.t_$t SET v = v + 1 WHERE id BETWEEN :a AND :a + 4;
\\if :r = 10
ROLLBACK;
\\else
COMMIT;
\\endif
SQL
done
# The index is created in the leaf's schema, auditstream, so it is dropped by its qualified name (the
# first dry run dropped it unqualified, which failed, and every later cycle failed on its first statement).
ddl_leftovers() {
  psql "$U" -XAt -c "SELECT (to_regclass('auditstream.ddl_idx') IS NOT NULL)::int + (to_regclass('auditstream.changes_ddl') IS NOT NULL)::int
    + (SELECT count(*) FROM pg_catalog.pg_constraint WHERE conname = 'ddl_check' AND conrelid = 'auditstream.changes'::regclass)::int"
}
ddl() { # prints: cycles started, cycles completed
  local i=0 ok=0
  while [ ! -e stop ]; do
    i=$((i + 1))
    # A failed DDL statement is recorded, not fatal: the loop must keep going for the whole run.
    if psql "$U" -qX -v ON_ERROR_STOP=1 -c "CREATE INDEX CONCURRENTLY ddl_idx ON $leaf (event_id)" \
      -c "ALTER TABLE auditstream.changes ADD CONSTRAINT ddl_check CHECK (op <> 'NONE') NOT VALID" \
      -c "CREATE TABLE auditstream.changes_ddl PARTITION OF auditstream.changes FOR VALUES FROM ('$next_from') TO ('$next_to')" \
      -c "DROP INDEX CONCURRENTLY auditstream.ddl_idx" -c "ALTER TABLE auditstream.changes DROP CONSTRAINT ddl_check" \
      -c "DROP TABLE auditstream.changes_ddl" >/dev/null 2>>ddl.err; then
      ok=$((ok + 1))
    else
      echo "cycle $i failed" >>ddl.err
      # Back to the starting state, so that the next cycle runs every statement again.
      psql "$U" -qX -c "DROP INDEX CONCURRENTLY IF EXISTS auditstream.ddl_idx" \
        -c "ALTER TABLE auditstream.changes DROP CONSTRAINT IF EXISTS ddl_check" \
        -c "DROP TABLE IF EXISTS auditstream.changes_ddl" >/dev/null 2>>ddl.err
    fi
  done
  echo "$i $ok"
}
for t in real native msg; do
  rm -f stop ddl.err
  [ "$(ddl_leftovers)" = 0 ] || { echo "DDL objects left before t_$t"; exit 1; }
  ddl > ddl.count &
  ddl_pid=$!
  out=$(pgbench -n -M prepared -c "$clients" -j 2 -T "$seconds" --max-tries=100 -f "$t.sql" "$APP_URL" 2>&1) || true
  touch stop; wait "$ddl_pid"
  read -r started completed < ddl.count
  echo "# t_$t: $(grep -E 'transactions actually processed|number of failed|number of transactions retried|total number of retries|^tps' <<<"$out" | tr '\n' ';')"
  echo "#   DDL cycles meanwhile: $started started, $completed completed, error lines: $(cat ddl.err 2>/dev/null | grep -c . || true), DDL objects left: $(ddl_leftovers)"
  if [ -s ddl.err ]; then head -5 ddl.err | sed 's/^/#     /'; fi
done
# The WAL route's consumer, after the writes (E010 measures it during them). Logical decoding reads only
# flushed WAL and the writers commit with synchronous_commit=off: a flushed message first, so that every
# committed write is read. m materialized, or its jsonb cast runs once per reference (E010 consumer_profile.sh).
psql "$U" -qX -v ON_ERROR_STOP=1 -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
psql "$U" -qX -v ON_ERROR_STOP=1 <<'SQL'
WITH m AS MATERIALIZED (
  SELECT pg_catalog.convert_from(pg_catalog.substr(data, 27), 'UTF8')::jsonb AS j
    FROM pg_catalog.pg_logical_slot_get_binary_changes('auditstream', NULL, NULL,
      'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')
   WHERE pg_catalog.get_byte(data, 0) = 77 AND pg_catalog.substr(data, 11, 12) = '\x617564697473747265616d00'::bytea)
INSERT INTO public.h_wal (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op, record_id, before, after, changed, actor, context, actor_source, db_user, schema_version)
SELECT (j->>'event_id')::uuid, (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db', j->>'schema_name', j->>'table_name', (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before', j->'after', ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')), j->'actor', j->'context', j->>'actor_source', j->>'db_user', 1
  FROM m ON CONFLICT DO NOTHING;
SQL

echo "# invariants per table: rows, sum(v), events, events whose after.v breaks 1..v_final (lost, duplicated or extra),"
echo "# events with before.v <> after.v - 1, events with an actor other than usr_42 or none:"
for t in real native msg; do
  h=auditstream.changes; [ "$t" = msg ] && h=public.h_wal
  psql "$U" -XAt -F' ' <<SQL | sed "s/^/#   t_$t: /"
WITH e AS (SELECT (record_id->>'id')::int AS id, (after->>'v')::int AS av, (before->>'v')::int AS bv, actor->>'id' AS actor
             FROM $h WHERE table_name = 't_$t'),
     expected AS (SELECT t.id, g.v FROM public.t_$t t CROSS JOIN LATERAL generate_series(1, t.v) AS g(v)),
     mismatch AS ((SELECT id, av FROM e EXCEPT ALL SELECT id, v FROM expected)
                  UNION ALL (SELECT id, v FROM expected EXCEPT ALL SELECT id, av FROM e))
SELECT 'rows ' || (SELECT count(*) FROM public.t_$t) || ', sum(v) ' || (SELECT sum(v) FROM public.t_$t)
    || ', events ' || (SELECT count(*) FROM e) || ', breaking 1..v ' || (SELECT count(*) FROM mismatch)
    || ', before.v wrong ' || (SELECT count(*) FROM e WHERE bv <> av - 1)
    || ', other actors ' || (SELECT count(*) FROM e WHERE actor IS DISTINCT FROM 'usr_42' AND actor IS NOT NULL);
SQL
done
echo "# amcheck (heapallindexed) on every btree index of both histories: $(psql "$U" -XAt -v ON_ERROR_STOP=1 -c "SELECT count(*) || ' indexes ok' FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
  JOIN pg_am a ON a.oid = c.relam JOIN pg_inherits h ON h.inhrelid = i.indrelid
  CROSS JOIN LATERAL (SELECT bt_index_check(c.oid, true)) x
  WHERE h.inhparent IN ('auditstream.changes'::regclass, 'public.h_wal'::regclass) AND a.amname = 'btree'")"
echo "# server log lines with WARNING or leak: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c -i -E 'warning|leak' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|leak' || true; } | head -20 | sed 's/^/#   /'
