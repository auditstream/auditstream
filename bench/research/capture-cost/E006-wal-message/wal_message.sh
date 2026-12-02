#!/usr/bin/env bash
# E006: what writing the event to the WAL as a transactional logical message costs, against inserting
# it into a clone of auditstream.changes. The history would then be built from the WAL by a consumer
# (logical decoding), outside the writing transaction.
#
# Usage: CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <this dir> <label> memory ./wal_message.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}
rounds=${1:-5}; seconds=${2:-8}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
[ "$(psql "$U" -XAtc 'SHOW wal_level')" = logical ] || { echo "wal_level must be logical" >&2; exit 2; }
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
SQL
for m in 0 1 2 3; do
  q -c "CREATE TABLE h_p$m PARTITION OF h FOR VALUES FROM (date_trunc('month', now() AT TIME ZONE 'UTC') + interval '$m month') TO (date_trunc('month', now() AT TIME ZONE 'UTC') + interval '$((m + 1)) month')"
done
q -c "CREATE TABLE h_default PARTITION OF h DEFAULT" -c "CREATE INDEX ON h USING brin (occurred_at) WITH (autosummarize = on)" \
  -c "CREATE INDEX ON h (xact_id, id)" \
  -c "CREATE INDEX ON h ((pg_catalog.jsonb_hash_extended(record_id, pg_catalog.hashtext(table_name))), schema_name) WHERE record_id IS NOT NULL"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
variants=(none heap_row msg_row msg_stmt msg_stmt_one)
for v in "${variants[@]}"; do
  q -c "CREATE TABLE public.t_$v ($cols)" -c "INSERT INTO public.t_$v (id) SELECT g FROM generate_series(1, 100000) g"
done
# The message carries what the history row would hold; the consumer adds id, event_id and the times.
q <<'SQL'
CREATE FUNCTION heap_row() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO h (source, schema_name, table_name, table_oid, op, record_id, before, after, changed,
                 actor, context, actor_source, db_user, schema_version)
  VALUES ('db', TG_TABLE_SCHEMA, TG_TABLE_NAME, TG_RELID, 'UPDATE', pg_catalog.jsonb_build_object('id', NEW.id),
          pg_catalog.to_jsonb(OLD), pg_catalog.to_jsonb(NEW), ARRAY['v'], NULL, NULL, NULL, session_user, 1);
  RETURN NULL;
END $$;
CREATE TRIGGER t AFTER UPDATE ON public.t_heap_row FOR EACH ROW EXECUTE FUNCTION heap_row();
CREATE FUNCTION msg_row() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  PERFORM pg_catalog.pg_logical_emit_message(true, 'auditstream', pg_catalog.jsonb_build_object(
    'schema_name', TG_TABLE_SCHEMA, 'table_name', TG_TABLE_NAME, 'table_oid', TG_RELID, 'op', 'UPDATE',
    'record_id', pg_catalog.jsonb_build_object('id', NEW.id), 'before', pg_catalog.to_jsonb(OLD),
    'after', pg_catalog.to_jsonb(NEW), 'changed', ARRAY['v'], 'db_user', session_user)::text);
  RETURN NULL;
END $$;
CREATE TRIGGER t AFTER UPDATE ON public.t_msg_row FOR EACH ROW EXECUTE FUNCTION msg_row();
-- One message per row, from the transition tables.
CREATE FUNCTION msg_stmt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  PERFORM pg_catalog.pg_logical_emit_message(true, 'auditstream', pg_catalog.jsonb_build_object(
    'schema_name', TG_TABLE_SCHEMA, 'table_name', TG_TABLE_NAME, 'table_oid', TG_RELID, 'op', 'UPDATE',
    'record_id', pg_catalog.jsonb_build_object('id', n.id), 'before', pg_catalog.to_jsonb(o.*),
    'after', pg_catalog.to_jsonb(n.*), 'changed', ARRAY['v'], 'db_user', session_user)::text)
    FROM new_rows n JOIN old_rows o USING (id);
  RETURN NULL;
END $$;
CREATE TRIGGER t AFTER UPDATE ON public.t_msg_stmt REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
  FOR EACH STATEMENT EXECUTE FUNCTION msg_stmt();
-- One message per statement, holding all its rows.
CREATE FUNCTION msg_stmt_one() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  PERFORM pg_catalog.pg_logical_emit_message(true, 'auditstream', pg_catalog.jsonb_build_object(
    'schema_name', TG_TABLE_SCHEMA, 'table_name', TG_TABLE_NAME, 'table_oid', TG_RELID, 'op', 'UPDATE',
    'db_user', session_user, 'rows', (SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object(
      'record_id', pg_catalog.jsonb_build_object('id', n.id), 'before', pg_catalog.to_jsonb(o.*),
      'after', pg_catalog.to_jsonb(n.*), 'changed', ARRAY['v']))
      FROM new_rows n JOIN old_rows o USING (id)))::text);
  RETURN NULL;
END $$;
CREATE TRIGGER t AFTER UPDATE ON public.t_msg_stmt_one REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
  FOR EACH STATEMENT EXECUTE FUNCTION msg_stmt_one();
SQL
q -c "VACUUM ANALYZE" -c CHECKPOINT

# Correctness of the transport: a rolled-back transaction leaves no message, a committed one leaves its
# message, decoded in commit order.
q -c "SELECT pg_create_logical_replication_slot('check', 'test_decoding')" >/dev/null
psql "$U" -qX -v ON_ERROR_STOP=1 <<'SQL'
BEGIN; UPDATE public.t_msg_row SET v = v + 1 WHERE id = 1; ROLLBACK;
BEGIN; UPDATE public.t_msg_row SET v = v + 1 WHERE id = 2; COMMIT;
BEGIN; UPDATE public.t_msg_stmt SET v = v + 1 WHERE id BETWEEN 1 AND 3; COMMIT;
BEGIN; UPDATE public.t_msg_stmt_one SET v = v + 1 WHERE id BETWEEN 1 AND 3; COMMIT;
SQL
# Logical decoding reads only flushed WAL; with synchronous_commit=off the commits above may not be
# flushed yet, so flush before reading.
q -c "SELECT pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
echo "# decoded messages after 1 rolled-back and 3 committed transactions:"
psql "$U" -XAt -c "SELECT data FROM pg_logical_slot_get_changes('check', NULL, NULL) WHERE data LIKE 'message:%'" \
  | sed -E 's/content:(.{0,90}).*/content:\1.../; s/^/#   /'
q -c "SELECT pg_drop_replication_slot('check')" >/dev/null

: > workloads
for v in "${variants[@]}"; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$v" > "${v}_1.sql"; echo "${v}_1 1" >> workloads
  printf '\\set id :client_id * 25000 + random(1, 24900)\nUPDATE public.t_%s SET v = v + 1 WHERE id BETWEEN :id AND :id + 99;\n' "$v" > "${v}_100.sql"; echo "${v}_100 100" >> workloads
done
declare -A TPS CPU
for _ in $(seq "$rounds"); do
  while read -r name rows; do
    read -r tps cpu _ < <(measure "$name.sql" "$seconds" "$clients")
    TPS[$name]+="$tps "; CPU[$name]+="$cpu "
    q -c "TRUNCATE h" -c "VACUUM ANALYZE" -c CHECKPOINT
  done < workloads
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), wal_level=$(psql "$U" -XAtc 'SHOW wal_level'), $clients clients as postgres, median of $rounds x ${seconds}s"
printf '%-16s %5s %9s %18s %18s   %s | %s\n' workload rows tps "server CPU us/tx" "server CPU us/row" "tps by round" "CPU by round"
while read -r name rows; do
  m=$(echo "${TPS[$name]}" | med); c=$(echo "${CPU[$name]}" | med)
  awk -v n="$name" -v r="$rows" -v m="$m" -v c="$c" -v rt="${TPS[$name]}" -v rc="${CPU[$name]}" \
    'BEGIN { printf "%-16s %5d %9.0f %18.2f %18.2f   %s| %s\n", n, r, m, c, c / r, rt, rc }'
done < workloads
