# History Table and Functions Contract

**Spec version:** 0.2.1 (tag: `spec-v0.2.1`)

This document defines the normative PostgreSQL history table layout, partitioning rules, trigger guarantees, application event function (`auditstream.log_event`), security model, and export cursor contract. The key words "MUST", "MUST NOT", "SHOULD", "SHOULD NOT", and "MAY" are interpreted as described in [spec/README.md](README.md#normative-wording).

Actor payloads are defined in [spec/actor.md](actor.md) and actor resolution / `actor_source` values are defined in [spec/transport.md](transport.md).

The default audit schema name is `auditstream`. The engine allows configuring another schema name; everywhere this specification names `auditstream`, implementations MUST substitute the configured schema name consistently.

## Public contract and breaking changes

The following database surface is part of the public contract:

- The `auditstream.changes` table columns, PostgreSQL types, nullability, defaults, and column semantics.
- The `schema_version` column value (`1` for specifications `0.1.0` to `0.2.1`).
- Partition naming (`changes_YYYY_MM` and `changes_default`) and the `DEFAULT` partition invariant.
- Function names and signatures: `auditstream.log_event(text, jsonb, jsonb)`, `auditstream.capture()`, `auditstream.capture_move()`, and `auditstream.resolve_actor()`.
- Trigger names on audited tables: `auditstream_insert`, `auditstream_update`, `auditstream_delete`, and `auditstream_truncate`, plus, on partitioned audited tables, the row-movement trigger names `zz_auditstream_move_begin`, `auditstream_move_end`, `auditstream_move_delete`, `auditstream_move_insert`, and `auditstream_move_reset`.
- Reserved names for row movement: the relation names `auditstream_move`, `auditstream_move_seq`, and `auditstream_move_tx` in the temporary schema of every session that changes a partition key of a partitioned audited table, the custom setting `auditstream.move`, and transaction-level advisory locks whose first key is `1635083369`. The relations' columns, indexes, and contents, the setting's values, and the locks' second keys are internal to `auditstream.capture_move()` and `auditstream.capture()` and are not part of the contract.
- The export cursor window and ordering semantics.

Any breaking change to the history table layout or functions MUST increment `schema_version`, follow the RFC process in [spec/README.md](README.md#when-an-rfc-is-required), and ship with an upgrade migration written by `auditstream init`.

## History table (`auditstream.changes`)

Every captured database change and every application event MUST be written as a row in `auditstream.changes` with the following columns:

| Column | PostgreSQL type | Nullability | Default | Meaning |
| --- | --- | --- | --- | --- |
| `id` | `bigint` | `NOT NULL` | `GENERATED ALWAYS AS IDENTITY` | Monotonic insert sequence; **insert order, NOT commit order**. |
| `event_id` | `uuid` | `NOT NULL` | `gen_random_uuid()` | Stable unique identifier used by export consumers for deduplication. |
| `occurred_at` | `timestamptz` | `NOT NULL` | `clock_timestamp()` | Wall-clock time when the row was recorded; partition key. |
| `xact_id` | `xid8` | `NOT NULL` | `pg_current_xact_id()` | 64-bit transaction ID of the writing transaction; export cursor key. |
| `source` | `text` | `NOT NULL` | `'db'` | `'db'` for trigger-captured writes; `'app'` for `auditstream.log_event()`. |
| `schema_name` | `text` | `NULL` | `NULL` | Audited table schema, when the row is written, for `'db'` events; `NULL` for `'app'` events. |
| `table_name` | `text` | `NULL` | `NULL` | Audited table name, when the row is written, for `'db'` events; `NULL` for `'app'` events. |
| `table_oid` | `oid` | `NULL` | `NULL` | Audited table OID for `'db'` events (`TG_RELID`, or the partitioned parent for rows of its partitions; see **Audited table of a row**); `NULL` for `'app'` events. |
| `op` | `text` | `NOT NULL` | — | `'INSERT'`, `'UPDATE'`, `'DELETE'`, `'TRUNCATE'`, or the `'app'` action name. |
| `record_id` | `jsonb` | `NULL` | `NULL` | JSON object mapping primary key column names to values; `NULL` when table has no primary key or on `'TRUNCATE'`; `target` for `'app'` events. |
| `before` | `jsonb` | `NULL` | `NULL` | Pre-change row image minus excluded columns (`UPDATE` and `DELETE` only). |
| `after` | `jsonb` | `NULL` | `NULL` | Post-change row image minus excluded columns (`INSERT` and `UPDATE`), or `data` for `'app'` events. |
| `changed` | `text[]` | `NULL` | `NULL` | Column names whose values differ between `before` and `after` (excluding excluded columns) on `'UPDATE'`; `NULL` otherwise. |
| `actor` | `jsonb` | `NULL` | `NULL` | Resolved actor object (without `context`), or `NULL` when absent or malformed. |
| `context` | `jsonb` | `NULL` | `NULL` | Resolved `context` object extracted from the actor payload, or `NULL` when absent or malformed. |
| `actor_source` | `text` | `NULL` | `NULL` | `'set_config'`, `'comment'`, `'jwt'`, `'invalid'`, or `NULL` per [spec/transport.md](transport.md#resolution-precedence-and-actor_source). |
| `db_user` | `text` | `NOT NULL` | `session_user` | Database session role that initiated the write. MUST use `session_user` (never `current_user`, which inside `SECURITY DEFINER` is the owner role). |
| `schema_version` | `smallint` | `NOT NULL` | `1` | Layout version of the history table (`1` in specs `0.1.0` to `0.2.1`). |

The primary key MUST be `(id, occurred_at)` so PostgreSQL range partitioning on `occurred_at` is satisfied.

## Partitioning and indexes

- `auditstream.changes` MUST be `PARTITION BY RANGE (occurred_at)` using monthly UTC boundaries `[YYYY-MM-01 00:00:00+00, next_month 00:00:00+00)`.
- Monthly partitions MUST be named `changes_YYYY_MM` (for example `changes_2026_11`).
- A `DEFAULT` partition named `changes_default` MUST always exist so writes never fail when partition maintenance lags.
- Setup and partition maintenance MUST maintain monthly partitions at least **3 months ahead** of the current month (current month plus the next 3 months).
- Once any row lands in `changes_default`, PostgreSQL refuses to create or attach a monthly partition overlapping that row's `occurred_at` until the row is detached, moved, and re-attached under lock. Therefore, `auditstream verify` MUST fail whenever `changes_default` contains one or more rows.
- A `BRIN` index on `(occurred_at)` MUST always exist on `auditstream.changes`. Additional lookup indexes (such as on `(table_name, record_id, occurred_at)`) MAY be created; their exact shape is left to implementations and benchmarks.

## Capture trigger guarantees

Generated triggers on audited tables MUST use `auditstream.capture()` (and `auditstream.resolve_actor()`) with the following trigger names and observable guarantees; the row-movement triggers of partitioned tables use `auditstream.capture_move()` instead (see below):

| Operation | Trigger name | Granularity and condition | Guarantees |
| --- | --- | --- | --- |
| `INSERT` | `auditstream_insert` | `AFTER INSERT ... REFERENCING NEW TABLE ... FOR EACH STATEMENT` | Resolves the actor once per statement. Writes one row per inserted row with `op = 'INSERT'`, `before = NULL`, `after = to_jsonb(row) - excluded`, `changed = NULL`. |
| `UPDATE` | `auditstream_update` | `AFTER UPDATE ... FOR EACH ROW` | Strips excluded columns from `before` and `after`; if `before = after` after stripping (a no-op update, or an update touching only excluded columns), MUST write no history row. Sets `changed` to the keys where `before->k IS DISTINCT FROM after->k`. MUST NOT have a `WHEN` clause: comparing `OLD.*` with `NEW.*` fails for column types without an equality operator (`json`, `xml`, `point`) and skips changes that type equality ignores (for example a case-only change in a `citext` column). |
| `DELETE` | `auditstream_delete` | `AFTER DELETE ... REFERENCING OLD TABLE ... FOR EACH STATEMENT` | Resolves the actor once per statement. Writes one row per deleted row with `op = 'DELETE'`, `before = to_jsonb(row) - excluded`, `after = NULL`, `changed = NULL`. |
| `TRUNCATE` | `auditstream_truncate` | `AFTER TRUNCATE ... FOR EACH STATEMENT` | Writes one row with `op = 'TRUNCATE'`, `record_id = NULL`, `before = NULL`, `after = NULL`, `changed = NULL`, and the resolved actor. |

Additional capture rules:

- **Excluded columns:** configured excluded columns MUST NEVER appear in `before`, `after`, or `changed`. Primary key columns MUST NOT be configured in excluded columns, so `record_id` is never silently nullified.
- **`record_id`:** MUST be a JSON object mapping each primary key column name to its value (taken from `after` on `INSERT`/`UPDATE` and from `before` on `DELETE`, supporting single and composite primary keys), and MUST be `NULL` for tables without a primary key and for `TRUNCATE`.
- **Partitioned user tables:** statement-level triggers (`auditstream_insert`, `auditstream_delete`, `auditstream_truncate`, and the row-movement statement triggers) attach to the parent partitioned table. A SQL statement that targets a child partition directly does not fire statement triggers attached to the parent, so `auditstream verify` MUST report audited partitioned tables and warn about direct partition writes.
- **Audited table of a row:** `schema_name`, `table_name`, and `table_oid` of a `'db'` row MUST identify the table on which the firing trigger was created, with the schema and table name it has when the row is written: for a statement-level trigger, the relation it fires on (`TG_RELID`, `TG_TABLE_SCHEMA`, `TG_TABLE_NAME`); for a row-level trigger that PostgreSQL cloned onto a partition, the partitioned table whose trigger it was cloned from, found by following `pg_catalog.pg_trigger.tgparentid` from the firing trigger (`TG_RELID`, `TG_NAME`) to a trigger without a parent. On partitioned audited tables, generated triggers pass the table's schema and name at generation time as `TG_ARGV[2]` and `TG_ARGV[3]`. `auditstream.capture()` and `auditstream.capture_move()` MUST NOT fail a write because these arguments name another table or no table (for example after `ALTER TABLE ... RENAME`, `ALTER SCHEMA ... RENAME`, or a restore), MAY take the root of `TG_RELID`'s partition tree (`pg_catalog.pg_partition_root(TG_RELID)`) as the audited table without the catalog lookup while the arguments name it, and MUST NOT otherwise use them to decide which table is recorded, so a trigger that a privileged role attaches to an unrelated table records that table, never the table its arguments name. Renaming an audited table, its schema, or a partition, and attaching or creating partitions later, MUST NOT make writes fail.
- **Row movement on partitioned user tables:** an `UPDATE` through the parent table that changes a row's partition key so the row moves to another partition MUST be recorded as exactly one row with `op = 'UPDATE'`, `before` from the source row, `after` from the destination row (both minus excluded columns), `changed` computed as for `auditstream_update` (so it includes the partition key columns), and `record_id` taken from `after`; when `before = after` after stripping excluded columns, no row is written. This applies to every `UPDATE` statement on the parent, including `UPDATE` statements run by functions, triggers, and foreign-key actions, `UPDATE` statements in data-modifying CTEs, and `UPDATE` statements that a function runs while an `INSERT`, `DELETE`, or `MERGE` on the same table is in progress. Additional rules:
  - A `MERGE` statement MAY record a moved row as one `'DELETE'` row for the source row followed by one `'INSERT'` row for the destination row instead.
  - Every row removed or added MUST be recorded, and a deleted row and an unrelated inserted row MUST NOT be recorded as one `'UPDATE'` row. When identical rows of a table without a primary key make it ambiguous which statement a row belongs to, the row MUST be recorded by each candidate statement rather than by none.
  - A moved row whose destination row is discarded (for example by a `BEFORE INSERT` trigger on the destination partition returning `NULL`) MUST be recorded as a `'DELETE'` row with the statement's actor.
  - Statements that do not update the table (including `INSERT ... ON CONFLICT DO UPDATE`, which cannot move rows) MUST NOT produce row-movement `'UPDATE'` rows.
  - Statements that name a partition directly are outside these rules, like other direct partition writes: rows they move, delete, or insert MAY be unrecorded, but they MUST NOT cause any row to be recorded as an `'UPDATE'` that no `UPDATE` of the parent moved.
  - On partitioned audited tables, generated triggers MUST include the five row-movement triggers below in addition to the four above, all using `auditstream.capture_move()` with the same arguments as `auditstream.capture()`. `auditstream.capture_move()` MUST return `NEW` unchanged from the `BEFORE UPDATE` row trigger, and MUST NOT start row-movement state while `auditstream.capture()` is not the definition it was generated with, so that a migration of an earlier release that replaces `auditstream.capture()` without dropping these triggers can neither cancel an update nor produce rows; moves are then not recorded, as before this specification version:

    | Trigger name | Granularity |
    | --- | --- |
    | `zz_auditstream_move_begin` | `BEFORE UPDATE ... FOR EACH ROW`, with a `WHEN` clause that is true when the binary image of a column that a partition key uses (at any level of the partition tree; for an expression key, every column the expression references) differs between `OLD` and `NEW`, and that compares the whole row image when those columns are unknown or a key expression references the whole row. It MUST NOT compare with the columns' `=` operators: a partition key's collation, operator class, or expression can route values to different partitions that `=` calls equal |
    | `auditstream_move_delete` | `AFTER DELETE ... FOR EACH ROW`, with a `WHEN` clause that reads `auditstream.move` |
    | `auditstream_move_insert` | `AFTER INSERT ... FOR EACH ROW`, with a `WHEN` clause that reads and clears `auditstream.move` |
    | `auditstream_move_end` | `AFTER UPDATE ... REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT`, with a `WHEN` clause that is true only in transactions that created `pg_temp.auditstream_move_tx` |
    | `auditstream_move_reset` | `BEFORE INSERT OR UPDATE OR DELETE ... FOR EACH STATEMENT`, with the same `WHEN` clause as `auditstream_move_end` |

  - Transactions that run no `UPDATE` changing a column a partition key uses (for an expression key: a column the expression references) MUST NOT create, read, or write row-movement state, so their cost and their `PREPARE TRANSACTION` behavior do not depend on row movement. A transaction that changes such a column of a partitioned audited table uses temporary relations, so PostgreSQL refuses to `PREPARE` it.
  - `BEFORE` row triggers fire in name order, so a `BEFORE UPDATE` row trigger whose name sorts after `zz_auditstream_move_begin` can move a row without any history row; `auditstream verify` MUST report each such trigger on an audited partitioned table or its partitions as an error.
- **Error behavior:** malformed actor payloads MUST NEVER abort the write (per [spec/transport.md](transport.md#malformed-inputs-and-validation-parity)). Any other trigger error aborts the user's transaction so audit gaps are not silently ignored.

## Application events (`auditstream.log_event`)

Adapters MUST NOT insert directly into `auditstream.changes`. Application-level events MUST go through:

```text
auditstream.log_event(action text, target jsonb DEFAULT NULL, data jsonb DEFAULT NULL) RETURNS uuid
```

Requirements:

- **Validation:**
  - `action` MUST be non-NULL, MUST have length between **1 and 64 characters** inclusive, MUST NOT contain control characters (Unicode category `Cc`: `U+0000..U+001F`, `U+007F`, `U+0080..U+009F`), MUST NOT have leading or trailing ASCII or Unicode whitespace (Unicode `White_Space`), and MUST NOT match `'INSERT'`, `'UPDATE'`, `'DELETE'`, or `'TRUNCATE'` ASCII case-insensitively.
  - `target`, when non-NULL, MUST be a JSON object (`jsonb_typeof(target) = 'object'`).
  - `data`, when non-NULL, MUST be a JSON object (`jsonb_typeof(data) = 'object'`).
  - Any invalid parameter MUST raise an exception (`22023` / `invalid_parameter_value`).
  - **Stored actions:** these rules apply when an event is written. `log_event()` of specification 0.1.x only required 1 to 64 characters, not only spaces, and no reserved name after trimming spaces, so histories recorded with it can hold `op` values that the current rules reject (for example `' user.login'`, `E'user\x1b[31m.login'`, `E'\t'`, or `E'insert\t'`). Readers (history lookup and export) MUST decode every stored `op` value as stored: `'INSERT'`, `'UPDATE'`, `'DELETE'`, and `'TRUNCATE'` are database operations and every other value is an application action. They MUST NOT fail, skip, or rewrite a row because of its `op` value (see [spec/export.md](export.md#operation-op)). Setup MUST NOT rewrite or remove such rows.
- **Columns written:** `source = 'app'`, `op = action`, `record_id = target`, `after = data`, `schema_name = NULL`, `table_name = NULL`, `table_oid = NULL`, `before = NULL`, `changed = NULL`, `actor` / `context` / `actor_source` from `auditstream.resolve_actor()`, `db_user = session_user`, `schema_version = 1`.
- **Return value:** MUST return the generated `event_id` (`uuid`).
- **Grants:** application roles MUST receive `EXECUTE` on `auditstream.log_event(text, jsonb, jsonb)` while keeping no write grants on `auditstream.changes`.

## Security model

- **Owner role:** a `NOLOGIN` owner role MUST own the `auditstream` schema, `auditstream.changes` (and all attached child partitions), the implicit `changes_id_seq` identity sequence, and all functions in the schema, and MUST hold the `TEMPORARY` privilege on the database when partitioned tables are audited. Role names are shared by every database on a PostgreSQL server, so each database MUST have its own owner role: the owner role MUST NOT own objects in any other database on the same server.
- **Owner role name:** implementations MAY let operators configure the owner role name. When none is configured, setup MUST derive the name, when it runs, from the name of the database it runs in (`current_database()`), so one migration file gives every database its own owner role. The derived name is `auditstream_owner_`, followed by the first 32 characters of the database name with ASCII letters lowercased and every character other than `a`–`z`, `0`–`9` and `_` replaced by `_`, followed by `_` and the first 12 lowercase hexadecimal digits of the SHA-256 digest of the database name encoded as UTF-8. The result is at most 63 bytes and stays the same across a dump and restore into a database with the same name. After a database rename or a restore under another name, applying the migration again MUST move the objects to the owner role of the new name (see **Upgrade from another owner role**). For example, the database `postgres` derives `auditstream_owner_postgres_a942b37ccfaf` and the database `gx_a` derives `auditstream_owner_gx_a_17dd11be5f14`.
- **Existing owner role:** setup MUST stop with an error, before it creates or changes any Auditstream object, when the owner role already owns objects in another database. The derived name is predictable, so another role on the server can create the owner role first. When the owner role already exists and does not own the audit schema yet, setup MUST also stop with an error, before it changes any Auditstream object, when the role has `LOGIN`, `SUPERUSER`, `CREATEROLE`, `CREATEDB`, `REPLICATION`, or `BYPASSRLS`, is a member of another role, owns objects in the database outside the audit schema (other than the row-movement state that sessions keep in their temporary schemas, see **Row-movement state**), or has a non-superuser member other than the migration role and the trusted migration roles (the roles the operator declared, or the owner of the database when none are declared; see **Trusted migration roles**). On PostgreSQL 15, where `verify` reports every member of the owner role, trusted migration roles MUST NOT be exempt from this check. On PostgreSQL 16+, when the owner role already exists and the migration role is neither a superuser nor holds `ADMIN OPTION` on it (directly or through a role it inherits), setup MUST stop with an error that names the role and the `GRANT ... WITH ADMIN TRUE, INHERIT FALSE, SET FALSE` statement a superuser can run.
- **Concurrent setups:** after setup has created its objects and before it commits, it MUST take a lock on the owner role that concurrent setups in other databases also take (for example the lock `COMMENT ON ROLE` takes), and then repeat the checks of **Existing owner role**, so two concurrent setups in different databases cannot both give their history to one owner role. The repeated checks MUST also cover an owner role that another session created after setup's first checks.
- **Upgrade from another owner role:** when the audit schema is owned by a role other than the owner role and the migration role (for example `auditstream_owner`, the single owner role v0.1 used for every database on a server), setup MUST transfer ownership of the schema and of the objects this document defines (`changes` and its partitions with their indexes and identity sequence, `capture()`, `capture_move()`, `resolve_actor()`, and `log_event(text, jsonb, jsonb)`) to the owner role within the setup transaction. Before it changes anything, setup MUST stop with an error that names every other object in the schema, every trigger or rule on the history tables, and every large object the previous role owns in the database (large objects belong to no schema; setup MUST NOT move or drop them), and MUST NOT transfer them. Setup MUST revoke the privileges on the schema and its objects held by roles that a member of the previous role, other than the migration role, superusers and the trusted migration roles, can act as, and MUST remove the default privileges the previous role has in the schema. The transfer MUST keep every row, MUST NOT drop, rename, or change the attributes of the previous role (other databases may still use it), MUST revoke any membership it acquires before the transaction ends, and MUST lock the audited tables before the history table so concurrent audited writes cannot deadlock with it.
- **Generated definition:** every time setup runs (a first install, a refresh, or an upgrade), it MUST make the history tables (`changes` and its partitions) and the privileges match this document before it commits, as follows. It MUST reset column defaults, `NOT NULL`, the `GENERATED ALWAYS` identity on `id` and the options of its sequence (`bigint`, increment 1, minimum 1, maximum 9223372036854775807, start 1, cache 1, no cycle), storage, storage parameters, `UNLOGGED`, `REPLICA IDENTITY`, and `FORCE ROW LEVEL SECURITY` to the generated definition, and restore the `CHECK` constraints the Reference DDL creates. It MUST make the privileges on the audit schema, `changes` (table and columns) and `log_event(text, jsonb, jsonb)` exactly the generated ones: those of the owner role; `USAGE`, `SELECT` on `changes`, and `EXECUTE` on `log_event()` for the application roles the operator configured; `USAGE` and `SELECT` on `changes` for the read-only roles the operator configured; and `USAGE` and `SELECT` on `changes` already granted to the read-only roles `auditstream_exporter` and `auditstream_verify`. It MUST revoke every other privilege, grant option and column privilege on them, and MUST remove the default privileges of the owner role. It MUST stop with an error that names the object, before it commits, on a difference it cannot reset safely: a column or constraint the Reference DDL does not create, a missing or retyped column, a generated column, an identity on another column or none on `id`, a changed primary key, a trigger or rule on the history tables, a Row-Level Security policy on a partition, membership in a publication, or an index that uses a function, operator, operator class, collation or type outside `pg_catalog`. It MUST NOT drop Row-Level Security policies on `changes` or disable Row-Level Security on it, because operators create them (see the multi-tenant guide). It MUST NOT lock a partition when it changes nothing in it.
- **Verifying the definition:** an implementation of `auditstream verify` MUST compare every attribute that **Generated definition** lists with the generated definition and report every difference, and MUST list every Row-Level Security policy on `changes`, at least as information, so an operator can review it (for example after an upgrade from a role that several databases shared).
- **Trusted migration roles:** an implementation of `auditstream verify` MUST report every non-superuser role that holds `SET` or `INHERIT` on the owner role (on PostgreSQL 15, any membership), and every non-superuser role that holds `ADMIN` on it unless the operator declared that role a trusted migration role. When the operator declares none, implementations MAY trust the owner of the database by default. On PostgreSQL 16+, implementations MUST also report, at least as a warning, every other non-superuser role that can reach the owner role through a chain of `ADMIN`, `SET`, or `INHERIT` memberships in its members, such as a role holding `ADMIN OPTION` on a trusted migration role, and SHOULD report such a chain as an error when it includes `SET` or `INHERIT`. Implementations MUST also report every object in the audit schema that this document does not define, default privileges in the audit schema or for the owner role, and large objects that the owner role owns. Any role that can act as the owner role can rewrite the history it owns.
- **PostgreSQL 15 boundary *(Informative)*:** on PostgreSQL 15, a role with `CREATEROLE` can grant itself membership in any non-superuser role, including another database's owner role and migration role. Every `CREATEROLE` role on a PostgreSQL 15 server is therefore trusted with the history of every database on that server; per-database owner roles do not change this. PostgreSQL 16 and newer limit `CREATEROLE` roles to roles they hold `ADMIN OPTION` on.
- **Row-movement state:** state that `auditstream.capture_move()` and `auditstream.capture()` keep to record row movement MUST NOT be readable or writable by application roles. It is kept in temporary relations with the reserved names above, created by `auditstream.capture_move()` as the owner role in the session's own temporary schema the first time a transaction changes a partition key, with no privilege granted to `PUBLIC` or any other role. Before it reads or writes them, `auditstream.capture()` MUST check that they exist in the session's temporary schema and are owned by the owner role, and MUST raise `42501` otherwise, so that objects another role creates under those names are never used; state that was removed while a transaction still needed it (for example by `DISCARD TEMP`) MUST also make the statement fail with `42501`. Session and transaction settings (`set_config`, custom placeholder parameters such as `auditstream.move`) MAY be used only as hints that decide which trigger events PostgreSQL queues: whatever value an application role sets or clears, they MUST NOT create, suppress, or alter a history row and MUST NOT make a statement fail. An `'UPDATE'` row for a moved row MUST only be written for a row whose `BEFORE UPDATE` trigger ran in the same statement. Rows of the state MUST be scoped to one transaction, table, and trigger depth, and state that a statement leaves behind MUST NOT be used by a later statement.
- **Partition creation under owner role (`ALTER DEFAULT PRIVILEGES` immunity):** `auditstream.changes`, `changes_default`, and every `changes_YYYY_MM` partition MUST be created under the owner role (via `SET LOCAL ROLE`). Child partitions and `changes_id_seq` MUST NOT grant any privileges to `PUBLIC` or non-owner roles, `auditstream.changes` MUST NOT grant write privileges (`INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `REFERENCES`, `TRIGGER`, or `MAINTAIN`), column-level write grants, or `WITH GRANT OPTION` to `PUBLIC` or non-owner roles, and `auditstream.capture()` / `auditstream.capture_move()` / `auditstream.resolve_actor()` MUST NOT grant `EXECUTE` to `PUBLIC` or non-owner roles, even when the migration role has `ALTER DEFAULT PRIVILEGES ... GRANT ALL ON TABLES/SEQUENCES/FUNCTIONS TO <app_role>`.
- **`SECURITY DEFINER`, `search_path`, and parent validation:** `auditstream.capture()`, `auditstream.capture_move()`, `auditstream.log_event()`, and any helper invoked by them MUST be `SECURITY DEFINER`, owned by the owner role, declared with `SET search_path = pg_catalog, pg_temp`, and MUST reference all objects by schema-qualified names. `auditstream.capture()` and `auditstream.capture_move()` MUST take the audited table they record from the catalog as **Audited table of a row** describes, never from trigger arguments alone, so that a trigger attached to an unrelated table can only record that table.
- **Pinned `search_path` for setup and tooling:** every generated install or migration statement sequence MUST start, inside its transaction, by saving the caller's `search_path` and setting it transaction-locally to `pg_catalog, pg_temp` (`set_config('search_path', 'pg_catalog, pg_temp', true)`), MUST verify, in its second statement, that the pin is in effect and otherwise, before any change, pin `search_path` for the session (`set_config(..., false)`), warn, and try to end the session (`pg_catalog.pg_terminate_backend(pg_catalog.pg_backend_pid())`), catching a failure to end it so that the session-level pin stays, using only schema-qualified functions and no operator, so that a runner that executes each statement in its own transaction and ignores errors either stops or runs the rest only with the pinned `search_path` (not atomically), and MUST end by restoring the saved value transaction-locally, so that no statement in it binds an operator, function, or relation outside `pg_catalog`, whatever other roles create in schemas on the caller's `search_path` (on PostgreSQL 15 and later a database owner can create in `public` and set the database's `search_path`), and statements that the migration runner executes later in the same transaction see the runner's `search_path`. Tools that inspect, verify, or read an installation MUST run every query in a transaction that sets `search_path = pg_catalog, pg_temp` transaction-locally (`SET LOCAL`) before its first query, MUST NOT change the session's `search_path` (a transaction-mode connection pooler would pass a session setting to other clients and run later statements without it), and MUST resolve user tables by schema-qualified name, never through the `search_path` (an unqualified table name given to the reference CLI means `public.<name>`).
- **Application role grants:** the application roles the operator configures MUST receive `USAGE` on `auditstream`, `SELECT` on `auditstream.changes`, and `EXECUTE` on `auditstream.log_event(text, jsonb, jsonb)` from setup. Read-only roles the operator configures MUST receive `USAGE` on `auditstream` and `SELECT` on `auditstream.changes` from setup, and MUST NOT keep `EXECUTE` on `log_event()`. Application roles MUST NOT receive `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, or `WITH GRANT OPTION` on `auditstream.changes` or any grant on child partitions or `changes_id_seq`; their writes to audited tables are still captured through the `SECURITY DEFINER` trigger.
- **Managed PostgreSQL self-grant rule (PostgreSQL 16+):** on managed PostgreSQL (such as Neon and Supabase), migrations run as a `CREATEROLE` non-superuser role. Starting in PostgreSQL 16 (`createrole_self_grant = ''`), creating a role grants only `ADMIN`, not `USAGE` or `SET`. Setup MUST run inside a single transaction, clear `createrole_self_grant` locally while creating the owner role, check `pg_has_role(current_user, <owner role>, 'SET')` on PostgreSQL 16+ (`'MEMBER'` on PostgreSQL 15), explicitly specify `WITH INHERIT FALSE, SET TRUE` (and `GRANTED BY`) when creating a temporary self-grant row on PostgreSQL 16+ (so PostgreSQL never defaults `INHERIT` to `TRUE` or clobbers group-granted memberships), record the temporary grant mode in a transaction-local GUC (`set_config(..., true)`), and revoke only that temporary grant before commit so failed or interrupted migrations never persist elevated role membership.
- **Role reuse rule:** setup MUST reuse existing roles (the owner role and application roles) and MUST NEVER drop and recreate them. Connection poolers retain sessions authenticated as the original role OID, causing subsequent queries to fail with `permission denied` if the role is dropped.

## Export cursor contract

Because concurrent transactions can allocate `id` values in a different order than they commit, **`id` order is NOT commit order**. An export cursor based on `id` skips rows when an earlier transaction commits after a later transaction.

Export readers MUST advance a transaction-ID cursor using the `xid8` snapshot window:

```text
SELECT ...
FROM auditstream.changes
WHERE xact_id >= $cursor
  AND xact_id < pg_catalog.pg_snapshot_xmin(pg_catalog.pg_current_snapshot())
ORDER BY xact_id ASC, id ASC
```

1. Compute `next_cursor := pg_catalog.pg_snapshot_xmin(pg_catalog.pg_current_snapshot())` once at the start of the export window.
2. Read all rows where `xact_id >= cursor AND xact_id < next_cursor`, ordered by `xact_id ASC, id ASC`.
3. Persist `next_cursor` only after the sink has flushed the batch (at-least-once delivery).

## Reference DDL

The reference DDL below establishes the roles (with the owner role name derived from the current database), schema, partitioned history table, monthly partitions (3-month horizon), `DEFAULT` partition, `BRIN` index, `resolve_actor()`, `log_event()`, and grants for a fresh installation; it omits the ownership transfer that upgrades from another owner role require and the reset of an existing installation (see **Generated definition**). It is verified on PostgreSQL 15 through 19 as both a `CREATEROLE` non-superuser and a superuser.

```sql
BEGIN;

DO $$
DECLARE
  db_name text := pg_catalog.current_database()::text;
  owner_name text;
  other_db text;
  grant_mode text := 'none';
  grantor_role text := '';
  grantor_oid oid;
  has_grantor_row boolean := false;
  prev_self_grant text;
BEGIN
  -- Default owner role name derived from this database (or a configured name).
  owner_name := 'auditstream_owner_'
    || pg_catalog.left(pg_catalog.regexp_replace(
         pg_catalog.translate(db_name COLLATE pg_catalog."C",
           'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz'),
         '[^abcdefghijklmnopqrstuvwxyz0123456789_]', '_', 'g'), 32)
    || '_'
    || pg_catalog.left(pg_catalog.encode(
         pg_catalog.sha256(pg_catalog.convert_to(db_name, 'UTF8')), 'hex'), 12);
  PERFORM pg_catalog.set_config('auditstream._owner_role', owner_name, true);

  SELECT COALESCE(d.datname::text, 'a shared object')
    INTO other_db
    FROM pg_catalog.pg_shdepend s
    JOIN pg_catalog.pg_roles r ON r.oid = s.refobjid
    LEFT JOIN pg_catalog.pg_database d ON d.oid = s.dbid
   WHERE s.refclassid = 'pg_catalog.pg_authid'::pg_catalog.regclass
     AND s.deptype = 'o'
     AND r.rolname = owner_name
     AND s.dbid <> (SELECT oid FROM pg_catalog.pg_database WHERE datname = db_name)
   LIMIT 1;
  IF other_db IS NOT NULL THEN
    RAISE EXCEPTION 'owner role % already owns objects in database %', owner_name, other_db
      USING ERRCODE = '42501';
  END IF;

  -- Adopt an existing owner role only when nobody else can act as it. Trusted migration roles:
  -- the owner of the database (or the roles the operator declared).
  IF EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = owner_name)
     AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n
                       JOIN pg_catalog.pg_roles r ON r.oid = n.nspowner
                      WHERE n.nspname = 'auditstream' AND r.rolname = owner_name) THEN
    IF EXISTS (SELECT 1 FROM pg_catalog.pg_roles r
                WHERE r.rolname = owner_name
                  AND (r.rolcanlogin OR r.rolsuper OR r.rolcreaterole OR r.rolcreatedb
                       OR r.rolreplication OR r.rolbypassrls))
       OR EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members m
                    JOIN pg_catalog.pg_roles r ON r.oid = m.roleid
                    JOIN pg_catalog.pg_roles u ON u.oid = m.member
                   WHERE r.rolname = owner_name
                     AND NOT u.rolsuper
                     AND u.rolname <> current_user
                     AND u.oid <> (SELECT datdba FROM pg_catalog.pg_database WHERE datname = db_name))
       OR EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members m
                    JOIN pg_catalog.pg_roles r ON r.oid = m.member
                   WHERE r.rolname = owner_name)
       OR EXISTS (SELECT 1 FROM pg_catalog.pg_shdepend s
                    JOIN pg_catalog.pg_roles r ON r.oid = s.refobjid
                   WHERE s.refclassid = 'pg_catalog.pg_authid'::pg_catalog.regclass
                     AND s.deptype = 'o'
                     AND r.rolname = owner_name
                     AND s.dbid = (SELECT oid FROM pg_catalog.pg_database WHERE datname = db_name)) THEN
      RAISE EXCEPTION 'owner role % already exists and other roles can act as it', owner_name
        USING ERRCODE = '42501';
    END IF;
  END IF;

  IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = owner_name) THEN
    IF pg_catalog.current_setting('server_version_num')::int >= 160000 THEN
      prev_self_grant := pg_catalog.current_setting('createrole_self_grant');
      PERFORM pg_catalog.set_config('createrole_self_grant', '', true);
      EXECUTE pg_catalog.format('CREATE ROLE %I NOLOGIN', owner_name);
      PERFORM pg_catalog.set_config('createrole_self_grant', prev_self_grant, true);
    ELSE
      EXECUTE pg_catalog.format('CREATE ROLE %I NOLOGIN', owner_name);
    END IF;
  END IF;

  IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = 'auditstream_app') THEN
    EXECUTE 'CREATE ROLE auditstream_app NOLOGIN';
  END IF;

  IF pg_catalog.current_setting('server_version_num')::int >= 160000 THEN
    IF NOT pg_catalog.pg_has_role(current_user, owner_name, 'SET') THEN
      SELECT m.member
        INTO grantor_oid
        FROM pg_catalog.pg_auth_members m
        JOIN pg_catalog.pg_roles r ON r.oid = m.roleid
        JOIN pg_catalog.pg_roles u ON u.rolname = current_user
       WHERE r.rolname = owner_name
         AND m.admin_option
         AND (m.member = u.oid OR pg_catalog.pg_has_role(u.oid, m.member, 'USAGE'))
       ORDER BY (m.member = u.oid) DESC, m.member
       LIMIT 1;
      IF grantor_oid IS NULL THEN
        IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = current_user AND rolsuper) THEN
          RAISE EXCEPTION 'owner role % exists, but % holds no ADMIN OPTION on it', owner_name, current_user
            USING ERRCODE = '42501',
                  HINT = pg_catalog.format('Run GRANT %I TO %I WITH ADMIN TRUE, INHERIT FALSE, SET FALSE as a superuser or ADMIN holder.', owner_name, current_user);
        END IF;
        EXECUTE pg_catalog.format(
          'GRANT %I TO %I WITH INHERIT FALSE, SET TRUE',
          owner_name,
          current_user
        );
        grant_mode := 'self_row';
      ELSE
        grantor_role := pg_catalog.pg_get_userbyid(grantor_oid)::text;
        SELECT EXISTS (
          SELECT 1
            FROM pg_catalog.pg_auth_members m
            JOIN pg_catalog.pg_roles r ON r.oid = m.roleid
            JOIN pg_catalog.pg_roles u ON u.oid = m.member
           WHERE r.rolname = owner_name
             AND u.rolname = current_user
             AND m.grantor = grantor_oid
        ) INTO has_grantor_row;
        IF NOT has_grantor_row THEN
          EXECUTE pg_catalog.format(
            'GRANT %I TO %I WITH INHERIT FALSE, SET TRUE GRANTED BY %I',
            owner_name,
            current_user,
            grantor_role
          );
          grant_mode := 'self_row';
        ELSE
          EXECUTE pg_catalog.format(
            'GRANT %I TO %I WITH SET TRUE GRANTED BY %I',
            owner_name,
            current_user,
            grantor_role
          );
          grant_mode := 'set';
        END IF;
      END IF;
    END IF;
  ELSIF NOT pg_catalog.pg_has_role(current_user, owner_name, 'MEMBER') THEN
    EXECUTE pg_catalog.format('GRANT %I TO %I', owner_name, current_user);
    grant_mode := 'self_row';
  END IF;

  PERFORM pg_catalog.set_config('auditstream._granted_self', grant_mode, true);
  PERFORM pg_catalog.set_config('auditstream._granted_self_grantor', grantor_role, true);
  PERFORM pg_catalog.set_config('auditstream._prev_role', current_user, true);
  EXECUTE pg_catalog.format('CREATE SCHEMA IF NOT EXISTS auditstream AUTHORIZATION %I', owner_name);
  EXECUTE pg_catalog.format('SET LOCAL ROLE %I', owner_name);
END
$$;

CREATE TABLE IF NOT EXISTS auditstream.changes (
  id bigint GENERATED ALWAYS AS IDENTITY,
  event_id uuid NOT NULL DEFAULT gen_random_uuid(),
  occurred_at timestamptz NOT NULL DEFAULT clock_timestamp(),
  xact_id xid8 NOT NULL DEFAULT pg_current_xact_id(),
  source text NOT NULL DEFAULT 'db',
  schema_name text,
  table_name text,
  table_oid oid,
  op text NOT NULL,
  record_id jsonb,
  before jsonb,
  after jsonb,
  changed text[],
  actor jsonb,
  context jsonb,
  actor_source text,
  db_user text NOT NULL DEFAULT session_user,
  schema_version smallint NOT NULL DEFAULT 1,
  PRIMARY KEY (id, occurred_at),
  CONSTRAINT changes_source_check CHECK (source IN ('db', 'app')),
  CONSTRAINT changes_actor_source_check CHECK (
    actor_source IS NULL OR actor_source IN ('set_config', 'comment', 'jwt', 'invalid')
  ),
  CONSTRAINT changes_schema_version_check CHECK (schema_version >= 1)
) PARTITION BY RANGE (occurred_at);

CREATE TABLE IF NOT EXISTS auditstream.changes_2026_11
  PARTITION OF auditstream.changes
  FOR VALUES FROM ('2026-11-01 00:00:00+00') TO ('2026-12-01 00:00:00+00');

CREATE TABLE IF NOT EXISTS auditstream.changes_2026_12
  PARTITION OF auditstream.changes
  FOR VALUES FROM ('2026-12-01 00:00:00+00') TO ('2027-01-01 00:00:00+00');

CREATE TABLE IF NOT EXISTS auditstream.changes_2027_01
  PARTITION OF auditstream.changes
  FOR VALUES FROM ('2027-01-01 00:00:00+00') TO ('2027-02-01 00:00:00+00');

CREATE TABLE IF NOT EXISTS auditstream.changes_2027_02
  PARTITION OF auditstream.changes
  FOR VALUES FROM ('2027-02-01 00:00:00+00') TO ('2027-03-01 00:00:00+00');

CREATE TABLE IF NOT EXISTS auditstream.changes_default
  PARTITION OF auditstream.changes DEFAULT;

CREATE INDEX IF NOT EXISTS changes_occurred_at_brin_idx
  ON auditstream.changes USING brin (occurred_at);

CREATE OR REPLACE FUNCTION auditstream.resolve_actor(
  OUT actor jsonb,
  OUT context jsonb,
  OUT actor_source text
)
LANGUAGE plpgsql
STABLE
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $fn$
DECLARE
  raw_setting text;
  q_tail text;
  q_len integer;
  prefix text;
  slash_rev integer;
  open_pos integer;
  comment_body text;
  body_len integer;
  allow_escapes boolean;
  pos integer;
  eq_pos integer;
  pair_key text;
  key_check text;
  val_start integer;
  val_end integer;
  scan_pos integer;
  quote_rel integer;
  q_idx integer;
  bs_prefix text;
  found_count integer;
  pair_ok boolean;
  has_tag boolean := false;
  raw_b64 text;
  b64_len integer;
  decoded_bytes bytea;
  payload jsonb;
  v_source text;
  obo jsonb;
  ctx jsonb;
  claims jsonb;
BEGIN
  raw_setting := NULLIF(pg_catalog.current_setting('auditstream.actor', true), '');
  IF raw_setting IS NOT NULL THEN
    IF pg_catalog.octet_length(raw_setting) > 512 THEN
      actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
    END IF;
    BEGIN
      payload := raw_setting::jsonb;
    EXCEPTION WHEN others THEN
      actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
    END;
    v_source := 'set_config';
  ELSE
    q_tail := pg_catalog.rtrim(
      pg_catalog.right(pg_catalog.current_query(), 4096),
      E' \t\n\r\f\x0b;'
    );
    q_len := pg_catalog.length(q_tail);
    IF q_len >= 4
       AND pg_catalog.right(q_tail, 2) = '*/'
       AND pg_catalog.strpos(q_tail, 'auditstream=''') > 0 THEN
      prefix := pg_catalog.left(q_tail, q_len - 2);
      slash_rev := pg_catalog.strpos(pg_catalog.reverse(prefix), '/');
      IF slash_rev > 0 THEN
        open_pos := q_len - 1 - slash_rev;
        IF pg_catalog.substr(prefix, open_pos, 2) = '/*'
           AND (
             (open_pos > 1 AND pg_catalog.substr(prefix, open_pos - 1, 1) <> '*')
             OR (
               open_pos = 1
               AND (
                 pg_catalog.length(pg_catalog.current_query()) <= 4096
                 OR pg_catalog.left(pg_catalog.right(pg_catalog.current_query(), 4097), 1) <> '*'
               )
             )
           ) THEN
          comment_body := pg_catalog.substr(prefix, open_pos + 2);
          body_len := pg_catalog.length(comment_body);
          IF body_len >= 14
             AND pg_catalog.left(comment_body, 13) = 'auditstream='''
             AND pg_catalog.right(comment_body, 1) = '''' THEN
            IF pg_catalog.strpos(pg_catalog.substr(comment_body, 14, body_len - 14), '''') = 0 THEN
              raw_b64 := pg_catalog.substr(comment_body, 14, body_len - 14);
              has_tag := true;
            END IF;
          END IF;
          IF NOT has_tag AND pg_catalog.strpos(comment_body, 'auditstream=''') > 0 THEN
            FOR pass_idx IN 0..1 LOOP
              allow_escapes := (pass_idx = 1);
              IF allow_escapes AND pg_catalog.strpos(comment_body, E'\\''') = 0 THEN
                EXIT;
              END IF;
              pos := 1;
              found_count := 0;
              pair_ok := true;
              raw_b64 := NULL;
              WHILE pos <= body_len LOOP
                eq_pos := pg_catalog.strpos(pg_catalog.substr(comment_body, pos), '=''');
                IF eq_pos <= 1 THEN
                  pair_ok := false;
                  EXIT;
                END IF;
                pair_key := pg_catalog.substr(comment_body, pos, eq_pos - 1);
                key_check := CASE
                  WHEN allow_escapes THEN pg_catalog.replace(pair_key, E'\\''', '')
                  ELSE pair_key
                END;
                IF pg_catalog.ltrim(
                     key_check,
                     'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-.*~()!%'
                   ) <> '' THEN
                  pair_ok := false;
                  EXIT;
                END IF;
                val_start := pos + eq_pos + 1;
                val_end := 0;
                IF allow_escapes AND pair_key <> 'auditstream' THEN
                  scan_pos := val_start;
                  WHILE scan_pos <= body_len LOOP
                    quote_rel := pg_catalog.strpos(pg_catalog.substr(comment_body, scan_pos), '''');
                    IF quote_rel = 0 THEN
                      EXIT;
                    END IF;
                    q_idx := scan_pos + quote_rel - 1;
                    IF quote_rel = 1 OR pg_catalog.substr(comment_body, q_idx - 1, 1) <> E'\\' THEN
                      val_end := q_idx;
                      EXIT;
                    END IF;
                    bs_prefix := pg_catalog.substr(comment_body, scan_pos, quote_rel - 1);
                    IF (pg_catalog.length(bs_prefix) - pg_catalog.length(pg_catalog.rtrim(bs_prefix, E'\\'))) % 2 = 0 THEN
                      val_end := q_idx;
                      EXIT;
                    END IF;
                    scan_pos := q_idx + 1;
                  END LOOP;
                ELSE
                  quote_rel := pg_catalog.strpos(pg_catalog.substr(comment_body, val_start), '''');
                  IF quote_rel > 0 THEN
                    val_end := val_start + quote_rel - 1;
                  END IF;
                END IF;
                IF val_end = 0 THEN
                  pair_ok := false;
                  EXIT;
                END IF;
                IF pair_key = 'auditstream' THEN
                  found_count := found_count + 1;
                  IF found_count = 1 THEN
                    raw_b64 := pg_catalog.substr(comment_body, val_start, val_end - val_start);
                  END IF;
                END IF;
                pos := val_end + 1;
                IF pos <= body_len THEN
                  IF pg_catalog.substr(comment_body, pos, 1) <> ',' OR pos = body_len THEN
                    pair_ok := false;
                    EXIT;
                  END IF;
                  pos := pos + 1;
                END IF;
              END LOOP;
              IF pair_ok THEN
                IF found_count > 1 THEN
                  actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
                END IF;
                IF found_count = 1 THEN
                  has_tag := true;
                  EXIT;
                END IF;
              END IF;
            END LOOP;
          END IF;
        END IF;
      END IF;
    END IF;
    IF has_tag THEN
      b64_len := pg_catalog.length(raw_b64);
      IF b64_len < 1
         OR b64_len > 683
         OR b64_len % 4 = 1
         OR pg_catalog.ltrim(
              raw_b64,
              'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-'
            ) <> '' THEN
        actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
      END IF;
      BEGIN
        decoded_bytes := pg_catalog.decode(
          pg_catalog.translate(raw_b64, '-_', '+/')
            || pg_catalog.repeat('=', (4 - b64_len % 4) % 4),
          'base64'
        );
        IF pg_catalog.octet_length(decoded_bytes) > 512 THEN
          actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
        END IF;
        payload := pg_catalog.convert_from(decoded_bytes, 'UTF8')::jsonb;
      EXCEPTION WHEN others THEN
        actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
      END;
      v_source := 'comment';
    END IF;
  END IF;

  IF v_source IS NOT NULL THEN
    IF pg_catalog.jsonb_typeof(payload) IS DISTINCT FROM 'object'
       OR pg_catalog.jsonb_typeof(payload->'type') IS DISTINCT FROM 'string'
       OR payload->>'type' NOT IN ('user', 'api_key', 'ai_agent', 'service', 'system')
       OR pg_catalog.jsonb_typeof(payload->'id') IS DISTINCT FROM 'string'
       OR pg_catalog.length(payload->>'id') = 0 THEN
      actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
    END IF;
    IF pg_catalog.jsonb_exists(payload, 'tenant')
       AND (
         pg_catalog.jsonb_typeof(payload->'tenant') IS DISTINCT FROM 'string'
         OR pg_catalog.length(payload->>'tenant') = 0
       ) THEN
      actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
    END IF;
    IF pg_catalog.jsonb_exists(payload, 'onBehalfOf') THEN
      obo := payload->'onBehalfOf';
      IF pg_catalog.jsonb_typeof(obo) IS DISTINCT FROM 'object'
         OR pg_catalog.jsonb_typeof(obo->'type') IS DISTINCT FROM 'string'
         OR obo->>'type' NOT IN ('user', 'api_key', 'ai_agent', 'service', 'system')
         OR pg_catalog.jsonb_typeof(obo->'id') IS DISTINCT FROM 'string'
         OR pg_catalog.length(obo->>'id') = 0
         OR pg_catalog.jsonb_exists(obo, 'onBehalfOf')
         OR (
           pg_catalog.jsonb_exists(obo, 'tenant')
           AND (
             pg_catalog.jsonb_typeof(obo->'tenant') IS DISTINCT FROM 'string'
             OR pg_catalog.length(obo->>'tenant') = 0
           )
         ) THEN
        actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
      END IF;
    END IF;
    IF pg_catalog.jsonb_exists(payload, 'context') THEN
      ctx := payload->'context';
      IF pg_catalog.jsonb_typeof(ctx) IS DISTINCT FROM 'object'
         OR (
           pg_catalog.jsonb_exists(ctx, 'requestId')
           AND (pg_catalog.jsonb_typeof(ctx->'requestId') IS DISTINCT FROM 'string' OR pg_catalog.length(ctx->>'requestId') = 0)
         )
         OR (
           pg_catalog.jsonb_exists(ctx, 'source')
           AND (pg_catalog.jsonb_typeof(ctx->'source') IS DISTINCT FROM 'string' OR pg_catalog.length(ctx->>'source') = 0)
         )
         OR (
           pg_catalog.jsonb_exists(ctx, 'ip')
           AND (pg_catalog.jsonb_typeof(ctx->'ip') IS DISTINCT FROM 'string' OR pg_catalog.length(ctx->>'ip') = 0)
         )
         OR (
           pg_catalog.jsonb_exists(ctx, 'userAgent')
           AND (pg_catalog.jsonb_typeof(ctx->'userAgent') IS DISTINCT FROM 'string' OR pg_catalog.length(ctx->>'userAgent') = 0)
         ) THEN
        actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
      END IF;
      context := ctx;
      actor := payload - 'context';
    ELSE
      actor := payload;
    END IF;
    actor_source := v_source;
    RETURN;
  END IF;

  raw_setting := NULLIF(pg_catalog.current_setting('request.jwt.claims', true), '');
  IF raw_setting IS NOT NULL THEN
    BEGIN
      claims := raw_setting::jsonb;
    EXCEPTION WHEN others THEN
      actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
    END;
    IF pg_catalog.jsonb_typeof(claims) IS DISTINCT FROM 'object' THEN
      actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
    END IF;
    IF pg_catalog.jsonb_exists(claims, 'sub')
       AND pg_catalog.jsonb_typeof(claims->'sub') IS DISTINCT FROM 'null' THEN
      IF pg_catalog.jsonb_typeof(claims->'sub') IS DISTINCT FROM 'string'
         OR pg_catalog.length(claims->>'sub') = 0
         OR 21 + pg_catalog.octet_length((claims->'sub')::text) > 512 THEN
        actor := NULL; context := NULL; actor_source := 'invalid'; RETURN;
      END IF;
      actor := pg_catalog.jsonb_build_object('type', 'user', 'id', claims->>'sub');
      context := NULL;
      actor_source := 'jwt';
      RETURN;
    END IF;
  END IF;

  actor := NULL;
  context := NULL;
  actor_source := NULL;
END
$fn$;

CREATE OR REPLACE FUNCTION auditstream.log_event(
  action text,
  target jsonb DEFAULT NULL,
  data jsonb DEFAULT NULL
)
RETURNS uuid
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $fn$
DECLARE
  resolved record;
  v_event_id uuid;
BEGIN
  IF action IS NULL
     OR pg_catalog.char_length(action) < 1
     OR pg_catalog.char_length(action) > 64
     OR pg_catalog.regexp_like(action COLLATE pg_catalog."C", E'[\\x01-\\x1f\\x7f\\u0080-\\u009f]')
     OR pg_catalog.btrim(
          action,
          E' \t\n\r\f\x0b\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000'
        ) COLLATE pg_catalog."C" <> action COLLATE pg_catalog."C"
     OR pg_catalog.translate(
          action,
          'abcdefghijklmnopqrstuvwxyz',
          'ABCDEFGHIJKLMNOPQRSTUVWXYZ'
        ) COLLATE pg_catalog."C" IN ('INSERT', 'UPDATE', 'DELETE', 'TRUNCATE') THEN
    RAISE EXCEPTION 'auditstream.log_event: invalid action %', action
      USING ERRCODE = '22023';
  END IF;

  IF target IS NOT NULL
     AND pg_catalog.jsonb_typeof(target) IS DISTINCT FROM 'object' THEN
    RAISE EXCEPTION 'auditstream.log_event: target must be a JSON object or NULL'
      USING ERRCODE = '22023';
  END IF;

  IF data IS NOT NULL
     AND pg_catalog.jsonb_typeof(data) IS DISTINCT FROM 'object' THEN
    RAISE EXCEPTION 'auditstream.log_event: data must be a JSON object or NULL'
      USING ERRCODE = '22023';
  END IF;

  SELECT r.actor, r.context, r.actor_source
    INTO resolved
    FROM auditstream.resolve_actor() AS r;

  INSERT INTO auditstream.changes (
    source,
    op,
    record_id,
    after,
    actor,
    context,
    actor_source,
    db_user,
    schema_version
  )
  VALUES (
    'app',
    action,
    target,
    data,
    resolved.actor,
    resolved.context,
    resolved.actor_source,
    session_user,
    1
  )
  RETURNING event_id INTO v_event_id;

  RETURN v_event_id;
END
$fn$;

REVOKE ALL ON SCHEMA auditstream FROM PUBLIC CASCADE;
REVOKE ALL ON auditstream.changes FROM PUBLIC CASCADE;
REVOKE ALL ON auditstream.changes_2026_11 FROM PUBLIC CASCADE;
REVOKE ALL ON auditstream.changes_2026_12 FROM PUBLIC CASCADE;
REVOKE ALL ON auditstream.changes_2027_01 FROM PUBLIC CASCADE;
REVOKE ALL ON auditstream.changes_2027_02 FROM PUBLIC CASCADE;
REVOKE ALL ON auditstream.changes_default FROM PUBLIC CASCADE;
REVOKE ALL ON SEQUENCE auditstream.changes_id_seq FROM PUBLIC CASCADE;
REVOKE ALL ON FUNCTION auditstream.resolve_actor() FROM PUBLIC CASCADE;
REVOKE ALL ON FUNCTION auditstream.log_event(text, jsonb, jsonb) FROM PUBLIC CASCADE;

GRANT USAGE ON SCHEMA auditstream TO auditstream_app;
GRANT SELECT ON auditstream.changes TO auditstream_app;
GRANT EXECUTE ON FUNCTION auditstream.log_event(text, jsonb, jsonb) TO auditstream_app;

DO $$
DECLARE
  prev_role text := pg_catalog.current_setting('auditstream._prev_role', true);
  grant_mode text := pg_catalog.current_setting('auditstream._granted_self', true);
  grantor_role text := pg_catalog.current_setting('auditstream._granted_self_grantor', true);
  owner_name text := pg_catalog.current_setting('auditstream._owner_role');
  granted_by text := '';
BEGIN
  SET LOCAL ROLE NONE;
  IF prev_role IS NOT NULL AND prev_role <> '' AND prev_role <> current_user THEN
    EXECUTE pg_catalog.format('SET LOCAL ROLE %I', prev_role);
  END IF;
  PERFORM pg_catalog.set_config('auditstream._prev_role', '', true);

  -- Serialize with concurrent setups in other databases that use the same owner role (COMMENT ON
  -- ROLE locks the role until commit), then check again for objects in another database.
  EXECUTE pg_catalog.format('COMMENT ON ROLE %I IS %L', owner_name,
    pg_catalog.shobj_description(
      (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = owner_name), 'pg_authid'));
  IF EXISTS (SELECT 1 FROM pg_catalog.pg_shdepend s
               JOIN pg_catalog.pg_roles r ON r.oid = s.refobjid
              WHERE s.refclassid = 'pg_catalog.pg_authid'::pg_catalog.regclass
                AND s.deptype = 'o'
                AND r.rolname = owner_name
                AND s.dbid <> (SELECT oid FROM pg_catalog.pg_database
                                WHERE datname = pg_catalog.current_database())) THEN
    RAISE EXCEPTION 'owner role % already owns objects in another database', owner_name
      USING ERRCODE = '42501';
  END IF;

  IF grantor_role IS NOT NULL AND grantor_role <> '' THEN
    granted_by := pg_catalog.format(' GRANTED BY %I', grantor_role);
  END IF;
  IF grant_mode = 'self_row' THEN
    EXECUTE pg_catalog.format('REVOKE %I FROM %I', owner_name, current_user) || granted_by;
  ELSIF grant_mode = 'set' THEN
    EXECUTE pg_catalog.format('REVOKE SET OPTION FOR %I FROM %I', owner_name, current_user) || granted_by;
  END IF;
  IF grant_mode IS NOT NULL AND grant_mode <> '' THEN
    PERFORM pg_catalog.set_config('auditstream._granted_self', '', true);
  END IF;
  IF grantor_role IS NOT NULL AND grantor_role <> '' THEN
    PERFORM pg_catalog.set_config('auditstream._granted_self_grantor', '', true);
  END IF;
END
$$;

COMMIT;
```
