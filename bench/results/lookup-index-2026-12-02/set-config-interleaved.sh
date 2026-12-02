#!/usr/bin/env bash
# Single-row UPDATE through capture with each lookup index, in interleaved rounds, so that what
# runs last in `cargo xtask bench` (see README.md) cannot favour one index.
#
# Usage: DATABASE_URL=<empty PostgreSQL server> AUDITSTREAM_BIN=<CLI> \
#          bench/results/lookup-index-2026-12-02/set-config-interleaved.sh [rounds]
set -euo pipefail
U=${DATABASE_URL:?an empty PostgreSQL server}
BIN=${AUDITSTREAM_BIN:?the auditstream CLI}
CAP=$(cd "$(dirname "$0")/../../capture" && pwd)
ROUNDS=${1:-3}
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
psql "$U" -qX -v ON_ERROR_STOP=1 \
  -c "CREATE TABLE public.bench_up_cap (id int PRIMARY KEY, v int NOT NULL DEFAULT 0)" \
  -c "INSERT INTO public.bench_up_cap SELECT g, 0 FROM generate_series(1, 10000) g"
"$BIN" --database-url "$U" init --migrations sql --table public.bench_up_cap >/dev/null
psql "$U" -qX -v ON_ERROR_STOP=1 -f migrations/*_auditstream.sql >/dev/null
key='(pg_catalog.jsonb_hash_extended(record_id, pg_catalog.hashtext(table_name))), schema_name'
index() {
  case $1 in
    hash) echo "CREATE INDEX changes_lookup_idx ON auditstream.changes USING hash (record_id) WHERE record_id IS NOT NULL" ;;
    key) echo "CREATE INDEX changes_record_idx ON auditstream.changes ($key) WHERE record_id IS NOT NULL" ;;
    key_nodedup) echo "CREATE INDEX changes_record_idx ON auditstream.changes ($key) WITH (deduplicate_items = off) WHERE record_id IS NOT NULL" ;;
  esac
}
tps() { pgbench -n -M prepared -c 4 -j 2 -T 10 -f "$CAP/$1" "$U" 2>/dev/null | grep -o 'tps = [0-9.]*' | cut -d' ' -f3; }
for round in $(seq "$ROUNDS"); do
  for v in hash key key_nodedup; do
    psql "$U" -qX -c "TRUNCATE auditstream.changes" \
      -c "DROP INDEX IF EXISTS auditstream.changes_lookup_idx" \
      -c "DROP INDEX IF EXISTS auditstream.changes_record_idx" 2>/dev/null
    psql "$U" -qX -v ON_ERROR_STOP=1 -c "$(index "$v")" -c "VACUUM ANALYZE auditstream.changes, public.bench_up_cap"
    c=$(tps update_comment.sql); s=$(tps update_setcfg.sql); s2=$(tps update_setcfg.sql)
    n=$(psql "$U" -XAtc "SELECT count(*) FROM auditstream.changes")
    printf 'round %s %-8s comment %9.0f  set_config %9.0f  set_config again %9.0f  history rows %s\n' \
      "$round" "$v" "$c" "$s" "$s2" "$n"
  done
done
