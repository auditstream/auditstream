#!/usr/bin/env bash
# E004: what resolving the actor costs, per transport, per statement length and per row of a
# multi-row UPDATE. Real capture (auditstream init), pgbench as the application role.
#
# Usage: lib/run.sh <this dir> <label> memory ./actor_transport.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-5}; seconds=${2:-8}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
q -c "CREATE ROLE app LOGIN PASSWORD 'app'"
q -c "CREATE TABLE public.plain ($cols)" -c "INSERT INTO public.plain (id) SELECT g FROM generate_series(1, 100000) g" -c "GRANT SELECT, UPDATE ON public.plain TO app"
q -c "CREATE TABLE public.cap ($cols)" -c "INSERT INTO public.cap (id) SELECT g FROM generate_series(1, 100000) g" -c "GRANT SELECT, UPDATE ON public.cap TO app"
"$BIN" --database-url "$U" init --migrations sql --table public.cap --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
q -c "VACUUM ANALYZE" -c CHECKPOINT

actor='{"type":"user","id":"usr_42"}'
b64=eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0
comment=" /*auditstream='$b64'*/"
pad=$(head -c 3000 /dev/zero | tr '\0' 'x')
# name | body of the pgbench script (one transaction), rows per transaction
w() { printf '%s\n' "$2" > "$1.sql"; echo "$1 $3" >> workloads; }
: > workloads
w plain_1      '\set id random(1, 100000)
UPDATE public.plain SET v = v + 1 WHERE id = :id;' 1
w none_1       '\set id random(1, 100000)
UPDATE public.cap SET v = v + 1 WHERE id = :id;' 1
w comment_1    "\\set id random(1, 100000)
UPDATE public.cap SET v = v + 1 WHERE id = :id$comment;" 1
w comment_long "\\set id random(1, 100000)
UPDATE public.cap SET v = v + 1 WHERE id = :id AND note IS DISTINCT FROM '$pad'$comment;" 1
w none_long    "\\set id random(1, 100000)
UPDATE public.cap SET v = v + 1 WHERE id = :id AND note IS DISTINCT FROM '$pad';" 1
w tx_none_1    '\set id random(1, 100000)
BEGIN;
UPDATE public.cap SET v = v + 1 WHERE id = :id;
COMMIT;' 1
w setcfg_1     "\\set id random(1, 100000)
BEGIN;
SELECT set_config('auditstream.actor', '$actor', true);
UPDATE public.cap SET v = v + 1 WHERE id = :id;
COMMIT;" 1
w jwt_1        "\\set id random(1, 100000)
BEGIN;
SELECT set_config('request.jwt.claims', '{\"sub\":\"usr_42\"}', true);
UPDATE public.cap SET v = v + 1 WHERE id = :id;
COMMIT;" 1
w plain_100    '\set id :client_id * 25000 + random(1, 24900)
UPDATE public.plain SET v = v + 1 WHERE id BETWEEN :id AND :id + 99;' 100
w none_100     '\set id :client_id * 25000 + random(1, 24900)
UPDATE public.cap SET v = v + 1 WHERE id BETWEEN :id AND :id + 99;' 100
w comment_100  "\\set id :client_id * 25000 + random(1, 24900)
UPDATE public.cap SET v = v + 1 WHERE id BETWEEN :id AND :id + 99$comment;" 100

# 100-row UPDATEs take each client's own quarter of the table (pgbench client_id 0 to 3), so they cannot
# deadlock on overlapping ranges. Each workload records what it should, before anything is measured.
q -c "TRUNCATE auditstream.changes"
while read -r name rows; do
  psql "$APP_URL" -qX -v ON_ERROR_STOP=1 -v id=50000 -f <(sed 's/^\\set id .*//; s/:id/50000/g' "$name.sql") >/dev/null
  echo "# $name: $(psql "$U" -XAtc "SELECT count(*) || ' events, actor ' || coalesce(string_agg(DISTINCT coalesce(actor->>'id', 'none') || '/' || coalesce(actor_source, 'none'), ','), '-') FROM auditstream.changes")"
  q -c "TRUNCATE auditstream.changes"
done < workloads

declare -A TPS CPU
for _ in $(seq "$rounds"); do
  while read -r name rows; do
    read -r tps cpu _ < <(DATABASE_URL=$APP_URL measure "$name.sql" "$seconds" "$clients")
    TPS[$name]+="$tps "; CPU[$name]+="$cpu "
  done < workloads
  q -c "TRUNCATE auditstream.changes" -c "VACUUM ANALYZE" -c CHECKPOINT
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $("$BIN" --version), $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as role app, median of $rounds x ${seconds}s"
printf '%-14s %5s %9s %18s %18s   %s | %s\n' workload rows tps "server CPU us/tx" "server CPU us/row" "tps by round" "CPU by round"
while read -r name rows; do
  m=$(echo "${TPS[$name]}" | med); c=$(echo "${CPU[$name]}" | med)
  awk -v n="$name" -v r="$rows" -v m="$m" -v c="$c" -v rt="${TPS[$name]}" -v rc="${CPU[$name]}" \
    'BEGIN { printf "%-14s %5d %9.0f %18.2f %18.2f   %s| %s\n", n, r, m, c, c / r, rt, rc }'
done < workloads
