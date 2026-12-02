#!/usr/bin/env bash
# E013: capture() in PL/pgSQL with a cheaper actor block, deployable without an extension. The variants of
# transform.py against auditstream.capture() as init installs it, on single-row UPDATEs without an actor,
# with the actor in a comment, with the comment ending a 3,000-character statement and with set_config,
# on 100-row UPDATEs with the comment, and on transactions of 10 single-row UPDATEs without and with the
# comment. PL/pgSQL prepares each expression it evaluates once per transaction (PostgreSQL 19.0
# src/pl/plpgsql/src/pl_exec.c, exec_eval_simple_expr: "if it's not been done already in the current
# transaction"), so the 10-UPDATE transactions separate what capture() costs per transaction from what it
# costs per row. pgbench runs as an application role.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_TMPFS=12g lib/run.sh <this dir> <label> memory ./actor.sh [rounds] [seconds]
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

variants=(copy regex nosub checks fast)
tables=(none real "${variants[@]}")
q -c "CREATE EXTENSION amcheck" -c "CREATE ROLE app LOGIN PASSWORD 'app'"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in "${tables[@]}"; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
owner=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_userbyid(proowner) FROM pg_catalog.pg_proc WHERE oid = 'auditstream.capture()'::regprocedure")
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), owner role: $owner, trigger arguments: $args"
psql "$U" -XAtc "SELECT pg_catalog.pg_get_functiondef('auditstream.capture()'::regprocedure)" > capture.sql
python3 -I "$here/transform.py" capture.sql variants >/dev/null
echo "# capture() definition: $(sha256sum < capture.sql | cut -c1-16), variants: $(cat variants/*.sql | sha256sum | cut -c1-16)"
q -c "CREATE SCHEMA e013 AUTHORIZATION \"$owner\""
for v in "${variants[@]}"; do
  { echo "SET ROLE \"$owner\";"; cat "variants/$v.sql"; echo ";"; echo "RESET ROLE;"; } | q
  q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_$v FOR EACH ROW EXECUTE FUNCTION e013.$v$args"
done
q -c "VACUUM ANALYZE" -c CHECKPOINT

# Equivalence: the same statements, as app, on t_real and on each variant's table; then the events compared
# in order. A case is a list of commands separated by §, each sent on its own, so that current_query() is
# that command alone, as it is for an application. The first 33 are E009's.
user=$(b64 '{"type":"user","id":"usr_42"}')
full=$(b64 '{"type":"service","id":"svc_1","tenant":"acme","onBehalfOf":{"type":"user","id":"u_7","tenant":"acme"},"context":{"requestId":"req-1","ip":"10.0.0.1","userAgent":"ua/1","source":"api"}}')
big=$(b64 "{\"type\":\"user\",\"id\":\"$(printf 'x%.0s' $(seq 600))\"}")
badutf=$(printf '{"type":"user","id":"\xff\xfe"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')
long=$(printf 'y%.0s' $(seq 5000))
sub500=$(printf 's%.0s' $(seq 500))
id489=$(printf 'x%.0s' $(seq 489)); id490=$(printf 'x%.0s' $(seq 490))
deep="$(printf '[%.0s' $(seq 250))$(printf ']%.0s' $(seq 250))"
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
  # E013's: the boundaries of each rewrite.
  "pairs form|UPDATE public.T SET v = v + 1 WHERE id = 100 /*auditstream='$user',traceparent='00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01'*/"
  "pairs form, escaped quote|UPDATE public.T SET v = v + 1 WHERE id = 101 /*app='it\\'s',auditstream='$user'*/"
  "pairs form, key twice|UPDATE public.T SET v = v + 1 WHERE id = 102 /*auditstream='$user',auditstream='$user'*/"
  "comment after another comment|UPDATE public.T SET v = v + 1 WHERE id = 103 /*x*/ /*auditstream='$user'*/"
  "comment right after a division|UPDATE public.T SET v = v + 1 WHERE id = 208/2/*auditstream='$user'*/"
  "comment, newline after|UPDATE public.T SET v = v + 1 WHERE id = 105 /*auditstream='$user'*/"$'\n'
  "comment, vertical tab after|UPDATE public.T SET v = v + 1 WHERE id = 106 /*auditstream='$user'*/"$'\v'
  "comment, uppercase key|UPDATE public.T SET v = v + 1 WHERE id = 107 /*AUDITSTREAM='$user'*/"
  "comment, spaces inside|UPDATE public.T SET v = v + 1 WHERE id = 108 /* auditstream='$user' */"
  "comment, star in the value|UPDATE public.T SET v = v + 1 WHERE id = 109 /*auditstream='ab*cd'*/"
  "comment, length 2 mod 4|UPDATE public.T SET v = v + 1 WHERE id = 110 /*auditstream='$(b64 '{"type":"user","id":"usr_4"}')'*/"
  "comment, length 0 mod 4|UPDATE public.T SET v = v + 1 WHERE id = 111 /*auditstream='$(b64 '{"type":"user","id":"usr_420"}')'*/"
  "comment, 683 characters, 512 bytes|UPDATE public.T SET v = v + 1 WHERE id = 112 /*auditstream='$(b64 "{\"type\":\"user\",\"id\":\"$id489\"}")'*/"
  "comment, 684 characters, 513 bytes|UPDATE public.T SET v = v + 1 WHERE id = 113 /*auditstream='$(b64 "{\"type\":\"user\",\"id\":\"$id490\"}")'*/"
  "comment, multibyte id|UPDATE public.T SET v = v + 1 WHERE id = 114 /*auditstream='$(b64 '{"type":"user","id":"usuário_é😀"}')'*/"
  "comment, JSON escapes|UPDATE public.T SET v = v + 1 WHERE id = 115 /*auditstream='$(b64 '{"type":"user","id":"a\"b\\cé\/"}')'*/"
  "comment, \\u0000 in the id|UPDATE public.T SET v = v + 1 WHERE id = 116 /*auditstream='$(b64 '{"type":"user","id":"a\u0000b"}')'*/"
  "comment, lone surrogate|UPDATE public.T SET v = v + 1 WHERE id = 117 /*auditstream='$(b64 '{"type":"user","id":"\ud800"}')'*/"
  "comment, number out of range|UPDATE public.T SET v = v + 1 WHERE id = 118 /*auditstream='$(b64 '{"type":"user","id":"a","n":1e1000000}')'*/"
  "comment, 250 nested arrays|UPDATE public.T SET v = v + 1 WHERE id = 119 /*auditstream='$(b64 "$deep")'*/"
  "comment, raw tab in a string|UPDATE public.T SET v = v + 1 WHERE id = 120 /*auditstream='$(printf '{"type":"user","id":"a\tb"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')'*/"
  "comment, NUL byte|UPDATE public.T SET v = v + 1 WHERE id = 121 /*auditstream='$(printf '{"type":"user","id":"a\0b"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')'*/"
  "comment, duplicate keys|UPDATE public.T SET v = v + 1 WHERE id = 122 /*auditstream='$(b64 '{"type":"user","id":"a","id":"b"}')'*/"
  "comment, onBehalfOf not an object|UPDATE public.T SET v = v + 1 WHERE id = 123 /*auditstream='$(b64 '{"type":"user","id":"a","onBehalfOf":"b"}')'*/"
  "comment, context not an object|UPDATE public.T SET v = v + 1 WHERE id = 124 /*auditstream='$(b64 '{"type":"user","id":"a","context":[1]}')'*/"
  "comment, context with an unknown member|UPDATE public.T SET v = v + 1 WHERE id = 125 /*auditstream='$(b64 '{"type":"user","id":"a","context":{"x":1,"ip":"1.2.3.4"}}')'*/"
  "comment, numeric id|UPDATE public.T SET v = v + 1 WHERE id = 126 /*auditstream='$(b64 '{"type":"user","id":7}')'*/"
  "comment, type null|UPDATE public.T SET v = v + 1 WHERE id = 127 /*auditstream='$(b64 '{"type":null,"id":"a"}')'*/"
  "comment, onBehalfOf with an empty tenant|UPDATE public.T SET v = v + 1 WHERE id = 128 /*auditstream='$(b64 '{"type":"user","id":"a","onBehalfOf":{"type":"user","id":"b","tenant":""}}')'*/"
  "comment and jwt: the comment wins|$(cfg request.jwt.claims '{"sub":"jwt_1"}' "UPDATE public.T SET v = v + 1 WHERE id = 129 /*auditstream='$user'*/")"
)
for t in real "${variants[@]}"; do
  for c in "${cases[@]}"; do
    body=${c#*|}; body=${body//public.T /public.t_$t }
    # -d '': a command may end with a newline; read returns 1 at the end of input without a NUL.
    IFS='§' read -r -d '' -a cmds < <(printf '%s' "$body") || true
    argv=(); for x in "${cmds[@]}"; do argv+=(-c "$x"); done
    if ! out=$(psql "$APP_URL" -qX -v ON_ERROR_STOP=1 -o /dev/null "${argv[@]}" 2>&1); then
      echo "# t_$t, case '${c%%|*}' failed: $(head -1 <<<"$out")"
    fi
  done
done
echo "# ${#cases[@]} cases, as app; each variant's events against t_real's, in order (by transaction, key, id):"
for v in "${variants[@]}"; do
  psql "$U" -XAt -F' | ' -v v="t_$v" <<'SQL' | sed 's/^/#   /'
WITH e AS (
  SELECT table_name, row_number() OVER (PARTITION BY table_name ORDER BY xact_id, (record_id->>'id')::int, id) AS n,
         pg_catalog.to_jsonb(c) - '{id,event_id,occurred_at,xact_id,table_name,table_oid}'::text[] AS j
    FROM auditstream.changes AS c WHERE table_name IN ('t_real', :'v')),
p AS (
  SELECT coalesce(r.n, x.n) AS n, r.j AS rj, x.j AS xj
    FROM (SELECT * FROM e WHERE table_name = 't_real') AS r
    FULL JOIN (SELECT * FROM e WHERE table_name = :'v') AS x USING (n))
SELECT :'v' || ': events ' || count(rj) || ' and ' || count(xj) || ', equal in order: ' || count(*) FILTER (WHERE rj IS NOT DISTINCT FROM xj)
  FROM p
UNION ALL
SELECT '  DIFFERENT, event ' || n || ': ' || coalesce(rj->>'record_id', xj->>'record_id') || ' ' || coalesce(rj->>'actor_source', '-') || ' / ' || coalesce(xj->>'actor_source', '-')
  FROM p WHERE rj IS DISTINCT FROM xj;
SQL
done
echo "# t_real's events, by case key: record_id, actor_source, actor id"
psql "$U" -XAt -F' ' -c "SELECT record_id->>'id', coalesce(actor_source, '-'), coalesce(left(actor->>'id', 24), '-') FROM auditstream.changes
  WHERE table_name = 't_real' ORDER BY xact_id, (record_id->>'id')::int, id" | paste -sd';' | fold -w 200 | sed 's/^/#   /'
q -c "TRUNCATE auditstream.changes"

amcheck() {
  psql "$U" -XAt -v ON_ERROR_STOP=1 -c "SELECT count(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
    JOIN pg_am a ON a.oid = c.relam JOIN pg_inherits h ON h.inhrelid = i.indrelid
    CROSS JOIN LATERAL (SELECT bt_index_check(c.oid, true)) x
    WHERE h.inhparent = 'auditstream.changes'::regclass AND a.amname = 'btree'"
}
comment=" /*auditstream='$user'*/"
pad=$(printf 'p%.0s' $(seq 2900))
workloads=(plain comment long cfg comment_100 plain_tx10 comment_tx10)
rows_of() { case $1 in comment_100) echo 100 ;; *_tx10) echo 10 ;; *) echo 1 ;; esac; }
for t in "${tables[@]}"; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" > "$t.plain.sql"
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%s;\n' "$t" "$comment" > "$t.comment.sql"
  printf "\\\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id AND '%s' <> ''%s;\n" "$t" "$pad" "$comment" > "$t.long.sql"
  printf '\\set id random(1, 100000)\nBEGIN;\nSELECT set_config('"'"'auditstream.actor'"'"', '"'"'{"type":"user","id":"usr_42"}'"'"', true);\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\nCOMMIT;\n' "$t" > "$t.cfg.sql"
  printf '\\set id :client_id * 25000 + random(1, 24900)\nUPDATE public.t_%s SET v = v + 1 WHERE id BETWEEN :id AND :id + 99%s;\n' "$t" "$comment" > "$t.comment_100.sql"
  # Each client in its own 25,000 rows, so that the transactions do not deadlock.
  for c in "" "$comment"; do
    { echo 'BEGIN;'
      for i in $(seq 10); do
        printf '\\set id%d :client_id * 25000 + random(1, 25000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%d%s;\n' "$i" "$t" "$i" "$c"
      done
      echo 'COMMIT;'; } > "$t.$([ -z "$c" ] && echo plain || echo comment)_tx10.sql"
  done
done
echo "# length of the long statement: $(sed -n 2p real.long.sql | wc -c) bytes"
declare -A TPS CPU DIFF ACT
for _ in $(seq "$rounds"); do
  for w in "${workloads[@]}"; do
    for t in "${tables[@]}"; do
      read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure "$t.$w.sql" "$seconds" "$clients")
      TPS[$t.$w]+="$tps "; CPU[$t.$w]+="$cpu "
      n=$(rows_of "$w")
      expected=$((tx * n)); [ "$t" = none ] && expected=0
      case $w in plain|plain_tx10) want="actor_source IS NULL" ;; cfg) want="actor_source = 'set_config' AND actor->>'id' = 'usr_42'" ;; *) want="actor_source = 'comment' AND actor->>'id' = 'usr_42'" ;; esac
      read -r rows good < <(psql "$U" -XAt -F' ' -c "SELECT count(*), count(*) FILTER (WHERE $want) FROM auditstream.changes")
      DIFF[$t.$w]+="$((rows - expected)) "; ACT[$t.$w]+="$((rows - good)) "
      amcheck >/dev/null
      q -c "TRUNCATE auditstream.changes" -c CHECKPOINT
    done
  done
  q -c "VACUUM ANALYZE"
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $("$BIN" --version), $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as role app, median of $rounds x ${seconds}s"
echo "# per row over t_none: server CPU minus t_none's, divided by the rows of the transaction (100 for comment_100, 10"
echo "# UPDATEs of one row for *_tx10, else 1); after every workload amcheck"
echo "# passed; 'rows - expected' is history rows minus committed UPDATEs x rows, 'wrong actor' the rows without the"
echo "# workload's actor, by round"
for w in "${workloads[@]}"; do
  echo "## workload: $w"
  n=$(rows_of "$w")
  b=$(echo "${CPU[none.$w]}" | med); r=$(echo "${CPU[real.$w]}" | med)
  printf '%-8s %9s %11s %13s %16s   %s | %s | %s | %s\n' table tps "CPU us/tx" "per row" "saved vs real" "tps by round" "CPU by round" "rows - expected" "wrong actor"
  for t in "${tables[@]}"; do
    m=$(echo "${TPS[$t.$w]}" | med); c=$(echo "${CPU[$t.$w]}" | med)
    awk -v t="$t" -v m="$m" -v c="$c" -v b="$b" -v r="$r" -v n="$n" -v rt="${TPS[$t.$w]}" -v rc="${CPU[$t.$w]}" -v df="${DIFF[$t.$w]}" -v ac="${ACT[$t.$w]}" \
      'BEGIN { printf "%-8s %9.0f %11.2f %13.2f %16.2f   %s| %s| %s| %s\n", t, m, c, (c - b) / n, (r - c) / n, rt, rc, df, ac }'
  done
done
echo "# server log lines with WARNING or leak: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c -i -E 'warning|leak' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|leak' || true; } | head -20 | sed 's/^/#   /'
