#!/usr/bin/env bash
# E008: the event inserted without running an INSERT statement (ExecSimpleRelationInsert, as logical
# replication applies a row), with its executor state built for each row or kept for the session, against
# SPI and PL/pgSQL, on UPDATEs of 1 and 100 rows.
#
# Usage: CAPTURE_COST_IMAGE=auditstream-research-native:19-e008 CAPTURE_COST_TMPFS=12g \
#          lib/run.sh <this dir> <label> memory ./direct_insert.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}
rounds=${1:-5}; seconds=${2:-8}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
q -c "CREATE EXTENSION auditstream_research" -c "CREATE EXTENSION amcheck" -c "CREATE EXTENSION dblink"
q <<'SQL'
CREATE TABLE h (
  id bigint GENERATED ALWAYS AS IDENTITY,
  event_id uuid NOT NULL DEFAULT pg_catalog.gen_random_uuid(),
  occurred_at timestamptz NOT NULL DEFAULT pg_catalog.clock_timestamp(),
  xact_id xid8 NOT NULL DEFAULT pg_catalog.pg_current_xact_id(),
  source text NOT NULL DEFAULT 'db',
  schema_name text, table_name text, table_oid oid, op text NOT NULL,
  record_id jsonb, before jsonb, after jsonb, changed text[], actor jsonb, context jsonb, actor_source text,
  db_user text NOT NULL DEFAULT session_user,
  schema_version smallint NOT NULL DEFAULT 1,
  PRIMARY KEY (id, occurred_at),
  CONSTRAINT source_check CHECK (source = ANY (ARRAY['db', 'app'])),
  CONSTRAINT actor_source_check CHECK (actor_source IS NULL OR actor_source = ANY (ARRAY['set_config', 'comment', 'jwt', 'invalid'])),
  CONSTRAINT schema_version_check CHECK (schema_version >= 1)
) PARTITION BY RANGE (occurred_at);
CREATE TABLE h_all PARTITION OF h FOR VALUES FROM ('2000-01-01') TO ('2100-01-01');
CREATE INDEX ON h USING brin (occurred_at) WITH (autosummarize = on);
CREATE INDEX ON h (xact_id, id);
CREATE INDEX ON h ((pg_catalog.jsonb_hash_extended(record_id, pg_catalog.hashtext(table_name))), schema_name) WHERE record_id IS NOT NULL;
CREATE FUNCTION pl_insert() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO h (source, schema_name, table_name, table_oid, op, record_id, before, after, changed,
                 actor, context, actor_source, db_user, schema_version)
  VALUES ('db', TG_TABLE_SCHEMA, TG_TABLE_NAME, TG_RELID, 'UPDATE', pg_catalog.jsonb_build_object('id', NEW.id),
          pg_catalog.to_jsonb(OLD), pg_catalog.to_jsonb(NEW), ARRAY['v'], NULL, NULL, NULL, session_user, 1);
  RETURN NULL;
END $$;
SQL
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
# table | trigger function and arguments ('' for none)
setup="none|
pl_insert|pl_insert()
c_spi|rx_insert('id', 'h')
c_direct|rx_insert_simple('id', 'h', 'h_all')
c_cached|rx_insert_cached('id', 'h', 'h_all')"
while IFS='|' read -r t f; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g"
  [ -n "$f" ] && q -c "CREATE TRIGGER t AFTER UPDATE ON public.t_$t FOR EACH ROW EXECUTE FUNCTION $f"
done <<<"$setup"
q -c "VACUUM ANALYZE" -c CHECKPOINT

# Setup checks.
amcheck() {
  psql "$U" -XAt -v ON_ERROR_STOP=1 -c "SELECT '#   ' || c.relname || ': ok'
    FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid JOIN pg_am a ON a.oid = c.relam
    CROSS JOIN LATERAL (SELECT bt_index_check(c.oid, true)) x
    WHERE i.indrelid = 'h_all'::regclass AND a.amname = 'btree' ORDER BY 1"
}
# The rows of t_c_cached whose events are in the history, in the order of their ids.
cached_rows() { psql "$U" -XAt -c "SELECT '#   events for ids: ' || coalesce(string_agg(record_id->>'id', ' ' ORDER BY id), 'none') FROM h WHERE table_name = 't_c_cached'"; }
for t in pl_insert c_spi c_direct c_cached; do q -c "UPDATE public.t_$t SET v = v + 1 WHERE id = 9"; done
echo "# history rows (PL/pgSQL, SPI, direct, cached), the same apart from table and generated values:"
psql "$U" -XAt -c "SELECT '#   ' || count(*) || ' rows, equal: ' || (count(DISTINCT (record_id, before, after, changed, op, db_user, source, schema_version, actor, actor_source)) = 1)
  || ', distinct ids: ' || count(DISTINCT id) || ', distinct event ids: ' || count(DISTINCT event_id)
  || ', distinct transactions: ' || count(DISTINCT xact_id) || ', all in h_all: ' || bool_and(tableoid = 'h_all'::regclass) FROM h"
for t in c_direct c_cached; do
  echo "# $t: the row's transaction is the transaction of its UPDATE:"
  psql "$U" -XAt -c "BEGIN" -c "UPDATE public.t_$t SET v = v + 1 WHERE id = 10" \
    -c "SELECT '#   ' || (SELECT xact_id = pg_current_xact_id() FROM h WHERE table_name = 't_$t' AND record_id = '{\"id\": 10}')" -c "COMMIT" | grep '^#'
  echo "# $t: a rolled-back UPDATE leaves no row:"
  q -c "BEGIN" -c "UPDATE public.t_$t SET v = v + 1 WHERE id = 11" -c "ROLLBACK"
  psql "$U" -XAt -c "SELECT '#   rows for id 11: ' || count(*) FROM h WHERE table_name = 't_$t' AND record_id = '{\"id\": 11}'"
  echo "# $t: the table's constraints are checked (a CHECK the row breaks):"
  q -c "ALTER TABLE h ADD CONSTRAINT no_update CHECK (op <> 'UPDATE') NOT VALID"
  if out=$(psql "$U" -XAt -v ON_ERROR_STOP=1 -c "UPDATE public.t_$t SET v = v + 1 WHERE id = 12" 2>&1); then
    echo "#   the UPDATE succeeded: the constraint was not checked"; exit 1
  fi
  grep '^ERROR' <<<"$out" | sed 's/^/#   /'
  q -c "ALTER TABLE h DROP CONSTRAINT no_update"
done
q -c "DELETE FROM h WHERE table_name = 't_c_cached'"
# The cache lives in one backend: each block below is one psql session, its statements in one connection.
peer="dbname=postgres user=postgres"
echo "# c_cached, one session: two autocommit UPDATEs around a transaction of two (ids 20, 21, 22, 23):"
q -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 20" -c "BEGIN" \
  -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 21" -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 22" \
  -c "COMMIT" -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 23"
cached_rows
echo "# c_cached, one session: savepoint rolled back (ids 30, 31 rolled back, 32, then 33 in a new transaction):"
q -c "BEGIN" -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 30" -c "SAVEPOINT s" \
  -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 31" -c "ROLLBACK TO s" \
  -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 32" -c "COMMIT" -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 33"
cached_rows
echo "# c_cached, one session: a CHECK added by another session after the cache is built (id 40, then 41 must fail):"
{ psql "$U" -qXAt -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 40" \
  -c "SELECT dblink_exec('$peer', 'ALTER TABLE h ADD CONSTRAINT no_41 CHECK (record_id IS DISTINCT FROM ''{\"id\": 41}'') NOT VALID')" \
  -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 41" 2>&1 || true; } | { grep -E '^(ERROR|WARNING)' || true; } | sed 's/^/#   /'
cached_rows
echo "# c_cached, one session: the row breaking it fails inside a savepoint, the transaction goes on (50, 51 fails, 52):"
{ psql "$U" -qXAt -c "BEGIN" -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 50" -c "SAVEPOINT s" \
  -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 41" -c "ROLLBACK TO s" \
  -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 52" -c "COMMIT" 2>&1 || true; } | { grep -E '^(ERROR|WARNING)' || true; } | sed 's/^/#   /'
cached_rows
q -c "ALTER TABLE h DROP CONSTRAINT no_41"
echo "# c_cached, one session: an index created, then dropped, by another session (60, create, 61, drop, 62):"
q -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 60" \
  -c "SELECT dblink_exec('$peer', 'CREATE INDEX h_new ON h (event_id)')" -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 61" \
  -c "SELECT dblink_exec('$peer', 'DROP INDEX h_new')" -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 62" >/dev/null
cached_rows
echo "#   (the index of 61 was checked before the drop, below)"
q -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 70" \
  -c "SELECT dblink_exec('$peer', 'CREATE INDEX h_new ON h (event_id)')" -c "UPDATE public.t_c_cached SET v = v + 1 WHERE id = 71" >/dev/null
echo "# every row has its entry in every btree index, h_new included (amcheck with heapallindexed):"
amcheck
q -c "DROP INDEX h_new"
echo "# the cached rows are found through the record index:"
psql "$U" -XAt -c "SET enable_seqscan = off" -c "SET enable_bitmapscan = off" \
  -c "SELECT '#   ' || count(*) FROM h WHERE pg_catalog.jsonb_hash_extended(record_id, pg_catalog.hashtext(table_name)) = pg_catalog.jsonb_hash_extended('{\"id\": 71}', pg_catalog.hashtext('t_c_cached')) AND schema_name = 'public' AND table_name = 't_c_cached' AND record_id = '{\"id\": 71}'" | grep '^#'
q -c "TRUNCATE h"

mapfile -t tables < <(cut -d'|' -f1 <<<"$setup")
for t in "${tables[@]}"; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" > "${t}_1.sql"
  printf '\\set id :client_id * 25000 + random(1, 24900)\nUPDATE public.t_%s SET v = v + 1 WHERE id BETWEEN :id AND :id + 99;\n' "$t" > "${t}_100.sql"
done
workloads=(); for t in "${tables[@]}"; do workloads+=("${t}_1" "${t}_100"); done
declare -A TPS CPU DIFF
for _ in $(seq "$rounds"); do
  for w in "${workloads[@]}"; do
    read -r tps cpu tx < <(measure "$w.sql" "$seconds" "$clients")
    TPS[$w]+="$tps "; CPU[$w]+="$cpu "
    # Every committed UPDATE left one event per row, and every index has every event.
    if [ "${w%%_*}" = none ]; then expected=0; else expected=$((tx * ${w##*_})); fi
    rows=$(psql "$U" -XAtc "SELECT count(*) FROM h")
    DIFF[$w]+="$((rows - expected)) "
    amcheck >/dev/null
    q -c "TRUNCATE h" -c "VACUUM ANALYZE h" -c CHECKPOINT
  done
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as postgres, median of $rounds x ${seconds}s"
echo "# after every workload: amcheck (heapallindexed) passed on every btree index; last column: history rows"
echo "# minus committed UPDATEs x rows, by round"
printf '%-15s %5s %9s %18s %18s   %s | %s | %s\n' workload rows tps "server CPU us/tx" "CPU us/row" "tps by round" "CPU by round" "rows - expected"
for w in "${workloads[@]}"; do
  m=$(echo "${TPS[$w]}" | med); c=$(echo "${CPU[$w]}" | med); n=${w##*_}
  awk -v w="$w" -v n="$n" -v m="$m" -v c="$c" -v rt="${TPS[$w]}" -v rc="${CPU[$w]}" -v rd="${DIFF[$w]}" \
    'BEGIN { printf "%-15s %5d %9.0f %18.2f %18.2f   %s| %s| %s\n", w, n, m, c, c / n, rt, rc, rd }'
done
echo "# server log lines with WARNING or leak: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c -i -E 'warning|leak' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|leak' || true; } | head -20 | sed 's/^/#   /'
