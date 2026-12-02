#!/usr/bin/env bash
# E017: what the routes through the WAL (E010's messages, E014's decoded row changes) can and cannot
# tell a consumer, against the trigger that writes the history in the transaction. No timing: every check
# prints what the server returned.
#
#  1. The triggers `auditstream init` installs on t_real, and who may turn them off.
#  2. Large values: a column stored out of line (TOAST), the row updated on another column. The history's
#     row images on t_real; the decoded old and new rows with REPLICA IDENTITY FULL and DEFAULT.
#  3. Changes made without the trigger: session_replication_role = replica, and the trigger disabled by
#     the table's owner. The history against the decoded stream.
#  4. A published table without a primary key, and a published table set to UNLOGGED.
#  5. TRUNCATE: the history against the decoded stream.
#  6. What the decoded stream carries about a transaction, against the history's columns.
#  7. A slot that falls behind with max_slot_wal_keep_size set: what happens to it.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <this dir> <label> memory ./fidelity.sh
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
# r and app print what the server returns, errors included, and never stop the script: an error is a result.
r() { psql "$U" -XAt -F' | ' "$@" 2>&1 || true; }
APP_URL=${U/postgres:pg@/app:app@}
app() { psql "$APP_URL" -XAt -F' | ' "$@" 2>&1 || true; }
[ "$(psql "$U" -XAtc 'SHOW wal_level')" = logical ] || { echo "needs wal_level=logical"; exit 1; }

q -c "CREATE ROLE app LOGIN PASSWORD 'app'"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', note text, v int NOT NULL DEFAULT 0, big text"
for t in real full def; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 10) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
echo "# $("$BIN" --version)"
q -c "ALTER TABLE public.t_full REPLICA IDENTITY FULL" \
  -c "CREATE PUBLICATION pub FOR TABLE public.t_real, public.t_full, public.t_def"
q -c "SELECT 1 FROM pg_catalog.pg_create_logical_replication_slot('look', 'test_decoding')" >/dev/null
# Decoded changes since the last call, consumed, after a flushed message: decoding reads only flushed WAL
# and the memory server commits with synchronous_commit=off (the first dry run read before the flush).
# Runs of 20 or more hexadecimal digits are cut to their first 20; the history's own inserts are left out.
look() {
  q -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
  psql "$U" -XAt -c "SELECT pg_catalog.regexp_replace(data, '([0-9a-f]{20})[0-9a-f]+', '\1...', 'g')
    FROM pg_catalog.pg_logical_slot_get_changes('look', NULL, NULL, 'include-timestamp', 'true', 'skip-empty-xacts', 'true')
    WHERE data NOT LIKE 'table auditstream.%'" | sed 's/^/#     /'
}
hist() { # record id
  r -c "SELECT '#     history: ' || count(*) || ' row(s)' || coalesce(', ops ' || string_agg(op, ',' ORDER BY id), '')
        FROM auditstream.changes WHERE table_name = 't_real' AND record_id->>'id' = '$1'"
}

echo "## 1. the triggers on t_real"
r -c "SELECT '#   ' || tgname || ', enabled ' || tgenabled::text || ': ' || pg_catalog.regexp_replace(pg_catalog.pg_get_triggerdef(oid), 'EXECUTE FUNCTION .*', 'EXECUTE FUNCTION ...')
      FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND NOT tgisinternal ORDER BY tgname"
r -c "SELECT '#   owner of t_real: ' || pg_catalog.pg_get_userbyid(relowner) FROM pg_catalog.pg_class WHERE oid = 'public.t_real'::regclass"
echo "#   as app, SET session_replication_role = replica:"
app -c "SET session_replication_role = replica" | sed 's/^/#     /'
echo "#   as app, ALTER TABLE public.t_real DISABLE TRIGGER USER:"
app -c "ALTER TABLE public.t_real DISABLE TRIGGER USER" | sed 's/^/#     /'
look >/dev/null

echo "## 2. a value stored out of line, the row updated on another column"
# 8,000 characters of hex digits from md5: little to compress, so the value is stored out of line.
for t in real full def; do
  q -c "UPDATE public.t_$t SET big = (SELECT string_agg(md5(g::text), '') FROM generate_series(1, 250) g) WHERE id = 1"
done
r -c "SELECT '#   t_' || t || ': big ' || pg_catalog.length(big) || ' characters, ' || pg_catalog.pg_column_size(big) || ' bytes stored, out of line: '
        || (pg_catalog.pg_column_toast_chunk_id(big) IS NOT NULL)
      FROM (SELECT 'real' t, big FROM public.t_real WHERE id = 1 UNION ALL SELECT 'full', big FROM public.t_full WHERE id = 1
            UNION ALL SELECT 'def', big FROM public.t_def WHERE id = 1) x ORDER BY 1"
look >/dev/null
for t in real full def; do app -c "UPDATE public.t_$t SET v = v + 1 WHERE id = 1" >/dev/null; done
echo "#   history of t_real, the UPDATE of v: length of big in before and after, changed columns:"
r -c "SELECT '#     before ' || coalesce(pg_catalog.length(before->>'big')::text, 'absent') || ', after ' || coalesce(pg_catalog.length(after->>'big')::text, 'absent')
        || ', changed ' || pg_catalog.array_to_string(changed, ',')
      FROM auditstream.changes WHERE table_name = 't_real' AND record_id->>'id' = '1' AND after->>'v' = '1'"
echo "#   decoded (test_decoding; runs of hexadecimal digits cut to 20):"
look

echo "## 3. changes made without the trigger"
echo "#   as postgres, SET session_replication_role = replica, then UPDATE t_real row 2:"
r -c "SET session_replication_role = replica" -c "UPDATE public.t_real SET v = v + 1, note = 'replica' WHERE id = 2" | sed 's/^/#     /'
hist 2
look
echo "#   as the owner, ALTER TABLE t_real DISABLE TRIGGER USER, UPDATE row 3 as app, ENABLE TRIGGER USER:"
q -c "ALTER TABLE public.t_real DISABLE TRIGGER USER"
app -c "UPDATE public.t_real SET v = v + 1, note = 'disabled' WHERE id = 3" | sed 's/^/#     app: /'
q -c "ALTER TABLE public.t_real ENABLE TRIGGER USER"
hist 3
look

echo "## 4. published tables without a primary key, and set to UNLOGGED"
q -c "CREATE TABLE public.t_nopk (v int)" -c "INSERT INTO public.t_nopk VALUES (1)" -c "GRANT SELECT, UPDATE, DELETE ON public.t_nopk TO app"
echo "#   t_nopk not published, UPDATE as app:"
app -c "UPDATE public.t_nopk SET v = v + 1" | sed 's/^/#     /'
q -c "ALTER PUBLICATION pub ADD TABLE public.t_nopk"
echo "#   t_nopk published (replica identity DEFAULT, no key), UPDATE and DELETE as app:"
app -c "UPDATE public.t_nopk SET v = v + 1" | sed 's/^/#     /'
app -c "DELETE FROM public.t_nopk WHERE v < 0" | sed 's/^/#     /'
q -c "ALTER TABLE public.t_nopk REPLICA IDENTITY FULL"
echo "#   after REPLICA IDENTITY FULL, UPDATE as app:"
app -c "UPDATE public.t_nopk SET v = v + 1" | sed 's/^/#     /'
echo "#   ALTER TABLE t_full SET UNLOGGED, as postgres:"
r -c "ALTER TABLE public.t_full SET UNLOGGED" | sed 's/^/#     /'
look >/dev/null

echo "## 5. TRUNCATE"
q -c "GRANT TRUNCATE ON public.t_real, public.t_full TO app"
app -c "TRUNCATE public.t_full" | sed 's/^/#     app: /'
app -c "TRUNCATE public.t_real" | sed 's/^/#     app: /'
r -c "SELECT '#     history rows of t_real by op: ' || coalesce(string_agg(op || ' ' || n, ', ' ORDER BY op), 'none')
      FROM (SELECT op, count(*) n FROM auditstream.changes WHERE table_name = 't_real' GROUP BY op) x"
look

echo "## 6. one transaction as app: what each route records"
q -c "INSERT INTO public.t_def (id) VALUES (100)"
look >/dev/null
app -c "BEGIN" -c "SELECT 1 FROM pg_catalog.pg_logical_emit_message(true, 'auditstream.actor', '{\"type\":\"user\",\"id\":\"usr_42\"}')" \
  -c "UPDATE public.t_def SET v = v + 1 WHERE id = 100" -c "COMMIT" >/dev/null
echo "#   decoded:"
look
q -c "INSERT INTO public.t_real (id) VALUES (100)"
app -c "UPDATE public.t_real SET v = v + 1 WHERE id = 100 /*auditstream='$(printf '%s' '{"type":"user","id":"usr_42"}' | base64 -w0 | tr '+/' '-_' | tr -d '=')'*/" >/dev/null
echo "#   history columns of t_real's UPDATE:"
r -c "SELECT '#     ' || string_agg(key || '=' || coalesce(pg_catalog.left(value, 60), 'null'), ', ' ORDER BY key)
      FROM auditstream.changes c, LATERAL pg_catalog.jsonb_each_text(pg_catalog.to_jsonb(c) - 'before' - 'after')
      WHERE table_name = 't_real' AND record_id->>'id' = '100' AND op = 'UPDATE'"

echo "## 7. a slot that falls behind, max_slot_wal_keep_size = 64MB"
r -c "SELECT '#   max_slot_wal_keep_size before: ' || pg_catalog.current_setting('max_slot_wal_keep_size')"
q -c "ALTER SYSTEM SET max_slot_wal_keep_size = '64MB'" -c "SELECT pg_catalog.pg_reload_conf()" >/dev/null
q -c "SELECT 1 FROM pg_catalog.pg_create_logical_replication_slot('behind', 'pgoutput')" >/dev/null
q -c "CREATE TABLE public.t_bulk (id int PRIMARY KEY, v int NOT NULL DEFAULT 0, pad text)" \
  -c "INSERT INTO public.t_bulk SELECT g, 0, repeat('x', 200) FROM generate_series(1, 200000) g"
r -c "SELECT '#   slot behind, before: wal_status ' || wal_status || ', safe_wal_size ' || coalesce(safe_wal_size::text, 'null') FROM pg_catalog.pg_replication_slots WHERE slot_name = 'behind'"
l0=$(psql "$U" -XAtc "SELECT pg_catalog.pg_current_wal_lsn()")
for _ in 1 2 3 4; do q -c "UPDATE public.t_bulk SET v = v + 1"; done
q -c "SELECT pg_catalog.pg_switch_wal()" -c CHECKPOINT -c "SELECT pg_catalog.pg_switch_wal()" -c CHECKPOINT >/dev/null
r -c "SELECT '#   WAL written since: ' || pg_catalog.pg_size_pretty(pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_current_wal_lsn(), '$l0'))"
r -c "SELECT '#   slot ' || slot_name || ': wal_status ' || coalesce(wal_status, 'null') || ', invalidation_reason ' || coalesce(invalidation_reason, 'null')
      FROM pg_catalog.pg_replication_slots ORDER BY slot_name"
echo "#   reading the slot behind:"
r -c "SELECT count(*) FROM pg_catalog.pg_logical_slot_peek_binary_changes('behind', NULL, NULL, 'proto_version', '1', 'publication_names', 'pub')" | sed 's/^/#     /'
docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | { grep -E 'invalidat|terminat' || true; } | head -5 | sed 's/^/#   server log: /'
