#!/usr/bin/env bash
# E003: what each feature of auditstream.changes costs on an insert. Clones of the table, each without
# one feature, receive the same row from the same trigger on a single-row UPDATE.
#
# Usage: lib/run.sh <this dir> <label> memory ./history_insert.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}
rounds=${1:-5}; seconds=${2:-8}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }

# The definition of auditstream.changes, as the generated migration creates it.
columns="
  id bigint GENERATED ALWAYS AS IDENTITY,
  event_id uuid NOT NULL DEFAULT pg_catalog.gen_random_uuid(),
  occurred_at timestamptz NOT NULL DEFAULT pg_catalog.clock_timestamp(),
  xact_id xid8 NOT NULL DEFAULT pg_catalog.pg_current_xact_id(),
  source text NOT NULL DEFAULT 'db',
  schema_name text, table_name text, table_oid oid, op text NOT NULL,
  record_id jsonb, before jsonb, after jsonb, changed text[], actor jsonb, context jsonb, actor_source text,
  db_user text NOT NULL DEFAULT session_user,
  schema_version smallint NOT NULL DEFAULT 1"
checks="
  CONSTRAINT source_check CHECK (source = ANY (ARRAY['db', 'app'])),
  CONSTRAINT actor_source_check CHECK (actor_source IS NULL OR actor_source = ANY (ARRAY['set_config', 'comment', 'jwt', 'invalid'])),
  CONSTRAINT schema_version_check CHECK (schema_version >= 1)"
partitions() { # table: the current month, the next three and a default, as the migration creates them
  for m in 0 1 2 3; do
    q -c "CREATE TABLE $1_p$m PARTITION OF $1 FOR VALUES FROM (date_trunc('month', now() AT TIME ZONE 'UTC') + interval '$m month') TO (date_trunc('month', now() AT TIME ZONE 'UTC') + interval '$((m + 1)) month')"
  done
  q -c "CREATE TABLE $1_default PARTITION OF $1 DEFAULT"
}
indexes() { # table, which of brin xact record to create
  [[ $2 == *brin* ]] && q -c "CREATE INDEX ON $1 USING brin (occurred_at) WITH (autosummarize = on)"
  [[ $2 == *xact* ]] && q -c "CREATE INDEX ON $1 (xact_id, id)"
  [[ $2 == *record* ]] && q -c "CREATE INDEX ON $1 ((pg_catalog.jsonb_hash_extended(record_id, pg_catalog.hashtext(table_name))), schema_name) WHERE record_id IS NOT NULL"
  return 0
}
mk() { # name, column list, constraints, partitioned (yes/no), indexes, primary key (yes/no)
  local name=$1 cols=$2 cons=$3 part=$4 idx=$5 pk=$6 extra=""
  [ "$pk" = yes ] && extra=", PRIMARY KEY (id, occurred_at)"
  [ -n "$cons" ] && extra="$extra, $cons"
  if [ "$part" = yes ]; then
    q -c "CREATE TABLE h_$name ($cols$extra) PARTITION BY RANGE (occurred_at)"; partitions "h_$name"
  else
    q -c "CREATE TABLE h_$name ($cols$extra)"
  fi
  indexes "h_$name" "$idx"
}
fixed_uuid=${columns/"DEFAULT pg_catalog.gen_random_uuid()"/"DEFAULT '00000000-0000-4000-8000-000000000000'::uuid"}
mk full          "$columns"    "$checks" yes "brin xact record" yes
mk no_uuid       "$fixed_uuid" "$checks" yes "brin xact record" yes
mk no_checks     "$columns"    ""        yes "brin xact record" yes
mk no_brin       "$columns"    "$checks" yes "xact record"      yes
mk no_xact_idx   "$columns"    "$checks" yes "brin record"      yes
mk no_record_idx "$columns"    "$checks" yes "brin xact"        yes
mk no_pkey       "$columns"    "$checks" yes "brin xact record" no
mk unpartitioned "$columns"    "$checks" no  "brin xact record" yes
mk bare          "$columns"    ""        no  ""                 no
variants=(full no_uuid no_checks no_brin no_xact_idx no_record_idx no_pkey unpartitioned bare)

cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for v in "${variants[@]}" none; do
  q -c "CREATE TABLE public.t_$v ($cols)" -c "INSERT INTO public.t_$v (id) SELECT g FROM generate_series(1, 10000) g"
done
# One trigger function per clone, inserting what capture() inserts for an UPDATE without an actor.
for v in "${variants[@]}"; do
  q <<SQL
CREATE FUNCTION ins_$v() RETURNS trigger LANGUAGE plpgsql AS \$\$
BEGIN
  INSERT INTO h_$v (source, schema_name, table_name, table_oid, op, record_id, before, after, changed,
                    actor, context, actor_source, db_user, schema_version)
  VALUES ('db', TG_TABLE_SCHEMA, TG_TABLE_NAME, TG_RELID, 'UPDATE', pg_catalog.jsonb_build_object('id', NEW.id),
          pg_catalog.to_jsonb(OLD), pg_catalog.to_jsonb(NEW), ARRAY['v'], NULL, NULL, NULL, session_user, 1);
  RETURN NULL;
END \$\$;
CREATE TRIGGER ins AFTER UPDATE ON public.t_$v FOR EACH ROW EXECUTE FUNCTION ins_$v();
SQL
done
variants+=(none)
q -c "VACUUM ANALYZE" -c CHECKPOINT
for v in "${variants[@]}"; do
  printf '\\set id random(1, 10000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$v" > "$v.sql"
done
declare -A TPS CPU
for _ in $(seq "$rounds"); do
  for v in "${variants[@]}"; do
    read -r tps cpu _ < <(measure "$v.sql" "$seconds" "$clients")
    TPS[$v]+="$tps "; CPU[$v]+="$cpu "
  done
  for v in "${variants[@]::${#variants[@]}-1}"; do q -c "TRUNCATE h_$v"; done
  q -c "VACUUM ANALYZE" -c CHECKPOINT
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as postgres, median of $rounds x ${seconds}s"
full=$(echo "${CPU[full]}" | med)
printf '%-14s %9s %18s %22s   %s | %s\n' variant tps "server CPU us/tx" "saved vs full (us/tx)" "tps by round" "CPU by round"
for v in "${variants[@]}"; do
  m=$(echo "${TPS[$v]}" | med); c=$(echo "${CPU[$v]}" | med)
  awk -v v="$v" -v m="$m" -v c="$c" -v f="$full" -v rt="${TPS[$v]}" -v rc="${CPU[$v]}" \
    'BEGIN { printf "%-14s %9.0f %18.2f %22.2f   %s| %s\n", v, m, c, f - c, rt, rc }'
done
