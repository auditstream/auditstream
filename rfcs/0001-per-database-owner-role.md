# RFC 0001: One owner role per database

- **Status:** Accepted on 2026-11-29 under the [embargoed security fix process](../docs/handbook/security-and-community.md#embargoed-security-fixes). Comments are welcome on [#203](https://github.com/auditstream/auditstream/issues/203); a change becomes a follow-up.
- **Spec version:** `0.2.0` (breaking)
- **Issue:** [#203](https://github.com/auditstream/auditstream/issues/203)
- **Affects:** `spec/history-table.md`, the engine's generated SQL, `auditstream init`, `auditstream verify`, and the configuration (`capture.owner_role`, `capture.migrator_roles`, `capture.reader_roles`). Adapters are unaffected.

## Problem

Specification `0.1.x` requires "a `NOLOGIN` role named `auditstream_owner`" to own the audit schema, the history table, its partitions, and the helper functions. PostgreSQL role names are shared by every database on a server, so every database with Auditstream installed shares that one role.

- **Second installs fail on PostgreSQL 16+.** A `CREATEROLE` migration role that creates `auditstream_owner` receives `ADMIN OPTION` on it. The migration role of a second database does not, so its install stops with `permission denied to grant role "auditstream_owner"` until a superuser grants it `ADMIN OPTION`. Managed services (Neon, Supabase, RDS) give customers no superuser.
- **One migration role reaches every database's history.** Every role holding `ADMIN OPTION` on `auditstream_owner` can connect to any other database on the server (`CONNECT` is granted to `PUBLIC` by default), grant itself `SET` on the role, and rewrite that database's history. `auditstream verify` accepts `ADMIN`-only members with `CREATEROLE`, so it reports no findings.
- **PostgreSQL 15** lets any `CREATEROLE` role grant itself any non-superuser role, so the same rewrite needs no `ADMIN OPTION` there.

## Proposal

### One owner role per database

The owner role MUST NOT own objects in any other database on the same server. Setup MUST stop, before changing anything, when the owner role it would use already owns objects in another database (`pg_shdepend` rows with another `dbid`).

### Default name

Implementations MAY let operators configure the owner role (the engine adds `capture.owner_role`). Without one, setup derives the name from `current_database()` **when the migration runs**, not when the migration file is generated, so one migration file applied to several databases gives each its own role:

```text
auditstream_owner_ + slug + _ + hash
slug = first 32 characters of the database name, ASCII letters lowercased,
       every character other than a-z, 0-9 and _ replaced by _
hash = first 12 lowercase hex digits of SHA-256(UTF-8 database name)
```

| Database | Owner role |
| --- | --- |
| `postgres` | `auditstream_owner_postgres_a942b37ccfaf` |
| `gx_a` | `auditstream_owner_gx_a_17dd11be5f14` |

- **63-byte limit:** 18 + 32 + 1 + 12 = 63 bytes, PostgreSQL's identifier limit, for any database name.
- **No quoting:** the name uses only `[a-z0-9_]`, so it never needs quoting or case folding, whatever characters the database name contains.
- **Distinct names:** the hash covers the full database name, so names that share a slug (`GX_A` and `gx_a`, or two long names with the same first 32 characters) still differ.
- **Stable:** the name depends only on the database name, so it survives `pg_dump`/`pg_restore` and logical copies into a database with the same name. Database OIDs do not.
- **Portable:** `sha256()` is in core PostgreSQL since version 11 and works on FIPS-mode servers, where `md5()` fails.

### Existing roles, collisions, and squatting

The name is predictable, so another `CREATEROLE` role on the same server can create it first. Setup fails closed:

- When the role owns objects in another database (a real collision or a reused explicit name), setup stops and tells the operator to configure another `capture.owner_role`.
- On PostgreSQL 16+, when the role exists and the migration role is neither a superuser nor an `ADMIN OPTION` holder (directly or through an inherited role), setup stops with an error naming the role and the `GRANT <owner> TO <migrator> WITH ADMIN TRUE, INHERIT FALSE, SET FALSE` a superuser or existing `ADMIN` holder can run. After that grant, `auditstream verify` reports the role that created it until it is removed or trusted.
- Before it adopts an existing owner role that does not own the audit schema yet, setup stops when that role has `LOGIN` or another attribute, is a member of another role, owns objects in the database outside the audit schema, or has a non-superuser member other than the migration role and the trusted migration roles. A role left over from a dropped database with the same name is reused only when it passes these checks.
- After creating its objects, setup locks the owner role and repeats the checks before it commits, so concurrent setups in two databases cannot share one owner role, and a role created by another session in the meantime is checked too. On PostgreSQL 15 that lock needs a superuser or a `CREATEROLE` migration role.

### Upgrade from another owner role

When the audit schema is owned by a role other than the owner role and the migration role (in practice v0.1's `auditstream_owner`), setup moves ownership inside the migration transaction:

1. Borrow the previous owner's privileges with a temporary `INHERIT` grant (PostgreSQL 16+, through the caller's `ADMIN OPTION`) or membership (PostgreSQL 15). Without `ADMIN OPTION` on PostgreSQL 16+, stop with an error naming the `GRANT` a superuser can run.
2. Lock every audited table (`SHARE ROW EXCLUSIVE`, in name order) before touching the history table, keeping the `audited table -> changes` lock order that prevents deadlocks with in-flight writers.
3. Move only the objects the specification defines, matched by name and kind. Stop with an error that names any other object in the audit schema, any trigger or rule on the history tables, and any large object the previous role owns in the database.
4. Revoke the privileges held by roles that other members of the previous role can act as, and remove the previous role's default privileges in the schema.
5. Revoke the temporary grant. Rows and the grants to configured roles stay.

The previous role is never dropped, renamed, or changed, because other databases on the server may still use it. A second run finds the schema already owned by the owner role and does nothing.

### Privileges and generated definition

Anything planted through the shared role must not survive the upgrade, and later drift must not accumulate. Every setup resets the history tables and privileges to the generated definition:

- **Reset:** column defaults, `NOT NULL`, the `id` identity and its sequence, storage, `UNLOGGED`, `REPLICA IDENTITY`, `FORCE ROW LEVEL SECURITY`, the `CHECK` constraints, and all privileges on the audit schema, `changes` and `log_event()`.
- **Kept:** Row-Level Security policies on `changes`, which operators create. `verify` lists each one for review.
- **Stops, naming the difference:** extra columns, constraints, triggers, rules, policies on partitions, publication membership, or a changed column type.

| Role | Privileges |
| --- | --- |
| `capture.app_roles` | `USAGE` on the audit schema, `SELECT` on `changes`, `EXECUTE` on `log_event()` |
| `capture.reader_roles` (new) | `USAGE` on the audit schema, `SELECT` on `changes` |
| `auditstream_exporter`, `auditstream_verify` | The read-only grants the operator gave them |
| Any other role | None: revoked by every setup |

### Verification

`auditstream verify` MUST report every non-superuser role holding `SET` or `INHERIT` on the owner role (on PostgreSQL 15, any membership) and every non-superuser role holding `ADMIN` on it that the operator has not declared a trusted migration role (the engine adds `capture.migrator_roles`). When none is declared, the engine trusts the owner of the database, which on managed services is the migration role that created the owner role.

On PostgreSQL 16+ it also reports roles that reach the owner role through memberships in its members: a chain of `ADMIN OPTION` only that ends at a `CREATEROLE` role is a warning, any other chain an error. It reports objects in the audit schema that the specification does not define, default privileges, owner roles shared with another database, and every other difference from the generated definition.

### PostgreSQL 15

On PostgreSQL 15, a `CREATEROLE` role can grant itself membership in any non-superuser role, including another database's owner role and migration role. Every `CREATEROLE` role on a PostgreSQL 15 server is therefore trusted with the history of every database on it. The specification states this as an informative boundary; per-database owner roles cannot change it.

## Alternatives considered

- **Keep one role and refuse multi-database installs.** Stops new shared installs, but existing ones keep the shared role and the cross-database rewrite. Kept only as the `pg_shdepend` check.
- **Derive the name from the database OID.** Unique, but changes on dump and restore. Rejected.
- **Store a random role name inside the database.** Unpredictable, so nobody can claim it first, but every migration and `verify` run must first read state that the schema owner can edit. Rejected for now; fail-closed setup handles squatting.
- **Use the raw database name.** Can exceed 63 bytes with a prefix and needs quoting and case handling. Rejected.
- **Derive the name when `auditstream init` runs.** A migration file applied to development, staging, and production databases on one server would give them all the same role. Rejected.
- **Drop the owner role and own history with the migration role.** Puts history under a `LOGIN` role. Rejected.

## Migration path

- **Engine `0.2.0`:** rerun `auditstream init`. The definition digest changes, so it writes a new migration that moves the installation to the database's owner role. Run it as the role that installed v0.1 (it holds `ADMIN OPTION` on `auditstream_owner`) or as a superuser. The transfer takes `ACCESS EXCLUSIVE` locks on the history tables until it commits; rerun it after a lock timeout.
- **The v0.1 role:** after every database is upgraded, `auditstream_owner` owns nothing; revoke its remaining memberships or drop it. Auditstream never drops it.
- **Keeping the v0.1 name:** `capture.owner_role = "auditstream_owner"` keeps it on a server with one Auditstream database. Setup refuses it as soon as it owns objects in a second database.
- **Grants:** list every role that reads the history in `capture.app_roles` or `capture.reader_roles` before upgrading. The upgrade revokes all other grants.
- **Migration roles:** installs whose migration role does not own the database must set `capture.migrator_roles`.
- **Operator SQL:** scripts and Row-Level Security policies that name `auditstream_owner` must use the database's owner role, found with `SELECT pg_get_userbyid(nspowner) FROM pg_namespace WHERE nspname = 'auditstream'`.
- **Adapters and fixtures:** no change. Adapters never reference the owner role, and no conformance fixture covers it.

## Why this is breaking

An installation that conforms to `0.1.x` (objects owned by `auditstream_owner`) does not conform to `0.2.0`, an engine that implements `0.2.0` reports it until it is upgraded, and operator SQL that names `auditstream_owner` stops working after the upgrade. Under [spec/README.md](../spec/README.md#versioning), that is a breaking change, so the next specification release is `0.2.0`.

## Comment period

This change fixes a vulnerability, so the RFC was written privately and is published with the change instead of before it.

## Resolved questions

- **Default trust in `verify`:** the database owner, unless `capture.migrator_roles` is set.
- **Roles that can act as a trusted migration role:** reported, as a warning or an error as described above.
- **Name format:** the slug length (32) and the hash length (12 hex digits) are part of the contract from `0.2.0`.
