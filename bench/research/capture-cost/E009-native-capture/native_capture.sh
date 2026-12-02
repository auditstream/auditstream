#!/usr/bin/env bash
# E009: capture in C (rx_capture() of ext/, session-cached direct insert into auditstream.changes)
# against auditstream.capture() as init installs it, on UPDATEs of 1 and 100 rows, without an actor,
# with the actor in a comment and with set_config. pgbench runs as an application role.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-native:19-e009 CAPTURE_COST_TMPFS=12g \
#          lib/run.sh <this dir> <label> memory ./native_capture.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-5}; seconds=${2:-8}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
b64() { printf '%s' "$1" | base64 -w0 | tr '+/' '-_' | tr -d '='; }

q -c "CREATE EXTENSION auditstream_research" -c "CREATE EXTENSION amcheck" \
  -c "REVOKE ALL ON FUNCTION rx_capture() FROM PUBLIC" -c "CREATE ROLE app LOGIN PASSWORD 'app'"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in none real native; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), trigger arguments of t_real: $args"
q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_native FOR EACH ROW EXECUTE FUNCTION rx_capture$args"
q -c "VACUUM ANALYZE" -c CHECKPOINT

# Equivalence: the same statements, as app, on t_real and t_native; then the events compared in order.
# A case is a list of commands separated by §, each sent on its own, so that current_query() is that
# command alone, as it is for an application.
user=$(b64 '{"type":"user","id":"usr_42"}')
full=$(b64 '{"type":"service","id":"svc_1","tenant":"acme","onBehalfOf":{"type":"user","id":"u_7","tenant":"acme"},"context":{"requestId":"req-1","ip":"10.0.0.1","userAgent":"ua/1","source":"api"}}')
big=$(b64 "{\"type\":\"user\",\"id\":\"$(printf 'x%.0s' $(seq 600))\"}")
badutf=$(printf '{"type":"user","id":"\xff\xfe"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')
long=$(printf 'y%.0s' $(seq 5000))
sub500=$(printf 's%.0s' $(seq 500))
cfg() { printf "BEGIN§SELECT set_config('%s', '%s', true)§%s§COMMIT" "$1" "$2" "$3"; }
cases=(
  "no actor|UPDATE public.T SET v = v + 1 WHERE id = 1"
  "comment, user|UPDATE public.T SET v = v + 1 WHERE id = 2 /*auditstream='$user'*/"
  "comment, tenant, onBehalfOf, context|UPDATE public.T SET v = v + 1 WHERE id = 3 /*auditstream='$full'*/"
  "comment, unknown type|UPDATE public.T SET v = v + 1 WHERE id = 4 /*auditstream='$(b64 '{"type":"hacker","id":"x"}')'*/"
  "comment, not an object|UPDATE public.T SET v = v + 1 WHERE id = 5 /*auditstream='$(b64 '[1]')'*/"
  "comment, character outside base64url|UPDATE public.T SET v = v + 1 WHERE id = 6 /*auditstream='ab\$d'*/"
  "comment, length 1 mod 4|UPDATE public.T SET v = v + 1 WHERE id = 7 /*auditstream='abcde'*/"
  "comment, base64url over 683 characters|UPDATE public.T SET v = v + 1 WHERE id = 8 /*auditstream='$big'*/"
  "comment, invalid UTF-8|UPDATE public.T SET v = v + 1 WHERE id = 9 /*auditstream='$badutf'*/"
  "comment, invalid JSON|UPDATE public.T SET v = v + 1 WHERE id = 10 /*auditstream='$(b64 '{"type":')'*/"
  "comment, empty id|UPDATE public.T SET v = v + 1 WHERE id = 11 /*auditstream='$(b64 '{"type":"user","id":""}')'*/"
  "comment, nested onBehalfOf|UPDATE public.T SET v = v + 1 WHERE id = 12 /*auditstream='$(b64 '{"type":"user","id":"a","onBehalfOf":{"type":"user","id":"b","onBehalfOf":{"type":"user","id":"c"}}}')'*/"
  "comment, empty requestId|UPDATE public.T SET v = v + 1 WHERE id = 13 /*auditstream='$(b64 '{"type":"user","id":"a","context":{"requestId":""}}')'*/"
  "comment, null tenant|UPDATE public.T SET v = v + 1 WHERE id = 14 /*auditstream='$(b64 '{"type":"user","id":"a","tenant":null}')'*/"
  "comment, then spaces and semicolons|UPDATE public.T SET v = v + 1 WHERE id = 15 /*auditstream='$user'*/ ;  ; "
  "comment, not at the end|UPDATE public.T SET v = v + 1 /*auditstream='$user'*/ WHERE id = 16"
  "comment, empty value|UPDATE public.T SET v = v + 1 WHERE id = 17 /*auditstream=''*/"
  "comment, after multibyte text|UPDATE public.T SET note = 'ção 😀', v = v + 1 WHERE id = 18 /*auditstream='$user'*/"
  "comment, query over 4096 characters|UPDATE public.T SET note = '$long', v = v + 1 WHERE id = 19 /*auditstream='$user'*/"
  "set_config, user|$(cfg auditstream.actor '{"type":"user","id":"usr_cfg"}' 'UPDATE public.T SET v = v + 1 WHERE id = 20')"
  "set_config, invalid JSON|$(cfg auditstream.actor '{"type":' 'UPDATE public.T SET v = v + 1 WHERE id = 21')"
  "set_config, over 512 bytes|$(cfg auditstream.actor "{\"type\":\"user\",\"id\":\"$(printf 'z%.0s' $(seq 600))\"}" 'UPDATE public.T SET v = v + 1 WHERE id = 22')"
  "set_config wins over a comment|$(cfg auditstream.actor '{"type":"system","id":"cron"}' "UPDATE public.T SET v = v + 1 WHERE id = 23 /*auditstream='$user'*/")"
  "jwt, sub|$(cfg request.jwt.claims '{"sub":"auth0|1","role":"x"}' 'UPDATE public.T SET v = v + 1 WHERE id = 24')"
  "jwt, empty sub|$(cfg request.jwt.claims '{"sub":""}' 'UPDATE public.T SET v = v + 1 WHERE id = 25')"
  "jwt, not an object|$(cfg request.jwt.claims '[1]' 'UPDATE public.T SET v = v + 1 WHERE id = 26')"
  "jwt, no sub|$(cfg request.jwt.claims '{"role":"x"}' 'UPDATE public.T SET v = v + 1 WHERE id = 27')"
  "jwt, sub too long|$(cfg request.jwt.claims "{\"sub\":\"$sub500\"}" 'UPDATE public.T SET v = v + 1 WHERE id = 28')"
  "no change, no event|UPDATE public.T SET v = v WHERE id = 29"
  "two columns|UPDATE public.T SET status = 'paid', amount = 12.50 WHERE id = 30"
  "quotes and backslash|UPDATE public.T SET note = 'a \"b\" \\ c', v = v + 1 WHERE id = 31"
  "set to null|UPDATE public.T SET note = NULL WHERE id = 31"
  "several rows|UPDATE public.T SET v = v + 1 WHERE id BETWEEN 40 AND 44 /*auditstream='$user'*/"
)
for t in real native; do
  for c in "${cases[@]}"; do
    body=${c#*|}; body=${body//public.T /public.t_$t }
    IFS='§' read -r -a cmds <<<"$body"
    argv=(); for x in "${cmds[@]}"; do argv+=(-c "$x"); done
    if ! out=$(psql "$APP_URL" -qX -v ON_ERROR_STOP=1 -o /dev/null "${argv[@]}" 2>&1); then
      echo "# t_$t, case '${c%%|*}' failed: $(head -1 <<<"$out")"
    fi
  done
done
echo "# events of ${#cases[@]} cases, as app, on t_real (capture()) and t_native (rx_capture()):"
psql "$U" -XAt -F' | ' <<'SQL' | sed 's/^/#   /'
WITH e AS (
  SELECT table_name, row_number() OVER (PARTITION BY table_name ORDER BY xact_id, (record_id->>'id')::int, id) AS n,
         pg_catalog.to_jsonb(c) - '{id,event_id,occurred_at,xact_id,table_name,table_oid}'::text[] AS j
    FROM auditstream.changes AS c WHERE table_name IN ('t_real', 't_native'))
SELECT coalesce(r.n, x.n), coalesce(r.j->>'record_id', x.j->>'record_id'),
       coalesce(r.j->>'actor_source', '-') || ' ' || coalesce(r.j->'actor'->>'id', '-'),
       CASE WHEN r.j IS NOT DISTINCT FROM x.j THEN 'equal' ELSE 'DIFFERENT' END
  FROM (SELECT * FROM e WHERE table_name = 't_real') AS r
  FULL JOIN (SELECT * FROM e WHERE table_name = 't_native') AS x USING (n)
 ORDER BY 1;
SQL
psql "$U" -XAt <<'SQL' | sed 's/^/#   /'
WITH e AS (
  SELECT table_name, row_number() OVER (PARTITION BY table_name ORDER BY xact_id, (record_id->>'id')::int, id) AS n,
         pg_catalog.to_jsonb(c) - '{id,event_id,occurred_at,xact_id,table_name,table_oid}'::text[] AS j
    FROM auditstream.changes AS c WHERE table_name IN ('t_real', 't_native'))
SELECT 'events: ' || (SELECT count(*) FROM e WHERE table_name = 't_real') || ' and '
       || (SELECT count(*) FROM e WHERE table_name = 't_native') || ', equal in order: '
       || count(*) FILTER (WHERE r.j IS NOT DISTINCT FROM x.j)
  FROM (SELECT * FROM e WHERE table_name = 't_real') AS r
  FULL JOIN (SELECT * FROM e WHERE table_name = 't_native') AS x USING (n);
SQL
echo "# event_id distinct, xact_id of the writing transaction, partition of the current month:"
psql "$U" -XAt -c "BEGIN" -c "UPDATE public.t_native SET v = v + 1 WHERE id = 50" \
  -c "SELECT '#   ' || (SELECT count(DISTINCT event_id) = count(*) FROM auditstream.changes) || ', '
       || (SELECT xact_id = pg_current_xact_id() FROM auditstream.changes WHERE table_name = 't_native' ORDER BY id DESC LIMIT 1) || ', '
       || (SELECT tableoid::regclass FROM auditstream.changes WHERE table_name = 't_native' ORDER BY id DESC LIMIT 1)" -c "COMMIT" | grep '^#'
echo "# not covered by rx_capture(): the comment form with several pairs (t_real records the actor, t_native refuses):"
pairs="UPDATE public.T SET v = v + 1 WHERE id = 60 /*auditstream='$user',traceparent='00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01'*/"
psql "$APP_URL" -qX -v ON_ERROR_STOP=1 -c "${pairs//public.T /public.t_real }"
psql "$U" -XAt -c "SELECT '#   t_real: ' || actor_source || ' ' || (actor->>'id') FROM auditstream.changes WHERE table_name = 't_real' ORDER BY id DESC LIMIT 1"
if out=$(psql "$APP_URL" -qX -v ON_ERROR_STOP=1 -c "${pairs//public.T /public.t_native }" 2>&1); then
  echo "#   t_native: no error"; exit 1
fi
echo "#   t_native: $(grep '^ERROR' <<<"$out")"
q -c "TRUNCATE auditstream.changes"

amcheck() {
  psql "$U" -XAt -v ON_ERROR_STOP=1 -c "SELECT count(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
    JOIN pg_am a ON a.oid = c.relam JOIN pg_inherits h ON h.inhrelid = i.indrelid
    CROSS JOIN LATERAL (SELECT bt_index_check(c.oid, true)) x
    WHERE h.inhparent = 'auditstream.changes'::regclass AND a.amname = 'btree'"
}
comment=" /*auditstream='$user'*/"
workloads=()
for t in none real native; do
  for k in plain comment cfg; do
    w="${t}_${k}_1"; workloads+=("$w")
    case $k in
      plain) printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" ;;
      comment) printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%s;\n' "$t" "$comment" ;;
      cfg) printf '\\set id random(1, 100000)\nBEGIN;\nSELECT set_config('"'"'auditstream.actor'"'"', '"'"'{"type":"user","id":"usr_42"}'"'"', true);\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\nCOMMIT;\n' "$t" ;;
    esac > "$w.sql"
  done
  for k in plain comment; do
    w="${t}_${k}_100"; workloads+=("$w")
    c=""; [ "$k" = comment ] && c=$comment
    printf '\\set id :client_id * 25000 + random(1, 24900)\nUPDATE public.t_%s SET v = v + 1 WHERE id BETWEEN :id AND :id + 99%s;\n' "$t" "$c" > "$w.sql"
  done
done
declare -A TPS CPU DIFF ACT
for _ in $(seq "$rounds"); do
  for w in "${workloads[@]}"; do
    read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure "$w.sql" "$seconds" "$clients")
    TPS[$w]+="$tps "; CPU[$w]+="$cpu "
    # Every committed UPDATE left one event per row, with the workload's actor, and every index has every event.
    if [ "${w%%_*}" = none ]; then expected=0; else expected=$((tx * ${w##*_})); fi
    rows=$(psql "$U" -XAtc "SELECT count(*) FROM auditstream.changes")
    DIFF[$w]+="$((rows - expected)) "
    ACT[$w]=$(psql "$U" -XAtc "SELECT coalesce(string_agg(DISTINCT coalesce(actor_source, 'none') || ':' || coalesce(actor->>'id', '-'), ','), '-') FROM auditstream.changes")
    amcheck >/dev/null
    q -c "TRUNCATE auditstream.changes" -c "VACUUM ANALYZE" -c CHECKPOINT
  done
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as app, median of $rounds x ${seconds}s"
echo "# after every workload: amcheck (heapallindexed) passed on every btree index of every partition; 'rows - expected':"
echo "# events minus committed UPDATEs x rows, by round; 'actors': the actor_source:id values of the last round"
printf '%-18s %5s %9s %14s %12s %12s   %s | %s | %s | %s\n' workload rows tps "CPU us/tx" "CPU us/row" "over none" "tps by round" "CPU by round" "rows - expected" actors
for w in "${workloads[@]}"; do
  base=none_${w#*_}
  m=$(echo "${TPS[$w]}" | med); c=$(echo "${CPU[$w]}" | med); b=$(echo "${CPU[$base]}" | med); n=${w##*_}
  awk -v w="$w" -v n="$n" -v m="$m" -v c="$c" -v b="$b" -v rt="${TPS[$w]}" -v rc="${CPU[$w]}" -v rd="${DIFF[$w]}" -v a="${ACT[$w]}" \
    'BEGIN { printf "%-18s %5d %9.0f %14.2f %12.2f %12.2f   %s| %s| %s| %s\n", w, n, m, c, c / n, (c - b) / n, rt, rc, rd, a }'
done
echo "# server log lines with WARNING or leak: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c -i -E 'warning|leak' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|leak' || true; } | head -20 | sed 's/^/#   /'
