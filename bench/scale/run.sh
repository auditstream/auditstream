#!/usr/bin/env bash
# Export, lookup, verify and status on a large history.
# usage: bench/scale/run.sh [rows]
# Needs DATABASE_URL (a superuser, an empty database), the CLI in AUDITSTREAM_BIN or PATH, psql, pgbench,
# and bash 5.
set -euo pipefail

rows=${1:-500000}
cli=${AUDITSTREAM_BIN:-auditstream}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export AUDITSTREAM_DATABASE_URL=$DATABASE_URL

sql() { psql "$DATABASE_URL" -XAtq -v ON_ERROR_STOP=1 "$@"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

cd "$work"
sql -c "CREATE TABLE public.invoice (id int PRIMARY KEY, status text)"
"$cli" init --migrations sql --table public.invoice >/dev/null
sql -f migrations/*_auditstream.sql >/dev/null
# A third of the rows in each of three monthly partitions.
sql -c "INSERT INTO auditstream.changes
    (occurred_at, source, schema_name, table_name, op, record_id, before, after, changed, actor, context, actor_source)
  SELECT date_trunc('month', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' + (g % 3) * interval '1 month' + (g % 86400) * interval '1 second',
    'db', 'public', 'invoice', 'UPDATE', jsonb_build_object('id', g),
    jsonb_build_object('id', g, 'status', 'open', 'ssn', '123-45-6789', 'email', 'u' || g || '@example.com', 'total', 123456789012345678901234567.890),
    jsonb_build_object('id', g, 'status', 'paid', 'ssn', '123-45-6789', 'email', 'u' || g || '@example.com', 'total', 123456789012345678901234567.890),
    ARRAY['status'], '{\"type\":\"user\",\"id\":\"usr_42\",\"tenant\":\"org_acme\"}', '{\"requestId\":\"req_1\",\"source\":\"api\"}', 'comment'
  FROM generate_series(1, $rows) AS g" -c "VACUUM ANALYZE auditstream.changes" -c CHECKPOINT

size=$(sql -c "SELECT pg_size_pretty(sum(pg_total_relation_size(inhrelid))) FROM pg_inherits WHERE inhparent = 'auditstream.changes'::regclass")
partitions=$(sql -c "SELECT count(DISTINCT tableoid) FROM auditstream.changes")
echo "# CLI $("$cli" --version), PostgreSQL $(sql -c 'SHOW server_version'), $rows rows in $partitions partitions, $size"
echo "# fsync=$(sql -c 'SHOW fsync') shared_buffers=$(sql -c 'SHOW shared_buffers')"

echo
echo "export | seconds | events/s | MB/s | MB"
export_run() { # label, arguments of export
  local label=$1 start end lines
  shift
  start=$EPOCHREALTIME
  "$cli" export --batch-size 5000 --output out "$@" 2>err || fail "$(cat err)"
  end=$EPOCHREALTIME
  lines=$(wc -l <out)
  [[ "$lines" -ge "$rows" ]] || fail "$label: $lines lines"
  grep -q 123456789012345678901234567.890 out || fail "$label: lost digits of a numeric"
  awk -v l="$label" -v n="$rows" -v s="$start" -v e="$end" -v b="$(stat -c %s out)" \
    'BEGIN {t = e - s; printf "%s | %.2f | %d | %.1f | %.1f\n", l, t, n / t, b / t / 1e6, b / 1e6}'
  redacted=$(grep -c -F -- '[redacted]' out || true)
  rm out
}
export_run "JSONL" --format jsonl
export_run "CSV" --format csv
cp auditstream.toml plain.toml
cat >>auditstream.toml <<'TOML'

[[export.redaction.rules]]
table = "public.invoice"
columns = ["ssn"]
mode = "mask"

[[export.redaction.rules]]
table = "public.invoice"
columns = ["email"]
mode = "remove"
TOML
export_run "JSONL, one masked and one removed column" --format jsonl
[[ "$redacted" -eq "$rows" ]] || fail "$redacted redacted events"
mv plain.toml auditstream.toml

# The conditions that `auditstream history --table public.invoice --record-id <id>` sends: the table, the
# whole key, and the key of changes_record_idx (ADR-0008).
lookup_sql() { # id expression
  echo "SELECT * FROM auditstream.changes
  WHERE schema_name = 'public' AND table_name = 'invoice' AND record_id = jsonb_build_object('id', $1)
    AND pg_catalog.jsonb_hash_extended(record_id, pg_catalog.hashtext(table_name))
      = pg_catalog.jsonb_hash_extended(jsonb_build_object('id', $1), pg_catalog.hashtext('invoice'))
  ORDER BY occurred_at DESC, id DESC LIMIT 50"
}
echo
echo "lookup of one record:"
sql -c "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF) $(lookup_sql $((rows / 2)))"
echo
printf '\\set id random(1, %d)\n%s;\n' "$rows" "$(lookup_sql '(:id)::int')" >lookup.sql
pgbench -n -M prepared -c 16 -j 8 -T 10 -f lookup.sql "$DATABASE_URL" 2>&1 | grep -E 'actually|failed|latency average|^tps'

echo
echo "command | runs | p50 ms | p95 ms | p99 ms"
latency() { # label, runs, command
  local label=$1 runs=$2 start
  shift 2
  for ((i = 1; i <= runs; i++)); do
    start=$EPOCHREALTIME
    "$cli" "${@//RECORD/$((i * rows / (runs + 1)))}" >/dev/null 2>err || fail "$(cat err)"
    awk -v s="$start" -v e="$EPOCHREALTIME" 'BEGIN {print (e - s) * 1000}'
  done | sort -n | awk -v l="$label" -v n="$runs" '
    function at(p) {i = int(p * n + 0.999999); return v[i < 1 ? 1 : i]}
    {v[NR] = $1} END {printf "%s | %d | %.1f | %.1f | %.1f\n", l, n, at(0.5), at(0.95), at(0.99)}'
}
latency "history --record-id" 100 history --table public.invoice --record-id RECORD --format json
latency "verify" 100 verify --format json
latency "status" 100 status --format json
