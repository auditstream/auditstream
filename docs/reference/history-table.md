# History Table and `log_event` Reference

> **Public contract:** Columns, partition naming, `log_event`, and cursor semantics are governed by [spec/history-table.md](../../spec/history-table.md) and [Releases: Version policy](../handbook/releases.md#version-policy).

Every captured database write and every application event lands in `auditstream.changes`.
If you configure a custom `--schema`, substitute that schema name for `auditstream`.

## Columns (`auditstream.changes`)

| Column | Type | Nullability | Default | Meaning |
| --- | --- | --- | --- | --- |
| `id` | `bigint` | `NOT NULL` | `GENERATED ALWAYS AS IDENTITY` | Monotonic insert sequence (insert order, not commit order) |
| `event_id` | `uuid` | `NOT NULL` | `gen_random_uuid()` | Stable unique ID for downstream deduplication |
| `occurred_at` | `timestamptz` | `NOT NULL` | `clock_timestamp()` | Recording timestamp and range partition key |
| `xact_id` | `xid8` | `NOT NULL` | `pg_current_xact_id()` | 64-bit writing transaction ID used by export cursors |
| `source` | `text` | `NOT NULL` | `'db'` | `'db'` for trigger captures; `'app'` for `log_event` |
| `schema_name` | `text` | `NULL` | `NULL` | Audited table schema for `'db'`; `NULL` for `'app'` |
| `table_name` | `text` | `NULL` | `NULL` | Audited table name for `'db'`; `NULL` for `'app'` |
| `table_oid` | `oid` | `NULL` | `NULL` | Audited table OID (`TG_RELID`) for `'db'`; `NULL` for `'app'` |
| `op` | `text` | `NOT NULL` | — | `'INSERT'`, `'UPDATE'`, `'DELETE'`, `'TRUNCATE'`, or app action |
| `record_id` | `jsonb` | `NULL` | `NULL` | Primary key JSON object, `target` for `'app'`, or `NULL` |
| `before` | `jsonb` | `NULL` | `NULL` | Pre-change row minus excluded columns (`UPDATE`, `DELETE`) |
| `after` | `jsonb` | `NULL` | `NULL` | Post-change row minus excluded columns, or `'app'` `data` |
| `changed` | `text[]` | `NULL` | `NULL` | Changed column names on `'UPDATE'`; `NULL` otherwise |
| `actor` | `jsonb` | `NULL` | `NULL` | Resolved actor object without `context`, or `NULL` |
| `context` | `jsonb` | `NULL` | `NULL` | Resolved `context` object, or `NULL` |
| `actor_source` | `text` | `NULL` | `NULL` | `'set_config'`, `'comment'`, `'jwt'`, `'invalid'`, or `NULL` |
| `db_user` | `text` | `NOT NULL` | `session_user` | Session role that initiated the statement |
| `schema_version` | `smallint` | `NOT NULL` | `1` | History table layout version (currently `1`) |

The primary key is `(id, occurred_at)` to satisfy PostgreSQL range partitioning.

## Partitioning and indexes

- `auditstream.changes` uses `PARTITION BY RANGE (occurred_at)` with monthly UTC partitions named `changes_YYYY_MM`.
- A `DEFAULT` partition named `changes_default` always exists so writes never fail when maintenance lags.
- Setup creates monthly partitions three months ahead of the current UTC month, and `auditstream verify --fix` four. `verify` fails below three, so run `auditstream verify --fix` on a schedule, at least once a month.
- If rows land in `changes_default`, PostgreSQL blocks attaching overlapping monthly partitions until those rows move; `auditstream verify --fix` prints the SQL that [moves them](../how-to/verify-in-ci.md#move-rows-out-of-changes_default).
- `auditstream verify` exits `1` whenever `changes_default` holds any row.
- A `BRIN` index on `(occurred_at)` (`changes_occurred_at_brin_idx`) always exists on `auditstream.changes`. On fresh installations, it is created with `autosummarize = on` (inherited by all future partitions) so PostgreSQL autovacuum summarizes newly filled 128-page ranges incrementally on each `autovacuum_naptime` tick without waiting for a table `VACUUM`. Because PostgreSQL does not support `ALTER INDEX ... SET (...)` on partitioned parent indexes, upgrades from earlier releases leave the partitioned parent index unchanged and enable `autosummarize = on` on `changes_default` and current/future monthly leaf partition indexes (`changes_YYYY_MM` from the current UTC month onward, plus partitions later created by migrations or `auditstream verify --fix`), leaving historical partitions older than the current UTC month untouched.

### TOAST compression

When the target PostgreSQL server supports LZ4 TOAST compression (`'lz4' = ANY(enumvals)` on `default_toast_compression` in `pg_catalog.pg_settings`), Auditstream sets `COMPRESSION lz4` on the `before` and `after` `jsonb` columns for parent `auditstream.changes`, `changes_default`, and current/future monthly partitions (`changes_YYYY_MM` from the current UTC month onward).

- **Future partitions:** Monthly partitions created afterward by migrations or `auditstream verify --fix` automatically inherit `COMPRESSION lz4` from parent `auditstream.changes`.
- **Historical partitions:** Partitions older than the current UTC month are left untouched because `ALTER TABLE ... SET COMPRESSION` does not rewrite already-stored TOAST values, avoiding unnecessary `ACCESS EXCLUSIVE` locks on archived months during migrations.
- **Servers without LZ4:** On PostgreSQL builds compiled without `--with-lz4`, migrations detect the missing codec lock-free via `pg_catalog.pg_settings`, skip `SET COMPRESSION lz4`, and fall back to PostgreSQL's built-in `pglz` compression.
- **Dump/restore portability:** When dumping from an LZ4-enabled server and restoring onto a PostgreSQL server compiled without `--with-lz4`, pass `--no-toast-compression` to `pg_dump` or `pg_dumpall` at dump time so standalone `ALTER TABLE ... SET COMPRESSION lz4;` statements are omitted (rows are logically decompressed on dump and re-compressed on restore). `pg_restore` does not accept `--no-toast-compression`; if an archive was already dumped without that flag, re-dump with `pg_dump --no-toast-compression` or remove those `ALTER TABLE ... SET COMPRESSION lz4;` statements from SQL emitted by `pg_restore -f -`.
- **Replication:** Physical (streaming / WAL-based) standbys replicate compressed TOAST tuples verbatim and must also be compiled with `--with-lz4`. Logical replication decodes tuples before sending and is unaffected.

## Capture triggers

The migration generated by `auditstream init` installs four triggers on each audited table (and five more on partitioned tables, see [Partitioned tables and row movement](#partitioned-tables-and-row-movement)):

| Trigger name | Event and granularity | Behavior |
| --- | --- | --- |
| `auditstream_insert` | `AFTER INSERT ... FOR EACH STATEMENT` | Resolves actor once per statement; records `after` |
| `auditstream_update` | `AFTER UPDATE ... FOR EACH ROW` | Compares JSONB row images after exclusions and sets `changed` for recorded updates |
| `auditstream_delete` | `AFTER DELETE ... FOR EACH STATEMENT` | Resolves actor once per statement; records `before` |
| `auditstream_truncate` | `AFTER TRUNCATE ... FOR EACH STATEMENT` | Records table and actor with `NULL` row images |

Excluded columns never appear in `before`, `after`, or `changed`. Primary key columns cannot be excluded so `record_id` is never nullified.

### Partitioned tables and row movement

When an `UPDATE` changes a row's partition key so the row belongs to another partition, PostgreSQL moves the row: it deletes it from the source partition and inserts the new version into the destination partition. Neither `auditstream_update` nor the parent's `INSERT` and `DELETE` statement triggers fire for that move, so on a partitioned audited table the migration installs five more triggers that call `auditstream.capture_move()` with the same arguments. Each has a `WHEN` clause, which PostgreSQL evaluates without calling `capture()`:

| Trigger name | Event and granularity | Fires when | Behavior |
| --- | --- | --- | --- |
| `zz_auditstream_move_begin` | `BEFORE UPDATE ... FOR EACH ROW` | The binary image of a column that a partition key uses changes (for an expression key, a column the expression references; the whole row when the expression references the whole row) | Notes the row and flags it, so that PostgreSQL queues the two halves of its move for the next two triggers |
| `auditstream_move_delete` | `AFTER DELETE ... FOR EACH ROW` | The row being deleted is the source half of a flagged row | Keeps the source row |
| `auditstream_move_insert` | `AFTER INSERT ... FOR EACH ROW` | The row being inserted is the destination half of a flagged row | Keeps the destination row |
| `auditstream_move_end` | `AFTER UPDATE ... REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT` | The transaction has changed a partition key | Joins the kept halves into `UPDATE` events |
| `auditstream_move_reset` | `BEFORE INSERT OR UPDATE OR DELETE ... FOR EACH STATEMENT` | The transaction has changed a partition key | Discards what an earlier statement left behind |

The `WHEN` clause compares binary images (`record_image_eq`), not values, because PostgreSQL routes rows with the partition key's own collation, operator class or expression: a key can tell apart values that the column's `=` calls equal (a case-insensitive column partitioned `COLLATE "C"`, `record_image_ops`, a `citext` column partitioned by `email::text`), but two rows whose key columns have the same binary image always go to the same partition. It also works for column types without `=`, such as `json`.

The `BEFORE UPDATE` trigger is named so that it fires after other `BEFORE UPDATE` row triggers (PostgreSQL fires them in name order, comparing bytes) and sees partition keys they set. A `BEFORE UPDATE` row trigger whose name sorts after it (for example one starting with `zzz` or with a non-ASCII letter) runs too late: a row it moves to another partition by changing the partition key is not recorded at all, and `auditstream verify` reports such triggers as `late_trigger` errors; rename them so that they sort before `zz_auditstream_move_begin`.

PostgreSQL also moves a row when its new version no longer satisfies its partition's bounds, without any key change. A row ends up outside its bounds when an `IMMUTABLE` function that a partition key uses is redefined, or when the collation library changes under a key on a text column (an operating-system or ICU upgrade that changes collation versions). The next `UPDATE` of such a row moves it without a history row, and its other changes are not recorded either; `auditstream verify` cannot see this. After redefining a function a partition key uses, or after a collation version change, check partition placement, and move rows that no longer fit through the parent table with a `DELETE` and an `INSERT`, which are recorded:

```sql
-- Run in a new session (sessions cache the partition bounds they computed), once per audited partitioned table.
DO $$
DECLARE p regclass; c text; n bigint;
BEGIN
  FOR p, c IN
    SELECT t.relid, pg_catalog.pg_get_partition_constraintdef(t.relid)
      FROM pg_catalog.pg_partition_tree('shop.orders') AS t
     WHERE t.isleaf
  LOOP
    CONTINUE WHEN c IS NULL;
    EXECUTE pg_catalog.format('SELECT pg_catalog.count(*) FROM %s WHERE NOT (%s)', p, c) INTO n;
    IF n > 0 THEN
      RAISE WARNING '% holds % row(s) outside its partition bounds', p, n;
    END IF;
  END LOOP;
END $$;
```

The columns that the partition keys use, at every level and including the columns that expression keys reference, are read when `auditstream init` generates the triggers. **After partition DDL** that partitions an audited table by another column (for example attaching a partition that has its own partition key), run `auditstream init` again and apply its migration: until then moves by the new key are not recorded, and `auditstream verify` reports the trigger as `outdated` (an error), so run `verify` after such DDL.

Apart from these two cases, and identical rows of tables without a primary key (see below), a moved row is recorded as **one** `UPDATE` event, the same as an update inside one partition:

- `before` is the source row and `after` the destination row, both without excluded columns.
- `changed` lists every column that differs, including the partition key columns.
- `record_id` comes from `after`, so it holds the new partition key values; `schema_name`, `table_name` and `table_oid` name the audited parent table.
- The actor is resolved the same way as for any other row of the statement.

This holds for LIST, RANGE and multi-level partitioning and for every `UPDATE` statement on the parent: in functions and other triggers, in foreign-key actions (`ON UPDATE CASCADE`, `ON DELETE SET NULL`, `ON DELETE SET DEFAULT`), in data-modifying CTEs that also insert into or delete from the table, and in functions called by an `INSERT`, `DELETE` or `MERGE` on the same table. Rolled-back moves, including those rolled back to a savepoint, leave no event. Other cases:

- A `MERGE` whose only actions are `UPDATE`, or `UPDATE` and `INSERT`, records a moved row as one `UPDATE` when the table has a primary key. A `MERGE` with a `DELETE` action, a `MERGE` on a table without a primary key, and a `MERGE` whose destination `BEFORE INSERT` trigger changes the primary key record a moved row as a `DELETE` of the old row and an `INSERT` of the new row. Rows that a `MERGE` deletes or inserts are recorded once each and are never linked to each other.
- On a table without a primary key, when another part of the same statement inserts or deletes a row identical to a moved row, each part records the row it reports: the move can then be recorded as a `DELETE` plus an `INSERT`, and no row is left out.
- A moved row that a `BEFORE INSERT` trigger on the destination partition discards is recorded as a `DELETE` event with the statement's actor.
- `INSERT ... ON CONFLICT DO UPDATE` cannot move rows: PostgreSQL rejects an update that would.
- Like other statements that name a partition directly, an `UPDATE` naming a sub-partitioned partition does not fire the parent's statement triggers, so moves between that partition's own partitions are not recorded, also when later statements of the same transaction update the parent.

#### Row-movement state and its cost

Transactions that change no partition key column never call `capture_move()`, and never create, read or write row-movement state (on a table with an expression partition key, an `UPDATE` that changes a column the expression references counts as changing the partition key, even when the row stays in its partition). Their `INSERT`, `DELETE` and `UPDATE` statements pay only for the `WHEN` clauses: a comparison of the key columns per updated row, and a lookup of `pg_temp.auditstream_move_tx` in the catalog cache per statement.

The first `UPDATE` of a transaction that changes a partition key keeps its state in the session's temporary schema, created by `auditstream.capture_move()` as the owner role and readable or writable by no other role:

- A table `auditstream_move` and a sequence `auditstream_move_seq`, created on the session's first such transaction and kept until the session ends. Their rows belong to one transaction; rows of finished transactions are ignored, and the table is emptied when a transaction starts using it after it has grown past 8 MB or been analyzed.
- A table `auditstream_move_tx` created in each such transaction and dropped when it commits or rolls back (`ON COMMIT DROP`). Creating it adds and removes catalog rows (in `pg_class`, `pg_type`, `pg_attribute` and `pg_depend`) once per transaction, which autovacuum cleans up like other temporary tables.
- A custom setting `auditstream.move`, set for the transaction only, that flags rows between the `BEFORE UPDATE` trigger and the queueing of their halves. A value set by the session itself only makes the two row triggers fire more often: it cannot create, suppress or change an event, and it cannot make a statement fail.
- A transaction-level advisory lock whose first key is `1635083369`, taken by the first such statement of the transaction; it lets a statement notice state removed by `DISCARD TEMP`. The key is reserved: an application that takes an advisory lock with this first key makes its next statement that changes a partition key fail with `42501`, and, if the session also sets `auditstream.move` itself, its `INSERT` and `DELETE` statements on audited partitioned tables as well.

Because the state is temporary:

- The owner role needs the `TEMPORARY` privilege on the database (normally granted through `PUBLIC`; the migration grants it when missing and fails when it cannot, and `auditstream verify` reports it as `missing` when revoked).
- PostgreSQL refuses `PREPARE TRANSACTION` for a transaction that changed the binary image of a partition key column of an audited table, also when no row moved (`1.0` to `1.00`) and when the change was rolled back to a savepoint. Other transactions can be prepared, also in sessions that changed partition keys before.
- `DISCARD TEMP` and `DISCARD ALL` between transactions remove the state; the next transaction that changes a partition key creates it again. `DISCARD TEMP` in the middle of a transaction that changed a partition key makes the next statement of that transaction that changes one fail with `42501`, and `DISCARD TEMP` during such a statement fails it.
- A statement fails with `42501` in a session where another role created objects with these names in its temporary schema.

`auditstream verify` reports the five triggers as `missing` on partitioned tables set up by earlier releases (and triggers of earlier development versions as `outdated`), and a missing `TEMPORARY` privilege of the owner role as `missing`; run `auditstream init` and apply the generated migration. The measured cost is in [ADR-0011](../decisions/0011-capture-partition-row-movement-as-one-update-event.md#cost).

## Application events (`auditstream.log_event`)

Record domain events without writing directly to `auditstream.changes`:

```sql
SELECT auditstream.log_event(
  action text,
  target jsonb DEFAULT NULL,
  data jsonb DEFAULT NULL
) RETURNS uuid;
```

- `action` must be non-NULL, 1 to 64 characters long, contain no control characters (`Cc`), have no leading or trailing ASCII or Unicode whitespace (`White_Space`), and not match `INSERT`, `UPDATE`, `DELETE`, or `TRUNCATE` (ASCII case-insensitively).
- Invalid actions raise PostgreSQL error `22023` (`invalid_parameter_value`).
- These rules apply to new events. Auditstream 0.1.x accepted actions with leading or trailing whitespace or control characters (for example `' user.login'`), and also whitespace-only actions and padded reserved names (`E'\t'`, `E'insert\t'`). Such rows stay in the history as they are: `history` and `export` read them exactly as stored and never stop on them.
- Rows written by `log_event` set `source = 'app'`, `op = action`, `record_id = target`, and `after = data`.
- `log_event` resolves `actor`, `context`, and `actor_source` using `auditstream.resolve_actor()`, and returns the generated `event_id`.

## Security model

- A `NOLOGIN` owner role dedicated to the database owns the schema, history table, all child partitions, the `changes_id_seq` identity sequence, and all helper functions (`capture()`, `capture_move()`, `resolve_actor()`, and `log_event()`).
  Its name is `capture.owner_role` or, by default, derived from the database name; see [Several databases on one server](../explanation/security-model.md#several-databases-on-one-server).
- `auditstream.capture()`, `auditstream.capture_move()`, `auditstream.resolve_actor()`, and `auditstream.log_event()` run as `SECURITY DEFINER` with `SET search_path = pg_catalog, pg_temp`.
- `auditstream.capture()` verifies that `TG_RELID` matches or is a partition descendant (`pg_partition_ancestors`) of its configured parent table, preventing forged `source = 'db'` rows from triggers attached to unrelated tables.
- Migrations and partition maintenance sanitize ACLs with `CASCADE` to neutralize permissive `ALTER DEFAULT PRIVILEGES` rules: `PUBLIC` has no grants, child partitions and `changes_id_seq` have zero non-owner grants, `capture()` and `resolve_actor()` have zero non-owner `EXECUTE` grants, and `changes` only permits non-grantable `SELECT` for non-owners.
- Application roles should hold `USAGE` on `auditstream`, `SELECT` on `auditstream.changes`, and `EXECUTE` on `auditstream.log_event`.
- Application roles hold no `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, or `WITH GRANT OPTION` privileges on `auditstream.changes` or its partitions.

## Export cursor contract

Concurrent transactions can commit out of `id` order.
`auditstream export` advances an `xid8` snapshot window instead of an `id` cursor:

```sql
SELECT *
FROM auditstream.changes
WHERE ((xact_id > $cursor_xact) OR (xact_id = $cursor_xact AND id > $cursor_id))
  AND xact_id < pg_catalog.pg_snapshot_xmin(pg_catalog.pg_current_snapshot())
ORDER BY xact_id ASC, id ASC;
```

Rows below `pg_snapshot_xmin` have already committed or rolled back, so no later commit can appear behind the cursor.
