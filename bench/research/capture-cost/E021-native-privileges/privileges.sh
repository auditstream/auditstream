#!/usr/bin/env bash
# E021: who can make the native capture functions write the history. rx_capture() inserts into
# auditstream.changes without the executor's privilege checks (E008, E009); it runs as a trigger, so the
# question is who can attach it to a table. No timing: every line is what the server returned.
#
#  1. Privileges: EXECUTE on auditstream.capture() and on the research functions, for PUBLIC and for app;
#     app's privileges on the history. app owns a schema of its own, so it can create tables there.
#  2. As app, with the functions' default privileges: a table of its own, named like an audited one, with
#     a trigger calling rx_capture(), then auditstream.capture(); an UPDATE; the history's rows for it.
#  3. REVOKE EXECUTE ... FROM PUBLIC on the research functions: app creates the trigger again; and the
#     trigger app created before the REVOKE fires again.
#
# Usage: AUDITSTREAM_BIN=<cli> CAPTURE_COST_IMAGE=auditstream-research-native:19-e020 lib/run.sh <this dir> <label> memory ./privileges.sh
set -euo pipefail
U=${DATABASE_URL:?}; BIN=${AUDITSTREAM_BIN:?}
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
r() { psql "$U" -XAt -F' | ' "$@" 2>&1 || true; }
APP_URL=${U/postgres:pg@/app:app@}
app() { psql "$APP_URL" -XAt -F' | ' "$@" 2>&1 || true; }

q -c "CREATE EXTENSION auditstream_research" -c "CREATE ROLE app LOGIN PASSWORD 'app'" -c "CREATE SCHEMA appschema AUTHORIZATION app"
q -c "CREATE TABLE public.orders (id int PRIMARY KEY, v int NOT NULL DEFAULT 0)" -c "INSERT INTO public.orders VALUES (1)" \
  -c "GRANT SELECT, UPDATE ON public.orders TO app"
"$BIN" --database-url "$U" init --migrations sql --table public.orders --app-role app >/dev/null
q -f migrations/*_auditstream.sql >/dev/null
echo "# $("$BIN" --version)"
args=$(psql "$U" -XAtc "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger WHERE tgrelid = 'public.orders'::regclass AND tgname = 'auditstream_update'" | grep -o "capture(.*)" | sed 's/^capture//')

echo "## 1. privileges"
r -c "SELECT '#   ' || p.oid::regprocedure || ': owner ' || pg_catalog.pg_get_userbyid(p.proowner) || ', SECURITY DEFINER ' || p.prosecdef
        || ', proacl ' || coalesce(p.proacl::text, 'NULL (the default: EXECUTE for PUBLIC)')
        || ', app may execute ' || pg_catalog.has_function_privilege('app', p.oid, 'EXECUTE')
      FROM pg_catalog.pg_proc p WHERE p.oid IN ('auditstream.capture()'::regprocedure, 'rx_capture()'::regprocedure,
        'rx_capture_lp()'::regprocedure, 'rx_capture_msg()'::regprocedure) ORDER BY 1"
r -c "SELECT '#   app on auditstream.changes: INSERT ' || pg_catalog.has_table_privilege('app', 'auditstream.changes', 'INSERT')
        || ', SELECT ' || pg_catalog.has_table_privilege('app', 'auditstream.changes', 'SELECT')
        || '; app may create in appschema: ' || pg_catalog.has_schema_privilege('app', 'appschema', 'CREATE')"
echo "#   app's direct INSERT into the history:"
app -c "INSERT INTO auditstream.changes (source, schema_name, table_name, table_oid, op, db_user, schema_version) VALUES ('db', 'public', 'orders', 1, 'UPDATE', 'x', 1)" | sed 's/^/#     /'

count() { r -c "SELECT '#     history rows for appschema.orders: ' || count(*) || coalesce(', ' || string_agg(DISTINCT db_user || ' ' || op, ', '), '') FROM auditstream.changes WHERE schema_name = 'appschema'"; }
echo "## 2. as app, default privileges"
app -c "CREATE TABLE appschema.orders (id int PRIMARY KEY, v int NOT NULL DEFAULT 0)" -c "INSERT INTO appschema.orders VALUES (1)" | sed 's/^/#     /'
echo "#   CREATE TRIGGER ... EXECUTE FUNCTION rx_capture$args:"
app -c "CREATE TRIGGER t_native AFTER UPDATE ON appschema.orders FOR EACH ROW EXECUTE FUNCTION rx_capture$args" | sed 's/^/#     /'
echo "#   CREATE TRIGGER ... EXECUTE FUNCTION auditstream.capture$args:"
app -c "CREATE TRIGGER t_plpgsql AFTER UPDATE ON appschema.orders FOR EACH ROW EXECUTE FUNCTION auditstream.capture$args" | sed 's/^/#     /'
echo "#   UPDATE appschema.orders, as app:"
app -c "UPDATE appschema.orders SET v = v + 1 WHERE id = 1" | sed 's/^/#     /'
count

echo "## 3. after REVOKE EXECUTE ON FUNCTION rx_capture(), rx_capture_lp(), rx_capture_msg() FROM PUBLIC"
q -c "REVOKE EXECUTE ON FUNCTION rx_capture(), rx_capture_lp(), rx_capture_msg() FROM PUBLIC"
r -c "SELECT '#   app may execute rx_capture(): ' || pg_catalog.has_function_privilege('app', 'rx_capture()', 'EXECUTE')"
echo "#   a new trigger, as app:"
app -c "CREATE TRIGGER t_native2 AFTER UPDATE ON appschema.orders FOR EACH ROW EXECUTE FUNCTION rx_capture$args" | sed 's/^/#     /'
echo "#   UPDATE appschema.orders again, as app (the trigger created before the REVOKE is still there):"
app -c "UPDATE appschema.orders SET v = v + 1 WHERE id = 1" | sed 's/^/#     /'
count
echo "#   triggers in the database that call the research functions, outside auditstream's own:"
r -c "SELECT '#     ' || t.tgrelid::regclass || ' ' || t.tgname || ' -> ' || t.tgfoid::regproc || ' (table owner ' || pg_catalog.pg_get_userbyid(c.relowner) || ')'
      FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
      WHERE t.tgfoid IN ('rx_capture()'::regprocedure, 'rx_capture_lp()'::regprocedure, 'rx_capture_msg()'::regprocedure, 'auditstream.capture()'::regprocedure)
        AND NOT t.tgisinternal ORDER BY 1"
