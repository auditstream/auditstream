# Repositories and ownership

The auditstream organization holds one repository per deliverable, and the engine repository owns the contract every other repository depends on.

| Repository | Holds | Publishes | Status |
| --- | --- | --- | --- |
| [`auditstream/auditstream`](https://github.com/auditstream/auditstream) | Rust engine and CLI, the contract in `spec/`, architecture docs, ADRs and the shared contribution standards | Binaries through dist: npm `auditstream`, Homebrew, shell installer, `ghcr.io/auditstream/auditstream`. Crates go to crates.io once the event schema is stable | Live, public |
| [`auditstream/auditstream-js`](https://github.com/auditstream/auditstream-js) | TypeScript adapters | npm `@auditstream/node`, `@auditstream/prisma`, `@auditstream/drizzle` | Live, public |
| [`auditstream/auditstream-python`](https://github.com/auditstream/auditstream-python) | Python SDK | PyPI `auditstream-sdk`, imported as `auditstream` (PyPI refuses `auditstream` as too close to an unrelated project) | Live, public: 0.1.0 covers psycopg 3, psycopg2, SQLAlchemy and Flask; asyncpg, FastAPI and Django follow ([#285](https://github.com/auditstream/auditstream/issues/285)) |
| [`auditstream/site`](https://github.com/auditstream/site) | Documentation and marketing site (`auditstream.dev`) | `https://auditstream.dev` | Live, public |
| [`auditstream/auditstream-lab`](https://github.com/auditstream/auditstream-lab) | Integrated tests of the CLI and the adapters, published or built locally, against PostgreSQL and PgBouncer | None | Live, public |
| [`auditstream/homebrew-tap`](https://github.com/auditstream/homebrew-tap) | Homebrew formula written by the release pipeline | Homebrew tap `auditstream/tap` | Live, public |
| [`auditstream/.github`](https://github.com/auditstream/.github) | Organization profile and reusable workflows, and the community files of the repositories that ship none | None | Live, public |
| `auditstream-go`, `auditstream-ruby` | Go and Ruby adapters | Go module, RubyGems | [Demand-gated](https://auditstream.dev/docs/roadmap/#out-of-scope-and-demand-gated): built when users ask |

Ownership rules:

- The engine repository owns the contract. A change to `spec/` lands there first, with a spec version bump, before any adapter depends on it.
- Adapter repositories own their language idioms and packaging. They never redefine capture semantics.
- Work that touches several repositories is split into one issue per repository, each linked to a parent epic in the engine repository.
- This handbook lives in the engine repository under `docs/`. Adapter repositories link to it and add only what is specific to their language.
