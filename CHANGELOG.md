# Changelog

All notable changes to Auditstream are documented in this file.


## [0.2.10] - 2026-12-08

### Bug Fixes
- **(core)** read serde_json's reserved keys as ordinary keys in resolve_precedence (#339)



## [0.2.9] - 2026-12-07

### Bug Fixes
- **(core)** read, export and diff stored JSON with keys serde_json reserves ([GHSA-57h7-mmc4-6h35](https://github.com/auditstream/auditstream/security/advisories/GHSA-57h7-mmc4-6h35))



## [0.2.8] - 2026-12-07

### Bug Fixes
- **(pg)** parse a sqlcommenter comment in linear time ([#331](https://github.com/auditstream/auditstream/pull/331))



## [0.2.7] - 2026-12-05

### Features
- **(pg)** write Alembic revisions of the generated statements ([#324](https://github.com/auditstream/auditstream/pull/324))
- **(cli)** add init --migrations alembic and alembic.ini detection ([#325](https://github.com/auditstream/auditstream/pull/325))

### Bug Fixes
- **(pg)** read Alembic revision ids the way Python's tokenizer does ([#327](https://github.com/auditstream/auditstream/pull/327))
- **(pg)** end the Alembic ini section at a header followed by a comment ([#328](https://github.com/auditstream/auditstream/pull/328))



## [0.2.6] - 2026-12-02

### Performance
- **(pg)** find the history of a row through a B-tree on a hash of its table and key ([#300](https://github.com/auditstream/auditstream/pull/300))



## [0.2.5] - 2026-12-01

### Bug Fixes
- **(pg)** export a large transaction without sorting the remaining rows for each batch ([#282](https://github.com/auditstream/auditstream/pull/282))

### Documentation
- write PostgreSQL in full ([#274](https://github.com/auditstream/auditstream/pull/274))



## [0.2.4] - 2026-11-30

### Bug Fixes
- **(pg)** use no named prepared statements in CLI sessions ([#268](https://github.com/auditstream/auditstream/pull/268))



## [0.2.3] - 2026-11-30

### Bug Fixes
- **(cli)** check the archive in the npm and PowerShell installers ([#264](https://github.com/auditstream/auditstream/pull/264))



## [0.2.2] - 2026-11-30

### Features
- **(cli)** check application roles and add init --app-role ([#260](https://github.com/auditstream/auditstream/pull/260))
- **(cli)** print the SQL that moves rows out of changes_default ([#262](https://github.com/auditstream/auditstream/pull/262))



## [0.2.1] - 2026-11-30

### Bug Fixes
- **(cli)** report a missing current month and require three future partitions ([#252](https://github.com/auditstream/auditstream/pull/252))
- **(export)** escape Unicode line breaks in JSON output ([#253](https://github.com/auditstream/auditstream/pull/253))
- **(cli)** use the lookup index for history by record id ([#255](https://github.com/auditstream/auditstream/pull/255))



## [0.2.0] - 2026-11-30

### Breaking Changes
- **(pg)** give each database its own owner role ([#237](https://github.com/auditstream/auditstream/pull/237))

### Features
- **(cli)** add history --diff, sanitize terminal output, and improve init ergonomics ([#149](https://github.com/auditstream/auditstream/pull/149))
- **(cli)** apply configured redaction rules and --omit-payload in history ([#192](https://github.com/auditstream/auditstream/pull/192))
- **(pg)** add RLS safety checks to verify and fail-closed RLS guard to export ([#193](https://github.com/auditstream/auditstream/pull/193))

### Bug Fixes
- **(export)** enforce single-line JSONL framing on RawValue and document record_id redaction caveat ([#184](https://github.com/auditstream/auditstream/pull/184))
- **(pg)** qualify ORDER BY columns in history reader queries ([#185](https://github.com/auditstream/auditstream/pull/185))
- **(pg)** take the audited table of partition triggers from the catalog ([#239](https://github.com/auditstream/auditstream/pull/239))
- **(pg)** record the whole row on tables with a column named r ([#240](https://github.com/auditstream/auditstream/pull/240))
- **(core)** harden SQL comment tag parsing and trailing line-comment handling ([#179](https://github.com/auditstream/auditstream/pull/179))
- **(pg)** refresh generated functions and bound migration lock waits ([#148](https://github.com/auditstream/auditstream/pull/148))
- **(pg)** harden v0.1 defaults across spec, core, pg, export, and cli ([#159](https://github.com/auditstream/auditstream/pull/159))
- **(pg)** add canonical install SQL helpers and fix nightly bench transaction guard ([#171](https://github.com/auditstream/auditstream/pull/171))
- **(pg)** guard cursor > xmin, verify failover timeline/anchor, and add JSON telemetry ([#174](https://github.com/auditstream/auditstream/pull/174))
- **(pg)** harden auditstream verify checks and warning exit codes ([#175](https://github.com/auditstream/auditstream/pull/175))
- **(pg)** harden generated SQL boundaries, log_event, lock_timeout, JWT sub, and Drizzle tags ([#180](https://github.com/auditstream/auditstream/pull/180))
- **(export)** read app actions recorded by 0.1.x exactly as stored ([#235](https://github.com/auditstream/auditstream/pull/235))
- **(pg)** pin search_path for the CLI and generated migrations ([#236](https://github.com/auditstream/auditstream/pull/236))
- **(pg)** record partition row movement in history ([#238](https://github.com/auditstream/auditstream/pull/238))

### Performance
- **(pg)** inline fast-path actor resolution, replace ltrim with COLLATE C regex, fold changed[] into single-SPI INSERT, and record ADR-0010 ([#190](https://github.com/auditstream/auditstream/pull/190))
- **(pg)** enable LZ4 TOAST compression on changes.(before, after) ([#191](https://github.com/auditstream/auditstream/pull/191))
- **(pg)** enable autosummarize = on for changes_occurred_at_brin_idx ([#194](https://github.com/auditstream/auditstream/pull/194))

### Documentation
- spell out PostgreSQL and clarify what auditstream init installs ([#201](https://github.com/auditstream/auditstream/pull/201))
- add verified badges, update PG 19 benchmarks, and align v0.1.1 docs ([#133](https://github.com/auditstream/auditstream/pull/133))
- **(cli)** align CLI help description to database audit trail engine ([#158](https://github.com/auditstream/auditstream/pull/158))
- publish measured capture cost and a user-facing npm readme ([#246](https://github.com/auditstream/auditstream/pull/246))



## [0.1.0] - 2026-11-24

### Features
- **(cli)** add cli skeleton with config, logging and exit codes ([#51](https://github.com/auditstream/auditstream/pull/51))
- **(cli)** add init command ([#88](https://github.com/auditstream/auditstream/pull/88))
- **(cli)** add status and verify commands ([#89](https://github.com/auditstream/auditstream/pull/89))
- **(cli)** add history command ([#91](https://github.com/auditstream/auditstream/pull/91))
- **(cli)** add export command with a stored cursor ([#96](https://github.com/auditstream/auditstream/pull/96))
- **(export)** wire redaction into pipeline, config, and export command ([#118](https://github.com/auditstream/auditstream/pull/118))
- **(cli)** add first-class --tenant filter to history and export ([#119](https://github.com/auditstream/auditstream/pull/119))

### Bug Fixes
- resolve SonarCloud and CodeQL security findings ([#94](https://github.com/auditstream/auditstream/pull/94))
- **(cli)** harden export checkpoints, database identity and error handling ([#101](https://github.com/auditstream/auditstream/pull/101))
- **(cli)** silence unused sync_dir warning on non-unix targets ([#115](https://github.com/auditstream/auditstream/pull/115))

### Refactors
- deduplicate shared CLI, migration, actor and sink helpers ([#104](https://github.com/auditstream/auditstream/pull/104))


