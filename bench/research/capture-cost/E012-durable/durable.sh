#!/usr/bin/env bash
# E012: the capture paths with durable commits (data on a Docker volume on NVMe, fsync and
# synchronous_commit on), with 4 and 32 clients: no trigger, capture(), rx_capture(), rx_capture_msg().
# The WAL route's consumer is not run here (E010 measures it); the slot is advanced after each workload.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-native:19-e010 \
#          CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <this dir> <label> disk ./durable.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-5}; seconds=${2:-8}
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
[ "$(psql "$U" -XAtc 'SHOW wal_level')" = logical ] || { echo "needs wal_level=logical"; exit 1; }
echo "# fsync=$(psql "$U" -XAtc 'SHOW fsync'), synchronous_commit=$(psql "$U" -XAtc 'SHOW synchronous_commit'), full_page_writes=$(psql "$U" -XAtc 'SHOW full_page_writes'), data on: $(docker inspect -f '{{range .Mounts}}{{.Type}}:{{.Name}} {{end}}' "${CAPTURE_COST_CONTAINER:?}")"

q -c "CREATE EXTENSION auditstream_research" -c "CREATE ROLE app LOGIN PASSWORD 'app'" \
  -c "REVOKE ALL ON FUNCTION rx_capture(), rx_capture_msg() FROM PUBLIC"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in none real native msg; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), trigger arguments: $args"
q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_native FOR EACH ROW EXECUTE FUNCTION rx_capture$args" \
  -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_msg FOR EACH ROW EXECUTE FUNCTION rx_capture_msg$args" \
  -c "CREATE PUBLICATION auditstream_messages" \
  -c "SELECT 'slot created at ' || lsn FROM pg_catalog.pg_create_logical_replication_slot('auditstream', 'pgoutput')"
q -c "VACUUM ANALYZE" -c CHECKPOINT

user=$(printf '%s' '{"type":"user","id":"usr_42"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')
comment=" /*auditstream='$user'*/"
echo "# setup check: one UPDATE with the comment on each table, then its event:"
for t in real native msg; do psql "$APP_URL" -qX -v ON_ERROR_STOP=1 -c "UPDATE public.t_$t SET v = v + 1 WHERE id = 1$comment"; done
psql "$U" -XAt -c "SELECT '#   ' || table_name || ': ' || actor_source || ' ' || (actor->>'id') FROM auditstream.changes ORDER BY id"
psql "$U" -XAt -c "SELECT '#   t_msg: ' || count(*) || ' message(s) with usr_42' FROM pg_catalog.pg_logical_slot_get_binary_changes('auditstream', NULL, NULL,
  'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')
  WHERE pg_catalog.get_byte(data, 0) = 77 AND pg_catalog.substr(data, 11, 12) = '\x617564697473747265616d00'::bytea AND pg_catalog.convert_from(pg_catalog.substr(data, 27), 'UTF8')::jsonb->'actor'->>'id' = 'usr_42'"
q -c "TRUNCATE auditstream.changes"

lsn() { psql "$U" -XAtc "SELECT pg_catalog.pg_current_wal_lsn()"; }
workloads=()
for t in none real native msg; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" > "${t}_plain.sql"
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%s;\n' "$t" "$comment" > "${t}_comment.sql"
  for c in 4 32; do workloads+=("${t}_plain_c$c" "${t}_comment_c$c"); done
done
declare -A TPS CPU WAL DIFF
for _ in $(seq "$rounds"); do
  for w in "${workloads[@]}"; do
    c=${w##*_c}; script=${w%_c*}.sql
    l0=$(lsn)
    read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure "$script" "$seconds" "$c")
    l1=$(lsn)
    TPS[$w]+="$tps "; CPU[$w]+="$cpu "
    WAL[$w]+="$(psql "$U" -XAtc "SELECT round(pg_catalog.pg_wal_lsn_diff('$l1', '$l0') / $tx)") "
    case ${w%%_*} in real|native) expected=$tx ;; *) expected=0 ;; esac
    rows=$(psql "$U" -XAtc "SELECT count(*) FROM auditstream.changes")
    DIFF[$w]+="$((rows - expected)) "
    q -c "SELECT pg_catalog.pg_replication_slot_advance('auditstream', pg_catalog.pg_current_wal_lsn())" \
      -c "TRUNCATE auditstream.changes" -c "VACUUM ANALYZE" -c CHECKPOINT >/dev/null
  done
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), wal_level=logical, durable commits, as app, median of $rounds x ${seconds}s"
echo "# 'rows - expected': history rows minus committed UPDATEs (t_msg writes none to the history), by round"
printf '%-18s %9s %11s %11s %8s   %s | %s | %s\n' workload tps "CPU us/tx" "over none" "WAL B/tx" "tps by round" "CPU by round" "rows - expected"
for w in "${workloads[@]}"; do
  base=none_${w#*_}
  m=$(echo "${TPS[$w]}" | med); cpu=$(echo "${CPU[$w]}" | med); b=$(echo "${CPU[$base]}" | med); wb=$(echo "${WAL[$w]}" | med)
  awk -v w="$w" -v m="$m" -v c="$cpu" -v b="$b" -v wb="$wb" -v rt="${TPS[$w]}" -v rc="${CPU[$w]}" -v df="${DIFF[$w]}" \
    'BEGIN { printf "%-18s %9.0f %11.2f %11.2f %8d   %s| %s| %s\n", w, m, c, c - b, wb, rt, rc, df }'
done
echo "# server log lines with WARNING or leak: $(docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | grep -c -i -E 'warning|leak' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|leak' || true; } | head -20 | sed 's/^/#   /'
