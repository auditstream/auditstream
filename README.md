# auditstream

[![CI][badge-ci]][url-ci]
[![CodeQL][badge-codeql]][url-codeql]
[![SonarCloud][badge-sonar]][url-sonar]
[![Coverage][badge-coverage]][url-sonar]<br>
[![unsafe forbidden][badge-unsafe]][url-unsafe]
[![Release][badge-release]][url-release]
[![License: MIT][badge-license]][url-license]

Auditstream is an open-source database audit trail engine written in Rust.
Application code never writes audit rows itself.
Adapters attach the actor to each query, generated triggers record changes in `auditstream.changes`, and the CLI reads and exports history.

**[auditstream.dev](https://auditstream.dev)** · **[Documentation](https://auditstream.dev/docs/)** · **[Quickstart](https://auditstream.dev/docs/getting-started/)** · **[TypeScript SDK](https://auditstream.dev/docs/typescript/)** · **[Benchmarks](https://auditstream.dev/docs/evidence/)**

**Status:** CLI v0.2.5 · Spec v0.2.1 (pre-1.0; breaking changes bump minor). See [Version policy](docs/handbook/releases.md#version-policy).

## How it works

```mermaid
flowchart LR
  App["Application + Adapter"] -- "SQL + actor" --> Tables["Database tables"]
  Tables --> Triggers["Generated triggers"]
  Triggers --> Changes["auditstream.changes"]
  CLI["auditstream CLI (Rust)"] -- "init / verify" --> Tables
  Changes --> CLI
  CLI --> Out["JSON Lines / CSV"]
```

## Install

Install the prebuilt `auditstream` CLI via [GitHub Releases](https://github.com/auditstream/auditstream/releases/latest), [Homebrew tap](https://github.com/auditstream/homebrew-tap), [npm](https://www.npmjs.com/package/auditstream), or [GHCR](https://github.com/auditstream/auditstream/pkgs/container/auditstream):

```sh
# Shell (macOS / Linux)
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/auditstream/auditstream/releases/latest/download/auditstream-installer.sh | sh

# Homebrew
brew install auditstream/tap/auditstream

# npm
npm i -g auditstream

# Docker
docker run --rm ghcr.io/auditstream/auditstream:0.2.5 --help
```

- **PowerShell (Windows):** `powershell -ExecutionPolicy Bypass -c "irm https://github.com/auditstream/auditstream/releases/latest/download/auditstream-installer.ps1 | iex"`
- **From source (Cargo):** `cargo install --path crates/auditstream --locked`
- **Verify releases:** archives and container images publish [SLSA build attestations](https://github.com/auditstream/auditstream/attestations) (`gh attestation verify <artifact> -R auditstream/auditstream`); so do the installers, the npm package and the Homebrew formula from 0.2.3 on. The shell installer and Homebrew check the SHA-256 of the archive they download; the npm package and the PowerShell installer do from 0.2.3 on.

## Quick start

### Single-command Docker Compose starter

With only Docker installed, clone this repository and run one command to boot PostgreSQL, create a sample `public.invoice` table, run `auditstream init` and `auditstream verify`, write sample human and delegated AI agent changes (skipping excluded `password_hash`), and inspect the captured history:

```sh
docker compose up --abort-on-container-exit --exit-code-from quickstart
docker compose down -v
```

If port `5432` is already in use locally, prefix with `AUDITSTREAM_PG_PORT=55432`.

The superuser only installs Auditstream. The sample writes run as `app_user`, which reads the history, calls `log_event()` and gets `ERROR 42501` when it tries to change the history.

### Manual walkthrough

Or run these commands from an empty directory with Docker, `psql`, and `auditstream` installed:

```sh
docker run -d --rm --name as-readme -e POSTGRES_PASSWORD=postgres -p 5432:5432 postgres:18
export ADMIN="postgres://postgres:postgres@127.0.0.1:5432/postgres"
export APP="postgres://app_user:app@127.0.0.1:5432/postgres"
until psql "$ADMIN" -c "SELECT 1" >/dev/null 2>&1; do sleep 1; done

# The application role: not a superuser, owns nothing
psql "$ADMIN" -c "CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL, password_hash text)"
psql "$ADMIN" -c "CREATE ROLE app_user LOGIN PASSWORD 'app'" -c "GRANT SELECT, INSERT, UPDATE ON public.invoice TO app_user"

# Install, as the superuser
auditstream --database-url "$ADMIN" init --migrations sql --table public.invoice --exclude public.invoice.password_hash --app-role app_user
psql "$ADMIN" -v ON_ERROR_STOP=1 -f migrations/*_auditstream.sql
auditstream --database-url "$ADMIN" verify

# Write and read, as the application
# eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0 decodes to {"type":"user","id":"usr_42"}
psql "$APP" -c "INSERT INTO public.invoice VALUES (1, 'draft', 'secret') /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'*/"
auditstream --database-url "$APP" history --table public.invoice --record-id 1

# The application cannot change the history
psql "$APP" -v VERBOSITY=sqlstate -c "DELETE FROM auditstream.changes"
```

Example output:

```text
OCCURRED_AT                  OP      TABLE           RECORD_ID  ACTOR        ACTOR_SOURCE  CHANGED
2026-11-24T15:22:00.000000Z  INSERT  public.invoice  {"id":1}   user:usr_42  comment       -

ERROR:  42501
```

A superuser, the owner of the audited tables and the migration role can still change or bypass the history, so keep them out of the application. `auditstream verify` fails when a role in `capture.app_roles` is one of these.

Stop the container with `docker stop as-readme`.
Follow the full walkthrough in [Record your first audit trail](docs/tutorials/first-audit-trail.md).

### Keep the monthly partitions ahead

Auditstream runs no daemon. `init` creates the partitions of the current month and the next three; a scheduled job must create the following ones. Run it at least once a month, from cron or [from CI](docs/how-to/verify-in-ci.md#maintain-monthly-partitions-automatically):

```text
0 6 * * 1 AUDITSTREAM_DATABASE_URL="..." auditstream verify --fix
```

Without it nothing is lost: later events are stored in `changes_default`, `verify` fails, and `verify --fix` prints the SQL that moves them.

## Measured performance

Capture runs in the writing transaction, so its cost depends on what limits your writes. 0.2.5 on PostgreSQL 19.0, 2026-12-01 ([raw output and commands](bench/results/0.2.5/README.md)):

| Write, with the CPU as the limit (`tmpfs`) | Without capture | With capture | |
| --- | ---: | ---: | ---: |
| Single-row `UPDATE`, 4 clients | 206,883 tps | 55,143 tps | −73 % |
| Single-row `INSERT`, 4 clients | 216,185 tps | 62,683 tps | −71 % |
| Single-row `UPDATE`, 15 columns and a 368-byte actor, 32 clients | 297,829 tps | 57,415 tps | −81 % |
| Single-row `UPDATE` of an excluded column only (no history row) | 271,393 tps | 160,293 tps | −41 % |
| `INSERT` of 100,000 rows in one statement | 67 ms | 414 ms | +3.5 µs per row |
| `UPDATE` of 10,000 rows in one statement | 13 ms | 407 ms | +39 µs per row |

When commits wait for the disk, the wait hides most of that. On the disk of this machine the time of a commit changes more from run to run than with capture: the medians of 12 alternating pairs are −1.4 % (`UPDATE`) and −3.5 % (`INSERT`), with single pairs from −72 % to +106 %.

- **PgBouncer 1.26.1, 64 clients on 8 server connections:** 4,507,076 transactions, 0 failed, each recorded with its transport. In the 499,749 that mix `set_config` and no actor on the same connections, 0 leaks. Comments run 2.3 times as many transactions as `set_config`.
- **500,000 events in 3 partitions, with 0.2.6 ([raw output](bench/results/0.2.6/README.md)):** `export` writes 220,638 events per second as JSON Lines (185,756 with two redacted columns). The query of `history --record-id` takes 0.113 ms in the database through the lookup index, and the CLI takes 5.7 ms (p50) with process start and connection.

## Supported versions

| Target | Status | Details |
| --- | --- | --- |
| PostgreSQL | Supported & tested | 15 to 19 (14 reached end of life on 2026-11-12) |
| MySQL | [Demand-gated](https://auditstream.dev/docs/roadmap/#out-of-scope-and-demand-gated) | Not supported yet — PostgreSQL is the only engine today |
| TypeScript SDK | Supported | Node.js 22.12+ (tested on 22, 24, and 26), `@prisma/client` 7.1+ (7.x; Prisma 8 after stable release), Drizzle 0.45 and 1.x |
| Python SDK | Supported (0.1) | [`auditstream-sdk`](https://pypi.org/project/auditstream-sdk/) on PyPI, imported as `auditstream`: Python 3.11 to 3.14, psycopg 3 and psycopg2, SQLAlchemy 2.0 and 2.1, Flask. asyncpg, FastAPI and Django are [planned](https://github.com/auditstream/auditstream/issues/285) |
| Plain SQL | Supported | Any language or driver (Go, Ruby, Java, `psql`) via [SQL comments or `set_config`](https://auditstream.dev/docs/plain-sql/) |

## Limits

- **Aurora DSQL** has no triggers and cannot run Auditstream.
- **CockroachDB** is unproven and unsupported.
- **Prisma Accelerate** is not tested: [Prisma documents](https://www.prisma.io/docs/orm/prisma-client/observability-and-logging/sql-comments) that comment plugins do not receive the SQL there, not whether comments reach the database. Use transaction-local `set_config`. It [retires on December 1, 2026](https://www.prisma.io/docs/accelerate) for databases outside Prisma Postgres.
- **AWS RDS Proxy** is not tested: [AWS documents](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/rds-proxy-pinning.html) that `set_config(..., true)` pins the session and names no rule about comments for PostgreSQL, so use the trailing SQL comment transport there.
- **`UPDATE` of many rows in one statement:** about 25,000 rows per second with a 368-byte actor in a comment and 51,000 in `set_config`, because `UPDATE` is captured row by row: statement-level transition tables split primary-key changes. `INSERT` and `DELETE` are captured per statement, at 242,000 and 262,000 rows per second ([raw output](bench/results/0.2.5/workloads-memory.txt)).
- **Bypasses:** `session_replication_role = replica` and disabled or dropped triggers bypass capture. Run `auditstream verify` to detect trigger drift.

## Documentation

- [Documentation site (`auditstream.dev/docs`)](https://auditstream.dev/docs/) — getting started, TypeScript / Python / Plain SQL guides, CLI reference, and benchmark evidence
- [User guide](docs/README.md) — tutorials, how-to guides, CLI and schema reference, and capture explanation
- [Engineering handbook](docs/handbook/README.md) — architecture, capture design, evidence, and release process
- [Specification 0.2.1](spec/README.md) — normative actor, transport, history table, and export contract
- [Architecture Decision Records (ADRs)](docs/decisions/README.md) — key technical decisions
- TypeScript adapters in [`auditstream/auditstream-js`](https://github.com/auditstream/auditstream-js):
  - [`@auditstream/node`](https://github.com/auditstream/auditstream-js/blob/main/packages/node/README.md)
  - [`@auditstream/prisma`](https://github.com/auditstream/auditstream-js/blob/main/packages/prisma/README.md)
  - [`@auditstream/drizzle`](https://github.com/auditstream/auditstream-js/blob/main/packages/drizzle/README.md)

## Contributing and security

Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.
Ask questions in [GitHub Discussions](https://github.com/auditstream/auditstream/discussions) or chat on the [Auditstream Discord](https://auditstream.dev/discord); see [SUPPORT.md](SUPPORT.md).
Contributions require no CLA and no DCO.
CI enforces `cargo-deny` for dependency advisories and licenses, `zizmor` for workflow hardening, and [GitHub Build Attestations](https://github.com/auditstream/auditstream/attestations) for release artifacts.
Report vulnerabilities privately as described in [SECURITY.md](SECURITY.md).
Participation is governed by [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

## License

Auditstream is licensed under the [MIT License](LICENSE).

[badge-ci]: https://img.shields.io/github/actions/workflow/status/auditstream/auditstream/ci.yml?branch=main&style=flat&label=CI
[url-ci]: https://github.com/auditstream/auditstream/actions/workflows/ci.yml
[badge-codeql]: https://img.shields.io/github/actions/workflow/status/auditstream/auditstream/github-code-scanning%2Fcodeql?branch=main&style=flat&label=CodeQL
[url-codeql]: https://github.com/auditstream/auditstream/actions/workflows/github-code-scanning/codeql
[badge-sonar]: https://img.shields.io/sonar/quality_gate/auditstream_auditstream?server=https%3A%2F%2Fsonarcloud.io&style=flat&label=SonarCloud
[badge-coverage]: https://img.shields.io/sonar/coverage/auditstream_auditstream?server=https%3A%2F%2Fsonarcloud.io&style=flat
[url-sonar]: https://sonarcloud.io/project/overview?id=auditstream_auditstream
[badge-unsafe]: https://img.shields.io/badge/unsafe-forbidden-brightgreen?style=flat
[url-unsafe]: https://github.com/auditstream/auditstream/blob/auditstream-v0.2.5/Cargo.toml#L44-L45
[badge-release]: https://img.shields.io/github/v/release/auditstream/auditstream?filter=auditstream-*&style=flat&label=release
[url-release]: https://github.com/auditstream/auditstream/releases/latest
[badge-license]: https://img.shields.io/github/license/auditstream/auditstream?style=flat
[url-license]: LICENSE
