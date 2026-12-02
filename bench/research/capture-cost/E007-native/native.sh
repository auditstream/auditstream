#!/usr/bin/env bash
# E007: each part of capture in C (ext/) against the same part in PL/pgSQL, on a single-row UPDATE.
#
# Usage: CAPTURE_COST_IMAGE=auditstream-research-native:19 CAPTURE_COST_PG_ARGS="-c wal_level=logical" \
#          lib/run.sh <this dir> <label> memory ./native.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-5}; seconds=${2:-8}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
q -c "CREATE EXTENSION auditstream_research"
# capture() as generated, for its actor resolution.
q -c "CREATE TABLE public.gen (id int PRIMARY KEY)"
"$BIN" --database-url "$U" init --migrations sql --table public.gen >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
psql "$U" -XAtc "SELECT pg_catalog.pg_get_functiondef('auditstream.capture()'::regprocedure)" > capture.sql
python3 "$here/actor_only.py" capture.sql | q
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
CREATE FUNCTION pl_empty() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
CREATE FUNCTION pl_msg() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  PERFORM pg_catalog.pg_logical_emit_message(true, 'auditstream', pg_catalog.jsonb_build_object(
    'schema_name', TG_TABLE_SCHEMA, 'table_name', TG_TABLE_NAME, 'table_oid', TG_RELID, 'op', 'UPDATE',
    'record_id', pg_catalog.jsonb_build_object('id', NEW.id), 'before', pg_catalog.to_jsonb(OLD),
    'after', pg_catalog.to_jsonb(NEW))::text);
  RETURN NULL;
END $$;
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
pl_empty|pl_empty()
c_empty|rx_empty()
pl_actor|pl_actor_only()
pl_actor_check|pl_actor_check()
c_actor|rx_actor()
pl_msg|pl_msg()
c_msg|rx_msg('id')
pl_insert|pl_insert()
c_insert|rx_insert('id', 'h')"
while IFS='|' read -r t f; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g"
  [ -n "$f" ] && q -c "CREATE TRIGGER t AFTER UPDATE ON public.t_$t FOR EACH ROW EXECUTE FUNCTION $f"
done <<<"$setup"
q -c "VACUUM ANALYZE" -c CHECKPOINT

# Setup checks: the C and PL/pgSQL versions of each part give the same result.
comment=" /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'*/"
bad=" /*auditstream='eyJ0eXBlIjoiaGFja2VyIiwiaWQiOiJ4In0'*/"
echo "# actor read from the comment (C | PL/pgSQL):"
for c in "$comment" "$bad" ""; do
  c_actor=$(psql "$U" -XAt -c "UPDATE public.t_c_actor SET v = v + 1 WHERE id = 1$c" -c "SELECT rx_last_actor()" | tail -1)
  pl_actor=$(psql "$U" -XAt -c "BEGIN" -c "UPDATE public.t_pl_actor_check SET v = v + 1 WHERE id = 1$c" -c "SELECT current_setting('rx.actor')" -c "COMMIT" | sed -n 3p)
  echo "#   ${c:- (no comment)}: ${c_actor:-none} | ${pl_actor}"
done
q -c "SELECT pg_create_logical_replication_slot('check', 'test_decoding')" >/dev/null
q -c "UPDATE public.t_c_msg SET v = v + 1 WHERE id = 7" -c "UPDATE public.t_pl_msg SET v = v + 1 WHERE id = 7"
q -c "SELECT pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
echo "# events in the WAL (C, then PL/pgSQL), the same once parsed as jsonb:"
psql "$U" -XAt -c "WITH m AS (SELECT row_number() OVER () AS n, substr(data, strpos(data, 'content:') + 8)::jsonb - 'table_name' - 'table_oid' AS j
    FROM pg_logical_slot_get_changes('check', NULL, NULL) WHERE data LIKE 'message: transactional: 1%')
  SELECT '#   ' || count(*) || ' messages, equal: ' || ((SELECT j FROM m WHERE n = 1) = (SELECT j FROM m WHERE n = 2)) FROM m"
q -c "SELECT pg_drop_replication_slot('check')" >/dev/null
q -c "UPDATE public.t_c_insert SET v = v + 1 WHERE id = 9" -c "UPDATE public.t_pl_insert SET v = v + 1 WHERE id = 9"
echo "# history rows (C, then PL/pgSQL), the same apart from table and ids:"
psql "$U" -XAt -c "SELECT '#   ' || count(*) || ' rows, equal: ' || (count(DISTINCT (record_id, before, after, changed, op, db_user)) = 1) FROM h"
q -c "TRUNCATE h"

while IFS='|' read -r t f; do
  c=""; case $t in *actor) c=$comment ;; esac
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%s;\n' "$t" "$c" > "$t.sql"
done <<<"$setup"
mapfile -t tables < <(cut -d'|' -f1 <<<"$setup" | grep -v '^pl_actor_check$')
declare -A TPS CPU
for _ in $(seq "$rounds"); do
  for t in "${tables[@]}"; do
    read -r tps cpu _ < <(measure "$t.sql" "$seconds" "$clients")
    TPS[$t]+="$tps "; CPU[$t]+="$cpu "
  done
  q -c "TRUNCATE h" -c "VACUUM ANALYZE" -c CHECKPOINT
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
base=$(echo "${CPU[none]}" | med)
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), wal_level=$(psql "$U" -XAtc 'SHOW wal_level'), $clients clients as postgres, median of $rounds x ${seconds}s"
printf '%-10s %9s %18s %20s   %s | %s\n' table tps "server CPU us/tx" "over none (us/tx)" "tps by round" "CPU by round"
for t in "${tables[@]}"; do
  m=$(echo "${TPS[$t]}" | med); c=$(echo "${CPU[$t]}" | med)
  awk -v t="$t" -v m="$m" -v c="$c" -v b="$base" -v rt="${TPS[$t]}" -v rc="${CPU[$t]}" \
    'BEGIN { printf "%-10s %9.0f %18.2f %20.2f   %s| %s\n", t, m, c, c - b, rt, rc }'
done
