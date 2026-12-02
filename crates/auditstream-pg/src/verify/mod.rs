//! Read-only drift detection for `auditstream verify`.
//!
//! Compares the live PostgreSQL catalog against what [`crate::ddl`] and [`crate::triggers`]
//! generate, reporting missing objects (including the owner role, attached `changes_default`,
//! the history primary key `changes_pkey`, and required history indexes), disabled triggers
//! (including per-partition clones of row-level `UPDATE` triggers), outdated function
//! bodies/signatures, history indexes/`changes_pkey`, history partition `relkind`/DEFAULT naming,
//! or trigger definitions (including changed `excluded_columns` or `primary_key`), invalid
//! exclusions (primary key or renamed/dropped columns), unsafe ownership, privileges, role
//! attributes/memberships (including recursive PG 16+ indirect `ADMIN` chains),
//! `session_replication_role` parameter grants or `replica` overrides, history tampering
//! (triggers including internal RI triggers, rewrite rules, unexpected child-partition Row-Level
//! Security policies, or unexpected helper function overloads), Row-Level Security safety checks
//! (`FORCE ROW LEVEL SECURITY` on parent or child partitions, RLS enabled without any
//! `PERMISSIVE` `SELECT` policy, active RLS hiding `changes_default` row counts from the
//! verifying role, and configured `app_roles` bypassing RLS), partitioned tables whose direct
//! partition writes bypass statement triggers, row-movement state relations that are missing, not
//! `UNLOGGED`, foreign-owned, or granted to other roles, and rows stranded in `changes_default`.
//!
//! Every catalog inspection runs inside a `READ ONLY` transaction (`SET TRANSACTION READ ONLY`),
//! so [`check`] and [`check_with_options`] can never mutate the database they inspect.

use std::collections::{HashMap, HashSet};

use sqlx::{AssertSqlSafe, FromRow, PgPool, Postgres, Transaction};
use thiserror::Error;

use crate::ddl::{self, DEFAULT_SCHEMA, DdlOptions, quote_ident};

use crate::ddl::READER_ROLES;
use crate::triggers::{self, TableTriggerSpec, TriggerOptions};

const TRIGGER_TYPE_ROW: i16 = 1 << 0;
const TRIGGER_TYPE_BEFORE: i16 = 1 << 1;
const TRIGGER_TYPE_INSERT: i16 = 1 << 2;
const TRIGGER_TYPE_DELETE: i16 = 1 << 3;
const TRIGGER_TYPE_UPDATE: i16 = 1 << 4;
const TRIGGER_TYPE_TRUNCATE: i16 = 1 << 5;
const TRIGGER_TYPE_INSTEAD: i16 = 1 << 6;
const TRIGGER_EVENTS_MASK: i16 =
    TRIGGER_TYPE_INSERT | TRIGGER_TYPE_DELETE | TRIGGER_TYPE_UPDATE | TRIGGER_TYPE_TRUNCATE;

const EXPECTED_SEARCH_PATH: &str = "search_path=pg_catalog, pg_temp";

macro_rules! with_history_tree {
    ($select:literal) => {
        concat!(
            "WITH RECURSIVE tree(relid) AS ( \
               SELECT c.oid \
                 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                WHERE n.nspname = $1 \
                  AND c.relname = 'changes' \
                  AND c.relkind IN ('r', 'p') \
               UNION \
               SELECT i.inhrelid \
                 FROM tree \
                 JOIN pg_catalog.pg_inherits i ON i.inhparent = tree.relid \
             ) ",
            $select
        )
    };
}

/// Errors returned while running capture drift verification.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum VerifyError {
    /// A PostgreSQL connection or catalog query failed.
    #[error("database verification failed: {0}")]
    Database(#[from] sqlx::Error),
}

/// Severity of a verification [`Finding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Capture is broken, incomplete, or unsafe; `auditstream verify` exits non-zero.
    Error,
    /// Advisory condition operators should be aware of (such as direct-partition write caveats).
    Warning,
    /// Listed for review only (such as the Row-Level Security policies on the history table);
    /// never fails `auditstream verify`.
    Info,
}

/// Machine-readable category of a verification [`Finding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum FindingKind {
    /// An expected owner role, history table, `changes_default` partition, primary key, history
    /// index, function, audited table, or trigger does not exist (or is detached).
    Missing,
    /// A trigger (or a partition's cloned `UPDATE` trigger) is disabled (`D`) or replica-only (`R`).
    Disabled,
    /// A function body, security/configuration/signature attribute, history index, history partition
    /// `relkind`/name, or trigger definition/arguments differs from the generated SQL.
    Outdated,
    /// An audited table is partitioned (`relkind = 'p'`); writes naming a partition directly
    /// bypass parent statement-level `INSERT`, `DELETE`, and `TRUNCATE` triggers.
    PartitionedTable,
    /// The `changes_default` partition holds rows, blocking monthly partition creation.
    DefaultPartitionRows,
    /// An excluded column (either in configuration or on an installed trigger) either targets a
    /// primary key column (causing `NULL` entries in `record_id`) or does not exist on the live
    /// table (for example after a column rename or drop).
    InvalidExclusion,
    /// An Auditstream schema, table, child partition, identity sequence, function, owner role
    /// (expected per database), or `session_replication_role` parameter/default/session setting has
    /// unsafe privileges, attributes, `replica` overrides, or role memberships (including `ADMIN`
    /// held by a role other than a superuser or a trusted migration role), or the owner role also
    /// owns objects in another database.
    UnsafePrivileges,
    /// An Auditstream schema, table, child partition, identity sequence, or function is not
    /// owned by the database's expected owner role.
    InvalidOwnership,
    /// An unexpected trigger (including internal RI triggers), rewrite rule, or child-partition
    /// Row-Level Security policy is attached to `{audit_schema}.changes` or one of its child
    /// partitions, or an unexpected helper function overload exists in `{audit_schema}`.
    TamperedHistory,
    /// `FORCE ROW LEVEL SECURITY` (`relforcerowsecurity = true`) is enabled on
    /// `{audit_schema}.changes` or an attached child partition, breaking owner role
    /// `SECURITY DEFINER` trigger writes and partition maintenance.
    ForcedRls,
    /// Row-Level Security (`relrowsecurity = true`) is enabled on `{audit_schema}.changes` with
    /// zero `PERMISSIVE` policies covering `SELECT` (`polcmd IN ('*', 'r')` with a non-null
    /// `USING` expression), causing non-owner reads to silently return 0 rows.
    RlsWithoutSelectPolicy,
    /// Row-Level Security is active on `{audit_schema}.changes` (`row_security_active = true`)
    /// and the verifying role lacks unrestricted `SELECT` visibility, so `changes_default` row
    /// counts cannot be inspected reliably.
    RlsHidesDefaultPartition,
    /// Row-Level Security is enabled on `{audit_schema}.changes`, but a configured `app_roles`
    /// member has `SUPERUSER`, `BYPASSRLS`, or membership in the owner role (or the history
    /// table owner) and silently bypasses RLS policies.
    RlsBypassedByAppRole,
    /// A Row-Level Security policy on `{audit_schema}.changes`, listed as [`Severity::Info`] for
    /// review: Auditstream keeps every policy on the history table, including through upgrades.
    RlsPolicy,
    /// A `BEFORE UPDATE ... FOR EACH ROW` trigger on an audited partitioned table or one of its
    /// partitions sorts after the row-movement trigger `zz_auditstream_move_begin` (PostgreSQL
    /// fires triggers in name order), so a row whose partition key it changes can move to another
    /// partition without any history row.
    LateTrigger,
}

/// Single drift finding returned by [`check`] and [`check_with_options`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Category of drift detected.
    pub kind: FindingKind,
    /// Error or warning severity.
    pub severity: Severity,
    /// Qualified table (`schema.table`) associated with this finding, if table-scoped.
    pub table: Option<String>,
    /// Fully-qualified object name (for example `public.invoice.auditstream_update` or
    /// `auditstream.capture()`).
    pub object: String,
    /// Human-readable description naming the exact mismatch or remediation detail.
    pub detail: String,
}

/// Summary of rows currently held in the attached `DEFAULT` partition of `{audit_schema}.changes`
/// (canonically `{audit_schema}.changes_default`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultPartitionStatus {
    /// Exact number of rows stored in the attached `DEFAULT` partition.
    pub row_count: i64,
    /// Oldest `occurred_at` timestamp (RFC 3339 UTC), present when `row_count > 0`.
    pub oldest_occurred_at: Option<String>,
    /// Newest `occurred_at` timestamp (RFC 3339 UTC), present when `row_count > 0`.
    pub newest_occurred_at: Option<String>,
}

/// Deterministic report returned by [`check`] and [`check_with_options`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    /// Findings sorted deterministically (`Error`, `Warning`, then `Info`; then `table`, `object`,
    /// `kind`, `detail`).
    pub findings: Vec<Finding>,
    /// Inspection stats for the attached `DEFAULT` partition of `{audit_schema}.changes`, when
    /// one is attached and safe to probe (omitted when missing/detached, when any foreign
    /// partition exists on the history partition tree, or when Row-Level Security is active on
    /// `{audit_schema}.changes` without unrestricted `SELECT` visibility for the verifying role).
    pub default_partition: Option<DefaultPartitionStatus>,
}

impl VerifyReport {
    /// Returns `true` when there are no errors or warnings ([`Severity::Info`] findings are
    /// listed for review only).
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.findings.iter().all(|f| f.severity == Severity::Info)
    }

    /// Returns `true` when at least one [`Severity::Error`] finding is present.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.findings.iter().any(|f| f.severity == Severity::Error)
    }

    /// Iterates over [`Severity::Error`] findings in report order.
    pub fn errors(&self) -> impl Iterator<Item = &Finding> {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
    }

    /// Iterates over [`Severity::Warning`] findings in report order.
    pub fn warnings(&self) -> impl Iterator<Item = &Finding> {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Warning)
    }
}

/// Configuration for [`check_with_options`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyOptions {
    /// Audit history schema name (defaults to [`DEFAULT_SCHEMA`], `"auditstream"`).
    pub audit_schema: String,
    /// Expected audited table trigger specifications.
    pub tables: Vec<TableTriggerSpec>,
    /// Configured application PostgreSQL roles (`capture.app_roles`): the roles besides the owner
    /// role and [`READER_ROLES`] that may hold privileges on the audit schema, `changes` and
    /// `log_event()`. They must not be able to change the history or stop its capture, and are
    /// checked for Row-Level Security bypasses (`SUPERUSER`, `BYPASSRLS`, or membership in the
    /// owner role) when RLS is enabled on `{audit_schema}.changes`.
    pub app_roles: Vec<String>,
    /// Application roles that keep the privileges of `app_roles` and are not checked themselves.
    pub unchecked_app_roles: Vec<String>,
    /// Configured read-only PostgreSQL roles (`capture.reader_roles`): they may hold `USAGE` on
    /// the audit schema and `SELECT` on `changes`, nothing on `log_event()`, and are checked for
    /// Row-Level Security bypasses like `app_roles`.
    pub reader_roles: Vec<String>,
    /// Expected owner role; `None` expects the role derived from the connected database
    /// ([`crate::ddl::default_owner_role`]).
    pub owner_role: Option<String>,
    /// Non-superuser roles trusted to hold `ADMIN` on the owner role (the migration roles);
    /// every other `ADMIN` holder is reported. `None` trusts only the owner of the connected
    /// database.
    pub migrator_roles: Option<Vec<String>>,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        Self::new(DEFAULT_SCHEMA, Vec::new())
    }
}

impl VerifyOptions {
    /// Creates [`VerifyOptions`] for the given audit schema and audited tables.
    pub fn new(audit_schema: impl Into<String>, tables: Vec<TableTriggerSpec>) -> Self {
        Self {
            audit_schema: audit_schema.into(),
            tables,
            app_roles: Vec::new(),
            unchecked_app_roles: Vec::new(),
            reader_roles: Vec::new(),
            owner_role: None,
            migrator_roles: None,
        }
    }

    /// Expects `owner_role` instead of the role derived from the connected database.
    #[must_use]
    pub fn with_owner_role(mut self, owner_role: impl Into<String>) -> Self {
        self.owner_role = Some(owner_role.into());
        self
    }

    /// Trusts exactly `migrator_roles` (instead of the database owner) to hold `ADMIN` on the
    /// owner role.
    #[must_use]
    pub fn with_migrator_roles(mut self, migrator_roles: Vec<String>) -> Self {
        self.migrator_roles = Some(migrator_roles);
        self
    }

    /// Configures the application PostgreSQL roles (`capture.app_roles`) that the generated
    /// migration grants privileges to, also inspected for Row-Level Security bypasses when RLS is
    /// enabled on `{audit_schema}.changes`.
    #[must_use]
    pub fn with_app_roles(mut self, app_roles: Vec<String>) -> Self {
        self.app_roles = app_roles;
        self
    }

    /// Configures application roles that may hold the same privileges as `app_roles` and are not
    /// checked themselves.
    #[must_use]
    pub fn with_unchecked_app_roles(mut self, roles: Vec<String>) -> Self {
        self.unchecked_app_roles = roles;
        self
    }

    /// Configures the read-only PostgreSQL roles (`capture.reader_roles`) that the generated
    /// migration grants `USAGE` on the audit schema and `SELECT` on `changes`.
    #[must_use]
    pub fn with_reader_roles(mut self, reader_roles: Vec<String>) -> Self {
        self.reader_roles = reader_roles;
        self
    }
}

/// Live Auditstream trigger installation metadata discovered on a single user table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledTableCapture {
    /// Table schema name.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Whether the table is a partitioned parent (`relkind = 'p'`).
    pub is_partitioned: bool,
    /// Primary key column names decoded from the trigger's first `TG_ARGV` JSON array.
    pub primary_key: Vec<String>,
    /// Excluded column names decoded from the trigger's second `TG_ARGV` JSON array.
    pub excluded_columns: Vec<String>,
    /// Installed `auditstream_*` triggers on this table as sorted `(trigger_name, tgenabled)` pairs.
    pub triggers: Vec<(String, String)>,
}

/// Discovers every top-level user table that currently has at least one non-internal
/// `auditstream_*` (or `zz_auditstream_move_begin`) trigger pointing at
/// `{audit_schema}.capture()` or `{audit_schema}.capture_move()`, inside a `READ ONLY`
/// transaction.
///
/// Used by `auditstream status` to report trigger state and excluded columns and by
/// `auditstream verify` when no `capture.tables` selection is configured.
///
/// # Errors
///
/// Returns [`VerifyError::Database`] if querying PostgreSQL catalogs fails.
pub async fn installed_captures(
    pool: &PgPool,
    audit_schema: &str,
) -> Result<Vec<InstalledTableCapture>, VerifyError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await?;
    pin_search_path(&mut tx).await?;

    let rows: Vec<InstalledTriggerRow> = sqlx::query_as(
        "SELECT \
           n.nspname AS schema_name, \
           c.relname AS table_name, \
           c.relkind::text AS relkind, \
           t.tgname, \
           t.tgenabled::text AS tgenabled, \
           t.tgnargs, \
           t.tgargs \
         FROM pg_catalog.pg_trigger t \
         JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
         JOIN pg_catalog.pg_namespace pn ON pn.oid = p.pronamespace \
        WHERE NOT t.tgisinternal \
          AND NOT c.relispartition \
          AND c.relkind IN ('r', 'p') \
          AND (t.tgname LIKE 'auditstream\\_%' ESCAPE '\\' OR t.tgname = $2) \
          AND pn.nspname = $1 \
          AND p.proname IN ('capture', 'capture_move') \
        ORDER BY n.nspname ASC, c.relname ASC, t.tgname ASC",
    )
    .bind(audit_schema)
    .bind(PARTITION_MOVE_TRIGGERS[0].name)
    .fetch_all(&mut *tx)
    .await?;

    tx.commit().await?;

    let mut grouped: HashMap<(String, String), InstalledTableCapture> = HashMap::new();
    for row in rows {
        let key = (row.schema_name.clone(), row.table_name.clone());
        let args = decode_tgargs(&row.tgargs, row.tgnargs);
        let pk: Vec<String> = args
            .first()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let excluded: Vec<String> = args
            .get(1)
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();

        let entry = grouped.entry(key).or_insert_with(|| InstalledTableCapture {
            schema: row.schema_name,
            table: row.table_name,
            is_partitioned: row.relkind == "p",
            primary_key: pk,
            excluded_columns: excluded,
            triggers: Vec::new(),
        });
        entry.triggers.push((row.tgname, row.tgenabled));
    }

    let mut result: Vec<InstalledTableCapture> = grouped.into_values().collect();
    for item in &mut result {
        item.triggers.sort();
    }
    result.sort_by(|a, b| a.schema.cmp(&b.schema).then_with(|| a.table.cmp(&b.table)));
    Ok(result)
}

#[derive(Debug, FromRow)]
struct InstalledTriggerRow {
    schema_name: String,
    table_name: String,
    relkind: String,
    tgname: String,
    tgenabled: String,
    tgnargs: i16,
    tgargs: Vec<u8>,
}

/// Verifies capture installation against `tables` in the default `"auditstream"` schema.
///
/// Runs inside a `READ ONLY` PostgreSQL transaction and returns findings in a deterministic
/// order. A fresh D2 + D3 install on non-partitioned tables returns an empty finding list.
///
/// # Errors
///
/// Returns [`VerifyError::Database`] if connecting or querying PostgreSQL catalogs fails.
pub async fn check(
    pool: &PgPool,
    tables: &[TableTriggerSpec],
) -> Result<VerifyReport, VerifyError> {
    check_with_options(pool, &VerifyOptions::new(DEFAULT_SCHEMA, tables.to_vec())).await
}

/// Verifies capture installation using custom [`VerifyOptions`] (including a custom audit schema).
///
/// Runs inside a `READ ONLY` PostgreSQL transaction and returns findings in a deterministic order.
///
/// # Errors
///
/// Returns [`VerifyError::Database`] if connecting or querying PostgreSQL catalogs fails.
pub async fn check_with_options(
    pool: &PgPool,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await?;
    pin_search_path(&mut tx).await?;

    let report = run_checks(&mut tx, options).await?;
    tx.commit().await?;
    Ok(report)
}

/// Internal integration-test hook for running read-only verification queries inside a
/// caller-managed transaction so tests can inspect uncommitted cluster-wide catalog mutations
/// (owner roles, `pg_parameter_acl`) and roll them back without affecting concurrent tests.
/// The checks run with the pinned `search_path`; the caller's is restored afterwards.
#[doc(hidden)]
pub async fn check_in_transaction(
    tx: &mut Transaction<'_, Postgres>,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    let caller_search_path: String =
        sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
            .fetch_one(&mut **tx)
            .await?;
    pin_search_path(tx).await?;
    let report = run_checks(tx, options).await?;
    sqlx::query("SELECT pg_catalog.set_config('search_path', $1, true)")
        .bind(caller_search_path)
        .execute(&mut **tx)
        .await?;
    Ok(report)
}

/// Pins `search_path` to `pg_catalog, pg_temp` for the rest of `tx`: every verification query
/// then binds only system-catalog operators and functions, whatever `search_path` the database or
/// role sets, and the server's deparsed definitions do not depend on it.
async fn pin_search_path(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    crate::pin_search_path(tx).await
}

#[allow(clippy::too_many_lines)]
async fn run_checks(
    tx: &mut Transaction<'_, Postgres>,
    options: &VerifyOptions,
) -> Result<VerifyReport, sqlx::Error> {
    let mut findings = Vec::new();
    let expected_bodies = ExpectedFunctionBodies::from_generator(&options.audit_schema);

    let owner_role = ddl::resolve_owner_role(&mut **tx, options.owner_role.as_deref()).await?;
    let owner_role = owner_role.as_str();
    check_owner_role_security(
        tx,
        owner_role,
        options.migrator_roles.as_deref(),
        &mut findings,
    )
    .await?;
    check_session_replication_role_acl(tx, &mut findings).await?;
    let granted_app_roles: Vec<String> = options
        .app_roles
        .iter()
        .chain(&options.unchecked_app_roles)
        .cloned()
        .collect();
    let allowed_roles = allowed_reader_roles(&granted_app_roles, &options.reader_roles);
    check_schema_security(
        tx,
        &options.audit_schema,
        owner_role,
        &allowed_roles,
        &mut findings,
    )
    .await?;
    check_audit_schema_contents(tx, &options.audit_schema, owner_role, &mut findings).await?;
    check_app_role_privileges(
        tx,
        &options.audit_schema,
        &options.app_roles,
        &options.reader_roles,
        &mut findings,
    )
    .await?;
    check_app_role_isolation(
        tx,
        owner_role,
        &options.app_roles,
        &options.tables,
        &mut findings,
    )
    .await?;
    let history_exists = check_history_table(tx, &options.audit_schema, &mut findings).await?;
    let default_partition = if history_exists {
        let history_has_foreign = check_history_security(
            tx,
            &options.audit_schema,
            owner_role,
            &allowed_roles,
            &mut findings,
        )
        .await?;
        check_history_definition(tx, &options.audit_schema, &mut findings).await?;
        check_history_policies(tx, &options.audit_schema, &mut findings).await?;
        let rls_hidden_by = check_history_tampering(
            tx,
            &options.audit_schema,
            owner_role,
            &options.app_roles,
            &options.reader_roles,
            &mut findings,
        )
        .await?;
        check_history_indexes(tx, &options.audit_schema, &mut findings).await?;
        check_default_partition(
            tx,
            &options.audit_schema,
            history_has_foreign,
            rls_hidden_by.as_ref(),
            &mut findings,
        )
        .await?
    } else {
        None
    };

    let function_specs = function_check_specs(&expected_bodies);
    for spec in function_specs {
        check_function(
            tx,
            &options.audit_schema,
            owner_role,
            &granted_app_roles,
            spec,
            &mut findings,
        )
        .await?;
    }
    check_unexpected_function_overloads(tx, &options.audit_schema, &mut findings).await?;
    check_move_state(tx, owner_role, &options.tables, &mut findings).await?;

    check_tables(tx, &options.audit_schema, &options.tables, &mut findings).await?;

    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.table.cmp(&b.table))
            .then_with(|| a.object.cmp(&b.object))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.detail.cmp(&b.detail))
    });

    Ok(VerifyReport {
        findings,
        default_partition,
    })
}

/// The functions `verify` checks, with the generated bodies they must match.
fn function_check_specs(expected_bodies: &ExpectedFunctionBodies) -> [FunctionCheckSpec<'_>; 4] {
    [
        FunctionCheckSpec {
            name: "resolve_actor",
            pronargs: 0,
            expected_nargdefaults: 0,
            expected_arg_defaults: None,
            expected_rettype: "record",
            expected_retset: false,
            expected_volatile: "s",
            expected_arg_names: &["actor", "context", "actor_source"],
            expected_arg_modes: &["o", "o", "o"],
            expected_all_arg_types: &["pg_catalog.jsonb", "pg_catalog.jsonb", "pg_catalog.text"],
            expected_body: &expected_bodies.resolve_actor,
            allow_non_owner_execute: false,
        },
        FunctionCheckSpec {
            name: "capture",
            pronargs: 0,
            expected_nargdefaults: 0,
            expected_arg_defaults: None,
            expected_rettype: "trigger",
            expected_retset: false,
            expected_volatile: "v",
            expected_arg_names: &[],
            expected_arg_modes: &[],
            expected_all_arg_types: &[],
            expected_body: &expected_bodies.capture,
            allow_non_owner_execute: false,
        },
        FunctionCheckSpec {
            name: triggers::MOVE_FUNCTION,
            pronargs: 0,
            expected_nargdefaults: 0,
            expected_arg_defaults: None,
            expected_rettype: "trigger",
            expected_retset: false,
            expected_volatile: "v",
            expected_arg_names: &[],
            expected_arg_modes: &[],
            expected_all_arg_types: &[],
            expected_body: &expected_bodies.capture_move,
            allow_non_owner_execute: false,
        },
        FunctionCheckSpec {
            name: "log_event",
            pronargs: 3,
            expected_nargdefaults: 2,
            expected_arg_defaults: Some("NULL::jsonb, NULL::jsonb"),
            expected_rettype: "uuid",
            expected_retset: false,
            expected_volatile: "v",
            expected_arg_names: &["action", "target", "data"],
            expected_arg_modes: &[],
            expected_all_arg_types: &[],
            expected_body: &expected_bodies.log_event,
            allow_non_owner_execute: true,
        },
    ]
}

struct ExpectedFunctionBodies {
    resolve_actor: String,
    capture: String,
    capture_move: String,
    log_event: String,
}

impl ExpectedFunctionBodies {
    fn from_generator(audit_schema: &str) -> Self {
        let trigger_stmts = triggers::generate(&TriggerOptions::new(audit_schema, Vec::new()));
        let ddl_stmts = ddl::generate(&DdlOptions::new(audit_schema, Vec::new()));
        let prefix = format!("CREATE OR REPLACE FUNCTION {}.", quote_ident(audit_schema));
        let mut resolve_actor = None;
        let mut capture = None;
        let mut capture_move = None;
        let mut log_event = None;

        for stmt in trigger_stmts.iter().chain(ddl_stmts.iter()) {
            let Some(rest) = stmt.strip_prefix(&prefix) else {
                continue;
            };
            if rest.starts_with("resolve_actor(") {
                resolve_actor = extract_function_body(rest);
            } else if rest.starts_with("capture(") {
                capture = extract_function_body(rest);
            } else if rest.starts_with("capture_move(") {
                capture_move = extract_function_body(rest);
            } else if rest.starts_with("log_event(") {
                log_event = extract_function_body(rest);
            }
        }

        Self {
            resolve_actor: resolve_actor
                .expect("triggers::generate must emit resolve_actor() with dollar-quoted body"),
            capture: capture
                .expect("triggers::generate must emit capture() with dollar-quoted body"),
            capture_move: capture_move
                .expect("triggers::generate must emit capture_move() with dollar-quoted body"),
            log_event: log_event
                .expect("ddl::generate must emit log_event() with dollar-quoted body"),
        }
    }
}

fn extract_function_body(sql: &str) -> Option<String> {
    let (_, after_as) = sql.split_once("\nAS $")?;
    let tag_end = after_as.find('$')?;
    let tag = format!("${}$", &after_as[..tag_end]);
    let start = sql.find(&tag)? + tag.len();
    let rest = &sql[start..];
    let end = rest.rfind(&tag)?;
    Some(rest[..end].to_owned())
}

async fn check_history_table(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    findings: &mut Vec<Finding>,
) -> Result<bool, sqlx::Error> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT c.oid::bigint \
           FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
          WHERE n.nspname = $1 \
            AND c.relname = 'changes' \
            AND c.relkind IN ('r', 'p')",
    )
    .bind(audit_schema)
    .fetch_optional(&mut **tx)
    .await?;

    if exists.is_some() {
        return Ok(true);
    }

    let object = format!("{audit_schema}.changes");
    findings.push(Finding {
        kind: FindingKind::Missing,
        severity: Severity::Error,
        table: Some(object.clone()),
        object: object.clone(),
        detail: format!("history table `{object}` is missing"),
    });
    Ok(false)
}

#[derive(Debug, FromRow)]
#[allow(clippy::struct_excessive_bools)]
struct OwnerRoleRow {
    oid: i64,
    rolcanlogin: bool,
    rolsuper: bool,
    rolcreaterole: bool,
    rolcreatedb: bool,
    rolreplication: bool,
    rolbypassrls: bool,
    server_version_num: i32,
}

#[derive(Debug, FromRow)]
#[allow(clippy::struct_excessive_bools)]
struct OwnerMemberPg16Row {
    member_name: String,
    admin_option: bool,
    inherit_option: bool,
    set_option: bool,
    rolsuper: bool,
}

#[derive(Debug, FromRow)]
struct OwnerMemberPg15Row {
    member_name: String,
    admin_option: bool,
}

#[derive(Debug, FromRow)]
struct DefaultAclRow {
    role_name: String,
    schema_name: String,
    object_type: String,
    grants: String,
}

#[derive(Debug, FromRow)]
struct OwnerIndirectRow {
    via_role: String,
    grantee_name: String,
    through_inherit_or_set: bool,
    grantee_createrole: bool,
}

#[derive(Debug, FromRow)]
struct SessionRoleOverrideRow {
    role_scope: String,
    db_scope: String,
    setting: String,
}

#[derive(Debug, FromRow)]
struct AclGrantRow {
    grantee: String,
    privilege_type: String,
    is_grantable: bool,
}

#[derive(Debug, FromRow)]
struct OwnedObjectRow {
    oid: i64,
    schema_name: String,
    object_name: String,
    owner_name: String,
}

#[derive(Debug, FromRow)]
struct ChildPartitionRow {
    oid: i64,
    schema_name: String,
    object_name: String,
    owner_name: String,
    relkind: String,
}

#[derive(Debug, FromRow)]
struct HistoryTamperRow {
    schema: String,
    table: String,
    object: String,
    kind: String,
}

#[derive(Debug, FromRow)]
struct HistoryRlsRow {
    schema_name: String,
    table_name: String,
    is_parent: bool,
    relowner: i64,
    relrowsecurity: bool,
    relforcerowsecurity: bool,
    policy_count: i64,
}

#[derive(Debug, Clone, FromRow)]
#[allow(clippy::struct_excessive_bools)]
struct AppRoleBypassRow {
    rolname: String,
    rolsuper: bool,
    rolbypassrls: bool,
    can_set_superuser: bool,
    can_set_bypassrls: bool,
    in_auditstream_owner: bool,
    in_table_owner: bool,
}

#[derive(Debug, FromRow)]
#[allow(clippy::struct_excessive_bools)]
struct HistoryIndexRow {
    index_name: String,
    access_method: String,
    indisvalid: bool,
    indisready: bool,
    indisprimary: bool,
    indisunique: bool,
    has_include_columns: bool,
    has_nondefault_options: bool,
    has_nondefault_opclass: bool,
    key_columns: Vec<String>,
    predicate: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct ExpectedHistoryIndex {
    name: &'static str,
    access_method: &'static str,
    key_columns: &'static [&'static str],
    predicate: Option<&'static str>,
    is_unique: bool,
}

const EXPECTED_HISTORY_PRIMARY_KEY: ExpectedHistoryIndex = ExpectedHistoryIndex {
    name: "changes_pkey",
    access_method: "btree",
    key_columns: &["id", "occurred_at"],
    predicate: None,
    is_unique: true,
};

const EXPECTED_HISTORY_INDEXES: [ExpectedHistoryIndex; 3] = [
    ExpectedHistoryIndex {
        name: "changes_occurred_at_brin_idx",
        access_method: "brin",
        key_columns: &["occurred_at"],
        predicate: None,
        is_unique: false,
    },
    ExpectedHistoryIndex {
        name: "changes_xact_id_idx",
        access_method: "btree",
        key_columns: &["xact_id", "id"],
        predicate: None,
        is_unique: false,
    },
    ExpectedHistoryIndex {
        name: crate::ddl::RECORD_INDEX,
        access_method: "btree",
        // `crate::ddl::RECORD_KEY_SQL` as PostgreSQL prints it, and `schema_name`.
        key_columns: &[
            "jsonb_hash_extended(record_id, (hashtext(table_name))::bigint)",
            "schema_name",
        ],
        predicate: Some("record_id IS NOT NULL"),
        is_unique: false,
    },
];

#[derive(Debug, FromRow)]
#[allow(clippy::struct_excessive_bools)]
struct ProcRow {
    oid: i64,
    prosrc: String,
    prosecdef: bool,
    proisstrict: bool,
    proleakproof: bool,
    provolatile: String,
    proparallel: String,
    prosupport: i64,
    langname: String,
    proconfig: Option<Vec<String>>,
    owner_name: String,
    rettype_schema: String,
    rettype_name: String,
    proretset: bool,
    pronargdefaults: i16,
    arg_defaults: Option<String>,
    arg_names: Vec<String>,
    arg_modes: Vec<String>,
    all_arg_types: Vec<String>,
}

#[derive(Debug, FromRow)]
struct UnexpectedOverloadRow {
    proname: String,
    identity_args: String,
}

struct FunctionCheckSpec<'a> {
    name: &'a str,
    pronargs: i16,
    expected_nargdefaults: i16,
    expected_arg_defaults: Option<&'a str>,
    expected_rettype: &'a str,
    expected_retset: bool,
    expected_volatile: &'a str,
    expected_arg_names: &'a [&'a str],
    expected_arg_modes: &'a [&'a str],
    expected_all_arg_types: &'a [&'a str],
    expected_body: &'a str,
    allow_non_owner_execute: bool,
}

fn push_owner_privilege_finding(findings: &mut Vec<Finding>, owner_role: &str, detail: String) {
    findings.push(Finding {
        kind: FindingKind::UnsafePrivileges,
        severity: Severity::Error,
        table: None,
        object: owner_role.to_owned(),
        detail,
    });
}

#[allow(clippy::too_many_lines)]
async fn check_owner_role_security(
    tx: &mut Transaction<'_, Postgres>,
    owner_role: &str,
    migrator_roles: Option<&[String]>,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    // Without `capture.migrator_roles`, only the owner of the database is trusted to hold ADMIN.
    let (migrator_roles, default_trust): (Vec<String>, Option<String>) =
        if let Some(roles) = migrator_roles {
            (roles.to_vec(), None)
        } else {
            let database_owner: Option<String> = sqlx::query_scalar(
                "SELECT pg_catalog.pg_get_userbyid(datdba)::text FROM pg_catalog.pg_database \
                  WHERE datname = pg_catalog.current_database()",
            )
            .fetch_optional(&mut **tx)
            .await?;
            (database_owner.iter().cloned().collect(), database_owner)
        };
    let row: Option<OwnerRoleRow> = sqlx::query_as(
        "SELECT \
           r.oid::bigint AS oid, \
           r.rolcanlogin, \
           r.rolsuper, \
           r.rolcreaterole, \
           r.rolcreatedb, \
           r.rolreplication, \
           r.rolbypassrls, \
           pg_catalog.current_setting('server_version_num')::int AS server_version_num \
         FROM pg_catalog.pg_roles r \
        WHERE r.rolname = $1",
    )
    .bind(owner_role)
    .fetch_optional(&mut **tx)
    .await?;

    let Some(role) = row else {
        findings.push(Finding {
            kind: FindingKind::Missing,
            severity: Severity::Error,
            table: None,
            object: owner_role.to_owned(),
            detail: format!("owner role `{owner_role}` is missing"),
        });
        return Ok(());
    };

    let unsafe_attrs = unsafe_owner_role_attributes(&role);
    if !unsafe_attrs.is_empty() {
        push_owner_privilege_finding(
            findings,
            owner_role,
            format!(
                "owner role `{owner_role}` has unsafe attribute(s): {}",
                unsafe_attrs.join(", ")
            ),
        );
    }

    // Role names are shared by every database on the server; whoever migrates another database
    // the owner role owns objects in can act as it and rewrite this history.
    let other_databases: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT COALESCE(d.datname::text, '(shared objects)') \
           FROM pg_catalog.pg_shdepend s \
           LEFT JOIN pg_catalog.pg_database d ON d.oid = s.dbid \
          WHERE s.refclassid = 'pg_catalog.pg_authid'::pg_catalog.regclass \
            AND s.refobjid = $1::pg_catalog.oid \
            AND s.deptype = 'o' \
            AND s.dbid <> (SELECT oid FROM pg_catalog.pg_database \
                            WHERE datname = pg_catalog.current_database()) \
          ORDER BY 1",
    )
    .bind(role.oid)
    .fetch_all(&mut **tx)
    .await?;
    if !other_databases.is_empty() {
        push_owner_privilege_finding(
            findings,
            owner_role,
            format!(
                "owner role `{owner_role}` also owns objects in database(s) {}; whoever can act as it there can change this history. Migrate that database with its own Auditstream migration, which gives it its own owner role, or drop it, if it is a copy of this one (CREATE DATABASE ... TEMPLATE, or a restore under another name)",
                other_databases.join(", ")
            ),
        );
    }

    check_owner_role_memberships(
        tx,
        owner_role,
        &OwnerRoleTrust {
            migrator_roles: &migrator_roles,
            default_trust: default_trust.as_deref(),
        },
        role.oid,
        role.server_version_num,
        findings,
    )
    .await?;
    check_owner_role_granted_roles(tx, owner_role, role.oid, findings).await?;
    Ok(())
}

fn unsafe_owner_role_attributes(role: &OwnerRoleRow) -> Vec<&'static str> {
    let mut attrs = Vec::new();
    if role.rolcanlogin {
        attrs.push("LOGIN");
    }
    if role.rolsuper {
        attrs.push("SUPERUSER");
    }
    if role.rolcreaterole {
        attrs.push("CREATEROLE");
    }
    if role.rolcreatedb {
        attrs.push("CREATEDB");
    }
    if role.rolreplication {
        attrs.push("REPLICATION");
    }
    if role.rolbypassrls {
        attrs.push("BYPASSRLS");
    }
    attrs
}

/// Roles `verify` trusts to hold `ADMIN` on the owner role.
struct OwnerRoleTrust<'a> {
    /// `capture.migrator_roles`, or the database owner when it is not configured.
    migrator_roles: &'a [String],
    /// The database owner when `capture.migrator_roles` is not configured.
    default_trust: Option<&'a str>,
}

#[allow(clippy::too_many_lines)]
async fn check_owner_role_memberships(
    tx: &mut Transaction<'_, Postgres>,
    owner_role: &str,
    trust: &OwnerRoleTrust<'_>,
    owner_oid: i64,
    server_version_num: i32,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let migrator_roles = trust.migrator_roles;
    let mut untrusted_admins: Vec<String> = Vec::new();
    let mut reachable: Vec<String> = Vec::new();
    let mut unsafe_members: Vec<String> = if server_version_num >= 160_000 {
        let rows: Vec<OwnerMemberPg16Row> = sqlx::query_as(
            "SELECT \
               pg_catalog.pg_get_userbyid(m.member)::text AS member_name, \
               m.admin_option, \
               m.inherit_option, \
               m.set_option, \
               u.rolsuper \
             FROM pg_catalog.pg_auth_members m \
             JOIN pg_catalog.pg_roles u ON u.oid = m.member \
            WHERE m.roleid = $1::pg_catalog.oid \
            ORDER BY 1, m.grantor",
        )
        .bind(owner_oid)
        .fetch_all(&mut **tx)
        .await?;
        let mut bad: Vec<String> = rows
            .iter()
            .filter_map(|row| format_unsafe_member_pg16(row, migrator_roles))
            .collect();
        untrusted_admins.extend(
            rows.iter()
                .filter(|row| {
                    row.admin_option
                        && !row.inherit_option
                        && !row.set_option
                        && !row.rolsuper
                        && !migrator_roles.contains(&row.member_name)
                })
                .map(|row| row.member_name.clone()),
        );
        // Every role that holds ADMIN, SET or INHERIT on a member of the owner role (directly or
        // through a chain of such memberships) can act as that member: with ADMIN OPTION on a
        // role, it can grant itself SET on it. A chain of ADMIN OPTION only, ending at a
        // CREATEROLE role (PostgreSQL 16+ gives a role's creator ADMIN OPTION on it), is a
        // warning; any other chain is an error.
        let indirect: Vec<OwnerIndirectRow> = sqlx::query_as(
            "WITH RECURSIVE chain(root_role, member_oid, admin_only) AS ( \
               SELECT \
                 m.member, \
                 up.member, \
                 (m.admin_option AND NOT m.inherit_option AND NOT m.set_option \
                  AND up.admin_option AND NOT up.inherit_option AND NOT up.set_option) \
               FROM pg_catalog.pg_auth_members m \
               JOIN pg_catalog.pg_auth_members up ON up.roleid = m.member \
              WHERE m.roleid = $1::pg_catalog.oid \
                AND (m.admin_option OR m.inherit_option OR m.set_option) \
                AND (up.admin_option OR up.inherit_option OR up.set_option) \
               UNION \
               SELECT \
                 c.root_role, \
                 up.member, \
                 (c.admin_only AND up.admin_option AND NOT up.inherit_option AND NOT up.set_option) \
               FROM chain c \
               JOIN pg_catalog.pg_auth_members up ON up.roleid = c.member_oid \
              WHERE up.admin_option OR up.inherit_option OR up.set_option \
             ) \
             SELECT \
               pg_catalog.pg_get_userbyid(c.root_role)::text AS via_role, \
               u.rolname::text AS grantee_name, \
               pg_catalog.bool_or(NOT c.admin_only) AS through_inherit_or_set, \
               u.rolcreaterole AS grantee_createrole \
             FROM chain c \
             JOIN pg_catalog.pg_roles u ON u.oid = c.member_oid \
            WHERE c.member_oid <> c.root_role \
              AND c.member_oid <> $1::pg_catalog.oid \
              AND NOT u.rolsuper \
            GROUP BY 1, 2, 4 \
            ORDER BY 2, 1",
        )
        .bind(owner_oid)
        .fetch_all(&mut **tx)
        .await?;
        for row in indirect {
            if migrator_roles.contains(&row.grantee_name) {
                continue;
            }
            let entry = format!("{} (indirect ADMIN via {})", row.grantee_name, row.via_role);
            if row.through_inherit_or_set || !row.grantee_createrole {
                bad.push(entry);
            } else {
                reachable.push(entry);
            }
        }
        bad
    } else {
        let rows: Vec<OwnerMemberPg15Row> = sqlx::query_as(
            "SELECT \
               pg_catalog.pg_get_userbyid(m.member)::text AS member_name, \
               m.admin_option \
             FROM pg_catalog.pg_auth_members m \
            WHERE m.roleid = $1::pg_catalog.oid \
            ORDER BY 1, m.grantor",
        )
        .bind(owner_oid)
        .fetch_all(&mut **tx)
        .await?;
        rows.iter()
            .map(|r| {
                if r.admin_option {
                    format!("{} (MEMBER, ADMIN)", r.member_name)
                } else {
                    format!("{} (MEMBER)", r.member_name)
                }
            })
            .collect()
    };

    unsafe_members.sort();
    unsafe_members.dedup();
    untrusted_admins.sort();
    untrusted_admins.dedup();
    reachable.sort();
    reachable.dedup();

    if !unsafe_members.is_empty() {
        let mut detail = format!(
            "owner role `{owner_role}` has unsafe role membership(s): {}",
            unsafe_members.join(", ")
        );
        if !untrusted_admins.is_empty() {
            detail.push_str(&untrusted_admin_advice(
                &untrusted_admins,
                trust.default_trust,
            ));
        }
        push_owner_privilege_finding(findings, owner_role, detail);
    }
    if !reachable.is_empty() {
        findings.push(Finding {
            kind: FindingKind::UnsafePrivileges,
            severity: Severity::Warning,
            table: None,
            object: owner_role.to_owned(),
            detail: format!(
                "owner role `{owner_role}` can be reached through ADMIN OPTION on its members: {}; each of these roles can grant itself a member role and act as the owner role. Revoke that ADMIN OPTION, or list the role in capture.migrator_roles if it runs Auditstream migrations",
                reachable.join(", ")
            ),
        });
    }
    Ok(())
}

/// Explains how to trust the migration role when `verify` reports untrusted `ADMIN` holders,
/// typically when the role that runs migrations does not own the database.
fn untrusted_admin_advice(untrusted_admins: &[String], default_trust: Option<&str>) -> String {
    let quoted: Vec<String> = untrusted_admins
        .iter()
        .map(|role| format!("{role:?}"))
        .collect();
    let example = format!("migrator_roles = [{}]", quoted.join(", "));
    match default_trust {
        Some(database_owner) => format!(
            ". Without capture.migrator_roles, verify trusts only the database owner `{database_owner}`; if {} run(s) your Auditstream migrations, set `{example}` in the [capture] section of auditstream.toml, otherwise revoke the membership",
            untrusted_admins.join(", ")
        ),
        None => format!(
            ". If {} run(s) your Auditstream migrations, add it to capture.migrator_roles (`{example}`), otherwise revoke the membership",
            untrusted_admins.join(", ")
        ),
    }
}

fn format_unsafe_member_pg16(
    row: &OwnerMemberPg16Row,
    migrator_roles: &[String],
) -> Option<String> {
    // On PostgreSQL 16+, the CREATEROLE migrator that creates the owner role with
    // `createrole_self_grant = ''` holds a mandatory ADMIN-only membership row without INHERIT
    // or SET. ADMIN lets a role grant itself SET and rewrite the history, so ADMIN-only rows are
    // safe only for superusers and trusted migration roles; INHERIT, SET, and bare MEMBER rows
    // are always unsafe.
    let admin_only = !row.inherit_option && !row.set_option && row.admin_option;
    if admin_only && (row.rolsuper || migrator_roles.contains(&row.member_name)) {
        return None;
    }
    if admin_only {
        return Some(format!(
            "{} (ADMIN, not a trusted migration role)",
            row.member_name
        ));
    }

    let mut opts = Vec::new();
    if row.inherit_option {
        opts.push("INHERIT");
    }
    if row.set_option {
        opts.push("SET");
    }
    if row.admin_option {
        opts.push("ADMIN");
    }
    if opts.is_empty() {
        opts.push("MEMBER");
    }
    Some(format!("{} ({})", row.member_name, opts.join(", ")))
}

async fn check_owner_role_granted_roles(
    tx: &mut Transaction<'_, Postgres>,
    owner_role: &str,
    owner_oid: i64,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let granted_roles: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT pg_catalog.pg_get_userbyid(m.roleid)::text AS role_name \
           FROM pg_catalog.pg_auth_members m \
          WHERE m.member = $1::pg_catalog.oid \
          ORDER BY 1",
    )
    .bind(owner_oid)
    .fetch_all(&mut **tx)
    .await?;

    if !granted_roles.is_empty() {
        push_owner_privilege_finding(
            findings,
            owner_role,
            format!(
                "owner role `{owner_role}` is unexpectedly a member of role(s): {}",
                granted_roles.join(", ")
            ),
        );
    }
    Ok(())
}

fn push_session_replication_finding(findings: &mut Vec<Finding>, detail: String) {
    findings.push(Finding {
        kind: FindingKind::UnsafePrivileges,
        severity: Severity::Error,
        table: None,
        object: "session_replication_role".to_owned(),
        detail,
    });
}

async fn check_session_replication_role_acl(
    tx: &mut Transaction<'_, Postgres>,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let unsafe_grants: Vec<AclGrantRow> = sqlx::query_as(
        "SELECT \
           CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END AS grantee, \
           a.privilege_type::text AS privilege_type, \
           a.is_grantable \
         FROM pg_catalog.pg_parameter_acl pa \
         CROSS JOIN LATERAL pg_catalog.aclexplode(pa.paracl) AS a \
         LEFT JOIN pg_catalog.pg_roles r ON r.oid = a.grantee \
        WHERE pg_catalog.lower(pa.parname) = 'session_replication_role' \
          AND pa.paracl IS NOT NULL \
          AND ( \
            a.grantee = 0 \
            OR NOT COALESCE(r.rolsuper, false) \
            OR EXISTS ( \
              SELECT 1 FROM pg_catalog.pg_roles u \
               WHERE NOT u.rolsuper \
                 AND pg_catalog.pg_has_role(u.oid, a.grantee, 'USAGE') \
            ) \
          ) \
        ORDER BY 1, 2",
    )
    .fetch_all(&mut **tx)
    .await?;

    if !unsafe_grants.is_empty() {
        let summary = format_acl_grants(&unsafe_grants);
        push_session_replication_finding(
            findings,
            format!(
                "parameter `session_replication_role` grants unsafe non-superuser privilege(s) (allows disabling audit triggers): {summary}"
            ),
        );
    }

    let active_role: String =
        sqlx::query_scalar("SELECT pg_catalog.current_setting('session_replication_role')::text")
            .fetch_one(&mut **tx)
            .await?;
    if active_role.eq_ignore_ascii_case("replica") {
        push_session_replication_finding(
            findings,
            format!(
                "active session `session_replication_role` is `{active_role}`, which disables origin audit triggers"
            ),
        );
    }

    let overrides: Vec<SessionRoleOverrideRow> = sqlx::query_as(
        "SELECT \
           CASE WHEN s.setrole = 0 THEN 'ALL' ELSE pg_catalog.pg_get_userbyid(s.setrole)::text END AS role_scope, \
           CASE WHEN s.setdatabase = 0 THEN 'ALL' ELSE d.datname::text END AS db_scope, \
           cfg AS setting \
         FROM pg_catalog.pg_db_role_setting s \
         LEFT JOIN pg_catalog.pg_database d ON d.oid = s.setdatabase \
         CROSS JOIN LATERAL pg_catalog.unnest(s.setconfig) AS cfg \
        WHERE ( \
          s.setdatabase = 0 \
          OR s.setdatabase = ( \
            SELECT cur.oid FROM pg_catalog.pg_database cur \
             WHERE cur.datname = pg_catalog.current_database() \
          ) \
        ) \
          AND pg_catalog.lower(pg_catalog.split_part(cfg, '=', 1)) = 'session_replication_role' \
          AND pg_catalog.lower(pg_catalog.btrim(pg_catalog.split_part(cfg, '=', 2), E' \\t''\"')) = 'replica' \
        ORDER BY 1, 2, 3",
    )
    .fetch_all(&mut **tx)
    .await?;

    if !overrides.is_empty() {
        let summary: Vec<String> = overrides
            .iter()
            .map(|o| format!("role={} db={} ({})", o.role_scope, o.db_scope, o.setting))
            .collect();
        push_session_replication_finding(
            findings,
            format!(
                "database/role default setting sets `session_replication_role` to `replica` (disables audit triggers): {}",
                summary.join(", ")
            ),
        );
    }
    Ok(())
}

/// The roles besides the owner role that may hold `USAGE` on the audit schema and `SELECT` on
/// `changes`: `app_roles`, `reader_roles` and [`READER_ROLES`].
fn allowed_reader_roles(app_roles: &[String], reader_roles: &[String]) -> Vec<String> {
    let mut roles: Vec<String> = app_roles
        .iter()
        .chain(reader_roles)
        .cloned()
        .chain(READER_ROLES.iter().map(|r| (*r).to_owned()))
        .collect();
    roles.sort();
    roles.dedup();
    roles
}

async fn check_schema_security(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    owner_role: &str,
    allowed_roles: &[String],
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT pg_catalog.pg_get_userbyid(nspowner)::text \
           FROM pg_catalog.pg_namespace \
          WHERE nspname = $1",
    )
    .bind(audit_schema)
    .fetch_optional(&mut **tx)
    .await?;

    let Some(owner_name) = owner else {
        return Ok(());
    };

    if owner_name != owner_role {
        findings.push(Finding {
            kind: FindingKind::InvalidOwnership,
            severity: Severity::Error,
            table: None,
            object: audit_schema.to_owned(),
            detail: format!(
                "audit schema `{audit_schema}` is owned by `{owner_name}`, expected `{owner_role}`"
            ),
        });
    }

    let unsafe_grants: Vec<AclGrantRow> = sqlx::query_as(
        "SELECT \
           CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END AS grantee, \
           a.privilege_type::text AS privilege_type, \
           a.is_grantable \
         FROM pg_catalog.pg_namespace n \
         CROSS JOIN LATERAL pg_catalog.aclexplode( \
           COALESCE(n.nspacl, pg_catalog.acldefault('n', n.nspowner)) \
         ) AS a \
        WHERE n.nspname = $1 \
          AND a.grantee <> n.nspowner \
          AND (a.grantee = 0 OR a.privilege_type <> 'USAGE' OR a.is_grantable \
               OR pg_catalog.pg_get_userbyid(a.grantee) <> ALL ($2::text[]::pg_catalog.name[])) \
        ORDER BY 1, 2",
    )
    .bind(audit_schema)
    .bind(allowed_roles)
    .fetch_all(&mut **tx)
    .await?;

    push_unsafe_acl_finding(findings, None, audit_schema, "audit schema", &unsafe_grants);
    Ok(())
}

/// Reports objects Auditstream does not create in the audit schema, with their owners, and default
/// privileges that would apply to new objects in it or to the owner role. Privileges on the schema
/// and on Auditstream's own objects are checked by the other `check_*` functions.
async fn check_audit_schema_contents(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    owner_role: &str,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let unexpected_sql = format!(
        "SELECT q.object, q.owner_name FROM ({}) AS q ORDER BY 1",
        ddl::unexpected_objects_sql(
            "(SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = $1)",
            false,
            true,
        )
    );
    let unexpected: Vec<(String, Option<String>)> = sqlx::query_as(AssertSqlSafe(unexpected_sql))
        .bind(audit_schema)
        .fetch_all(&mut **tx)
        .await?;
    for (object, owner) in unexpected {
        let owner = owner.map_or_else(String::new, |owner| format!(", owned by `{owner}`,"));
        findings.push(Finding {
            kind: FindingKind::TamperedHistory,
            severity: Severity::Error,
            table: None,
            object: object.clone(),
            detail: format!(
                "audit schema `{audit_schema}` contains {object}{owner} which Auditstream does not create; drop it or move it to another schema"
            ),
        });
    }

    let default_acls: Vec<DefaultAclRow> = sqlx::query_as(
        "SELECT \
           pg_catalog.pg_get_userbyid(d.defaclrole)::text AS role_name, \
           COALESCE(n.nspname::text, '') AS schema_name, \
           CASE d.defaclobjtype WHEN 'r' THEN 'tables' WHEN 'S' THEN 'sequences' \
             WHEN 'f' THEN 'functions' WHEN 'T' THEN 'types' ELSE 'schemas' END AS object_type, \
           pg_catalog.string_agg( \
             CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END \
               || ' (' || a.privilege_type || ')', ', ' \
             ORDER BY a.grantee, a.privilege_type) AS grants \
         FROM pg_catalog.pg_default_acl d \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = d.defaclnamespace \
         CROSS JOIN LATERAL pg_catalog.aclexplode(d.defaclacl) AS a \
        WHERE n.nspname = $1 OR d.defaclrole = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $2) \
        GROUP BY 1, 2, 3 \
        ORDER BY 1, 2, 3",
    )
    .bind(audit_schema)
    .bind(owner_role)
    .fetch_all(&mut **tx)
    .await?;
    for row in default_acls {
        let scope = if row.schema_name.is_empty() {
            "in every schema".to_owned()
        } else {
            format!("in schema `{}`", row.schema_name)
        };
        findings.push(Finding {
            kind: FindingKind::UnsafePrivileges,
            severity: Severity::Error,
            table: None,
            object: audit_schema.to_owned(),
            detail: format!(
                "default privileges for role `{}` {scope} grant new {}: {}; Auditstream sets no default privileges, remove them with ALTER DEFAULT PRIVILEGES ... REVOKE",
                row.role_name, row.object_type, row.grants
            ),
        });
    }

    // Large objects belong to no schema. Auditstream creates none; the owner role or the role v0.1
    // shared between databases may own some, and that role cannot be dropped while it does.
    let large_objects: Vec<(String, bool, String)> = sqlx::query_as(
        "SELECT r.rolname::text, r.rolname = $1, \
                pg_catalog.string_agg(l.oid::text, ', ' ORDER BY l.oid) \
           FROM pg_catalog.pg_largeobject_metadata l \
           JOIN pg_catalog.pg_roles r ON r.oid = l.lomowner \
          WHERE r.rolname IN ($1, $2) \
          GROUP BY r.rolname \
          ORDER BY 1",
    )
    .bind(owner_role)
    .bind(ddl::V0_1_OWNER_ROLE)
    .fetch_all(&mut **tx)
    .await?;
    for (role_name, is_owner, oids) in large_objects {
        let (severity, why) = if is_owner {
            (
                Severity::Error,
                "whoever created them could act as the owner role",
            )
        } else {
            (
                Severity::Warning,
                "the owner role v0.1 shared between databases cannot be dropped while it owns them",
            )
        };
        findings.push(Finding {
            kind: FindingKind::UnsafePrivileges,
            severity,
            table: None,
            object: role_name.clone(),
            detail: format!(
                "role `{role_name}` owns large object(s) {oids} in this database, which Auditstream does not create; {why}. Remove them (SELECT lo_unlink(<oid>)) or give them another owner (ALTER LARGE OBJECT <oid> OWNER TO <role>)"
            ),
        });
    }

    Ok(())
}

async fn check_history_security(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    owner_role: &str,
    allowed_roles: &[String],
    findings: &mut Vec<Finding>,
) -> Result<bool, sqlx::Error> {
    check_parent_changes_security(tx, audit_schema, owner_role, allowed_roles, findings).await?;
    let has_foreign =
        check_child_partitions_security(tx, audit_schema, owner_role, findings).await?;
    check_identity_sequences_security(tx, audit_schema, owner_role, findings).await?;
    Ok(has_foreign)
}

async fn check_parent_changes_security(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    owner_role: &str,
    allowed_roles: &[String],
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let row: Option<OwnedObjectRow> = sqlx::query_as(
        "SELECT \
           c.oid::bigint AS oid, \
           n.nspname AS schema_name, \
           c.relname AS object_name, \
           pg_catalog.pg_get_userbyid(c.relowner)::text AS owner_name \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
        WHERE n.nspname = $1 \
          AND c.relname = 'changes' \
          AND c.relkind IN ('r', 'p')",
    )
    .bind(audit_schema)
    .fetch_optional(&mut **tx)
    .await?;

    let Some(parent) = row else {
        return Ok(());
    };
    let object = format!("{}.{}", parent.schema_name, parent.object_name);
    if parent.owner_name != owner_role {
        findings.push(Finding {
            kind: FindingKind::InvalidOwnership,
            severity: Severity::Error,
            table: Some(object.clone()),
            object: object.clone(),
            detail: format!(
                "history table `{object}` is owned by `{}`, expected `{owner_role}`",
                parent.owner_name
            ),
        });
    }

    let unsafe_grants: Vec<AclGrantRow> = sqlx::query_as(
        "SELECT grantee, privilege_type, is_grantable FROM ( \
           SELECT \
             CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END AS grantee, \
             a.privilege_type::text AS privilege_type, \
             a.is_grantable \
           FROM pg_catalog.pg_class c \
           CROSS JOIN LATERAL pg_catalog.aclexplode( \
             COALESCE(c.relacl, pg_catalog.acldefault('r', c.relowner)) \
           ) AS a \
          WHERE c.oid = $1::pg_catalog.oid \
            AND a.grantee <> c.relowner \
            AND (a.grantee = 0 OR a.privilege_type <> 'SELECT' OR a.is_grantable \
                 OR pg_catalog.pg_get_userbyid(a.grantee) <> ALL ($2::text[]::pg_catalog.name[])) \
           UNION ALL \
           SELECT \
             CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END AS grantee, \
             a.privilege_type::text || ' (' || att.attname || ')' AS privilege_type, \
             a.is_grantable \
           FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_attribute att \
             ON att.attrelid = c.oid \
            AND att.attnum > 0 \
            AND NOT att.attisdropped \
            AND att.attacl IS NOT NULL \
           CROSS JOIN LATERAL pg_catalog.aclexplode(att.attacl) AS a \
          WHERE c.oid = $1::pg_catalog.oid \
            AND a.grantee <> c.relowner \
         ) AS all_unsafe \
         ORDER BY 1, 2",
    )
    .bind(parent.oid)
    .bind(allowed_roles)
    .fetch_all(&mut **tx)
    .await?;

    push_unsafe_acl_finding(
        findings,
        Some(object.clone()),
        &object,
        "history table",
        &unsafe_grants,
    );
    Ok(())
}

async fn check_child_partitions_security(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    owner_role: &str,
    findings: &mut Vec<Finding>,
) -> Result<bool, sqlx::Error> {
    let children: Vec<ChildPartitionRow> = sqlx::query_as(
        "WITH RECURSIVE tree(relid) AS ( \
           SELECT i.inhrelid \
             FROM pg_catalog.pg_inherits i \
             JOIN pg_catalog.pg_class parent ON parent.oid = i.inhparent \
             JOIN pg_catalog.pg_namespace pn ON pn.oid = parent.relnamespace \
            WHERE pn.nspname = $1 \
              AND parent.relname = 'changes' \
           UNION \
           SELECT i.inhrelid \
             FROM tree \
             JOIN pg_catalog.pg_inherits i ON i.inhparent = tree.relid \
         ) \
         SELECT \
           c.oid::bigint AS oid, \
           cn.nspname AS schema_name, \
           c.relname AS object_name, \
           pg_catalog.pg_get_userbyid(c.relowner)::text AS owner_name, \
           c.relkind::text AS relkind \
         FROM tree \
         JOIN pg_catalog.pg_class c ON c.oid = tree.relid \
         JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace \
        ORDER BY cn.nspname, c.relname",
    )
    .bind(audit_schema)
    .fetch_all(&mut **tx)
    .await?;

    let mut has_foreign = false;
    for child in children {
        let object = format!("{}.{}", child.schema_name, child.object_name);
        if child.relkind == "f" {
            has_foreign = true;
        }
        if child.relkind != "r" {
            findings.push(Finding {
                kind: FindingKind::Outdated,
                severity: Severity::Error,
                table: Some(object.clone()),
                object: object.clone(),
                detail: format!(
                    "history partition `{object}` has relkind '{}', expected regular table ('r')",
                    child.relkind
                ),
            });
        }
        if child.owner_name != owner_role {
            findings.push(Finding {
                kind: FindingKind::InvalidOwnership,
                severity: Severity::Error,
                table: Some(object.clone()),
                object: object.clone(),
                detail: format!(
                    "history partition `{object}` is owned by `{}`, expected `{owner_role}`",
                    child.owner_name
                ),
            });
        }

        let unsafe_grants: Vec<AclGrantRow> = sqlx::query_as(
            "SELECT grantee, privilege_type, is_grantable FROM ( \
               SELECT \
                 CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END AS grantee, \
                 a.privilege_type::text AS privilege_type, \
                 a.is_grantable \
               FROM pg_catalog.pg_class c \
               CROSS JOIN LATERAL pg_catalog.aclexplode( \
                 COALESCE(c.relacl, pg_catalog.acldefault('r', c.relowner)) \
               ) AS a \
              WHERE c.oid = $1::pg_catalog.oid \
                AND a.grantee <> c.relowner \
               UNION ALL \
               SELECT \
                 CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END AS grantee, \
                 a.privilege_type::text || ' (' || att.attname || ')' AS privilege_type, \
                 a.is_grantable \
               FROM pg_catalog.pg_class c \
               JOIN pg_catalog.pg_attribute att \
                 ON att.attrelid = c.oid \
                AND att.attnum > 0 \
                AND NOT att.attisdropped \
                AND att.attacl IS NOT NULL \
               CROSS JOIN LATERAL pg_catalog.aclexplode(att.attacl) AS a \
              WHERE c.oid = $1::pg_catalog.oid \
                AND a.grantee <> c.relowner \
             ) AS all_unsafe \
             ORDER BY 1, 2",
        )
        .bind(child.oid)
        .fetch_all(&mut **tx)
        .await?;

        push_unsafe_acl_finding(
            findings,
            Some(object.clone()),
            &object,
            "history partition",
            &unsafe_grants,
        );
    }

    Ok(has_foreign)
}

async fn check_identity_sequences_security(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    owner_role: &str,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let sequences: Vec<OwnedObjectRow> = sqlx::query_as(
        "SELECT \
           s.oid::bigint AS oid, \
           sn.nspname AS schema_name, \
           s.relname AS object_name, \
           pg_catalog.pg_get_userbyid(s.relowner)::text AS owner_name \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_depend d \
           ON d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass \
          AND d.refobjid = c.oid \
          AND d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass \
          AND d.deptype IN ('a', 'i') \
         JOIN pg_catalog.pg_class s ON s.oid = d.objid AND s.relkind = 'S' \
         JOIN pg_catalog.pg_namespace sn ON sn.oid = s.relnamespace \
        WHERE n.nspname = $1 \
          AND c.relname = 'changes' \
        ORDER BY sn.nspname, s.relname",
    )
    .bind(audit_schema)
    .fetch_all(&mut **tx)
    .await?;

    for seq in sequences {
        let object = format!("{}.{}", seq.schema_name, seq.object_name);
        if seq.owner_name != owner_role {
            findings.push(Finding {
                kind: FindingKind::InvalidOwnership,
                severity: Severity::Error,
                table: None,
                object: object.clone(),
                detail: format!(
                    "history identity sequence `{object}` is owned by `{}`, expected `{owner_role}`",
                    seq.owner_name
                ),
            });
        }

        let unsafe_grants: Vec<AclGrantRow> = sqlx::query_as(
            "SELECT \
               CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END AS grantee, \
               a.privilege_type::text AS privilege_type, \
               a.is_grantable \
             FROM pg_catalog.pg_class s \
             CROSS JOIN LATERAL pg_catalog.aclexplode( \
               COALESCE(s.relacl, pg_catalog.acldefault('s', s.relowner)) \
             ) AS a \
            WHERE s.oid = $1::pg_catalog.oid \
              AND a.grantee <> s.relowner \
            ORDER BY 1, 2",
        )
        .bind(seq.oid)
        .fetch_all(&mut **tx)
        .await?;

        push_unsafe_acl_finding(
            findings,
            None,
            &object,
            "history identity sequence",
            &unsafe_grants,
        );
    }

    Ok(())
}

async fn check_history_tampering(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    owner_role: &str,
    app_roles: &[String],
    reader_roles: &[String],
    findings: &mut Vec<Finding>,
) -> Result<Option<crate::rls::ExportRlsStatus>, sqlx::Error> {
    check_history_triggers_and_rules(tx, audit_schema, findings).await?;
    check_history_rls(
        tx,
        audit_schema,
        owner_role,
        app_roles,
        reader_roles,
        findings,
    )
    .await
}

async fn check_history_triggers_and_rules(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let rows: Vec<HistoryTamperRow> = sqlx::query_as(with_history_tree!(
        "SELECT \
           cn.nspname::text AS schema, \
           c.relname::text AS table, \
           t.tgname::text AS object, \
           'trigger'::text AS kind \
         FROM tree \
         JOIN pg_catalog.pg_class c ON c.oid = tree.relid \
         JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace \
         JOIN pg_catalog.pg_trigger t ON t.tgrelid = c.oid \
        WHERE t.tgparentid = 0 \
         UNION ALL \
         SELECT \
           cn.nspname::text AS schema, \
           c.relname::text AS table, \
           r.rulename::text AS object, \
           'rule'::text AS kind \
         FROM tree \
         JOIN pg_catalog.pg_class c ON c.oid = tree.relid \
         JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace \
         JOIN pg_catalog.pg_rewrite r ON r.ev_class = c.oid \
        WHERE r.rulename <> '_RETURN' \
        ORDER BY 1, 2, 4, 3"
    ))
    .bind(audit_schema)
    .fetch_all(&mut **tx)
    .await?;

    for row in rows {
        let fq_rel = format!("{}.{}", row.schema, row.table);
        let detail = if row.kind == "trigger" {
            format!(
                "unexpected trigger `{}` on history table `{fq_rel}` can alter or drop audit rows",
                row.object
            )
        } else {
            format!(
                "unexpected rewrite rule `{}` on history table `{fq_rel}` can suppress or alter audit rows",
                row.object
            )
        };
        findings.push(Finding {
            kind: FindingKind::TamperedHistory,
            severity: Severity::Error,
            table: Some(fq_rel.clone()),
            object: format!("{fq_rel}.{}", row.object),
            detail,
        });
    }
    Ok(())
}

/// Scans history-tree RLS metadata, emitting [`FindingKind::ForcedRls`] on parent/child relations
/// with `FORCE ROW LEVEL SECURITY` and [`FindingKind::TamperedHistory`] on child partitions that
/// carry explicit `pg_policy` entries. Bare non-forced child `ENABLE ROW LEVEL SECURITY` (with 0
/// policies) is intentionally permitted as optional defense-in-depth against direct child queries.
fn collect_history_rls_row_findings(
    audit_schema: &str,
    owner_role: &str,
    rows: &[HistoryRlsRow],
    findings: &mut Vec<Finding>,
) -> Option<i64> {
    let mut parent_rls_owner = None;
    for row in rows {
        let fq_rel = format!("{}.{}", row.schema_name, row.table_name);
        if row.relforcerowsecurity {
            let label = if row.is_parent { "table" } else { "partition" };
            findings.push(Finding {
                kind: FindingKind::ForcedRls,
                severity: Severity::Error,
                table: Some(fq_rel.clone()),
                object: fq_rel.clone(),
                detail: format!(
                    "FORCE ROW LEVEL SECURITY is enabled on history {label} `{fq_rel}` (breaks `{owner_role}` trigger writes and partition maintenance)"
                ),
            });
        }
        if !row.is_parent && row.policy_count > 0 {
            findings.push(Finding {
                kind: FindingKind::TamperedHistory,
                severity: Severity::Error,
                table: Some(fq_rel.clone()),
                object: fq_rel,
                detail: format!(
                    "unexpected Row-Level Security policy on history partition `{}.{}` ({} RLS policy/policies); attach RLS policies only to `{audit_schema}.changes`",
                    row.schema_name, row.table_name, row.policy_count
                ),
            });
        }
        if row.is_parent && row.relrowsecurity {
            parent_rls_owner = Some(row.relowner);
        }
    }
    parent_rls_owner
}

async fn check_history_rls(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    owner_role: &str,
    app_roles: &[String],
    reader_roles: &[String],
    findings: &mut Vec<Finding>,
) -> Result<Option<crate::rls::ExportRlsStatus>, sqlx::Error> {
    let rows: Vec<HistoryRlsRow> = sqlx::query_as(with_history_tree!(
        "SELECT \
           cn.nspname AS schema_name, \
           c.relname AS table_name, \
           (cn.nspname = $1 AND c.relname = 'changes') AS is_parent, \
           c.relowner::bigint AS relowner, \
           c.relrowsecurity, \
           c.relforcerowsecurity, \
           (SELECT pg_catalog.count(*)::bigint FROM pg_catalog.pg_policy pol WHERE pol.polrelid = c.oid) AS policy_count \
         FROM tree \
         JOIN pg_catalog.pg_class c ON c.oid = tree.relid \
         JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace \
        WHERE c.relrowsecurity \
           OR c.relforcerowsecurity \
           OR EXISTS (SELECT 1 FROM pg_catalog.pg_policy pol WHERE pol.polrelid = c.oid) \
        ORDER BY is_parent DESC, cn.nspname, c.relname"
    ))
    .bind(audit_schema)
    .fetch_all(&mut **tx)
    .await?;

    let Some(table_owner_oid) =
        collect_history_rls_row_findings(audit_schema, owner_role, &rows, findings)
    else {
        return Ok(None);
    };

    let inspection = crate::rls::inspect_parent_rls_on_conn(tx, audit_schema).await?;
    let parent_fq = format!("{audit_schema}.changes");
    if !inspection.has_any_permissive_select_policy {
        findings.push(Finding {
            kind: FindingKind::RlsWithoutSelectPolicy,
            severity: Severity::Error,
            table: Some(parent_fq.clone()),
            object: parent_fq.clone(),
            detail: format!(
                "Row-Level Security is enabled on `{parent_fq}` with zero PERMISSIVE SELECT policies (non-owner reads silently return 0 rows)"
            ),
        });
    }

    check_rls_bypassed_by_app_roles(
        tx,
        &parent_fq,
        owner_role,
        table_owner_oid,
        app_roles,
        "app role",
        findings,
    )
    .await?;
    let readers: Vec<String> = reader_roles
        .iter()
        .filter(|r| !app_roles.contains(r))
        .cloned()
        .collect();
    check_rls_bypassed_by_app_roles(
        tx,
        &parent_fq,
        owner_role,
        table_owner_oid,
        &readers,
        "reader role",
        findings,
    )
    .await?;

    Ok((!inspection.status.safe_for_catalog_probe()).then_some(inspection.status))
}

/// Reports the configured roles (`label` names their list) that bypass Row-Level Security.
async fn check_rls_bypassed_by_app_roles(
    tx: &mut Transaction<'_, Postgres>,
    parent_fq: &str,
    owner_role: &str,
    table_owner_oid: i64,
    app_roles: &[String],
    label: &str,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let roles: Vec<&str> = app_roles
        .iter()
        .map(String::as_str)
        .filter(|role| !role.is_empty())
        .collect();
    if roles.is_empty() {
        return Ok(());
    }

    let server_version_num: i32 =
        sqlx::query_scalar("SELECT pg_catalog.current_setting('server_version_num')::int")
            .fetch_one(&mut **tx)
            .await?;
    // `SUPERUSER` and `BYPASSRLS` are never inherited in PostgreSQL; a role can only use them via
    // `SET ROLE` (`'SET'` privilege on PG 16+, `'MEMBER'` on PG 15).
    let set_role_priv = if server_version_num >= 160_000 {
        "SET"
    } else {
        "MEMBER"
    };

    let rows: Vec<AppRoleBypassRow> = sqlx::query_as(
        "SELECT \
           r.rolname::text AS rolname, \
           r.rolsuper, \
           r.rolbypassrls, \
           (NOT r.rolsuper AND EXISTS ( \
             SELECT 1 FROM pg_catalog.pg_roles g \
              WHERE g.oid <> r.oid \
                AND g.rolsuper \
                AND pg_catalog.pg_has_role(r.oid, g.oid, $4) \
           )) AS can_set_superuser, \
           (NOT r.rolsuper AND EXISTS ( \
             SELECT 1 FROM pg_catalog.pg_roles g \
              WHERE g.oid <> r.oid \
                AND g.rolbypassrls \
                AND pg_catalog.pg_has_role(r.oid, g.oid, $4) \
           )) AS can_set_bypassrls, \
           (NOT r.rolsuper AND COALESCE( \
             (SELECT pg_catalog.pg_has_role(r.oid, o.oid, 'MEMBER') \
                FROM pg_catalog.pg_roles o \
               WHERE o.rolname = $2), \
             false \
           )) AS in_auditstream_owner, \
           (NOT r.rolsuper AND pg_catalog.pg_has_role(r.oid, $3::pg_catalog.oid, 'MEMBER')) \
             AS in_table_owner \
         FROM pg_catalog.pg_roles r \
        WHERE r.rolname = ANY($1) \
        ORDER BY r.rolname ASC",
    )
    .bind(&roles)
    .bind(owner_role)
    .bind(table_owner_oid)
    .bind(set_role_priv)
    .fetch_all(&mut **tx)
    .await?;

    for row in rows {
        let reasons = rls_bypass_reasons(&row);
        if !reasons.is_empty() {
            findings.push(Finding {
                kind: FindingKind::RlsBypassedByAppRole,
                severity: Severity::Warning,
                table: Some(parent_fq.to_owned()),
                object: row.rolname.clone(),
                detail: format!(
                    "configured {label} `{}` bypasses Row-Level Security on `{parent_fq}` ({})",
                    row.rolname,
                    reasons.join(", ")
                ),
            });
        }
    }
    Ok(())
}

fn rls_bypass_reasons(row: &AppRoleBypassRow) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if row.rolsuper {
        reasons.push("SUPERUSER");
    } else if row.can_set_superuser {
        reasons.push("member of SUPERUSER role");
    }
    if row.rolbypassrls {
        reasons.push("BYPASSRLS");
    } else if row.can_set_bypassrls {
        reasons.push("member of BYPASSRLS role");
    }
    if row.in_auditstream_owner {
        reasons.push("member of the owner role");
    } else if row.in_table_owner {
        reasons.push("member of history table owner");
    }
    reasons
}

async fn check_history_indexes(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let expected_names: Vec<&str> = EXPECTED_HISTORY_INDEXES.iter().map(|i| i.name).collect();
    let rows: Vec<HistoryIndexRow> = sqlx::query_as(
        "SELECT \
           ic.relname AS index_name, \
           am.amname AS access_method, \
           i.indisvalid, \
           i.indisready, \
           i.indisprimary, \
           i.indisunique, \
           i.indnatts <> i.indnkeyatts AS has_include_columns, \
           EXISTS ( \
             SELECT 1 FROM pg_catalog.unnest(i.indoption::pg_catalog.int2[]) AS opt \
              WHERE opt <> 0 \
           ) AS has_nondefault_options, \
           EXISTS ( \
             SELECT 1 FROM pg_catalog.unnest(i.indclass::pg_catalog.oid[]) AS cls \
             JOIN pg_catalog.pg_opclass oc ON oc.oid = cls \
              WHERE NOT oc.opcdefault \
           ) AS has_nondefault_opclass, \
           COALESCE( \
             ( \
               SELECT pg_catalog.array_agg( \
                 CASE \
                   WHEN k.attnum = 0 \
                     THEN pg_catalog.pg_get_indexdef(i.indexrelid, k.ord::int, true) \
                   ELSE COALESCE(a.attname::text, '<unknown>') \
                 END \
                 ORDER BY k.ord \
               ) \
               FROM pg_catalog.unnest(i.indkey::pg_catalog.int2[]) WITH ORDINALITY AS k(attnum, ord) \
               LEFT JOIN pg_catalog.pg_attribute a \
                 ON a.attrelid = i.indrelid \
                AND a.attnum = k.attnum \
                AND NOT a.attisdropped \
               WHERE k.ord <= i.indnkeyatts \
             ), \
             ARRAY[]::text[] \
           ) AS key_columns, \
           pg_catalog.pg_get_expr(i.indpred, i.indrelid) AS predicate \
         FROM pg_catalog.pg_index i \
         JOIN pg_catalog.pg_class tbl ON tbl.oid = i.indrelid \
         JOIN pg_catalog.pg_namespace tn ON tn.oid = tbl.relnamespace \
         JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
         JOIN pg_catalog.pg_namespace in_ns ON in_ns.oid = ic.relnamespace \
         JOIN pg_catalog.pg_am am ON am.oid = ic.relam \
        WHERE tn.nspname = $1 \
          AND tbl.relname = 'changes' \
          AND tbl.relkind IN ('r', 'p') \
          AND in_ns.nspname = $1 \
          AND (i.indisprimary OR ic.relname = ANY($2)) \
        ORDER BY ic.relname",
    )
    .bind(audit_schema)
    .bind(&expected_names)
    .fetch_all(&mut **tx)
    .await?;

    let history_table = format!("{audit_schema}.changes");
    let pk_row = rows.iter().find(|row| row.indisprimary);
    check_expected_history_index(
        pk_row,
        EXPECTED_HISTORY_PRIMARY_KEY,
        audit_schema,
        &history_table,
        findings,
    );

    let by_name: HashMap<&str, &HistoryIndexRow> = rows
        .iter()
        .map(|row| (row.index_name.as_str(), row))
        .collect();
    for expected in EXPECTED_HISTORY_INDEXES {
        check_expected_history_index(
            by_name.get(expected.name).copied(),
            expected,
            audit_schema,
            &history_table,
            findings,
        );
    }
    Ok(())
}

fn check_expected_history_index(
    actual: Option<&HistoryIndexRow>,
    expected: ExpectedHistoryIndex,
    audit_schema: &str,
    history_table: &str,
    findings: &mut Vec<Finding>,
) {
    let object = format!("{audit_schema}.{}", expected.name);
    let Some(actual) = actual else {
        findings.push(Finding {
            kind: FindingKind::Missing,
            severity: Severity::Error,
            table: Some(history_table.to_owned()),
            object: object.clone(),
            detail: format!("required history index `{object}` on `{history_table}` is missing"),
        });
        return;
    };

    let diffs = diff_history_index(actual, expected);
    if !diffs.is_empty() {
        findings.push(Finding {
            kind: FindingKind::Outdated,
            severity: Severity::Error,
            table: Some(history_table.to_owned()),
            object: object.clone(),
            detail: format!(
                "history index `{object}` on `{history_table}` is invalid or outdated: {}",
                diffs.join("; ")
            ),
        });
    }
}

fn diff_history_index(actual: &HistoryIndexRow, expected: ExpectedHistoryIndex) -> Vec<String> {
    let mut diffs = Vec::new();
    if !actual.indisvalid || !actual.indisready {
        diffs.push("index is invalid (not valid across all partitions)".to_owned());
    }
    if actual.access_method != expected.access_method {
        diffs.push(format!(
            "access method is `{}`, expected `{}`",
            actual.access_method, expected.access_method
        ));
    }
    let expected_cols: Vec<&str> = expected.key_columns.to_vec();
    let actual_cols: Vec<&str> = actual.key_columns.iter().map(String::as_str).collect();
    let same_key = actual_cols.len() == expected_cols.len()
        && actual_cols
            .iter()
            .zip(&expected_cols)
            .all(|(a, e)| normalize_index_key(a) == normalize_index_key(e));
    if !same_key {
        diffs.push(format!(
            "key columns are ({}), expected ({})",
            actual_cols.join(", "),
            expected_cols.join(", ")
        ));
    }
    let actual_pred = actual.predicate.as_deref().map(normalize_sql_predicate);
    let expected_pred = expected.predicate.map(normalize_sql_predicate);
    if actual_pred != expected_pred {
        diffs.push(format!(
            "predicate is {actual_pred:?}, expected {expected_pred:?}"
        ));
    }
    diff_history_index_flags(actual, expected.is_unique, &mut diffs);
    diffs
}

fn diff_history_index_flags(
    actual: &HistoryIndexRow,
    expected_unique: bool,
    diffs: &mut Vec<String>,
) {
    if actual.indisunique != expected_unique {
        diffs.push(if expected_unique {
            "index is missing UNIQUE constraint".to_owned()
        } else {
            "index is unexpectedly UNIQUE".to_owned()
        });
    }
    if actual.has_include_columns {
        diffs.push("index has unexpected INCLUDE columns".to_owned());
    }
    if actual.has_nondefault_options {
        diffs.push("index has non-default sort/nulls ordering".to_owned());
    }
    if actual.has_nondefault_opclass {
        diffs.push("index uses a non-default operator class".to_owned());
    }
}

/// Compares index keys as PostgreSQL versions print them: without spaces, parentheses, case or
/// `pg_catalog.` qualification.
fn normalize_index_key(raw: &str) -> String {
    raw.replace("pg_catalog.", "")
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '(' && *c != ')')
        .flat_map(char::to_lowercase)
        .collect()
}

fn normalize_sql_predicate(raw: &str) -> String {
    let mut trimmed = raw.trim();
    while has_outer_matching_parens(trimmed) {
        trimmed = trimmed[1..trimmed.len() - 1].trim();
    }
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn has_outer_matching_parens(expr: &str) -> bool {
    if !(expr.starts_with('(') && expr.ends_with(')')) {
        return false;
    }
    let mut depth: usize = 0;
    for (idx, ch) in expr.char_indices() {
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth = depth.saturating_sub(1);
            if depth == 0 && idx < expr.len() - 1 {
                return false;
            }
        }
    }
    depth == 0
}

fn format_acl_grants(grants: &[AclGrantRow]) -> String {
    grants
        .iter()
        .map(|g| {
            if g.is_grantable {
                format!("{} ({} WITH GRANT OPTION)", g.grantee, g.privilege_type)
            } else {
                format!("{} ({})", g.grantee, g.privilege_type)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn push_unsafe_acl_finding(
    findings: &mut Vec<Finding>,
    table: Option<String>,
    object: &str,
    label: &str,
    grants: &[AclGrantRow],
) {
    if grants.is_empty() {
        return;
    }
    findings.push(Finding {
        kind: FindingKind::UnsafePrivileges,
        severity: Severity::Error,
        table,
        object: object.to_owned(),
        detail: format!(
            "{label} `{object}` has unsafe non-owner privilege(s): {}",
            format_acl_grants(grants)
        ),
    });
}

async fn fetch_function_row(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    spec: &FunctionCheckSpec<'_>,
) -> Result<Option<ProcRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT \
           p.oid::bigint AS oid, \
           p.prosrc, \
           p.prosecdef, \
           p.proisstrict, \
           p.proleakproof, \
           p.provolatile::text AS provolatile, \
           p.proparallel::text AS proparallel, \
           p.prosupport::bigint AS prosupport, \
           l.lanname AS langname, \
           p.proconfig, \
           pg_catalog.pg_get_userbyid(p.proowner)::text AS owner_name, \
           tn.nspname::text AS rettype_schema, \
           t.typname::text AS rettype_name, \
           p.proretset, \
           p.pronargdefaults, \
           pg_catalog.pg_get_expr(p.proargdefaults, 0) AS arg_defaults, \
           COALESCE(p.proargnames, ARRAY[]::text[]) AS arg_names, \
           COALESCE( \
             ( \
               SELECT pg_catalog.array_agg(m::text ORDER BY u.ord) \
                 FROM pg_catalog.unnest(p.proargmodes) WITH ORDINALITY AS u(m, ord) \
             ), \
             ARRAY[]::text[] \
           ) AS arg_modes, \
           COALESCE( \
             ( \
               SELECT pg_catalog.array_agg(tn2.nspname::text || '.' || t2.typname::text ORDER BY k.ord) \
                 FROM pg_catalog.unnest(p.proallargtypes) WITH ORDINALITY AS k(typid, ord) \
                 JOIN pg_catalog.pg_type t2 ON t2.oid = k.typid \
                 JOIN pg_catalog.pg_namespace tn2 ON tn2.oid = t2.typnamespace \
             ), \
             ARRAY[]::text[] \
           ) AS all_arg_types \
         FROM pg_catalog.pg_proc p \
         JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
         JOIN pg_catalog.pg_language l ON l.oid = p.prolang \
         JOIN pg_catalog.pg_type t ON t.oid = p.prorettype \
         JOIN pg_catalog.pg_namespace tn ON tn.oid = t.typnamespace \
        WHERE n.nspname = $1 \
          AND p.proname = $2 \
          AND p.prokind = 'f' \
          AND p.pronargs = $3 \
          AND ( \
            $3 = 0 \
            OR p.proargtypes = (ARRAY[ \
              'pg_catalog.text'::pg_catalog.regtype::pg_catalog.oid, \
              'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid, \
              'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid \
            ])::pg_catalog.oidvector \
          )",
    )
    .bind(audit_schema)
    .bind(spec.name)
    .bind(spec.pronargs)
    .fetch_optional(&mut **tx)
    .await
}

async fn check_function(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    owner_role: &str,
    app_roles: &[String],
    spec: FunctionCheckSpec<'_>,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let object = if spec.pronargs == 0 {
        format!("{audit_schema}.{}()", spec.name)
    } else {
        format!("{audit_schema}.{}(text, jsonb, jsonb)", spec.name)
    };
    let Some(proc_row) = fetch_function_row(tx, audit_schema, &spec).await? else {
        findings.push(Finding {
            kind: FindingKind::Missing,
            severity: Severity::Error,
            table: None,
            object: object.clone(),
            detail: format!("function `{object}` is missing"),
        });
        return Ok(());
    };

    let diffs = diff_function_row(&proc_row, &spec);
    if !diffs.is_empty() {
        findings.push(Finding {
            kind: FindingKind::Outdated,
            severity: Severity::Error,
            table: None,
            object: object.clone(),
            detail: format!("function `{object}` is outdated: {}", diffs.join("; ")),
        });
    }

    if proc_row.owner_name != owner_role {
        findings.push(Finding {
            kind: FindingKind::InvalidOwnership,
            severity: Severity::Error,
            table: None,
            object: object.clone(),
            detail: format!(
                "function `{object}` is owned by `{}`, expected `{owner_role}`",
                proc_row.owner_name
            ),
        });
    }

    let execute_roles: &[String] = if spec.allow_non_owner_execute {
        app_roles
    } else {
        &[]
    };
    check_function_acls(tx, proc_row.oid, &object, execute_roles, findings).await?;

    Ok(())
}

/// Checks that the owner role may create the per-session temporary tables that `capture_move()`
/// uses to record row movement on partitioned tables (ADR-0011). Without the `TEMPORARY`
/// privilege on the database every write to an audited partitioned table fails.
async fn check_move_state(
    tx: &mut Transaction<'_, Postgres>,
    owner_role: &str,
    tables: &[TableTriggerSpec],
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let (needed, allowed, database): (bool, bool, String) = sqlx::query_as(
        "SELECT \
           $2 OR EXISTS ( \
             SELECT 1 FROM pg_catalog.pg_trigger t \
              WHERE t.tgname = 'zz_auditstream_move_begin' AND NOT t.tgisinternal \
           ), \
           CASE \
             WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_roles r WHERE r.rolname = $1) \
               THEN pg_catalog.has_database_privilege($1, pg_catalog.current_database(), 'TEMPORARY') \
             ELSE true \
           END, \
           pg_catalog.current_database()::text",
    )
    .bind(owner_role)
    .bind(tables.iter().any(|t| t.is_partitioned))
    .fetch_one(&mut **tx)
    .await?;
    if needed && !allowed {
        findings.push(Finding {
            kind: FindingKind::Missing,
            severity: Severity::Error,
            table: None,
            object: database.clone(),
            detail: format!(
                "owner role `{owner_role}` lacks the TEMPORARY privilege on database `{database}`, which audited partitioned tables need to record row movement; run `auditstream init` and apply the generated migration, or grant it"
            ),
        });
    }
    Ok(())
}

async fn check_unexpected_function_overloads(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let overloads: Vec<UnexpectedOverloadRow> = sqlx::query_as(
        "SELECT \
           p.proname::text AS proname, \
           pg_catalog.pg_get_function_identity_arguments(p.oid) AS identity_args \
         FROM pg_catalog.pg_proc p \
         JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
        WHERE n.nspname = $1 \
          AND p.proname IN ('resolve_actor', 'capture', 'capture_move', 'log_event') \
          AND NOT ( \
            p.prokind = 'f' \
            AND ( \
              (p.proname IN ('resolve_actor', 'capture', 'capture_move') AND p.pronargs = 0) \
              OR ( \
                p.proname = 'log_event' \
                AND p.pronargs = 3 \
                AND p.proargtypes = (ARRAY[ \
                  'pg_catalog.text'::pg_catalog.regtype::pg_catalog.oid, \
                  'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid, \
                  'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid \
                ])::pg_catalog.oidvector \
              ) \
            ) \
          ) \
        ORDER BY p.proname, 2",
    )
    .bind(audit_schema)
    .fetch_all(&mut **tx)
    .await?;

    for row in overloads {
        let object = format!("{audit_schema}.{}({})", row.proname, row.identity_args);
        findings.push(Finding {
            kind: FindingKind::TamperedHistory,
            severity: Severity::Error,
            table: None,
            object: object.clone(),
            detail: format!(
                "unexpected function overload `{object}` in audit schema `{audit_schema}` can shadow or disrupt Auditstream functions"
            ),
        });
    }
    Ok(())
}

fn diff_function_row(proc_row: &ProcRow, spec: &FunctionCheckSpec<'_>) -> Vec<String> {
    let mut diffs = Vec::new();
    if proc_row.prosrc.trim() != spec.expected_body.trim() {
        diffs.push("function body differs from generated SQL".to_owned());
    }
    if !proc_row.prosecdef {
        diffs.push("function is missing SECURITY DEFINER".to_owned());
    }
    if proc_row.langname != "plpgsql" {
        diffs.push("function language is not plpgsql".to_owned());
    }
    diff_function_attributes(proc_row, spec, &mut diffs);
    diff_function_signature(proc_row, spec, &mut diffs);
    diff_function_proconfig(proc_row.proconfig.as_deref(), &mut diffs);
    diffs
}

fn diff_function_attributes(
    proc_row: &ProcRow,
    spec: &FunctionCheckSpec<'_>,
    diffs: &mut Vec<String>,
) {
    if proc_row.proisstrict {
        diffs.push("function is STRICT (silently returns NULL on NULL arguments)".to_owned());
    }
    if proc_row.provolatile != spec.expected_volatile {
        diffs.push(format!(
            "volatility is `{}`, expected `{}`",
            proc_row.provolatile, spec.expected_volatile
        ));
    }
    if proc_row.proparallel != "u" {
        diffs.push(format!(
            "parallel safety is `{}`, expected `u` (PARALLEL UNSAFE)",
            proc_row.proparallel
        ));
    }
    if proc_row.proleakproof {
        diffs.push("function is unexpectedly LEAKPROOF".to_owned());
    }
    if proc_row.prosupport != 0 {
        diffs.push("function has an unexpected planner SUPPORT function".to_owned());
    }
}

fn diff_function_signature(
    proc_row: &ProcRow,
    spec: &FunctionCheckSpec<'_>,
    diffs: &mut Vec<String>,
) {
    if proc_row.rettype_schema != "pg_catalog"
        || proc_row.rettype_name != spec.expected_rettype
        || proc_row.proretset != spec.expected_retset
    {
        diffs.push(format!(
            "return type is {}{}.{}, expected {}pg_catalog.{}",
            if proc_row.proretset { "SETOF " } else { "" },
            proc_row.rettype_schema,
            proc_row.rettype_name,
            if spec.expected_retset { "SETOF " } else { "" },
            spec.expected_rettype
        ));
    }
    if proc_row.pronargdefaults != spec.expected_nargdefaults {
        diffs.push(format!(
            "default argument count is {}, expected {}",
            proc_row.pronargdefaults, spec.expected_nargdefaults
        ));
    }
    let actual_defaults = proc_row
        .arg_defaults
        .as_deref()
        .map(normalize_sql_predicate);
    let expected_defaults = spec.expected_arg_defaults.map(normalize_sql_predicate);
    if actual_defaults != expected_defaults {
        diffs.push(format!(
            "default argument expressions are {actual_defaults:?}, expected {expected_defaults:?}"
        ));
    }
    let arg_names: Vec<&str> = proc_row.arg_names.iter().map(String::as_str).collect();
    if arg_names != spec.expected_arg_names {
        diffs.push(format!(
            "parameter names are {arg_names:?}, expected {:?}",
            spec.expected_arg_names
        ));
    }
    let arg_modes: Vec<&str> = proc_row.arg_modes.iter().map(String::as_str).collect();
    if arg_modes != spec.expected_arg_modes {
        diffs.push(format!(
            "parameter modes are {arg_modes:?}, expected {:?}",
            spec.expected_arg_modes
        ));
    }
    let all_arg_types: Vec<&str> = proc_row.all_arg_types.iter().map(String::as_str).collect();
    if all_arg_types != spec.expected_all_arg_types {
        diffs.push(format!(
            "parameter types are {all_arg_types:?}, expected {:?}",
            spec.expected_all_arg_types
        ));
    }
}

fn diff_function_proconfig(proconfig: Option<&[String]>, diffs: &mut Vec<String>) {
    let entries = proconfig.unwrap_or(&[]);
    let has_expected_search_path = entries.iter().any(|entry| entry == EXPECTED_SEARCH_PATH);
    if !has_expected_search_path {
        diffs.push("function is missing `SET search_path = pg_catalog, pg_temp`".to_owned());
    }
    let unexpected: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.as_str() != EXPECTED_SEARCH_PATH)
        .map(String::as_str)
        .collect();
    if !unexpected.is_empty() {
        diffs.push(format!(
            "function has unexpected configuration parameter(s): {}",
            unexpected.join(", ")
        ));
    }
}

/// Reports every privilege on the function `proc_oid` other than the owner's and `EXECUTE` for
/// `execute_roles`.
async fn check_function_acls(
    tx: &mut Transaction<'_, Postgres>,
    proc_oid: i64,
    object: &str,
    execute_roles: &[String],
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let unsafe_grants: Vec<AclGrantRow> = sqlx::query_as(
        "SELECT \
           CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END AS grantee, \
           a.privilege_type::text AS privilege_type, \
           a.is_grantable \
         FROM pg_catalog.pg_proc p \
         CROSS JOIN LATERAL pg_catalog.aclexplode( \
           COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner)) \
         ) AS a \
        WHERE p.oid = $1::pg_catalog.oid \
          AND a.grantee <> p.proowner \
          AND (a.grantee = 0 OR a.is_grantable \
               OR pg_catalog.pg_get_userbyid(a.grantee) <> ALL ($2::text[]::pg_catalog.name[])) \
        ORDER BY 1, 2",
    )
    .bind(proc_oid)
    .bind(execute_roles)
    .fetch_all(&mut **tx)
    .await?;

    push_unsafe_acl_finding(findings, None, object, "function", &unsafe_grants);
    Ok(())
}

#[derive(Debug, FromRow)]
struct MissingAppRolePrivilegeRow {
    role_name: String,
    is_app: bool,
    missing: Vec<String>,
}

/// Lists, as [`Severity::Info`], configured application and reader roles that exist but lack a
/// privilege the generated migration grants them (`USAGE` on the audit schema, `SELECT` on
/// `changes`, and for application roles `EXECUTE` on `log_event()`), for example before the
/// migration runs again after `capture.app_roles` or `capture.reader_roles` changed.
async fn check_app_role_privileges(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    app_roles: &[String],
    reader_roles: &[String],
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    if app_roles.is_empty() && reader_roles.is_empty() {
        return Ok(());
    }
    let rows: Vec<MissingAppRolePrivilegeRow> = sqlx::query_as(
        "WITH ns AS (SELECT n.oid, n.nspacl, n.nspowner FROM pg_catalog.pg_namespace n WHERE n.nspname = $1), \
              tbl AS (SELECT c.oid, c.relacl, c.relowner FROM pg_catalog.pg_class c \
                       WHERE c.relnamespace = (SELECT oid FROM ns) AND c.relname = 'changes' AND c.relkind IN ('r', 'p')), \
              fn AS (SELECT p.oid, p.proacl, p.proowner FROM pg_catalog.pg_proc p \
                      WHERE p.pronamespace = (SELECT oid FROM ns) AND p.proname = 'log_event' AND p.prokind = 'f' \
                        AND p.proargtypes = (ARRAY[ \
                          'pg_catalog.text'::pg_catalog.regtype::pg_catalog.oid, \
                          'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid, \
                          'pg_catalog.jsonb'::pg_catalog.regtype::pg_catalog.oid \
                        ])::pg_catalog.oidvector) \
         SELECT r.rolname::text AS role_name, \
                r.rolname = ANY ($2::text[]::pg_catalog.name[]) AS is_app, \
                pg_catalog.array_remove(ARRAY[ \
                  CASE WHEN EXISTS (SELECT 1 FROM ns) AND NOT EXISTS ( \
                    SELECT 1 FROM ns CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(ns.nspacl, pg_catalog.acldefault('n', ns.nspowner))) AS a \
                     WHERE a.grantee = r.oid AND a.privilege_type = 'USAGE') THEN 'USAGE on the audit schema' END, \
                  CASE WHEN EXISTS (SELECT 1 FROM tbl) AND NOT EXISTS ( \
                    SELECT 1 FROM tbl CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(tbl.relacl, pg_catalog.acldefault('r', tbl.relowner))) AS a \
                     WHERE a.grantee = r.oid AND a.privilege_type = 'SELECT') THEN 'SELECT on changes' END, \
                  CASE WHEN r.rolname = ANY ($2::text[]::pg_catalog.name[]) AND EXISTS (SELECT 1 FROM fn) AND NOT EXISTS ( \
                    SELECT 1 FROM fn CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(fn.proacl, pg_catalog.acldefault('f', fn.proowner))) AS a \
                     WHERE a.grantee = r.oid AND a.privilege_type = 'EXECUTE') THEN 'EXECUTE on log_event()' END \
                ], NULL) AS missing \
           FROM pg_catalog.pg_roles r \
          WHERE r.rolname = ANY (($2::text[] || $3::text[])::pg_catalog.name[]) \
            AND NOT r.rolsuper \
          ORDER BY 1",
    )
    .bind(audit_schema)
    .bind(app_roles)
    .bind(reader_roles)
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        if row.missing.is_empty() {
            continue;
        }
        findings.push(Finding {
            kind: FindingKind::Outdated,
            severity: Severity::Info,
            table: None,
            object: row.role_name.clone(),
            detail: format!(
                "configured {} role `{}` lacks {} that the migration grants it",
                if row.is_app { "app" } else { "reader" },
                row.role_name,
                row.missing.join(", ")
            ),
        });
    }
    Ok(())
}

#[derive(Debug, FromRow)]
struct AppRoleIsolationRow {
    role_name: String,
    superuser: bool,
    createrole: bool,
    in_owner_role: bool,
    owned_tables: Vec<String>,
}

/// Reports application roles that can change the history or stop its capture: superusers, roles
/// with `CREATEROLE`, owners of audited tables (who can disable the triggers) and members of the
/// owner role, directly or through a role they belong to.
async fn check_app_role_isolation(
    tx: &mut Transaction<'_, Postgres>,
    owner_role: &str,
    app_roles: &[String],
    tables: &[TableTriggerSpec],
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    if app_roles.is_empty() {
        return Ok(());
    }
    let schemas: Vec<&str> = tables.iter().map(|spec| spec.schema.as_str()).collect();
    let names: Vec<&str> = tables.iter().map(|spec| spec.table.as_str()).collect();
    // `MEMBER` covers INHERIT, SET and ADMIN memberships, also indirect ones. It is true for every
    // role when the role is a superuser, so the other columns exclude superusers.
    let rows: Vec<AppRoleIsolationRow> = sqlx::query_as(
        "SELECT r.rolname::text AS role_name, \
                EXISTS (SELECT 1 FROM pg_catalog.pg_roles g \
                         WHERE g.rolsuper AND pg_catalog.pg_has_role(r.oid, g.oid, 'MEMBER')) AS superuser, \
                NOT r.rolsuper AND EXISTS (SELECT 1 FROM pg_catalog.pg_roles g \
                         WHERE g.rolcreaterole AND NOT g.rolsuper \
                           AND pg_catalog.pg_has_role(r.oid, g.oid, 'MEMBER')) AS createrole, \
                NOT r.rolsuper AND EXISTS (SELECT 1 FROM pg_catalog.pg_roles o \
                         WHERE o.rolname = $2 \
                           AND pg_catalog.pg_has_role(r.oid, o.oid, 'MEMBER')) AS in_owner_role, \
                CASE WHEN r.rolsuper THEN ARRAY[]::text[] ELSE ARRAY( \
                  SELECT pg_catalog.format('%I.%I', n.nspname, c.relname) \
                    FROM ROWS FROM (pg_catalog.unnest($3::text[]), pg_catalog.unnest($4::text[])) AS t(nspname, relname) \
                    JOIN pg_catalog.pg_namespace n ON n.nspname = t.nspname::pg_catalog.name \
                    JOIN pg_catalog.pg_class c ON c.relnamespace = n.oid AND c.relname = t.relname::pg_catalog.name \
                   WHERE pg_catalog.pg_has_role(r.oid, c.relowner, 'MEMBER') \
                   ORDER BY 1) END AS owned_tables \
           FROM pg_catalog.pg_roles r \
          WHERE r.rolname = ANY ($1::text[]::pg_catalog.name[]) \
          ORDER BY 1",
    )
    .bind(app_roles)
    .bind(owner_role)
    .bind(schemas)
    .bind(names)
    .fetch_all(&mut **tx)
    .await?;

    for row in rows {
        let mut reasons = Vec::new();
        if row.superuser {
            reasons.push("is a superuser or a member of one".to_owned());
        }
        if row.createrole {
            reasons.push("has CREATEROLE or is a member of a role with it".to_owned());
        }
        if row.in_owner_role {
            reasons.push(format!("is a member of the owner role `{owner_role}`"));
        }
        if !row.owned_tables.is_empty() {
            reasons.push(format!(
                "owns, or is a member of the owner of, {}",
                row.owned_tables.join(", ")
            ));
        }
        if !reasons.is_empty() {
            findings.push(Finding {
                kind: FindingKind::UnsafePrivileges,
                severity: Severity::Error,
                table: None,
                object: row.role_name.clone(),
                detail: format!(
                    "app role `{}` can change the history or stop its capture: it {}",
                    row.role_name,
                    reasons.join(" and ")
                ),
            });
        }
    }
    Ok(())
}

#[derive(Debug, FromRow)]
struct HistoryDefinitionRow {
    code: String,
    object: String,
    issue: String,
    structural: bool,
    on_parent: bool,
}

/// Compares the history tables with the definition Auditstream creates
/// ([`ddl::history_definition_issues_sql`]). Differences that migrations reset are `outdated`
/// (a `warning` for storage settings and `REPLICA IDENTITY`); differences that stop the migration are
/// `tampered_history`. Triggers, rules, policies on partitions, `FORCE ROW LEVEL SECURITY` and
/// the primary key are reported by the other checks.
async fn check_history_definition(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let prev_path: String = sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
        .fetch_one(&mut **tx)
        .await?;
    sqlx::query("SELECT pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true)")
        .execute(&mut **tx)
        .await?;
    let sql = format!(
        "SELECT x.code, x.object, x.issue, x.structural, x.on_parent FROM ({}) AS x \
          WHERE x.code NOT IN ('force_rls', 'child_policy', 'trigger', 'rule', 'primary_key') \
          ORDER BY x.object, x.issue",
        ddl::history_definition_issues_sql(
            "(SELECT oid FROM pg_catalog.pg_namespace WHERE nspname = $1)"
        )
    );
    let rows: Result<Vec<HistoryDefinitionRow>, sqlx::Error> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(audit_schema)
        .fetch_all(&mut **tx)
        .await;
    sqlx::query("SELECT pg_catalog.set_config('search_path', $1, true)")
        .bind(&prev_path)
        .execute(&mut **tx)
        .await?;
    let rows = rows?;
    // A difference a partition shares with `changes` is reported once, on `changes`.
    let mut on_partitions: HashMap<(&str, &str), usize> = HashMap::new();
    let parent_issues: HashSet<(&str, &str)> = rows
        .iter()
        .filter(|r| r.on_parent)
        .map(|r| (r.code.as_str(), r.issue.as_str()))
        .collect();
    for row in rows.iter().filter(|r| !r.on_parent) {
        let key = (row.code.as_str(), row.issue.as_str());
        if parent_issues.contains(&key) {
            *on_partitions.entry(key).or_default() += 1;
        }
    }
    let mut reported = Vec::new();
    for row in &rows {
        let key = (row.code.as_str(), row.issue.as_str());
        if !row.on_parent && parent_issues.contains(&key) {
            continue;
        }
        let also = match on_partitions.get(&key) {
            Some(1) => " (also on 1 partition)".to_owned(),
            Some(n) => format!(" (also on {n} partitions)"),
            None => String::new(),
        };
        reported.push((row, also));
    }
    for (row, also) in reported {
        let table = (!row.object.starts_with("schema ")).then(|| row.object.clone());
        let (kind, severity) = if row.structural {
            (FindingKind::TamperedHistory, Severity::Error)
        } else if matches!(
            row.code.as_str(),
            "reloptions" | "storage" | "replica_identity"
        ) {
            (FindingKind::Outdated, Severity::Warning)
        } else {
            (FindingKind::Outdated, Severity::Error)
        };
        let detail = if row.structural {
            format!(
                "`{}` {}{also}; Auditstream does not create this, and its migration stops until it is removed",
                row.object, row.issue
            )
        } else {
            format!(
                "`{}` {}{also}; the migration resets this to the generated definition",
                row.object, row.issue
            )
        };
        findings.push(Finding {
            kind,
            severity,
            table,
            object: row.object.clone(),
            detail,
        });
    }
    Ok(())
}

#[derive(Debug, FromRow)]
struct HistoryPolicyRow {
    policy_name: String,
    permissive: String,
    command: String,
    roles: String,
    using_expr: Option<String>,
    check_expr: Option<String>,
}

/// Lists every Row-Level Security policy on `changes` as [`Severity::Info`] for review.
async fn check_history_policies(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let rows: Vec<HistoryPolicyRow> = sqlx::query_as(
        "SELECT pol.polname::text AS policy_name, \
                CASE WHEN pol.polpermissive THEN 'PERMISSIVE' ELSE 'RESTRICTIVE' END AS permissive, \
                CASE pol.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT' WHEN 'w' THEN 'UPDATE' \
                  WHEN 'd' THEN 'DELETE' ELSE 'ALL' END AS command, \
                CASE WHEN pol.polroles = '{0}'::pg_catalog.oid[] THEN 'PUBLIC' ELSE \
                  (SELECT pg_catalog.string_agg(pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(r)), ', ' ORDER BY 1) \
                     FROM pg_catalog.unnest(pol.polroles) AS r) END AS roles, \
                pg_catalog.pg_get_expr(pol.polqual, pol.polrelid) AS using_expr, \
                pg_catalog.pg_get_expr(pol.polwithcheck, pol.polrelid) AS check_expr \
           FROM pg_catalog.pg_policy pol \
           JOIN pg_catalog.pg_class c ON c.oid = pol.polrelid \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
          WHERE n.nspname = $1 AND c.relname = 'changes' AND c.relkind IN ('r', 'p') \
          ORDER BY 1",
    )
    .bind(audit_schema)
    .fetch_all(&mut **tx)
    .await?;
    let object = format!("{audit_schema}.changes");
    for row in rows {
        let using = row
            .using_expr
            .map_or_else(String::new, |e| format!(" USING ({e})"));
        let check = row
            .check_expr
            .map_or_else(String::new, |e| format!(" WITH CHECK ({e})"));
        findings.push(Finding {
            kind: FindingKind::RlsPolicy,
            severity: Severity::Info,
            table: Some(object.clone()),
            object: format!("{object}.{}", row.policy_name),
            detail: format!(
                "Row-Level Security policy `{}` on `{object}`: {} FOR {} TO {}{using}{check}",
                row.policy_name, row.permissive, row.command, row.roles
            ),
        });
    }
    Ok(())
}

#[derive(Debug, FromRow)]
struct AttachedDefaultPartitionRow {
    oid: i64,
    schema_name: String,
    table_name: String,
    relkind: String,
}

#[derive(Debug, FromRow)]
struct DefaultPartitionRow {
    row_count: i64,
    oldest: Option<String>,
    newest: Option<String>,
}

async fn check_default_partition(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    history_has_foreign: bool,
    rls_hidden_by: Option<&crate::rls::ExportRlsStatus>,
    findings: &mut Vec<Finding>,
) -> Result<Option<DefaultPartitionStatus>, sqlx::Error> {
    let attached: Option<AttachedDefaultPartitionRow> = sqlx::query_as(
        "SELECT \
           child.oid::bigint AS oid, \
           cn.nspname AS schema_name, \
           child.relname AS table_name, \
           child.relkind::text AS relkind \
         FROM pg_catalog.pg_inherits i \
         JOIN pg_catalog.pg_class parent ON parent.oid = i.inhparent \
         JOIN pg_catalog.pg_namespace pn ON pn.oid = parent.relnamespace \
         JOIN pg_catalog.pg_class child ON child.oid = i.inhrelid \
         JOIN pg_catalog.pg_namespace cn ON cn.oid = child.relnamespace \
        WHERE pn.nspname = $1 \
          AND parent.relname = 'changes' \
          AND parent.relkind = 'p' \
          AND child.relispartition \
          AND pg_catalog.pg_get_expr(child.relpartbound, child.oid) = 'DEFAULT'",
    )
    .bind(audit_schema)
    .fetch_optional(&mut **tx)
    .await?;

    let expected_object = format!("{audit_schema}.changes_default");
    let Some(default_part) = attached else {
        report_missing_default_partition(tx, audit_schema, &expected_object, findings).await?;
        return Ok(None);
    };

    let attached_object = format!("{}.{}", default_part.schema_name, default_part.table_name);
    if attached_object != expected_object {
        findings.push(Finding {
            kind: FindingKind::Outdated,
            severity: Severity::Error,
            table: Some(expected_object.clone()),
            object: expected_object.clone(),
            detail: format!(
                "DEFAULT partition attached to `{audit_schema}.changes` is `{attached_object}`, expected `{expected_object}`"
            ),
        });
    }

    // When RLS is active on the parent `{audit_schema}.changes` table without exclusively
    // unobstructed SELECT visibility, report explicitly and skip probing `changes_default` so
    // filtered/hostile/sibling RLS policies are never evaluated and hidden rows are never
    // misreported as count 0.
    if let Some(rls_status) = rls_hidden_by {
        let detail = if rls_status.allows_unfiltered_export() {
            format!(
                "Row-Level Security is active on `{audit_schema}.changes` for role `{}` and a non-trivial sibling PERMISSIVE SELECT policy (for example targeting PUBLIC) also applies alongside USING (true); skipping `{attached_object}` row-count probe to avoid evaluating arbitrary policy expressions",
                rls_status.current_role
            )
        } else {
            format!(
                "Row-Level Security is active on `{audit_schema}.changes` for role `{}` without unrestricted SELECT visibility; `{attached_object}` row counts cannot be inspected reliably",
                rls_status.current_role
            )
        };
        findings.push(Finding {
            kind: FindingKind::RlsHidesDefaultPartition,
            severity: Severity::Warning,
            table: Some(attached_object.clone()),
            object: attached_object.clone(),
            detail,
        });
        return Ok(None);
    }

    // Non-regular child partitions (`relkind <> 'r'`) are already reported across the full
    // partition tree by `check_child_partitions_security`. Skip querying `{schema}.changes`
    // whenever any foreign partition exists so untrusted FDW hooks are never invoked.
    if history_has_foreign {
        return Ok(None);
    }

    let status = query_default_partition_stats(tx, audit_schema, &default_part).await?;

    if status.row_count > 0 {
        let oldest = status.oldest_occurred_at.as_deref().unwrap_or("unknown");
        let newest = status.newest_occurred_at.as_deref().unwrap_or("unknown");
        findings.push(Finding {
            kind: FindingKind::DefaultPartitionRows,
            severity: Severity::Error,
            table: Some(attached_object.clone()),
            object: attached_object.clone(),
            detail: format!(
                "DEFAULT partition `{attached_object}` holds {} row(s) (oldest: {oldest}, newest: {newest}); monthly partitions cannot be created for covered months until those rows are moved",
                status.row_count
            ),
        });
    }

    Ok(Some(status))
}

async fn query_default_partition_stats(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    default_part: &AttachedDefaultPartitionRow,
) -> Result<DefaultPartitionStatus, sqlx::Error> {
    let tableoid_filter = if default_part.relkind == "p" {
        let leaf_oids: Vec<i64> = sqlx::query_scalar(
            "WITH RECURSIVE sub(relid) AS ( \
               SELECT $1::pg_catalog.oid \
               UNION \
               SELECT i.inhrelid \
                 FROM sub \
                 JOIN pg_catalog.pg_inherits i ON i.inhparent = sub.relid \
             ) \
             SELECT c.oid::bigint \
               FROM sub \
               JOIN pg_catalog.pg_class c ON c.oid = sub.relid \
              WHERE c.relkind = 'r' \
              ORDER BY c.oid",
        )
        .bind(default_part.oid)
        .fetch_all(&mut **tx)
        .await?;
        if leaf_oids.is_empty() {
            return Ok(DefaultPartitionStatus {
                row_count: 0,
                oldest_occurred_at: None,
                newest_occurred_at: None,
            });
        }
        let oid_list = leaf_oids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!("tableoid = ANY(ARRAY[{oid_list}]::pg_catalog.oid[])")
    } else {
        format!("tableoid = {}::pg_catalog.oid", default_part.oid)
    };

    let schema_q = quote_ident(audit_schema);
    // Query through parent `{schema}.changes` filtered by constant DEFAULT leaf OID(s):
    // PostgreSQL checks SELECT only on the parent table (so non-superusers with parent SELECT
    // succeed while child partitions stay zero-grant). Callers skip this probe whenever any
    // foreign partition or unexpected RLS exists on the history partition tree.
    let sql = format!(
        "SELECT \
           pg_catalog.count(*)::bigint AS row_count, \
           pg_catalog.to_char(pg_catalog.min(occurred_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS oldest, \
           pg_catalog.to_char(pg_catalog.max(occurred_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS newest \
         FROM {schema_q}.changes \
        WHERE {tableoid_filter}"
    );

    let row: DefaultPartitionRow = sqlx::query_as(AssertSqlSafe(sql))
        .fetch_one(&mut **tx)
        .await?;

    Ok(DefaultPartitionStatus {
        row_count: row.row_count,
        oldest_occurred_at: row.oldest,
        newest_occurred_at: row.newest,
    })
}

async fn report_missing_default_partition(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    expected_object: &str,
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    let standalone_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
           SELECT 1 \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
            WHERE n.nspname = $1 \
              AND c.relname = 'changes_default' \
              AND c.relkind IN ('r', 'p') \
         )",
    )
    .bind(audit_schema)
    .fetch_one(&mut **tx)
    .await?;

    let detail = if standalone_exists {
        format!(
            "DEFAULT partition `{expected_object}` exists as an unattached table and is not attached to `{audit_schema}.changes`"
        )
    } else {
        format!(
            "DEFAULT partition `{expected_object}` is missing (not attached to `{audit_schema}.changes`)"
        )
    };
    findings.push(Finding {
        kind: FindingKind::Missing,
        severity: Severity::Error,
        table: Some(expected_object.to_owned()),
        object: expected_object.to_owned(),
        detail,
    });
    Ok(())
}

#[derive(Debug, FromRow)]
struct TableLookupRow {
    oid: i64,
    schema_name: String,
    table_name: String,
    relkind: String,
}

#[derive(Debug, FromRow)]
#[allow(clippy::struct_excessive_bools)]
struct TriggerCatalogRow {
    tgrelid: i64,
    tgname: String,
    tgenabled: String,
    tgtype: i16,
    tgnargs: i16,
    tgargs: Vec<u8>,
    tgnewtable: Option<String>,
    tgoldtable: Option<String>,
    func_schema: String,
    func_name: String,
    has_when: bool,
    when_sql: Option<String>,
    has_column_filter: bool,
    tgdeferrable: bool,
    tginitdeferred: bool,
    is_constraint: bool,
}

/// A partitioned table whose `auditstream_insert` trigger names, in `TG_ARGV[2]`/`TG_ARGV[3]`, the
/// table it was generated for.
#[derive(Debug, FromRow)]
struct GeneratedForRow {
    schema_name: String,
    table_name: String,
    tgnargs: i16,
    tgargs: Vec<u8>,
}

#[derive(Debug, FromRow)]
struct LateTriggerRow {
    root_oid: i64,
    rel_schema: String,
    rel_name: String,
    tgname: String,
}

#[derive(Debug, FromRow)]
struct PartitionCloneRow {
    parent_relid: i64,
    child_schema: String,
    child_table: String,
    tgname: String,
    tgenabled: String,
}

#[derive(Debug, FromRow)]
struct TableColumnRow {
    attrelid: i64,
    attname: String,
}

async fn check_tables(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
    tables: &[TableTriggerSpec],
    findings: &mut Vec<Finding>,
) -> Result<(), sqlx::Error> {
    if tables.is_empty() {
        return Ok(());
    }

    let schemas: Vec<String> = tables
        .iter()
        .map(|t| t.schema.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let names: Vec<String> = tables
        .iter()
        .map(|t| t.table.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let catalog_tables: Vec<TableLookupRow> = sqlx::query_as(
        "SELECT \
           c.oid::bigint AS oid, \
           n.nspname AS schema_name, \
           c.relname AS table_name, \
           c.relkind::text AS relkind \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
        WHERE n.nspname = ANY($1) \
          AND c.relname = ANY($2) \
          AND c.relkind IN ('r', 'p')",
    )
    .bind(&schemas)
    .bind(&names)
    .fetch_all(&mut **tx)
    .await?;

    let mut table_map: HashMap<(String, String), TableLookupRow> = HashMap::new();
    for row in catalog_tables {
        table_map.insert((row.schema_name.clone(), row.table_name.clone()), row);
    }

    let present_oids: Vec<i64> = tables
        .iter()
        .filter_map(|spec| table_map.get(&(spec.schema.clone(), spec.table.clone())))
        .map(|r| r.oid)
        .collect();

    let renamed = if present_oids.len() < tables.len() {
        fetch_renamed_tables(tx, audit_schema).await?
    } else {
        HashMap::new()
    };
    let triggers_by_rel = fetch_table_triggers(tx, &present_oids).await?;
    let columns_by_rel = fetch_table_columns(tx, &present_oids).await?;

    let partitioned_oids: Vec<i64> = tables
        .iter()
        .filter_map(|spec| table_map.get(&(spec.schema.clone(), spec.table.clone())))
        .filter(|r| r.relkind == "p")
        .map(|r| r.oid)
        .collect();

    let partition_clones =
        fetch_partition_update_clones(tx, &partitioned_oids, audit_schema).await?;
    let late_update_triggers = fetch_late_update_triggers(tx, &partitioned_oids).await?;

    let mut quoted_partition_keys: HashMap<(String, String), Option<Vec<String>>> = HashMap::new();
    for spec in tables.iter().filter(|t| t.is_partitioned) {
        let quoted = match &spec.partition_key_columns {
            Some(keys) => Some(
                sqlx::query_scalar::<_, String>(
                    "SELECT pg_catalog.quote_ident(k) \
                       FROM pg_catalog.unnest($1::text[]) WITH ORDINALITY AS u(k, o) \
                      ORDER BY u.o",
                )
                .bind(keys)
                .fetch_all(&mut **tx)
                .await?,
            ),
            None => None,
        };
        quoted_partition_keys.insert((spec.schema.clone(), spec.table.clone()), quoted);
    }

    let empty_columns = HashSet::new();
    let ctx = TableCheckContext {
        audit_schema,
        table_map: &table_map,
        triggers_by_rel: &triggers_by_rel,
        columns_by_rel: &columns_by_rel,
        empty_columns: &empty_columns,
        partition_clones: &partition_clones,
        quoted_partition_keys: &quoted_partition_keys,
        late_update_triggers: &late_update_triggers,
        renamed: &renamed,
    };
    for spec in tables {
        check_single_table(spec, &ctx, findings);
    }

    Ok(())
}

struct TableCheckContext<'a> {
    audit_schema: &'a str,
    table_map: &'a HashMap<(String, String), TableLookupRow>,
    triggers_by_rel: &'a HashMap<i64, HashMap<String, TriggerCatalogRow>>,
    columns_by_rel: &'a HashMap<i64, HashSet<String>>,
    empty_columns: &'a HashSet<String>,
    partition_clones: &'a HashMap<i64, Vec<PartitionCloneRow>>,
    /// Partition key columns of each audited partitioned table, quoted by the server.
    quoted_partition_keys: &'a HashMap<(String, String), Option<Vec<String>>>,
    /// `BEFORE UPDATE` row triggers of audited partitioned tables (and their partitions) that
    /// fire after the row-movement trigger.
    late_update_triggers: &'a HashMap<i64, Vec<LateTriggerRow>>,
    /// Current `schema.table` of partitioned tables whose triggers were generated for another
    /// `(schema, table)`, keyed by that name; filled only when a configured table is missing.
    renamed: &'a HashMap<(String, String), Vec<String>>,
}

/// Finds partitioned tables whose top-level `auditstream_insert` trigger calls
/// `{audit_schema}.capture()` with `TG_ARGV[2]`/`TG_ARGV[3]` naming another table: the name they
/// had when the triggers were generated, before the table or its schema was renamed.
async fn fetch_renamed_tables(
    tx: &mut Transaction<'_, Postgres>,
    audit_schema: &str,
) -> Result<HashMap<(String, String), Vec<String>>, sqlx::Error> {
    let rows: Vec<GeneratedForRow> = sqlx::query_as(
        "SELECT \
           n.nspname AS schema_name, \
           c.relname AS table_name, \
           t.tgnargs, \
           t.tgargs \
         FROM pg_catalog.pg_trigger t \
         JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
         JOIN pg_catalog.pg_namespace pn ON pn.oid = p.pronamespace \
        WHERE NOT t.tgisinternal \
          AND t.tgparentid = 0 \
          AND t.tgname = 'auditstream_insert' \
          AND t.tgnargs >= 4 \
          AND c.relkind = 'p' \
          AND pn.nspname = $1 \
          AND p.proname = 'capture' \
        ORDER BY n.nspname, c.relname",
    )
    .bind(audit_schema)
    .fetch_all(&mut **tx)
    .await?;

    let mut renamed: HashMap<(String, String), Vec<String>> = HashMap::new();
    for row in rows {
        let args = decode_tgargs(&row.tgargs, row.tgnargs);
        if let [_, _, schema, table, ..] = args.as_slice()
            && (schema, table) != (&row.schema_name, &row.table_name)
        {
            renamed
                .entry((schema.clone(), table.clone()))
                .or_default()
                .push(format!("{}.{}", row.schema_name, row.table_name));
        }
    }
    Ok(renamed)
}

async fn fetch_table_columns(
    tx: &mut Transaction<'_, Postgres>,
    table_oids: &[i64],
) -> Result<HashMap<i64, HashSet<String>>, sqlx::Error> {
    if table_oids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<TableColumnRow> = sqlx::query_as(
        "SELECT \
           a.attrelid::bigint AS attrelid, \
           a.attname::text AS attname \
         FROM pg_catalog.pg_attribute a \
        WHERE a.attrelid = ANY(ARRAY(SELECT x::pg_catalog.oid FROM pg_catalog.unnest($1::bigint[]) AS x)) \
          AND a.attnum > 0 \
          AND NOT a.attisdropped \
        ORDER BY a.attrelid, a.attnum",
    )
    .bind(table_oids)
    .fetch_all(&mut **tx)
    .await?;

    let mut by_rel: HashMap<i64, HashSet<String>> = HashMap::new();
    for row in rows {
        by_rel.entry(row.attrelid).or_default().insert(row.attname);
    }
    Ok(by_rel)
}

/// The `partitioned_table` warning reported for every audited partitioned table.
fn partitioned_table_warning(fq_table: &str) -> Finding {
    Finding {
        kind: FindingKind::PartitionedTable,
        severity: Severity::Warning,
        table: Some(fq_table.to_owned()),
        object: fq_table.to_owned(),
        detail: format!(
            "table `{fq_table}` is partitioned; statements naming a partition directly bypass the parent's statement-level triggers, so INSERT, DELETE, and TRUNCATE on a partition, and UPDATE statements on a sub-partitioned partition that move rows between its own partitions, are not recorded"
        ),
    }
}

fn check_single_table(
    spec: &TableTriggerSpec,
    ctx: &TableCheckContext<'_>,
    findings: &mut Vec<Finding>,
) {
    let fq_table = format!("{}.{}", spec.schema, spec.table);
    let Some(cat) = ctx
        .table_map
        .get(&(spec.schema.clone(), spec.table.clone()))
    else {
        findings.push(missing_table_finding(spec, &fq_table, ctx.renamed));
        return;
    };

    let live_columns = ctx
        .columns_by_rel
        .get(&cat.oid)
        .unwrap_or(ctx.empty_columns);

    let is_partitioned_live = cat.relkind == "p";
    if is_partitioned_live {
        findings.push(partitioned_table_warning(&fq_table));
    }

    check_config_exclusions(spec, live_columns, &fq_table, findings);

    let rel_triggers = ctx.triggers_by_rel.get(&cat.oid);
    let expected_args = expected_trigger_args(spec, is_partitioned_live);

    let move_triggers: &[ExpectedTrigger] = if is_partitioned_live {
        &PARTITION_MOVE_TRIGGERS
    } else {
        &[]
    };
    for &expected in EXPECTED_TRIGGERS.iter().chain(move_triggers) {
        let object = format!("{fq_table}.{}", expected.name);
        let actual = rel_triggers.and_then(|map| map.get(expected.name));

        let Some(trig) = actual else {
            findings.push(Finding {
                kind: FindingKind::Missing,
                severity: Severity::Error,
                table: Some(fq_table.clone()),
                object: object.clone(),
                detail: format!(
                    "trigger `{}` ({}) is missing on `{fq_table}`",
                    expected.name, expected.event_label
                ),
            });
            continue;
        };

        if let Some(state_label) = disabled_state_label(&trig.tgenabled) {
            findings.push(Finding {
                kind: FindingKind::Disabled,
                severity: Severity::Error,
                table: Some(fq_table.clone()),
                object: object.clone(),
                detail: format!(
                    "trigger `{}` on `{fq_table}` is {state_label} (`tgenabled = '{}'`)",
                    expected.name, trig.tgenabled
                ),
            });
        }

        check_live_trigger_exclusions(trig, &fq_table, &object, spec, live_columns, findings);

        let expected_when = expected.when.map(|when| {
            let keys = ctx
                .quoted_partition_keys
                .get(&(spec.schema.clone(), spec.table.clone()))
                .and_then(Option::as_deref);
            expected_move_when(when, keys)
        });
        let diffs = diff_trigger(
            trig,
            expected,
            ctx.audit_schema,
            &expected_args,
            expected_when.as_deref(),
        );
        if !diffs.is_empty() {
            findings.push(Finding {
                kind: FindingKind::Outdated,
                severity: Severity::Error,
                table: Some(fq_table.clone()),
                object,
                detail: format!(
                    "trigger `{}` on `{fq_table}` is outdated: {}",
                    expected.name,
                    diffs.join("; ")
                ),
            });
        }
    }

    findings.extend(rel_triggers.and_then(|map| generated_for_finding(map, spec, &fq_table)));

    if is_partitioned_live && let Some(clones) = ctx.partition_clones.get(&cat.oid) {
        check_partition_update_clones(&fq_table, clones, findings);
    }
    if is_partitioned_live {
        check_obsolete_move_triggers(&fq_table, rel_triggers, findings);
        if let Some(late) = ctx.late_update_triggers.get(&cat.oid) {
            check_late_update_triggers(&fq_table, late, findings);
        }
    }
}

/// Reports row-movement triggers that earlier development versions of ADR-0011 installed and that
/// the current `capture()` no longer uses.
fn check_obsolete_move_triggers(
    fq_table: &str,
    rel_triggers: Option<&HashMap<String, TriggerCatalogRow>>,
    findings: &mut Vec<Finding>,
) {
    let Some(rel_triggers) = rel_triggers else {
        return;
    };
    for name in triggers::OBSOLETE_MOVE_TRIGGERS {
        if rel_triggers.contains_key(name) {
            findings.push(Finding {
                kind: FindingKind::Outdated,
                severity: Severity::Error,
                table: Some(fq_table.to_owned()),
                object: format!("{fq_table}.{name}"),
                detail: format!(
                    "trigger `{name}` on `{fq_table}` belongs to an earlier version of row-movement capture and is no longer used"
                ),
            });
        }
    }
}

/// Reports `BEFORE UPDATE` row triggers that PostgreSQL fires after the row-movement trigger
/// (triggers fire in name order) as errors: a partition key value they set is not seen, so a row
/// they move to another partition is not recorded at all.
fn check_late_update_triggers(
    fq_table: &str,
    late: &[LateTriggerRow],
    findings: &mut Vec<Finding>,
) {
    let move_begin = PARTITION_MOVE_TRIGGERS[0].name;
    for row in late {
        let rel = format!("{}.{}", row.rel_schema, row.rel_name);
        findings.push(Finding {
            kind: FindingKind::LateTrigger,
            severity: Severity::Error,
            table: Some(fq_table.to_owned()),
            object: format!("{rel}.{}", row.tgname),
            detail: format!(
                "BEFORE UPDATE trigger `{}` on `{rel}` fires after `{move_begin}` (triggers fire in name order); if it changes a partition key column, rows it moves to another partition are not recorded; rename it so that its name sorts before `{move_begin}`",
                row.tgname
            ),
        });
    }
}

/// Lists `BEFORE UPDATE ... FOR EACH ROW` triggers on each partitioned table in
/// `partitioned_oids` and its partitions whose names sort after the row-movement trigger.
async fn fetch_late_update_triggers(
    tx: &mut Transaction<'_, Postgres>,
    partitioned_oids: &[i64],
) -> Result<HashMap<i64, Vec<LateTriggerRow>>, sqlx::Error> {
    if partitioned_oids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<LateTriggerRow> = sqlx::query_as(
        "WITH RECURSIVE tree(root_oid, rel_oid) AS ( \
           SELECT x::pg_catalog.oid, x::pg_catalog.oid \
             FROM pg_catalog.unnest($1::bigint[]) AS x \
           UNION ALL \
           SELECT tree.root_oid, i.inhrelid \
             FROM tree \
             JOIN pg_catalog.pg_inherits i ON i.inhparent = tree.rel_oid \
         ) \
         SELECT \
           tree.root_oid::bigint AS root_oid, \
           n.nspname AS rel_schema, \
           c.relname AS rel_name, \
           t.tgname \
         FROM tree \
         JOIN pg_catalog.pg_trigger t ON t.tgrelid = tree.rel_oid \
         JOIN pg_catalog.pg_class c ON c.oid = tree.rel_oid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
        WHERE NOT t.tgisinternal \
          AND t.tgparentid = 0 \
          AND (t.tgtype::integer & 19) = 19 \
          AND t.tgname COLLATE \"C\" > $2 COLLATE \"C\" \
        ORDER BY 1, 2, 3, 4",
    )
    .bind(partitioned_oids)
    .bind(PARTITION_MOVE_TRIGGERS[0].name)
    .fetch_all(&mut **tx)
    .await?;
    let mut by_root: HashMap<i64, Vec<LateTriggerRow>> = HashMap::new();
    for row in rows {
        by_root.entry(row.root_oid).or_default().push(row);
    }
    Ok(by_root)
}

fn push_invalid_exclusion(
    findings: &mut Vec<Finding>,
    fq_table: &str,
    object: &str,
    detail: String,
) {
    findings.push(Finding {
        kind: FindingKind::InvalidExclusion,
        severity: Severity::Error,
        table: Some(fq_table.to_owned()),
        object: object.to_owned(),
        detail,
    });
}

fn check_config_exclusions(
    spec: &TableTriggerSpec,
    live_columns: &HashSet<String>,
    fq_table: &str,
    findings: &mut Vec<Finding>,
) {
    let config_pk_excluded = spec.excluded_primary_key_columns();
    if !config_pk_excluded.is_empty() {
        push_invalid_exclusion(
            findings,
            fq_table,
            fq_table,
            format!(
                "primary key column(s) {} cannot be excluded on `{fq_table}` because `record_id` requires them",
                config_pk_excluded.join(", ")
            ),
        );
    }

    let missing_cols = missing_excluded_columns(&spec.excluded_columns, live_columns);
    if !missing_cols.is_empty() {
        push_invalid_exclusion(
            findings,
            fq_table,
            fq_table,
            format!(
                "excluded column(s) {} do not exist on `{fq_table}` (column may have been renamed or dropped)",
                missing_cols.join(", ")
            ),
        );
    }
}

fn missing_excluded_columns<'a>(
    excluded: &'a [String],
    live_columns: &HashSet<String>,
) -> Vec<&'a str> {
    let mut missing: Vec<&'a str> = excluded
        .iter()
        .filter(|col| !live_columns.contains(col.as_str()))
        .map(String::as_str)
        .collect();
    missing.sort_unstable();
    missing.dedup();
    missing
}

fn check_partition_update_clones(
    fq_table: &str,
    clones: &[PartitionCloneRow],
    findings: &mut Vec<Finding>,
) {
    for clone in clones {
        if let Some(state_label) = disabled_state_label(&clone.tgenabled) {
            let child_fq = format!("{}.{}", clone.child_schema, clone.child_table);
            findings.push(Finding {
                kind: FindingKind::Disabled,
                severity: Severity::Error,
                table: Some(fq_table.to_owned()),
                object: format!("{child_fq}.{}", clone.tgname),
                detail: format!(
                    "cloned trigger `{}` on child partition `{child_fq}` (of `{fq_table}`) is {state_label} (`tgenabled = '{}'`)",
                    clone.tgname, clone.tgenabled
                ),
            });
        }
    }
}

fn check_live_trigger_exclusions(
    trig: &TriggerCatalogRow,
    fq_table: &str,
    object: &str,
    spec: &TableTriggerSpec,
    live_columns: &HashSet<String>,
    findings: &mut Vec<Finding>,
) {
    let live_args = decode_tgargs(&trig.tgargs, trig.tgnargs);
    let Some(live_excluded) = live_args
        .get(1)
        .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
    else {
        return;
    };

    if !spec.primary_key.is_empty() {
        let mut bad_live: Vec<&str> = live_excluded
            .iter()
            .filter(|col| spec.primary_key.iter().any(|pk| pk == *col))
            .map(String::as_str)
            .collect();
        bad_live.sort_unstable();
        bad_live.dedup();
        if !bad_live.is_empty() {
            push_invalid_exclusion(
                findings,
                fq_table,
                object,
                format!(
                    "installed trigger `{}` on `{fq_table}` excludes primary key column(s) {}",
                    trig.tgname,
                    bad_live.join(", ")
                ),
            );
        }
    }

    let missing_live = missing_excluded_columns(&live_excluded, live_columns);
    if !missing_live.is_empty() {
        push_invalid_exclusion(
            findings,
            fq_table,
            object,
            format!(
                "installed trigger `{}` on `{fq_table}` excludes non-existent column(s) {} (column may have been renamed or dropped)",
                trig.tgname,
                missing_live.join(", ")
            ),
        );
    }
}

async fn fetch_table_triggers(
    tx: &mut Transaction<'_, Postgres>,
    table_oids: &[i64],
) -> Result<HashMap<i64, HashMap<String, TriggerCatalogRow>>, sqlx::Error> {
    if table_oids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<TriggerCatalogRow> = sqlx::query_as(
        "SELECT \
           t.tgrelid::bigint AS tgrelid, \
           t.tgname, \
           t.tgenabled::text AS tgenabled, \
           t.tgtype, \
           t.tgnargs, \
           t.tgargs, \
           t.tgnewtable, \
           t.tgoldtable, \
           pn.nspname AS func_schema, \
           p.proname AS func_name, \
           t.tgqual IS NOT NULL AS has_when, \
           CASE WHEN t.tgqual IS NOT NULL THEN \
             pg_catalog.substring(pg_catalog.pg_get_triggerdef(t.oid), ' WHEN \\((.*)\\) EXECUTE (?:FUNCTION|PROCEDURE) ') \
           END AS when_sql, \
           pg_catalog.cardinality(t.tgattr::pg_catalog.int2[]) > 0 AS has_column_filter, \
           t.tgdeferrable, \
           t.tginitdeferred, \
           t.tgconstraint <> 0 AS is_constraint \
         FROM pg_catalog.pg_trigger t \
         JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
         JOIN pg_catalog.pg_namespace pn ON pn.oid = p.pronamespace \
        WHERE t.tgrelid = ANY(ARRAY(SELECT x::pg_catalog.oid FROM pg_catalog.unnest($1::bigint[]) AS x)) \
          AND NOT t.tgisinternal",
    )
    .bind(table_oids)
    .fetch_all(&mut **tx)
    .await?;

    let mut by_rel: HashMap<i64, HashMap<String, TriggerCatalogRow>> = HashMap::new();
    for row in rows {
        by_rel
            .entry(row.tgrelid)
            .or_default()
            .insert(row.tgname.clone(), row);
    }
    Ok(by_rel)
}

async fn fetch_partition_update_clones(
    tx: &mut Transaction<'_, Postgres>,
    partitioned_oids: &[i64],
    audit_schema: &str,
) -> Result<HashMap<i64, Vec<PartitionCloneRow>>, sqlx::Error> {
    if partitioned_oids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<PartitionCloneRow> = sqlx::query_as(
        "WITH RECURSIVE tree(root_oid, child_oid) AS ( \
           SELECT i.inhparent, i.inhrelid \
             FROM pg_catalog.pg_inherits i \
            WHERE i.inhparent = ANY(ARRAY(SELECT x::pg_catalog.oid FROM pg_catalog.unnest($1::bigint[]) AS x)) \
           UNION ALL \
           SELECT tree.root_oid, i.inhrelid \
             FROM tree \
             JOIN pg_catalog.pg_inherits i ON i.inhparent = tree.child_oid \
         ) \
         SELECT \
           tree.root_oid::bigint AS parent_relid, \
           cn.nspname AS child_schema, \
           c.relname AS child_table, \
           t.tgname, \
           t.tgenabled::text AS tgenabled \
         FROM tree \
         JOIN pg_catalog.pg_class c ON c.oid = tree.child_oid \
         JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace \
         JOIN pg_catalog.pg_trigger t ON t.tgrelid = tree.child_oid \
         LEFT JOIN pg_catalog.pg_trigger pt ON pt.oid = t.tgparentid \
         JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
         JOIN pg_catalog.pg_namespace pn ON pn.oid = p.pronamespace \
        WHERE NOT t.tgisinternal \
          AND ( \
            t.tgname = 'auditstream_update' \
            OR pt.tgname = 'auditstream_update' \
            OR (pn.nspname = $2 AND p.proname IN ('capture', 'capture_move')) \
          )",
    )
    .bind(partitioned_oids)
    .bind(audit_schema)
    .fetch_all(&mut **tx)
    .await?;

    let mut by_parent: HashMap<i64, Vec<PartitionCloneRow>> = HashMap::new();
    for row in rows {
        by_parent.entry(row.parent_relid).or_default().push(row);
    }
    Ok(by_parent)
}

#[derive(Debug, Clone, Copy)]
struct ExpectedTrigger {
    name: &'static str,
    event_label: &'static str,
    event_bit: i16,
    before: bool,
    for_each_row: bool,
    new_table: Option<&'static str>,
    old_table: Option<&'static str>,
    when: Option<triggers::MoveWhen>,
}

const EXPECTED_TRIGGERS: [ExpectedTrigger; 4] = [
    ExpectedTrigger {
        name: "auditstream_insert",
        event_label: "AFTER INSERT",
        event_bit: TRIGGER_TYPE_INSERT,
        before: false,
        for_each_row: false,
        new_table: Some("new_rows"),
        old_table: None,
        when: None,
    },
    ExpectedTrigger {
        name: "auditstream_update",
        event_label: "AFTER UPDATE",
        event_bit: TRIGGER_TYPE_UPDATE,
        before: false,
        for_each_row: true,
        new_table: None,
        old_table: None,
        when: None,
    },
    ExpectedTrigger {
        name: "auditstream_delete",
        event_label: "AFTER DELETE",
        event_bit: TRIGGER_TYPE_DELETE,
        before: false,
        for_each_row: false,
        new_table: None,
        old_table: Some("old_rows"),
        when: None,
    },
    ExpectedTrigger {
        name: "auditstream_truncate",
        event_label: "AFTER TRUNCATE",
        event_bit: TRIGGER_TYPE_TRUNCATE,
        before: false,
        for_each_row: false,
        new_table: None,
        old_table: None,
        when: None,
    },
];

/// Row-movement triggers expected only on partitioned tables (ADR-0011), mirroring
/// `triggers::PARTITION_MOVE_TRIGGERS`.
const PARTITION_MOVE_TRIGGERS: [ExpectedTrigger; 5] = [
    ExpectedTrigger {
        name: "zz_auditstream_move_begin",
        event_label: "BEFORE UPDATE FOR EACH ROW",
        event_bit: TRIGGER_TYPE_UPDATE,
        before: true,
        for_each_row: true,
        new_table: None,
        old_table: None,
        when: Some(triggers::MoveWhen::PartitionKeyChanged),
    },
    ExpectedTrigger {
        name: "auditstream_move_end",
        event_label: "AFTER UPDATE FOR EACH STATEMENT",
        event_bit: TRIGGER_TYPE_UPDATE,
        before: false,
        for_each_row: false,
        new_table: Some("new_rows"),
        old_table: Some("old_rows"),
        when: Some(triggers::MoveWhen::TransactionMarked),
    },
    ExpectedTrigger {
        name: "auditstream_move_delete",
        event_label: "AFTER DELETE FOR EACH ROW",
        event_bit: TRIGGER_TYPE_DELETE,
        before: false,
        for_each_row: true,
        new_table: None,
        old_table: None,
        when: Some(triggers::MoveWhen::RowFlagged),
    },
    ExpectedTrigger {
        name: "auditstream_move_insert",
        event_label: "AFTER INSERT FOR EACH ROW",
        event_bit: TRIGGER_TYPE_INSERT,
        before: false,
        for_each_row: true,
        new_table: None,
        old_table: None,
        when: Some(triggers::MoveWhen::RowFlaggedTake),
    },
    ExpectedTrigger {
        name: "auditstream_move_reset",
        event_label: "BEFORE INSERT OR UPDATE OR DELETE FOR EACH STATEMENT",
        event_bit: TRIGGER_TYPE_INSERT | TRIGGER_TYPE_UPDATE | TRIGGER_TYPE_DELETE,
        before: true,
        for_each_row: false,
        new_table: None,
        old_table: None,
        when: Some(triggers::MoveWhen::TransactionMarked),
    },
];

/// The `WHEN` condition of a row-movement trigger as `pg_get_triggerdef()` prints it on
/// PostgreSQL 15 to 19. `quoted_keys` are the partition key columns already quoted the way the
/// server quotes identifiers (`quote_ident()`), or `None` when the trigger compares whole rows.
fn expected_move_when(when: triggers::MoveWhen, quoted_keys: Option<&[String]>) -> String {
    let flagged = "(strpos(current_setting('auditstream.move'::text, true), chr((48 + (pg_trigger_depth() % 75)))) > 0)";
    match when {
        triggers::MoveWhen::PartitionKeyChanged => match quoted_keys {
            Some(keys) if !keys.is_empty() => {
                let image = |row: &str| {
                    keys.iter()
                        .map(|k| format!("{row}.{k}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                format!(
                    "(NOT record_image_eq(ROW({}), ROW({})))",
                    image("old"),
                    image("new")
                )
            }
            _ => "(NOT record_image_eq(old.*, new.*))".to_owned(),
        },
        triggers::MoveWhen::RowFlagged => flagged.to_owned(),
        triggers::MoveWhen::RowFlaggedTake => format!(
            "({flagged} AND (set_config('auditstream.move'::text, replace(current_setting('auditstream.move'::text, true), chr((48 + (pg_trigger_depth() % 75))), ''::text), true) IS NOT NULL))"
        ),
        triggers::MoveWhen::TransactionMarked => {
            "(to_regclass('pg_temp.auditstream_move_tx'::text) IS NOT NULL)".to_owned()
        }
    }
}

fn disabled_state_label(tgenabled: &str) -> Option<&'static str> {
    match tgenabled {
        "D" => Some("disabled"),
        "R" => Some("replica-only (disabled for normal sessions)"),
        _ => None,
    }
}

fn expected_trigger_args(spec: &TableTriggerSpec, is_partitioned: bool) -> Vec<String> {
    let pk_json = triggers::encode_json_string_array(&spec.primary_key);
    let mut excluded = spec.excluded_columns.clone();
    excluded.sort();
    excluded.dedup();
    let ex_json = triggers::encode_json_string_array(&excluded);
    if spec.is_partitioned || is_partitioned {
        vec![pk_json, ex_json, spec.schema.clone(), spec.table.clone()]
    } else {
        vec![pk_json, ex_json]
    }
}

fn decode_tgargs(bytes: &[u8], expected_count: i16) -> Vec<String> {
    let count = usize::try_from(expected_count).unwrap_or(0);
    if count == 0 {
        return Vec::new();
    }
    bytes
        .split(|&b| b == 0)
        .take(count)
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect()
}

fn diff_trigger(
    actual: &TriggerCatalogRow,
    expected: ExpectedTrigger,
    audit_schema: &str,
    expected_args: &[String],
    expected_when: Option<&str>,
) -> Vec<String> {
    let mut diffs = Vec::new();

    let is_row = (actual.tgtype & TRIGGER_TYPE_ROW) != 0;
    if is_row != expected.for_each_row {
        diffs.push(format!(
            "level is FOR EACH {}, expected FOR EACH {}",
            if is_row { "ROW" } else { "STATEMENT" },
            if expected.for_each_row {
                "ROW"
            } else {
                "STATEMENT"
            }
        ));
    }

    let is_before = (actual.tgtype & TRIGGER_TYPE_BEFORE) != 0;
    let is_instead = (actual.tgtype & TRIGGER_TYPE_INSTEAD) != 0;
    if is_instead || is_before != expected.before {
        let timing = match (is_instead, is_before) {
            (true, _) => "INSTEAD OF",
            (false, true) => "BEFORE",
            (false, false) => "AFTER",
        };
        let wanted = if expected.before { "BEFORE" } else { "AFTER" };
        diffs.push(format!("timing is {timing}, expected {wanted}"));
    }

    let actual_events = actual.tgtype & TRIGGER_EVENTS_MASK;
    if actual_events != expected.event_bit {
        diffs.push(format!(
            "events are {}, expected {}",
            format_event_bits(actual_events),
            format_event_bits(expected.event_bit)
        ));
    }

    let expected_function = if expected.when.is_some() {
        triggers::MOVE_FUNCTION
    } else {
        "capture"
    };
    if actual.func_schema != audit_schema || actual.func_name != expected_function {
        diffs.push(format!(
            "function is `{}.{}()`, expected `{audit_schema}.{expected_function}()`",
            actual.func_schema, actual.func_name
        ));
    }

    if actual.tgnewtable.as_deref() != expected.new_table {
        diffs.push(format!(
            "REFERENCING NEW TABLE is {:?}, expected {:?}",
            actual.tgnewtable, expected.new_table
        ));
    }
    if actual.tgoldtable.as_deref() != expected.old_table {
        diffs.push(format!(
            "REFERENCING OLD TABLE is {:?}, expected {:?}",
            actual.tgoldtable, expected.old_table
        ));
    }

    diff_trigger_modifiers(actual, expected_when, &mut diffs);
    diff_trigger_args(actual, expected_args, &mut diffs);

    diffs
}

/// The `missing` finding of a configured table that does not exist, naming the partitioned tables
/// whose triggers were generated for it (`renamed`, see [`fetch_renamed_tables`]).
fn missing_table_finding(
    spec: &TableTriggerSpec,
    fq_table: &str,
    renamed: &HashMap<(String, String), Vec<String>>,
) -> Finding {
    let detail = match renamed
        .get(&(spec.schema.clone(), spec.table.clone()))
        .map(Vec::as_slice)
    {
        Some([current]) => format!(
            "audited table `{fq_table}` does not exist; `{current}` has the capture triggers generated for it and still records its writes, so it was probably renamed: configure `{current}` instead"
        ),
        Some(several) => format!(
            "audited table `{fq_table}` does not exist; {} have capture triggers generated for it",
            several
                .iter()
                .map(|t| format!("`{t}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => format!("audited table `{fq_table}` does not exist"),
    };
    Finding {
        kind: FindingKind::Missing,
        severity: Severity::Error,
        table: Some(fq_table.to_owned()),
        object: fq_table.to_owned(),
        detail,
    }
}

/// Warns when `TG_ARGV[2]`/`TG_ARGV[3]` of one of `spec`'s triggers name a table other than
/// `spec`: the table's name when its triggers were generated, before a rename.
fn generated_for_finding(
    triggers: &HashMap<String, TriggerCatalogRow>,
    spec: &TableTriggerSpec,
    fq_table: &str,
) -> Option<Finding> {
    let generated_for = EXPECTED_TRIGGERS
        .iter()
        .chain(&PARTITION_MOVE_TRIGGERS)
        .filter_map(|expected| triggers.get(expected.name))
        .find_map(
            |trig| match decode_tgargs(&trig.tgargs, trig.tgnargs).as_slice() {
                [_, _, schema, table] if (schema, table) != (&spec.schema, &spec.table) => {
                    Some(format!("{schema}.{table}"))
                }
                _ => None,
            },
        )?;
    Some(Finding {
        kind: FindingKind::Outdated,
        severity: Severity::Warning,
        table: Some(fq_table.to_owned()),
        object: fq_table.to_owned(),
        detail: format!(
            "the triggers on `{fq_table}` were generated for `{generated_for}` (the table or its schema was renamed); they record the current name, but look it up in the catalog for every row until `auditstream init` generates them again"
        ),
    })
}

fn diff_trigger_args(
    actual: &TriggerCatalogRow,
    expected_args: &[String],
    diffs: &mut Vec<String>,
) {
    let actual_args = decode_tgargs(&actual.tgargs, actual.tgnargs);
    // `TG_ARGV[2]`/`TG_ARGV[3]` of a partitioned table name the table the triggers were generated
    // for; `capture()` takes the table from the catalog, so other names are only reported by
    // `generated_for_finding` as a warning.
    if actual_args == expected_args
        || (actual_args.len() == 4
            && expected_args.len() == 4
            && actual_args[..2] == expected_args[..2])
    {
        return;
    }
    if actual_args.len() >= 2
        && expected_args.len() >= 2
        && actual_args[0] == expected_args[0]
        && actual_args[1] != expected_args[1]
        && actual_args.len() == expected_args.len()
    {
        diffs.push(format!(
            "arguments (excluded columns) are {}, expected {}",
            actual_args[1], expected_args[1]
        ));
    } else {
        diffs.push(format!(
            "arguments are {actual_args:?}, expected {expected_args:?}"
        ));
    }
}

fn diff_trigger_modifiers(
    actual: &TriggerCatalogRow,
    expected_when: Option<&str>,
    diffs: &mut Vec<String>,
) {
    match expected_when {
        None if actual.has_when => diffs.push("unexpected WHEN clause".to_owned()),
        Some(want) if actual.when_sql.as_deref() != Some(want) => diffs.push(format!(
            "WHEN clause is {}, expected ({want})",
            actual
                .when_sql
                .as_deref()
                .map_or_else(|| "missing".to_owned(), |w| format!("({w})"))
        )),
        _ => {}
    }
    if actual.has_column_filter {
        diffs.push("unexpected UPDATE OF column filter".to_owned());
    }
    if actual.tgdeferrable || actual.tginitdeferred {
        diffs.push("unexpected DEFERRABLE/INITIALLY DEFERRED trigger timing".to_owned());
    }
    if actual.is_constraint {
        diffs.push("unexpected CONSTRAINT trigger".to_owned());
    }
}

fn format_event_bits(bits: i16) -> String {
    let mut parts = Vec::new();
    if (bits & TRIGGER_TYPE_INSERT) != 0 {
        parts.push("INSERT");
    }
    if (bits & TRIGGER_TYPE_UPDATE) != 0 {
        parts.push("UPDATE");
    }
    if (bits & TRIGGER_TYPE_DELETE) != 0 {
        parts.push("DELETE");
    }
    if (bits & TRIGGER_TYPE_TRUNCATE) != 0 {
        parts.push("TRUNCATE");
    }
    if parts.is_empty() {
        "NONE".to_owned()
    } else {
        parts.join(" OR ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_tgargs_parses_nul_separated_arguments() {
        let raw = b"[\"id\"]\0[\"password_hash\"]\0";
        assert_eq!(
            decode_tgargs(raw, 2),
            vec!["[\"id\"]".to_owned(), "[\"password_hash\"]".to_owned()]
        );
        assert_eq!(decode_tgargs(b"", 0), Vec::<String>::new());
    }

    #[test]
    fn expected_function_bodies_extract_cleanly_from_generator() {
        let all_fixed_plus_one = "$fn$$auditfn$$auditstream_fn$$asfn$$auditstream_body$$auditstream_fn_body$$auditstream_fn_1$";
        for schema in [
            DEFAULT_SCHEMA,
            "x.capture(",
            "x.resolve_actor(",
            "x.log_event(",
            "audit\nstream",
            "x\nAS $fn$",
            all_fixed_plus_one,
        ] {
            let bodies = ExpectedFunctionBodies::from_generator(schema);
            assert!(
                bodies.resolve_actor.contains("auditstream.actor"),
                "schema {schema:?}"
            );
            assert!(
                bodies.capture.contains("TG_OP = 'TRUNCATE'"),
                "schema {schema:?}"
            );
            assert!(bodies.log_event.contains("v_event_id"), "schema {schema:?}");
        }

        // Verify triggers::generate picks dynamic `$auditstream_fn_2$` without premature collision.
        let trig_stmts = triggers::generate(&TriggerOptions::new(all_fixed_plus_one, Vec::new()));
        for fn_name in ["resolve_actor(", "capture("] {
            let stmt = trig_stmts
                .iter()
                .find(|s| s.starts_with("CREATE OR REPLACE FUNCTION ") && s.contains(fn_name))
                .unwrap_or_else(|| panic!("missing {fn_name}"));
            assert!(
                stmt.contains("\nAS $auditstream_fn_2$\n")
                    && stmt.ends_with("\n$auditstream_fn_2$"),
                "{fn_name} must use dynamic $auditstream_fn_2$ tag, got: {stmt}"
            );
            assert_eq!(
                stmt.matches("$auditstream_fn_2$").count(),
                2,
                "{fn_name} enclosing dollar tag must appear only at open and close"
            );
        }
    }

    #[test]
    fn diff_function_proconfig_enforces_exact_search_path() {
        let mut ok_diffs = Vec::new();
        diff_function_proconfig(Some(&[EXPECTED_SEARCH_PATH.to_owned()]), &mut ok_diffs);
        assert!(ok_diffs.is_empty(), "{ok_diffs:?}");

        let mut extra_diffs = Vec::new();
        diff_function_proconfig(
            Some(&[
                EXPECTED_SEARCH_PATH.to_owned(),
                "auditstream.actor={\"type\":\"user\",\"id\":\"spoof\"}".to_owned(),
            ]),
            &mut extra_diffs,
        );
        assert_eq!(extra_diffs.len(), 1);
        assert!(extra_diffs[0].contains("auditstream.actor="));

        let mut missing_diffs = Vec::new();
        diff_function_proconfig(None, &mut missing_diffs);
        assert_eq!(missing_diffs.len(), 1);
        assert!(missing_diffs[0].contains("missing `SET search_path"));

        let mut wrong_diffs = Vec::new();
        diff_function_proconfig(Some(&["search_path=public".to_owned()]), &mut wrong_diffs);
        assert_eq!(wrong_diffs.len(), 2);
        assert!(wrong_diffs[0].contains("missing `SET search_path"));
        assert!(wrong_diffs[1].contains("search_path=public"));
    }

    #[test]
    fn normalize_sql_predicate_strips_only_enclosing_parens() {
        assert_eq!(
            normalize_sql_predicate("((record_id   IS  NOT NULL))"),
            "record_id IS NOT NULL"
        );
        assert_eq!(
            normalize_sql_predicate("(record_id IS NOT NULL) AND (op <> 'x')"),
            "(record_id IS NOT NULL) AND (op <> 'x')"
        );
        assert_eq!(
            normalize_sql_predicate("record_id IS NOT NULL"),
            "record_id IS NOT NULL"
        );
    }

    #[test]
    fn diff_history_index_catches_invalid_am_columns_predicate_and_flags() {
        let expected = EXPECTED_HISTORY_INDEXES[2];
        // Printed with other spacing and parentheses than the expected key: still the same index.
        let clean = HistoryIndexRow {
            index_name: "changes_record_idx".to_owned(),
            access_method: "btree".to_owned(),
            indisvalid: true,
            indisready: true,
            indisprimary: false,
            indisunique: false,
            has_include_columns: false,
            has_nondefault_options: false,
            has_nondefault_opclass: false,
            key_columns: vec![
                "pg_catalog.jsonb_hash_extended(record_id, hashtext(table_name)::bigint)"
                    .to_owned(),
                "schema_name".to_owned(),
            ],
            predicate: Some("(record_id IS NOT NULL)".to_owned()),
        };
        assert_eq!(diff_history_index(&clean, expected), Vec::<String>::new());

        // Seeded with another column: a different index.
        let other_seed = HistoryIndexRow {
            key_columns: vec![
                "jsonb_hash_extended(record_id, (hashtext(schema_name))::bigint)".to_owned(),
                "schema_name".to_owned(),
            ],
            ..clean
        };
        let diffs = diff_history_index(&other_seed, expected);
        assert_eq!(diffs.len(), 1, "{diffs:?}");
        assert!(diffs[0].contains("key columns"));

        // The hash index of releases up to 0.2.
        let broken = HistoryIndexRow {
            index_name: "changes_record_idx".to_owned(),
            access_method: "hash".to_owned(),
            indisvalid: false,
            indisready: true,
            indisprimary: false,
            indisunique: true,
            has_include_columns: true,
            has_nondefault_options: true,
            has_nondefault_opclass: true,
            key_columns: vec!["record_id".to_owned()],
            predicate: None,
        };
        let diffs = diff_history_index(&broken, expected);
        assert_eq!(diffs.len(), 8, "{diffs:?}");
        assert!(diffs[0].contains("invalid"));
        assert!(diffs[1].contains("hash"));
        assert!(diffs[2].contains("record_id"));
        assert!(diffs[3].contains("predicate"));
        assert!(diffs[4].contains("UNIQUE"));
        assert!(diffs[5].contains("INCLUDE"));
        assert!(diffs[6].contains("sort/nulls"));
        assert!(diffs[7].contains("operator class"));

        let non_unique_pk = HistoryIndexRow {
            index_name: "changes_pkey".to_owned(),
            access_method: "btree".to_owned(),
            indisvalid: true,
            indisready: true,
            indisprimary: true,
            indisunique: false,
            has_include_columns: false,
            has_nondefault_options: false,
            has_nondefault_opclass: false,
            key_columns: vec!["id".to_owned(), "occurred_at".to_owned()],
            predicate: None,
        };
        let pk_diffs = diff_history_index(&non_unique_pk, EXPECTED_HISTORY_PRIMARY_KEY);
        assert_eq!(pk_diffs, vec!["index is missing UNIQUE constraint"]);
    }

    #[test]
    fn diff_function_row_catches_strict_volatility_defaults_and_signature_drift() {
        let spec = FunctionCheckSpec {
            name: "log_event",
            pronargs: 3,
            expected_nargdefaults: 2,
            expected_arg_defaults: Some("NULL::jsonb, NULL::jsonb"),
            expected_rettype: "uuid",
            expected_retset: false,
            expected_volatile: "v",
            expected_arg_names: &["action", "target", "data"],
            expected_arg_modes: &[],
            expected_all_arg_types: &[],
            expected_body: "BEGIN RETURN gen_random_uuid(); END",
            allow_non_owner_execute: true,
        };
        let clean = ProcRow {
            oid: 1,
            prosrc: "BEGIN RETURN gen_random_uuid(); END".to_owned(),
            prosecdef: true,
            proisstrict: false,
            proleakproof: false,
            provolatile: "v".to_owned(),
            proparallel: "u".to_owned(),
            prosupport: 0,
            langname: "plpgsql".to_owned(),
            proconfig: Some(vec![EXPECTED_SEARCH_PATH.to_owned()]),
            owner_name: "auditstream_owner_postgres_a942b37ccfaf".to_owned(),
            rettype_schema: "pg_catalog".to_owned(),
            rettype_name: "uuid".to_owned(),
            proretset: false,
            pronargdefaults: 2,
            arg_defaults: Some("NULL::jsonb, NULL::jsonb".to_owned()),
            arg_names: vec!["action".to_owned(), "target".to_owned(), "data".to_owned()],
            arg_modes: vec![],
            all_arg_types: vec![],
        };
        assert_eq!(diff_function_row(&clean, &spec), Vec::<String>::new());

        let tampered = ProcRow {
            proisstrict: true,
            proleakproof: true,
            provolatile: "i".to_owned(),
            proparallel: "s".to_owned(),
            prosupport: 42,
            langname: "sql".to_owned(),
            rettype_name: "text".to_owned(),
            proretset: true,
            arg_defaults: Some("'{}'::jsonb, NULL::jsonb".to_owned()),
            arg_names: vec!["action".to_owned(), "data".to_owned(), "target".to_owned()],
            arg_modes: vec!["o".to_owned()],
            all_arg_types: vec!["pg_catalog.text".to_owned()],
            ..clean
        };
        let diffs = diff_function_row(&tampered, &spec);
        assert!(diffs.iter().any(|d| d.contains("plpgsql")), "{diffs:?}");
        assert!(diffs.iter().any(|d| d.contains("STRICT")), "{diffs:?}");
        assert!(diffs.iter().any(|d| d.contains("volatility")), "{diffs:?}");
        assert!(diffs.iter().any(|d| d.contains("parallel")), "{diffs:?}");
        assert!(diffs.iter().any(|d| d.contains("LEAKPROOF")), "{diffs:?}");
        assert!(diffs.iter().any(|d| d.contains("SUPPORT")), "{diffs:?}");
        assert!(diffs.iter().any(|d| d.contains("return type")), "{diffs:?}");
        assert!(
            diffs
                .iter()
                .any(|d| d.contains("default argument expressions")),
            "{diffs:?}"
        );
        assert!(
            diffs.iter().any(|d| d.contains("parameter names")),
            "{diffs:?}"
        );
        assert!(
            diffs.iter().any(|d| d.contains("parameter modes")),
            "{diffs:?}"
        );
        assert!(
            diffs.iter().any(|d| d.contains("parameter types")),
            "{diffs:?}"
        );
    }

    #[test]
    fn partition_move_expectations_match_the_generated_triggers() {
        for (expected, generated) in PARTITION_MOVE_TRIGGERS
            .iter()
            .zip(triggers::PARTITION_MOVE_TRIGGERS)
        {
            let name = generated.name;
            assert_eq!(expected.name, name);
            let referencing = match (expected.old_table, expected.new_table) {
                (Some(o), Some(n)) => format!("REFERENCING OLD TABLE AS {o} NEW TABLE AS {n}"),
                (Some(o), None) => format!("REFERENCING OLD TABLE AS {o}"),
                (None, Some(n)) => format!("REFERENCING NEW TABLE AS {n}"),
                (None, None) => String::new(),
            };
            assert_eq!(referencing, generated.referencing, "{name}");
            assert_eq!(expected.before, generated.timing == "BEFORE", "{name}");
            assert_eq!(
                format_event_bits(expected.event_bit),
                generated.event,
                "{name}"
            );
            assert_eq!(expected.for_each_row, generated.level == "ROW", "{name}");
            assert_eq!(expected.when, Some(generated.when), "{name}");
            assert_eq!(
                expected.event_label,
                format!(
                    "{} {} FOR EACH {}",
                    generated.timing, generated.event, generated.level
                )
            );
        }
    }

    #[test]
    fn expected_move_when_matches_server_deparse_shapes() {
        assert_eq!(
            expected_move_when(
                triggers::MoveWhen::PartitionKeyChanged,
                Some(&["b".to_owned()])
            ),
            "(NOT record_image_eq(ROW(old.b), ROW(new.b)))"
        );
        assert_eq!(
            expected_move_when(
                triggers::MoveWhen::PartitionKeyChanged,
                Some(&["\"C\"".to_owned(), "\"order\"".to_owned(), "b".to_owned()])
            ),
            "(NOT record_image_eq(ROW(old.\"C\", old.\"order\", old.b), ROW(new.\"C\", new.\"order\", new.b)))"
        );
        assert_eq!(
            expected_move_when(triggers::MoveWhen::PartitionKeyChanged, None),
            "(NOT record_image_eq(old.*, new.*))"
        );
        assert_eq!(
            expected_move_when(triggers::MoveWhen::TransactionMarked, None),
            "(to_regclass('pg_temp.auditstream_move_tx'::text) IS NOT NULL)"
        );
    }

    #[test]
    fn diff_trigger_modifiers_catches_when_column_filter_deferrable_and_constraint() {
        let row = TriggerCatalogRow {
            tgrelid: 1,
            tgname: "auditstream_update".to_owned(),
            tgenabled: "O".to_owned(),
            tgtype: TRIGGER_TYPE_ROW | TRIGGER_TYPE_UPDATE,
            tgnargs: 0,
            tgargs: Vec::new(),
            tgnewtable: None,
            tgoldtable: None,
            func_schema: DEFAULT_SCHEMA.to_owned(),
            func_name: "capture".to_owned(),
            has_when: true,
            when_sql: Some("true".to_owned()),
            has_column_filter: true,
            tgdeferrable: true,
            tginitdeferred: true,
            is_constraint: true,
        };
        let mut diffs = Vec::new();
        diff_trigger_modifiers(&row, None, &mut diffs);
        assert_eq!(diffs.len(), 4, "{diffs:?}");
        assert!(diffs[0].contains("WHEN"));
        assert!(diffs[1].contains("UPDATE OF"));
        assert!(diffs[2].contains("DEFERRABLE"));
        assert!(diffs[3].contains("CONSTRAINT"));

        let mut diffs = Vec::new();
        diff_trigger_modifiers(&row, Some("(old.b IS DISTINCT FROM new.b)"), &mut diffs);
        assert!(
            diffs[0].contains("WHEN clause is (true), expected"),
            "{diffs:?}"
        );
    }

    #[test]
    fn owner_role_security_helpers_distinguish_safe_creator_admin_and_unsafe_flags() {
        let clean_role = OwnerRoleRow {
            oid: 1,
            rolcanlogin: false,
            rolsuper: false,
            rolcreaterole: false,
            rolcreatedb: false,
            rolreplication: false,
            rolbypassrls: false,
            server_version_num: 170_000,
        };
        assert_eq!(
            unsafe_owner_role_attributes(&clean_role),
            Vec::<&str>::new()
        );

        let bad_role = OwnerRoleRow {
            rolcanlogin: true,
            rolsuper: true,
            rolcreaterole: true,
            rolcreatedb: true,
            rolreplication: true,
            rolbypassrls: true,
            ..clean_role
        };
        assert_eq!(
            unsafe_owner_role_attributes(&bad_role),
            vec![
                "LOGIN",
                "SUPERUSER",
                "CREATEROLE",
                "CREATEDB",
                "REPLICATION",
                "BYPASSRLS"
            ]
        );

        let trusted = vec!["migrator".to_owned()];
        let safe_pg16_creator = OwnerMemberPg16Row {
            member_name: "migrator".to_owned(),
            admin_option: true,
            inherit_option: false,
            set_option: false,
            rolsuper: false,
        };
        assert_eq!(
            format_unsafe_member_pg16(&safe_pg16_creator, &trusted),
            None
        );
        assert_eq!(
            format_unsafe_member_pg16(&safe_pg16_creator, &[]).as_deref(),
            Some("migrator (ADMIN, not a trusted migration role)")
        );
        let superuser_admin = OwnerMemberPg16Row {
            member_name: "postgres".to_owned(),
            rolsuper: true,
            ..safe_pg16_creator
        };
        assert_eq!(format_unsafe_member_pg16(&superuser_admin, &[]), None);

        let unsafe_set = OwnerMemberPg16Row {
            member_name: "migrator".to_owned(),
            set_option: true,
            rolsuper: false,
            ..superuser_admin
        };
        assert_eq!(
            format_unsafe_member_pg16(&unsafe_set, &trusted).as_deref(),
            Some("migrator (SET, ADMIN)")
        );

        let unsafe_bare_member = OwnerMemberPg16Row {
            member_name: "stale".to_owned(),
            admin_option: false,
            inherit_option: false,
            set_option: false,
            rolsuper: false,
        };
        assert_eq!(
            format_unsafe_member_pg16(&unsafe_bare_member, &trusted).as_deref(),
            Some("stale (MEMBER)")
        );
    }

    #[test]
    fn missing_excluded_columns_reports_renamed_or_dropped_columns_deterministically() {
        let live: HashSet<String> = ["id", "status", "secret_hash"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let excluded = vec![
            "status".to_owned(),
            "old_b".to_owned(),
            "old_a".to_owned(),
            "old_b".to_owned(),
        ];
        assert_eq!(
            missing_excluded_columns(&excluded, &live),
            vec!["old_a", "old_b"]
        );
    }

    #[test]
    fn rls_bypass_reasons_and_verify_options_default_cover_all_branches() {
        let default_opts = VerifyOptions::default();
        assert_eq!(default_opts.audit_schema, DEFAULT_SCHEMA);
        assert_eq!(default_opts.tables, Vec::new());
        assert_eq!(default_opts.app_roles, Vec::<String>::new());

        let safe = AppRoleBypassRow {
            rolname: "app_user".to_owned(),
            rolsuper: false,
            rolbypassrls: false,
            can_set_superuser: false,
            can_set_bypassrls: false,
            in_auditstream_owner: false,
            in_table_owner: false,
        };
        assert_eq!(rls_bypass_reasons(&safe), Vec::<&str>::new());

        let direct = AppRoleBypassRow {
            rolsuper: true,
            rolbypassrls: true,
            in_auditstream_owner: true,
            in_table_owner: true,
            ..safe.clone()
        };
        assert_eq!(
            rls_bypass_reasons(&direct),
            vec!["SUPERUSER", "BYPASSRLS", "member of the owner role"]
        );

        let indirect = AppRoleBypassRow {
            can_set_superuser: true,
            can_set_bypassrls: true,
            in_table_owner: true,
            ..safe
        };
        assert_eq!(
            rls_bypass_reasons(&indirect),
            vec![
                "member of SUPERUSER role",
                "member of BYPASSRLS role",
                "member of history table owner"
            ]
        );
    }
}
