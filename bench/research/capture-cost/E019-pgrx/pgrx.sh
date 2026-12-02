#!/usr/bin/env bash
# E019: the same trigger functions in C and in Rust (pgrx 0.20.1), in the same server. ext/ is the Rust
# extension auditstream_rs; the C one is E007's auditstream_research.
#
#   t_none          no trigger
#   t_c_empty       rx_empty()          (C: checks it is called as a trigger, returns)
#   t_rs_empty      rs_empty()          (Rust, C-ABI function under #[pg_guard], the same)
#   t_rs_trg_empty  rs_trigger_empty()  (Rust through pgrx's #[pg_trigger] and its PgTrigger)
#   t_c_msg         rx_capture_msg()    (C, E010's writer)
#   t_rs_msg        rs_capture_msg()    (Rust, the same PostgreSQL calls in the same order)
#
# Equivalence: E013's 63 cases, read from E013-plpgsql-actor/actor.sh, run as app on t_c_msg and t_rs_msg;
# the messages decoded (pgoutput) and compared in order on every member but event_id, occurred_at,
# xact_id, table_name and table_oid; the first error of each failing case compared too.
#
# Workloads, as app with 4 clients: plain_1 (single-row UPDATE), comment_1 (the same with the actor in a
# comment), plain_100 (100-row UPDATE). Five interleaved rounds, medians of server CPU per transaction.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-rs:19-e019 \
#          CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <this dir> <label> memory ./pgrx.sh [rounds] [seconds]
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

tables=(none c_empty rs_empty rs_trg_empty c_msg rs_msg)
q -c "CREATE EXTENSION auditstream_research" -c "CREATE EXTENSION auditstream_rs" -c "CREATE ROLE app LOGIN PASSWORD 'app'"
psql "$U" -XAt -c "SELECT '# extensions: ' || string_agg(extname || ' ' || extversion, ', ' ORDER BY extname) FROM pg_extension WHERE extname LIKE 'auditstream%'"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in real "${tables[@]}"; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
# The trigger arguments that auditstream init gives t_real.
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), trigger arguments: $args"
q -c "CREATE TRIGGER t AFTER UPDATE ON public.t_c_empty FOR EACH ROW EXECUTE FUNCTION rx_empty()" \
  -c "CREATE TRIGGER t AFTER UPDATE ON public.t_rs_empty FOR EACH ROW EXECUTE FUNCTION rs_empty()" \
  -c "CREATE TRIGGER t AFTER UPDATE ON public.t_rs_trg_empty FOR EACH ROW EXECUTE FUNCTION rs_trigger_empty()" \
  -c "CREATE TRIGGER t AFTER UPDATE ON public.t_c_msg FOR EACH ROW EXECUTE FUNCTION rx_capture_msg$args" \
  -c "CREATE TRIGGER t AFTER UPDATE ON public.t_rs_msg FOR EACH ROW EXECUTE FUNCTION rs_capture_msg$args" \
  -c "CREATE PUBLICATION auditstream_messages"
psql "$U" -XAt -c "SELECT '# slot created at ' || lsn FROM pg_catalog.pg_create_logical_replication_slot('auditstream', 'pgoutput')"

# ---- equivalence: E013's cases ----
# shellcheck disable=SC1090
source <(sed -n '/^user=\$(b64 /,/^)$/p' "$here/../E013-plpgsql-actor/actor.sh")
for t in c_msg rs_msg; do
  for c in "${cases[@]}"; do
    body=${c#*|}; body=${body//public.T /public.t_$t }
    IFS='§' read -r -d '' -a cmds < <(printf '%s' "$body") || true
    argv=(); for x in "${cmds[@]}"; do argv+=(-c "$x"); done
    if ! out=$(psql "$APP_URL" -qX -v ON_ERROR_STOP=1 -o /dev/null "${argv[@]}" 2>&1); then
      echo "$c" | cut -d'|' -f1 | tr '\n' '|' >> "fail.$t"; # The C messages name rx_capture (shared code), the Rust ones rs_capture_msg.
      head -1 <<<"$out" | sed -E "s/rx_capture(_msg)?|rs_capture_msg/<fn>/" >> "fail.$t"
    fi
  done
done
echo "# ${#cases[@]} cases; failing cases: C $(grep -c . fail.c_msg 2>/dev/null || echo 0), Rust $(grep -c . fail.rs_msg 2>/dev/null || echo 0), the same cases and first error lines: $(cmp -s fail.c_msg fail.rs_msg && echo yes || echo NO)"
sed 's/^/#   C: /' fail.c_msg 2>/dev/null | head -5 || true
q -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
psql "$U" -XAt <<'SQL' | sed 's/^/#   /'
WITH m AS MATERIALIZED (
  SELECT lsn, pg_catalog.convert_from(pg_catalog.substr(data, 27), 'UTF8')::jsonb AS j
    FROM pg_catalog.pg_logical_slot_get_binary_changes('auditstream', NULL, NULL,
      'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')
   WHERE pg_catalog.get_byte(data, 0) = 77 AND pg_catalog.substr(data, 11, 12) = '\x617564697473747265616d00'::bytea),
e AS (SELECT j->>'table_name' AS t, row_number() OVER (PARTITION BY j->>'table_name' ORDER BY lsn) AS n,
             j - '{event_id,occurred_at,xact_id,table_name,table_oid}'::text[] AS j FROM m),
p AS (SELECT n, c.j AS cj, r.j AS rj FROM (SELECT * FROM e WHERE t = 't_c_msg') c FULL JOIN (SELECT * FROM e WHERE t = 't_rs_msg') r USING (n))
SELECT 'messages: C ' || count(cj) || ', Rust ' || count(rj) || ', equal in order: ' || count(*) FILTER (WHERE cj IS NOT DISTINCT FROM rj)
       || '; with an actor: ' || count(*) FILTER (WHERE cj ? 'actor_source') || ' (' || coalesce(string_agg(DISTINCT cj->>'actor_source', ','), '') || ')'
  FROM p
UNION ALL
SELECT 'DIFFERENT, message ' || n || ': ' || coalesce(cj::text, 'none') || ' / ' || coalesce(rj::text, 'none') FROM p WHERE cj IS DISTINCT FROM rj;
SQL
q -c "SELECT pg_catalog.pg_drop_replication_slot('auditstream')" >/dev/null
q -c "VACUUM ANALYZE" -c CHECKPOINT

# ---- measurements ----
comment=" /*auditstream='$(b64 '{"type":"user","id":"usr_42"}')'*/"
workloads=(plain_1 comment_1 plain_100)
for t in "${tables[@]}"; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" > "$t.plain_1.sql"
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%s;\n' "$t" "$comment" > "$t.comment_1.sql"
  printf '\\set id :client_id * 25000 + random(1, 24900)\nUPDATE public.t_%s SET v = v + 1 WHERE id BETWEEN :id AND :id + 99;\n' "$t" > "$t.plain_100.sql"
done
declare -A TPS CPU
for _ in $(seq "$rounds"); do
  for w in "${workloads[@]}"; do
    for t in "${tables[@]}"; do
      read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure "$t.$w.sql" "$seconds" "$clients")
      [ -n "${tx:-}" ] || { echo "no measurement for t_$t, $w"; exit 1; }
      TPS[$t.$w]+="$tps "; CPU[$t.$w]+="$cpu "
    done
    q -c CHECKPOINT
  done
  q -c "VACUUM ANALYZE"
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as app, median of $rounds x ${seconds}s"
echo "# per row: server CPU over t_none's, per row of the statement; Rust - C: paired by round (same workload, same round)"
for w in "${workloads[@]}"; do
  echo "## workload: $w"
  n=1; [ "$w" = plain_100 ] && n=100
  b=$(echo "${CPU[none.$w]}" | med)
  printf '%-13s %9s %11s %10s   %s | %s\n' table tps "CPU us/tx" "per row" "tps by round" "CPU by round"
  for t in "${tables[@]}"; do
    awk -v t="$t" -v m="$(echo "${TPS[$t.$w]}" | med)" -v c="$(echo "${CPU[$t.$w]}" | med)" -v b="$b" -v n="$n" -v rt="${TPS[$t.$w]}" -v rc="${CPU[$t.$w]}" \
      'BEGIN { printf "%-13s %9.0f %11.2f %10.2f   %s| %s\n", t, m, c, (c - b) / n, rt, rc }'
  done
  for pair in "rs_empty c_empty" "rs_trg_empty c_empty" "rs_msg c_msg"; do
    read -r a c <<<"$pair"
    paste <(tr ' ' '\n' <<<"${CPU[$a.$w]}" | grep .) <(tr ' ' '\n' <<<"${CPU[$c.$w]}" | grep .) |
      awk -v n="$n" '{ printf "%.4f\n", ($1 - $2) / n }' | sort -g |
      awk -v a="$a" -v c="$c" '{ d[NR] = $1; if ($1 < 0) neg++ }
        END { printf "# %s - %s, per row: median %.2f (min %.2f, max %.2f), Rust cheaper in %d of %d rounds\n", a, c, d[int((NR+1)/2)], d[1], d[NR], neg, NR }'
  done
done
echo "# server log lines with WARNING, ERROR or leak: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c -i -E 'warning|error|leak' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|error|leak' || true; } | head -20 | sed 's/^/#   /'
