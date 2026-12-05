# `auditstream init`

> **Public contract:** Flags, default output directories, file layouts and exit codes are part of the engine public contract governed by [Releases: Version policy](../../handbook/releases.md#version-policy).

`auditstream init` introspects your PostgreSQL database, validates the selected tables and excluded columns, and writes an idempotent capture migration.
It writes migration files and updates `auditstream.toml` only.
Apply the generated files using your project's own migration tool: Prisma Migrate for the `prisma` format, Drizzle's migrator for the `drizzle` format, `psql` (ideally `psql -1 -v ON_ERROR_STOP=1 -f <file>`) for the `sql` format, and `alembic upgrade head` (or `flask db upgrade` with Flask-Migrate) for the `alembic` format.

## Synopsis

```sh
auditstream [GLOBAL OPTIONS] init [OPTIONS]
```

## Options

| Flag | Value | Default | Description |
| --- | --- | --- | --- |
| `--migrations` | `prisma`, `drizzle`, `sql`, or `alembic` | `migrations.format` in config, or autodetected from workspace | Target migration format |
| `--table` | `<[schema.]table>` | `capture.tables` in config | Table to audit (repeatable; unqualified names default to `public`) |
| `--exclude` | `<schema.table.column>` | `capture.exclude` in config | Column omitted from `before` and `after` images (repeatable) |
| `--app-role` | PostgreSQL role name | none | Application role that may read the history and call `log_event()` (repeatable). It is added to `capture.app_roles` and written to `auditstream.toml`; it never removes a configured role, because the migration revokes the privileges of unlisted ones |
| `--out` | `<dir>` | Format default (below) | Output directory for generated migration files |
| `--dry-run` | — | off | Print generated SQL on stdout without writing any files or changing config |

Flags other than `--app-role` override the corresponding keys in `auditstream.toml`.
Unqualified CLI `--table <name>` values resolve to `public.<name>` and are written normalized as `public.<name>` in `auditstream.toml`.
They never resolve through the database's or the role's `search_path`: the CLI runs every query in a transaction that sets `search_path = pg_catalog, pg_temp` for that transaction only.
Tables read from `auditstream.toml` (`capture.tables`) and `--exclude` entries require explicit schema qualification.

## Migration layout autodetection

When neither `--migrations` nor `migrations.format` in `auditstream.toml` is set, `init` inspects the current working directory:

- `prisma/` directory or `prisma.config.{ts,js,mjs,cjs,mts,cts}` -> `prisma`
- `drizzle/` directory or `drizzle.config.{ts,js,mjs,cjs,mts,cts,json}` -> `drizzle`
- `alembic.ini` or `migrations/alembic.ini` (Flask-Migrate) -> `alembic`
- `migrations/` directory (when no Prisma, Drizzle or Alembic markers exist) -> `sql`

If markers of more than one of Prisma, Drizzle and Alembic exist, or if no layout is detected, `init` exits with code `2` and prompts you to pass `--migrations prisma|drizzle|sql|alembic`.

**Changed (CLI contract):** a `migrations/` directory that holds `alembic.ini`, as Flask-Migrate creates it, used to be detected as `sql` and got a plain SQL file in `migrations/` that nothing applied.
It is now detected as `alembic` and gets an Alembic revision in `migrations/versions`.
A root `alembic.ini` next to a `migrations/` directory (as `alembic init migrations` creates it), which used to give `sql` (a plain SQL file in Alembic's script directory), now gives `alembic`.
`alembic.ini` with Prisma or Drizzle markers, which used to give `prisma` or `drizzle`, now exits with code `2` as ambiguous.
Pass `--migrations sql` (or set `migrations.format = "sql"`) to keep the old behavior.

## Default directories and file layouts

| Format | Default `--out` | File layout |
| --- | --- | --- |
| `prisma` | `prisma/migrations` | `<out>/<YYYYMMDDHHMMSS>_auditstream/migration.sql` |
| `drizzle` (0.45) | `drizzle` | `<out>/<NNNN>_auditstream.sql` plus updated `<out>/meta/_journal.json` |
| `drizzle` (1.x) | `drizzle` | `<out>/<YYYYMMDDHHMMSS>_auditstream/migration.sql` (no journal file) |
| `sql` | `migrations` | `<out>/<YYYYMMDDHHMMSS>_auditstream.sql` wrapped in `BEGIN; ... COMMIT;` |
| `alembic` | The versions directory named by `alembic.ini` (below) | `<out>/<YYYYMMDDHHMMSS>_auditstream.py`, an Alembic revision |

Drizzle layout detection checks for `<out>/meta/_journal.json`.
When that file exists, `init` writes the 0.45 numbered format and appends one journal entry.
Otherwise it writes the Drizzle 1.x folder format.
All Drizzle files separate statements with `--> statement-breakpoint` comments.

## Alembic

Without `--out` or `migrations.dir`, `init` reads `alembic.ini` in the working directory, then `migrations/alembic.ini` (where Flask-Migrate keeps it), statically: no Python runs.
Sections are delimited as Python's `configparser` does: a line that starts with `[` and has a later `]` opens the section named up to the last `]`, so `[post_write_hooks] ; hooks` ends `[alembic]`.
The versions directory is the single entry of `[alembic] version_locations` when it is set, otherwise `<script_location>/versions`, with `%(here)s` replaced by the directory of the ini file.
Without `script_location`, `migrations/alembic.ini` (Flask-Migrate's has none) uses its own directory as the script location, and a root `alembic.ini` exits with code `2` and asks for `--out`.
Several `version_locations` entries, a `package:resource` location, or a missing `alembic.ini` exit with code `2` and ask for `--out`.
With `recursive_version_locations = true`, revisions in subdirectories are read too.
Alembic settings in `pyproject.toml` are not read: pass `--out`.

The revision's `down_revision` is the single head of the versions directory (`None` when it holds no revision).
With several heads, `init` exits with code `2` and names them: run `alembic merge` first.
The revisions are read statically too: `init` takes the top-level `revision` and `down_revision` assignments (a string, a tuple or list of strings, or `None`), and exits with code `2` when one of them is assigned in the body of an `if`, `try` or other compound statement.
Other ways of binding these names are not followed: tuple unpacking (`revision, x = ...`), `import ... as revision`, `for` and `with` targets, `:=`, and `global` inside a function; keep the plain assignments that Alembic's templates write.
A revision file it cannot read also exits with code `2` and names the file.

The revision embeds the same statements as the other formats, `search_path` pin and check first, and runs them one by one in the transaction Alembic opens around `upgrade()`.
Apply it with `alembic upgrade head`, or `flask db upgrade` with Flask-Migrate.
The revision is forward-only: `downgrade()` raises, and so does an offline `alembic upgrade --sql` (use `--migrations sql` for a SQL script).
`--dry-run` prints the Python source of the revision.

Alembic's own queries are not pinned.
The pin covers the statements of the Auditstream revision only: Alembic reads and updates the `alembic_version` table before and after them in the same session, and autogenerate inspects the catalog, under the connection's own `search_path`.
When the database's owner, or anyone who can change its or the role's settings, is not trusted, run the migrations on a direct connection with `PGOPTIONS='-c search_path=pg_catalog,pg_temp'` (libpq reads it for both `alembic upgrade head` and `flask db upgrade`).
With that pin, Alembic's default `env.py` fails with `permission denied to create "pg_catalog.alembic_version"`, because the version table name is unqualified: set `version_table_schema` (for example `"public"`) in `context.configure(...)` in `env.py`, or pass `Migrate(app, db, version_table_schema="public")` with Flask-Migrate.
Every other revision then has to schema-qualify the names it uses.

## Migration lock waits

Generated migrations honor the PostgreSQL `lock_timeout` on the connection that applies them.
When it is zero (unlimited), the migration sets a five-second timeout for each lock acquisition
and restores the unlimited setting in its last statement, so later migrations in the same
transaction keep their own setting.
Plain SQL files open an explicit transaction. Prisma applies each migration file as one implicit
transaction, and transactional Drizzle runners apply every pending migration in one transaction.

To choose a different timeout for Prisma or Drizzle, set a PostgreSQL default for the migration
role (for example `ALTER ROLE migrator SET lock_timeout = '2s'`), or pass
`options=-c%20lock_timeout=2000` in the migration connection string when you cannot run `ALTER ROLE`.
When applying a file with `psql`, you can run `SET lock_timeout = '2s'` in the same session.

A refresh migration does not block writes to `auditstream.changes` while it waits for an audited
table: it skips history indexes that already exist and creates missing future monthly partitions
after its trigger statements. Creating a partition locks `changes` until the migration commits.
Run `auditstream verify --fix` before applying a refresh to create upcoming partitions in a
separate short transaction instead.

Auditstream migrations must run inside a single transaction so `lock_timeout`, DDL atomicity, and
the temporary owner role self-grant/revocation on PostgreSQL 16+ stay intact. Runners that
commit each statement separately — such as Drizzle's stateless Neon HTTP migrator or `psql -f` on a
Prisma file without `--single-transaction` — are rejected before any DDL runs. Use a transactional
migrator (Prisma Migrate, `psql`, or Drizzle with `node-postgres`, `postgres.js`, or the Neon
WebSocket `neon-serverless` driver) to apply migrations; `@auditstream/drizzle/neon-http` remains
fully supported for application queries.

Every generated file starts by pinning `search_path` to `pg_catalog, pg_temp` for its transaction.
Its second statement checks that the pin is in effect. When it is not (because the runner sent the
first statement in a transaction of its own), it pins `search_path` for the rest of the session,
prints a warning and, before anything changes, ends the session when it can; non-interactive `psql`
then exits with status 2. It resets `role` for the session first, so a database or role `role`
setting that makes `current_user` a role that may not end the session does not keep it open. When
the session still cannot be ended (`EXECUTE` on `pg_terminate_backend` revoked from a non-superuser
runner), the session keeps `search_path = pg_catalog, pg_temp`: a runner that ignores errors, such
as `psql -f` without `-v ON_ERROR_STOP=1`, then applies the rest without one transaction (not
atomically) and, on a direct connection, never under another `search_path`. Through a
transaction-mode connection pooler, the remaining statements of such a runner can reach other
server connections that are not pinned, and the session-level setting can stay on the server
connection for later clients: never apply migrations through a transaction-mode pooler with a
runner that ignores errors. A session whose own `search_path` is `pg_catalog, pg_temp` (for example
`PGOPTIONS='-c search_path=pg_catalog,pg_temp'` on a direct connection) passes the check. Apply
with `-1 -v ON_ERROR_STOP=1`, or with that `PGOPTIONS` pin, whenever you do not control the
database's settings.

## Configuration file updates

When writing a new migration, `init` creates `auditstream.toml` (or the `--config` path) if it does not exist.
When the file already exists, `init` updates only `[capture]` and `[migrations]` using `toml_edit`.
Comments, formatting, `schema`, and `[export]` remain untouched.
`init` rejects symbolic links at `auditstream.toml` / `--config` and replaces the file atomically through an exclusively created temporary file with mode `0600` on Unix so restrictive permissions are preserved and `auditstream.toml` is never written world-readable.
`init` never writes `database_url` or any secret into `auditstream.toml`.

## Validation and re-run behavior

- **No tables selected:** Lists all introspected user tables on stderr and exits `2`.
- **Unknown schema, table, or column:** Names the invalid entry on stderr and exits `2`.
- **Primary key column in `--exclude` / `capture.exclude`:** Rejected on stderr with exit code `2`, because primary key columns are required to build `record_id`.
- `init` compares the selection and a digest of the generated DDL, ACL, function, and trigger definitions against the newest Auditstream migration in `--out`. When both match, it prints `up to date` on stderr and exits `0`.
- **Coming from 0.1.0 (not supported in place):** 0.1.0 was a preview, and upgrading or rolling back through it is not supported. Reinstall instead: export the history with the 0.1.0 CLI if you need it, stop writes, run `DROP SCHEMA auditstream CASCADE` (it removes the history, the functions and every Auditstream trigger), delete the 0.1.0 migration file and `auditstream.toml`, run `auditstream init` and apply the new migration. Writes between the two steps are not audited. When no database on the server uses it any more, drop the role `auditstream_owner`.
- **Audit schema names:** `--schema` accepts ASCII letters, digits and underscores only; 0.1.0 also accepted names that need quoting.
- **Publications:** a publication that names the history (`FOR TABLE auditstream.changes` or `FOR TABLES IN SCHEMA auditstream`) stops every migration, and `verify` reports it. Drop it, apply the migration and create it again. A `FOR ALL TABLES` publication does not stop a migration and is not reported.
- **Partitioned tables (row movement):** the refresh migration of the release that records partition row movement adds five triggers to every audited partitioned table (`zz_auditstream_move_begin`, `auditstream_move_delete`, `auditstream_move_insert`, `auditstream_move_end`, `auditstream_move_reset`), drops the row-movement triggers of earlier development versions (`auditstream_move_begin`, `auditstream_insert_begin`, `auditstream_delete_begin`) when present, and grants `TEMPORARY` on the database to the owner role when it lacks it (the row-movement state is temporary). When the migrating role cannot grant `TEMPORARY` (it neither owns the database nor holds the privilege with grant option), the migration fails with SQLSTATE `42501` and a hint naming the `GRANT` to run as the database owner. `CREATE OR REPLACE TRIGGER` takes a `SHARE ROW EXCLUSIVE` lock on each partitioned table and all of its partitions until the migration commits; generated migrations wait at most `lock_timeout` (5 seconds when the connection sets none), so apply the refresh when long-running writes to those tables are not expected. The `BEFORE UPDATE` trigger's `WHEN` clause names the columns the partition keys used when `init` ran. **After partition DDL** that partitions an audited table by another column (attaching a partition that has its own partition key, for example), run `init` again and apply its migration: until then moves by the new key are not recorded, and `auditstream verify` reports the trigger as `outdated`, an error that fails `verify` with its default `--fail-on error`. Run `verify` after partition DDL.
- **Owner role changes and row movement:** a session that moved rows of an audited partitioned table keeps temporary state owned by the owner role of that time. After a migration gives the history to another owner role, such a session's next `UPDATE` that changes a partition key fails with SQLSTATE `42501` until it reconnects or runs `DISCARD TEMP`; restart long-lived connection pools after such a migration. Migrations and `verify` ignore that state.
- **Database privileges in dumps:** `pg_dump` writes `GRANT ... ON DATABASE` statements only with `--create` (and `pg_dumpall` writes them for every database). When you restore into a database whose `PUBLIC` role lacks `TEMPORARY`, run `auditstream verify`; if it reports the privilege as `missing`, run `GRANT TEMPORARY ON DATABASE <database> TO <owner role>` as the database owner.
- **Rolling back:** rolling back to 0.1.0 is not supported (see above): its migration cannot write to a schema that the database's own owner role owns, so audited writes fail with `permission denied for schema auditstream`.
- **Changed selection:** Leaves earlier migrations byte-identical and writes one new migration. Removed tables receive `DROP TRIGGER IF EXISTS` statements while keeping their recorded history.

## Streams and exit codes

- **stdout:** Prints each written migration path (one per line), or the rendered SQL under `--dry-run`.
- **stderr:** Prints diagnostics, available table lists, and `up to date` notices.
- **Exit codes:** `0` on success, `2` on invalid flags/config, unknown tables/columns, or an Alembic layout `init` cannot chain to, `3` on database errors, `4` on filesystem errors. See [Exit codes](../exit-codes.md).

## Examples

Preview plain SQL without writing files:

```sh
auditstream init --migrations sql \
  --table public.invoice \
  --exclude public.invoice.password_hash \
  --dry-run
```

Generate a Prisma migration and save the selection in `auditstream.toml`:

```sh
auditstream init --migrations prisma \
  --table public.invoice \
  --table public.line_item \
  --exclude public.invoice.password_hash
```
