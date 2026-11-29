# `auditstream init`

> **Public contract:** Flags, default output directories, file layouts and exit codes are part of the engine public contract governed by [Releases: Version policy](../../handbook/releases.md#version-policy).

`auditstream init` introspects your PostgreSQL database, validates the selected tables and excluded columns, and writes an idempotent capture migration.
It writes migration files and updates `auditstream.toml` only.
Apply the generated files using your project's own migration tool: Prisma Migrate for the `prisma` format, Drizzle's migrator for the `drizzle` format, and `psql` (ideally `psql -1 -v ON_ERROR_STOP=1 -f <file>`) for the `sql` format.

## Synopsis

```sh
auditstream [GLOBAL OPTIONS] init [OPTIONS]
```

## Options

| Flag | Value | Default | Description |
| --- | --- | --- | --- |
| `--migrations` | `prisma`, `drizzle`, or `sql` | `migrations.format` in config, or autodetected from workspace | Target migration format |
| `--table` | `<[schema.]table>` | `capture.tables` in config | Table to audit (repeatable; unqualified names default to `public`) |
| `--exclude` | `<schema.table.column>` | `capture.exclude` in config | Column omitted from `before` and `after` images (repeatable) |
| `--out` | `<dir>` | Format default (below) | Output directory for generated migration files |
| `--dry-run` | — | off | Print generated SQL on stdout without writing any files or changing config |

Flags override the corresponding keys in `auditstream.toml`.
Unqualified CLI `--table <name>` values resolve to `public.<name>` and are written normalized as `public.<name>` in `auditstream.toml`.
They never resolve through the database's or the role's `search_path`: the CLI runs every query in a transaction that sets `search_path = pg_catalog, pg_temp` for that transaction only.
Tables read from `auditstream.toml` (`capture.tables`) and `--exclude` entries require explicit schema qualification.

## Migration layout autodetection

When neither `--migrations` nor `migrations.format` in `auditstream.toml` is set, `init` inspects the current working directory:

- `prisma/` directory or `prisma.config.{ts,js,mjs,cjs,mts,cts}` -> `prisma`
- `drizzle/` directory or `drizzle.config.{ts,js,mjs,cjs,mts,cts,json}` -> `drizzle`
- `migrations/` directory (when neither Prisma nor Drizzle markers exist) -> `sql`

If both Prisma and Drizzle markers exist, or if no layout is detected, `init` exits with code `2` and prompts you to pass `--migrations prisma|drizzle|sql`.

## Default directories and file layouts

| Format | Default `--out` | File layout |
| --- | --- | --- |
| `prisma` | `prisma/migrations` | `<out>/<YYYYMMDDHHMMSS>_auditstream/migration.sql` |
| `drizzle` (0.45) | `drizzle` | `<out>/<NNNN>_auditstream.sql` plus updated `<out>/meta/_journal.json` |
| `drizzle` (1.x) | `drizzle` | `<out>/<YYYYMMDDHHMMSS>_auditstream/migration.sql` (no journal file) |
| `sql` | `migrations` | `<out>/<YYYYMMDDHHMMSS>_auditstream.sql` wrapped in `BEGIN; ... COMMIT;` |

Drizzle layout detection checks for `<out>/meta/_journal.json`.
When that file exists, `init` writes the 0.45 numbered format and appends one journal entry.
Otherwise it writes the Drizzle 1.x folder format.
All Drizzle files separate statements with `--> statement-breakpoint` comments.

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
the temporary `auditstream_owner` self-grant/revocation on PostgreSQL 16+ stay intact. Runners that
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
- When upgrading from v0.1.0, run `auditstream init` in the project with its existing migrations, apply the new migration with your usual migration tool, then run `auditstream verify`. The v0.1.0 manifest has no digest, so the first run writes a refresh migration even with the same selection. It preserves recorded history.
- **Changed selection:** Leaves earlier migrations byte-identical and writes one new migration. Removed tables receive `DROP TRIGGER IF EXISTS` statements while keeping their recorded history.

## Streams and exit codes

- **stdout:** Prints each written migration path (one per line), or the rendered SQL under `--dry-run`.
- **stderr:** Prints diagnostics, available table lists, and `up to date` notices.
- **Exit codes:** `0` on success, `2` on invalid flags/config or unknown tables/columns, `3` on database errors, `4` on filesystem errors. See [Exit codes](../exit-codes.md).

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
