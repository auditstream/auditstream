#!/usr/bin/env bash
# E018: capture without a trigger, end to end. The writer only writes its row (t_cdc, REPLICA IDENTITY
# FULL, no trigger); the actor, when there is one, is a transactional logical message auditstream.actor.
# The output plugin auditstream_decoder (ext/) builds each event while the WAL is decoded, and a SQL
# consumer inserts the events into a history table, h_cdc. Compared with capture() (t_real) and no
# auditing (t_none), as in E010.
#
# Checks before measuring: the same cases on t_real (actor in a comment) and on t_cdc (actor as a
# message), events compared in order on op, record_id, before, after, changed, actor, context and
# actor_source. xact_id against the writing transaction's. A replay of the slot absorbed by the unique
# key on the change's LSN.
#
# Workloads, as app with 4 clients: plain_1 (single-row UPDATE), actor_1 (BEGIN, the actor, a single-row
# UPDATE, COMMIT; t_none and t_real carry the actor in a comment), plain_100 (100-row UPDATE). After each
# workload on t_cdc, the consumer drains it in batches of 10,000 changes; its server CPU per event is
# measured. During the writes on t_cdc a procedure writes a running-transactions record every 100 ms, as in
# E010 (its CPU is in the writer's). For the single-row workloads, one read of the whole backlog before the
# drain measures decoding and building the events alone. plain_1 runs a second time, drained without a replication origin (origin_off): the consumer's
# own inserts are then decoded too. After every drain: events against committed UPDATEs x rows, events
# without the workload's actor, amcheck on h_cdc.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-decoder:19-e018 CAPTURE_COST_TMPFS=12g \
#          CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <this dir> <label> memory ./decoder.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
rounds=${1:-5}; seconds=${2:-4}; clients=4; batch=10000
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
b64() { printf '%s' "$1" | base64 -w0 | tr '+/' '-_' | tr -d '='; }
[ "$(psql "$U" -XAtc 'SHOW wal_level')" = logical ] || { echo "needs wal_level=logical"; exit 1; }

q -c "CREATE EXTENSION amcheck" -c "CREATE ROLE app LOGIN PASSWORD 'app'"
# PostgreSQL 19 lets a slot use only the output plugins listed in output_plugin_libraries (by default
# pgoutput and test_decoding), superusers included; the first dry run stopped there. A list setting: one
# quoted string would be a single name (the second dry run).
q -c "ALTER SYSTEM SET output_plugin_libraries = pgoutput, test_decoding, auditstream_decoder" -c "SELECT pg_catalog.pg_reload_conf()" >/dev/null
psql "$U" -XAt -c "SELECT '# output_plugin_libraries: ' || pg_catalog.current_setting('output_plugin_libraries')"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0, big text"
for t in none real cdc; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
echo "# $("$BIN" --version)"
q -c "ALTER TABLE public.t_cdc REPLICA IDENTITY FULL"
q <<'SQL'
CREATE TABLE public.h_cdc (LIKE auditstream.changes INCLUDING DEFAULTS INCLUDING IDENTITY INCLUDING CONSTRAINTS)
  PARTITION BY RANGE (occurred_at);
CREATE TABLE public.h_cdc_default PARTITION OF public.h_cdc DEFAULT;
ALTER TABLE public.h_cdc ADD PRIMARY KEY (id, occurred_at);
DO $$
DECLARE d text;
BEGIN
  FOR d IN SELECT pg_catalog.pg_get_indexdef(i.indexrelid) FROM pg_catalog.pg_index i
            WHERE i.indrelid = 'auditstream.changes'::regclass AND NOT i.indisprimary LOOP
    EXECUTE pg_catalog.regexp_replace(d, '^CREATE (UNIQUE )?INDEX \S+ ON (ONLY )?auditstream\.changes ', 'CREATE \1INDEX ON public.h_cdc ');
  END LOOP;
END $$;
-- auditstream.changes accepts four actor sources; this route adds a fifth, the actor message.
ALTER TABLE public.h_cdc DROP CONSTRAINT changes_actor_source_check,
  ADD CONSTRAINT h_cdc_actor_source_check
  CHECK (actor_source IS NULL OR actor_source = ANY (ARRAY['set_config', 'comment', 'jwt', 'invalid', 'message']));
-- The change's LSN identifies the event across replays (the event ID is drawn at insert).
ALTER TABLE public.h_cdc ADD COLUMN lsn pg_lsn NOT NULL;
CREATE UNIQUE INDEX h_cdc_lsn_key ON public.h_cdc (lsn, occurred_at);
DO $$ BEGIN PERFORM pg_catalog.pg_replication_origin_create('auditstream_consumer'); END $$;
-- Reads up to batch changes, inserts their events, commits, then advances the slot past them; a replay
-- after a crash between the two is absorbed by the unique key. Ends when a batch is shorter than its
-- limit; the slot is then advanced to the flushed message written before that read. With origin, the
-- session's writes carry the replication origin auditstream_consumer, which the plugin does not decode.
-- A running-transactions record every ms milliseconds until ticker_stop has a row, during the writes on
-- t_cdc, as in E010: a read decodes from the slot's restart point, which moves only past such records.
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
CREATE PROCEDURE public.drain(batch int, origin boolean, INOUT events bigint DEFAULT 0, INOUT batches int DEFAULT 0)
LANGUAGE plpgsql AS $$
DECLARE upto pg_lsn; fl pg_lsn; n bigint; got bigint;
BEGIN
  IF origin AND pg_catalog.pg_replication_origin_session_is_setup() IS NOT TRUE THEN
    PERFORM pg_catalog.pg_replication_origin_session_setup('auditstream_consumer');
  END IF;
  LOOP
    PERFORM pg_catalog.pg_log_standby_snapshot();
    fl := pg_catalog.pg_logical_emit_message(false, 'flush', '', true);
    COMMIT;
    WITH b AS MATERIALIZED (
      SELECT lsn, data FROM pg_catalog.pg_logical_slot_peek_changes('dec', NULL, batch,
        'tables', 'public.t_cdc', 'skip_origin', CASE WHEN origin THEN 'true' ELSE 'false' END)),
    m AS MATERIALIZED (SELECT b.data::jsonb AS j FROM b),
    ins AS (
      INSERT INTO public.h_cdc (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op, record_id,
                                before, after, changed, actor, context, actor_source, db_user, schema_version, lsn)
      SELECT gen_random_uuid(), (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db', j->>'schema_name',
             j->>'table_name', (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before', j->'after',
             ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')), j->'actor', j->'context', j->>'actor_source',
             '(not in the WAL)', 1, (j->>'lsn')::pg_lsn
        FROM m ON CONFLICT DO NOTHING RETURNING 1)
    SELECT (SELECT max(lsn) FROM b), (SELECT count(*) FROM b), (SELECT count(*) FROM ins) INTO upto, got, n;
    COMMIT;
    events := events + n;
    IF n > 0 THEN batches := batches + 1; END IF;
    IF got < batch THEN
      IF fl > (SELECT confirmed_flush_lsn FROM pg_catalog.pg_replication_slots WHERE slot_name = 'dec') THEN
        PERFORM pg_catalog.pg_replication_slot_advance('dec', fl);
      END IF;
      COMMIT;
      EXIT;
    END IF;
    PERFORM pg_catalog.pg_replication_slot_advance('dec', upto);
    COMMIT;
  END LOOP;
  IF origin THEN PERFORM pg_catalog.pg_replication_origin_session_reset(); END IF;
END $$;
SQL
psql "$U" -XAt -c "SELECT '# slot created at ' || lsn FROM pg_catalog.pg_create_logical_replication_slot('dec', 'auditstream_decoder')"

# ---- equivalence ----
# name|statements separated by §, T for the table|actor payload (empty: none)
user='{"type":"user","id":"usr_42"}'
cases=(
  "no actor|UPDATE public.T SET v = v + 1 WHERE id = 1|"
  "actor|UPDATE public.T SET v = v + 1 WHERE id = 2|$user"
  "actor with tenant, onBehalfOf and context|UPDATE public.T SET v = v + 1 WHERE id = 3|{\"type\":\"ai_agent\",\"id\":\"agt_1\",\"tenant\":\"t1\",\"onBehalfOf\":{\"type\":\"user\",\"id\":\"usr_9\"},\"context\":{\"requestId\":\"r1\",\"ip\":\"10.0.0.1\"}}"
  "unknown actor type|UPDATE public.T SET v = v + 1 WHERE id = 4|{\"type\":\"robot\",\"id\":\"x\"}"
  "actor id empty|UPDATE public.T SET v = v + 1 WHERE id = 5|{\"type\":\"user\",\"id\":\"\"}"
  "actor over 512 bytes|UPDATE public.T SET v = v + 1 WHERE id = 6|{\"type\":\"user\",\"id\":\"$(printf 'x%.0s' $(seq 600))\"}"
  "two columns|UPDATE public.T SET v = v + 1, status = 'closed' WHERE id = 7|$user"
  "quotes, backslash, multibyte|UPDATE public.T SET note = E'a''b\\\\c\"d é 😀' WHERE id = 8|"
  "set to null|UPDATE public.T SET customer = 'x', note = NULL WHERE id = 9|"
  "several rows|UPDATE public.T SET v = v + 1 WHERE id BETWEEN 10 AND 12|$user"
  "no change, no event|UPDATE public.T SET v = v WHERE id = 13|"
  "rolled-back savepoint|BEGIN§UPDATE public.T SET v = v + 1 WHERE id = 14§SAVEPOINT s§UPDATE public.T SET v = v + 1 WHERE id = 15§ROLLBACK TO SAVEPOINT s§COMMIT|$user"
  "rolled-back transaction|BEGIN§UPDATE public.T SET v = v + 1 WHERE id = 16§ROLLBACK|"
  "two UPDATEs in a transaction|BEGIN§UPDATE public.T SET v = v + 1 WHERE id = 17§UPDATE public.T SET v = v + 1 WHERE id = 18§COMMIT|$user"
  "value out of line, other column updated|UPDATE public.T SET v = v + 1 WHERE id = 19|"
  "value out of line updated|UPDATE public.T SET big = concat(big, 'z') WHERE id = 20|"
  "key changed|UPDATE public.T SET id = 100019 WHERE id = 21|"
  "numeric and null|UPDATE public.T SET amount = 12345.678, note = NULL WHERE id = 22|"
)
# 8,000 characters of hex digits: little to compress, stored out of line.
for t in real cdc; do
  q -c "UPDATE public.t_$t SET big = (SELECT string_agg(md5(g::text), '') FROM generate_series(1, 250) g) WHERE id IN (19, 20)"
done
psql "$U" -XAt -c "SELECT '# t_cdc row 19: big stored out of line: ' || (pg_catalog.pg_column_toast_chunk_id(big) IS NOT NULL) FROM public.t_cdc WHERE id = 19"
q -c "CALL public.drain($batch, true)" >/dev/null
q -c "TRUNCATE public.h_cdc"
# A copy of the slot at this point, to decode the cases' events a second time for the replay check.
q -c "SELECT 1 FROM pg_catalog.pg_copy_logical_replication_slot('dec', 'replay')" >/dev/null
mark=$(psql "$U" -XAtc "SELECT coalesce(max(id), 0) FROM auditstream.changes")
for c in "${cases[@]}"; do
  IFS='|' read -r name body payload <<<"$c"
  IFS='§' read -r -a stmts <<<"$body"
  for t in real cdc; do
    args=()
    if [ "$t" = cdc ] && [ -n "$payload" ]; then
      # The actor message is the transaction's first write: right after BEGIN, or in a block of its own.
      msg="SELECT 1 FROM pg_catalog.pg_logical_emit_message(true, 'auditstream.actor', '$payload')"
      if [ "${stmts[0]}" = BEGIN ]; then
        for s in "${stmts[@]}"; do
          args+=(-c "${s//public.T/public.t_cdc}")
          [ "$s" = BEGIN ] && args+=(-c "$msg")
        done
      else
        args=(-c BEGIN -c "$msg" -c "${stmts[0]//public.T/public.t_cdc}" -c COMMIT)
      fi
    else
      for s in "${stmts[@]}"; do
        s=${s//public.T/public.t_$t}
        if [ "$t" = real ] && [ -n "$payload" ] && [[ $s == UPDATE* ]]; then s="$s /*auditstream='$(b64 "$payload")'*/"; fi
        args+=(-c "$s")
      done
    fi
    psql "$APP_URL" -qX -v ON_ERROR_STOP=1 "${args[@]}" >/dev/null
  done
done
q -c "CALL public.drain($batch, true)" >/dev/null
# actor_source compared with 'message' read as 'comment': the same actor, carried another way.
cmp_cols="op, record_id, before, after, changed, actor, context, replace(actor_source, 'message', 'comment') AS actor_source"
echo "# cases: ${#cases[@]}; events: t_real $(psql "$U" -XAtc "SELECT count(*) FROM auditstream.changes WHERE table_name = 't_real' AND id > $mark"), t_cdc $(psql "$U" -XAtc "SELECT count(*) FROM public.h_cdc")"
psql "$U" -XAt <<SQL | sed 's/^/#   /'
WITH r AS (SELECT row_number() OVER (ORDER BY xact_id, id) AS n, $cmp_cols FROM auditstream.changes WHERE table_name = 't_real' AND id > $mark),
     c AS (SELECT row_number() OVER (ORDER BY lsn) AS n, $cmp_cols FROM public.h_cdc)
SELECT 'equal in order: ' || count(*) FILTER (WHERE r.op = c.op AND r.record_id = c.record_id AND r.before = c.before AND r.after = c.after
         AND r.changed = c.changed AND r.actor IS NOT DISTINCT FROM c.actor AND r.context IS NOT DISTINCT FROM c.context
         AND r.actor_source IS NOT DISTINCT FROM c.actor_source) || ' of ' || count(*)
  FROM r FULL JOIN c USING (n);
SQL
echo "#   differences (n, column: t_real | t_cdc), first 10:"
psql "$U" -XAt <<SQL | head -10 | cut -c1-300 | sed 's/^/#     /'
WITH r AS (SELECT row_number() OVER (ORDER BY xact_id, id) AS n, to_jsonb(x) AS j FROM (SELECT $cmp_cols, xact_id, id FROM auditstream.changes WHERE table_name = 't_real' AND id > $mark) x),
     c AS (SELECT row_number() OVER (ORDER BY lsn) AS n, to_jsonb(x) AS j FROM (SELECT $cmp_cols, lsn FROM public.h_cdc) x)
SELECT n || ', ' || k || ': ' || coalesce(r.j->k, 'null') || ' | ' || coalesce(c.j->k, 'null')
  FROM r FULL JOIN c USING (n), unnest(ARRAY['op', 'record_id', 'before', 'after', 'changed', 'actor', 'context', 'actor_source']) k
 WHERE (r.j->k) IS DISTINCT FROM (c.j->k) ORDER BY n, k;
SQL
psql "$U" -XAt -c "SELECT '#   events of t_cdc by actor_source: ' || string_agg(coalesce(actor_source, 'none') || ' ' || n, ', ' ORDER BY actor_source)
  FROM (SELECT actor_source, count(*) n FROM public.h_cdc GROUP BY 1) x"
psql "$U" -XAt -c "SELECT '#   unchanged_toast or out-of-line values missing from after: ' || count(*) FILTER (WHERE after->>'big' IS NULL AND record_id->>'id' IN ('19', '20'))
  || ', length of big in after for rows 19 and 20: ' || string_agg(pg_catalog.length(after->>'big')::text, ',' ORDER BY lsn) FILTER (WHERE record_id->>'id' IN ('19', '20'))
  FROM public.h_cdc"
# xact_id: one more transaction on t_cdc, its pg_current_xact_id() against the event's.
x=$(psql "$APP_URL" -XAt -c "BEGIN" -c "UPDATE public.t_cdc SET v = v + 1 WHERE id = 30" -c "SELECT pg_current_xact_id()" -c "COMMIT" | grep -E '^[0-9]+$')
q -c "CALL public.drain($batch, true)" >/dev/null
echo "#   xact_id: writer $x, event $(psql "$U" -XAtc "SELECT xact_id FROM public.h_cdc WHERE record_id->>'id' = '30'")"
# Replay: the cases' events decoded again from the copy of the slot and inserted with the consumer's
# statement; the unique key on the LSN must absorb every one.
psql "$U" -XAt <<'SQL' | sed 's/^/#   replay: /'
WITH m AS MATERIALIZED (
  SELECT data::jsonb AS j FROM pg_catalog.pg_logical_slot_get_changes('replay', NULL, NULL, 'tables', 'public.t_cdc')),
ins AS (
  INSERT INTO public.h_cdc (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op, record_id,
                            before, after, changed, actor, context, actor_source, db_user, schema_version, lsn)
  SELECT gen_random_uuid(), (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db', j->>'schema_name',
         j->>'table_name', (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before', j->'after',
         ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')), j->'actor', j->'context', j->>'actor_source',
         '(not in the WAL)', 1, (j->>'lsn')::pg_lsn
    FROM m ON CONFLICT DO NOTHING RETURNING 1)
SELECT 'decoded again ' || (SELECT count(*) FROM m) || ', inserted ' || (SELECT count(*) FROM ins) || ', history rows ' || (SELECT count(*) FROM public.h_cdc);
SQL
q -c "SELECT pg_catalog.pg_drop_replication_slot('replay')" >/dev/null
# The case 'key changed' moved row 21 to 100019; the workloads draw ids from 1 to 100,000.
for t in real cdc; do q -c "UPDATE public.t_$t SET id = 21 WHERE id = 100019"; done
q -c "CALL public.drain($batch, true)" >/dev/null
psql "$U" -XAt -c "SELECT '# rows with ids 1 to 100,000 after the cases: t_real ' || (SELECT count(*) FROM public.t_real WHERE id BETWEEN 1 AND 100000)
  || ', t_cdc ' || (SELECT count(*) FROM public.t_cdc WHERE id BETWEEN 1 AND 100000)"
q -c "TRUNCATE public.h_cdc" -c "TRUNCATE auditstream.changes"

# ---- measurements ----
comment=" /*auditstream='$(b64 "$user")'*/"
workloads=(plain_1 actor_1 plain_100 origin_off)
for t in none real cdc; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" > "$t.plain_1.sql"
  cp "$t.plain_1.sql" "$t.origin_off.sql"
  printf '\\set id :client_id * 25000 + random(1, 24900)\nUPDATE public.t_%s SET v = v + 1 WHERE id BETWEEN :id AND :id + 99;\n' "$t" > "$t.plain_100.sql"
  if [ "$t" = cdc ]; then sel="SELECT 1 FROM pg_catalog.pg_logical_emit_message(true, 'auditstream.actor', '$user');"; c=
  else sel="SELECT 1;"; c=$comment; fi
  printf '\\set id random(1, 100000)\nBEGIN;\n%s\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%s;\nCOMMIT;\n' "$sel" "$t" "$c" > "$t.actor_1.sql"
done
amcheck() {
  q -c "SELECT bt_index_check(c.oid, true) FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid
        JOIN pg_catalog.pg_am a ON a.oid = c.relam WHERE a.amname = 'btree' AND i.indrelid IN
        (SELECT inhrelid FROM pg_catalog.pg_inherits WHERE inhparent IN ('public.h_cdc'::regclass, 'auditstream.changes'::regclass))" >/dev/null
}
declare -A TPS CPU WAL CONS CHK DEC
lsn() { psql "$U" -XAtc "SELECT pg_catalog.pg_current_wal_lsn()"; }
for _ in $(seq "$rounds"); do
  for w in "${workloads[@]}"; do
    for t in none real cdc; do
      [ "$w" = origin_off ] && [ "$t" != cdc ] && continue
      tick=
      if [ "$t" = cdc ]; then
        q -c "TRUNCATE public.ticker_stop"
        psql "$U" -XAt -c "CALL public.ticker(100)" >/dev/null & tick=$!
      fi
      l0=$(lsn)
      read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure "$t.$w.sql" "$seconds" "$clients")
      [ -n "${tx:-}" ] || { echo "no measurement for t_$t, $w"; exit 1; }
      l1=$(lsn)
      if [ -n "$tick" ]; then q -c "INSERT INTO public.ticker_stop VALUES (now())"; wait "$tick"; fi
      TPS[$t.$w]+="$tps "; CPU[$t.$w]+="$cpu "
      WAL[$t.$w]+="$(psql "$U" -XAtc "SELECT round(pg_catalog.pg_wal_lsn_diff('$l1', '$l0') / $tx)") "
      n=1; [ "$w" = plain_100 ] && n=100
      if [ "$t" = cdc ]; then
        origin=true; [ "$w" = origin_off ] && origin=false
        q -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
        if [ "$w" != plain_100 ]; then
          # One read of the whole backlog, decoding and building the events only (not for plain_100, whose
          # millions of events the SQL interface would hold in memory at once).
          c0=$(container_usec)
          dn=$(psql "$U" -XAt -c "SELECT count(*) FROM pg_catalog.pg_logical_slot_peek_changes('dec', NULL, NULL, 'tables', 'public.t_cdc')")
          c1=$(container_usec)
          DEC[$t.$w]+="$(awk -v a="$c0" -v b="$c1" -v n="$dn" 'BEGIN { printf "%.2f", (b - a) / n }') "
        fi
        c0=$(container_usec)
        ev=$(psql "$U" -XAt -c "CALL public.drain($batch, $origin)" | cut -d'|' -f1)
        c1=$(container_usec)
        CONS[$t.$w]+="$(awk -v a="$c0" -v b="$c1" -v n="$ev" 'BEGIN { printf "%.2f", (b - a) / n }') "
        want=$([ "$w" = actor_1 ] && echo "actor_source = 'message' AND actor->>'id' = 'usr_42'" || echo "actor_source IS NULL")
        CHK[$t.$w]+="$((ev - tx * n))/$(psql "$U" -XAtc "SELECT count(*) FROM public.h_cdc WHERE NOT ($want)")/$(psql "$U" -XAtc "SELECT count(*) FROM public.h_cdc") "
      elif [ "$t" = real ]; then
        CHK[$t.$w]+="$(( $(psql "$U" -XAtc "SELECT count(*) FROM auditstream.changes") - tx * n ))/-/- "
      fi
      amcheck
      q -c "TRUNCATE public.h_cdc" -c "TRUNCATE auditstream.changes" -c CHECKPOINT
    done
  done
  q -c "VACUUM ANALYZE"
done
med() { tr ' ' '\n' | grep . | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), wal_level=logical, $clients clients as app, median of $rounds x ${seconds}s"
echo "# writer per row: server CPU over t_none's, per row of the statement (t_cdc's includes the ticker); decode: one read"
echo "# of the backlog, decoding and building the events, per event; consumer: server CPU of the drain per event;"
echo "# check: events - committed UPDATEs x rows / events without the workload's actor / events, by round (t_real: history rows - expected)"
for w in "${workloads[@]}"; do
  echo "## workload: $w"
  n=1; [ "$w" = plain_100 ] && n=100
  bw=$w; [ "$w" = origin_off ] && bw=plain_1
  b=$(echo "${CPU[none.$bw]}" | med)
  printf '%-6s %9s %11s %10s %9s %8s %10s %10s   %s | %s | %s | %s | %s\n' table tps "CPU us/tx" "writer/row" "WAL B/tx" "decode" "consumer" "total/row" "tps by round" "CPU by round" "decode by round" "consumer by round" "check"
  for t in none real cdc; do
    [ -n "${CPU[$t.$w]:-}" ] || continue
    m=$(echo "${TPS[$t.$w]}" | med); c=$(echo "${CPU[$t.$w]}" | med); wb=$(echo "${WAL[$t.$w]}" | med); d=$(echo "${CONS[$t.$w]:-0}" | med); e=$(echo "${DEC[$t.$w]:-0}" | med)
    awk -v t="$t" -v m="$m" -v c="$c" -v b="$b" -v n="$n" -v wb="$wb" -v d="$d" -v e="$e" -v rt="${TPS[$t.$w]}" -v rc="${CPU[$t.$w]}" -v re="${DEC[$t.$w]:--}" -v rd="${CONS[$t.$w]:--}" -v ck="${CHK[$t.$w]:--}" \
      'BEGIN { printf "%-6s %9.0f %11.2f %10.2f %9d %8.2f %10.2f %10.2f   %s| %s| %s | %s | %s\n", t, m, c, (c - b) / n, wb, e, d, (c - b) / n + d, rt, rc, re, rd, ck }'
  done
done
echo "# server log lines with WARNING, ERROR, leak or parameter: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c -i -E 'warning|error|leak|parameter' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep -i -E 'warning|error|leak|parameter' || true; } | head -20 | sed 's/^/#   /'
