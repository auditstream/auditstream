# auditstream

Open-source database audit trail engine written in Rust. Zero daemons, pooler-safe actors, and tamper-resistant diffs.

This is the command-line tool. It writes the migration that records row changes inside PostgreSQL (15 to 19), checks that the installation did not drift, and reads and exports the history.

## Install

```sh
npm i -g auditstream
```

Shell, PowerShell, Homebrew and container installs are in the [repository README](https://github.com/auditstream/auditstream#install).

The npm package downloads the binary of its own version from the GitHub release, during the installation or on the first run, and checks it against the SHA-256 in the package. npm shows the provenance of the package itself; `npm audit signatures` checks it. To check the provenance of any release file, download it from the [release](https://github.com/auditstream/auditstream/releases) and run:

```sh
gh attestation verify <file> -R auditstream/auditstream
```

## Use

```sh
export AUDITSTREAM_DATABASE_URL=postgres://user@127.0.0.1:5432/app
auditstream init --migrations sql --table public.invoice --exclude public.invoice.password_hash
psql "$AUDITSTREAM_DATABASE_URL" -1 -v ON_ERROR_STOP=1 -f migrations/<timestamp>_auditstream.sql
auditstream verify
auditstream history --table public.invoice --record-id 1
auditstream export --format jsonl --output events.jsonl
```

`init` can also write Prisma and Drizzle migrations. List the roles of your application in `capture.app_roles` of `auditstream.toml`: they can read the history, and PostgreSQL rejects their writes to it. Superusers, owners of audited tables and the migration role can still change or bypass it.

To record who made each change, use the [TypeScript packages](https://auditstream.dev/docs/typescript/) or a [SQL comment](https://auditstream.dev/docs/plain-sql/) from any language.

## More

- [Documentation](https://auditstream.dev/docs/) and [CLI reference](https://auditstream.dev/docs/cli/)
- [Changes in 0.2.0](https://github.com/auditstream/auditstream/blob/main/docs/reference/changes-in-0.2.md): installing over 0.1.0 is not supported
- [Security policy](https://github.com/auditstream/auditstream/blob/main/SECURITY.md) and [security model](https://github.com/auditstream/auditstream/blob/main/docs/explanation/security-model.md)
- [MIT License](https://github.com/auditstream/auditstream/blob/main/LICENSE)
