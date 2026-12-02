#!/usr/bin/env bash
# E002: removes one part of auditstream.capture() at a time and measures what each part costs on a
# single-row UPDATE, without and with an actor in a SQL comment. pgbench runs as an application role
# (not a superuser, which skips permission checks), as in production.
#
# Usage: lib/run.sh <this dir> <label> memory ./ablation.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-5}; seconds=${2:-8}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}

variants=(real copy no_set_path no_actor no_changed no_args no_insert return_at_once)
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
q -c "CREATE ROLE app LOGIN PASSWORD 'app'"
for v in "${variants[@]}"; do
  q -c "CREATE TABLE public.t_$v ($cols)" -c "INSERT INTO public.t_$v (id) SELECT g FROM generate_series(1, 10000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$v TO app"
done
# The real capture on t_real, installed as a user would.
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
owner=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_userbyid(proowner) FROM pg_catalog.pg_proc WHERE oid = 'auditstream.capture()'::regprocedure")
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# owner role: $owner, trigger arguments: $args"
# The variants, owned by the same owner role as the real function, so they run with the same rights.
psql "$U" -XAtc "SELECT pg_catalog.pg_get_functiondef('auditstream.capture()'::regprocedure)" > capture.sql
python3 "$here/transform.py" capture.sql variants >/dev/null
q -c "CREATE SCHEMA ablate AUTHORIZATION \"$owner\""
for v in "${variants[@]:1}"; do
  { echo "SET ROLE \"$owner\";"; cat "variants/$v.sql"; echo ";"; echo "RESET ROLE;"; } | q
  q -c "CREATE TRIGGER ablate_update AFTER UPDATE ON public.t_$v FOR EACH ROW EXECUTE FUNCTION ablate.$v$args"
done
q -c "VACUUM ANALYZE" -c CHECKPOINT

# Correctness of the setup: what one UPDATE of each table records, with and without an actor.
comment=" /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'*/"
for v in "${variants[@]}"; do
  psql "$APP_URL" -qX -v ON_ERROR_STOP=1 -c "UPDATE public.t_$v SET v = v + 1 WHERE id = 1" -c "UPDATE public.t_$v SET v = v + 1 WHERE id = 2$comment"
done
echo "# events recorded by one UPDATE without and one with an actor, per table:"
list=$(printf "'%s'," "${variants[@]}"); list=${list%,}
psql "$U" -XAt -F' ' -c "SELECT t.v, count(c.*) FILTER (WHERE c.actor IS NULL), count(c.*) FILTER (WHERE c.actor->>'id' = 'usr_42'),
    coalesce(string_agg(DISTINCT array_to_string(c.changed, ','), ';'), '-')
  FROM unnest(ARRAY[$list]) AS t(v)
  LEFT JOIN auditstream.changes c ON c.table_name = 't_' || t.v GROUP BY t.v ORDER BY t.v" | sed 's/^/#   /'
q -c "TRUNCATE auditstream.changes"

for v in "${variants[@]}"; do
  printf '\\set id random(1, 10000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$v" > "$v.plain.sql"
  printf '\\set id random(1, 10000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%s;\n' "$v" "$comment" > "$v.comment.sql"
done
declare -A TPS CPU
for _ in $(seq "$rounds"); do
  for w in plain comment; do
    for v in "${variants[@]}"; do
      read -r tps cpu _ < <(DATABASE_URL=$APP_URL measure "$v.$w.sql" "$seconds" "$clients")
      TPS[$v.$w]+="$tps "; CPU[$v.$w]+="$cpu "
    done
  done
  q -c "TRUNCATE auditstream.changes" -c "VACUUM ANALYZE" -c CHECKPOINT
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $("$BIN" --version), $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as role app, median of $rounds x ${seconds}s"
for w in plain comment; do
  echo "## workload: $w"
  real=$(echo "${CPU[real.$w]}" | med)
  printf '%-16s %9s %18s %22s   %s | %s\n' variant tps "server CPU us/tx" "saved vs real (us/tx)" "tps by round" "CPU by round"
  for v in "${variants[@]}"; do
    m=$(echo "${TPS[$v.$w]}" | med); c=$(echo "${CPU[$v.$w]}" | med)
    awk -v v="$v" -v m="$m" -v c="$c" -v r="$real" -v rt="${TPS[$v.$w]}" -v rc="${CPU[$v.$w]}" \
      'BEGIN { printf "%-16s %9.0f %18.2f %22.2f   %s| %s\n", v, m, c, r - c, rt, rc }'
  done
done
