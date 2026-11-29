---
status: proposed
date: 2026-11-28
decision-makers: Auditstream maintainers
---

# Capture partition row movement as one `UPDATE` event

## Context and Problem Statement

An `UPDATE` on a partitioned table that changes a row's partition key so the row belongs to another partition makes PostgreSQL move the row: it deletes the source row and inserts the new version into the destination partition. During that move PostgreSQL fires row-level `AFTER DELETE` and `AFTER INSERT` triggers on the two partitions, but not the row-level `AFTER UPDATE` trigger (`auditstream_update`, cloned to every partition), and not the parent's statement-level `INSERT` or `DELETE` triggers (`auditstream_insert`, `auditstream_delete`), because the statement is an `UPDATE`. Up to v0.1.0 such an `UPDATE` therefore wrote no history row, on PostgreSQL 15 to 19, for LIST, RANGE and multi-level partitioning ([#202](https://github.com/auditstream/auditstream/issues/202)). The [history table contract](../../spec/history-table.md#capture-trigger-guarantees) promises an `UPDATE` event with `before`, `after` and `changed` for every captured update.

The fix has to join the two halves of each moved row, in trigger code, without giving any role other than the owner role a way to influence how halves are joined, and without making the statements that move no row noticeably slower.

## Decision Drivers

* Exactly one `UPDATE` event per moved row, with `before` from the source row, `after` from the destination row, `changed` including the partition key and `record_id` from `after`.
* No change goes unrecorded: every row an audited statement removes from or adds to a partitioned table through its parent produces an event, also when a `BEFORE INSERT` trigger on the destination partition discards a moved row, and also for `UPDATE`s run by foreign-key actions, functions and triggers in any combination. When the two halves cannot be joined with certainty, the move is recorded as a `DELETE` plus an `INSERT`.
* No forged events: an `UPDATE` event for a moved row only for a row whose `BEFORE UPDATE` trigger ran, and nothing an application role can read or write (custom settings, temporary objects, other sessions' state) can create, alter or suppress an event.
* Only an `UPDATE` that really moves a row pays: `INSERT`, `DELETE` and updates that keep the partition key cost about what they cost before, create no state, and can still be prepared for two-phase commit.
* Long transactions stay linear, connection poolers that reset sessions keep working, `SERIALIZABLE` transactions fail no more often, and nothing depends on table statistics or vacuuming.
* Installations upgrade through the normal `auditstream init` refresh migration.

## Considered Options

* **Option A: row-level `AFTER DELETE` and `AFTER INSERT` triggers on the parent that store the two halves of a move, joined by trigger code.** Four ways to decide when the halves are stored and where:
  * **A1, transaction-local custom settings as state** (first implementation). Rejected for the reasons [ADR-0010](0010-no-guc-actor-caching-in-capture-trigger.md) gives for actor caching: every session can read and write custom settings.
  * **A2, permanent tables owned by `auditstream_owner`** shared by all sessions (second implementation). Rejected: every statement on an audited partitioned table read and wrote the same tables, so concurrent `SERIALIZABLE` transactions on unrelated rows failed, and the tables' plans and size depended on statistics and vacuuming.
  * **A3, temporary tables of each session, used by every statement** (third implementation): `BEFORE` statement triggers recorded every `UPDATE`, `INSERT` and `DELETE` statement in the session's state, and the row triggers fired for every inserted and deleted row. Rejected after review: every single-row `INSERT`, `DELETE` and `UPDATE` on a partitioned table cost 50 % to 125 % more, every session created temporary tables on its first write, and transactions that only inserted rows could no longer be prepared.
  * **A4, temporary state created only by rows whose partition key changes.**
* **Option B: statement-level `AFTER UPDATE` with `OLD TABLE` / `NEW TABLE` transition tables alone.** Rejected by [ADR-0010](0010-no-guc-actor-caching-in-capture-trigger.md): when a destination `BEFORE INSERT` trigger discards a moved row the two tables have different lengths, and pairing them by position joins different rows.
* **Option C: always record a moved row as a `DELETE` event plus an `INSERT` event.** Rejected as the default: it loses the link between the old and the new key and contradicts the contract's single `UPDATE` event with `changed`. It remains the result for the statement shapes listed below, where the halves cannot be joined with certainty.

## Decision Outcome

Chosen option: **Option A4**, keeping the maintainers' decision of 2026-11-27 for Option A on every audited partitioned table, and replacing the state handling of the first three implementations.

### Triggers

`auditstream init` installs five more triggers on every audited partitioned table, all calling a dedicated function, `auditstream.capture_move()`, with the same arguments as the other four. Keeping them off `capture()` makes a wrong rollback harmless (see [Limits](#limits)). Each has a `WHEN` clause, which PostgreSQL evaluates without calling the function. Non-partitioned tables get none of them.

| Trigger | Definition | `WHEN` | Role |
| --- | --- | --- | --- |
| `zz_auditstream_move_begin` | `BEFORE UPDATE ... FOR EACH ROW` | The binary image of the columns that the partition keys use, at any level of the partition tree, differs between `OLD` and `NEW` (`NOT record_image_eq(ROW(OLD.a, OLD.b), ROW(NEW.a, NEW.b))`); for an expression key, these are the columns the expression references, and the whole row (`NOT record_image_eq(OLD, NEW)`) when it references the whole row | Announces the row and flags it |
| `auditstream_move_delete` | `AFTER DELETE ... FOR EACH ROW` | The flag of the current trigger depth is set | Stores the source half |
| `auditstream_move_insert` | `AFTER INSERT ... FOR EACH ROW` | The flag of the current trigger depth is set; the `WHEN` clause clears it | Stores the destination half |
| `auditstream_move_end` | `AFTER UPDATE ... REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT` | The transaction created its marker table | Records the stored halves |
| `auditstream_move_reset` | `BEFORE INSERT OR UPDATE OR DELETE ... FOR EACH STATEMENT` | The transaction created its marker table | Discards what an earlier statement left behind |

The `WHEN` clause compares binary images, not values: PostgreSQL routes a row with the partition key's own collation, operator class or expression, which can tell apart values that the column's `=` calls equal (a case-insensitive column partitioned `COLLATE "C"`, `record_image_ops`, a `citext` column partitioned by its `::text`), but it routes two rows whose key columns have the same binary image to the same partition. Comparing images can only fire for more rows than move (a key image that changes within one partition, such as `1.0` to `1.00`); such a row is announced and recorded as an in-place `UPDATE`. Image comparison works for every type, including `json`, `xml` and `point`, which have no `=`. The columns come from the catalog when `auditstream init` generates the triggers: the key columns of every level, and for expression keys the columns the expression references (PostgreSQL records them in `pg_depend`). PostgreSQL records nothing for an expression that references the whole row (for example `region_of(t)`, where `t` is the table's row), so when a level's key expression contains a whole-row reference (`varattno` 0 in `pg_partitioned_table.partexprs`), the trigger compares the whole row; such tables pay the move cost on every `UPDATE` that changes the row. `verify` expects the same gate and reports the trigger as `outdated` when the columns change. Operators in the `WHEN` clauses, which PostgreSQL binds when it creates the trigger, are schema-qualified (`OPERATOR(pg_catalog.>)`), as are the operators and functions of the history table's `CHECK` constraints and defaults, so a migration applied with a `search_path` that lists another schema before `pg_catalog` installs the same definitions.

PostgreSQL fires `BEFORE` row triggers in name order, so `zz_auditstream_move_begin` sees partition keys set by other `BEFORE UPDATE` row triggers; `auditstream verify` reports `BEFORE UPDATE` row triggers whose names sort after it as `late_trigger` errors.

### How a move is recorded

1. **Announcement.** For a row whose partition key columns change, `zz_auditstream_move_begin` runs `capture_move()`, which always returns the row unchanged. The first time in a transaction, it creates a marker table `pg_temp.auditstream_move_tx` (`ON COMMIT DROP`) as the owner role, after checking, and on the session's first move creating, the session's state table `pg_temp.auditstream_move` and sequence `pg_temp.auditstream_move_seq`, and takes a transaction-level advisory lock that witnesses the creation. It then stores an announcement (a hash of the row's old image and its new primary key) and sets a flag for the current trigger depth in the transaction-local setting `auditstream.move`.
2. **Halves.** PostgreSQL then deletes the source row and inserts the destination row, queuing their `AFTER` row events back to back and evaluating the `WHEN` clauses at that moment: the flag makes it queue `auditstream_move_delete` and `auditstream_move_insert`, and the latter's `WHEN` clause clears the flag. Only trigger code of the table runs between the announcement and the queueing. When the events fire, the halves are stored in the state, in firing order, under the parent table and trigger depth.
3. **Pairing.** `auditstream_move_end` checks each stored half against the statement's transition tables, compared as a multiset of row images. A source half that the `OLD TABLE` reports, directly followed by a destination half that the `NEW TABLE` reports, is one `UPDATE` event; a source half without one is a `DELETE` event (the destination discarded the row). A `MERGE` reports moved rows in its `DELETE` and `INSERT` transition tables instead; for it, a source half is joined with the directly following destination half only when both were announced for the same row (old-image hash and new primary key) during the same statement. Halves that belong to another statement of the same query are left to that statement's own trigger, except halves that the `UPDATE`'s own transition tables report: those stay the `UPDATE`'s even when another statement's trigger claimed an identical row (tables without a primary key can hold identical rows), so both record it rather than neither. The actor is resolved once, the events are written, and the halves are deleted.
4. **Other statements of the transaction.** In a transaction that created the marker, `auditstream_insert` and `auditstream_delete` first mark the stored halves that their own transition tables report as theirs (data-modifying CTEs, `MERGE`), and `auditstream_move_reset` discards notes and halves that an earlier statement of the same depth left behind (a `MERGE` without an `INSERT` action, or an `UPDATE` that named a sub-partitioned partition). PostgreSQL fires the `BEFORE UPDATE` statement triggers of a table once per statement, before any of its rows; there `auditstream_move_reset` also records a boundary after the announcements of earlier statements, so that an announcement only ever pairs rows of the statement that made it.

### What makes it safe

* **Only rows whose partition key columns change reach `capture_move()`.** In transactions that change no partition key column, all five `WHEN` clauses are false, so no state is created or read and no transaction ID is assigned for it.
* **The flag is a hint, not state.** It only decides which row events PostgreSQL queues. A flag set by the session itself makes the row triggers fire for plain inserts and deletes: without a marker and its advisory lock they return at once, and with a marker the halves are left to the statement that made them. An `UPDATE` event needs an announcement that only the genuine `BEFORE UPDATE` trigger writes, and the state, the marker and the announcements are tables only the owner role can write. Clearing the flag can only be done between the announcement and the queueing by trigger code of the table itself, which its owner could disable anyway.
* **Objects under the reserved names that the owner role did not create** fail the statement with `42501`. State that `DISCARD TEMP` removed while a transaction still needed it is noticed through the advisory lock, which `DISCARD TEMP` does not release, and fails the statement with `42501` instead of starting over with empty state.
* **Scoping.** Every row of the state carries the transaction ID (`xid8`), the parent table and the trigger depth; statements of other transactions, tables or depths never see it, and rows of earlier transactions are ignored. Announcements are only used by the statement that made them. Rolled-back statements and savepoints roll back their rows with their history rows.
* **Bounded reads.** Every lookup in the state is an index range that starts at the newest level, boundary or announcement of its transaction, table and depth, so a statement never reads the rows that earlier statements of a long transaction left or deleted.

What each statement shape records for a moved row:

| Statement | Recorded for a moved row |
| --- | --- |
| `UPDATE`, including in functions, other triggers, foreign-key actions and data-modifying CTEs that also insert into or delete from the table | One `UPDATE` |
| `UPDATE` run by a function called by an `INSERT`, `DELETE` or `MERGE` on the same table | One `UPDATE` |
| `MERGE` with only `UPDATE` actions, or `UPDATE` and `INSERT` actions, on a table with a primary key | One `UPDATE` |
| `MERGE` with a `DELETE` action, on a table without a primary key, or whose destination trigger changes the primary key | One `DELETE` and one `INSERT` |
| Any of the above, when a `BEFORE INSERT` trigger on the destination discards the new row | One `DELETE` |
| `INSERT ... ON CONFLICT DO UPDATE` | Cannot move rows (PostgreSQL rejects it) |
| `UPDATE` naming a sub-partitioned partition, moving rows between its own partitions | Nothing, like other statements that name a partition |

### Limits

* **Two-phase commit.** A transaction that changes the binary image of a partition key column of an audited table (for an expression key, a column the expression references) uses temporary tables, so PostgreSQL refuses `PREPARE TRANSACTION` for it (`0A000`), also when no row moves (for example `1.0` to `1.00`) and also when the change was rolled back to a savepoint. Every other transaction can be prepared, also in sessions that moved rows before.
* **`DISCARD TEMP`.** Between transactions (also `DISCARD ALL` from a pooler) it only means the next moving transaction creates the state again. Inside a transaction that already moved rows, the next statement of that transaction that moves rows fails with `42501`; during a moving statement it fails that statement.
* **`BEFORE UPDATE` row triggers that sort after `zz_auditstream_move_begin`** (for example names starting with `zzz` or with non-ASCII letters) run after the announcement: a row such a trigger moves to another partition by changing its key is not recorded at all. `auditstream verify` reports each such trigger as a `late_trigger` error, so `verify` in CI fails; renaming it fixes the gap. (Firing a `BEFORE DELETE` row trigger on the source partition instead, which PostgreSQL fires after all `BEFORE UPDATE` triggers of a moving row, would catch these moves and the next case, but needs a per-statement signal that costs 25 to 30 µs on every `UPDATE` statement.)
* **Rows outside their partition's bounds.** PostgreSQL moves a row whenever its new version does not satisfy its partition's bounds, not only when the key changes. A row can end up outside its bounds when an `IMMUTABLE` function that a partition key uses is redefined, or when the collation library changes under a key on a text column (an operating-system or ICU upgrade that changes collation versions). Its key image does not change, so the next `UPDATE` of any of its columns moves it without a history row, and that `UPDATE`'s other changes are not recorded either. Earlier releases record no move at all, so this is not a regression; `verify` cannot see it. After redefining a function a partition key uses, or after a collation version change, check partition placement with the query in the [history table reference](../reference/history-table.md#partitioned-tables-and-row-movement), and move rows that no longer fit through the parent table with a `DELETE` and an `INSERT`, which are recorded.
* **Owner role changes.** The state belongs to the database's owner role. After the history moves to another owner role (`capture.owner_role` changed, or the upgrade from the role v0.1 shared between databases), a session that moved rows before keeps state the new owner role did not create, so its next key-changing `UPDATE` fails with `42501` until it reconnects or runs `DISCARD TEMP` (poolers that run `DISCARD ALL` do this). Setup and `verify` ignore such leftover state, also when a migration adopts the previous owner role again.
* **Partition keys that change without moving the row.** An `UPDATE` that changes the image of a column a partition key uses pays the cost of a move (state, marker, no two-phase commit) even when the row stays in its partition: a RANGE key that changes within its range, or, for an expression key such as `date_trunc('month', created)`, a change of `created` within the month. Updates of other columns of these tables cost what they cost before. For a table partitioned by `date_trunc('month', created)`, an `UPDATE` changing `created` within its month costs about 1.2 ms instead of 0.3 ms (see [Cost](#cost)).
* **Partition DDL.** The `WHEN` clause names the key columns that existed when `auditstream init` generated it. After partition DDL that partitions by another column (attaching a partition that has its own partition key, or partitioning a partition), moves by that column are not recorded until `auditstream init` is run again and its migration applied; `auditstream verify` reports the trigger as `outdated` (an error) until then, so run `verify` after partition DDL.
* **Reserved advisory lock.** The first move of each transaction takes a transaction-level advisory lock whose first key is `1635083369`, which witnesses that the transaction created its state. An application that takes an advisory lock with that first key itself makes its next statement that changes a partition key column fail with `42501`; if the session has also set `auditstream.move` itself, plain `INSERT` and `DELETE` statements on audited partitioned tables fail with `42501` too, because the row triggers then take the lock as proof that state existed.
* **Catalog churn.** Every transaction that moves rows creates and drops its marker table: measured over 1,000 moving transactions, each one inserts and deletes about a dozen catalog rows (one in `pg_class`, two in `pg_type`, six in `pg_attribute` and three in `pg_depend`). Autovacuum cleans them out of the catalogs as it does after any temporary table.
* **Statements that name a partition directly** are not covered, as before: an `UPDATE` that names a sub-partitioned partition does not fire the parent's statement triggers, so moves between that partition's own partitions are not recorded, and later statements discard their halves.
* **Rolling back** to an earlier release means dropping the five triggers and `capture_move()` first (see below). Forgetting it changes no data: an earlier release's migration replaces `capture()` but not `capture_move()`, which still returns every row unchanged from the `BEFORE UPDATE` trigger and starts no row-movement state while `capture()` lacks the marker at the start of its body. Moves are then recorded as that release records them (by `UPDATE`: not at all; by `MERGE`: as a `DELETE` plus an `INSERT` when the `MERGE` has those actions), and `capture_move()` writes nothing, for `UPDATE`, `MERGE`, data-modifying CTEs and foreign-key actions alike. (The first implementations called `capture()` from the `BEFORE UPDATE` row trigger, so an earlier `capture()`, which writes an `UPDATE` row and returns `NULL`, would have cancelled every key-changing `UPDATE` and recorded it as done.)

### Cost

Measured on PostgreSQL 16.15 and 19.0 (`fsync = off`, `synchronous_commit = off`, autovacuum off, `shared_buffers = 256MB`) on an otherwise idle four-core virtual machine, against the release before this change (`9871d9b`, which records no row movement at all), on a LIST-partitioned table with four partitions and a non-partitioned table with the same columns, 200,000 rows each. The two builds ran interleaved in one window, alternating which one goes first.

**Single-row statements**, `pgbench -M prepared`, one client, one autocommit statement per transaction; median of five interleaved 5-second runs. Differences below about 10 % (30 µs) are within the spread of the five runs.

| Table | Statement | PostgreSQL 16 before | PostgreSQL 16 after | PostgreSQL 16 change | PostgreSQL 19 before | PostgreSQL 19 after | PostgreSQL 19 change |
| --- | --- | --- | --- | --- | --- | --- | --- |
| partitioned | `UPDATE` of one row in place | 393 µs | 380 µs | -13 µs (-3 %) | 335 µs | 368 µs | +33 µs (+10 %) |
| partitioned | `UPDATE` moving one row | 105 µs (not recorded) | 1,734 µs | n/a | 92 µs (not recorded) | 1,614 µs | n/a |
| partitioned | `INSERT` of one row | 358 µs | 378 µs | +20 µs (+6 %) | 283 µs | 309 µs | +26 µs (+9 %) |
| partitioned | `DELETE` of one row | 351 µs | 368 µs | +17 µs (+5 %) | 309 µs | 320 µs | +11 µs (+4 %) |
| non-partitioned | `UPDATE` of one row | 236 µs | 246 µs | +10 µs (+4 %) | 230 µs | 210 µs | -20 µs (-9 %) |
| non-partitioned | `UPDATE` of one row changing the column that partitions the other table | 249 µs | 256 µs | +7 µs (+3 %) | 230 µs | 222 µs | -8 µs (-3 %) |
| non-partitioned | `INSERT` of one row | 235 µs | 235 µs | 0 µs (0 %) | 241 µs | 223 µs | -18 µs (-7 %) |
| non-partitioned | `DELETE` of one row | 252 µs | 242 µs | -10 µs (-4 %) | 233 µs | 213 µs | -20 µs (-9 %) |

**Fixed cost per statement without network noise:** 10,000 single-row statements in a PL/pgSQL loop in one session, median of five runs, per statement on the partitioned table: `INSERT` 85.8 → 95.9 µs (PostgreSQL 16) and 99.6 → 91.5 µs (PostgreSQL 19), in-place `UPDATE` 105.1 → 105.9 µs and 104.4 → 101.5 µs, `DELETE` 77.2 → 85.9 µs and 81.4 → 84.2 µs; non-partitioned statements are unchanged. The same build without the five triggers runs these statements faster (`INSERT` 75.0 and 73.0 µs, `UPDATE` 88.5 and 79.5 µs, `DELETE` 83.6 and 68.7 µs; the review's loop with rotated order measured 28.5 and 25 µs for `INSERT`): that is what the `WHEN` clauses cost (PostgreSQL prepares them for every statement) and, for `UPDATE`, the row lock that any `BEFORE UPDATE` row trigger makes PostgreSQL take, which writes a lock record to the WAL: an in-place `UPDATE` writes 914 bytes of WAL instead of 857 in the loop (906 → 961 bytes per autocommit `UPDATE` on PostgreSQL 16). The rest of `capture()` got faster than before, so against `9871d9b` the differences are within the run-to-run spread.

**Expression partition keys** (`PARTITION BY RANGE ((date_trunc('month', created AT TIME ZONE 'UTC')))`, 5,000 rows, same method): an `UPDATE` of another column costs 295 → 314 µs (PostgreSQL 16) and 310 → 313 µs (PostgreSQL 19), like the same table partitioned by the column (290 → 321 µs, 313 → 317 µs), and can be prepared for two-phase commit; an `UPDATE` that changes `created` within its month costs 310 → 1,230 µs and 325 → 1,203 µs, the cost of a move without moving, and cannot be prepared.

**A session's first move, new connections:** with a new connection per transaction (`pgbench -C`), a moving `UPDATE` costs 25.6 ms (PostgreSQL 16) and 25.8 ms (PostgreSQL 19) instead of 4.0 and 4.3 ms, because the session creates its state table, two indexes and sequence; `INSERT` (9.9 → 9.1 ms, 9.7 → 9.2 ms) and in-place `UPDATE` (8.8 → 9.3 ms, 8.7 → 8.6 ms) create nothing. With `DISCARD ALL` before each statement on one connection, a moving `UPDATE` costs 8.4 and 8.3 ms instead of 0.2 ms, other statements the same as before.

**Bulk:** one `UPDATE` moving 20,000 rows takes 3.9 s on both versions (0.2 ms per moved row; 62 and 58 ms before, unrecorded); an in-place `UPDATE` of 20,000 partitioned rows took 2,258 → 1,771 ms (PostgreSQL 16) and 2,168 → 1,760 ms (PostgreSQL 19), and one of 20,000 non-partitioned rows 1,394 → 1,443 ms and 1,428 → 1,327 ms.

**Long transactions** (one transaction, median of three; the 50,000 statements are 12,500 loops of `INSERT`, in-place `UPDATE` and `DELETE` of one row, one loop in ten also moving its row): a 2,000-row move takes 439 ms alone and 386 ms after 50,000 statements in the same transaction (PostgreSQL 16; PostgreSQL 19 490 and 369 ms); a 20,000-row move takes 3.84 s alone and 3.80 s after 20,000 statements without moves (PostgreSQL 19 3.68 and 3.91 s). 20,000 single-row moving `UPDATE`s in one transaction cost 0.77 to 1.04 ms each (PostgreSQL 16; flat from the first thousand to the last), and 10,000 single-row moving `MERGE`s 0.96 to 1.35 ms each (PostgreSQL 19 1.02 to 1.52 ms; flat), instead of 0.1 ms each before. Cost stays linear. Once a transaction has moved rows, its later statements on the table run the statement-level row-movement triggers: the 50,000 statements, 1,250 of them moves, took 9.8 s instead of 4.1 s before (PostgreSQL 16; 9.8 and 3.8 s on PostgreSQL 19); 20,000 statements without moves took 1.98 s instead of 1.58 s (1.74 and 1.62 s); single-row `INSERT`s after a move in the same transaction cost 0.15 to 0.28 ms instead of 0.08 ms.

**WAL and catalog:** a transaction that moves one row writes about 6.5 KB of WAL (6,543 bytes on PostgreSQL 16, 6,473 on PostgreSQL 19; 0.3 KB before) and inserts and deletes 12 catalog rows (its marker table). With `DISCARD ALL` before each moving transaction (a pooler that resets sessions) it writes 42.5 KB (PostgreSQL 16) and 48.3 KB (PostgreSQL 19) of WAL and 94 to 104 catalog rows, because the session's state is created again; after these runs (1,000 moving transactions, 500 of them after `DISCARD ALL`) with autovacuum off, `pg_attribute` had grown from 0.5 to 4.8 to 5.0 MB. Sessions that never change a partition key write no catalog rows.

**Connection poolers** (measured on the previous round's build, whose statements that change no partition key are the same): PgBouncer 1.26, one client, `pgbench -M simple`, median of three 5-second runs:

| Pool mode (before → after, PostgreSQL 16 then PostgreSQL 19) | Partitioned `INSERT` | In-place `UPDATE` | Moving `UPDATE` | Non-partitioned `INSERT` |
| --- | --- | --- | --- | --- |
| transaction, `server_reset_query = DISCARD ALL`, `server_reset_query_always = 1` | 1,612 → 1,514 µs, 1,595 → 1,604 µs | 1,735 → 1,586 µs, 1,831 → 1,747 µs | 333 → 11,144 µs, 358 → 12,474 µs | 1,235 → 1,217 µs, 1,229 → 1,368 µs |
| transaction, `server_reset_query_always = 0` | 517 → 506 µs, 532 → 585 µs | 804 → 670 µs, 681 → 723 µs | 241 → 2,371 µs, 251 → 2,437 µs | 377 → 396 µs, 361 → 360 µs |
| session, `DISCARD ALL`, new client connection per transaction | 2,014 → 1,816 µs, 2,093 → 2,073 µs | 2,268 → 2,048 µs, 2,198 → 2,161 µs | 654 → 12,029 µs, 598 → 12,648 µs | 1,657 → 1,566 µs, 1,690 → 1,592 µs |

Statements that move no row cost the same through every pool mode. A moving `UPDATE` costs about 2.4 ms when the server connection keeps its state, and about 11 to 12.5 ms when the pooler runs `DISCARD ALL` before it (transaction pooling with `server_reset_query_always = 1`, or session pooling with short client sessions), because the state is created again. Eight clients mixing moving, in-place and multi-statement transactions through transaction pooling with `server_reset_query_always = 1` for 15 seconds left a history that replays to the table contents exactly (324 and 444 moves recorded as `UPDATE`, none mispaired, none missing).

**`SERIALIZABLE`** (previous round's build), 8 clients, 15 seconds, random distinct rows, failed transactions:

| Workload | PostgreSQL 16 before | PostgreSQL 16 after | PostgreSQL 19 before | PostgreSQL 19 after |
| --- | --- | --- | --- | --- |
| partitioned in-place `UPDATE` | 4 of 99,988 (0.004 %) | 19 of 88,759 (0.021 %) | 17 of 96,613 (0.018 %) | 16 of 93,267 (0.017 %) |
| partitioned moving `UPDATE` | 398 of 216,535 (0.18 %), not recorded | 192 of 22,030 (0.87 %) | 430 of 258,181 (0.17 %), not recorded | 179 of 23,837 (0.75 %) |
| partitioned `INSERT` | 0 of 159,264 | 0 of 124,963 | 0 of 145,731 | 0 of 144,284 |
| non-partitioned `UPDATE` | 17 of 144,645 (0.012 %) | 23 of 151,767 (0.015 %) | 30 of 161,364 (0.019 %) | 29 of 183,102 (0.016 %) |

The state is temporary and takes no predicate locks; moving transactions fail somewhat more often only because each one now runs about ten times longer, so more of them overlap on the table's index pages.

Reading the numbers:

* `INSERT`, `DELETE` and updates that leave the partition key columns alone cost what they cost before within the noise of single-statement runs; the five triggers cost about 20 to 39 µs per autocommit `INSERT` (this round's and the review's runs), up to 29 µs per statement without network round trips, and about 10 % on a `COPY` of 100,000 rows into the partitioned table (+9 % in the review; +13 % on PostgreSQL 16 and −3 % on PostgreSQL 19 in this round, 1,422 → 1,613 ms and 1,310 → 1,268 ms), because the `WHEN` clause of the `AFTER INSERT` row trigger is evaluated for every row; every `UPDATE` of a partitioned table writes a lock record of about 60 bytes to the WAL. None of them creates or reads state, and they can be prepared for two-phase commit. On tables partitioned by an expression, this holds for every `UPDATE` that leaves the columns the expression references alone.
* An `UPDATE` that moves one row costs about 1.6 to 1.7 ms in its own transaction: four `capture_move()` calls, the marker table that each moving transaction creates and drops (about 6.5 KB of WAL), and the joining; bulk moves cost about 0.2 ms per row, and single-row moves in a long transaction 0.8 to 1.3 ms each. A session's first moving transaction also creates the state (about 20 ms), which connection-per-request applications and poolers that reset sessions pay on every moving transaction.
* Non-partitioned tables get no new triggers and run the same statements as before.

### Measured again before 0.2.0

2026-11-29, PostgreSQL 16, 17 and 19 (the three agree within 1 point unless noted), an idle 8-core machine, `synchronous_commit = off`, `pgbench -M prepared`, one client, medians of five interleaved 3-second runs, partitioned table, the commit before this change against the one with it:

| Transaction | Before | After | Change |
| --- | ---: | ---: | ---: |
| `INSERT` of one row | 59 to 62 µs | 64 to 67 µs | +8 % |
| `UPDATE` of one row in place | 79 to 82 µs | 83 to 85 µs | +4 to 5 % |
| `INSERT` and `DELETE` of one row (PostgreSQL 16 and 17; 19 too noisy to tell) | 151 to 155 µs | 162 to 164 µs | +6 to 7 % |
| Two moving `UPDATE`s | 65 µs (not recorded) | 1.0 ms | |
| Two moves with 20 in-place `UPDATE`s between them | 1.3 ms | 3.2 ms | |

In the last row the in-place `UPDATE`s themselves cost about 80 % more than before the change: after a transaction has moved a row, its later statements on that table run the statement-level row-movement triggers. That is more than the figures above suggest.

### Upgrades and rollback

Upgrading or rolling back through 0.1.0 is not supported ([init](../reference/cli/init.md#validation-and-re-run-behavior)): since each database has its own owner role, the 0.1.0 migration can no longer write to the audit schema. The notes below describe what was tested while this change was developed.

* `auditstream verify` reports the five triggers as `missing` on installations set up by earlier releases, row-movement triggers of earlier development versions as `outdated`, and `auditstream.capture()` as `outdated`. Running `auditstream init` writes a refresh migration because the generated definitions changed; it replaces the functions, drops the obsolete triggers, adds or replaces the five triggers with `CREATE OR REPLACE TRIGGER`, which takes a `SHARE ROW EXCLUSIVE` lock on each partitioned table and its partitions until the migration commits, and grants `TEMPORARY` on the database to the owner role when needed; it fails with `42501` when the migrating role cannot grant it. Generated migrations wait at most `lock_timeout` (5 seconds unless the connection sets one) for each lock.
* After partition DDL that changes which columns partition an audited table (attaching a partition with its own partition key, for example), run `auditstream init` again and apply its migration; `auditstream verify` reports the row-movement trigger as `outdated` until then.
* Rolling back to an earlier release: drop the five triggers on every audited partitioned table and `auditstream.capture_move()` before applying the earlier migration. When that step is forgotten, key-changing updates still change their rows and `capture_move()` writes nothing (tested by applying the migration of the release before this change over this release, with moving `UPDATE`, `MERGE`, data-modifying CTEs and foreign-key actions). The temporary state needs no clean-up. [`auditstream init`](../reference/cli/init.md#validation-and-re-run-behavior) documents the statements.

### Consequences

* Good, because an `UPDATE` that moves rows writes exactly one `UPDATE` event per moved row on PostgreSQL 15 to 19, for LIST, RANGE and multi-level partitioning, nested statements, savepoints, foreign-key actions (including diamonds, cascades several levels deep and actions caused by CTEs), data-modifying CTEs and `MERGE` without `DELETE` actions, while plain `INSERT`, `DELETE`, `TRUNCATE` and same-partition `UPDATE` keep writing one event each. The exceptions are in [Limits](#limits): rows moved by a `BEFORE UPDATE` trigger that fires after `zz_auditstream_move_begin` and rows that no longer fit their partition's bounds are not recorded, and on a table without a primary key a moved row that another part of the same statement also inserts or deletes in an identical copy can be recorded as a `DELETE` plus an `INSERT`, or both statements record it.
* Good, because a moved row that a destination `BEFORE INSERT` trigger discards is recorded as a `DELETE`, so an `UPDATE` through the parent cannot remove rows without a history event.
* Good, because transactions that change no partition key create no state, call `capture()` no more often than before and can be prepared for two-phase commit; their statements cost about what they cost before (see the cost table).
* Good, because the pairing state belongs to one session and transaction, carries no privileges for other roles and is checked before use, announcements belong to the statement that made them, and the one setting involved is only a hint: no setting, statement or function an application role can run creates an `UPDATE` event or links rows that were not one moved row.
* Good, because the state adds no predicate locks, no shared tables to vacuum and no statistics to keep up to date.
* Bad, because an `UPDATE` that moves rows costs more than before: several `capture_move()` calls and, once per transaction, a temporary marker table (see the cost table).
* Bad, because a transaction that changes the binary image of a partition key column of an audited table cannot be prepared for two-phase commit, also when no row moves or the change was rolled back to a savepoint.
* Bad, because a `BEFORE UPDATE` row trigger whose name sorts after `zz_auditstream_move_begin` can move rows that are not recorded; `verify` reports it as an error.
* Bad, because a `MERGE` with a `DELETE` action, or on a table without a primary key, records a moved row as a `DELETE` plus an `INSERT` instead of one `UPDATE`.
* Bad, because, like other statements that name a partition directly, statements naming a partition are not covered: an `UPDATE` that names a sub-partitioned partition does not fire the parent's statement triggers, so moves between that partition's own partitions are not recorded. `auditstream verify` warns about audited partitioned tables (`partitioned_table`).
* Bad, because the refresh migration that adds the triggers takes `SHARE ROW EXCLUSIVE` locks on audited partitioned tables (see [ADR-0010](0010-no-guc-actor-caching-in-capture-trigger.md), whose lock-free function upgrades no longer hold for this release), and the `WHEN` clause has to be regenerated after partition DDL that partitions by another column.
* Neutral, because the function `auditstream.capture_move()`, the five trigger names, the temporary relation names, the setting name `auditstream.move` and the advisory lock key `1635083369` become reserved in the [public contract](../../spec/history-table.md#public-contract-and-breaking-changes), an additive change.

## More Information

* [History table and functions contract (`spec/history-table.md`)](../../spec/history-table.md)
* [ADR-0002: Capture changes with generated triggers](0002-capture-changes-with-generated-triggers.md)
* [ADR-0010: No GUC actor caching or statement-level `AFTER UPDATE`](0010-no-guc-actor-caching-in-capture-trigger.md), amended by this ADR once accepted
* [Capture design](../handbook/capture-design.md)
* [History table reference](../reference/history-table.md#partitioned-tables-and-row-movement)
* Tests: `crates/auditstream-pg/tests/it/capture.rs` (row movement, partition keys with their own collation, operator class or expression, foreign-key actions and diamonds, `MERGE`, CTEs, functions, partition-named statements and stray flags, announcements of earlier statements, identical rows without a primary key, planted temporary objects and `DISCARD TEMP`, two-phase commit and sessions without moves, long transactions of moving `UPDATE` and `MERGE` statements, concurrency, `SERIALIZABLE`), `crates/auditstream-pg/tests/it/verify.rs` (`TEMPORARY` privilege, stale partition keys, obsolete and late triggers, upgrade drift), `crates/auditstream-pg/tests/it/triggers.rs` (a migration that cannot grant `TEMPORARY` fails), `crates/auditstream-pg/tests/it/migrations.rs` (v0.1.0 upgrade, v0.1.0 migration applied over this release) and the `partitioned-row-movement`, `partitioned-row-movement-in-functions` and `partitioned-row-movement-without-primary-key` cases in `spec/conformance/capture/edge-tables.json`
