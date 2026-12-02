# Releases

The engine releases with release-plz and dist, the adapters with Changesets, and the spec has its own version; all three follow SemVer.

## Engine

1. release-plz opens a release pull request with the version bump and a changelog written by git-cliff from the squashed commit titles. It opens one only when a change to the released crates has a type the changelog lists (`feat`, `fix`, `perf`, `refactor`, `docs` or `revert`), so tests and CI alone release nothing.
2. Merging it makes release-plz push the tag. It uses a GitHub App token, because tags pushed with the default `GITHUB_TOKEN` do not start other workflows.
3. The tag starts the dist workflow: GitHub Release, shell and PowerShell installers, the npm package `auditstream`, and the Homebrew formula in `auditstream/homebrew-tap`. The CI of the tap installs the new formula and runs its test on Linux and macOS.
4. A custom dist publish job builds a multi-architecture image from the musl binaries and pushes it to `ghcr.io/auditstream/auditstream`.

dist writes installers for npm and PowerShell that do not check the archive they download. `.github/scripts/harden-installers.mjs` adds the check to both, and stops the build when a new version of dist changes their text.

Before the tag, `release-builds.yml` builds the same seven targets, the installers, the npm package and the Homebrew formula on the release pull request, runs each binary, and checks that the installers refuse a replaced archive. Merge the release pull request after it passes; only its Apple silicon job may fail, when GitHub has no runner for it.

Before merging a release pull request, run the [gauntlet of auditstream-lab](https://github.com/auditstream/auditstream-lab#pre-release-gauntlet) on its head commit, `gh workflow run gauntlet.yml -R auditstream/auditstream-lab -f cli_ref=<commit>`, and link the passing run in the pull request. It installs and soaks the CLI with the adapters on PostgreSQL 15, 17 and 19, and upgrades a v0.1.0 installation in place. After the release, run it again with `-f cli_version=<version>`.

The CI of the site fails until its pages name the new version. The pull request that moves them installs it on Linux, macOS and Windows with every method of the README (shell, PowerShell, Homebrew, npm, Docker) and runs the quick starts.

When a release fixes a published security advisory, update the npm deprecation message of every version it affects, so that `npm install` names the advisories and the version to install instead. A maintainer runs it, since it needs the npm account of the package:

```sh
npm deprecate auditstream@<affected version> "Affected by <GHSA IDs>. Install <fixed version> or later: npm install -g auditstream@latest"
```

`0.0.0` and `0.0.0-stage` hold no code; their message says so and points to the latest release.

## Adapters

- Every pull request that changes a package adds a changeset file, so parallel pull requests never conflict on version numbers. CI fails without one, except for docs and CI-only changes.
- The three packages are a Changesets `fixed` group and always share one version.
- Publishing uses npm trusted publishing over OIDC from a protected GitHub environment, with provenance. Classic npm tokens were revoked in December 2025, and no long-lived token is stored.
- Trusted publishing cannot create a package. Each new name is published once by hand, or staged with `npm stage publish` (npm 11.15 or newer); the trusted publisher is configured after that.
- When an advisory of an adapter is published, deprecate every affected version on npm with a message that names the advisory and the first patched version, as for the engine above: `npm deprecate @auditstream/<package>@<version> "Affected by <GHSA ID>, fixed in <version>. Install the latest release: npm install @auditstream/<package>@latest"`.
- Before merging the version pull request, run the [gauntlet of auditstream-lab](https://github.com/auditstream/auditstream-lab#pre-release-gauntlet) with the packed packages (`AUDITSTREAM_JS_TGZ_DIR=<dir> ./gauntlet.sh`) and attach its `release-verification-report.md` to the pull request. After publishing, run `gauntlet.yml` with `-f js_version=<version>`.

## Version policy

Each release line is versioned independently during `0.x` so engine fixes, TypeScript adapter APIs, and specification updates do not force artificial lockstep bumps:

- **Engine (`auditstream` CLI & crates, via `release-plz`):**
  - During `0.x`, breaking changes bump the **minor** version (`0.X.0`) and non-breaking features or fixes bump the **patch** version (`0.x.Y`, configured via `features_always_increment_minor = false` in `release-plz.toml`, matching `uv`).
  - From `1.0.0` onward, standard SemVer 2.0.0 applies (breaking → major, additive → minor, fixes → patch).
  - **The engine's public contract** is the CLI flags and exit codes, the `auditstream.toml` schema, the history table layout and SQL function signatures, and the export record format. Every exported record carries `schema_version`.
  - **A breaking change to the history table** ships with an upgrade migration written by `auditstream init`.
  - All engine workspace crates share one version; `spec/` moves independently.
- **TypeScript adapters (`auditstream-js`, via Changesets):**
  - `@auditstream/node`, `@auditstream/prisma`, and `@auditstream/drizzle` are a Changesets `fixed` group and share one version.
  - During `0.x`, additive API capabilities bump the **minor** version (for example, `0.2.0` introduced `audit.history()`, `audit.log()`, and `audit.query()`), fixes and docs bump the **patch** version (for example, `0.2.1`), and breaking changes bump the **minor** version and are explicitly marked **BREAKING** in the changeset and changelog. From `1.0.0` onward, breaking changes bump the major version.
- **Specification (`spec/`, tag `spec-v<version>`):**
  - Follows Semantic Versioning 2.0.0 independently (see [`spec/README.md`](../../spec/README.md#versioning)): editorial clarifications, typo fixes, and informative examples that do not alter required behavior ship as **patch** releases; additive contract fields or `0.x` breaking changes (marked **BREAKING** in `spec/CHANGELOG.md`) bump the **minor** version (`0.X.0`); from `1.0.0` onward, breaking changes bump the major version. *(Historical note: `spec-v0.1.1` shipped as an early `0.1` validation/conformance alignment patch bringing DB readers, `log_event()`, and `event.schema.json` into parity with encoder rules per [`spec/CHANGELOG.md`](../../spec/CHANGELOG.md); future validation tightenings follow the minor/breaking rule above.)*

## Cross-repository compatibility

| Engine CLI (`auditstream`) | Specification (`spec-v*`) | TypeScript SDK (`@auditstream/*`) | History `schema_version` | PostgreSQL |
| --- | --- | --- | :---: | --- |
| `0.2.x` | `0.2.x` | `0.7.x` | `1` | `15` – `19` |
| `0.2.x` | `0.2.x` | `0.6.x` | `1` | `15` – `19` |
| `0.2.x` | `0.2.x` | `0.5.x` | `1` | `15` – `19` |
| `0.2.x` | `0.2.x` | `0.4.x` | `1` | `15` – `19` |
| `0.1.x` | `0.1.0` – `0.1.1` | `0.2.x` | `1` | `15` – `19` |

Adapters pin a specific tagged conformance fixture archive (`spec-v<version>`) in CI; see [`spec/compliance.md`](../../spec/compliance.md) for the per-feature conformance matrix.

## Supported versions

| Dependency | Supported in v0.2 |
| --- | --- |
| PostgreSQL | 15 to 19 (14 reached end of life on 2026-11-12) |
| Node.js | 22.12 or newer; tested on 22, 24 and 26 |
| Prisma | `@prisma/client` 7.1 and newer within 7.x; Prisma 8 after its stable release |
| Drizzle | 0.45 and 1.x |
