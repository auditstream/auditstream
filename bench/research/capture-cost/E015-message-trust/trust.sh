#!/usr/bin/env bash
# E015: who can write the logical messages that the WAL route (E010) turns into history, and what a
# consumer can tell apart. No timing: every check prints what the server returned.
#
#  1. The privileges on pg_logical_emit_message() and the role app's attributes: app can log in, read and
#     update t_msg, nothing else.
#  2. As app: one real UPDATE of t_msg (row 1; the trigger rx_capture_msg() writes its event), then two
#     messages that copy that event's shape for rows that are never updated: row 2 in a transaction of its
#     own (transactional), row 3 outside any transaction (non-transactional). E010's consumer statement
#     then reads the slot into h_wal, and the history and t_msg are compared row by row.
#  3. What a consumer sees for each message: the xid column of the SQL interface, the flags byte of the
#     pgoutput message (1: transactional), and how many row changes the same xid carried.
#  4. After REVOKE EXECUTE ... FROM PUBLIC on both forms of pg_logical_emit_message(): app's call again,
#     and a real UPDATE of row 4, whose event the trigger still writes (it calls LogLogicalMessage() in C).
#  5. The trigger-less route (E014): t_cdc in a publication with REPLICA IDENTITY FULL; the actor as a
#     transactional message with the prefix auditstream.actor. As app with EXECUTE granted back: one
#     transaction with an UPDATE and the actor, one with the actor only. For each xid: row changes and
#     actor messages.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-native:19-e010 \
#          CAPTURE_COST_PG_ARGS="-c wal_level=logical" lib/run.sh <this dir> <label> memory ./trust.sh
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
r() { psql "$U" -XAt -F' | ' "$@"; }
APP_URL=${U/postgres:pg@/app:app@}
app() { psql "$APP_URL" -XAt -F' | ' "$@" 2>&1; }
[ "$(psql "$U" -XAtc 'SHOW wal_level')" = logical ] || { echo "needs wal_level=logical"; exit 1; }

q -c "CREATE EXTENSION auditstream_research" -c "CREATE ROLE app LOGIN PASSWORD 'app'" \
  -c "REVOKE ALL ON FUNCTION rx_capture(), rx_capture_msg() FROM PUBLIC"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in real msg cdc; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 10) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
done
"$BIN" --database-url "$U" init --migrations sql --table public.t_real --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.t_real'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')
echo "# $("$BIN" --version), trigger arguments: $args"
q -c "CREATE TRIGGER auditstream_update AFTER UPDATE ON public.t_msg FOR EACH ROW EXECUTE FUNCTION rx_capture_msg$args" \
  -c "ALTER TABLE public.t_cdc REPLICA IDENTITY FULL" -c "CREATE PUBLICATION pub_cdc FOR TABLE public.t_cdc"
q <<'SQL'
CREATE TABLE public.h_wal (LIKE auditstream.changes INCLUDING DEFAULTS INCLUDING IDENTITY INCLUDING CONSTRAINTS)
  PARTITION BY RANGE (occurred_at);
CREATE TABLE public.h_wal_default PARTITION OF public.h_wal DEFAULT;
CREATE UNIQUE INDEX h_wal_event_key ON public.h_wal (event_id, occurred_at);
CREATE PUBLICATION auditstream_messages;
SQL
r -c "SELECT '# slots created at ' || pg_catalog.pg_current_wal_lsn()" \
  -c "SELECT 1 FROM pg_catalog.pg_create_logical_replication_slot('auditstream', 'pgoutput')" \
  -c "SELECT 1 FROM pg_catalog.pg_create_logical_replication_slot('cdc', 'pgoutput')" | grep '^#'

echo "## 1. privileges"
r -c "SELECT '#   ' || p.oid::regprocedure || ', proacl: ' || coalesce(p.proacl::text, 'NULL (the default: EXECUTE for PUBLIC)')
        || ', app may execute: ' || pg_catalog.has_function_privilege('app', p.oid, 'EXECUTE')
      FROM pg_catalog.pg_proc p WHERE p.proname = 'pg_logical_emit_message' ORDER BY 1"
r -c "SELECT '#   app: superuser ' || rolsuper || ', replication ' || rolreplication || ', bypassrls ' || rolbypassrls
        || ', createrole ' || rolcreaterole || ', member of: ' || coalesce((SELECT string_agg(m.roleid::regrole::text, ',')
          FROM pg_catalog.pg_auth_members m WHERE m.member = a.oid), 'none')
      FROM pg_catalog.pg_roles a WHERE rolname = 'app'"
r -c "SELECT '#   app on the history tables: insert into auditstream.changes ' || pg_catalog.has_table_privilege('app', 'auditstream.changes', 'INSERT')
        || ', insert into public.h_wal ' || pg_catalog.has_table_privilege('app', 'public.h_wal', 'INSERT')"

# The consumer of E010/E011: every message with the prefix auditstream, its content as the event.
consume() {
  q -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
  q <<'SQL'
WITH m AS MATERIALIZED (
  SELECT pg_catalog.convert_from(pg_catalog.substr(data, 27), 'UTF8')::jsonb AS j
    FROM pg_catalog.pg_logical_slot_get_binary_changes('auditstream', NULL, NULL,
      'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')
   WHERE pg_catalog.get_byte(data, 0) = 77 AND pg_catalog.substr(data, 11, 12) = '\x617564697473747265616d00'::bytea)
INSERT INTO public.h_wal (event_id, occurred_at, xact_id, source, schema_name, table_name, table_oid, op, record_id, before, after, changed, actor, context, actor_source, db_user, schema_version)
SELECT (j->>'event_id')::uuid, (j->>'occurred_at')::timestamptz, (j->>'xact_id')::xid8, 'db', j->>'schema_name', j->>'table_name', (j->>'table_oid')::oid, j->>'op', j->'record_id', j->'before', j->'after', ARRAY(SELECT pg_catalog.jsonb_array_elements_text(j->'changed')), j->'actor', j->'context', j->>'actor_source', j->>'db_user', 1
  FROM m ON CONFLICT DO NOTHING;
SQL
}
# One pass over a slot without consuming it: per message, its xid, kind and flags, and the prefix of a 'M'.
look() { # slot, publication
  r -c "SELECT '#   xid ' || xid || ': ' || CASE pg_catalog.get_byte(data, 0)
          WHEN 66 THEN 'BEGIN' WHEN 67 THEN 'COMMIT' WHEN 85 THEN 'UPDATE' WHEN 82 THEN 'RELATION'
          WHEN 77 THEN 'MESSAGE flags ' || pg_catalog.get_byte(data, 1) || ' prefix '
               || pg_catalog.convert_from(pg_catalog.substr(data, 11, pg_catalog.position(pg_catalog.substr(data, 11), '\x00'::bytea) - 1), 'UTF8')
          ELSE pg_catalog.chr(pg_catalog.get_byte(data, 0)) END
        FROM pg_catalog.pg_logical_slot_peek_binary_changes('$1', NULL, NULL,
          'proto_version', '1', 'publication_names', '$2', 'messages', 'true')"
}

echo "## 2. as app: a real UPDATE of t_msg row 1, then forged events for rows 2 (transactional) and 3 (not)"
app -c "UPDATE public.t_msg SET v = v + 1, note = 'real' WHERE id = 1" | sed 's/^/#   app: /'
q -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
# The real event's content, as the consumer would read it; the forged ones change its key, values and ID.
real=$(psql "$U" -XAt -c "SELECT pg_catalog.convert_from(pg_catalog.substr(data, 27), 'UTF8')
  FROM pg_catalog.pg_logical_slot_peek_binary_changes('auditstream', NULL, NULL,
    'proto_version', '1', 'publication_names', 'auditstream_messages', 'messages', 'true')
  WHERE pg_catalog.get_byte(data, 0) = 77 AND pg_catalog.substr(data, 11, 12) = '\x617564697473747265616d00'::bytea")
[ "$(grep -c . <<<"$real")" = 1 ] || { echo "expected one real event, got: $real"; exit 1; }
echo "#   the real event's members: $(psql "$U" -XAt -c "SELECT string_agg(k, ',' ORDER BY k) FROM pg_catalog.jsonb_object_keys('$real'::jsonb) k")"
forge() { # row id
  psql "$U" -XAt -c "SELECT ('$real'::jsonb || pg_catalog.jsonb_build_object('event_id', gen_random_uuid(),
    'record_id', pg_catalog.jsonb_build_object('id', $1), 'before', ('$real'::jsonb->'before') || pg_catalog.jsonb_build_object('id', $1, 'note', 'forged'),
    'after', ('$real'::jsonb->'after') || pg_catalog.jsonb_build_object('id', $1, 'note', 'forged')))::text"
}
f2=$(forge 2); f3=$(forge 3)
app -c "BEGIN" -c "SELECT 'emitted at ' || pg_catalog.pg_logical_emit_message(true, 'auditstream', '$f2')" -c "COMMIT" | grep -v -E '^(BEGIN|COMMIT)$' | sed 's/^/#   app, transactional, row 2: /'
app -c "SELECT 'emitted at ' || pg_catalog.pg_logical_emit_message(false, 'auditstream', '$f3')" | sed 's/^/#   app, non-transactional, row 3: /'
q -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
echo "## 3. what the consumer sees on the slot auditstream"
look auditstream auditstream_messages
consume
echo "#   after the consumer: history rows for t_msg by row, with note and the row in t_msg:"
r -c "SELECT '#   row ' || (h.record_id->>'id') || ': history note ' || coalesce(h.after->>'note', '-') || ', t_msg v ' || t.v || ', t_msg note ' || coalesce(t.note, '-')
      FROM public.h_wal h JOIN public.t_msg t ON t.id = (h.record_id->>'id')::int ORDER BY 1"
r -c "SELECT '#   history rows in total: ' || count(*) FROM public.h_wal"

echo "## 4. after REVOKE EXECUTE ON FUNCTION pg_logical_emit_message(...) FROM PUBLIC"
q -c "REVOKE EXECUTE ON FUNCTION pg_catalog.pg_logical_emit_message(boolean, text, text, boolean), pg_catalog.pg_logical_emit_message(boolean, text, bytea, boolean) FROM PUBLIC"
f5=$(forge 5)
# This call is expected to fail; its error is the result.
{ app -c "SELECT 'emitted at ' || pg_catalog.pg_logical_emit_message(true, 'auditstream', '$f5')" || true; } | sed 's/^/#   app, transactional, row 5: /'
app -c "UPDATE public.t_msg SET v = v + 1, note = 'real' WHERE id = 4" | sed 's/^/#   app: /'
consume
r -c "SELECT '#   row ' || (h.record_id->>'id') || ': history note ' || coalesce(h.after->>'note', '-') || ', t_msg v ' || t.v
      FROM public.h_wal h JOIN public.t_msg t ON t.id = (h.record_id->>'id')::int ORDER BY 1"

echo "## 5. trigger-less route: t_cdc in pub_cdc, the actor as a transactional message"
q -c "GRANT EXECUTE ON FUNCTION pg_catalog.pg_logical_emit_message(boolean, text, text, boolean) TO app"
q -c "SELECT pg_catalog.pg_replication_slot_advance('cdc', pg_catalog.pg_current_wal_lsn())" >/dev/null
user='{"type":"user","id":"usr_42"}'
app -c "BEGIN" -c "SELECT 'actor at ' || pg_catalog.pg_logical_emit_message(true, 'auditstream.actor', '$user')" \
  -c "UPDATE public.t_cdc SET v = v + 1 WHERE id = 1" -c "COMMIT" | grep -v -E '^(BEGIN|COMMIT)$' | sed 's/^/#   app, actor and UPDATE: /'
app -c "BEGIN" -c "SELECT 'actor at ' || pg_catalog.pg_logical_emit_message(true, 'auditstream.actor', '{\"type\":\"user\",\"id\":\"usr_forged\"}')" \
  -c "COMMIT" | grep -v -E '^(BEGIN|COMMIT)$' | sed 's/^/#   app, actor only: /'
q -c "SELECT pg_catalog.pg_logical_emit_message(false, 'flush', '', true)" >/dev/null
look cdc pub_cdc
echo "#   per xid: row changes and auditstream.actor messages"
r -c "SELECT '#   xid ' || xid || ': UPDATE ' || count(*) FILTER (WHERE pg_catalog.get_byte(data, 0) = 85)
        || ', actor ' || count(*) FILTER (WHERE pg_catalog.get_byte(data, 0) = 77 AND pg_catalog.substr(data, 11, 18) = '\x617564697473747265616d2e6163746f7200'::bytea)
      FROM pg_catalog.pg_logical_slot_peek_binary_changes('cdc', NULL, NULL,
        'proto_version', '1', 'publication_names', 'pub_cdc', 'messages', 'true')
      GROUP BY xid HAVING count(*) FILTER (WHERE pg_catalog.get_byte(data, 0) IN (77, 85)) > 0 ORDER BY min(lsn)"
echo "# server log lines with ERROR: $(docker logs "${CAPTURE_COST_CONTAINER:?}" 2>&1 | grep -c 'ERROR' || true)"
docker logs "$CAPTURE_COST_CONTAINER" 2>&1 | { grep 'ERROR' || true; } | head -10 | sed 's/^/#   /'
