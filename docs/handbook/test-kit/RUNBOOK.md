# Auditstream: pooler and serverless driver tests

This is the runbook that a local agent followed on 2026-11-24 to produce the [Neon and Supabase evidence](../evidence.md) of v0.1, with the prototype in this folder. It is kept as the record of that run.

To check a released engine, use the [pooler suite](../../../bench/poolers/README.md#manual-pre-release-checklist-neon--supabase-supavisor), which runs the SQL that the engine generates.

## Goal

Auditstream records every row change with a PostgreSQL trigger. The trigger reads the actor either from a SQL comment at the end of each statement (`/*auditstream='<base64url JSON>'*/`, read with `current_query()`) or from `set_config('auditstream.actor', <json>, true)` inside a transaction. Both were already proven on PostgreSQL 15 to 19 and behind PgBouncer 1.26 in transaction mode. The run had to show whether they arrive intact through Neon (serverless HTTP and WebSocket drivers, and the Neon pooler) and through Supabase's Supavisor.

The folder holds `sql/` (schema, SQL suite, expected output, pgbench scripts) and `js/` (Prisma, Drizzle, postgres.js and Neon test harnesses). All of it passed against a local PostgreSQL 16 behind PgBouncer before the run.

## Rules of the run

- Every account, project and cost needed the approval of the maintainer first. Both projects were on free plans.
- Passwords and connection strings come from `.env` (for example `set -a; . ./.env; set +a`). They are never printed and never written to the results.
- The capture logic in `sql/schema.sql` does not change to make a test pass. A platform that refuses a statement (creating roles, changing owners) gets the smallest change that works, and the change is recorded. So is every fix to the harness in `js/`.
- Requirements: Node 22 or newer, and `psql` and `pgbench` from PostgreSQL 15 or newer.

## Targets

1. **Neon**, free plan, one project on the default PostgreSQL version. `ADMIN_URL` is the `neondb_owner` connection on the direct host. After setup creates `app_user`, two app URLs use the same password: `APP_URL_POOLED` on the `-pooler` host and `APP_URL_DIRECT` on the direct host, with `sslmode=require`.
2. **Supabase Supavisor**, a free cloud project. `ADMIN_URL` is the `postgres` role on the session pooler or direct connection. `APP_URL` is `app_user` on the transaction pooler, port 6543. Supavisor expects the user name as `app_user.<project-ref>`.

AWS RDS Proxy was left out on purpose.

## For each target

**A. Setup.** `APP_PW` is a strong random password in `.env`.

    psql "$ADMIN_URL" -v app_pw="$APP_PW" -f sql/schema.sql

Setup can be re-run: it resets the tables and reuses the roles. It never drops `app_user`, because a pooler keeps sessions logged in as a dropped role and every later statement fails with "permission denied".

**B. SQL suite through the pooler.** It runs right after setup, before anything else touches the tables:

    psql "$APP_URL" -v ON_ERROR_STOP=0 -q -f sql/t_app.sql 2>&1 | grep -c "permission denied"
    mkdir -p out && psql "$ADMIN_URL" -Atf sql/capture.sql > out/capture_<target>.txt
    diff sql/expected_capture.txt out/capture_<target>.txt

Pass means the count is 3 and the diff is empty. Neon uses `APP_URL_POOLED` here.

**C. ORM and driver suite.** `cd js && npm install && npx prisma generate` runs once. Every run prints a JSON block with `"result": "PASS"` or `"FAIL"`; `ADMIN_URL` stays the admin connection.

- Neon, with `APP_URL=$APP_URL_POOLED`:
  `DRIVER=pg npx tsx prisma-test.ts`, then `MODE=pg`, `MODE=pgjs-noprepare` and `MODE=pgjs-prepare` with `npx tsx drizzle-test.ts`.
- Neon serverless drivers, first with `APP_URL=$APP_URL_DIRECT` and then again with `APP_URL=$APP_URL_POOLED`:
  `DRIVER=neon-ws` and `DRIVER=neon-http` with `prisma-test.ts`; `MODE=neon-ws` and `MODE=neon-http` with `drizzle-test.ts`; and `npx tsx neon-raw.ts`.
- Supabase, with `APP_URL` on the transaction pooler:
  `DRIVER=pg` with `prisma-test.ts`; `MODE=pg`, `MODE=pgjs-noprepare` and `MODE=pgjs-prepare` with `drizzle-test.ts`.

Steps a driver cannot run (for example, interactive transactions over Neon HTTP) are reported as `N/A` in `notes`. That is expected; a FAIL is not.

**D. pgbench through the pooler.** From the kit root:

    sql/bench.sh <target> <clients> 15

More clients than the pooler's server-side pool size make clients queue for server connections: 24 on Supavisor (the free tier pool is 15), and 24 and 64 on the Neon pooler. Each line shows transactions, failures and audit rows by actor source. Pass means every run has 0 failures, audit rows equal to the processed transactions, every row carrying the expected source, and the leak line showing `up_plain` rows only as `none` and `up_t` rows only as `set_config`. Throughput over the internet is not a performance measure; only correctness counts.

If a `-M prepared` run stalls or errors, the same run with a plain transaction tells a pooler problem from an Auditstream one:

    pgbench -n -M prepared -c <clients> -j 4 -T 15 -f sql/bench_txplain.sql "$APP_URL"

**E. Cleanup.** Drops what setup created on each target:

    DROP SCHEMA auditstream CASCADE; DROP TABLE line_item, invoice, up_t, up_plain;
    DROP OWNED BY app_user; DROP ROLE app_user; DROP ROLE auditstream_owner;

Both projects were cleaned up after the run.

## Results

The run had to report:

1. Environment: OS, Node, `psql` and `pgbench` versions. For each target, the output of `SELECT version()`, the region, and the pooler and its version if visible.
2. Every change to the kit, as a diff, with the reason.
3. For each target: the B count and the diff result; every JSON block from C, verbatim; every line from `bench.sh`, verbatim; and any `bench_txplain.sql` run.
4. Anything surprising, with the exact error messages.

The results are in [evidence](../evidence.md#third-round-neon-and-supabase).
