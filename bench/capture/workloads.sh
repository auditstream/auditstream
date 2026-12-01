#!/usr/bin/env bash
# Single-row writes with a small and a large actor on a narrow and a wide table, and bulk statements,
# with and without capture.
# usage: bench/capture/workloads.sh [seconds] [samples]
# Needs DATABASE_URL (a superuser, an empty database), the CLI in AUDITSTREAM_BIN or PATH, psql, pgbench,
# jq, and bash 5.
set -euo pipefail

seconds=${1:-10}
samples=${2:-3}
cli=${AUDITSTREAM_BIN:-auditstream}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

sql() { psql "$DATABASE_URL" -XAtq -v ON_ERROR_STOP=1 "$@"; }
tag() { jq -rj '@base64' <<<"\"$1\"" | tr '+/' '-_' | tr -d '='; }
median() { sort -n | awk '{v[NR]=$1} END {print v[int((NR+1)/2)]}'; }
fail() { echo "FAIL: $*" >&2; exit 1; }

small='{"type":"user","id":"usr_42"}'
large='{"type":"ai_agent","id":"billing-agent","onBehalfOf":{"type":"user","id":"usr_42"},"tenant":"org_acme"}'
while [[ ${#large} -lt 368 ]]; do large=${large/billing-agent/billing-agentx}; done
escape() { sed 's/"/\\"/g' <<<"$1"; }
small_tag=$(tag "$(escape "$small")")
large_tag=$(tag "$(escape "$large")")

wide_columns=$(for i in {1..11}; do printf ', c%d text NOT NULL DEFAULT %s' "$i" "repeat('x', 16)"; done)
for suffix in plain captured; do
  sql -c "CREATE TABLE public.narrow_$suffix (id int PRIMARY KEY, v int NOT NULL DEFAULT 0);
    CREATE TABLE public.wide_$suffix (id int PRIMARY KEY, v int NOT NULL DEFAULT 0, password_hash text,
      total numeric NOT NULL DEFAULT 12345.67$wide_columns);
    CREATE TABLE public.bulk_$suffix (id int PRIMARY KEY, v int NOT NULL DEFAULT 0);
    INSERT INTO public.narrow_$suffix SELECT generate_series(1, 10000);
    INSERT INTO public.wide_$suffix SELECT generate_series(1, 10000);"
done
(cd "$work" && "$cli" --database-url "$DATABASE_URL" init --migrations sql --table public.narrow_captured \
  --table public.wide_captured --table public.bulk_captured --exclude public.wide_captured.password_hash >/dev/null)
sql -f "$work"/migrations/*_auditstream.sql >/dev/null
sql -c "VACUUM ANALYZE"

echo "# CLI $("$cli" --version), PostgreSQL $(sql -c 'SHOW server_version'), actor of ${#small} and ${#large} bytes"
echo "# fsync=$(sql -c 'SHOW fsync') shared_buffers=$(sql -c 'SHOW shared_buffers') max_wal_size=$(sql -c 'SHOW max_wal_size')"
echo "# pgbench -M prepared -T $seconds, median of $samples samples"

# prints the transactions per second of one table, and checks the rows that the history got
run() { # table, clients, SET clause, tag or empty
  local comment=""
  [[ -z "$4" ]] || comment=" /*auditstream='$4'*/"
  printf '\\set id random(1, 10000)\nUPDATE public.%s SET %s WHERE id = :id%s;\n' "$1" "$3" "$comment" >"$work/script.sql"
  for ((i = 0; i < samples; i++)); do
    sql -c "TRUNCATE auditstream.changes" -c "VACUUM public.$1" -c CHECKPOINT
    pgbench -n -M prepared -c "$2" -j 8 -T "$seconds" -f "$work/script.sql" "$DATABASE_URL" >"$work/out" 2>&1 || fail "$(cat "$work/out")"
    grep -q 'number of failed transactions: 0 ' "$work/out" || fail "$(cat "$work/out")"
    tx=$(sed -n 's/.*actually processed: \([0-9]*\).*/\1/p' "$work/out")
    rows=$(sql -c "SELECT count(*) FROM auditstream.changes WHERE actor_source = 'comment'")
    expected=0
    [[ "$1" != *_captured || "$3" == password_hash* ]] || expected=$tx
    [[ "$rows" -eq "$expected" ]] || fail "$1: $tx transactions and $rows rows in the history"
    sed -n 's/^tps = \([0-9]*\).*/\1/p' "$work/out"
  done | median
}

echo
echo "single-row UPDATE | clients | plain tps | captured tps | throughput | added us per row"
row() { # label, table, clients, SET clause, tag
  local plain captured
  plain=$(run "$2_plain" "$3" "$4" "")
  captured=$(run "$2_captured" "$3" "$4" "$5")
  awk -v l="$1" -v c="$3" -v p="$plain" -v q="$captured" \
    'BEGIN {printf "%s | %d | %d | %d | %+.1f%% | %+.1f\n", l, c, p, q, (q / p - 1) * 100, 1e6 / q - 1e6 / p}'
}
for clients in 32 64; do
  row "2 columns, small actor" narrow "$clients" "v = v + 1" "$small_tag"
  row "2 columns, large actor" narrow "$clients" "v = v + 1" "$large_tag"
done
for clients in 16 32; do
  row "15 columns, small actor" wide "$clients" "v = v + 1" "$small_tag"
  row "15 columns, large actor" wide "$clients" "v = v + 1" "$large_tag"
done
row "15 columns, only an excluded column" wide 16 "password_hash = 'x' || :id" "$large_tag"

echo
echo "bulk statement | plain ms | captured ms | captured rows/s | added us per row"
timed() { # table, setup, statement, "set_config" to send the actor in a setting
  for ((i = 0; i < samples; i++)); do
    sql -c "TRUNCATE public.$1, auditstream.changes" -c "$2" -c "VACUUM ANALYZE public.$1" -c CHECKPOINT >/dev/null
    if [[ "${4:-}" == set_config ]]; then
      # The time of the statement and of its COMMIT.
      psql "$DATABASE_URL" -Xq -v ON_ERROR_STOP=1 -c BEGIN -c "SELECT set_config('auditstream.actor', '$large', true)" \
        -c '\timing on' -c "$3" -c COMMIT
    else
      psql "$DATABASE_URL" -Xq -v ON_ERROR_STOP=1 -c '\timing on' -c "$3"
    fi | awk '/^Time: / {ms += $2} END {print ms}'
  done | median
}
bulk() { # label, rows, setup, statement with %s for the table, "set_config" to send the actor in a setting
  local plain captured table transport=${5:-comment} comment=" /*auditstream='$large_tag'*/"
  [[ "$transport" == comment ]] || comment=""
  table=bulk_plain
  # shellcheck disable=SC2059 # the statement is the format
  plain=$(timed "$table" "$(printf "$3" "$table")" "$(printf "$4" "$table")")
  table=bulk_captured
  # shellcheck disable=SC2059
  captured=$(timed "$table" "$(printf "$3" "$table")" "$(printf "$4" "$table")$comment" "$transport")
  # The setup writes rows too, so count the rows of the statement: those with the actor.
  rows=$(sql -c "SELECT count(*) FROM auditstream.changes WHERE actor_source = '$transport'")
  [[ "$rows" -eq "$2" ]] || fail "$1: $rows rows in the history"
  awk -v l="$1" -v n="$2" -v p="$plain" -v c="$captured" \
    'BEGIN {printf "%s | %.1f | %.1f | %d | %+.1f\n", l, p, c, n * 1000 / c, (c - p) * 1000 / n}'
}
seed='INSERT INTO public.%s SELECT generate_series(1, 10000)'
bulk "INSERT of 100,000 rows" 100000 'SELECT 1' 'INSERT INTO public.%s SELECT generate_series(1, 100000)'
bulk "DELETE of 10,000 rows" 10000 "$seed" 'DELETE FROM public.%s'
bulk "UPDATE of 10,000 rows" 10000 "$seed" 'UPDATE public.%s SET v = v + 1'
seed='INSERT INTO public.%s SELECT generate_series(1, 100000)'
bulk "UPDATE of 100,000 rows" 100000 "$seed" 'UPDATE public.%s SET v = v + 1'
bulk "UPDATE of 100,000 rows, set_config" 100000 "$seed" 'UPDATE public.%s SET v = v + 1' set_config
