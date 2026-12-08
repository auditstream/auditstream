# Capture design

v0.1 captures with generated triggers that write to a partitioned `auditstream.changes` table, owned by a dedicated role and readable but not writable by the application. Every rule below was tested on PostgreSQL 16 with the prototype before v0.1, and the tests of the engine run on PostgreSQL 15 to 19. The numbers in the rules are those of the prototype ([Evidence](evidence.md#experiments)); [Cost](#cost) has the current ones.

## Triggers

- **INSERT and DELETE are statement-level**, with transition tables (`REFERENCING NEW TABLE` or `OLD TABLE`) and the actor resolved once per statement. A 10,000-row insert took 155 to 180 ms this way against 541 to 550 ms with row-level triggers, and single-row inserts also ran faster (7,906 against 6,913 transactions per second).
- **UPDATE stays row-level**. The capture function skips no-op writes by comparing the JSONB row images, including on tables with `json` columns; the trigger has no `WHEN` clause since [#148](https://github.com/auditstream/auditstream/pull/148). A statement-level version was built and measured: about 10% faster on a 10,000-row update, 4% slower on single rows, and it splits a primary-key change into two half-events. Not worth it.
- **TRUNCATE** has its own `AFTER TRUNCATE FOR EACH STATEMENT` trigger. It records the table and the actor, with no rows.
- **Row data** is `to_jsonb(OLD)` and `to_jsonb(NEW)` minus the excluded columns. `changed` lists the keys that differ, and an update that only touches excluded columns writes nothing.
- **Partitioned user tables** get their statement triggers on the parent. A statement that names a partition directly does not fire them, so `verify` reports such tables.
- **Row movement.** An `UPDATE` that changes the partition key so the row belongs to another partition is executed by PostgreSQL as a delete from the old partition and an insert into the new one; neither `auditstream_update` nor the parent's statement-level `INSERT` and `DELETE` triggers fire. Partitioned tables therefore get five more triggers ([ADR-0011](../decisions/0011-capture-partition-row-movement-as-one-update-event.md)), all calling `capture_move()`, each with a `WHEN` clause so that only an `UPDATE` that changes the binary image of a column a partition key uses reaches the function (PostgreSQL routes with the key's own collation, operator class or expression, which can tell apart values that the column's `=` calls equal): a `BEFORE UPDATE` row trigger (`zz_auditstream_move_begin`) notes and flags each such row, row-level `AFTER DELETE` and `AFTER INSERT` triggers keep the two halves of a flagged row, an `AFTER UPDATE` statement trigger joins them into one `UPDATE` event (`before` from the old row, `after` from the new one, `changed` including the partition key, `record_id` from `after`), and a `BEFORE` statement trigger discards what an earlier statement left behind. The state lives in temporary tables of the session, created by `capture_move()` as the owner role the first time a transaction changes a partition key and checked before every use; a transaction-local setting only decides which row events PostgreSQL queues. Transactions that change no partition key never create or read it. A moved row that a destination `BEFORE INSERT` trigger discards is recorded as a `DELETE`; a `MERGE` with a `DELETE` action, or on a table without a primary key, records a moved row as a `DELETE` plus an `INSERT`. A transaction that changes the binary image of a partition key column cannot be prepared for two-phase commit, also when no row moves. The ADR has the measured cost: `INSERT`, `DELETE` and updates that keep the partition key cost about what they cost before; a moving `UPDATE` pays for the extra trigger calls and for creating the per-transaction marker table.

## Who acted: resolution order

1. `nullif(current_setting('auditstream.actor', true), '')`, set with `set_config(..., true)` inside the transaction. After the transaction the setting reads as an empty string, hence the `nullif`.
2. The `auditstream` key of the last comment at the end of `right(current_query(), 4096)`, whose body contains no `/`. `#102` replaced POSIX regex comment extraction with PostgreSQL string builtins (`rtrim`, `right`, `reverse`, `strpos`, `substr`), and `#162` ([ADR-0010](../decisions/0010-no-guc-actor-caching-in-capture-trigger.md)) inlined the fast path directly into `capture()` (with trailing-character and single-`/` short-circuits) and replaced `ltrim` with DFA-cached `pg_catalog.textregexeq(... COLLATE pg_catalog."C", ...)` while keeping the 1–683 unpadded base64url / 512 decoded UTF-8 byte length bounds explicit outside regexes. A comment body that is more than a single `auditstream='…'` pair is matched whole against `COLLATE pg_catalog."C"` patterns, first in the strict mode of [the transport spec](../../spec/transport.md) and then in its escape mode: one checks that the body is a sqlcommenter pair list, one measures the pairs before the first `auditstream` key, and one checks that no other `auditstream` key follows. PostgreSQL matches these patterns in time linear in the length of the body, and nothing is kept between rows: a 3.9 KB comment of 550 short pairs costs about 0.3 ms per row, where the loop used up to 0.2.7, which copied the rest of the body at each pair, took about 26 ms.
3. The `sub` of `request.jwt.claims`, for Supabase and PostgREST callers.
4. No actor: the row is still written, with `actor` NULL and `db_user` set to `session_user`.

- **A malformed payload never aborts the write.** The row is stored with `actor` NULL and `actor_source` set to `invalid`. Any other error inside a trigger aborts the user's own transaction, so every path of the generated SQL is covered by tests.
- **IDs only.** The comment shows up in `pg_stat_activity`, server logs and the first sample `pg_stat_statements` keeps, so names, emails and IP addresses stay out unless a project opts in.
- **Behind RDS Proxy the comment is the default transport.** [AWS documents](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/rds-proxy-pinning.html) that `set_config(..., true)` pins the session there and that `SET LOCAL` inside a transaction does not; it names no rule about comments for PostgreSQL, and RDS Proxy is not tested. Through PgBouncer in transaction mode both paths pass a leak test: actor-less statements sharing server connections with set\_config transactions never pick up an actor.

## The history table

| Column | Type | Note |
| --- | --- | --- |
| `id` | bigint identity | Insert order, not commit order |
| `event_id` | uuid | Stable ID for deduplication downstream |
| `occurred_at` | timestamptz | Partition key |
| `xact_id` | xid8, default `pg_current_xact_id()` | Export cursor |
| `source` | text | `db` for captured changes, `app` for `audit.log()` |
| `schema_name`, `table_name`, `table_oid` | text, text, oid | Target table |
| `op` | text | INSERT, UPDATE, DELETE, TRUNCATE, or the app action name |
| `record_id` | jsonb | Primary key values |
| `before`, `after` | jsonb | Row images without excluded columns |
| `changed` | text\[\] | Keys that differ on UPDATE |
| `actor`, `context` | jsonb | As defined in [the contract](contract.md#actor-and-context) |
| `actor_source` | text | `set_config`, `comment`, `jwt`, `invalid` or NULL |
| `db_user` | text | `session_user` |
| `schema_version` | smallint | Version of this layout |

- **Partitioned by month** on `occurred_at`; the primary key includes it, and a DEFAULT partition always exists. Once a row lands in DEFAULT, PostgreSQL refuses to create that month's partition until the row is moved, which takes a detach, move and re-attach under lock. So the CLI creates partitions three months ahead, and `verify` fails when DEFAULT holds rows.
- **Indexes.** BRIN on `occurred_at`, B-tree on `(xact_id, id)` for export cursors, and the lookup index `changes_record_idx` of [ADR-0008](../decisions/0008-history-lookup-index.md): a B-tree on a 64-bit hash of `record_id` seeded with the table name, then `schema_name`, for rows with a `record_id`. The same key in another table hashes apart, and the events of one hot row share one posting list. Lookups repeat the hash expression so PostgreSQL can use it.
- **The export cursor is an xid8 window.** Each export reads rows where `xact_id >= cursor` and `xact_id < pg_snapshot_xmin(pg_current_snapshot())`, ordered by `xact_id` then `id`, and stores that xmin as the next cursor. A cursor on `id` lost a row in testing when an earlier transaction committed after a later one.
- **App events** go through `auditstream.log_event(action, target, data)`, so adapters never depend on the table layout.

## Security

- The trigger function is `SECURITY DEFINER`, owned by a `NOLOGIN` role, with `SET search_path = pg_catalog, pg_temp` and fully qualified names.
- On managed PostgreSQL the migration runs as a non-superuser, and from PostgreSQL 16 the creator of a role holds only ADMIN on it. The migration therefore grants the owner role to itself when `pg_has_role(current_user, <owner role>, 'USAGE')` is false, before creating objects owned by it (v0.1 used one `auditstream_owner` role; each database now has its own). Found on Neon and Supabase.
- The roles in `capture.app_roles` get `SELECT` on the history table and no write grants. Tested: the application role's INSERT, UPDATE and DELETE on the history table were denied, and its own writes were still captured.
- Bypasses exist (`session_replication_role = replica`, disabling or dropping a trigger). `auditstream verify` reports missing, disabled or outdated triggers; an event trigger that alerts on them comes later.

## Cost

0.2.5, PostgreSQL 19.0 and PgBouncer 1.26.1, 2026-12-01 ([raw output and commands](../../bench/results/0.2.5/README.md)):

- **Single-row writes:** with the CPU as the limit (`tmpfs`, 4 clients) capture takes 73 % of the `UPDATE` throughput and 71 % of the `INSERT` throughput; 81 % of the `UPDATE` throughput with 15 columns, a 368-byte actor and 32 clients. An `UPDATE` of an excluded column only writes no event and costs 41 %. When commits wait for the disk, the disk of the machine varies more than capture costs: 12 alternating pairs have a median of −1.4 % (`UPDATE`) and −3.5 % (`INSERT`), and single pairs go from −72 % to +106 %.
- **Many rows in one statement:** statement-level `INSERT` and `DELETE` capture 242,000 and 262,000 rows per second (+3.5 and +3.7 µs per row). `UPDATE` is captured row by row so that primary-key changes are not split: about 25,000 rows per second with a 368-byte actor in a comment and 51,000 in `set_config` (+39 and +18 µs per row).
- **PgBouncer 1.26.1:** with 64 clients on 8 server connections, comments run 2.3 times as many transactions as `set_config`. 4,507,076 transactions, 0 failed, each recorded with its transport; 0 leaks in the 499,749 that mix `set_config` and no actor on the same connections.

(For historical reference, the initial PostgreSQL 16 prototype with the superseded B-tree lookup index and POSIX regexes measured −40% with comments and −48% with `set_config` on single-row updates.)

## Where it does not run

Aurora DSQL has no triggers. CockroachDB triggers are in preview, and its `current_query()` behavior is unknown. Under Prisma Accelerate, plugins do not see the SQL, and whether the comments reach the database is undocumented; those apps use `set_config` until a test shows otherwise.

## Why triggers, and when logical replication

v0.1 captures with triggers. Logical replication, which reads the WAL through `pgoutput`, was weighed and deferred. The `EventSource` port leaves room for it.

| | Triggers (v0.1) | Logical replication (later) |
| --- | --- | --- |
| Database setup | Any PostgreSQL the app can migrate, managed free tiers included | `wal_level = logical` and a role with REPLICATION. Neon and RDS need it switched on first; RDS also needs a reboot |
| Before and after | `OLD` and `NEW` inside the trigger | Full old rows need `REPLICA IDENTITY FULL` on every audited table, which grows the WAL |
| Actor | Trailing SQL comment per statement, or `set_config` per transaction | Neither reaches the WAL. Each write needs `pg_logical_emit_message(true, 'auditstream', ...)` in an explicit transaction, or a trigger that emits it |
| Write cost | Synchronous: −73 % of single-row `UPDATE` throughput when the CPU is the limit, less than the variation of the disk when commits wait for it ([Cost](#cost)) | Lower on the write path; the cost moves to WAL volume and a consumer |
| Operations | Nothing runs between exports; `export` reads on demand | A consumer runs all the time. A stopped consumer's slot keeps WAL and can fill the disk; `max_slot_wal_keep_size` caps it by invalidating the slot |
| History | In the user's database, queried by the app and the CLI | Wherever the consumer writes it |

Two other options were rejected:

- **An outbox drained by a daemon** with LISTEN/NOTIFY and `FOR UPDATE SKIP LOCKED`. The history table is the product and stays append-only, and marking rows as processed would make it mutable. Production reports also show NOTIFY serializing commits under load; a recent core change targets it, but older supported versions still have it.
- **`set_config` as the main transport.** Comments need no explicit transaction, run `1.8×–2.4×` faster behind PgBouncer, and do not pin RDS Proxy sessions.

A replication mode comes when users ask for less write overhead and accept the operations it needs. It would read the actor from logical decoding messages, which `pgoutput` delivers since PostgreSQL 14 with its `messages` option. Like the comment, any session can send such a message, so it records who the application says acted; it is not proof of identity. The mode would keep the same history record and contract, in its own crate (see [Cross-cutting choices](engine-architecture.md#cross-cutting-choices)).

## Still to prove

Proven on 2026-11-24: identical results on PostgreSQL 15 to 19 locally, and on Neon (PostgreSQL 18.7) and Supabase (PostgreSQL 17.12). Prisma 7.10, Drizzle 0.45 and 1.0, and postgres.js pass on every write path and under concurrency, with zero wrong actors: directly, through PgBouncer and Supavisor in transaction mode, and through the Neon pooler. The Neon HTTP and WebSocket drivers carry the comment and the set\_config transaction intact, direct and pooled. No actor leaked between pooled connections on any platform. Those Neon and Supabase runs used the prototype. The SQL that the engine of 0.2.3 generates ran through the Neon pooler and Supavisor on 2026-11-30 ([raw output](../../bench/results/0.2.3/poolers/README.md)), and the SQL of 0.2.9 on 2026-12-08, through the `Poolers (cloud)` workflow ([raw output](../../bench/results/0.2.9/poolers/README.md)). CI runs the same suite through PgBouncer on PostgreSQL 15 to 19.

- [ ] RDS Proxy, deferred until a user asks for it. AWS documents that set\_config pins the session and names no rule about comments; nobody has run it yet.
