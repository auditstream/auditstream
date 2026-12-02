#!/usr/bin/env bash
# Applies the revision of `auditstream init --migrations alembic` with real Alembic and
# Flask-Migrate, in fresh projects with one existing revision `0001`:
#   alembic  `alembic init --template generic alembic`; init finds alembic/versions itself;
#   flask    `flask db init`; init writes to `--out migrations/versions`; `flask db upgrade`;
#   pinned   as alembic, under PGOPTIONS='-c search_path=pg_catalog,pg_temp' with
#            version_table_schema="public" in env.py (the init.md guidance).
# Each case checks one new revision chained to 0001, a single head, the search_path pin, that
# CPython reads exactly the statements of the plain SQL migration, the upgrade, and an insert
# tagged with the minimal-user comment recorded as usr_42 from a comment.
#
# Usage: alembic-e2e.sh <auditstream binary> <bin directory of a venv with alembic,
#        flask-migrate and psycopg> [case...]
# DATABASE_URL: a superuser URL of the server's maintenance database. Needs psql.
set -euo pipefail

cli="$(realpath "$1")"
venv_bin="$(realpath "$2")"
shift 2
(($# > 0)) || set -- alembic flask pinned
: "${DATABASE_URL:?set DATABASE_URL to a superuser URL of the maintenance database}"
server="${DATABASE_URL%/*}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fail() {
  echo "alembic-e2e ($case): $*" >&2
  exit 1
}

revision_0001() {
  cat <<'PY'
"""invoice and line_item"""
from alembic import op

revision = "0001"
down_revision = None
branch_labels = None
depends_on = None


def upgrade():
    op.execute("CREATE TABLE public.invoice (id bigint PRIMARY KEY, status text NOT NULL)")
    op.execute("CREATE TABLE public.line_item (id bigint PRIMARY KEY, invoice_id bigint NOT NULL REFERENCES public.invoice (id))")


def downgrade():
    op.execute("DROP TABLE public.line_item")
    op.execute("DROP TABLE public.invoice")
PY
}

for case in "$@"; do
  db="alembic_e2e_$case"
  psql -X -q -v ON_ERROR_STOP=1 -d "$DATABASE_URL" \
    -c "DROP DATABASE IF EXISTS $db" -c "CREATE DATABASE $db"
  db_url="$server/$db"
  sa_url="postgresql+psycopg://${server#*://}/$db"
  mkdir "$work/$case"
  cd "$work/$case"
  out=()
  run=()
  case $case in
    alembic | pinned)
      "$venv_bin/alembic" init --template generic alembic >/dev/null
      sed -i "s#^sqlalchemy.url = .*#sqlalchemy.url = $sa_url#" alembic.ini
      versions=alembic/versions
      run=("$venv_bin/alembic")
      if [[ $case == pinned ]]; then
        # Unqualified, Alembic would create pg_catalog.alembic_version under the pin.
        sed -i 's/connection=connection, target_metadata=target_metadata$/&, version_table_schema="public"/' alembic/env.py
        grep -q 'version_table_schema="public"' alembic/env.py || fail "could not edit env.py"
        run=(env "PGOPTIONS=-c search_path=pg_catalog,pg_temp" "${run[@]}")
      fi
      ;;
    flask)
      cat >app.py <<'PY'
import os

from flask import Flask
from flask_migrate import Migrate
from flask_sqlalchemy import SQLAlchemy

app = Flask(__name__)
app.config["SQLALCHEMY_DATABASE_URI"] = os.environ["ALEMBIC_E2E_URL"]
db = SQLAlchemy(app)
migrate = Migrate(app, db)
PY
      export FLASK_APP=app.py ALEMBIC_E2E_URL="$sa_url"
      "$venv_bin/flask" db init >/dev/null
      versions=migrations/versions
      out=(--out "$versions")
      run=("$venv_bin/flask" db)
      ;;
    *) fail "unknown case" ;;
  esac
  revision_0001 >"$versions/0001_init.py"
  "${run[@]}" upgrade head

  DATABASE_URL="$db_url" "$cli" init --migrations alembic \
    --table public.invoice --table public.line_item "${out[@]}"
  mapfile -t new < <(find "$versions" -name '*_auditstream.py')
  ((${#new[@]} == 1)) || fail "expected one new revision, got: ${new[*]}"
  grep -qx 'down_revision = "0001"' "${new[0]}" || fail "the revision does not chain to 0001"
  grep -qF "set_config('search_path', 'pg_catalog, pg_temp', true)" "${new[0]}" \
    || fail "the revision does not pin search_path"
  # CPython reads exactly the statements of the plain SQL migration, in order, the pin first.
  DATABASE_URL="$db_url" "$cli" init --migrations sql --out "$work/sql-$case" --dry-run \
    --table public.invoice --table public.line_item >"$work/sql-$case.sql"
  "$venv_bin/python" - "${new[0]}" "$work/sql-$case.sql" <<'PY' || fail "STATEMENTS differ from the SQL migration"
import ast, sys

tree = ast.parse(open(sys.argv[1], encoding="utf-8").read())
(statements,) = [ast.literal_eval(n.value) for n in tree.body
                 if isinstance(n, ast.Assign) and n.targets[0].id == "STATEMENTS"]
sql = open(sys.argv[2], encoding="utf-8").read()
assert "set_config('search_path', 'pg_catalog, pg_temp', true)" in statements[0]
# The whole sequence, laid out as the plain SQL format writes it (sql.rs format_transaction_script).
script = "BEGIN;\n\n" + "\n\n".join(s + ";" for s in statements) + "\n\nCOMMIT;\n"
assert sql.endswith(script), f"{len(statements)} statements"
PY
  heads="$("${run[@]}" heads | grep -c '(head)' || true)"
  ((heads == 1)) || fail "expected one head, got $heads"
  "${run[@]}" upgrade head

  psql -X -q -v ON_ERROR_STOP=1 -d "$db_url" -c \
    "INSERT INTO public.invoice (id, status) VALUES (1, 'open') /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'*/"
  got="$(psql -X -Atq -v ON_ERROR_STOP=1 -d "$db_url" -c \
    "SELECT (actor->>'id') || ' ' || actor_source FROM auditstream.changes")"
  [[ $got == "usr_42 comment" ]] || fail "recorded '$got', expected 'usr_42 comment'"
  echo "alembic-e2e ($case): ${new[0]} applied; recorded $got"
  cd "$work"
done
