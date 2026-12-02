#!/usr/bin/env bash
# E005: is the cost of the history INSERT per statement (executor start, check and index expressions
# prepared again) rather than per row? The same events written by a row-level trigger (one INSERT per
# row) and by a statement-level trigger (one INSERT ... SELECT from the transition tables), into a clone
# of auditstream.changes with and without its checks, for 1-row and 100-row UPDATEs.
#
# Usage: CAPTURE_COST_TMPFS=12g lib/run.sh <this dir> <label> memory ./batch_insert.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}
rounds=${1:-5}; seconds=${2:-8}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
columns="
  id bigint GENERATED ALWAYS AS IDENTITY,
  event_id uuid NOT NULL DEFAULT pg_catalog.gen_random_uuid(),
  occurred_at timestamptz NOT NULL DEFAULT pg_catalog.clock_timestamp(),
  xact_id xid8 NOT NULL DEFAULT pg_catalog.pg_current_xact_id(),
  source text NOT NULL DEFAULT 'db',
  schema_name text, table_name text, table_oid oid, op text NOT NULL,
  record_id jsonb, before jsonb, after jsonb, changed text[], actor jsonb, context jsonb, actor_source text,
  db_user text NOT NULL DEFAULT session_user,
  schema_version smallint NOT NULL DEFAULT 1,
  PRIMARY KEY (id, occurred_at)"
checks="
  , CONSTRAINT source_check CHECK (source = ANY (ARRAY['db', 'app'])),
  CONSTRAINT actor_source_check CHECK (actor_source IS NULL OR actor_source = ANY (ARRAY['set_config', 'comment', 'jwt', 'invalid'])),
  CONSTRAINT schema_version_check CHECK (schema_version >= 1)"
for h in chk nochk; do
  extra=""; [ $h = chk ] && extra=$checks
  q -c "CREATE TABLE h_$h ($columns $extra) PARTITION BY RANGE (occurred_at)"
  for m in 0 1 2 3; do
    q -c "CREATE TABLE h_${h}_p$m PARTITION OF h_$h FOR VALUES FROM (date_trunc('month', now() AT TIME ZONE 'UTC') + interval '$m month') TO (date_trunc('month', now() AT TIME ZONE 'UTC') + interval '$((m + 1)) month')"
  done
  q -c "CREATE TABLE h_${h}_default PARTITION OF h_$h DEFAULT" \
    -c "CREATE INDEX ON h_$h USING brin (occurred_at) WITH (autosummarize = on)" \
    -c "CREATE INDEX ON h_$h (xact_id, id)" \
    -c "CREATE INDEX ON h_$h ((pg_catalog.jsonb_hash_extended(record_id, pg_catalog.hashtext(table_name))), schema_name) WHERE record_id IS NOT NULL"
done
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
variants=(none row_chk row_nochk stmt_chk stmt_nochk)
for v in "${variants[@]}"; do
  q -c "CREATE TABLE public.t_$v ($cols)" -c "INSERT INTO public.t_$v (id) SELECT g FROM generate_series(1, 100000) g"
done
for h in chk nochk; do
  q <<SQL
CREATE FUNCTION row_$h() RETURNS trigger LANGUAGE plpgsql AS \$\$
BEGIN
  INSERT INTO h_$h (source, schema_name, table_name, table_oid, op, record_id, before, after, changed,
                    actor, context, actor_source, db_user, schema_version)
  VALUES ('db', TG_TABLE_SCHEMA, TG_TABLE_NAME, TG_RELID, 'UPDATE', pg_catalog.jsonb_build_object('id', NEW.id),
          pg_catalog.to_jsonb(OLD), pg_catalog.to_jsonb(NEW), ARRAY['v'], NULL, NULL, NULL, session_user, 1);
  RETURN NULL;
END \$\$;
CREATE TRIGGER t AFTER UPDATE ON public.t_row_$h FOR EACH ROW EXECUTE FUNCTION row_$h();
CREATE FUNCTION stmt_$h() RETURNS trigger LANGUAGE plpgsql AS \$\$
BEGIN
  INSERT INTO h_$h (source, schema_name, table_name, table_oid, op, record_id, before, after, changed,
                    actor, context, actor_source, db_user, schema_version)
  SELECT 'db', TG_TABLE_SCHEMA, TG_TABLE_NAME, TG_RELID, 'UPDATE', pg_catalog.jsonb_build_object('id', n.id),
         pg_catalog.to_jsonb(o.*), pg_catalog.to_jsonb(n.*), ARRAY['v'], NULL, NULL, NULL, session_user, 1
    FROM new_rows n JOIN old_rows o USING (id);
  RETURN NULL;
END \$\$;
CREATE TRIGGER t AFTER UPDATE ON public.t_stmt_$h REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
  FOR EACH STATEMENT EXECUTE FUNCTION stmt_$h();
SQL
done
q -c "VACUUM ANALYZE" -c CHECKPOINT
# Setup check: each 100-row UPDATE records 100 events (none: 0).
for v in "${variants[@]}"; do q -c "UPDATE public.t_$v SET v = v + 1 WHERE id BETWEEN 1 AND 100"; done
echo "# events per 100-row UPDATE: $(psql "$U" -XAtc "SELECT 'chk ' || (SELECT count(*) FROM h_chk) || ', nochk ' || (SELECT count(*) FROM h_nochk)") (row and stmt variants together: expected 200 each)"
q -c "TRUNCATE h_chk, h_nochk"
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
    # A 100-row workload writes millions of events in one run: empty the history after each workload,
    # or the tmpfs fills (run of 2026-12-02T07:53).
    q -c "TRUNCATE h_chk, h_nochk" -c "VACUUM ANALYZE" -c CHECKPOINT
  done < workloads
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as postgres, median of $rounds x ${seconds}s"
printf '%-16s %5s %9s %18s %18s   %s | %s\n' workload rows tps "server CPU us/tx" "server CPU us/row" "tps by round" "CPU by round"
while read -r name rows; do
  m=$(echo "${TPS[$name]}" | med); c=$(echo "${CPU[$name]}" | med)
  awk -v n="$name" -v r="$rows" -v m="$m" -v c="$c" -v rt="${TPS[$name]}" -v rc="${CPU[$name]}" \
    'BEGIN { printf "%-16s %5d %9.0f %18.2f %18.2f   %s| %s\n", n, r, m, c, c / r, rt, rc }'
done < workloads
