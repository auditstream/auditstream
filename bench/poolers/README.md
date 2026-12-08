# Pooler Verification Suite (`bench/poolers`)

Runs Auditstream's engine-generated capture SQL (`D2` + `D3`) through a connection pooler in transaction mode, verifying:

1. **SQL capture & tamper suite (`T1`–`T9`)** as `app_user` through the pooler (17 expected rows matching `expected_capture.txt`, and exactly 3 `permission denied` tamper denials).
2. **`pgbench` protocol matrix** with 16 clients over a smaller server pool (`default_pool_size = 4`, `max_prepared_statements = 200`) across `-M simple`, `-M extended`, and `-M prepared`, for both SQL comments and transaction-local `set_config` (0 failed transactions, 1 history row per transaction with the exact expected `actor_source`).
3. **Actor leak test**: interleaves `set_config` transactions on `up_t` with actor-less writes on `up_plain` sharing the same pooled server connections, asserting zero actor bleed into `up_plain` and 100% `set_config` attribution on `up_t`.
4. **CLI `search_path` isolation** (`search_path.sh`): runs `auditstream` `init`, `status`, `verify`, `history` and `export` through the pooler while an application client queries an unqualified table and reads `SHOW search_path`, in a database whose owner planted look-alike operators, functions and catalogs in `public` and set `search_path = public, pg_catalog`. Passes when the client sees no error and never sees `pg_catalog, pg_temp`, every CLI run exits `0` or `1`, and no planted object runs. With `MIGRATE_URL` (a role that may apply migrations, through the pooler), it also applies a generated migration that fails partway and then the full migration during the loop. Run it after `run.sh` (it uses `app_user`):

   ```sh
   ADMIN_URL=postgres://postgres:pg@127.0.0.1:5432/postgres \
   APP_URL=postgres://app_user:app@127.0.0.1:6432/postgres \
   bench/poolers/search_path.sh
   ```

## Local run (PostgreSQL + PgBouncer 1.26)

Start PostgreSQL and PgBouncer 1.26 in transaction mode (using more clients than `default_pool_size = 4`), then run `bench/poolers/run.sh`:

```sh
docker network create auditstream-poolers
docker run -d --name as-pg --network auditstream-poolers \
  -e POSTGRES_USER=postgres -e POSTGRES_PASSWORD=pg -e POSTGRES_DB=postgres \
  -p 5432:5432 postgres:19-alpine

docker run -d --name as-pgbouncer --network auditstream-poolers \
  -e DB_HOST=as-pg -e DB_PORT=5432 -e DB_USER=app_user -e DB_PASSWORD=app \
  -e LISTEN_PORT=6432 -e POOL_MODE=transaction -e DEFAULT_POOL_SIZE=4 \
  -e MAX_PREPARED_STATEMENTS=200 -e MAX_CLIENT_CONN=200 \
  -e AUTH_TYPE=scram-sha-256 -e IGNORE_STARTUP_PARAMETERS=extra_float_digits,options \
  -p 6432:6432 edoburu/pgbouncer:v1.26.1-p0

ADMIN_URL=postgres://postgres:pg@127.0.0.1:5432/postgres \
APP_URL=postgres://app_user:app@127.0.0.1:6432/postgres \
bench/poolers/run.sh

docker rm -f as-pgbouncer as-pg
docker network rm auditstream-poolers
```

Preview the generated capture DDL and triggers directly:

```sh
cargo run -q -p auditstream-pg --example pooler_schema | head -20
```

## Neon and Supabase Supavisor (`Poolers (cloud)` workflow)

Managed poolers stay outside PR CI. The [`Poolers (cloud)`](../../.github/workflows/poolers-cloud.yml) workflow runs the suite on them when a maintainer starts it. Run it from `main` right after each release, before the evidence pages name that release. Each job runs these steps against one project:
1. the SQL suite, the `pgbench` matrix and the leak test with 16 clients (`run.sh`);
2. the matrix and the leak test again with more clients (`bench.sh`): 160 on Neon, 150 on Supavisor. How many server sessions the pooler opens for them depends on the project: in [0.2.3](../results/0.2.3/poolers/README.md), each of 160 clients had its own server session on Neon, while Supavisor ran 150 clients over at most 16.

Supavisor runs the `simple` and `extended` modes only (`BENCH_MODES`), because it rejects named prepared statements with or without Auditstream.

Setup, once:
- Create a Neon project (PostgreSQL 18+) and a Supabase project (PostgreSQL 17+), and keep them for later runs. Each run applies `fixtures.sql`, which creates `app_user` if the role does not exist. `run.sh` gives it the password of the `*_APP_URL` secret only when that URL does not log in yet, then waits up to two minutes for the pooler to accept it. Setting a password writes a new SCRAM secret with a new salt, even for the same password, and Supavisor fails logins until it reloads the secret it cached (`Authentication credentials are invalid`, then `password authentication failed for user "app_user"`). Roles are **reused, never dropped**: poolers keep cached sessions for dropped role OIDs.
- In the repository settings, create the environment `cloud-poolers`, with yourself as required reviewer and `main` as its only deployment branch, and add these secrets:

| Secret | Value |
| --- | --- |
| `NEON_ADMIN_URL` | Direct connection string of the Neon owner role (not the `-pooler` host) |
| `NEON_APP_URL` | Pooled connection string (`-pooler` host) for `app_user` |
| `SUPABASE_ADMIN_URL` | Session-mode pooler connection string (port 5432) for `postgres.<ref>`. The direct host of a Supabase project has only an IPv6 address unless the IPv4 add-on is on, and GitHub-hosted runners have no IPv6 |
| `SUPABASE_APP_URL` | Transaction-mode pooler connection string (port 6543) for `app_user.<ref>` |

Each run uploads the outputs as the `poolers-neon` and `poolers-supavisor` artifacts. Every file starts with the commit, the release tag it describes, the date and the server version, and the job masks the hosts, passwords and project reference in its log. Copy the files to `bench/results/<release>/poolers/` with a README like the one of [0.2.9](../results/0.2.9/poolers/README.md), and update the evidence pages.

## Manual run (Neon & Supabase Supavisor)

The same checks by hand, for a project that the workflow cannot reach:

### 1. Provision & setup
- Create a temporary Neon project (PostgreSQL 18+) or Supabase project (PostgreSQL 17+).
- Export `ADMIN_URL` as the **direct** admin connection string (never pooled) and `APP_URL` as the **pooled** transaction-mode connection string for `app_user` (`APP_PW` matching the password in `APP_URL`).
- Confirm roles are **reused, never dropped** if re-running against an existing project (poolers retain cached sessions for dropped role OIDs).

### 2. Run SQL suite (`T1`–`T9`)
```sh
psql "$ADMIN_URL" -v ON_ERROR_STOP=1 -v app_pw="$APP_PW" -f bench/poolers/fixtures.sql
cargo run -q -p auditstream-pg --example pooler_schema | psql "$ADMIN_URL" -v ON_ERROR_STOP=1
psql "$APP_URL" -f bench/poolers/t_app.sql 2>t_app.err
grep -c "permission denied" t_app.err   # must be 3
diff -u <(LC_ALL=C sort bench/poolers/expected_capture.txt) \
        <(psql "$ADMIN_URL" -At -f bench/poolers/capture.sql | LC_ALL=C sort)
```

### 3. Run `pgbench` & leak test
- **Neon pooler:** run full `bench/poolers/bench.sh neon 24 10` (simple, extended, prepared, and leak test; expect 0 failures and zero leaks).
- **Supabase Supavisor (transaction mode):** run `BENCH_MODES="simple extended" bench/poolers/bench.sh supavisor 24 10` (`pgbench -M prepared` fails on Supavisor with `prepared statement "P_0" already exists` both with and without Auditstream; it is not an Auditstream regression).

### 4. Cleanup
- Delete the temporary Neon and Supabase projects (or drop the test schema and tables if using a shared staging branch) and revoke any temporary credentials.
