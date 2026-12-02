#!/usr/bin/env bash
# E020: E011 found deadlocks between rx_capture() and DDL on the history, and the reading of the source
# that fits the trace is the lock order: on its cached path rx_capture() locks the leaf partition but not
# the parent. rx_capture_lp() (E007-native/ext) is the same function with RowExclusiveLock taken on the
# parent first, as an INSERT through the parent does. This checks the reading and measures the lock.
#
#  1. Cost: t_none, t_native (rx_capture()), t_native_lp (rx_capture_lp()); single-row UPDATE without and
#     with the actor in a comment, 100-row UPDATE; as app with 4 clients, interleaved rounds; rx_capture_lp
#     minus rx_capture paired by round.
#  2. E011's concurrent load and DDL cycle, 30 s per table, in the order given (the second run reverses it):
#     every DDL error kept, the deadlock reports from the server log with their relations named, and E011's
#     invariants.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-native:19-e020 \
#          lib/run.sh <this dir> <label> memory ./lock_order.sh [rounds] [seconds] [order: native,native_lp]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-5}; seconds=${2:-4}; IFS=',' read -r -a order <<<"${3:-native,native_lp}"; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
b64() { printf '%s' "$1" | base64 -w0 | tr '+/' '-_' | tr -d '='; }

q -c "CREATE EXTENSION auditstream_research" -c "CREATE EXTENSION amcheck" -c "CREATE ROLE app LOGIN PASSWORD 'app'"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in real none native native_lp c_native c_native_lp; do
  n=100000; [[ $t == c_* ]] && n=1000
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, $n) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), trigger arguments: $args"
for t in native c_native; do q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_$t FOR EACH ROW EXECUTE FUNCTION rx_capture$args"; done
for t in native_lp c_native_lp; do q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_$t FOR EACH ROW EXECUTE FUNCTION rx_capture_lp$args"; done
q -c "VACUUM ANALYZE" -c CHECKPOINT

# ---- 1. cost ----
user=$(b64 '{"type":"user","id":"usr_42"}')
tables=(none native native_lp)
workloads=(plain_1 comment_1 plain_100)
for t in "${tables[@]}"; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" > "$t.plain_1.sql"
  printf "\\\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id /*auditstream='%s'*/;\n" "$t" "$user" > "$t.comment_1.sql"
  printf '\\set id :client_id * 25000 + random(1, 24900)\nUPDATE public.t_%s SET v = v + 1 WHERE id BETWEEN :id AND :id + 99;\n' "$t" > "$t.plain_100.sql"
done
declare -A TPS CPU CHK
for _ in $(seq "$rounds"); do
  for w in "${workloads[@]}"; do
    for t in "${tables[@]}"; do
      read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure "$t.$w.sql" "$seconds" "$clients")
      [ -n "${tx:-}" ] || { echo "no measurement for t_$t, $w"; exit 1; }
      TPS[$t.$w]+="$tps "; CPU[$t.$w]+="$cpu "
      n=1; [ "$w" = plain_100 ] && n=100
      [ "$t" = none ] || CHK[$t.$w]+="$(( $(psql "$U" -XAtc "SELECT count(*) FROM auditstream.changes WHERE table_name = 't_$t'") - tx * n )) "
      q -c "TRUNCATE auditstream.changes"
    done
    q -c CHECKPOINT
  done
  q -c "VACUUM ANALYZE"
done
med() { tr ' ' '\n' | grep . | sort -g | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as app, median of $rounds x ${seconds}s"
echo "# per row: server CPU over t_none's, per row of the statement; history rows - expected, by round"
for w in "${workloads[@]}"; do
  echo "## workload: $w"
  n=1; [ "$w" = plain_100 ] && n=100
  b=$(echo "${CPU[none.$w]}" | med)
  for t in "${tables[@]}"; do
    awk -v t="$t" -v m="$(echo "${TPS[$t.$w]}" | med)" -v c="$(echo "${CPU[$t.$w]}" | med)" -v b="$b" -v n="$n" -v rt="${TPS[$t.$w]}" -v rc="${CPU[$t.$w]}" -v ck="${CHK[$t.$w]:--}" \
      'BEGIN { printf "%-10s %9.0f tps %9.2f us/tx %8.2f per row   %s| %s| %s\n", t, m, c, (c - b) / n, rt, rc, ck }'
  done
  paste <(tr ' ' '\n' <<<"${CPU[native_lp.$w]}" | grep .) <(tr ' ' '\n' <<<"${CPU[native.$w]}" | grep .) |
    awk -v n="$n" '{ printf "%.4f\n", ($1 - $2) / n }' | sort -g |
    awk '{ d[NR] = $1; if ($1 < 0) neg++ }
      END { printf "# rx_capture_lp - rx_capture, per row, paired by round: median %.2f (min %.2f, max %.2f), cheaper in %d of %d rounds\n", d[int((NR+1)/2)], d[1], d[NR], neg, NR }'
done

# ---- 2. E011's load and DDL cycle ----
leaf=$(psql "$U" -XAtc "SELECT c.oid::regclass FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE i.inhparent = 'auditstream.changes'::regclass AND c.relname = 'changes_' || to_char(now() AT TIME ZONE 'UTC', 'YYYY_MM')")
next_from=$(psql "$U" -XAtc "SELECT to_char(date_trunc('month', now() AT TIME ZONE 'UTC') + interval '60 months', 'YYYY-MM-DD')")
next_to=$(psql "$U" -XAtc "SELECT to_char(date_trunc('month', now() AT TIME ZONE 'UTC') + interval '61 months', 'YYYY-MM-DD')")
echo "# DDL on $leaf (oid $(psql "$U" -XAtc "SELECT '$leaf'::regclass::oid")) and auditstream.changes (oid $(psql "$U" -XAtc "SELECT 'auditstream.changes'::regclass::oid")); partition for [$next_from, $next_to); order: ${order[*]}"
for t in "${order[@]}"; do
  cat > "c_$t.sql" <<SQL
\\set a random(1, 995)
\\set b random(1, 1000)
\\set r random(1, 10)
BEGIN;
UPDATE public.t_c_$t SET v = v + 1 WHERE id = :a /*auditstream='$user'*/;
SAVEPOINT s;
UPDATE public.t_c_$t SET v = v + 1 WHERE id = :b;
\\if :r <= 2
ROLLBACK TO SAVEPOINT s;
\\endif
UPDATE public.t_c_$t SET v = v + 1 WHERE id BETWEEN :a AND :a + 4;
\\if :r = 10
ROLLBACK;
\\else
COMMIT;
\\endif
SQL
done
ddl_leftovers() {
  psql "$U" -XAt -c "SELECT (to_regclass('auditstream.ddl_idx') IS NOT NULL)::int + (to_regclass('auditstream.changes_ddl') IS NOT NULL)::int
    + (SELECT count(*) FROM pg_catalog.pg_constraint WHERE conname = 'ddl_check' AND conrelid = 'auditstream.changes'::regclass)::int"
}
ddl() {
  local i=0 ok=0
  while [ ! -e stop ]; do
    i=$((i + 1))
    if psql "$U" -qX -v ON_ERROR_STOP=1 -c "CREATE INDEX CONCURRENTLY ddl_idx ON $leaf (event_id)" \
      -c "ALTER TABLE auditstream.changes ADD CONSTRAINT ddl_check CHECK (op <> 'NONE') NOT VALID" \
      -c "CREATE TABLE auditstream.changes_ddl PARTITION OF auditstream.changes FOR VALUES FROM ('$next_from') TO ('$next_to')" \
      -c "DROP INDEX CONCURRENTLY auditstream.ddl_idx" -c "ALTER TABLE auditstream.changes DROP CONSTRAINT ddl_check" \
      -c "DROP TABLE auditstream.changes_ddl" >/dev/null 2>>ddl.err; then
      ok=$((ok + 1))
    else
      echo "cycle $i failed" >>ddl.err
      psql "$U" -qX -c "DROP INDEX CONCURRENTLY IF EXISTS auditstream.ddl_idx" \
        -c "ALTER TABLE auditstream.changes DROP CONSTRAINT IF EXISTS ddl_check" \
        -c "DROP TABLE IF EXISTS auditstream.changes_ddl" >/dev/null 2>>ddl.err
    fi
  done
  echo "$i $ok"
}
for t in "${order[@]}"; do
  rm -f stop ddl.err
  [ "$(ddl_leftovers)" = 0 ] || { echo "DDL objects left before t_c_$t"; exit 1; }
  log0=$(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | wc -l)
  ddl > ddl.count &
  ddl_pid=$!
  out=$(pgbench -n -M prepared -c 8 -j 2 -T 30 --max-tries=100 -f "c_$t.sql" "$APP_URL" 2>&1) || true
  touch stop; wait "$ddl_pid"
  read -r started completed < ddl.count
  echo "# t_c_$t: $(grep -E 'transactions actually processed|number of failed|number of transactions retried|total number of retries|^tps' <<<"$out" | tr '\n' ';')"
  echo "#   DDL cycles: $started started, $completed completed, DDL objects left: $(ddl_leftovers); DDL errors by first line:"
  { grep -E '^ERROR' ddl.err 2>/dev/null || true; } | sort | uniq -c | sed 's/^/#     /'
  echo "#   deadlock reports in the server log during this table, relations named:"
  docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | tail -n +"$((log0 + 1))" | grep -E 'deadlock detected|Process [0-9]+ waits|Process [0-9]+: ' | sed -E 's/^[0-9-]+ [0-9:.]+ UTC \[[0-9]+\] //' > deadlocks.txt || true
  # A report whose cycle waits on a relation involves the DDL; the others are the workload's row deadlocks.
  echo "#     $(grep -c 'deadlock detected' deadlocks.txt || true) reports, of which waiting on a relation: $(awk '/deadlock detected/ {n++} /waits for [A-Za-z]+ on relation/ {r[n] = 1} END {c = 0; for (i in r) c++; print c}' deadlocks.txt); the relation waits:"
  { grep -oE 'waits for [A-Za-z]+ on relation [0-9]+' deadlocks.txt || true; } | sort | uniq -c | while read -r cnt _ _ mode _ _ oid; do
    echo "#       $cnt x $mode on $(psql "$U" -XAtc "SELECT coalesce((SELECT oid::regclass::text FROM pg_class WHERE oid = $oid), 'oid $oid (gone)')")"
  done
  { grep -E 'Process [0-9]+: ' deadlocks.txt || true; } | sed -E 's/Process [0-9]+: //' | cut -c1-90 | sort | uniq -c | sed 's/^/#       statement: /' | head -10
done
echo "# invariants per table: rows, sum(v), events, events whose after.v breaks 1..v_final, before.v wrong, other actors:"
for t in "${order[@]}"; do
  psql "$U" -XAt -F' ' <<SQL | sed "s/^/#   t_c_$t: /"
WITH e AS (SELECT (record_id->>'id')::int AS id, (after->>'v')::int AS av, (before->>'v')::int AS bv, actor->>'id' AS actor
             FROM auditstream.changes WHERE table_name = 't_c_$t'),
     expected AS (SELECT t.id, g.v FROM public.t_c_$t t CROSS JOIN LATERAL generate_series(1, t.v) AS g(v)),
     mismatch AS ((SELECT id, av FROM e EXCEPT ALL SELECT id, v FROM expected)
                  UNION ALL (SELECT id, v FROM expected EXCEPT ALL SELECT id, av FROM e))
SELECT 'rows ' || (SELECT count(*) FROM public.t_c_$t) || ', sum(v) ' || (SELECT sum(v) FROM public.t_c_$t)
    || ', events ' || (SELECT count(*) FROM e) || ', breaking 1..v ' || (SELECT count(*) FROM mismatch)
    || ', before.v wrong ' || (SELECT count(*) FROM e WHERE bv <> av - 1)
    || ', other actors ' || (SELECT count(*) FROM e WHERE actor IS DISTINCT FROM 'usr_42' AND actor IS NOT NULL);
SQL
done
echo "# amcheck (heapallindexed) on every btree index of the history: $(psql "$U" -XAt -v ON_ERROR_STOP=1 -c "SELECT count(*) || ' indexes ok' FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
  JOIN pg_am a ON a.oid = c.relam JOIN pg_inherits h ON h.inhrelid = i.indrelid
  CROSS JOIN LATERAL (SELECT bt_index_check(c.oid, true)) x
  WHERE h.inhparent = 'auditstream.changes'::regclass AND a.amname = 'btree'")"
echo "# server log lines with WARNING or leak: $(docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | grep -c -i -E 'warning|leak' || true)"
