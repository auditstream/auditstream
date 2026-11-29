#!/usr/bin/env bash
# Runs the auditstream CLI through a connection pooler next to an application client and checks
# that the CLI never changes the search_path other clients of the pooler see, and that it binds
# none of the look-alike operators, functions and catalogs planted in `public` while the
# database's search_path puts `public` ahead of `pg_catalog`:
#   1. Creates database $SP_DB (direct, as ADMIN_URL), installs capture on two tables (one
#      partitioned) and seeds history, then plants the objects and sets the hostile search_path.
#   2. Runs an application client through APP_URL in a loop (`SHOW search_path` and a query on an
#      unqualified table name) while the CLI runs init, status, verify, history and export
#      through APP_URL for $ROUNDS rounds.
#   3. With MIGRATE_URL (a role that may apply migrations, through the pooler), also applies a
#      generated migration that fails partway, then the same migration in full, during the loop.
#   4. Fails unless the client saw no error and never saw the CLI's search_path, every CLI run
#      exited 0 or 1, and no planted object ran.
#
# Required env: ADMIN_URL (direct superuser URL), APP_URL (URL through the pooler; its database
#               name is replaced with $SP_DB).
# Optional env: AUDITSTREAM_BIN (default: built with cargo), PLANT_BIN (the testkit's plant_search_path example;
#               default: run with cargo), MIGRATE_URL, SP_DB (default
#               auditstream_search_path), ROUNDS (default 10), PLANT (default 1; 0 skips step 1's
#               planting and the hostile search_path).
set -euo pipefail

DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "$DIR/../.." && pwd)

: "${ADMIN_URL:?ADMIN_URL must be set (direct PostgreSQL superuser URL)}"
: "${APP_URL:?APP_URL must be set (URL through the pooler)}"
SP_DB=${SP_DB:-auditstream_search_path}
ROUNDS=${ROUNDS:-10}
PLANT=${PLANT:-1}
PINNED="pg_catalog, pg_temp"

with_db() { sed -E "s#^(postgres(ql)?://[^/]*)/[^?]*#\1/$SP_DB#" <<<"$1"; }
ADMIN_DB=$(with_db "$ADMIN_URL")
APP_DB=$(with_db "$APP_URL")
APP_ROLE=$(sed -E 's#^postgres(ql)?://([^:@/]*).*#\2#' <<<"$APP_URL")

if [ -z "${AUDITSTREAM_BIN:-}" ]; then
  (cd "$REPO_ROOT" && cargo build -q -p auditstream)
  AUDITSTREAM_BIN="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/auditstream"
fi
plant_sql() {
  if [ -n "${PLANT_BIN:-}" ]; then "$PLANT_BIN" "$@"; else (cd "$REPO_ROOT" && cargo run -q -p auditstream-testkit --example plant_search_path -- "$@"); fi
}

WORK=$(mktemp -d)
STOP="$WORK/stop"
trap 'touch "$STOP"; wait 2>/dev/null || true; rm -rf "$WORK"' EXIT

echo "==> Step 1: database $SP_DB with capture installed$([ "$PLANT" = 1 ] && echo ", planted objects and search_path = public, pg_catalog")"
psql "$ADMIN_URL" -qX -v ON_ERROR_STOP=1 -c "DROP DATABASE IF EXISTS \"$SP_DB\" WITH (FORCE)" -c "CREATE DATABASE \"$SP_DB\"" >/dev/null
psql "$ADMIN_DB" -qX -v ON_ERROR_STOP=1 >/dev/null <<SQL
CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL);
CREATE TABLE public.orders (id int NOT NULL, region text NOT NULL, total int,
  PRIMARY KEY (id, region)) PARTITION BY LIST (region);
CREATE TABLE public.orders_eu PARTITION OF public.orders FOR VALUES IN ('eu');
CREATE TABLE public.orders_us PARTITION OF public.orders FOR VALUES IN ('us');
SQL
mkdir -p "$WORK/install"
printf '[capture]\ntables = ["public.invoice", "public.orders"]\n' >"$WORK/install/auditstream.toml"
if [ "$(psql "$ADMIN_DB" -XAt -c "SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname = '$APP_ROLE'")" != t ]; then
  psql "$ADMIN_DB" -qX -v ON_ERROR_STOP=1 -c "GRANT SELECT, INSERT, UPDATE ON public.invoice, public.orders TO \"$APP_ROLE\"" >/dev/null
  printf 'app_roles = ["%s"]\n' "$APP_ROLE" >>"$WORK/install/auditstream.toml"
  echo "$APP_ROLE" >"$WORK/app_role"
fi
(cd "$WORK/install" && "$AUDITSTREAM_BIN" --database-url "$ADMIN_DB" init --migrations sql >/dev/null)
MIGRATION=$(ls "$WORK"/install/migrations/*.sql | head -1)
psql "$ADMIN_DB" -qX -v ON_ERROR_STOP=1 -f "$MIGRATION" >/dev/null
if [ -s "$WORK/app_role" ]; then
  psql "$ADMIN_DB" -qX -v ON_ERROR_STOP=1 -c "GRANT USAGE ON SCHEMA auditstream TO \"$APP_ROLE\"" \
    -c "GRANT SELECT ON auditstream.changes TO \"$APP_ROLE\"" >/dev/null
fi
psql "$ADMIN_DB" -qX -v ON_ERROR_STOP=1 -c "INSERT INTO public.invoice VALUES (1, 'open'), (2, 'sent')" \
  -c "INSERT INTO public.orders VALUES (1, 'eu', 10)" -c "UPDATE public.orders SET region = 'us' WHERE id = 1" >/dev/null
if [ "$PLANT" = 1 ]; then
  plant_sql | psql "$ADMIN_DB" -qX -v ON_ERROR_STOP=1 >/dev/null
  psql "$ADMIN_DB" -qX -c "ALTER DATABASE \"$SP_DB\" SET search_path = public, pg_catalog" >/dev/null
fi

echo "==> Step 2: application client and $ROUNDS CLI rounds through the pooler"
client_loop() {
  local n=0
  while [ ! -e "$STOP" ]; do
    n=$((n + 1))
    printf 'SHOW search_path;\nSELECT count(*) FROM invoice;\n%.0s' $(seq 1 50) |
      psql "$APP_DB" -XAt >>"$WORK/client.out" 2>>"$WORK/client.err" || true
  done
  echo "$n" >"$WORK/client.batches"
}
client_loop &
CLIENT_PID=$!

cli_failures=0
cli_runs=0
run_cli() {
  local rc=0
  (cd "$WORK/cli" && "$AUDITSTREAM_BIN" --database-url "$APP_DB" "$@" >>"$WORK/cli.out" 2>>"$WORK/cli.err") || rc=$?
  cli_runs=$((cli_runs + 1))
  if [ "$rc" -gt 1 ]; then
    cli_failures=$((cli_failures + 1))
    echo "   CLI $1 exited $rc: $(tail -1 "$WORK/cli.err")" >&2
  fi
}
mkdir -p "$WORK/cli"
cp "$WORK/install/auditstream.toml" "$WORK/cli/"
for _ in $(seq 1 "$ROUNDS"); do
  run_cli init --migrations sql --out "$WORK/cli/migrations"
  run_cli status
  run_cli verify
  run_cli history --table invoice --format json
  run_cli export
done

if [ -n "${MIGRATE_URL:-}" ]; then
  echo "==> Step 3: migrations through the pooler (one fails partway)"
  MIGRATE_DB=$(with_db "$MIGRATE_URL")
  # Fail right after the pin statement, with the transaction still open.
  python3 - "$MIGRATION" "$WORK/failing.sql" <<'PY'
import sys
src = open(sys.argv[1]).read()
marker = "PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);\nEND\n$$;\n"
i = src.index(marker) + len(marker)
open(sys.argv[2], "w").write(src[:i] + "\nSELECT pg_catalog.pg_sleep(0.5);\nSELECT 1 / 0;\n" + src[i:])
PY
  if psql "$MIGRATE_DB" -qX -v ON_ERROR_STOP=1 -f "$WORK/failing.sql" >/dev/null 2>"$WORK/failing.err"; then
    echo "FAIL: the failing migration applied" >&2
    exit 1
  fi
  grep -q "division by zero" "$WORK/failing.err" || { cat "$WORK/failing.err" >&2; exit 1; }
  psql "$MIGRATE_DB" -qX -v ON_ERROR_STOP=1 -f "$MIGRATION" >/dev/null 2>"$WORK/full.err" || { cat "$WORK/full.err" >&2; exit 1; }
  echo "   failing migration stopped at its injected error; full migration applied"
fi

touch "$STOP"
wait "$CLIENT_PID"

statements=$(grep -c . "$WORK/client.out" || true)
pinned=$(grep -cxF "$PINNED" "$WORK/client.out" || true)
errors=$(grep -ci "error" "$WORK/client.err" || true)
hits=0
if [ "$PLANT" = 1 ]; then
  hits=$(plant_sql hits | psql "$ADMIN_DB" -XAt | grep -c . || true)
fi
echo "client: $statements results in $(cat "$WORK/client.batches") sessions, $errors errors, $pinned times search_path = $PINNED"
echo "CLI: $cli_runs runs, $cli_failures exited above 1; planted objects that ran: $hits"
if [ "$errors" -gt 0 ]; then sort "$WORK/client.err" | uniq -c | head -5 >&2; fi
if [ "$hits" -gt 0 ]; then plant_sql hits | psql "$ADMIN_DB" -XAt | head -10 >&2; fi
psql "$ADMIN_URL" -qX -c "DROP DATABASE IF EXISTS \"$SP_DB\" WITH (FORCE)" >/dev/null
if [ "$errors" -gt 0 ] || [ "$pinned" -gt 0 ] || [ "$cli_failures" -gt 0 ] || [ "$hits" -gt 0 ]; then
  echo "FAIL" >&2
  exit 1
fi
echo "PASSED"
