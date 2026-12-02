#!/usr/bin/env bash
# E010: the WAL route end to end. rx_capture_msg() (ext/) writes capture()'s event to the WAL as a
# transactional logical message; a consumer reads the messages with pgoutput (an empty publication,
# messages on) and inserts them into a history table, idempotently, advancing the slot after commit.
# Measured: the writer's cost against capture() and rx_capture(), the consumer's cost per event, the
# WAL written per transaction, and whether one consumer keeps up with a sustained write load.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-native:19-e010 CAPTURE_COST_TMPFS=12g \
#          CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <this dir> <label> memory ./wal_route.sh [rounds] [seconds] [sustained seconds]
# On the 12 GB memory server, 8-second rounds and a 30-second sustained test do not fit: the slot keeps the
# backlog's WAL until the consumer has read it, and the consumer writes as much again (dry run
# 20261202T125749Z: "No space left on device" on pg_wal). The runs use 4-second rounds and 15 seconds.
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-5}; seconds=${2:-8}; sustained=${3:-30}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
b64() { printf '%s' "$1" | base64 -w0 | tr '+/' '-_' | tr -d '='; }
[ "$(psql "$U" -XAtc 'SHOW wal_level')" = logical ] || { echo "needs wal_level=logical"; exit 1; }

q -c "CREATE EXTENSION auditstream_research" -c "CREATE EXTENSION amcheck" -c "CREATE ROLE app LOGIN PASSWORD 'app'" \
  -c "REVOKE ALL ON FUNCTION rx_capture(), rx_capture_msg() FROM PUBLIC"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in none real native msg; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), trigger arguments of t_real: $args"
q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_native FOR EACH ROW EXECUTE FUNCTION rx_capture$args" \
  -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_msg FOR EACH ROW EXECUTE FUNCTION rx_capture_msg$args"

# The consumer's history: auditstream.changes' columns, defaults, checks and indexes, partitioned the same
# way, plus the unique key that makes a replayed message a no-op.
q <<'SQL'
CREATE TABLE public.h_wal (LIKE auditstream.changes INCLUDING DEFAULTS INCLUDING IDENTITY INCLUDING CONSTRAINTS)
  PARTITION BY RANGE (occurred_at);
CREATE TABLE public.h_wal_default PARTITION OF public.h_wal DEFAULT;
ALTER TABLE public.h_wal ADD PRIMARY KEY (id, occurred_at);
DO $$
DECLARE d text;
BEGIN
  FOR d IN SELECT pg_catalog.pg_get_indexdef(i.indexrelid) FROM pg_catalog.pg_index i
            WHERE i.indrelid = 'auditstream.changes'::regclass AND NOT i.indisprimary LOOP
    EXECUTE pg_catalog.regexp_replace(d, '^CREATE (UNIQUE )?INDEX \S+ ON (ONLY )?auditstream\.changes ', 'CREATE \1INDEX ON public.h_wal ');
  END LOOP;
END $$;
CREATE UNIQUE INDEX h_wal_event_key ON public.h_wal (event_id, occurred_at);
CREATE PUBLICATION auditstream_messages;
SELECT 'slot created at ' || lsn FROM pg_catalog.pg_create_logical_replication_slot('auditstream', 'pgoutput');
-- Reads up to batch changes, inserts their auditstream messages, commits, then advances the slot past
-- them; a replay after a crash between the two is absorbed by the unique key. Loops until the slot is
-- empty, or, with follow, until consumer_stop has a row and the slot is empty.
CREATE TABLE public.consumer_stop (at timestamptz);
-- A running-transactions record every ms milliseconds until ticker_stop has a row. A read decodes from the
-- slot's restart point, which moves only past such a record; without one inside a backlog, each batch decodes
-- the backlog again from its start (consumer_profile.sh, tests B and C).
CREATE TABLE public.ticker_stop (at timestamptz);
CREATE PROCEDURE public.ticker(ms int)
LANGUAGE plpgsql AS $$
BEGIN
  LOOP
    PERFORM pg_catalog.pg_log_standby_snapshot();
    COMMIT;
    EXIT WHEN EXISTS (SELECT 1 FROM public.ticker_stop);
    PERFORM pg_catalog.pg_sleep(ms / 1000.0);
  END LOOP;
END $$;
CREATE PROCEDURE public.drain(batch int, follow boolean, INOUT events bigint DEFAULT 0, INOUT batches int DEFAULT 0)
LANGUAGE plpgsql AS $$
DECLARE upto pg_lsn; n bigint; got bigint; stopping boolean;
BEGIN
  LOOP
    -- Read before the flush below: the writers are done before consumer_stop gets its row, so when
    -- it is seen here, the flush covers all their commits.
    stopping := NOT follow OR EXISTS (SELECT 1 FROM public.consumer_stop);
    -- Logical decoding reads only flushed WAL, and the writers commit with synchronous_commit=off.
    -- A running-transactions record in each batch lets the slot's restart point follow the
    -- consumer, so a batch does not decode again the WAL of the batches before it.
    PERFORM pg_catalog.pg_log_standby_snapshot();
    PERFORM pg_catalog.pg_logical_emit_message(false, 'flush', '', true);
    COMMIT;
    WITH b AS MATERIALIZED (
      SELECT lsn, data FROM pg_catalog.pg_logical_slot_peek_binary_changes('auditstream', NULL, batch,
        'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')),
    m AS MATERIALIZED (
      -- Materialized: inlined into the INSERT, the jsonb cast runs once per reference to j (consumer_profile.sh).
      -- pgoutput message: 'M', flags, LSN (8 bytes), prefix 'auditstream' and NUL, length (4 bytes), content.
      SELECT pg_catalog.convert_from(pg_catalog.substr(b.data, 27), 'UTF8')::jsonb AS j
        FROM b WHERE pg_catalog.get_byte(b.data, 0) = 77
         AND pg_catalog.substr(b.data, 11, 12) = '\x617564697473747265616d00'::bytea),
    ins AS (
      INSERT INTO public.h_wal (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op,
                                record_id, before, after, changed, actor, context, actor_source, db_user, schema_version)
      SELECT (j->>'event_id')::uuid, (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db',
             j->>'schema_name', j->>'table_name', (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before',
             j->'after', ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')), j->'actor', j->'context',
             j->>'actor_source', j->>'db_user', 1
        FROM m
      ON CONFLICT DO NOTHING RETURNING 1)
    SELECT (SELECT max(lsn) FROM b), (SELECT count(*) FROM b), (SELECT count(*) FROM ins) INTO upto, got, n;
    COMMIT;
    -- The batch holds at least the flush message above, so upto is set.
    PERFORM pg_catalog.pg_replication_slot_advance('auditstream', upto);
    COMMIT;
    events := events + n;
    IF n > 0 THEN batches := batches + 1; END IF;
    -- A batch shorter than its limit reached the flush message above: the slot is empty. Testing
    -- for an empty batch instead never ends, since each pass reads its own flush message.
    IF got < batch THEN
      EXIT WHEN stopping;
      PERFORM pg_catalog.pg_sleep(0.005);
    END IF;
  END LOOP;
END $$;
SQL
q -c "VACUUM ANALYZE" -c CHECKPOINT
echo "# indexes of h_wal:"
psql "$U" -XAt -c "SELECT '#   ' || pg_catalog.pg_get_indexdef(indexrelid) FROM pg_catalog.pg_index WHERE indrelid = 'public.h_wal'::regclass ORDER BY 1"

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
  "savepoint rolled back|BEGIN§UPDATE public.T SET v = v + 1 WHERE id = 34§SAVEPOINT s§UPDATE public.T SET v = v + 1 WHERE id = 35§ROLLBACK TO s§UPDATE public.T SET v = v + 1 WHERE id = 36§COMMIT"
  "rolled back|BEGIN§UPDATE public.T SET v = v + 1 WHERE id = 37§ROLLBACK"
  "several rows|UPDATE public.T SET v = v + 1 WHERE id BETWEEN 40 AND 44 /*auditstream='$user'*/"
)
for t in real msg; do
  for c in "${cases[@]}"; do
    body=${c#*|}; body=${body//public.T /public.t_$t }
    IFS='§' read -r -a cmds <<<"$body"
    argv=(); for x in "${cmds[@]}"; do argv+=(-c "$x"); done
    if ! out=$(psql "$APP_URL" -qX -v ON_ERROR_STOP=1 -o /dev/null "${argv[@]}" 2>&1); then
      echo "# t_$t, case '${c%%|*}' failed: $(head -1 <<<"$out")"
    fi
  done
done
psql "$U" -XAt -c "CALL public.drain(10000, false)" | sed 's/^/# drained (events|batches): /'
echo "# events of ${#cases[@]} cases, as app: t_real through capture() into auditstream.changes, t_msg through the WAL into h_wal:"
psql "$U" -XAt -F' | ' <<'SQL' | sed 's/^/#   /'
WITH e AS (
  SELECT table_name, row_number() OVER (PARTITION BY table_name ORDER BY xact_id, (record_id->>'id')::int, id) AS n,
         pg_catalog.to_jsonb(c) - '{id,event_id,occurred_at,xact_id,table_name,table_oid}'::text[] AS j
    FROM (SELECT * FROM auditstream.changes WHERE table_name = 't_real'
          UNION ALL SELECT * FROM public.h_wal WHERE table_name = 't_msg') AS c)
SELECT coalesce(r.n, x.n), coalesce(r.j->>'record_id', x.j->>'record_id'),
       coalesce(r.j->>'actor_source', '-') || ' ' || coalesce(r.j->'actor'->>'id', '-'),
       CASE WHEN r.j IS NOT DISTINCT FROM x.j THEN 'equal' ELSE 'DIFFERENT' END
  FROM (SELECT * FROM e WHERE table_name = 't_real') AS r
  FULL JOIN (SELECT * FROM e WHERE table_name = 't_msg') AS x USING (n)
 ORDER BY 1;
SQL
echo "# the WAL events keep their transaction: xact_id of h_wal against the xid of the writing transaction:"
xid=$(psql "$U" -qXAt -c "BEGIN" -c "UPDATE public.t_msg SET v = v + 1 WHERE id = 70" -c "SELECT pg_current_xact_id()" -c "COMMIT" | head -1)
psql "$U" -XAt -c "CALL public.drain(10000, false)" >/dev/null
psql "$U" -XAt -c "SELECT '#   ' || (SELECT xact_id::text = '$xid' FROM public.h_wal WHERE record_id = '{\"id\": 70}')"
echo "# a replayed batch is absorbed: messages decoded again from a copy of the slot, inserted again:"
psql "$U" -XAt -c "CALL public.drain(10000, false)" >/dev/null
q -c "TRUNCATE public.h_wal" -c "SELECT pg_catalog.pg_copy_logical_replication_slot('auditstream', 'replay')" >/dev/null
q -c "UPDATE public.t_msg SET v = v + 1 WHERE id BETWEEN 71 AND 73" >/dev/null
psql "$U" -XAt -c "CALL public.drain(10000, false)" >/dev/null
psql "$U" -XAt <<'SQL' | sed 's/^/#   /'
INSERT INTO public.h_wal (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op, record_id, before, after, changed, actor, context, actor_source, db_user, schema_version)
SELECT (j->>'event_id')::uuid, (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db', j->>'schema_name', j->>'table_name', (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before', j->'after', ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')), j->'actor', j->'context', j->>'actor_source', j->>'db_user', 1
  FROM (SELECT pg_catalog.convert_from(pg_catalog.substr(data, 27), 'UTF8')::jsonb AS j
          FROM pg_catalog.pg_logical_slot_get_binary_changes('replay', NULL, NULL, 'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')
         WHERE pg_catalog.get_byte(data, 0) = 77 AND pg_catalog.substr(data, 11, 12) = '\x617564697473747265616d00'::bytea) AS m
ON CONFLICT DO NOTHING;
SELECT 'rows after the replay: ' || count(*) || ' (3 expected)' FROM public.h_wal;
SQL
q -c "SELECT pg_catalog.pg_drop_replication_slot('replay')" -c "TRUNCATE auditstream.changes, public.h_wal" >/dev/null

amcheck() {
  psql "$U" -XAt -v ON_ERROR_STOP=1 -c "SELECT count(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
    JOIN pg_am a ON a.oid = c.relam JOIN pg_inherits h ON h.inhrelid = i.indrelid
    CROSS JOIN LATERAL (SELECT bt_index_check(c.oid, true)) x
    WHERE h.inhparent IN ('auditstream.changes'::regclass, 'public.h_wal'::regclass) AND a.amname = 'btree'"
}
lsn() { psql "$U" -XAtc "SELECT pg_catalog.pg_current_wal_lsn()"; }
# WAL kept, database size and the server's tmpfs in use, in MB: the slot keeps the WAL from its restart point.
space() {
  printf '%s/%s' "$(psql "$U" -XAtc "SELECT round((SELECT sum(size) FROM pg_catalog.pg_ls_waldir()) / 1048576.0), round(pg_catalog.pg_database_size(current_database()) / 1048576.0)" | tr '|' '/')" \
    "$(docker exec "${CAPTURE_COST_CONTAINER:?}" df -m /var/lib/postgresql | awk 'NR == 2 {print $3}')"
}
comment=" /*auditstream='$user'*/"
workloads=()
for t in none real native msg; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" > "${t}_plain_1.sql"
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%s;\n' "$t" "$comment" > "${t}_comment_1.sql"
  printf '\\set id :client_id * 25000 + random(1, 24900)\nUPDATE public.t_%s SET v = v + 1 WHERE id BETWEEN :id AND :id + 99;\n' "$t" > "${t}_plain_100.sql"
  workloads+=("${t}_plain_1" "${t}_comment_1" "${t}_plain_100")
done
declare -A TPS CPU WAL DIFF DRAIN DECODE INSERT SPACE
for _ in $(seq "$rounds"); do
  for w in "${workloads[@]}"; do
    tick=
    if [ "${w%%_*}" = msg ]; then
      q -c "TRUNCATE public.ticker_stop"
      psql "$U" -XAt -c "CALL public.ticker(100)" >/dev/null & tick=$!
    fi
    l0=$(lsn)
    read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure "$w.sql" "$seconds" "$clients")
    l1=$(lsn)
    if [ -n "$tick" ]; then q -c "INSERT INTO public.ticker_stop VALUES (now())"; wait "$tick"; fi
    TPS[$w]+="$tps "; CPU[$w]+="$cpu "
    WAL[$w]+="$(psql "$U" -XAtc "SELECT round(pg_catalog.pg_wal_lsn_diff('$l1', '$l0') / $tx)") "
    if [ "${w%%_*}" = msg ]; then
      # Decoding alone: one pass over the workload's WAL, counting its messages, without consuming them.
      q -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
      c0=$(container_usec)
      decoded=$(psql "$U" -XAtc "SELECT count(*) FILTER (WHERE pg_catalog.get_byte(data, 0) = 77) FROM pg_catalog.pg_logical_slot_peek_binary_changes('auditstream', NULL, NULL,
        'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')")
      c1=$(container_usec)
      DECODE[$w]+="$(awk -v a="$c0" -v b="$c1" -v n="$decoded" 'BEGIN { printf "%.2f", (b - a) / n }') "
      # Inserting alone: the messages staged in a table first, then inserted as the consumer does.
      q -c "CREATE UNLOGGED TABLE stage AS SELECT pg_catalog.convert_from(pg_catalog.substr(data, 27), 'UTF8')::jsonb AS j
        FROM pg_catalog.pg_logical_slot_peek_binary_changes('auditstream', NULL, NULL,
          'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')
        WHERE pg_catalog.get_byte(data, 0) = 77 AND pg_catalog.substr(data, 11, 12) = '\x617564697473747265616d00'::bytea" >/dev/null
      c0=$(container_usec)
      staged=$(psql "$U" -XAt -v ON_ERROR_STOP=1 -c "WITH ins AS (INSERT INTO public.h_wal (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op,
          record_id, before, after, changed, actor, context, actor_source, db_user, schema_version)
        SELECT (j->>'event_id')::uuid, (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db', j->>'schema_name', j->>'table_name',
          (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before', j->'after', ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')),
          j->'actor', j->'context', j->>'actor_source', j->>'db_user', 1 FROM stage ON CONFLICT DO NOTHING RETURNING 1) SELECT count(*) FROM ins")
      c1=$(container_usec)
      INSERT[$w]+="$(awk -v a="$c0" -v b="$c1" -v n="$staged" 'BEGIN { printf "%.2f", (b - a) / n }') "
      q -c "DROP TABLE stage" -c "TRUNCATE public.h_wal" >/dev/null
      # The consumer: server CPU while it drains them in batches of 10,000 changes, per event.
      c0=$(container_usec)
      read -r events _ < <(psql "$U" -XAt -F' ' -c "CALL public.drain(10000, false)")
      c1=$(container_usec)
      DRAIN[$w]+="$(awk -v a="$c0" -v b="$c1" -v n="$events" 'BEGIN { printf "%.2f", (b - a) / n }') "
      SPACE[$w]+="$(space) "
      rows=$(psql "$U" -XAtc "SELECT count(*) FROM public.h_wal")
    else
      q -c "SELECT pg_catalog.pg_replication_slot_advance('auditstream', pg_catalog.pg_current_wal_lsn())" >/dev/null
      rows=$(psql "$U" -XAtc "SELECT count(*) FROM auditstream.changes")
    fi
    if [ "${w%%_*}" = none ]; then expected=0; else expected=$((tx * ${w##*_})); fi
    DIFF[$w]+="$((rows - expected)) "
    amcheck >/dev/null
    q -c "TRUNCATE auditstream.changes, public.h_wal" -c "VACUUM ANALYZE" -c CHECKPOINT
  done
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), wal_level=logical, $clients clients as app, median of $rounds x ${seconds}s"
echo "# writer: server CPU of the workload, for msg with a running-transactions record every 100 ms; consumer: server"
echo "# CPU of draining its messages afterwards, per event;"
echo "# below the table: one decoding pass over the workload's WAL, and the insert of its staged messages, per event;"
echo "# WAL: bytes per transaction; after every workload amcheck passed and 'rows - expected' is history rows minus"
echo "# committed UPDATEs x rows, by round"
printf '%-17s %5s %9s %11s %11s %11s %12s %8s   %s | %s | %s | %s\n' workload rows tps "CPU us/tx" "over none" "consumer" "writer+cons." "WAL B/tx" "tps by round" "CPU by round" "consumer by round" "rows - expected"
for w in "${workloads[@]}"; do
  base=none_${w#*_}
  m=$(echo "${TPS[$w]}" | med); c=$(echo "${CPU[$w]}" | med); b=$(echo "${CPU[$base]}" | med); n=${w##*_}
  d=$(echo "${DRAIN[$w]:-0}" | med); wb=$(echo "${WAL[$w]}" | med)
  awk -v w="$w" -v n="$n" -v m="$m" -v c="$c" -v b="$b" -v d="$d" -v wb="$wb" -v rt="${TPS[$w]}" -v rc="${CPU[$w]}" -v rd="${DRAIN[$w]:--}" -v df="${DIFF[$w]}" \
    'BEGIN { printf "%-17s %5d %9.0f %11.2f %11.2f %11.2f %12.2f %8d   %s| %s| %s | %s\n", w, n, m, c, (c - b) / n, d, (c - b) / n + d, wb, rt, rc, rd, df }'
done

# Sustained: the writer and one consumer at the same time.
for w in "${workloads[@]}"; do
  if [ -n "${DECODE[$w]:-}" ]; then
    echo "# $w, us per event by round: decoding alone ${DECODE[$w]}| inserting alone ${INSERT[$w]}| consumer ${DRAIN[$w]}"
    echo "#   after the drain, WAL/database/tmpfs in use, MB, by round: ${SPACE[$w]}"
  fi
done
echo "# sustained, ${sustained}s: msg_plain_1 with one consumer following the slot:"
q -c "TRUNCATE public.h_wal, public.consumer_stop" -c "SELECT pg_catalog.pg_replication_slot_advance('auditstream', pg_catalog.pg_current_wal_lsn())" >/dev/null
psql "$U" -XAt -F' ' -c "CALL public.drain(10000, true)" > consumer.out &
consumer=$!
c0=$(container_usec)
read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure msg_plain_1.sql "$sustained" "$clients")
lag=$(psql "$U" -XAtc "SELECT pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_current_wal_lsn(), confirmed_flush_lsn) FROM pg_catalog.pg_replication_slots WHERE slot_name = 'auditstream'")
inserted=$(psql "$U" -XAtc "SELECT count(*) FROM public.h_wal")
q -c "INSERT INTO public.consumer_stop VALUES (now())"
wait "$consumer"
c1=$(container_usec)
rows=$(psql "$U" -XAtc "SELECT count(*) FROM public.h_wal")
echo "#   writer: $tps tps, $tx transactions; when the writer stopped: $inserted events in h_wal, slot behind by $lag bytes"
echo "#   after the consumer caught up: $rows events (expected $tx), consumer's own count: $(cat consumer.out)"
echo "#   WAL/database/tmpfs in use after it caught up, MB: $(space)"
awk -v a="$c0" -v b="$c1" -v n="$tx" 'BEGIN { printf "#   server CPU from start to caught up, per transaction: %.2f us\n", (b - a) / n }'
amcheck >/dev/null && echo "#   amcheck: ok"
echo "# server log lines with WARNING or leak: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c -i -E 'warning|leak' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|leak' || true; } | head -20 | sed 's/^/#   /'
