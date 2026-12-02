#!/usr/bin/env bash
# Splits the cost that capture adds to a single-row UPDATE into its parts: firing a trigger, running
# PL/pgSQL, building the row images, inserting into a partitioned table with the history indexes,
# and the generated capture with and without an actor in a comment. Rounds are interleaved.
#
# Usage: lib/run.sh <this dir> <label> memory ./capture_cost.sh [rounds] [seconds]
#   (DATABASE_URL, CAPTURE_COST_CONTAINER and AUDITSTREAM_BIN come from lib/run.sh.)
# Reports, per variant, the median tps and the median CPU the server spends per UPDATE (lib/measure.sh),
# and both over the table without a trigger.
set -euo pipefail
U=${DATABASE_URL:?an empty database}
BIN=${AUDITSTREAM_BIN:?the auditstream CLI}
rounds=${1:-3}; seconds=${2:-8}; clients=4
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$(cd "$(dirname "$0")" && pwd)/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
variants=(t_base t_c_trig t_pl_empty t_pl_json t_pl_insert t_pl_json_insert t_pl_json_part t_as_plain t_as_comment)
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in "${variants[@]}"; do
  q -c "CREATE TABLE public.$t ($cols)" -c "INSERT INTO public.$t (id) SELECT g FROM generate_series(1, 10000) g"
done
q <<'SQL'
-- A C trigger that ships with PostgreSQL: the cost of firing a trigger at all.
CREATE TRIGGER c BEFORE UPDATE ON public.t_c_trig FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger();
CREATE FUNCTION pl_empty() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
CREATE TRIGGER p AFTER UPDATE ON public.t_pl_empty FOR EACH ROW EXECUTE FUNCTION pl_empty();
CREATE FUNCTION pl_json() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM to_jsonb(OLD), to_jsonb(NEW); RETURN NULL; END $$;
CREATE TRIGGER p AFTER UPDATE ON public.t_pl_json FOR EACH ROW EXECUTE FUNCTION pl_json();
CREATE TABLE sink_small (id bigint GENERATED ALWAYS AS IDENTITY, x int);
CREATE FUNCTION pl_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO sink_small (x) VALUES (NEW.id); RETURN NULL; END $$;
CREATE TRIGGER p AFTER UPDATE ON public.t_pl_insert FOR EACH ROW EXECUTE FUNCTION pl_insert();
CREATE TABLE sink_json (id bigint GENERATED ALWAYS AS IDENTITY, before jsonb, after jsonb);
CREATE FUNCTION pl_json_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO sink_json (before, after) VALUES (to_jsonb(OLD), to_jsonb(NEW)); RETURN NULL; END $$;
CREATE TRIGGER p AFTER UPDATE ON public.t_pl_json_insert FOR EACH ROW EXECUTE FUNCTION pl_json_insert();
-- Both images into a monthly-partitioned table with the three indexes of auditstream.changes.
CREATE TABLE sink_part (id bigint GENERATED ALWAYS AS IDENTITY, occurred_at timestamptz NOT NULL DEFAULT clock_timestamp(),
  xact_id xid8 NOT NULL DEFAULT pg_current_xact_id(), table_name text, schema_name text, record_id jsonb, before jsonb, after jsonb,
  PRIMARY KEY (id, occurred_at)) PARTITION BY RANGE (occurred_at);
CREATE TABLE sink_part_all PARTITION OF sink_part FOR VALUES FROM ('2000-01-01') TO ('2100-01-01');
CREATE INDEX ON sink_part USING brin (occurred_at);
CREATE INDEX ON sink_part (xact_id, id);
CREATE INDEX ON sink_part ((jsonb_hash_extended(record_id, hashtext(table_name))), schema_name) WHERE record_id IS NOT NULL;
CREATE FUNCTION pl_json_part() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
  INSERT INTO sink_part (table_name, schema_name, record_id, before, after)
  VALUES (TG_TABLE_NAME, TG_TABLE_SCHEMA, jsonb_build_object('id', NEW.id), to_jsonb(OLD), to_jsonb(NEW)); RETURN NULL; END $$;
CREATE TRIGGER p AFTER UPDATE ON public.t_pl_json_part FOR EACH ROW EXECUTE FUNCTION pl_json_part();
SQL
"$BIN" --database-url "$U" init --migrations sql --table public.t_as_plain --table public.t_as_comment >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
q -c "VACUUM ANALYZE" -c CHECKPOINT
for t in "${variants[@]}"; do
  comment=""; [ "$t" = t_as_comment ] && comment=" /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'*/"
  printf '\\set id random(1, 10000)\nUPDATE public.%s SET v = v + 1 WHERE id = :id%s;\n' "$t" "$comment" > "$t.sql"
done
declare -A TPS CPU
for _ in $(seq "$rounds"); do
  for t in "${variants[@]}"; do
    read -r tps cpu _ < <(measure "$t.sql" "$seconds" "$clients")
    TPS[$t]+="$tps "; CPU[$t]+="$cpu "
  done
  q -c "TRUNCATE sink_small, sink_json, sink_part, auditstream.changes" -c "VACUUM ANALYZE" -c CHECKPOINT
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
base_tps=$(echo "${TPS[t_base]}" | med); base_cpu=$(echo "${CPU[t_base]}" | med)
echo "# $("$BIN" --version), $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients, median of $rounds x ${seconds}s"
printf '%-18s %9s %14s %18s %22s   %s | %s\n' variant tps "latency +us" "server CPU us/tx" "server CPU +us/tx" "tps by round" "CPU by round"
for t in "${variants[@]}"; do
  m=$(echo "${TPS[$t]}" | med); c=$(echo "${CPU[$t]}" | med)
  awk -v t="$t" -v m="$m" -v b="$base_tps" -v c="$c" -v bc="$base_cpu" -v n="$clients" -v r="${TPS[$t]}" -v rc="${CPU[$t]}" \
    'BEGIN { printf "%-18s %9.0f %14.2f %18.2f %22.2f   %s| %s\n", t, m, n * 1e6 / m - n * 1e6 / b, c, c - bc, r, rc }'
done
