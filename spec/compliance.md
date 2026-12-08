# Auditstream Compliance Matrix

*(Informative)* Tracks which specification features each implementation currently supports and verifies against conformance tests.

The adapter columns describe the `main` branch of `auditstream-js`; releases 0.4.0 to 0.7.0 target specification `0.2.0`, and later ones `0.2.1`.

Each implementation column header declares the specification version it targets (see [spec/README.md](README.md#declaring-a-spec-version)).

## Matrix

| Feature | engine SQL (`0.2.1`) | engine Rust (`0.2.1`) | `@auditstream/node` (`0.2.1`) | `@auditstream/prisma` (`0.2.1`) | `@auditstream/drizzle` (`0.2.1`) |
| --- | :---: | :---: | :---: | :---: | :---: |
| actor schema | `+` | `+` | `+` | `+` | `+` |
| comment encode | `N/A` | `+` | `+` | `+` | `+` |
| comment decode | `+` | `+` | `+` | `N/A` | `N/A` |
| set_config transport | `+` | `+` | `+` | `+` | `N/A` |
| precedence | `+` | `+` | `N/A` | `N/A` | `N/A` |
| active-scope tags | `N/A` | `N/A` | `+` | `+` | `+` |
| log_event | `+` | `+` | `+` | `N/A` | `N/A` |
| capture triggers | `+` | `+` | `N/A` | `N/A` | `N/A` |
| per-database owner role | `+` | `+` | `N/A` | `N/A` | `N/A` |
| export JSON Lines | `N/A` | `+` | `+` | `N/A` | `N/A` |
| export CSV | `N/A` | `+` | `N/A` | `N/A` | `N/A` |

## Notes

- **engine SQL (`0.2.1`)**: Generated DDL, `auditstream.log_event()`, `auditstream.resolve_actor()`, and `auditstream.capture()` verified against `spec/conformance/transport/decode.json`, `precedence.json`, `capture/kit-t1-t9.json`, and `capture/edge-tables.json` on PostgreSQL 15–19 (`crates/auditstream-pg/tests/it/triggers.rs`).
- **engine Rust (`0.2.1`)**: Codec, event model, and JSONL/CSV sinks verified against `spec/conformance/transport/` and `spec/schemas/event.schema.json` (`crates/auditstream-core`, `crates/auditstream-export`, and `crates/auditstream`).
- **Per-database owner role**: generated SQL (derived or configured owner role, refusal of an owner role that serves another database or that other roles can act as, and the hand-over from a previous owner role) and `auditstream verify` (trusted migration roles) verified on PostgreSQL 15–19 (`crates/auditstream-pg/tests/it/owner_role.rs` and `crates/auditstream/tests/it/multi_database.rs`). Adapters never create or use the owner role.
- **`@auditstream/node` (`0.2.1`)**: Actor validation, codec (`encodeScope`/`decodeScope`/`setConfigValue`), `audit.log()`, and `parseExportRecord()` verified against the pinned `spec-v0.2.1` fixtures (`packages/node/test/conformance.test.ts`). The action rules of `audit.log()` are compared with `log_event()` of engine 0.2.0 on PostgreSQL 15–19 (`packages/node/test/integration/log-engine.test.ts`). Transport precedence is resolved inside PostgreSQL triggers rather than in the adapter.
- **`@auditstream/prisma` (`0.2.1`)**: Prisma 7 SQL comments plugin (`auditstream()`) and transaction-local `set_config` fallback (`auditTransaction()`) delegate actor validation and encoding to `@auditstream/node` and are verified end-to-end against PostgreSQL 15–19.
- **`@auditstream/drizzle` (`0.2.1`)**: Driver wrappers (`wrapPgPool`, `wrapPostgresJs`, `wrapNeonHttp`) and Drizzle 1.x `auditComment()` delegate actor validation and encoding to `@auditstream/node` and are verified end-to-end against PostgreSQL 15–19. Users needing `set_config` with Drizzle call `setConfigValue()` from `@auditstream/node` directly.
- **Active-scope tags**: `spec/conformance/transport/active-scope.json` runs through the `@auditstream/node` driver wrappers, which rewrite statement text (`packages/node/test/active-scope.test.ts`), and through the `@auditstream/prisma` plugin, which only appends (`packages/prisma/test/active-scope.test.ts`). `@auditstream/drizzle` re-exports the same wrappers; a test checks that they are the same functions.
- **Text that ends inside a quoted token** (unreleased, [RFC 0003](../rfcs/0003-no-tag-inside-an-open-quote.md)): the engine's `auditstream-core` tests run the `no_tag` cases of `spec/conformance/transport/active-scope.json` (`crates/auditstream-core/tests/it/transport.rs`); the SDKs were checked against them by hand, and their runners do not read `expected.no_tag` yet. `@auditstream/node` 0.7.3 and later meet it (`tagSql()` throws `INVALID_QUERY`, the driver wrappers send the text unchanged); 0.2.0 to 0.7.2 append the tag. The engine's Rust `tag()` meets it on `main` (unreleased): it fails with `CoreError::SqlEndsInsideToken`; earlier releases append the tag. The `@auditstream/prisma` plugin contributes its pair without reading `context.sql` and needs a change before it declares the release that contains this rule.

## Legend

- `+` — Supported and verified against the declared specification version's conformance fixtures.
- `-` — Not yet implemented or not yet verified.
- `N/A` — Not applicable to this implementation.
