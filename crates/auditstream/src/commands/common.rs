//! Shared runtime, database connection, specifier parsing, and trigger-spec helpers
//! reused across CLI subcommands.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use anyhow::anyhow;
use auditstream_pg::PgPool;
use auditstream_pg::introspect::{TableInfo, TableKind};
use auditstream_pg::triggers::TableTriggerSpec;
use auditstream_pg::verify::InstalledTableCapture;

use crate::config::{Config, RedactedUrl};
use crate::exit::{Exit, ExitCodeExt};

pub(crate) use crate::commands::sanitize::sanitize_terminal;

/// Runs an async command body on a single-threaded Tokio runtime.
pub(crate) fn run_async<F, T>(fut: F) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| anyhow!("failed to start async runtime: {err}"))
        .exit_code(Exit::Internal)?;

    runtime.block_on(fut)
}

/// Returns the configured database URL or a usage error (exit 2) when missing.
pub(crate) fn require_database_url(config: &Config) -> anyhow::Result<&RedactedUrl> {
    config.database_url.as_ref().ok_or_else(|| {
        crate::exit::tag_error(
            anyhow!(
                "missing database URL: pass --database-url or set AUDITSTREAM_DATABASE_URL / DATABASE_URL"
            ),
            Exit::Usage,
        )
    })
}

/// Connects to PostgreSQL using `db_url`, redacting any embedded password on error.
pub(crate) async fn connect_database(db_url: &RedactedUrl) -> anyhow::Result<PgPool> {
    auditstream_pg::connect(db_url.expose())
        .await
        .map_err(|err| anyhow!("could not connect to database {}: {err}", db_url.redacted()))
        .exit_code(Exit::Database)
}

/// Default PostgreSQL schema assumed for unqualified CLI `--table <name>` flags.
const DEFAULT_TABLE_SCHEMA: &str = "public";

fn parse_single_table(raw: &str, allow_default_schema: bool) -> Option<(String, String)> {
    let mut parts = raw.split('.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(table), None, None) if allow_default_schema && !table.is_empty() => {
            Some((DEFAULT_TABLE_SCHEMA.to_owned(), table.to_owned()))
        }
        (Some(schema), Some(table), None) if !schema.is_empty() && !table.is_empty() => {
            Some((schema.to_owned(), table.to_owned()))
        }
        _ => None,
    }
}

/// Parses a single CLI `[schema.]table` specifier (defaulting unqualified names to `public`).
pub(crate) fn parse_table_ref(raw: &str, label: &str) -> anyhow::Result<(String, String)> {
    parse_single_table(raw, true).ok_or_else(|| {
        crate::exit::tag_error(
            anyhow!("invalid {label} `{raw}`: expected `<table>` or `<schema>.<table>`"),
            Exit::Usage,
        )
    })
}

/// Parses a list of table specifiers.
///
/// CLI entries (`in_config == false`) default unqualified `<table>` to `public.<table>`, while
/// configuration file entries (`in_config == true`) require explicit `<schema>.<table>`.
pub(crate) fn parse_table_refs(
    raw: &[String],
    in_config: bool,
) -> anyhow::Result<Vec<(String, String)>> {
    let allow_default_schema = !in_config;
    let mut parsed = Vec::with_capacity(raw.len());
    for entry in raw {
        let Some(pair) = parse_single_table(entry, allow_default_schema) else {
            let msg = if in_config {
                format!("invalid table specifier `{entry}` in config: expected `<schema>.<table>`")
            } else {
                format!(
                    "invalid table specifier `{entry}`: expected `<table>` or `<schema>.<table>`"
                )
            };
            return Err(anyhow!(msg)).exit_code(Exit::Usage);
        };
        parsed.push(pair);
    }
    Ok(parsed)
}

/// Parses a list of `<schema>.<table>.<column>` excluded column specifiers.
pub(crate) fn parse_exclude_refs(
    raw: &[String],
    in_config: bool,
) -> anyhow::Result<Vec<(String, String, String)>> {
    let suffix = if in_config { " in config" } else { "" };
    let mut parsed = Vec::with_capacity(raw.len());
    for entry in raw {
        let mut parts = entry.split('.');
        let (Some(schema), Some(table), Some(column), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(anyhow!(
                "invalid excluded column specifier `{entry}`{suffix}: expected `<schema>.<table>.<column>`"
            ))
            .exit_code(Exit::Usage);
        };
        if schema.is_empty() || table.is_empty() || column.is_empty() {
            return Err(anyhow!(
                "invalid excluded column specifier `{entry}`{suffix}: expected `<schema>.<table>.<column>`"
            ))
            .exit_code(Exit::Usage);
        }
        parsed.push((schema.to_owned(), table.to_owned(), column.to_owned()));
    }
    Ok(parsed)
}

/// Groups `(schema, table, column)` tuples into a sorted per-table exclusion map.
pub(crate) fn group_excludes_by_table(
    excludes: &[(String, String, String)],
) -> BTreeMap<(String, String), BTreeSet<String>> {
    let mut grouped: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for (schema, table, col) in excludes {
        grouped
            .entry((schema.clone(), table.clone()))
            .or_default()
            .insert(col.clone());
    }
    grouped
}

/// Builds a [`TableTriggerSpec`], marking it partitioned (with the partition key columns from
/// the live catalog, when known) when `info` describes a partitioned table.
pub(crate) fn table_trigger_spec(
    schema: String,
    table: String,
    primary_key: Vec<String>,
    excluded_columns: Vec<String>,
    is_partitioned: bool,
    partition_key_columns: Option<&Vec<String>>,
) -> TableTriggerSpec {
    let mut spec = TableTriggerSpec::new(schema, table, primary_key, excluded_columns);
    if is_partitioned {
        spec = spec.partitioned();
        if let Some(columns) = partition_key_columns {
            spec = spec.with_partition_key_columns(columns.clone());
        }
    }
    spec
}

/// Builds expected [`TableTriggerSpec`]s for installed captures using live catalog metadata
/// when available and falling back to the installed trigger arguments otherwise.
///
/// When `configured_excludes` contains entries for an installed table, those sorted/deduplicated
/// column names replace the live trigger exclusions so `verify` and `status` detect exclusion
/// drift and primary-key exclusions even when `capture.tables` is omitted.
pub(crate) fn build_installed_verify_specs(
    installed: &[InstalledTableCapture],
    configured_excludes: &BTreeMap<(String, String), BTreeSet<String>>,
    introspected_map: &BTreeMap<(String, String), &TableInfo>,
) -> Vec<TableTriggerSpec> {
    installed
        .iter()
        .map(|cap| {
            let key = (cap.schema.clone(), cap.table.clone());
            let (pk, is_part, keys) = introspected_map.get(&key).map_or_else(
                || (cap.primary_key.clone(), cap.is_partitioned, None),
                |info| {
                    (
                        info.primary_key.clone(),
                        info.kind == TableKind::Partitioned,
                        info.partition_key_columns.as_ref(),
                    )
                },
            );
            let excluded = configured_excludes.get(&key).map_or_else(
                || cap.excluded_columns.clone(),
                |cols| cols.iter().cloned().collect(),
            );
            table_trigger_spec(
                cap.schema.clone(),
                cap.table.clone(),
                pk,
                excluded,
                is_part,
                keys,
            )
        })
        .collect()
}

/// Returns configured `capture.exclude` entries whose `(schema, table)` does not match any
/// table in `verified_specs`, sorted deterministically by `(schema, table)`.
pub(crate) fn unmatched_configured_excludes(
    configured_excludes: &BTreeMap<(String, String), BTreeSet<String>>,
    verified_specs: &[TableTriggerSpec],
) -> Vec<(String, String, Vec<String>)> {
    let verified_tables: BTreeSet<(&str, &str)> = verified_specs
        .iter()
        .map(|spec| (spec.schema.as_str(), spec.table.as_str()))
        .collect();
    configured_excludes
        .iter()
        .filter(|((schema, table), _)| {
            !verified_tables.contains(&(schema.as_str(), table.as_str()))
        })
        .map(|((schema, table), cols)| {
            (
                schema.clone(),
                table.clone(),
                cols.iter().cloned().collect(),
            )
        })
        .collect()
}

/// Builds expected [`TableTriggerSpec`]s for configured tables using live catalog metadata.
pub(crate) fn build_configured_verify_specs(
    configured_set: &BTreeSet<(String, String)>,
    configured_excludes: &BTreeMap<(String, String), BTreeSet<String>>,
    introspected_map: &BTreeMap<(String, String), &TableInfo>,
) -> Vec<TableTriggerSpec> {
    configured_set
        .iter()
        .map(|key| {
            let excl: Vec<String> = configured_excludes
                .get(key)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();
            let (pk, is_part, keys) = introspected_map.get(key).map_or_else(
                || (Vec::new(), false, None),
                |info| {
                    (
                        info.primary_key.clone(),
                        info.kind == TableKind::Partitioned,
                        info.partition_key_columns.as_ref(),
                    )
                },
            );
            table_trigger_spec(key.0.clone(), key.1.clone(), pk, excl, is_part, keys)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{parse_exclude_refs, parse_table_ref, parse_table_refs};
    use crate::exit::{Exit, exit_code_for};

    #[test]
    fn cli_table_refs_default_unqualified_names_to_public_while_config_stays_strict() {
        assert_eq!(
            parse_table_ref("invoice", "--table").unwrap(),
            ("public".to_owned(), "invoice".to_owned())
        );
        assert_eq!(
            parse_table_ref("billing.invoice", "--table").unwrap(),
            ("billing".to_owned(), "invoice".to_owned())
        );
        assert_eq!(
            parse_table_refs(&["invoice".to_owned(), "billing.order".to_owned()], false).unwrap(),
            vec![
                ("public".to_owned(), "invoice".to_owned()),
                ("billing".to_owned(), "order".to_owned()),
            ]
        );

        // Config entries remain explicit `<schema>.<table>`.
        let cfg_err = parse_table_refs(&["invoice".to_owned()], true).unwrap_err();
        assert_eq!(exit_code_for(&cfg_err), Exit::Usage);

        // Invalid syntax is always rejected.
        for bad in ["", ".", ".invoice", "public.", "a.b.c"] {
            assert_eq!(
                exit_code_for(&parse_table_ref(bad, "--table").unwrap_err()),
                Exit::Usage,
                "bad={bad:?}"
            );
            assert_eq!(
                exit_code_for(&parse_table_refs(&[bad.to_owned()], false).unwrap_err()),
                Exit::Usage,
                "bad={bad:?}"
            );
        }

        // Excluded columns stay strict `<schema>.<table>.<column>`.
        for bad_excl in ["invoice.secret", "", "public.invoice.", "a.b.c.d"] {
            assert_eq!(
                exit_code_for(&parse_exclude_refs(&[bad_excl.to_owned()], false).unwrap_err()),
                Exit::Usage,
                "bad_excl={bad_excl:?}"
            );
        }
    }

    #[test]
    fn unmatched_configured_excludes_finds_only_unverified_tables() {
        let excludes = super::group_excludes_by_table(&[
            (
                "public".to_owned(),
                "invoice".to_owned(),
                "password_hash".to_owned(),
            ),
            (
                "public".to_owned(),
                "invoce".to_owned(),
                "secret".to_owned(),
            ),
        ]);
        let specs = vec![auditstream_pg::triggers::TableTriggerSpec::new(
            "public",
            "invoice",
            vec!["id".to_owned()],
            vec!["password_hash".to_owned()],
        )];
        assert_eq!(
            super::unmatched_configured_excludes(&excludes, &specs),
            vec![(
                "public".to_owned(),
                "invoce".to_owned(),
                vec!["secret".to_owned()],
            )]
        );
    }
}
