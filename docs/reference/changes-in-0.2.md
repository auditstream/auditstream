# Changes in 0.2.0

What changes for someone who used 0.1.0. The full list of commits is in the [changelog](../../CHANGELOG.md).

**Installing over 0.1.0 is not supported.** 0.1.0 was a preview. [Reinstall](cli/init.md#validation-and-re-run-behavior) instead.

## Breaking changes

| Area | 0.1.0 | 0.2.0 |
| --- | --- | --- |
| Owner role | One role, `auditstream_owner`, for every database on the server | One owner role per database, derived from its name or set in [`capture.owner_role`](config.md#owner-role-and-trusted-migration-roles) |
| Privileges | `init` granted nothing to application roles, and manual grants stayed | `init` grants `capture.app_roles` and `capture.reader_roles`; every migration revokes the privileges of roles that are not listed, so list them first |
| Partitioned tables | An `UPDATE` that moved a row to another partition was not recorded | One `UPDATE` event, with five more triggers on every audited partitioned table ([ADR-0011](../decisions/0011-capture-partition-row-movement-as-one-update-event.md), including the cost) |
| `log_event()` | Accepted surrounding whitespace and control characters | Rejects them (`22023`) |
| `verify` | Any finding exits `1` | Warnings exit `0` unless `--fail-on warning`; new checks (privileges, ownership, changed history tables, Row-Level Security, exclusions) are errors |
| `export` | Returned no events when Row-Level Security hid them | Exits `3`; use a role that reads every row, or `--allow-rls-filtered` |
| `history` | Printed the columns that redaction rules cover | Applies the rules; `--unredacted` prints the values |
| `init --exclude` | Accepted primary key columns | Exits `2` |
| `init --schema` | Accepted names that need quoting | ASCII letters, digits and underscores only |
| Output and cursor files | An export could write through a symbolic link | Exits `4` |

## Security and integrity fixes

Upgrade from 0.1.0 because of these. Pull requests carry the details.

- A session setting or a table's own objects could change what the migration and the CLI do ([#236](https://github.com/auditstream/auditstream/pull/236)).
- One owner role served every database on a server, so the administrator of one database could reach the history of another ([#237](https://github.com/auditstream/auditstream/pull/237)).
- `UPDATE`s that move a row between partitions were not recorded ([#238](https://github.com/auditstream/auditstream/pull/238), [#239](https://github.com/auditstream/auditstream/pull/239)).
- Tables with a column named `r` recorded that value instead of the row, and no key ([#240](https://github.com/auditstream/auditstream/pull/240)).
- Export could skip events for good when transaction IDs gained a digit ([#185](https://github.com/auditstream/auditstream/pull/185)), or after a failover or restore ([#174](https://github.com/auditstream/auditstream/pull/174)).
- Text that looks like a comment inside a statement could set or hide the actor ([#179](https://github.com/auditstream/auditstream/pull/179)).
- Forged events through `capture()` attached to other tables, and default privileges that allowed writing to the history ([#159](https://github.com/auditstream/auditstream/pull/159)).
- Quoting of identifiers and literals in generated SQL ([#180](https://github.com/auditstream/auditstream/pull/180)).
- Control sequences from captured data reached the terminal ([#149](https://github.com/auditstream/auditstream/pull/149)); exported records could span lines ([#184](https://github.com/auditstream/auditstream/pull/184)).

## Known limits

- A publication that names the history (`FOR TABLE` or `FOR TABLES IN SCHEMA`) stops every migration until it is dropped.
- `verify` of 0.2.0 requires two future monthly partitions, not three ([#208](https://github.com/auditstream/auditstream/issues/208)), and does not report a missing partition of the current month until a write lands in the default partition ([#216](https://github.com/auditstream/auditstream/issues/216)). Fixed in 0.2.1.
- JSON Lines output of 0.2.0 keeps U+0085, U+2028 and U+2029 inside strings, which some readers treat as line breaks ([#229](https://github.com/auditstream/auditstream/issues/229)). 0.2.1 escapes them.
- `history --record-id` of 0.2.0 scans a month's partition instead of using the lookup index ([#206](https://github.com/auditstream/auditstream/issues/206)). 0.2.1 uses it for a whole key.

## After 0.2.0

| Release | What can start to fail | What to do |
| --- | --- | --- |
| 0.2.1 | `verify` needs the partition of the current month and three future months, instead of two | Run `auditstream verify --fix` on a schedule |
| 0.2.2 | `verify` reports an application role that is a superuser, has `CREATEROLE`, owns an audited table or belongs to the owner role | Connect the application as a role that is none of these, and list it in `capture.app_roles` |

The generated SQL is the same in 0.2.0, 0.2.1 and 0.2.2, so upgrading the CLI needs no migration.
