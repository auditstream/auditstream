//! `auditstream verify` command implementation.
//!
//! Runs D7's read-only drift detection and partition coverage checks (the current month and `>= 3` months ahead),
//! formats findings as one line per finding (text) or structured JSON, optionally creates 4 months
//! of future partitions via `--fix` (D8 `ensure_ahead`), and exits `1` when findings meet or exceed
//! the configured `--fail-on` severity threshold (default: `error`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;

use anyhow::anyhow;
use auditstream_pg::introspect::{self, IntrospectOptions, TableInfo};
use auditstream_pg::partitions::{
    self, FIX_MONTHS_AHEAD, HistoryTableStats, MIN_MONTHS_AHEAD, SkipReason,
};
use auditstream_pg::verify::{self, Finding, FindingKind, Severity, VerifyOptions};
use clap::{Args as ClapArgs, ValueEnum};
use serde::Serialize;

use crate::commands::common::{
    build_configured_verify_specs, build_installed_verify_specs, connect_database,
    group_excludes_by_table, parse_exclude_refs, parse_table_refs, require_database_url,
    run_async as run_command_async, sanitize_terminal, unmatched_configured_excludes,
};
use crate::config::Config;
use crate::exit::{Exit, ExitCodeExt, write_stdout};
use crate::logging;

/// Output format for `auditstream verify`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    /// Human-readable one-line-per-finding output.
    #[default]
    Text,
    /// Machine-readable JSON report.
    Json,
}

/// Minimum finding severity that causes `auditstream verify` to fail with exit code `1`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum FailOn {
    /// Fail only when at least one `error` finding is present (warnings exit `0`).
    #[default]
    Error,
    /// Fail when any `error` or `warning` finding is present.
    Warning,
}

/// Arguments for `auditstream verify`.
#[derive(Debug, ClapArgs)]
pub(crate) struct Args {
    /// Output format (`text` or `json`).
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub(crate) format: OutputFormat,

    /// Create missing monthly partitions 4 months ahead before verifying.
    #[arg(long)]
    pub(crate) fix: bool,

    /// Minimum finding severity that causes verification to fail (`error` or `warning`).
    #[arg(long, value_enum, default_value_t = FailOn::Error)]
    pub(crate) fail_on: FailOn,

    /// Application PostgreSQL role to check instead of those in `capture.app_roles` (repeatable).
    #[arg(long, value_name = "ROLE")]
    pub(crate) app_role: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct VerifyJsonReport {
    ok: bool,
    schema: String,
    months_covered_ahead: u32,
    created_partitions: Vec<String>,
    blocked_partitions: Vec<String>,
    repair_sql: Option<String>,
    findings: Vec<VerifyFinding>,
}

#[derive(Debug, Clone, Serialize)]
struct VerifyFinding {
    severity: &'static str,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    table: Option<String>,
    object: String,
    detail: String,
    hint: String,
}

/// Runs the `verify` command.
pub(crate) fn run(args: &Args, config: &Config) -> anyhow::Result<()> {
    run_command_async(run_async(args, config))
}

/// Partitions that `--fix` created, and those it could not create.
#[derive(Debug, Default)]
struct FixedPartitions {
    created: Vec<String>,
    blocked: Vec<String>,
    /// SQL that moves the rows of `changes_default` into monthly partitions.
    repair_sql: Option<String>,
}

async fn ensure_partitions_if_requested(
    pool: &auditstream_pg::PgPool,
    config: &Config,
    fix: bool,
) -> anyhow::Result<FixedPartitions> {
    if !fix {
        return Ok(FixedPartitions::default());
    }
    let ensure = partitions::ensure_ahead(pool, &config.schema, FIX_MONTHS_AHEAD)
        .await
        .map_err(|err| anyhow!("failed to ensure future partitions: {err}"))
        .exit_code(Exit::Database)?;

    let created_partitions: Vec<String> = ensure
        .created
        .iter()
        .map(|ym| ym.partition_name())
        .collect();

    let mut blocked = Vec::new();
    for skipped in &ensure.skipped {
        if let SkipReason::DefaultPartitionConflict { row_count } = skipped.reason {
            let name = skipped.month.partition_name();
            logging::emit_note(
                config.log_format,
                config.quiet,
                &format!(
                    "fix: could not create {name}: changes_default holds {row_count} row(s) of that month"
                ),
            );
            blocked.push(name);
        }
    }

    if created_partitions.is_empty() {
        if blocked.is_empty() {
            logging::emit_note(
                config.log_format,
                config.quiet,
                &format!("fix: partitions already covered {FIX_MONTHS_AHEAD} months ahead"),
            );
        }
    } else {
        logging::emit_note(
            config.log_format,
            config.quiet,
            &format!(
                "fix: created {} partition(s): {}",
                created_partitions.len(),
                created_partitions.join(", ")
            ),
        );
    }
    let repair_sql = partitions::default_repair_sql(pool, &config.schema)
        .await
        .map_err(|err| anyhow!("failed to read changes_default: {err}"))
        .exit_code(Exit::Database)?;
    if let Some(sql) = &repair_sql {
        let shown: Vec<String> = sql.lines().map(sanitize_terminal).collect();
        logging::emit_note(
            config.log_format,
            config.quiet,
            &format!(
                "fix: to move the rows of changes_default into monthly partitions, run as the same role (captured writes wait while it runs):\n\n{}\n",
                shown.join("\n")
            ),
        );
    }
    Ok(FixedPartitions {
        created: created_partitions,
        blocked,
        repair_sql,
    })
}

#[allow(clippy::too_many_lines)]
async fn run_async(args: &Args, config: &Config) -> anyhow::Result<()> {
    let db_url = require_database_url(config)?;

    let configured_tables = parse_table_refs(&config.capture.tables, true)?;
    let configured_excludes = parse_exclude_refs(&config.capture.exclude, true)?;

    let pool = connect_database(db_url).await?;

    // Optional --fix step runs D8's ensure_ahead() before reading verification state.
    let fixed = ensure_partitions_if_requested(&pool, config, args.fix).await?;

    let introspect_opts = IntrospectOptions::with_audit_schema(&config.schema);
    let all_user_schemas: BTreeSet<String> = introspect::user_schemas(&pool, &introspect_opts)
        .await
        .map_err(|err| anyhow!("failed to list database schemas: {err}"))
        .exit_code(Exit::Database)?
        .into_iter()
        .collect();

    let excludes_by_table = group_excludes_by_table(&configured_excludes);

    let specs = if configured_tables.is_empty() {
        logging::emit_note(
            config.log_format,
            config.quiet,
            "note: no capture.tables configured; verifying installed triggers only",
        );
        let installed = verify::installed_captures(&pool, &config.schema)
            .await
            .map_err(|err| anyhow!("failed to inspect installed auditstream triggers: {err}"))
            .exit_code(Exit::Database)?;

        let installed_schemas: Vec<&str> = installed
            .iter()
            .map(|c| c.schema.as_str())
            .filter(|s| all_user_schemas.contains(*s))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let introspected = if installed_schemas.is_empty() {
            Vec::new()
        } else {
            introspect::tables_with_options(&pool, &installed_schemas, &introspect_opts)
                .await
                .map_err(|err| anyhow!("failed to introspect database tables: {err}"))
                .exit_code(Exit::Database)?
        };
        let introspected_map: BTreeMap<(String, String), &TableInfo> = introspected
            .iter()
            .map(|t| ((t.schema.clone(), t.name.clone()), t))
            .collect();

        build_installed_verify_specs(&installed, &excludes_by_table, &introspected_map)
    } else {
        let configured_set: BTreeSet<(String, String)> = configured_tables.into_iter().collect();

        let target_schemas: Vec<&str> = configured_set
            .iter()
            .map(|(s, _)| s.as_str())
            .filter(|s| all_user_schemas.contains(*s))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let introspected = if target_schemas.is_empty() {
            Vec::new()
        } else {
            introspect::tables_with_options(&pool, &target_schemas, &introspect_opts)
                .await
                .map_err(|err| anyhow!("failed to introspect database tables: {err}"))
                .exit_code(Exit::Database)?
        };
        let introspected_map: BTreeMap<(String, String), &TableInfo> = introspected
            .iter()
            .map(|t| ((t.schema.clone(), t.name.clone()), t))
            .collect();

        build_configured_verify_specs(&configured_set, &excludes_by_table, &introspected_map)
    };

    let unmatched_excludes = unmatched_configured_excludes(&excludes_by_table, &specs);
    let mut verify_options = VerifyOptions::new(&config.schema, specs)
        .with_app_roles(config.capture.app_roles.clone())
        .with_unchecked_app_roles(config.capture.unchecked_app_roles.clone())
        .with_reader_roles(config.capture.reader_roles.clone());
    verify_options
        .owner_role
        .clone_from(&config.capture.owner_role);
    verify_options
        .migrator_roles
        .clone_from(&config.capture.migrator_roles);
    let d7_report = verify::check_with_options(&pool, &verify_options)
        .await
        .map_err(|err| anyhow!("failed to run auditstream verification: {err}"))
        .exit_code(Exit::Database)?;

    let history_stats = partitions::history_stats(&pool, &config.schema)
        .await
        .map_err(|err| anyhow!("failed to check partition coverage: {err}"))
        .exit_code(Exit::Database)?;
    pool.close().await;

    let mut findings: Vec<VerifyFinding> = d7_report.findings.iter().map(convert_finding).collect();
    append_cli_findings(
        &mut findings,
        &config.schema,
        &history_stats,
        &unmatched_excludes,
    );

    let failing_count = failing_findings_count(&findings, args.fail_on);
    let ok = failing_count == 0;
    let json_report = VerifyJsonReport {
        ok,
        schema: config.schema.clone(),
        months_covered_ahead: history_stats.months_covered_ahead,
        created_partitions: fixed.created,
        blocked_partitions: fixed.blocked,
        repair_sql: fixed.repair_sql,
        findings,
    };

    let rendered = match args.format {
        OutputFormat::Text => render_text(&json_report),
        OutputFormat::Json => {
            let mut json = serde_json::to_string_pretty(&json_report)
                .map_err(|err| anyhow!("failed to serialize verify JSON: {err}"))
                .exit_code(Exit::Internal)?;
            json.push('\n');
            json
        }
    };

    let mut out = io::stdout().lock();
    write_stdout(&mut out, rendered.as_bytes())?;

    if !ok {
        return Err(anyhow!(
            "verification failed with {failing_count} finding(s)"
        ))
        .exit_code(Exit::CheckFailed);
    }

    Ok(())
}

fn append_cli_findings(
    findings: &mut Vec<VerifyFinding>,
    schema: &str,
    history: &HistoryTableStats,
    unmatched_excludes: &[(String, String, Vec<String>)],
) {
    for (tbl_schema, tbl_name, cols) in unmatched_excludes {
        let fq_table = format!("{tbl_schema}.{tbl_name}");
        findings.push(VerifyFinding {
            severity: "error",
            kind: "invalid_exclusion",
            table: Some(fq_table.clone()),
            object: fq_table.clone(),
            detail: format!(
                "excluded column(s) {} in capture.exclude target table `{fq_table}`, which is not in the verified table set",
                cols.join(", ")
            ),
            hint: "Update capture.exclude to remove primary key, non-existent, or unverified table columns and re-run `auditstream init`."
                .to_owned(),
        });
    }

    if history.exists
        && !history.current_month_covered
        && let Some(month) = history.current_month
    {
        findings.push(VerifyFinding {
            severity: "error",
            kind: "insufficient_partitions",
            table: None,
            object: format!("{schema}.{}", month.partition_name()),
            detail: format!(
                "the partition of the current month ({month}) is missing; new events land in `{schema}.changes_default`"
            ),
            hint: "Run `auditstream verify --fix` to create it. It cannot be created while changes_default holds rows of that month."
                .to_owned(),
        });
    }

    let months_covered_ahead = history.months_covered_ahead;
    if history.exists && months_covered_ahead < MIN_MONTHS_AHEAD {
        findings.push(VerifyFinding {
            severity: "error",
            kind: "insufficient_partitions",
            table: None,
            object: format!("{schema}.changes"),
            detail: format!(
                "only {months_covered_ahead} month(s) covered ahead (minimum required: {MIN_MONTHS_AHEAD})"
            ),
            hint: format!(
                "Run `auditstream verify --fix` to create {FIX_MONTHS_AHEAD} months of future partitions."
            ),
        });
    }

    findings.sort_by(|a, b| {
        severity_rank(a.severity)
            .cmp(&severity_rank(b.severity))
            .then_with(|| a.table.cmp(&b.table))
            .then_with(|| a.object.cmp(&b.object))
            .then_with(|| kind_rank(a.kind).cmp(&kind_rank(b.kind)))
            .then_with(|| a.kind.cmp(b.kind))
            .then_with(|| a.detail.cmp(&b.detail))
    });
}

fn severity_rank(severity: &str) -> u8 {
    match severity {
        "error" => 0,
        "warning" => 1,
        "info" => 2,
        _ => 3,
    }
}

fn kind_rank(kind: &str) -> u8 {
    match kind {
        "missing" => 0,
        "disabled" => 1,
        "outdated" => 2,
        "partitioned_table" => 3,
        "default_partition_rows" => 4,
        "invalid_exclusion" => 5,
        "unsafe_privileges" => 6,
        "invalid_ownership" => 7,
        "tampered_history" => 8,
        "forced_rls" => 9,
        "rls_without_select_policy" => 10,
        "rls_hides_default_partition" => 11,
        "rls_bypassed_by_app_role" => 12,
        "insufficient_partitions" => 13,
        "rls_policy" => 14,
        "late_trigger" => 15,
        _ => 16,
    }
}

fn failing_findings_count(findings: &[VerifyFinding], fail_on: FailOn) -> usize {
    match fail_on {
        FailOn::Error => findings.iter().filter(|f| f.severity == "error").count(),
        FailOn::Warning => findings.iter().filter(|f| f.severity != "info").count(),
    }
}

/// Machine-readable kind and remediation hint of a finding.
fn kind_and_hint(finding: &Finding) -> (&'static str, String) {
    match finding.kind {
        FindingKind::Missing => (
            "missing",
            "Run `auditstream init` and apply the generated migration.".to_owned(),
        ),
        FindingKind::Disabled => (
            "disabled",
            format!(
                "Re-enable `{}` or re-apply the Auditstream migration.",
                finding.object
            ),
        ),
        FindingKind::Outdated => (
            "outdated",
            "Run `auditstream init` and apply the updated migration. If `init` reports the migrations as up to date, apply the latest Auditstream migration again: each run resets the history tables, the functions and the privileges to the generated definition."
                .to_owned(),
        ),
        FindingKind::PartitionedTable => (
            "partitioned_table",
            "Route INSERT, DELETE, and TRUNCATE writes through the parent table instead of child partitions directly."
                .to_owned(),
        ),
        FindingKind::DefaultPartitionRows => (
            "default_partition_rows",
            "Run `auditstream verify --fix`: it prints the SQL that moves the rows into monthly partitions."
                .to_owned(),
        ),
        FindingKind::InvalidExclusion => (
            "invalid_exclusion",
            "Update capture.exclude to remove primary key or non-existent columns and re-run `auditstream init`."
                .to_owned(),
        ),
        FindingKind::UnsafePrivileges => (
            "unsafe_privileges",
            "Re-run `auditstream init` and apply the generated migration, or revoke the extra privileges, role attributes/memberships, or parameter grants. List application roles that need the history in `capture.app_roles`: migrations grant them their privileges and revoke the privileges of every other role. If a reported owner role member runs your Auditstream migrations (for example because the migration role does not own the database), list it in `capture.migrator_roles` instead."
                .to_owned(),
        ),
        FindingKind::InvalidOwnership => (
            "invalid_ownership",
            "Re-run `auditstream init` and apply the generated migration so the database's owner role owns all Auditstream objects (an upgrade from v0.1 moves them off `auditstream_owner`). After a database rename or a restore under another name, `init` reports the migrations as up to date: apply the latest Auditstream migration again (for example with `psql -f`) to hand the objects to the owner role of the new name."
                .to_owned(),
        ),
        FindingKind::TamperedHistory => (
            "tampered_history",
            if finding.table.is_none() {
                "Inspect and drop unexpected helper function overloads from the audit schema."
                    .to_owned()
            } else {
                "Inspect and remove what Auditstream does not create on the history table and its partitions (columns, constraints, triggers, rewrite rules, policies on partitions, publication membership, indexes that use objects outside pg_catalog), or restore a changed column type. The migration stops until then."
                    .to_owned()
            },
        ),
        FindingKind::ForcedRls => (
            "forced_rls",
            format!(
                "Run `ALTER TABLE {} NO FORCE ROW LEVEL SECURITY` so owner role trigger writes and partition maintenance are not blocked.",
                finding.object
            ),
        ),
        FindingKind::RlsWithoutSelectPolicy => (
            "rls_without_select_policy",
            "Create at least one PERMISSIVE SELECT policy on the history table (for example a tenant-scoped policy for app roles and a PERMISSIVE USING (true) policy for `auditstream_exporter`), or disable RLS if unintended."
                .to_owned(),
        ),
        FindingKind::RlsHidesDefaultPartition => (
            "rls_hides_default_partition",
            "Run `auditstream verify` as a role with an exclusively unobstructed PERMISSIVE USING (true) SELECT policy on the history table (such as `auditstream_exporter` or `auditstream_verify`), and scope tenant PERMISSIVE policies to specific application roles rather than `PUBLIC`, so `changes_default` can be inspected reliably."
                .to_owned(),
        ),
        FindingKind::RlsBypassedByAppRole => (
            "rls_bypassed_by_app_role",
            "Use a dedicated NOSUPERUSER NOBYPASSRLS application role that is not a member of the owner role so Row-Level Security policies are enforced on application sessions."
                .to_owned(),
        ),
        FindingKind::RlsPolicy => (
            "rls_policy",
            "Listed for review. Check that you created this policy: Auditstream keeps every policy on the history table, also through upgrades."
                .to_owned(),
        ),
        FindingKind::LateTrigger => (
            "late_trigger",
            "Rename the trigger so that its name sorts before `zz_auditstream_move_begin` (PostgreSQL fires triggers in name order), then run `auditstream verify` again."
                .to_owned(),
        ),
        _ => (
            "unknown",
            "Inspect the finding details and re-run `auditstream init`.".to_owned(),
        ),
    }
}

fn convert_finding(finding: &Finding) -> VerifyFinding {
    let severity = match finding.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Info => "info",
    };
    let (kind, hint) = kind_and_hint(finding);

    VerifyFinding {
        severity,
        kind,
        table: finding.table.clone(),
        object: finding.object.clone(),
        detail: finding.detail.clone(),
        hint,
    }
}

fn render_text(report: &VerifyJsonReport) -> String {
    let mut out = String::new();
    if report.findings.is_empty() {
        let _ = writeln!(out, "ok: no findings");
        return out;
    }

    for finding in &report.findings {
        let scope = sanitize_terminal(finding.table.as_deref().unwrap_or(&finding.object));
        let detail = sanitize_terminal(&finding.detail);
        let hint = sanitize_terminal(&finding.hint);
        let _ = writeln!(
            out,
            "[{}] {}  {}  {} — hint: {}",
            finding.severity, scope, finding.kind, detail, hint
        );
    }
    if report.findings.iter().all(|f| f.severity == "info") {
        let _ = writeln!(out, "ok: no errors or warnings");
    }
    out
}

#[cfg(test)]
mod tests {
    use auditstream_pg::partitions::{HistoryTableStats, YearMonth};
    use auditstream_pg::verify::{Finding, FindingKind, Severity};

    use super::{
        FailOn, VerifyFinding, VerifyJsonReport, append_cli_findings, convert_finding,
        failing_findings_count, render_text,
    };

    fn history(current_month_covered: bool, months_covered_ahead: u32) -> HistoryTableStats {
        HistoryTableStats {
            exists: true,
            current_month: YearMonth::new(2026, 11),
            monthly_partitions: Vec::new(),
            current_month_covered,
            months_covered_ahead,
            default_has_rows: false,
            estimated_rows: 0,
            total_size_bytes: 0,
        }
    }

    #[test]
    fn append_cli_findings_adds_unmatched_excludes_and_sorts_errors_before_warnings() {
        let mut findings = vec![
            VerifyFinding {
                severity: "warning",
                kind: "partitioned_table",
                table: Some("public.orders".to_owned()),
                object: "public.orders".to_owned(),
                detail: "partitioned".to_owned(),
                hint: "route through parent".to_owned(),
            },
            VerifyFinding {
                severity: "error",
                kind: "invalid_ownership",
                table: Some("auditstream.changes".to_owned()),
                object: "auditstream.changes".to_owned(),
                detail: "wrong owner".to_owned(),
                hint: "fix owner".to_owned(),
            },
            VerifyFinding {
                severity: "error",
                kind: "unsafe_privileges",
                table: Some("auditstream.changes".to_owned()),
                object: "auditstream.changes".to_owned(),
                detail: "extra grant".to_owned(),
                hint: "revoke".to_owned(),
            },
        ];
        let unmatched = vec![(
            "public".to_owned(),
            "typo_table".to_owned(),
            vec!["secret".to_owned()],
        )];
        append_cli_findings(&mut findings, "auditstream", &history(true, 1), &unmatched);
        assert_eq!(findings.len(), 5);
        assert_eq!(findings[0].severity, "error");
        assert_eq!(findings[0].kind, "insufficient_partitions");
        // Preserves `FindingKind` declaration order: `unsafe_privileges` before `invalid_ownership`.
        assert_eq!(findings[1].kind, "unsafe_privileges");
        assert_eq!(findings[2].kind, "invalid_ownership");
        assert_eq!(findings[3].kind, "invalid_exclusion");
        assert_eq!(findings[3].object, "public.typo_table");
        assert_eq!(findings[4].severity, "warning");
        assert_eq!(findings[4].kind, "partitioned_table");
    }

    #[test]
    fn partition_findings_need_the_current_month_and_three_months_ahead() {
        let kinds = |stats: &HistoryTableStats| {
            let mut findings = Vec::new();
            append_cli_findings(&mut findings, "auditstream", stats, &[]);
            findings
                .iter()
                .map(|f| (f.kind, f.object.clone()))
                .collect::<Vec<_>>()
        };
        let parent = ("insufficient_partitions", "auditstream.changes".to_owned());
        let current = (
            "insufficient_partitions",
            "auditstream.changes_2026_11".to_owned(),
        );

        assert_eq!(kinds(&history(true, 3)), vec![]);
        assert_eq!(kinds(&history(true, 4)), vec![]);
        assert_eq!(kinds(&history(true, 2)), vec![parent.clone()]);
        assert_eq!(kinds(&history(false, 3)), vec![current.clone()]);
        assert_eq!(kinds(&history(false, 0)), vec![parent, current]);

        let mut absent = history(false, 0);
        absent.exists = false;
        absent.current_month = None;
        assert_eq!(kinds(&absent), vec![]);
    }

    #[test]
    fn failing_findings_count_respects_fail_on_threshold() {
        let warning = VerifyFinding {
            severity: "warning",
            kind: "partitioned_table",
            table: Some("public.orders".to_owned()),
            object: "public.orders".to_owned(),
            detail: "partitioned".to_owned(),
            hint: "route through parent".to_owned(),
        };
        let error = VerifyFinding {
            severity: "error",
            kind: "disabled",
            table: Some("public.invoice".to_owned()),
            object: "public.invoice.auditstream_update".to_owned(),
            detail: "disabled".to_owned(),
            hint: "re-enable".to_owned(),
        };

        assert_eq!(failing_findings_count(&[], FailOn::Error), 0);
        assert_eq!(failing_findings_count(&[], FailOn::Warning), 0);

        let warn_only = [warning.clone()];
        assert_eq!(failing_findings_count(&warn_only, FailOn::Error), 0);
        assert_eq!(failing_findings_count(&warn_only, FailOn::Warning), 1);

        let mixed = [error, warning];
        assert_eq!(failing_findings_count(&mixed, FailOn::Error), 1);
        assert_eq!(failing_findings_count(&mixed, FailOn::Warning), 2);
    }

    #[test]
    fn information_findings_never_fail_verify() {
        let policy = convert_finding(&Finding {
            kind: FindingKind::RlsPolicy,
            severity: Severity::Info,
            table: Some("auditstream.changes".to_owned()),
            object: "auditstream.changes.tenant".to_owned(),
            detail: "Row-Level Security policy `tenant`".to_owned(),
        });
        assert_eq!(policy.kind, "rls_policy");
        assert_eq!(policy.severity, "info");
        let findings = [policy];
        assert_eq!(failing_findings_count(&findings, FailOn::Error), 0);
        assert_eq!(failing_findings_count(&findings, FailOn::Warning), 0);
        let text = render_text(&VerifyJsonReport {
            ok: true,
            schema: "auditstream".to_owned(),
            months_covered_ahead: 3,
            created_partitions: Vec::new(),
            blocked_partitions: Vec::new(),
            repair_sql: None,
            findings: findings.to_vec(),
        });
        assert!(
            text.starts_with("[info] auditstream.changes  rls_policy"),
            "{text}"
        );
        assert!(text.ends_with("ok: no errors or warnings\n"), "{text}");
    }

    #[test]
    fn convert_finding_maps_tampered_history_and_invalid_exclusion() {
        let tampered = convert_finding(&Finding {
            kind: FindingKind::TamperedHistory,
            severity: Severity::Error,
            table: Some("auditstream.changes".to_owned()),
            object: "auditstream.changes.evil_trig".to_owned(),
            detail: "unexpected trigger".to_owned(),
        });
        assert_eq!(tampered.kind, "tampered_history");
        assert_eq!(tampered.severity, "error");
        assert!(tampered.hint.contains("policies on partitions"));

        let overload = convert_finding(&Finding {
            kind: FindingKind::TamperedHistory,
            severity: Severity::Error,
            table: None,
            object: "auditstream.log_event(action text, target text, data text)".to_owned(),
            detail: "unexpected function overload".to_owned(),
        });
        assert_eq!(overload.kind, "tampered_history");
        assert!(overload.hint.contains("overload"));

        let invalid_ex = convert_finding(&Finding {
            kind: FindingKind::InvalidExclusion,
            severity: Severity::Error,
            table: Some("public.invoice".to_owned()),
            object: "public.invoice".to_owned(),
            detail: "missing column".to_owned(),
        });
        assert_eq!(invalid_ex.kind, "invalid_exclusion");
        assert!(invalid_ex.hint.contains("non-existent"));

        for (kind, severity, expected_severity, expected_kind, hint_needle) in [
            (
                FindingKind::ForcedRls,
                Severity::Error,
                "error",
                "forced_rls",
                "NO FORCE ROW LEVEL SECURITY",
            ),
            (
                FindingKind::RlsWithoutSelectPolicy,
                Severity::Error,
                "error",
                "rls_without_select_policy",
                "PERMISSIVE SELECT",
            ),
            (
                FindingKind::RlsHidesDefaultPartition,
                Severity::Warning,
                "warning",
                "rls_hides_default_partition",
                "PERMISSIVE USING (true)",
            ),
            (
                FindingKind::RlsBypassedByAppRole,
                Severity::Warning,
                "warning",
                "rls_bypassed_by_app_role",
                "NOSUPERUSER NOBYPASSRLS",
            ),
        ] {
            let mapped = convert_finding(&Finding {
                kind,
                severity,
                table: Some("auditstream.changes".to_owned()),
                object: "auditstream.changes".to_owned(),
                detail: "rls finding".to_owned(),
            });
            assert_eq!(mapped.severity, expected_severity);
            assert_eq!(mapped.kind, expected_kind);
            assert!(
                mapped.hint.contains(hint_needle),
                "expected {hint_needle:?} in {:?}",
                mapped.hint
            );
        }

        // Verify deterministic `kind_rank` ordering across RLS, partition, and unknown kinds.
        let ordered = [
            "tampered_history",
            "forced_rls",
            "rls_without_select_policy",
            "rls_hides_default_partition",
            "rls_bypassed_by_app_role",
            "insufficient_partitions",
            "future_unknown_kind",
        ];
        for pair in ordered.windows(2) {
            assert!(
                super::kind_rank(pair[0]) < super::kind_rank(pair[1]),
                "expected {} < {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn render_text_sanitizes_control_ansi_and_bidi_sequences() {
        let report = VerifyJsonReport {
            ok: false,
            schema: "auditstream".to_owned(),
            months_covered_ahead: 3,
            created_partitions: Vec::new(),
            blocked_partitions: Vec::new(),
            repair_sql: None,
            findings: vec![VerifyFinding {
                severity: "error",
                kind: "disabled",
                table: Some("public.\x1b[31minv\u{202E}oice\x1b[0m".to_owned()),
                object: "public.inv".to_owned(),
                detail: "bad\x1b]52;c;YWJj\x07\x08detail\u{009B}2J".to_owned(),
                hint: "fix\rnow\u{2066}please\u{2069}".to_owned(),
            }],
        };

        let rendered = render_text(&report);
        assert!(!rendered.contains('\x1b'), "ESC leaked: {rendered:?}");
        assert!(!rendered.contains('\x07'), "BEL leaked: {rendered:?}");
        assert!(!rendered.contains('\x08'), "BS leaked: {rendered:?}");
        assert!(!rendered.contains('\r'), "CR leaked: {rendered:?}");
        assert!(
            !rendered.contains('\u{009B}'),
            "8-bit CSI leaked: {rendered:?}"
        );
        assert!(
            !rendered.contains('\u{202E}'),
            "BiDi RLO leaked: {rendered:?}"
        );
        assert!(
            !rendered.contains('\u{2066}'),
            "BiDi LRI leaked: {rendered:?}"
        );
        assert!(rendered.contains("public.invoice"), "{rendered:?}");
        assert!(rendered.contains("baddetail"), "{rendered:?}");
        assert!(rendered.contains("fix nowplease"), "{rendered:?}");
    }
}
