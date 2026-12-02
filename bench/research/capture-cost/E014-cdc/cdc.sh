#!/usr/bin/env bash
# E014: capture without a trigger. The audited table is in a publication, and its row changes reach a
# consumer through logical decoding (pgoutput), as in change data capture; nothing runs in the writing
# transaction. Measured here: the writer's cost and WAL, against no auditing, E009's native insert and
# E010's WAL message, and one decoding pass over the changes. No consumer builds a history here.
#
# The actor cannot travel in a SQL comment, which is not in the WAL: in this route the application writes
# it as a transactional logical message (prefix auditstream.actor) in the same transaction.
#
# Tables of 100,000 rows: t_none (no trigger, no publication), t_native (rx_capture()), t_msg
# (rx_capture_msg()), t_full (publication pub_full, REPLICA IDENTITY FULL: the old row in the WAL) and
# t_default (publication pub_default, REPLICA IDENTITY DEFAULT: the old key only when it changes).
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-native:19-e010 CAPTURE_COST_TMPFS=12g \
#          CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <this dir> <label> memory ./cdc.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-5}; seconds=${2:-4}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
b64() { printf '%s' "$1" | base64 -w0 | tr '+/' '-_' | tr -d '='; }
[ "$(psql "$U" -XAtc 'SHOW wal_level')" = logical ] || { echo "needs wal_level=logical"; exit 1; }

tables=(none native msg full default)
q -c "CREATE EXTENSION auditstream_research" -c "CREATE ROLE app LOGIN PASSWORD 'app'" \
  -c "REVOKE ALL ON FUNCTION rx_capture(), rx_capture_msg() FROM PUBLIC"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in real "${tables[@]}"; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
# auditstream.changes, for rx_capture(); t_real is not written.
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), trigger arguments: $args"
q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_native FOR EACH ROW EXECUTE FUNCTION rx_capture$args" \
  -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_msg FOR EACH ROW EXECUTE FUNCTION rx_capture_msg$args" \
  -c "ALTER TABLE public.t_full REPLICA IDENTITY FULL" \
  -c "CREATE PUBLICATION pub_full FOR TABLE public.t_full" -c "CREATE PUBLICATION pub_default FOR TABLE public.t_default" \
  -c "CREATE PUBLICATION pub_messages"
psql "$U" -XAt -c "SELECT '# slot created at ' || lsn FROM pg_catalog.pg_create_logical_replication_slot('cdc', 'pgoutput')"
q -c "VACUUM ANALYZE" -c CHECKPOINT

# pgoutput, protocol 1: 'U', relation OID (4 bytes), then 'K' (old key) or 'O' (old row) and its tuple when
# the replica identity logs one, then 'N' and the new tuple. 'M' is a logical message: flags (1 byte), LSN
# (8 bytes), then the prefix ending in a zero byte, so the prefix starts at byte 11 (counting from 1).
peek() { # publication; prints: updates, updates with the old row, updates with the old key, actor messages
  psql "$U" -XAt -F' ' -c "SELECT count(*) FILTER (WHERE pg_catalog.get_byte(data, 0) = 85),
      count(*) FILTER (WHERE pg_catalog.get_byte(data, 0) = 85 AND pg_catalog.get_byte(data, 5) = 79),
      count(*) FILTER (WHERE pg_catalog.get_byte(data, 0) = 85 AND pg_catalog.get_byte(data, 5) = 75),
      count(*) FILTER (WHERE pg_catalog.get_byte(data, 0) = 77
                         AND pg_catalog.substr(data, 11, 18) = '\\x617564697473747265616d2e6163746f7200'::bytea)
    FROM pg_catalog.pg_logical_slot_peek_binary_changes('cdc', NULL, NULL,
      'proto_version', '1', 'publication_names', '$1', 'messages', 'true')"
}
flush() { q -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null; }
advance() { q -c "SELECT pg_catalog.pg_replication_slot_advance('cdc', pg_catalog.pg_current_wal_lsn())" >/dev/null; }

# What one UPDATE of each kind puts in the WAL for t_full and t_default, decoded as text by pgoutput's
# sibling test_decoding for reading.
echo "# one UPDATE of t_full and of t_default, decoded (test_decoding):"
psql "$U" -XAt -c "SELECT pg_catalog.pg_create_logical_replication_slot('look', 'test_decoding')" >/dev/null
psql "$APP_URL" -qX -c "UPDATE public.t_full SET v = v + 1, note = 'n' WHERE id = 1" -c "UPDATE public.t_default SET v = v + 1, note = 'n' WHERE id = 1"
flush
psql "$U" -XAt -c "SELECT data FROM pg_catalog.pg_logical_slot_get_changes('look', NULL, NULL) WHERE data LIKE 'table public.t_full%' OR data LIKE 'table public.t_default%'" | cut -c1-300 | sed 's/^/#   /'
q -c "SELECT pg_catalog.pg_drop_replication_slot('look')" >/dev/null
advance

user='{"type":"user","id":"usr_42"}'
comment=" /*auditstream='$(b64 "$user")'*/"
workloads=(plain_1 plain_100 actor_1)
for t in "${tables[@]}"; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" > "$t.plain_1.sql"
  printf '\\set id :client_id * 25000 + random(1, 24900)\nUPDATE public.t_%s SET v = v + 1 WHERE id BETWEEN :id AND :id + 99;\n' "$t" > "$t.plain_100.sql"
  # The actor as each route carries it, in transactions of the same shape: a SELECT, then the UPDATE.
  case $t in
    full|default) sel="SELECT pg_catalog.pg_logical_emit_message(true, 'auditstream.actor', '$user');"; c= ;;
    none) sel="SELECT 1;"; c=$comment ;;
    *) sel="SELECT 1;"; c=$comment ;;
  esac
  printf '\\set id random(1, 100000)\nBEGIN;\n%s\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%s;\nCOMMIT;\n' "$sel" "$t" "$c" > "$t.actor_1.sql"
done
lsn() { psql "$U" -XAtc "SELECT pg_catalog.pg_current_wal_lsn()"; }
declare -A TPS CPU WAL DEC CNT
for _ in $(seq "$rounds"); do
  for w in "${workloads[@]}"; do
    for t in "${tables[@]}"; do
      l0=$(lsn)
      read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure "$t.$w.sql" "$seconds" "$clients")
      [ -n "${tx:-}" ] || { echo "no measurement for t_$t, $w"; exit 1; }
      l1=$(lsn)
      TPS[$t.$w]+="$tps "; CPU[$t.$w]+="$cpu "
      WAL[$t.$w]+="$(psql "$U" -XAtc "SELECT round(pg_catalog.pg_wal_lsn_diff('$l1', '$l0') / $tx)") "
      n=1; [ "$w" = plain_100 ] && n=100
      if [ "$t" = full ] || [ "$t" = default ]; then
        # One decoding pass over the workload's changes, and what it found against what was committed.
        flush
        c0=$(container_usec)
        read -r upd old key msgs < <(peek "pub_$t")
        c1=$(container_usec)
        [ "${upd:-0}" -gt 0 ] || { echo "no UPDATE decoded for t_$t, $w"; exit 1; }
        DEC[$t.$w]+="$(awk -v a="$c0" -v b="$c1" -v n="$upd" 'BEGIN { printf "%.2f", (b - a) / n }') "
        CNT[$t.$w]+="$((upd - tx * n))/$old/$key/$msgs "
      fi
      advance
      q -c "TRUNCATE auditstream.changes" -c CHECKPOINT
    done
  done
  q -c "VACUUM ANALYZE"
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), wal_level=logical, $clients clients as app, median of $rounds x ${seconds}s"
echo "# per row over t_none: server CPU minus t_none's, divided by the rows of the statement; WAL: bytes per transaction;"
echo "# decoding: server CPU of one pgoutput pass over the workload's changes, per UPDATE message; found: UPDATE messages"
echo "# minus committed UPDATEs x rows / messages with the old row / with the old key / auditstream.actor messages, by round"
for w in "${workloads[@]}"; do
  echo "## workload: $w"
  n=1; [ "$w" = plain_100 ] && n=100
  b=$(echo "${CPU[none.$w]}" | med)
  printf '%-8s %9s %11s %10s %9s %10s   %s | %s | %s | %s\n' table tps "CPU us/tx" "per row" "WAL B/tx" "decoding" "tps by round" "CPU by round" "decoding by round" "found"
  for t in "${tables[@]}"; do
    m=$(echo "${TPS[$t.$w]}" | med); c=$(echo "${CPU[$t.$w]}" | med); wb=$(echo "${WAL[$t.$w]}" | med); d=$(echo "${DEC[$t.$w]:-0}" | med)
    awk -v t="$t" -v m="$m" -v c="$c" -v b="$b" -v n="$n" -v wb="$wb" -v d="$d" -v rt="${TPS[$t.$w]}" -v rc="${CPU[$t.$w]}" -v rd="${DEC[$t.$w]:--}" -v cn="${CNT[$t.$w]:--}" \
      'BEGIN { printf "%-8s %9.0f %11.2f %10.2f %9d %10.2f   %s| %s| %s | %s\n", t, m, c, (c - b) / n, wb, d, rt, rc, rd, cn }'
  done
done
echo "# server log lines with WARNING or leak: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c -i -E 'warning|leak' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|leak' || true; } | head -20 | sed 's/^/#   /'
