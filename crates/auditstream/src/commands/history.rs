//! `auditstream history` command implementation.
//!
//! Queries recorded audit changes from `{schema}.changes` via [`auditstream_pg::reader::lookup`]
//! (newest first, ordered by `occurred_at DESC, id DESC`) and renders them as an aligned table
//! (omitting `before`/`after`), field-level `--diff` blocks, or newline-delimited JSON matching
//! `spec/schemas/event.schema.json`.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{self, IsTerminal as _};

use anyhow::anyhow;
use auditstream_core::{
    Actor, ActorSource, ActorType, CompiledRedaction, Event, Op, RawJson, Redaction, diff, json,
};
use auditstream_pg::PgPool;
use auditstream_pg::reader::{self, HistoryQuery, MAX_LOOKUP_LIMIT, RecordIdFilter};
use auditstream_pg::verify;
use clap::{Args as ClapArgs, ValueEnum};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

use crate::commands::common::{
    connect_database, parse_table_ref, require_database_url, run_async, sanitize_terminal,
};
use crate::config::Config;
use crate::exit::{Exit, ExitCodeExt, write_stdout};
use crate::logging;

/// Default maximum number of history rows returned by `auditstream history`.
const DEFAULT_LIMIT: i64 = 100;

/// Table header labels for `--format table`.
const TABLE_HEADERS: [&str; 7] = [
    "OCCURRED_AT",
    "OP",
    "TABLE",
    "RECORD_ID",
    "ACTOR",
    "ACTOR_SOURCE",
    "CHANGED",
];

/// Output format for `auditstream history`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    /// Human-readable column table (omits `before` and `after`).
    #[default]
    Table,
    /// One compact JSON event per line matching `spec/schemas/event.schema.json`.
    Json,
}

/// Arguments for `auditstream history`.
#[derive(Debug, ClapArgs)]
pub(crate) struct Args {
    /// Filter by audited table (`[schema.]table`, defaults to `public`).
    #[arg(long, value_name = "[SCHEMA.]TABLE")]
    pub(crate) table: Option<String>,

    /// Filter by primary key value (requires `--table`; parsed as JSON first, else string).
    #[arg(long, value_name = "VALUE")]
    pub(crate) record_id: Option<String>,

    /// Filter by actor identifier (matches `actor.id` or `actor.onBehalfOf.id`).
    #[arg(long, value_name = "ID")]
    pub(crate) actor: Option<String>,

    /// Filter by tenant identifier (matches `actor.tenant` or `actor.onBehalfOf.tenant`).
    #[arg(long, value_name = "ID")]
    pub(crate) tenant: Option<String>,

    /// Inclusive lower bound on `occurred_at` (RFC 3339 timestamp or `YYYY-MM-DD` UTC).
    #[arg(long, value_name = "TIME")]
    pub(crate) since: Option<String>,

    /// Exclusive upper bound on `occurred_at` (RFC 3339 timestamp or `YYYY-MM-DD` UTC).
    #[arg(long, value_name = "TIME")]
    pub(crate) until: Option<String>,

    /// Maximum number of events to return (`1..=1000`).
    #[arg(
        long,
        default_value_t = DEFAULT_LIMIT,
        value_name = "N",
        value_parser = clap::value_parser!(i64).range(1..=MAX_LOOKUP_LIMIT)
    )]
    pub(crate) limit: i64,

    /// Output format (`table` or `json`).
    #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
    pub(crate) format: OutputFormat,

    /// Show field-level `before -> after` diffs (`--format table` only).
    #[arg(long)]
    pub(crate) diff: bool,

    #[command(flatten)]
    pub(crate) redaction: RedactionArgs,
}

/// Redaction and payload-omission flags for `auditstream history`.
#[derive(Debug, Default, ClapArgs)]
pub(crate) struct RedactionArgs {
    /// Require configured `[export.redaction]` rules (auto-applied when present; exits 2 if none).
    #[arg(long)]
    pub(crate) redact: bool,

    /// Disable configured `[export.redaction]` rules for break-glass local inspection.
    #[arg(long)]
    pub(crate) unredacted: bool,

    /// Omit `before` and `after` payloads, keeping event metadata and `changed` column names.
    #[arg(long)]
    pub(crate) omit_payload: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RedactionPlan {
    apply_rules: bool,
    omit_payload: bool,
    for_diff: bool,
    rule_count: usize,
}

/// Runs the `history` command.
pub(crate) fn run(args: &Args, config: &Config) -> anyhow::Result<()> {
    let query = build_query(args)?;
    let plan = resolve_redaction_plan(
        args,
        &config.export.redaction,
        &config.export.compiled_redaction,
    )?;
    let db_url = require_database_url(config)?;

    let mut events = run_async(async {
        let pool = connect_database(db_url).await?;
        let result = lookup_events(&pool, config, &query).await;
        pool.close().await;
        result
    })?;

    if events.is_empty() {
        logging::emit_note(config.log_format, config.quiet, "no events matched");
        return Ok(());
    }

    prepare_events(&mut events, plan, &config.export.compiled_redaction)?;
    if plan.apply_rules {
        logging::emit_note(
            config.log_format,
            config.quiet,
            &format_redaction_notice(plan),
        );
    }

    write_output(args, &events)
}

/// Looks up the events of `query`. A `--record-id` that names the whole current key of the table
/// uses the equality the lookup index supports; when nothing matches, the original filter also
/// finds rows recorded under another key.
async fn lookup_events(
    pool: &PgPool,
    config: &Config,
    query: &HistoryQuery,
) -> anyhow::Result<Vec<Event>> {
    let lookup = async |query: &HistoryQuery| {
        reader::lookup(pool, &config.schema, query)
            .await
            .map_err(|err| anyhow!("failed to query audit history: {err}"))
            .exit_code(Exit::Database)
    };

    if let Some(record_id) = current_key_record_id(pool, &config.schema, query).await? {
        let mut by_key = query.clone();
        by_key.record_id_filter = Some(RecordIdFilter::Exact(record_id.clone()));
        let events = lookup(&by_key).await?;
        if !events.is_empty() {
            if matches!(query.record_id_filter, Some(RecordIdFilter::Scalar(_))) {
                logging::emit_note(
                    config.log_format,
                    config.quiet,
                    &format!(
                        "note: matched record_id {}; pass a JSON object for rows recorded under another key",
                        sanitize_terminal(&record_id)
                    ),
                );
            }
            return Ok(events);
        }
    }
    lookup(query).await
}

/// The complete `record_id` that a `--record-id` value stands for under the key the installed
/// triggers of the table record, if it does.
async fn current_key_record_id(
    pool: &PgPool,
    audit_schema: &str,
    query: &HistoryQuery,
) -> anyhow::Result<Option<String>> {
    let (Some(filter), Some(schema), Some(table)) =
        (&query.record_id_filter, &query.schema_name, &query.table)
    else {
        return Ok(None);
    };
    let captures = verify::installed_captures(pool, audit_schema)
        .await
        .map_err(|err| anyhow!("failed to inspect installed auditstream triggers: {err}"))
        .exit_code(Exit::Database)?;
    Ok(captures
        .iter()
        .find(|capture| capture.schema == *schema && capture.table == *table)
        .and_then(|capture| complete_record_id(filter, &capture.primary_key)))
}

fn complete_record_id(filter: &RecordIdFilter, primary_key: &[String]) -> Option<String> {
    match filter {
        RecordIdFilter::Exact(_) => None,
        RecordIdFilter::Scalar(scalar) => {
            let [column] = primary_key else { return None };
            let value: Value = serde_json::from_str(scalar).ok()?;
            let mut object = serde_json::Map::new();
            object.insert(column.clone(), value);
            serde_json::to_string(&object).ok()
        }
        RecordIdFilter::Contains(object) => {
            let keys: serde_json::Map<String, Value> = serde_json::from_str(object).ok()?;
            let complete = !primary_key.is_empty()
                && keys.len() == primary_key.len()
                && primary_key.iter().all(|column| keys.contains_key(column));
            complete.then(|| object.clone())
        }
    }
}

fn write_output(args: &Args, events: &[Event]) -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    match args.format {
        OutputFormat::Table if args.diff => {
            let lines = render_diff_lines(events, should_use_color());
            write_lines(&mut out, &lines)
        }
        OutputFormat::Table => {
            let lines = render_table_lines(events);
            write_lines(&mut out, &lines)
        }
        OutputFormat::Json => write_json_lines(&mut out, events),
    }
}

fn write_lines<W: io::Write>(out: &mut W, lines: &[String]) -> anyhow::Result<()> {
    for line in lines {
        if !write_stdout(out, line.as_bytes())? {
            break;
        }
    }
    Ok(())
}

fn write_json_lines<W: io::Write>(out: &mut W, events: &[Event]) -> anyhow::Result<()> {
    for event in events {
        let mut line = Vec::new();
        event
            .write_json(&mut line)
            .map_err(|err| anyhow!("failed to serialize event JSON: {err}"))
            .exit_code(Exit::Internal)?;
        auditstream_export::escape_line_separators(&mut line);
        line.push(b'\n');
        if !write_stdout(out, &line)? {
            break;
        }
    }
    Ok(())
}

fn build_query(args: &Args) -> anyhow::Result<HistoryQuery> {
    if args.diff && args.format == OutputFormat::Json {
        return Err(anyhow!(
            "--diff is only supported with --format table (JSON output already includes before and after)"
        ))
        .exit_code(Exit::Usage);
    }

    if args.record_id.is_some() && args.table.is_none() {
        return Err(anyhow!("--record-id requires --table <[schema.]table>"))
            .exit_code(Exit::Usage);
    }

    let (schema_name, table) = match args.table.as_deref() {
        Some(raw) => {
            let (schema, tbl) = parse_table_ref(raw, "--table")?;
            (Some(schema), Some(tbl))
        }
        None => (None, None),
    };

    let record_id_filter = match args.record_id.as_deref() {
        Some(raw) => Some(parse_record_id_filter(raw)?),
        None => None,
    };

    let actor_or_on_behalf_of = match args.actor.as_deref() {
        Some("") => {
            return Err(anyhow!("invalid --actor: identifier must not be empty"))
                .exit_code(Exit::Usage);
        }
        Some(id) => Some(id.to_owned()),
        None => None,
    };

    let tenant_or_on_behalf_of = match args.tenant.as_deref() {
        Some("") => {
            return Err(anyhow!("invalid --tenant: identifier must not be empty"))
                .exit_code(Exit::Usage);
        }
        Some(id) => Some(id.to_owned()),
        None => None,
    };

    let from = match args.since.as_deref() {
        Some(raw) => Some(parse_time_flag("--since", raw)?),
        None => None,
    };

    let until = match args.until.as_deref() {
        Some(raw) => Some(parse_time_flag("--until", raw)?),
        None => None,
    };

    if let (Some(since_dt), Some(until_dt)) = (from, until)
        && until_dt <= since_dt
    {
        return Err(anyhow!("--until must be strictly after --since")).exit_code(Exit::Usage);
    }

    Ok(HistoryQuery {
        table,
        schema_name,
        record_id: None,
        record_id_filter,
        actor_id: None,
        actor_or_on_behalf_of,
        tenant: None,
        tenant_or_on_behalf_of,
        from,
        to: None,
        until,
        source: None,
        limit: args.limit,
    })
}

fn resolve_redaction_plan(
    args: &Args,
    redaction: &Redaction,
    compiled: &CompiledRedaction,
) -> anyhow::Result<RedactionPlan> {
    if args.redaction.redact && args.redaction.unredacted {
        return Err(anyhow!("--redact cannot be combined with --unredacted"))
            .exit_code(Exit::Usage);
    }

    if args.diff && args.redaction.omit_payload {
        return Err(anyhow!(
            "--omit-payload cannot be combined with --diff (--diff displays before/after row payloads)"
        ))
        .exit_code(Exit::Usage);
    }

    let has_rules = !compiled.is_empty();
    let rule_count = redaction.rules.len();

    if args.redaction.redact && !has_rules {
        return Err(anyhow!(
            "--redact requires at least one [[export.redaction.rules]] rule in configuration"
        ))
        .exit_code(Exit::Usage);
    }

    Ok(RedactionPlan {
        apply_rules: has_rules && !args.redaction.unredacted,
        omit_payload: args.redaction.omit_payload,
        for_diff: args.diff,
        rule_count,
    })
}

fn populate_diff_changed_if_absent(event: &mut Event) {
    if event.changed.is_none() && event.before.is_some() && event.after.is_some() {
        event.changed = diff::changed(event.before.as_ref(), event.after.as_ref());
    }
}

fn prepare_events(
    events: &mut [Event],
    plan: RedactionPlan,
    compiled: &CompiledRedaction,
) -> anyhow::Result<()> {
    if plan.omit_payload {
        for event in events.iter_mut() {
            event.before = None;
            event.after = None;
        }
    }

    if plan.apply_rules {
        for event in events.iter_mut() {
            if plan.for_diff {
                populate_diff_changed_if_absent(event);
            }
            compiled
                .apply(event)
                .map_err(|err| anyhow!("failed to redact audit event: {err}"))
                .exit_code(Exit::Internal)?;
        }
    }

    Ok(())
}

fn format_redaction_notice(plan: RedactionPlan) -> String {
    let noun = if plan.rule_count == 1 {
        "rule"
    } else {
        "rules"
    };
    if plan.omit_payload {
        format!(
            "redaction active ({} configured {noun}; payloads omitted via --omit-payload)",
            plan.rule_count
        )
    } else {
        format!(
            "redaction active ({} configured {noun}; pass --unredacted to disable)",
            plan.rule_count
        )
    }
}

fn parse_record_id_filter(raw: &str) -> anyhow::Result<RecordIdFilter> {
    if raw.is_empty() {
        return Err(anyhow!("invalid --record-id: value must not be empty")).exit_code(Exit::Usage);
    }

    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => {
            if map.is_empty() {
                return Err(anyhow!(
                    "invalid --record-id: JSON object filter must contain at least one key"
                ))
                .exit_code(Exit::Usage);
            }
            let canonical = serde_json::to_string(&Value::Object(map))
                .map_err(|err| anyhow!("failed to serialize --record-id object: {err}"))
                .exit_code(Exit::Internal)?;
            Ok(RecordIdFilter::Contains(canonical))
        }
        Ok(val @ (Value::Number(_) | Value::String(_) | Value::Bool(_))) => {
            let canonical = serde_json::to_string(&val)
                .map_err(|err| anyhow!("failed to serialize --record-id scalar: {err}"))
                .exit_code(Exit::Internal)?;
            Ok(RecordIdFilter::Scalar(canonical))
        }
        Ok(Value::Array(_) | Value::Null) => Err(anyhow!(
            "invalid --record-id `{raw}`: expected a JSON scalar (string, number, boolean) or JSON object"
        ))
        .exit_code(Exit::Usage),
        Err(_) => {
            let quoted = serde_json::to_string(raw)
                .map_err(|err| anyhow!("failed to encode --record-id string: {err}"))
                .exit_code(Exit::Internal)?;
            Ok(RecordIdFilter::Scalar(quoted))
        }
    }
}

fn parse_time_flag(flag: &str, raw: &str) -> anyhow::Result<OffsetDateTime> {
    if let Ok(dt) = OffsetDateTime::parse(raw, &Rfc3339) {
        return Ok(dt.to_offset(UtcOffset::UTC));
    }

    if let Some(dt) = parse_utc_date_midnight(raw) {
        return Ok(dt);
    }

    Err(anyhow!(
        "invalid {flag} timestamp `{raw}`: expected RFC 3339 (e.g. 2026-06-15T00:00:00Z) or YYYY-MM-DD"
    ))
    .exit_code(Exit::Usage)
}

fn parse_utc_date_midnight(raw: &str) -> Option<OffsetDateTime> {
    let bytes = raw.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }

    let year: i32 = raw[0..4].parse().ok()?;
    let month_num: u8 = raw[5..7].parse().ok()?;
    let day: u8 = raw[8..10].parse().ok()?;
    let month = Month::try_from(month_num).ok()?;
    let date = Date::from_calendar_date(year, month, day).ok()?;
    Some(PrimitiveDateTime::new(date, Time::MIDNIGHT).assume_utc())
}

fn render_table_lines(events: &[Event]) -> Vec<String> {
    let rows: Vec<[String; 7]> = events.iter().map(event_to_table_row).collect();
    let mut widths = TABLE_HEADERS.map(|header| header.chars().count());
    for row in &rows {
        for (col_idx, cell) in row.iter().enumerate() {
            widths[col_idx] = widths[col_idx].max(cell.chars().count());
        }
    }

    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(format_table_line(&TABLE_HEADERS, &widths));
    for row in &rows {
        let refs = [
            row[0].as_str(),
            row[1].as_str(),
            row[2].as_str(),
            row[3].as_str(),
            row[4].as_str(),
            row[5].as_str(),
            row[6].as_str(),
        ];
        lines.push(format_table_line(&refs, &widths));
    }
    lines
}

fn format_table_line(cells: &[&str; 7], widths: &[usize; 7]) -> String {
    let mut line = String::new();
    for (idx, cell) in cells.iter().enumerate() {
        if idx > 0 {
            line.push_str("  ");
        }
        line.push_str(cell);
        if idx + 1 < cells.len() {
            let pad = widths[idx].saturating_sub(cell.chars().count());
            for _ in 0..pad {
                line.push(' ');
            }
        }
    }
    line.push('\n');
    line
}

fn event_to_table_row(event: &Event) -> [String; 7] {
    let occurred_at = format_utc_rfc3339(event.occurred_at);
    let op = format_op(&event.op);
    let table = format_event_table(event);
    let record_id = format_event_record_id(event);
    let actor = format_actor(event.actor.as_ref());
    let actor_source = actor_source_str(event.actor_source).to_owned();
    let changed = match event.changed.as_deref() {
        Some(cols) if !cols.is_empty() => cols
            .iter()
            .map(|col| sanitize_terminal(col))
            .collect::<Vec<_>>()
            .join(","),
        _ => "-".to_owned(),
    };

    [
        occurred_at,
        op,
        table,
        record_id,
        actor,
        actor_source,
        changed,
    ]
}

/// Formats `op` for the terminal. An application action that the current `log_event()` rule
/// rejects (recorded by Auditstream 0.1.x, for example with a leading space or a control
/// character) is shown quoted, with whitespace and control characters escaped, so that it cannot
/// pass for another action or for a database operation.
fn format_op(op: &Op) -> String {
    if op.is_legacy_action() {
        sanitize_terminal(&format!("\"{}\"", op.as_str().escape_debug()))
    } else {
        sanitize_terminal(op.as_str())
    }
}

fn format_event_table(event: &Event) -> String {
    match (&event.schema_name, &event.table_name) {
        (Some(schema), Some(table)) => {
            format!("{}.{}", sanitize_terminal(schema), sanitize_terminal(table))
        }
        (None, Some(table)) => sanitize_terminal(table),
        _ => "-".to_owned(),
    }
}

fn format_event_record_id(event: &Event) -> String {
    event.record_id.as_ref().map_or_else(
        || "-".to_owned(),
        |raw| match json::to_value(raw.get()) {
            Some(val) => format_diff_value(&val),
            None => sanitize_terminal(raw.get()),
        },
    )
}

fn should_use_color() -> bool {
    should_use_color_with(
        io::stdout().is_terminal(),
        std::env::var_os("NO_COLOR").as_deref(),
        std::env::var_os("TERM").as_deref(),
    )
}

fn should_use_color_with(is_tty: bool, no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    if !is_tty {
        return false;
    }
    if no_color.is_some_and(|val| !val.is_empty()) {
        return false;
    }
    if term.is_some_and(|val| val == "dumb") {
        return false;
    }
    true
}

fn paint(text: &str, sgr: &str, use_color: bool) -> String {
    if use_color {
        format!("\x1b[{sgr}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn render_diff_lines(events: &[Event], use_color: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for (idx, event) in events.iter().enumerate() {
        if idx > 0 {
            lines.push("\n".to_owned());
        }
        lines.push(format_diff_header(event, use_color));
        lines.extend(format_diff_body(event, use_color));
    }
    lines
}

fn format_diff_header(event: &Event, use_color: bool) -> String {
    let occurred_at = format_utc_rfc3339(event.occurred_at);
    let safe_op = format_op(&event.op);
    let op_sgr = match safe_op.as_str() {
        "INSERT" => "32",
        "UPDATE" => "33",
        "DELETE" | "TRUNCATE" => "31",
        _ => "36",
    };
    let op = paint(&safe_op, op_sgr, use_color);
    let table = format_event_table(event);
    let record_id = format_event_record_id(event);
    let actor = format_actor(event.actor.as_ref());
    let actor_display = match event.actor_source {
        Some(source) => format!("{actor} ({})", actor_source_str(Some(source))),
        None => actor,
    };

    format!("{occurred_at}  {op}  {table}  {record_id}  {actor_display}\n")
}

fn format_diff_body(event: &Event, use_color: bool) -> Vec<String> {
    let before = event
        .before
        .as_ref()
        .and_then(|raw| json::to_value(raw.get()));
    let after = event
        .after
        .as_ref()
        .and_then(|raw| json::to_value(raw.get()));

    match (before, after) {
        (Some(Value::Object(before_map)), Some(Value::Object(after_map))) => {
            let keys: Vec<String> = match event.changed.as_deref() {
                Some(cols) => cols.to_vec(),
                None => {
                    diff::changed(event.before.as_ref(), event.after.as_ref()).unwrap_or_default()
                }
            };
            if keys.is_empty() {
                return vec!["  (no column changes)\n".to_owned()];
            }
            keys.iter()
                .map(|key| {
                    let safe_key = sanitize_terminal(key);
                    match (before_map.get(key), after_map.get(key)) {
                        (Some(b), Some(a)) => format!(
                            "  {} {safe_key}: {} -> {}\n",
                            paint("~", "33", use_color),
                            paint(&format_diff_value(b), "31", use_color),
                            paint(&format_diff_value(a), "32", use_color),
                        ),
                        (None, Some(a)) => format!(
                            "  {} {safe_key}: {}\n",
                            paint("+", "32", use_color),
                            paint(&format_diff_value(a), "32", use_color),
                        ),
                        (Some(b), None) => format!(
                            "  {} {safe_key}: {}\n",
                            paint("-", "31", use_color),
                            paint(&format_diff_value(b), "31", use_color),
                        ),
                        (None, None) => format!(
                            "  {} {safe_key}: (absent) -> (absent)\n",
                            paint("~", "33", use_color),
                        ),
                    }
                })
                .collect()
        }
        (None, Some(Value::Object(after_map))) => {
            if after_map.is_empty() {
                return vec!["  (empty row)\n".to_owned()];
            }
            after_map
                .iter()
                .map(|(key, val)| {
                    format!(
                        "  {} {}: {}\n",
                        paint("+", "32", use_color),
                        sanitize_terminal(key),
                        paint(&format_diff_value(val), "32", use_color),
                    )
                })
                .collect()
        }
        (Some(Value::Object(before_map)), None) => {
            if before_map.is_empty() {
                return vec!["  (empty row)\n".to_owned()];
            }
            before_map
                .iter()
                .map(|(key, val)| {
                    format!(
                        "  {} {}: {}\n",
                        paint("-", "31", use_color),
                        sanitize_terminal(key),
                        paint(&format_diff_value(val), "31", use_color),
                    )
                })
                .collect()
        }
        (Some(b), Some(a)) => vec![format!(
            "  {} (value): {} -> {}\n",
            paint("~", "33", use_color),
            paint(&format_diff_value(&b), "31", use_color),
            paint(&format_diff_value(&a), "32", use_color),
        )],
        (None, Some(a)) => vec![format!(
            "  {} (value): {}\n",
            paint("+", "32", use_color),
            paint(&format_diff_value(&a), "32", use_color),
        )],
        (Some(b), None) => vec![format!(
            "  {} (value): {}\n",
            paint("-", "31", use_color),
            paint(&format_diff_value(&b), "31", use_color),
        )],
        (None, None) => vec!["  (no row image)\n".to_owned()],
    }
}

fn sanitize_json_value(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Bool(b) => Value::Bool(*b),
        Value::Number(n) => Value::Number(n.clone()),
        Value::String(s) => Value::String(sanitize_terminal(s)),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_json_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (sanitize_terminal(k), sanitize_json_value(v)))
                .collect(),
        ),
    }
}

fn format_diff_value(value: &Value) -> String {
    let clean = sanitize_json_value(value);
    let rendered = serde_json::to_string(&clean).unwrap_or_else(|_| "<unserializable>".to_owned());
    sanitize_terminal(&rendered)
}

fn format_utc_rfc3339(dt: OffsetDateTime) -> String {
    let utc = dt.to_offset(UtcOffset::UTC);
    let mut out = String::with_capacity(27);
    let _ = write!(
        out,
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second(),
        utc.microsecond(),
    );
    out
}

fn format_actor(raw: Option<&RawJson>) -> String {
    let Some(raw) = raw else {
        return "-".to_owned();
    };

    if let Ok(actor) = serde_json::from_str::<Actor>(raw.get()) {
        let base = format!(
            "{}:{}",
            actor_type_str(actor.actor_type),
            sanitize_terminal(&actor.id)
        );
        return match actor.on_behalf_of {
            Some(nested) => format!(
                "{base} for {}:{}",
                actor_type_str(nested.actor_type),
                sanitize_terminal(&nested.id)
            ),
            None => base,
        };
    }

    if let Some(Value::Object(map)) = json::to_value(raw.get())
        && let (Some(actor_type), Some(actor_id)) = (
            map.get("type").and_then(Value::as_str),
            map.get("id").and_then(Value::as_str),
        )
    {
        let base = format!(
            "{}:{}",
            sanitize_terminal(actor_type),
            sanitize_terminal(actor_id)
        );
        if let Some(Value::Object(nested)) = map.get("onBehalfOf")
            && let (Some(nt), Some(ni)) = (
                nested.get("type").and_then(Value::as_str),
                nested.get("id").and_then(Value::as_str),
            )
        {
            return format!(
                "{base} for {}:{}",
                sanitize_terminal(nt),
                sanitize_terminal(ni)
            );
        }
        return base;
    }

    match json::to_value(raw.get()) {
        Some(val) => format_diff_value(&val),
        None => sanitize_terminal(raw.get()),
    }
}

fn actor_type_str(actor_type: ActorType) -> &'static str {
    match actor_type {
        ActorType::User => "user",
        ActorType::ApiKey => "api_key",
        ActorType::AiAgent => "ai_agent",
        ActorType::Service => "service",
        ActorType::System => "system",
    }
}

fn actor_source_str(source: Option<ActorSource>) -> &'static str {
    match source {
        None => "-",
        Some(ActorSource::SetConfig) => "set_config",
        Some(ActorSource::Comment) => "comment",
        Some(ActorSource::Jwt) => "jwt",
        Some(ActorSource::Invalid) => "invalid",
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use auditstream_core::{
        CompiledRedaction, Event, RawJson, Redaction, RedactionMode, RedactionRule,
    };
    use auditstream_pg::reader::RecordIdFilter;

    use super::{
        Args, DEFAULT_LIMIT, OutputFormat, RedactionArgs, RedactionPlan, build_query,
        complete_record_id, format_actor, format_redaction_notice, format_utc_rfc3339,
        parse_record_id_filter, parse_time_flag, prepare_events, render_diff_lines,
        render_table_lines, resolve_redaction_plan, should_use_color_with,
    };
    use crate::commands::common::sanitize_terminal;
    use crate::exit::{Exit, exit_code_for};

    fn base_args() -> Args {
        Args {
            table: None,
            record_id: None,
            actor: None,
            tenant: None,
            since: None,
            until: None,
            limit: DEFAULT_LIMIT,
            format: OutputFormat::Table,
            diff: false,
            redaction: RedactionArgs::default(),
        }
    }

    fn policy_with_rules(rules: Vec<RedactionRule>) -> (Redaction, CompiledRedaction) {
        let redaction = Redaction::new(rules);
        let compiled = redaction.compile().expect("valid test redaction rules");
        (redaction, compiled)
    }

    fn event_from_json(raw: &str) -> Event {
        serde_json::from_str(raw).expect("valid test event JSON")
    }

    #[test]
    fn a_record_id_is_complete_only_for_the_whole_current_key() {
        let key = |columns: &[&str]| columns.iter().map(ToString::to_string).collect::<Vec<_>>();
        let scalar = |json: &str| RecordIdFilter::Scalar(json.to_owned());
        let object = |json: &str| RecordIdFilter::Contains(json.to_owned());

        assert_eq!(
            complete_record_id(&scalar("1"), &key(&["id"])).as_deref(),
            Some(r#"{"id":1}"#)
        );
        assert_eq!(
            complete_record_id(&scalar(r#""a\"b""#), &key(&["we\"ird"])).as_deref(),
            Some(r#"{"we\"ird":"a\"b"}"#)
        );
        let big = "12345678901234567890123";
        assert_eq!(
            complete_record_id(&scalar(big), &key(&["id"])),
            Some(format!(r#"{{"id":{big}}}"#))
        );
        assert_eq!(complete_record_id(&scalar("1"), &key(&["a", "b"])), None);
        assert_eq!(complete_record_id(&scalar("1"), &[]), None);

        let both = r#"{"b":2,"a":1}"#;
        assert_eq!(
            complete_record_id(&object(both), &key(&["a", "b"])).as_deref(),
            Some(both)
        );
        assert_eq!(
            complete_record_id(&object(r#"{"a":1}"#), &key(&["a", "b"])),
            None
        );
        assert_eq!(complete_record_id(&object(both), &key(&["a"])), None);
        assert_eq!(
            complete_record_id(&object(r#"{"c":1}"#), &key(&["a"])),
            None
        );
        assert_eq!(complete_record_id(&object(both), &[]), None);
        assert_eq!(
            complete_record_id(&RecordIdFilter::Exact(both.to_owned()), &key(&["a", "b"])),
            None
        );
    }

    #[test]
    fn record_id_parses_json_first_then_falls_back_to_string() {
        assert_eq!(
            parse_record_id_filter("1").unwrap(),
            RecordIdFilter::Scalar("1".to_owned())
        );
        assert_eq!(
            parse_record_id_filter("\"1\"").unwrap(),
            RecordIdFilter::Scalar("\"1\"".to_owned())
        );
        assert_eq!(
            parse_record_id_filter("inv_42").unwrap(),
            RecordIdFilter::Scalar("\"inv_42\"".to_owned())
        );
        assert_eq!(
            parse_record_id_filter("true").unwrap(),
            RecordIdFilter::Scalar("true".to_owned())
        );
        assert_eq!(
            parse_record_id_filter(r#"{"tenant_id":"t1"}"#).unwrap(),
            RecordIdFilter::Contains(r#"{"tenant_id":"t1"}"#.to_owned())
        );

        for invalid in ["", "null", "[1,2]", "{}"] {
            let err = parse_record_id_filter(invalid).unwrap_err();
            assert_eq!(exit_code_for(&err), Exit::Usage, "input={invalid:?}");
        }
    }

    #[test]
    fn time_flag_accepts_rfc3339_and_utc_date_only() {
        let utc = parse_time_flag("--since", "2026-06-15T12:30:45.123456Z").unwrap();
        assert_eq!(format_utc_rfc3339(utc), "2026-06-15T12:30:45.123456Z");

        let offset = parse_time_flag("--since", "2026-06-15T09:00:00-03:00").unwrap();
        assert_eq!(format_utc_rfc3339(offset), "2026-06-15T12:00:00.000000Z");

        let date_only = parse_time_flag("--since", "2026-06-15").unwrap();
        assert_eq!(format_utc_rfc3339(date_only), "2026-06-15T00:00:00.000000Z");

        for invalid in ["2026-02-30", "2026-6-5", "yesterday", ""] {
            let err = parse_time_flag("--since", invalid).unwrap_err();
            assert_eq!(exit_code_for(&err), Exit::Usage, "input={invalid:?}");
        }
    }

    #[test]
    fn build_query_enforces_table_and_time_range_invariants() {
        let mut no_table = base_args();
        no_table.record_id = Some("1".to_owned());
        assert_eq!(
            exit_code_for(&build_query(&no_table).unwrap_err()),
            Exit::Usage
        );

        let mut unqualified_table = base_args();
        unqualified_table.table = Some("invoice".to_owned());
        let unqualified_query = build_query(&unqualified_table).unwrap();
        assert_eq!(unqualified_query.schema_name.as_deref(), Some("public"));
        assert_eq!(unqualified_query.table.as_deref(), Some("invoice"));

        for bad in ["", ".invoice", "public.", "a.b.c"] {
            let mut bad_table = base_args();
            bad_table.table = Some(bad.to_owned());
            assert_eq!(
                exit_code_for(&build_query(&bad_table).unwrap_err()),
                Exit::Usage,
                "bad={bad:?}"
            );
        }

        let mut diff_json = base_args();
        diff_json.format = OutputFormat::Json;
        diff_json.diff = true;
        assert_eq!(
            exit_code_for(&build_query(&diff_json).unwrap_err()),
            Exit::Usage
        );

        let mut equal_bounds = base_args();
        equal_bounds.since = Some("2026-06-15".to_owned());
        equal_bounds.until = Some("2026-06-15T00:00:00Z".to_owned());
        assert_eq!(
            exit_code_for(&build_query(&equal_bounds).unwrap_err()),
            Exit::Usage
        );

        let mut reversed_bounds = base_args();
        reversed_bounds.since = Some("2026-06-16".to_owned());
        reversed_bounds.until = Some("2026-06-15".to_owned());
        assert_eq!(
            exit_code_for(&build_query(&reversed_bounds).unwrap_err()),
            Exit::Usage
        );

        let mut empty_tenant = base_args();
        empty_tenant.tenant = Some(String::new());
        assert_eq!(
            exit_code_for(&build_query(&empty_tenant).unwrap_err()),
            Exit::Usage
        );

        let mut with_tenant = base_args();
        with_tenant.tenant = Some("org_acme".to_owned());
        let query = build_query(&with_tenant).unwrap();
        assert_eq!(query.tenant, None);
        assert_eq!(query.tenant_or_on_behalf_of.as_deref(), Some("org_acme"));
    }

    #[test]
    fn format_actor_handles_direct_on_behalf_of_and_absent() {
        assert_eq!(format_actor(None), "-");

        let direct = RawJson::from_string(r#"{"type":"user","id":"usr_42"}"#.to_owned()).unwrap();
        assert_eq!(format_actor(Some(&direct)), "user:usr_42");

        let delegated = RawJson::from_string(
            r#"{"type":"ai_agent","id":"bot_7","onBehalfOf":{"type":"user","id":"usr_42"}}"#
                .to_owned(),
        )
        .unwrap();
        assert_eq!(
            format_actor(Some(&delegated)),
            "ai_agent:bot_7 for user:usr_42"
        );
    }

    #[test]
    fn sanitize_cell_neutralizes_ansi_osc_c0_c1_and_bidi_controls() {
        assert_eq!(sanitize_terminal("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(sanitize_terminal("\x1b]52;c;YWJj\x07safe"), "safe");
        assert_eq!(
            sanitize_terminal("\x1b]8;;https://evil.example\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(sanitize_terminal("\u{009B}31mcsi8\u{009B}0m"), "csi8");
        assert_eq!(sanitize_terminal("ok\x08\x07\x00\x7f\u{0085}!"), "ok!");
        assert_eq!(sanitize_terminal("a\rb\nc\td"), "a b c d");
        assert_eq!(
            sanitize_terminal("user\u{202E}nimda\u{202C}\u{2066}x\u{2069}"),
            "usernimdax"
        );
    }

    #[test]
    fn color_detection_respects_tty_no_color_and_dumb_term() {
        assert!(should_use_color_with(
            true,
            None,
            Some(OsStr::new("xterm-256color"))
        ));
        assert!(should_use_color_with(true, Some(OsStr::new("")), None));
        assert!(!should_use_color_with(true, Some(OsStr::new("1")), None));
        assert!(!should_use_color_with(
            false,
            None,
            Some(OsStr::new("xterm-256color"))
        ));
        assert!(!should_use_color_with(true, None, Some(OsStr::new("dumb"))));
    }

    #[test]
    fn render_diff_lines_formats_update_insert_delete_and_truncate() {
        let update = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000001",
                "occurred_at": "2026-06-15T00:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "invoice",
                "op": "UPDATE",
                "record_id": {"id": 1},
                "before": {"id": 1, "amount": 10.50, "status": "draft", "removed_col": "old"},
                "after": {"id": 1, "amount": 12345678901234567890.123456789, "status": "sent", "added_col": "new"},
                "changed": ["amount", "status", "added_col", "removed_col"],
                "actor": {"type": "user", "id": "usr_1"},
                "context": null,
                "actor_source": "set_config",
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );
        let insert = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000002",
                "occurred_at": "2026-06-14T23:59:59.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "invoice",
                "op": "INSERT",
                "record_id": {"id": 1},
                "before": null,
                "after": {"id": 1, "status": "draft"},
                "changed": null,
                "actor": null,
                "context": null,
                "actor_source": null,
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );
        let delete = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000003",
                "occurred_at": "2026-06-14T23:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "invoice",
                "op": "DELETE",
                "record_id": {"id": 2},
                "before": {"id": 2, "status": "void"},
                "after": null,
                "changed": null,
                "actor": {"type": "user", "id": "usr_2"},
                "context": null,
                "actor_source": "comment",
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );
        let truncate = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000004",
                "occurred_at": "2026-06-14T22:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "invoice",
                "op": "TRUNCATE",
                "record_id": null,
                "before": null,
                "after": null,
                "changed": null,
                "actor": null,
                "context": null,
                "actor_source": null,
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );

        let plain = render_diff_lines(&[update.clone(), insert, delete, truncate], false).join("");
        assert!(
            !plain.contains('\x1b'),
            "plain diff must emit zero ESC: {plain:?}"
        );
        assert!(plain.contains("~ amount: 10.50 -> 12345678901234567890.123456789\n"));
        assert!(plain.contains("~ status: \"draft\" -> \"sent\"\n"));
        assert!(plain.contains("+ added_col: \"new\"\n"));
        assert!(plain.contains("- removed_col: \"old\"\n"));
        assert!(plain.contains("+ id: 1\n"));
        assert!(plain.contains("+ status: \"draft\"\n"));
        assert!(plain.contains("- id: 2\n"));
        assert!(plain.contains("- status: \"void\"\n"));
        assert!(plain.contains("(no row image)\n"));

        let colored = render_diff_lines(&[update], true).join("");
        assert!(colored.contains("\x1b[33mUPDATE\x1b[0m"));
        assert!(colored.contains("\x1b[31m\"draft\"\x1b[0m -> \x1b[32m\"sent\"\x1b[0m"));
    }

    fn update_event(before: &str, after: &str) -> Event {
        let mut event = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000009",
                "occurred_at": "2026-06-15T00:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "doc",
                "op": "UPDATE",
                "record_id": {"id": 1},
                "before": null,
                "after": null,
                "changed": null,
                "actor": null,
                "context": null,
                "actor_source": null,
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );
        event.before = Some(RawJson::from_string(before.to_owned()).unwrap());
        event.after = Some(RawJson::from_string(after.to_owned()).unwrap());
        event
    }

    /// The RUSTSEC-2026-0650 shape: each layer hides 120 nested arrays inside a string under the
    /// key `$serde_json::private::RawValue`.
    fn reserved_key_payload(layers: usize) -> String {
        let mut nested = "1".to_owned();
        for _ in 0..layers {
            let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
                .replace('\\', "\\u005c")
                .replace('"', "\\u0022");
            nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
        }
        nested
    }

    /// GHSA-57h7-mmc4-6h35: `--diff` gave the keys `serde_json` reserves a meaning of their own.
    #[test]
    fn diff_shows_keys_that_serde_json_reserves_as_ordinary_keys() {
        let event = update_event(
            r#"{"id":1,"doc":{"$serde_json::private::Number":"1"}}"#,
            r#"{"id":1,"doc":1}"#,
        );
        let out = render_diff_lines(&[event], false).join("");
        assert!(
            out.contains("~ doc: {\"$serde_json::private::Number\":\"1\"} -> 1\n"),
            "{out}"
        );

        let event = update_event(
            r#"{"id":1,"doc":[1]}"#,
            r#"{"id":1,"doc":{"$serde_json::private::RawValue":"[1]"}}"#,
        );
        let out = render_diff_lines(&[event], false).join("");
        assert!(
            out.contains("~ doc: [1] -> {\"$serde_json::private::RawValue\":\"[1]\"}\n"),
            "{out}"
        );
    }

    /// GHSA-57h7-mmc4-6h35: on 0.2.0 to 0.2.8, `--diff` overflowed its stack on this payload.
    #[test]
    fn diff_renders_a_crafted_payload_without_unpacking_it() {
        let event = update_event(
            &format!(r#"{{"id":1,"body":{}}}"#, reserved_key_payload(200)),
            &format!(r#"{{"id":1,"body":{}}}"#, reserved_key_payload(201)),
        );
        let out = render_diff_lines(&[event], false).join("");
        assert!(
            out.contains("  ~ body: {\"$serde_json::private::RawValue\":\""),
            "{}",
            &out[..out.len().min(400)]
        );
    }

    #[test]
    fn table_and_diff_outputs_neutralize_malicious_payloads() {
        let hostile = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000009",
                "occurred_at": "2026-06-15T00:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "inv\u001b[31moice\u001b[0m",
                "op": "UPDATE",
                "record_id": {"id": "1\u009b31m\u202e"},
                "before": {"note": "\u001b[31mred\u001b[0m\u0008old"},
                "after": {"note": "\u001b]52;c;YWJj\u0007new\u009b2J\u202e\r\nline2"},
                "changed": ["note"],
                "actor": {"type": "user", "id": "\u001b]52;c;YWJj\u0007admin\u2066x\u2069"},
                "context": null,
                "actor_source": "set_config",
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );

        let table_out = render_table_lines(std::slice::from_ref(&hostile)).join("");
        let diff_out = render_diff_lines(&[hostile], false).join("");

        for (label, output) in [("table", table_out), ("diff", diff_out)] {
            assert!(
                !output.chars().any(|ch| (ch.is_control() && ch != '\n')
                    || matches!(ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')),
                "{label} output leaked control or BiDi char: {output:?}"
            );
            assert!(output.contains("public.invoice"), "{label}: {output:?}");
            assert!(output.contains("user:adminx"), "{label}: {output:?}");
        }
    }

    #[test]
    fn unterminated_escapes_do_not_swallow_sibling_fields() {
        let hostile = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000010",
                "occurred_at": "2026-06-15T00:00:00.000000Z",
                "source": "db",
                "schema_name": "pub\u001b]52;c;unterminated",
                "table_name": "invoice",
                "op": "UPDATE",
                "record_id": {"a": "x\u009d52;c;unterminated", "b": 42, "c": "end\u009b"},
                "before": {"a": "old", "status": "draft"},
                "after": {"a": "new", "status": "sent"},
                "changed": ["a\u001b]52;c;unterminated", "status"],
                "actor": {
                    "type": "ai_agent",
                    "id": "bot\u001b]0;hide",
                    "onBehalfOf": {"type": "user", "id": "alice"}
                },
                "context": null,
                "actor_source": "set_config",
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );

        let table_out = render_table_lines(std::slice::from_ref(&hostile)).join("");
        let diff_out = render_diff_lines(&[hostile], false).join("");

        for (label, output) in [("table", &table_out), ("diff", &diff_out)] {
            assert!(
                output.contains("pub.invoice"),
                "{label} swallowed table name: {output:?}"
            );
            assert!(
                output.contains(r#"{"a":"x","b":42,"c":"end"}"#),
                "{label} corrupted composite record_id: {output:?}"
            );
            assert!(
                output.contains("ai_agent:bot for user:alice"),
                "{label} erased onBehalfOf attribution: {output:?}"
            );
        }
        assert!(
            table_out.contains("a,status"),
            "table swallowed sibling changed column: {table_out:?}"
        );
    }

    #[test]
    fn resolve_redaction_plan_handles_defaults_and_explicit_flags() {
        let (empty_redaction, empty_compiled) = policy_with_rules(vec![]);
        let (rules_redaction, rules_compiled) = policy_with_rules(vec![
            RedactionRule::for_table("public.invoice", ["ssn"], RedactionMode::Mask),
            RedactionRule::for_table("public.invoice", ["tax_id"], RedactionMode::Remove),
        ]);

        // No rules configured -> inactive by default, explicit --redact fails closed (exit 2).
        let plan = resolve_redaction_plan(&base_args(), &empty_redaction, &empty_compiled).unwrap();
        assert_eq!(
            plan,
            RedactionPlan {
                apply_rules: false,
                omit_payload: false,
                for_diff: false,
                rule_count: 0,
            }
        );

        let mut explicit_redact = base_args();
        explicit_redact.redaction.redact = true;
        assert_eq!(
            exit_code_for(
                &resolve_redaction_plan(&explicit_redact, &empty_redaction, &empty_compiled)
                    .unwrap_err()
            ),
            Exit::Usage
        );

        // --omit-payload without configured rules succeeds without requiring redaction rules,
        // while --redact --omit-payload still fails closed (exit 2) when no rules exist.
        let mut omit_no_rules = base_args();
        omit_no_rules.redaction.omit_payload = true;
        assert_eq!(
            resolve_redaction_plan(&omit_no_rules, &empty_redaction, &empty_compiled).unwrap(),
            RedactionPlan {
                apply_rules: false,
                omit_payload: true,
                for_diff: false,
                rule_count: 0,
            }
        );

        let mut redact_and_omit = base_args();
        redact_and_omit.redaction.redact = true;
        redact_and_omit.redaction.omit_payload = true;
        assert_eq!(
            exit_code_for(
                &resolve_redaction_plan(&redact_and_omit, &empty_redaction, &empty_compiled)
                    .unwrap_err()
            ),
            Exit::Usage
        );
        assert_eq!(
            resolve_redaction_plan(&redact_and_omit, &rules_redaction, &rules_compiled).unwrap(),
            RedactionPlan {
                apply_rules: true,
                omit_payload: true,
                for_diff: false,
                rule_count: 2,
            }
        );

        // Rules configured -> automatically applied, --redact succeeds, --unredacted opts out.
        let auto_plan =
            resolve_redaction_plan(&base_args(), &rules_redaction, &rules_compiled).unwrap();
        assert_eq!(
            auto_plan,
            RedactionPlan {
                apply_rules: true,
                omit_payload: false,
                for_diff: false,
                rule_count: 2,
            }
        );
        assert_eq!(
            resolve_redaction_plan(&explicit_redact, &rules_redaction, &rules_compiled).unwrap(),
            auto_plan
        );

        let mut unredacted = base_args();
        unredacted.redaction.unredacted = true;
        assert!(
            !resolve_redaction_plan(&unredacted, &rules_redaction, &rules_compiled)
                .unwrap()
                .apply_rules
        );
    }

    #[test]
    fn resolve_redaction_plan_rejects_conflicts_and_formats_notices() {
        let (empty_redaction, empty_compiled) = policy_with_rules(vec![]);
        let (rules_redaction, rules_compiled) = policy_with_rules(vec![
            RedactionRule::for_table("public.invoice", ["ssn"], RedactionMode::Mask),
            RedactionRule::for_table("public.invoice", ["tax_id"], RedactionMode::Remove),
        ]);

        // --redact + --unredacted conflicts (exit 2).
        let mut both = base_args();
        both.redaction.redact = true;
        both.redaction.unredacted = true;
        assert_eq!(
            exit_code_for(
                &resolve_redaction_plan(&both, &rules_redaction, &rules_compiled).unwrap_err()
            ),
            Exit::Usage
        );

        // --omit-payload + --diff conflicts (exit 2).
        let mut omit_diff = base_args();
        omit_diff.diff = true;
        omit_diff.redaction.omit_payload = true;
        assert_eq!(
            exit_code_for(
                &resolve_redaction_plan(&omit_diff, &empty_redaction, &empty_compiled).unwrap_err()
            ),
            Exit::Usage
        );

        // Plural and singular notice formatting (with and without --omit-payload).
        let plural_plan =
            resolve_redaction_plan(&base_args(), &rules_redaction, &rules_compiled).unwrap();
        assert_eq!(
            format_redaction_notice(plural_plan),
            "redaction active (2 configured rules; pass --unredacted to disable)"
        );

        let (one_redaction, one_compiled) = policy_with_rules(vec![RedactionRule::for_table(
            "invoice",
            ["ssn"],
            RedactionMode::Mask,
        )]);
        let mut omit_only = base_args();
        omit_only.redaction.omit_payload = true;
        let omit_plan = resolve_redaction_plan(&omit_only, &one_redaction, &one_compiled).unwrap();
        assert!(omit_plan.apply_rules);
        assert!(omit_plan.omit_payload);
        assert_eq!(
            format_redaction_notice(omit_plan),
            "redaction active (1 configured rule; payloads omitted via --omit-payload)"
        );
    }

    #[test]
    fn prepare_events_applies_mask_remove_and_omit_payload() {
        let compiled = CompiledRedaction::compile(&Redaction::new(vec![
            RedactionRule::for_table("public.invoice", ["ssn"], RedactionMode::Mask),
            RedactionRule::for_table("public.invoice", ["tax_id"], RedactionMode::Remove),
        ]))
        .unwrap();

        let original = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000020",
                "occurred_at": "2026-06-15T00:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "invoice",
                "op": "UPDATE",
                "record_id": {"id": 1},
                "before": {"id": 1, "ssn": "111-11-1111", "tax_id": "TX-OLD", "amount": 10.50},
                "after": {"id": 1, "ssn": "222-22-2222", "tax_id": "TX-NEW", "amount": 12345678901234567890.123456789},
                "changed": ["ssn", "tax_id", "amount"],
                "actor": {"type": "user", "id": "usr_1"},
                "context": {"requestId": "req_42"},
                "actor_source": "set_config",
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );

        // 1. Mask + remove redaction applied across json, diff, and table views.
        let mut redacted = vec![original.clone()];
        let apply_plan = RedactionPlan {
            apply_rules: true,
            omit_payload: false,
            for_diff: false,
            rule_count: 2,
        };
        prepare_events(&mut redacted, apply_plan, &compiled).unwrap();

        let json_out = serde_json::to_string(&redacted[0]).unwrap();
        let diff_out = render_diff_lines(&redacted, false).join("");
        let table_out = render_table_lines(&redacted).join("");

        for (label, output) in [
            ("json", &json_out),
            ("diff", &diff_out),
            ("table", &table_out),
        ] {
            assert!(!output.contains("111-11-1111"), "{label} leaked before ssn");
            assert!(!output.contains("222-22-2222"), "{label} leaked after ssn");
            assert!(!output.contains("TX-OLD"), "{label} leaked before tax_id");
            assert!(!output.contains("TX-NEW"), "{label} leaked after tax_id");
            assert!(
                !output.contains("tax_id"),
                "{label} leaked removed column name"
            );
        }
        assert!(json_out.contains(r#""ssn":"[redacted]""#));
        assert!(json_out.contains("12345678901234567890.123456789"));
        assert!(diff_out.contains("~ ssn: \"[redacted]\" -> \"[redacted]\"\n"));
        assert!(diff_out.contains("~ amount: 10.50 -> 12345678901234567890.123456789\n"));
        assert!(table_out.contains("ssn,amount"));

        // 2. --omit-payload strips only before/after, preserving all metadata and filtered changed names.
        let mut omitted = vec![original.clone()];
        let omit_redacted_plan = RedactionPlan {
            apply_rules: true,
            omit_payload: true,
            for_diff: false,
            rule_count: 2,
        };
        prepare_events(&mut omitted, omit_redacted_plan, &compiled).unwrap();
        let mut expected_omitted = original.clone();
        expected_omitted.before = None;
        expected_omitted.after = None;
        expected_omitted.changed = Some(vec!["ssn".to_owned(), "amount".to_owned()]);
        assert_eq!(omitted[0], expected_omitted);

        // 3. --omit-payload with --unredacted strips only before/after and preserves all metadata & changed cols.
        let mut omitted_unredacted = vec![original.clone()];
        let omit_unredacted_plan = RedactionPlan {
            apply_rules: false,
            omit_payload: true,
            for_diff: false,
            rule_count: 2,
        };
        prepare_events(&mut omitted_unredacted, omit_unredacted_plan, &compiled).unwrap();
        let mut expected_unredacted = original;
        expected_unredacted.before = None;
        expected_unredacted.after = None;
        assert_eq!(omitted_unredacted[0], expected_unredacted);
    }

    #[test]
    fn prepare_events_handles_delete_null_changed_fallback_and_empty_changed() {
        let compiled = CompiledRedaction::compile(&Redaction::new(vec![
            RedactionRule::for_table("public.invoice", ["ssn"], RedactionMode::Mask),
            RedactionRule::for_table("public.invoice", ["tax_id"], RedactionMode::Remove),
        ]))
        .unwrap();

        let delete_event = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000022",
                "occurred_at": "2026-06-15T01:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "invoice",
                "op": "DELETE",
                "record_id": {"id": 5},
                "before": {"id": 5, "ssn": "555-55-5555", "tax_id": "TX-DEL"},
                "after": null,
                "changed": null,
                "actor": null,
                "context": null,
                "actor_source": null,
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );
        let null_changed_update = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000023",
                "occurred_at": "2026-06-15T02:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "invoice",
                "op": "UPDATE",
                "record_id": {"id": 6},
                "before": {"id": 6, "ssn": "111-11-1111", "tax_id": "TX-A", "status": "draft"},
                "after": {"id": 6, "ssn": "222-22-2222", "tax_id": "TX-B", "status": "draft"},
                "changed": null,
                "actor": null,
                "context": null,
                "actor_source": null,
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );
        let all_removed_update = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000024",
                "occurred_at": "2026-06-15T03:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "invoice",
                "op": "UPDATE",
                "record_id": {"id": 7},
                "before": {"id": 7, "tax_id": "TX-1", "status": "old"},
                "after": {"id": 7, "tax_id": "TX-2", "status": "new"},
                "changed": ["tax_id"],
                "actor": null,
                "context": null,
                "actor_source": null,
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );

        let diff_plan = RedactionPlan {
            apply_rules: true,
            omit_payload: false,
            for_diff: true,
            rule_count: 2,
        };
        let mut diff_batch = vec![
            delete_event,
            null_changed_update.clone(),
            all_removed_update,
        ];
        prepare_events(&mut diff_batch, diff_plan, &compiled).unwrap();
        let diff_out = render_diff_lines(&diff_batch, false).join("");
        assert!(diff_out.contains("- ssn: \"[redacted]\"\n"), "{diff_out}");
        assert!(
            diff_out.contains("~ ssn: \"[redacted]\" -> \"[redacted]\"\n"),
            "{diff_out}"
        );
        assert!(diff_out.contains("  (no column changes)\n"), "{diff_out}");
        assert!(!diff_out.contains("555-55-5555"));
        assert!(!diff_out.contains("tax_id"));
        assert!(!diff_out.contains("status"));

        // Table output renders `-` for CHANGED when `mode = "remove"` empties `event.changed`.
        let table_lines = render_table_lines(&diff_batch[2..3]);
        assert!(table_lines[1].ends_with("  -\n"), "{:?}", table_lines[1]);

        // Non-diff modes keep `changed: None` untouched (do not synthesize `changed` in JSON/table).
        let json_plan = RedactionPlan {
            apply_rules: true,
            omit_payload: false,
            for_diff: false,
            rule_count: 2,
        };
        let mut json_batch = vec![null_changed_update];
        prepare_events(&mut json_batch, json_plan, &compiled).unwrap();
        assert!(json_batch[0].changed.is_none());
    }

    #[test]
    fn prepare_events_fails_closed_on_non_object_payload() {
        let valid_event = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000020",
                "occurred_at": "2026-06-15T01:00:00.000000Z",
                "source": "db",
                "schema_name": "public",
                "table_name": "invoice",
                "op": "INSERT",
                "record_id": {"id": 1},
                "before": null,
                "after": {"id": 1, "ssn": "111-11-1111"},
                "changed": null,
                "actor": null,
                "context": null,
                "actor_source": null,
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );
        let bad_app_event = event_from_json(
            r#"{
                "event_id": "00000000-0000-4000-8000-000000000021",
                "occurred_at": "2026-06-15T00:00:00.000000Z",
                "source": "app",
                "schema_name": null,
                "table_name": null,
                "op": "batch.run",
                "record_id": null,
                "before": null,
                "after": ["secret_array_entry"],
                "changed": null,
                "actor": null,
                "context": null,
                "actor_source": null,
                "db_user": "postgres",
                "schema_version": 1
            }"#,
        );
        let wildcard = CompiledRedaction::compile(&Redaction::new(vec![RedactionRule::for_all(
            ["ssn"],
            RedactionMode::Mask,
        )]))
        .unwrap();

        let apply_plan = RedactionPlan {
            apply_rules: true,
            omit_payload: false,
            for_diff: false,
            rule_count: 1,
        };
        let mut bad_batch = vec![valid_event.clone(), bad_app_event.clone()];
        let err = prepare_events(&mut bad_batch, apply_plan, &wildcard).unwrap_err();
        assert_eq!(exit_code_for(&err), Exit::Internal);

        // --omit-payload clears the non-object payload before redaction, succeeding safely.
        let omit_plan = RedactionPlan {
            apply_rules: true,
            omit_payload: true,
            for_diff: false,
            rule_count: 1,
        };
        let mut omitted_bad = vec![valid_event, bad_app_event];
        prepare_events(&mut omitted_bad, omit_plan, &wildcard).unwrap();
        assert!(
            omitted_bad
                .iter()
                .all(|ev| ev.before.is_none() && ev.after.is_none())
        );
    }
}
