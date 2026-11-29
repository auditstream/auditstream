# Specification Changelog

All notable changes to the Auditstream specification (`spec/`) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the specification adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html) independently of engine and adapter releases. While the specification is `0.x`, breaking changes bump the minor version and are marked **BREAKING**.

## [Unreleased]

### Changed

- Added the pinned `search_path` rule to the security model in `spec/history-table.md`: generated install and migration SQL MUST set `search_path` to `pg_catalog, pg_temp` transaction-locally as its first statement, in its second statement, when that pin is not in effect, pin `search_path` for the session and end the session where it can, and restore the caller's value as its last, and tools that inspect, verify, or read an installation MUST set `search_path = pg_catalog, pg_temp` transaction-locally in every transaction (never for the session) and resolve user tables by schema-qualified name. Objects that other roles create in schemas on the caller's `search_path` are never bound.
- `auditstream_update` MUST NOT have a `WHEN` clause; `capture()` compares the JSONB row images after removing excluded columns and writes no history row when they are equal. `UPDATE` capture now works on tables with `json`, `xml`, or `point` columns and records changes that type equality ignores, such as a case-only change in a `citext` column. Added the `json-column-updates` capture conformance case.
- Strings and object keys in actor, `onBehalfOf`, `context`, and `request.jwt.claims` payloads MUST NOT contain NUL (`U+0000`, raw `0x00` or `\u0000`). Encoders MUST reject payloads containing NUL; readers and decoders MUST yield `actor = NULL`, `context = NULL`, `actor_source = 'invalid'`. Updated `spec/schemas/actor.schema.json`, `spec/schemas/event.schema.json`, and `spec/conformance/transport/{encode,decode,precedence}.json`.
- Clarified in `spec/history-table.md` that primary key columns MUST NOT be excluded, that `auditstream.changes` and its child partitions MUST be created under `auditstream_owner` (protected from `ALTER DEFAULT PRIVILEGES`), and that temporary `auditstream_owner` elevation MUST be transaction-scoped.
- Hardened SQL comment transport in `spec/transport.md`, `spec/history-table.md`, and `spec/conformance/transport/{decode,precedence}.json`: encoders MUST lexically inspect trailing comments, precede appended comments with `LF` (`0x0A`) after an unterminated `--` single-line comment, and keep merged sqlcommenter comments within the 4,096-character tail window; readers MUST trim vertical tab (`\x0b`, not literal `'v'`), reject nested-comment `*/` + `*` false boundaries, and parse trailing comment bodies as sqlcommenter `key='value'` pairs respecting single-quoted value boundaries (with Drizzle/Google `\'` escape fallback, rejecting duplicate `auditstream` keys as `invalid`, and treating free-form or malformed comments as absent).
- Hardened `auditstream.log_event()` action validation and `request.jwt.claims` `sub` bounds in `spec/history-table.md`, `spec/transport.md`, and `spec/conformance/transport/precedence.json`: `log_event()` MUST reject control characters (`Cc`) and leading/trailing ASCII or Unicode whitespace (`White_Space`) in `action` and check reserved DML names ASCII case-insensitively; `resolve_actor()` MUST reject `request.jwt.claims` `sub` values whose resulting compact JSON actor `{"type":"user","id":"<sub>"}` exceeds 512 UTF-8 bytes with `actor_source = 'invalid'`.
- Stored application actions are read as stored ([#225](https://github.com/auditstream/auditstream/issues/225)): the stricter `log_event()` validation applies to new writes only. Readers MUST decode and export every stored `op` value exactly as stored, including actions that `log_event()` of specification 0.1.x accepted and the current rules reject (padded, control characters, whitespace only, padded reserved names), and MUST NOT fail, skip, or rewrite such rows; setup MUST NOT rewrite them. `op` in `spec/schemas/event.schema.json` keeps its 0.1.x bounds (1 to 64 characters) and only excludes `U+0000`. Updated `spec/history-table.md` and `spec/export.md`.

## [0.1.1] - 2026-11-24

Tag: `spec-v0.1.1` (`auditstream-spec-0.1.1.tar.gz`).

### Changed

- Aligned database trigger readers (`resolve_actor()`) and `spec/schemas/event.schema.json` with encoder validation: `actor.type` and `onBehalfOf.type` MUST be one of the 5 enum values (`user`, `api_key`, `ai_agent`, `service`, `system`), `tenant` MUST be a non-empty string, `onBehalfOf` MUST be an object at max depth 1, and `context` MUST be an object whose known fields (`requestId`, `source`, `ip`, `userAgent`) are non-empty strings.
- Clarified `request.jwt.claims` handling: non-object JSON or non-null invalid `sub` yields `actor_source = 'invalid'`, while a valid JSON object without `sub` (or `sub: null`) yields `NULL`.
- Hardened `auditstream.log_event()` validation: `target` and `data` MUST be JSON objects or `NULL` (`SQLSTATE 22023`), and reserved DML action checks apply to `upper(btrim(action))`.
- Fixed the Reference DDL in `spec/history-table.md` (`IS DISTINCT FROM` instead of `<>`, pure-string comment extraction, and table `CHECK` constraints) and added conformance cases to `spec/conformance/transport/decode.json` and `precedence.json`.

## [0.1.0] - 2026-11-24

Tag: `spec-v0.1.0` (`auditstream-spec-0.1.0.tar.gz`).

### Added

- Initial specification skeleton (`spec/README.md`), RFC 2119 / RFC 8174 normative wording rules, independent versioning policy, and cross-repository change order.
- Implementation compliance matrix (`spec/compliance.md`) covering the Rust engine, generated SQL, and TypeScript adapters.
- Actor and context schema (`spec/actor.md`, `spec/schemas/actor.schema.json`) with valid and invalid JSON examples and the 512-byte payload limit.
- Actor transport and precedence specification (`spec/transport.md`), including canonical JSON, unpadded base64url comments, transaction-local `set_config`, JWT fallback, and malformed-input handling.
- History table, partitioning, trigger guarantees, `auditstream.log_event()`, security model, export cursor contract, and reference DDL (`spec/history-table.md`).
- Export record format (`spec/export.md`, `spec/schemas/event.schema.json`) for JSON Lines and RFC 4180 CSV with valid/invalid examples and CSV fixture.
- Language-neutral conformance fixture format (`spec/conformance/README.md`, `spec/conformance/fixture.schema.json`), transport fixtures (`encode.json`, `decode.json`, `precedence.json`), and capture fixtures (`kit-t1-t9.json`, `edge-tables.json`).
