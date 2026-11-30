# `auditstream verify`

> **Public contract:** Flags, finding kinds, JSON output shape, and exit codes are part of the engine public contract governed by [Releases: Version policy](../../handbook/releases.md#version-policy).

`auditstream verify` checks live PostgreSQL capture objects against `capture.tables` in `auditstream.toml` and exits non-zero when findings meet or exceed the `--fail-on` severity threshold (default: `error`).
All catalog checks run inside a `READ ONLY` transaction.
Use `verify` as a CI gate and scheduled health check.

## Synopsis

```sh
auditstream [GLOBAL OPTIONS] verify [--format text|json] [--fix] [--fail-on error|warning] [--app-role ROLE]...
```

## Options

| Flag | Values | Default | Description |
| --- | --- | --- | --- |
| `--format` | `text`, `json` | `text` | Output format written to stdout |
| `--fix` | — | off | Create missing monthly partitions 4 months ahead before verifying, one more than the check needs, so that it still passes after the month ends. Months that cannot be created because `changes_default` holds their rows are named on stderr and in `blocked_partitions`. When `changes_default` holds rows, prints the SQL that moves them into monthly partitions (also in `repair_sql`) |
| `--fail-on` | `error`, `warning` | `error` | Minimum finding severity that causes exit code `1` (`warning` fails on advisory warnings too) |
| `--app-role` | PostgreSQL role name | `capture.app_roles` | Repeatable application role to check: it must not be able to change the history or stop its capture, nor bypass RLS when RLS is enabled on `<schema>.changes`. Roles in `capture.app_roles` that the flag leaves out are not checked and keep their privileges |

`verify` expects the database's owner role: `capture.owner_role`, or by default the role derived from the database name (see [Several databases on one server](../../explanation/security-model.md#several-databases-on-one-server)).
It trusts superusers and `capture.migrator_roles` (by default, the database owner) to hold `ADMIN` on the owner role, and reports every other holder.
Set `capture.migrator_roles` when migrations run as a role that does not own the database.
On PostgreSQL 16+, it also reports roles that reach the owner role through memberships in its members, such as `ADMIN OPTION` on a trusted migration role.
A chain of `ADMIN OPTION` only that ends at a `CREATEROLE` role is a `warning`; any other chain is an `error`.
On PostgreSQL 15, it reports every member of the owner role, and `capture.migrator_roles` has no effect.

When `capture.tables` is absent or empty, `verify` checks installed triggers, configured `capture.exclude` entries, and audit schema/history security, and prints a notice on stderr.
The connecting PostgreSQL role needs read access to system catalogs plus `USAGE` on the audit schema and `SELECT` on `<schema>.changes` (for example any configured application role or a superuser). When Row-Level Security is enabled on `<schema>.changes`, verify with a role that has exclusively unobstructed `SELECT` visibility (for example `auditstream_exporter` or `auditstream_verify` with a `PERMISSIVE USING (true)` policy, while scoping tenant `PERMISSIVE` policies to `TO <app_role>` rather than `PUBLIC`) so `changes_default` row counts can be inspected reliably.

## Checks and finding kinds

| Kind | Severity | Meaning |
| --- | --- | --- |
| `missing` | `error` | Owner role, history table, attached `changes_default` partition, history primary key (`changes_pkey`), required history index, helper function, the `TEMPORARY` privilege of the owner role on the database when audited tables are partitioned, audited table, or trigger (including the five row-movement triggers on partitioned tables) does not exist. For a partitioned table that was renamed, or whose schema was renamed, the finding names the table that now has its triggers: list that name in `capture.tables` |
| `disabled` | `error` | A trigger (or partition child clone) is disabled (`D`) or replica-only (`R`) |
| `outdated` | `error` (`warning` for storage parameters, column storage and `REPLICA IDENTITY`, and for the triggers of a renamed partitioned table, which still name the table they were generated for and keep recording under its current name; `info` for a configured application or reader role that lacks a privilege the migration grants it) | Function body/security (`SECURITY DEFINER`, `STRICT`, parallel/leakproof/support)/signature/defaults/volatility/`proconfig` (`SET search_path`), history primary key (`changes_pkey`) or index definition/validity/options/opclass, history child partition `relkind` or `DEFAULT` partition name, trigger definition/exclusions, or a history table column default, `NOT NULL`, `id` identity, `changes_id_seq` option, storage parameter, `UNLOGGED` setting, `REPLICA IDENTITY` or `CHECK` constraint drifted. Migrations reset these: apply the latest Auditstream migration again, including a row-movement trigger whose `WHEN` clause names other partition key columns than the table has now, and row-movement triggers of earlier development versions (`auditstream_move_begin`, `auditstream_insert_begin`, `auditstream_delete_begin`) that are still installed |
| `partitioned_table` | `warning` | Audited table is partitioned; statements that name a partition directly bypass the parent's statement triggers (`INSERT`, `DELETE`, and `TRUNCATE` on a partition, and `UPDATE` statements on a sub-partitioned partition that move rows between its own partitions, are not recorded). |
| `late_trigger` | `error` | A `BEFORE UPDATE ... FOR EACH ROW` trigger on an audited partitioned table or one of its partitions has a name that sorts after `zz_auditstream_move_begin`: PostgreSQL fires it later, so a partition key it changes is not seen and a row it moves to another partition is not recorded at all; rename the trigger so that its name sorts before `zz_auditstream_move_begin` |
| `default_partition_rows` | `error` | `changes_default` holds rows, blocking monthly partition attachment. `--fix` prints the SQL that moves them |
| `invalid_exclusion` | `error` | A primary key column, non-existent (renamed/dropped) column, or unverified table is listed in `capture.exclude` or on an installed trigger |
| `insufficient_partitions` | `error` | The partition of the current UTC month is missing, or fewer than 3 contiguous monthly partitions exist ahead of it |
| `unsafe_privileges` | `error` (`warning` for an `ADMIN OPTION` chain ending at a `CREATEROLE` role) | Privileges other than the generated ones exist on the audit schema, `changes` (including column privileges), child partitions, `changes_id_seq`, or helper functions (the generated ones are the owner role's, `USAGE`, `SELECT` and `EXECUTE` on `log_event()` for `capture.app_roles`, and `USAGE` and `SELECT` for `capture.reader_roles`, `auditstream_exporter` and `auditstream_verify`); the owner role has unsafe attributes, `INHERIT`/`SET` members, `ADMIN` holders other than superusers and `capture.migrator_roles`, roles that reach it through memberships in its members (PostgreSQL 16+), roles granted to it, or objects in another database; default privileges in the audit schema or for the owner role; large objects owned by the owner role (`error`) or by v0.1's `auditstream_owner` (`warning`); or `session_replication_role` is overridden to `replica` or granted to `PUBLIC`/non-superusers. Also an application role that is a superuser, has `CREATEROLE`, owns an audited table or belongs to the owner role, directly or through another role |
| `invalid_ownership` | `error` | Audit schema, `changes`, a child partition, `changes_id_seq`, or a helper function is not owned by the database's owner role (for example a v0.1 installation still owned by `auditstream_owner`) |
| `tampered_history` | `error` | Unexpected trigger (including internal RI triggers), rewrite rule, child-partition Row-Level Security policy, unexpected helper function overload, or any other object in the audit schema that Auditstream does not create; or a column, constraint, publication membership, changed column type, or index using objects outside `pg_catalog` on the history tables. Migrations stop until these are removed |
| `forced_rls` | `error` | `FORCE ROW LEVEL SECURITY` is enabled on `<schema>.changes` or an attached child partition, breaking owner role `SECURITY DEFINER` trigger writes and partition maintenance |
| `rls_without_select_policy` | `error` | Row-Level Security is enabled on `<schema>.changes` with zero `PERMISSIVE` policies covering `SELECT`, causing non-owner reads to silently return 0 rows |
| `rls_hides_default_partition` | `warning` | Row-Level Security is active on `<schema>.changes` for the verifying role without exclusively unobstructed `SELECT` visibility (either filtered/no `USING (true)` policy, a blocking `RESTRICTIVE` policy, or a non-trivial sibling `PERMISSIVE` policy such as `TO PUBLIC`), so `changes_default` row counts cannot be inspected reliably |
| `rls_bypassed_by_app_role` | `warning` | Row-Level Security is enabled on `<schema>.changes`, but a configured application or reader role has `SUPERUSER`, `BYPASSRLS`, or membership in the owner role (or the history table owner) and bypasses RLS |
| `rls_policy` | `info` | A Row-Level Security policy on `<schema>.changes`, with its command, roles and expressions, listed for review. Migrations keep every policy, so check that you created each one, especially after upgrading from v0.1 on a server where several databases shared `auditstream_owner` |

`info` findings never fail `verify`, whatever `--fail-on` says.

## Output

### Text output

Prints `ok: no findings` when clean, and `ok: no errors or warnings` after the `info` findings when there are only those.
Otherwise prints one line per finding with severity, table or object, kind, detail, and a fix hint.
With `--fix`, partition creation results and the repair SQL are reported on stderr.

### JSON output

```json
{
  "ok": false,
  "schema": "auditstream",
  "months_covered_ahead": 3,
  "created_partitions": [],
  "blocked_partitions": [],
  "repair_sql": null,
  "findings": [
    {
      "severity": "error",
      "kind": "disabled",
      "table": "public.invoice",
      "object": "public.invoice.auditstream_update",
      "detail": "trigger `auditstream_update` on `public.invoice` is disabled (`tgenabled = 'D'`)",
      "hint": "Re-enable `public.invoice.auditstream_update` or re-apply the Auditstream migration."
    }
  ]
}
```

## Exit codes

- `0`: Verification passed with zero findings meeting `--fail-on` (warnings still print and exit `0` under the default `--fail-on error`).
- `1`: One or more findings met or exceeded the `--fail-on` threshold.
- `2`: Invalid CLI flags or configuration file.
- `3`: Database unreachable, query failed, or `--fix` partition maintenance failed.
- `4`: Writing output failed.

See [Exit codes](../exit-codes.md) for the full table.

## GitHub Actions example

Install a pinned CLI binary with SHA-256 verification using the reusable subpath action, then run `verify` with a least-privilege `SELECT`-only role (`v0.2.0+`) and `sslmode=verify-full` (see [Check triggers in CI with `verify`](../../how-to/verify-in-ci.md)):

```yaml
- uses: auditstream/auditstream/actions/setup@auditstream-v0.2.2 # pin to a release tag (>= auditstream-v0.2.2) or full commit SHA
  with:
    version: "0.2.2"
- name: Verify Auditstream triggers and partitions
  env:
    AUDITSTREAM_DATABASE_URL: ${{ secrets.AUDITSTREAM_VERIFY_URL }}
  run: auditstream verify --format json
```
