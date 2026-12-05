//! Capture trigger and actor-resolution SQL generator matching `spec/history-table.md`
//! and `spec/transport.md`.
//!
//! Generates an ordered, deterministic sequence of single SQL statements that install or
//! idempotently replace:
//!
//! - `{schema}.resolve_actor()` — `SECURITY DEFINER`, owned by the database's owner role,
//!   `SET search_path = pg_catalog, pg_temp`, resolving actors in spec precedence order
//!   (`set_config` > trailing comment > `request.jwt.claims.sub` > `NULL`) without ever
//!   aborting writes on malformed payloads.
//! - `{schema}.capture()` — `SECURITY DEFINER`, owned by the database's owner role,
//!   `SET search_path = pg_catalog, pg_temp`, inlining actor resolution from the same Rust
//!   template as `resolve_actor()`, recording statement-level `INSERT` / `DELETE`
//!   (via transition tables, resolving the actor once per statement), row-level `UPDATE`
//!   (skipping no-op and excluded-column-only updates and computing `changed[]` inside a
//!   single-SPI `INSERT ... VALUES`), and statement-level `TRUNCATE`. Decodes unified
//!   `TG_ARGV[0]`/`TG_ARGV[1]` formats (v0.1.x JSON string arrays `'["id"]'`/`'[]'`,
//!   PostgreSQL `text[]` literals `'{a,b}'`/`'{}'`, and plain single column names `'id'`/`''`)
//!   while generated triggers keep emitting v0.1.x JSON arrays so function upgrades require
//!   zero `CREATE OR REPLACE TRIGGER` locks on audited tables.
//! - Per-table `CREATE OR REPLACE TRIGGER` definitions (`auditstream_insert`,
//!   `auditstream_update`, `auditstream_delete`, `auditstream_truncate`), plus, on partitioned
//!   tables, the row-movement triggers in `PARTITION_MOVE_TRIGGERS` (ADR-0011), which call
//!   `{schema}.capture_move()` (so that an earlier release's `capture()` never runs as a `BEFORE`
//!   row trigger): a row-level `BEFORE UPDATE` trigger whose `WHEN` clause compares the binary
//!   image of the columns the partition keys use, so only rows whose partition key may change
//!   reach it, row-level `AFTER DELETE` / `AFTER INSERT`
//!   triggers that store the two halves of a moved row, an `AFTER UPDATE` statement trigger
//!   (with both transition tables) that joins them into one `UPDATE` event, and a `BEFORE`
//!   statement trigger that, in transactions that moved rows, discards what earlier statements
//!   left behind.
//! - The row-movement state lives in temporary tables of the session, created by `capture_move()`
//!   under the owner role the first time a row's partition key changes, plus a per-transaction
//!   marker table (`ON COMMIT DROP`); statements that change no partition key never read or
//!   create it. When audited tables are partitioned the migration makes sure the owner role
//!   may create temporary objects in the database.
//!
//! Actor comment framing uses SQL string builtins with trailing-character and single-`/` fast
//! paths, while base64url and sqlcommenter key alphabet validation uses DFA-cached
//! `pg_catalog.textregexeq(... COLLATE pg_catalog."C", ...)` character classes; length bounds
//! remain explicit outside regexes so PostgreSQL's 255 quantifier cap is never reached.

use crate::ddl::{
    DEFAULT_SCHEMA, OWNER_ROLE_EXPR, check_search_path_pinned_sql, do_block, dollar_tag_avoiding,
    enter_owner_role_sql, pin_search_path_sql, quote_ident, quote_literal, resolve_owner_role_sql,
    restore_prev_role_sql, restore_search_path_sql, role_grant_cleanup_sql, role_grant_setup_sql,
    tx_begin_guard_sql,
};

/// Trigger specification for a single audited PostgreSQL table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableTriggerSpec {
    /// Table schema name (for example `"public"`).
    pub schema: String,

    /// Table name (for example `"invoice"`).
    pub table: String,

    /// Ordered primary key column names; empty when the table has no primary key
    /// (in which case `record_id` is stored as `NULL`).
    pub primary_key: Vec<String>,

    /// Column names excluded from `before`, `after`, and `changed`.
    pub excluded_columns: Vec<String>,

    /// Whether the audited table is a partitioned parent table (`relkind = 'p'`).
    ///
    /// When `true`, triggers pass the parent's `(schema, table)` at generation time as
    /// `TG_ARGV[2]`/`TG_ARGV[3]`. Row-level triggers that PostgreSQL clones onto partitions record
    /// the audited parent's `schema_name`, `table_name`, and `table_oid`: `capture()` finds the
    /// parent through `pg_trigger.tgparentid`, with its current names, and uses the arguments only
    /// to skip that lookup while they name the root of the partition tree, so renaming the table,
    /// its schema, or a partition never makes writes fail (#204).
    pub is_partitioned: bool,

    /// Partition key columns of a partitioned table, at every level of its partition tree,
    /// including the columns that expression keys reference, named as in the parent table and
    /// sorted (ADR-0011). The row-movement trigger only fires for rows where the binary image of
    /// one of them changes. `None` when unknown; the trigger then fires for every row whose
    /// image changes.
    pub partition_key_columns: Option<Vec<String>>,
}

impl TableTriggerSpec {
    /// Creates a trigger specification for a regular (non-partitioned) table.
    pub fn new(
        schema: impl Into<String>,
        table: impl Into<String>,
        primary_key: Vec<String>,
        excluded_columns: Vec<String>,
    ) -> Self {
        Self {
            schema: schema.into(),
            table: table.into(),
            primary_key,
            excluded_columns,
            is_partitioned: false,
            partition_key_columns: None,
        }
    }

    /// Marks this table specification as a partitioned parent table (`relkind = 'p'`).
    #[must_use]
    pub fn partitioned(mut self) -> Self {
        self.is_partitioned = true;
        self
    }

    /// Sets the partition key columns of a partitioned table (see
    /// [`Self::partition_key_columns`]); they are sorted and deduplicated. An empty list means
    /// unknown.
    #[must_use]
    pub fn with_partition_key_columns(mut self, columns: Vec<String>) -> Self {
        let mut columns = columns;
        columns.sort();
        columns.dedup();
        self.partition_key_columns = (!columns.is_empty()).then_some(columns);
        self
    }

    /// Returns any primary key column names also listed in [`Self::excluded_columns`],
    /// sorted and deduplicated for deterministic diagnostics.
    #[must_use]
    pub fn excluded_primary_key_columns(&self) -> Vec<&str> {
        let mut bad: Vec<&str> = self
            .excluded_columns
            .iter()
            .filter(|col| self.primary_key.iter().any(|pk| pk == *col))
            .map(String::as_str)
            .collect();
        bad.sort_unstable();
        bad.dedup();
        bad
    }
}

/// Configuration for [`generate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerOptions {
    /// Audit history schema name (defaults to [`DEFAULT_SCHEMA`], `"auditstream"`).
    pub audit_schema: String,

    /// Audited tables to attach capture triggers to.
    pub tables: Vec<TableTriggerSpec>,

    /// Owner role of the history schema; `None` derives it from the database, matching
    /// [`crate::ddl::DdlOptions::owner_role`].
    pub owner_role: Option<String>,
}

impl Default for TriggerOptions {
    fn default() -> Self {
        Self::new(DEFAULT_SCHEMA, Vec::new())
    }
}

impl TriggerOptions {
    /// Creates [`TriggerOptions`] targeting the given audit schema and audited tables.
    pub fn new(audit_schema: impl Into<String>, tables: Vec<TableTriggerSpec>) -> Self {
        Self {
            audit_schema: audit_schema.into(),
            tables,
            owner_role: None,
        }
    }

    /// Uses `owner_role` instead of the derived per-database owner role.
    #[must_use]
    pub fn with_owner_role(mut self, owner_role: impl Into<String>) -> Self {
        self.owner_role = Some(owner_role.into());
        self
    }
}

/// Generates the ordered list of single SQL statements that install or idempotently update
/// `resolve_actor()`, `capture()`, and per-table capture triggers.
///
/// Output is completely deterministic and returns one statement per `Vec` element so
/// downstream migration writers (for example Drizzle's statement-breakpoint format) can
/// emit each statement cleanly. Re-running the returned statements succeeds and leaves
/// exactly one trigger per event (`CREATE OR REPLACE TRIGGER`).
///
/// Callers MUST execute the returned statements sequentially inside a single transaction
/// (`BEGIN; ... COMMIT;`) so any temporary owner role self-grant acquired for a
/// non-superuser migrator is atomic and cleanly revoked before commit.
///
/// When installing both the history schema (D2) and capture triggers (D3) together, prefer
/// [`crate::migrations::install_statements`] or [`crate::migrations::render_install_sql`]
/// instead of manually combining [`crate::ddl::generate`] with this function.
pub fn generate(options: &TriggerOptions) -> Vec<String> {
    let body = generate_body(options);
    let mut stmts = Vec::with_capacity(body.len() + 7);
    stmts.push(pin_search_path_sql());
    stmts.push(check_search_path_pinned_sql());
    stmts.push(tx_begin_guard_sql());
    stmts.push(resolve_owner_role_sql(options.owner_role.as_deref()));
    stmts.push(role_grant_setup_sql(
        "auditstream._triggers_granted_self",
        "Auditstream trigger statements",
        false,
    ));
    stmts.extend(body);
    stmts.push(role_grant_cleanup_sql("auditstream._triggers_granted_self"));
    stmts.push(restore_search_path_sql());
    stmts
}

/// Generates trigger functions (created and ACL-sanitized under the owner role) and per-table
/// trigger definitions without transaction-marker, owner role resolution, or role self-grant
/// wrapper blocks (used by migration composers that already manage them).
pub(crate) fn generate_body(options: &TriggerOptions) -> Vec<String> {
    let schema_q = quote_ident(&options.audit_schema);
    let schema_lit = quote_literal(&options.audit_schema);
    let owner_lit = OWNER_ROLE_EXPR;

    let mut stmts = Vec::with_capacity(8 + options.tables.len() * 4);
    stmts.push(reconcile_trigger_functions_ownership_sql(
        &schema_lit,
        owner_lit,
    ));
    stmts.push(enter_owner_role_sql(owner_lit));
    stmts.push(resolve_actor_sql(&schema_q));
    stmts.push(capture_function_sql(&schema_q));
    stmts.push(capture_move_function_sql(&schema_q, &schema_lit));
    stmts.push(harden_trigger_functions_acls_sql(&schema_lit));
    stmts.push(restore_prev_role_sql());
    if options.tables.iter().any(|t| t.is_partitioned) {
        stmts.push(owner_temporary_privilege_sql(owner_lit));
    }

    if !options.tables.is_empty() {
        stmts.push(grant_temp_trigger_exec_if_noinherit_sql(
            &schema_lit,
            owner_lit,
        ));
        for table in &options.tables {
            append_table_triggers(&mut stmts, &schema_q, table);
        }
        stmts.push(revoke_temp_trigger_exec_if_noinherit_sql(
            &schema_lit,
            owner_lit,
        ));
    }

    stmts
}

fn append_table_triggers(stmts: &mut Vec<String>, schema_q: &str, table: &TableTriggerSpec) {
    let table_fq = format!(
        "{}.{}",
        quote_ident(&table.schema),
        quote_ident(&table.table)
    );
    let pk_arg = quote_literal(&encode_json_string_array(&table.primary_key));
    let mut excluded_sorted = table.excluded_columns.clone();
    excluded_sorted.sort();
    excluded_sorted.dedup();
    let ex_arg = quote_literal(&encode_json_string_array(&excluded_sorted));
    let args = if table.is_partitioned {
        format!(
            "{pk_arg}, {ex_arg}, {}, {}",
            quote_literal(&table.schema),
            quote_literal(&table.table)
        )
    } else {
        format!("{pk_arg}, {ex_arg}")
    };

    stmts.push(format!(
        "CREATE OR REPLACE TRIGGER auditstream_insert\n  \
         AFTER INSERT ON {table_fq}\n  \
         REFERENCING NEW TABLE AS new_rows\n  \
         FOR EACH STATEMENT\n  \
         EXECUTE FUNCTION {schema_q}.capture({args})"
    ));

    stmts.push(format!(
        "CREATE OR REPLACE TRIGGER auditstream_update\n  \
         AFTER UPDATE ON {table_fq}\n  \
         FOR EACH ROW\n  \
         EXECUTE FUNCTION {schema_q}.capture({args})"
    ));

    stmts.push(format!(
        "CREATE OR REPLACE TRIGGER auditstream_delete\n  \
         AFTER DELETE ON {table_fq}\n  \
         REFERENCING OLD TABLE AS old_rows\n  \
         FOR EACH STATEMENT\n  \
         EXECUTE FUNCTION {schema_q}.capture({args})"
    ));

    stmts.push(format!(
        "CREATE OR REPLACE TRIGGER auditstream_truncate\n  \
         AFTER TRUNCATE ON {table_fq}\n  \
         FOR EACH STATEMENT\n  \
         EXECUTE FUNCTION {schema_q}.capture({args})"
    ));

    // Row movement (ADR-0011): PostgreSQL turns an UPDATE that changes a row's partition into a
    // DELETE plus an INSERT that fire neither `auditstream_update` nor the parent's INSERT and
    // DELETE statement triggers. The row-level BEFORE UPDATE trigger fires only for rows whose
    // partition key changes; the row pair, cloned to every partition, stores the two halves of a
    // moved row; the AFTER UPDATE statement trigger joins them into one UPDATE event; in
    // transactions that moved rows, the BEFORE statement trigger discards leftovers of earlier
    // statements.
    if table.is_partitioned {
        stmts.push(drop_obsolete_move_triggers_sql(table));
        for trigger in &PARTITION_MOVE_TRIGGERS {
            let referencing = if trigger.referencing.is_empty() {
                String::new()
            } else {
                format!("{}\n  ", trigger.referencing)
            };
            let when = move_trigger_when_sql(trigger.when, table);
            stmts.push(format!(
                "CREATE OR REPLACE TRIGGER {}\n  \
                 {} {} ON {table_fq}\n  \
                 {referencing}FOR EACH {}\n  \
                 WHEN ({when})\n  \
                 EXECUTE FUNCTION {schema_q}.{MOVE_FUNCTION}({args})",
                trigger.name, trigger.timing, trigger.event, trigger.level
            ));
        }
    }
}

/// Drops row-movement triggers that earlier development versions of ADR-0011 installed and this
/// version no longer uses, if present.
fn drop_obsolete_move_triggers_sql(table: &TableTriggerSpec) -> String {
    let table_lit = quote_literal(&format!(
        "{}.{}",
        quote_ident(&table.schema),
        quote_ident(&table.table)
    ));
    let names = OBSOLETE_MOVE_TRIGGERS
        .iter()
        .map(|n| quote_literal(n))
        .collect::<Vec<_>>()
        .join(", ");
    do_block(&format!(
        "DECLARE
  v_name name;
BEGIN
  FOR v_name IN
    SELECT t.tgname
      FROM pg_catalog.pg_trigger AS t
     WHERE t.tgrelid = pg_catalog.to_regclass({table_lit})
       AND NOT t.tgisinternal
       AND t.tgname IN ({names})
     ORDER BY t.tgname
  LOOP
    EXECUTE pg_catalog.format('DROP TRIGGER %I ON %s', v_name, {table_lit});
  END LOOP;
END"
    ))
}

/// Lets the owner role create the temporary row-movement state of each session: grants
/// `TEMPORARY` on the current database when the role does not already have it (it usually has
/// it through `PUBLIC`), and fails the migration when the migrating role cannot grant it.
fn owner_temporary_privilege_sql(owner_lit: &str) -> String {
    do_block(&format!(
        "BEGIN
  IF NOT pg_catalog.has_database_privilege({owner_lit}, pg_catalog.current_database(), 'TEMPORARY') THEN
    BEGIN
      EXECUTE pg_catalog.format(
        'GRANT TEMPORARY ON DATABASE %I TO %I',
        pg_catalog.current_database(),
        {owner_lit}
      );
    EXCEPTION WHEN insufficient_privilege THEN
      NULL;
    END;
    IF NOT pg_catalog.has_database_privilege({owner_lit}, pg_catalog.current_database(), 'TEMPORARY') THEN
      RAISE EXCEPTION 'auditstream: role % needs the TEMPORARY privilege on database % to record row movement on partitioned tables, and this role cannot grant it',
        {owner_lit}, pg_catalog.current_database()
        USING ERRCODE = '42501',
              HINT = pg_catalog.format(
                'Run GRANT TEMPORARY ON DATABASE %I TO %I as the database owner or a superuser, then apply this migration again.',
                pg_catalog.current_database(),
                {owner_lit}
              );
    END IF;
  END IF;
END"
    ))
}

/// How the `WHEN` clause of a row-movement trigger is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MoveWhen {
    /// The binary image of the columns that the partition keys use, at every level, differs
    /// between `OLD` and `NEW` (`record_image_eq`): PostgreSQL routes a row with the key's own
    /// collation, operator class or expression, which can tell apart values that the column's
    /// `=` calls equal, but never two values with the same image. Without known key columns the
    /// whole row is compared.
    PartitionKeyChanged,
    /// The `BEFORE UPDATE` row trigger flagged, at the current trigger depth, a row whose
    /// partition key changed and whose halves are about to be queued.
    RowFlagged,
    /// Like [`Self::RowFlagged`], and clears the flag: the `INSERT` half is the last half of a
    /// move.
    RowFlaggedTake,
    /// The transaction created its row-movement marker table.
    TransactionMarked,
}

/// One row-movement trigger installed on partitioned tables (ADR-0011).
#[derive(Debug, Clone, Copy)]
pub(crate) struct MoveTrigger {
    pub(crate) name: &'static str,
    pub(crate) timing: &'static str,
    pub(crate) event: &'static str,
    pub(crate) level: &'static str,
    pub(crate) referencing: &'static str,
    pub(crate) when: MoveWhen,
}

/// Name of the custom setting that flags, per trigger depth, a row whose partition key changed
/// between its `BEFORE UPDATE` trigger and the queueing of its two halves. A depth is flagged by
/// the character `chr(48 + depth % 75)` (`'0'` to `'z'`), which keeps the `WHEN` clauses cheap to
/// prepare in every encoding; depths 75 apart share a flag, which only matters for chains of more
/// than 75 nested triggers inside one row's `BEFORE` triggers. It only decides which
/// row events PostgreSQL queues: a value the session sets itself can only queue more events, which
/// record nothing, never decide what is recorded or make a statement fail.
pub(crate) const MOVE_FLAG_SETTING: &str = "auditstream.move";

/// Name of the trigger function that the row-movement triggers call (ADR-0011). It is separate
/// from `capture()` so that a migration of an earlier release, which replaces `capture()` but does
/// not know this function, never makes the `BEFORE UPDATE` row trigger run a `capture()` that
/// returns `NULL` (and so silently cancels the update). The function always returns `NEW` from the
/// `BEFORE UPDATE` row trigger, and records nothing unless `capture()` carries
/// [`MOVE_PROTOCOL_TOKEN`].
pub(crate) const MOVE_FUNCTION: &str = "capture_move";

/// Marker at the start of the body of the `capture()` that cooperates with `capture_move()`: it
/// claims halves in its `INSERT` and `DELETE` statement triggers. `capture_move()` starts no
/// transaction's row-movement state while `capture()` lacks it (after an earlier release's
/// migration replaced `capture()`), so moves are then recorded as they were before ADR-0011: not
/// at all.
pub(crate) const MOVE_PROTOCOL_TOKEN: &str = "auditstream:row-movement-protocol:1";

/// Name of the per-transaction marker table (`ON COMMIT DROP`) that `capture()` creates under
/// the owner role in the session's temporary schema the first time a transaction changes a
/// partition key.
pub(crate) const MOVE_MARKER_TABLE: &str = "auditstream_move_tx";

/// Row-movement triggers installed only on partitioned tables (ADR-0011). The `BEFORE UPDATE`
/// row trigger is named to sort after other `BEFORE UPDATE` row triggers, which PostgreSQL fires
/// in name order, so it sees partition keys they set. `auditstream_move_end` references both
/// transition tables of the `UPDATE`, which contain the old and new versions of every row the
/// statement moved, and checks the stored halves against them. `auditstream_move_reset` fires
/// only in transactions that moved rows, at the start of every statement on the table, and
/// discards what an earlier statement of the same trigger depth left behind.
pub(crate) const PARTITION_MOVE_TRIGGERS: [MoveTrigger; 5] = [
    MoveTrigger {
        name: "zz_auditstream_move_begin",
        timing: "BEFORE",
        event: "UPDATE",
        level: "ROW",
        referencing: "",
        when: MoveWhen::PartitionKeyChanged,
    },
    MoveTrigger {
        name: "auditstream_move_end",
        timing: "AFTER",
        event: "UPDATE",
        level: "STATEMENT",
        referencing: "REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows",
        when: MoveWhen::TransactionMarked,
    },
    MoveTrigger {
        name: "auditstream_move_delete",
        timing: "AFTER",
        event: "DELETE",
        level: "ROW",
        referencing: "",
        when: MoveWhen::RowFlagged,
    },
    MoveTrigger {
        name: "auditstream_move_insert",
        timing: "AFTER",
        event: "INSERT",
        level: "ROW",
        referencing: "",
        when: MoveWhen::RowFlaggedTake,
    },
    MoveTrigger {
        name: "auditstream_move_reset",
        timing: "BEFORE",
        event: "INSERT OR UPDATE OR DELETE",
        level: "STATEMENT",
        referencing: "",
        when: MoveWhen::TransactionMarked,
    },
];

/// Number of row-movement triggers installed on each audited partitioned table, in addition to
/// the four capture triggers every audited table has.
pub const PARTITION_MOVE_TRIGGER_COUNT: usize = PARTITION_MOVE_TRIGGERS.len();

/// Row-movement triggers of earlier development versions of ADR-0011, dropped by the refresh
/// migration.
pub(crate) const OBSOLETE_MOVE_TRIGGERS: [&str; 3] = [
    "auditstream_move_begin",
    "auditstream_insert_begin",
    "auditstream_delete_begin",
];

/// Builds the `WHEN` condition of a row-movement trigger on `table`.
pub(crate) fn move_trigger_when_sql(when: MoveWhen, table: &TableTriggerSpec) -> String {
    let flag = quote_literal(MOVE_FLAG_SETTING);
    // Operators are schema-qualified: PostgreSQL binds them when it creates the trigger, with the
    // migrating session's `search_path`. `OPERATOR()` gives every operator the same precedence, so
    // the parentheses are needed.
    let depth_char = "pg_catalog.chr(48 OPERATOR(pg_catalog.+) (pg_catalog.pg_trigger_depth() OPERATOR(pg_catalog.%) 75))";
    let flagged = format!(
        "pg_catalog.strpos(pg_catalog.current_setting({flag}, true), {depth_char}) OPERATOR(pg_catalog.>) 0"
    );
    match when {
        MoveWhen::PartitionKeyChanged => match &table.partition_key_columns {
            Some(columns) if !columns.is_empty() => {
                let image = |row: &str| {
                    columns
                        .iter()
                        .map(|c| format!("{row}.{}", quote_ident(c)))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                format!(
                    "NOT pg_catalog.record_image_eq(ROW({}), ROW({}))",
                    image("OLD"),
                    image("NEW")
                )
            }
            _ => "NOT pg_catalog.record_image_eq(OLD, NEW)".to_owned(),
        },
        MoveWhen::RowFlagged => flagged,
        MoveWhen::RowFlaggedTake => format!(
            "{flagged} AND pg_catalog.set_config({flag}, pg_catalog.replace(pg_catalog.current_setting({flag}, true), {depth_char}, ''), true) IS NOT NULL"
        ),
        MoveWhen::TransactionMarked => format!(
            "pg_catalog.to_regclass({}) IS NOT NULL",
            quote_literal(&format!("pg_temp.{MOVE_MARKER_TABLE}"))
        ),
    }
}

pub(crate) fn encode_json_string_array(items: &[String]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('"');
        for ch in item.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
    out.push(']');
    out
}

/// Reconciles pre-existing ownership of `resolve_actor()` and `capture()` as the caller role
/// *before* entering `SET LOCAL ROLE` the owner role for `CREATE OR REPLACE FUNCTION`.
fn reconcile_trigger_functions_ownership_sql(schema_lit: &str, owner_lit: &str) -> String {
    do_block(&format!(
        "DECLARE
  caller name := current_user;
  fn_name name;
  need_reconcile boolean := false;
  granted_schema_usage boolean := false;
BEGIN
  SELECT EXISTS (
    SELECT 1 FROM pg_catalog.pg_proc p
    JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
     WHERE n.nspname = {schema_lit}
       AND p.proname IN ('resolve_actor', 'capture', 'capture_move')
       AND p.prokind = 'f'
       AND p.pronargs = 0
       AND p.proowner OPERATOR(pg_catalog.<>) {owner_lit}::pg_catalog.regrole::pg_catalog.oid
  ) INTO need_reconcile;

  IF NOT need_reconcile THEN
    RETURN;
  END IF;

  IF NOT pg_catalog.pg_has_role(caller, {owner_lit}, 'USAGE') THEN
    IF NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_namespace n
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(n.nspacl, pg_catalog.acldefault('n', n.nspowner))
      ) AS a
       WHERE n.nspname = {schema_lit}
         AND a.grantee <> 0
         AND pg_catalog.pg_get_userbyid(a.grantee)::text = caller::text
         AND a.privilege_type = 'USAGE'
    ) THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
      EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA %I TO %I', {schema_lit}, caller);
      SET LOCAL ROLE NONE;
      IF caller <> current_user THEN
        EXECUTE pg_catalog.format('SET LOCAL ROLE %I', caller);
      END IF;
      granted_schema_usage := true;
    END IF;
  END IF;

  FOREACH fn_name IN ARRAY ARRAY['resolve_actor', 'capture', 'capture_move']::name[] LOOP
    IF EXISTS (
      SELECT 1 FROM pg_catalog.pg_proc p
      JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
       WHERE n.nspname = {schema_lit}
         AND p.proname = fn_name
         AND p.prokind = 'f'
         AND p.pronargs = 0
         AND p.proowner OPERATOR(pg_catalog.<>) {owner_lit}::pg_catalog.regrole::pg_catalog.oid
    ) THEN
      EXECUTE pg_catalog.format('ALTER FUNCTION %I.%I() OWNER TO %I', {schema_lit}, fn_name, {owner_lit});
    END IF;
  END LOOP;

  IF granted_schema_usage THEN
    EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
    EXECUTE pg_catalog.format('REVOKE USAGE ON SCHEMA %I FROM %I', {schema_lit}, caller);
    SET LOCAL ROLE NONE;
    IF caller <> current_user THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', caller);
    END IF;
  END IF;
END"
    ))
}

/// Revokes `PUBLIC` and every non-owner grant on `resolve_actor()`, `capture()` and
/// `capture_move()` while running as the owner role (neutralizing `ALTER DEFAULT PRIVILEGES ...
/// ON FUNCTIONS`).
fn harden_trigger_functions_acls_sql(schema_lit: &str) -> String {
    do_block(&format!(
        "DECLARE
  fn_name name;
  grantee_oid oid;
BEGIN
  FOR fn_name, grantee_oid IN
    SELECT DISTINCT p.proname, a.grantee
      FROM pg_catalog.pg_proc p
      JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner))
      ) AS a
     WHERE n.nspname = {schema_lit}
       AND p.proname IN ('resolve_actor', 'capture', 'capture_move')
       AND p.prokind = 'f'
       AND p.pronargs = 0
       AND a.grantee <> p.proowner
     ORDER BY p.proname, a.grantee
  LOOP
    IF grantee_oid = 0 THEN
      EXECUTE pg_catalog.format('REVOKE ALL ON FUNCTION %I.%I() FROM PUBLIC CASCADE', {schema_lit}, fn_name);
    ELSE
      EXECUTE pg_catalog.format(
        'REVOKE ALL ON FUNCTION %I.%I() FROM %I CASCADE',
        {schema_lit},
        fn_name,
        pg_catalog.pg_get_userbyid(grantee_oid)
      );
    END IF;
  END LOOP;
END"
    ))
}

/// On PostgreSQL 15 with a `NOINHERIT` migrator role and PostgreSQL 16+ with a `SET`-only
/// (`INHERIT FALSE, SET TRUE`) migrator role, temporarily grants `USAGE` on the audit schema and
/// `EXECUTE` on `capture()` to `current_user` for the duration of `CREATE OR REPLACE TRIGGER` and
/// revokes both immediately afterward inside the same transaction. No-op when `current_user`
/// already has `USAGE` on the owner role (superusers and `INHERIT` members).
fn grant_temp_trigger_exec_if_noinherit_sql(schema_lit: &str, owner_lit: &str) -> String {
    do_block(&format!(
        "DECLARE
  caller name := current_user;
  granted_usage boolean := false;
  granted_exec boolean := false;
BEGIN
  IF NOT pg_catalog.pg_has_role(caller, {owner_lit}, 'USAGE') THEN
    EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
    IF NOT EXISTS (
      SELECT 1 FROM pg_catalog.pg_namespace n
      CROSS JOIN LATERAL pg_catalog.aclexplode(
        COALESCE(n.nspacl, pg_catalog.acldefault('n', n.nspowner))
      ) AS a
       WHERE n.nspname = {schema_lit}
         AND a.grantee <> 0
         AND pg_catalog.pg_get_userbyid(a.grantee)::text = caller::text
         AND a.privilege_type = 'USAGE'
    ) THEN
      EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA %I TO %I', {schema_lit}, caller);
      granted_usage := true;
    END IF;
    EXECUTE pg_catalog.format('GRANT EXECUTE ON FUNCTION %I.capture() TO %I', {schema_lit}, caller);
    EXECUTE pg_catalog.format('GRANT EXECUTE ON FUNCTION %I.capture_move() TO %I', {schema_lit}, caller);
    granted_exec := true;
    SET LOCAL ROLE NONE;
    IF caller <> current_user THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', caller);
    END IF;
  END IF;
  PERFORM pg_catalog.set_config(
    'auditstream._temp_trigger_privs',
    CASE
      WHEN granted_usage AND granted_exec THEN 'both'
      WHEN granted_exec THEN 'exec'
      ELSE 'none'
    END,
    true
  );
END"
    ))
}

fn revoke_temp_trigger_exec_if_noinherit_sql(schema_lit: &str, owner_lit: &str) -> String {
    do_block(&format!(
        "DECLARE
  caller name := current_user;
  priv_mode text := pg_catalog.current_setting('auditstream._temp_trigger_privs', true);
BEGIN
  IF priv_mode IN ('both', 'exec') THEN
    EXECUTE pg_catalog.format('SET LOCAL ROLE %I', {owner_lit});
    EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION %I.capture() FROM %I CASCADE', {schema_lit}, caller);
    EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION %I.capture_move() FROM %I CASCADE', {schema_lit}, caller);
    IF priv_mode = 'both' THEN
      EXECUTE pg_catalog.format('REVOKE USAGE ON SCHEMA %I FROM %I CASCADE', {schema_lit}, caller);
    END IF;
    SET LOCAL ROLE NONE;
    IF caller <> current_user THEN
      EXECUTE pg_catalog.format('SET LOCAL ROLE %I', caller);
    END IF;
    PERFORM pg_catalog.set_config('auditstream._temp_trigger_privs', '', true);
  END IF;
END"
    ))
}

struct ActorResolutionTargets<'a> {
    actor_var: &'a str,
    context_var: &'a str,
    source_var: &'a str,
    exit_stmt: &'a str,
    indent: &'a str,
}

const ACTOR_RESOLUTION_DECLS: &str = r"  v_raw_setting text;
  v_q_tail text;
  v_last_ch text;
  v_q_len integer;
  v_prefix text;
  v_p1 integer;
  v_open_pos integer;
  v_comment_body text;
  v_body_len integer;
  v_allow_escapes boolean;
  v_lead integer;
  v_has_tag boolean := false;
  v_raw_b64 text;
  v_b64_len integer;
  v_decoded_bytes bytea;
  v_payload jsonb;
  v_source text;
  v_type text;
  v_val jsonb;
  v_obo jsonb;
  v_ctx jsonb;
  v_claims jsonb;";

/// One character of a sqlcommenter key (`spec/transport.md`).
const PAIR_KEY_CHAR: &str = "[A-Za-z0-9_.*~()!%-]";
/// The `auditstream` pair. Its value never holds an escaped quote, in either parsing mode.
const TAG_PAIR: &str = "auditstream='[^']*'";
/// Starts any pair whose key is not exactly `auditstream`: keys cannot contain `=`.
const NOT_TAG_KEY: &str = "(?!auditstream=)";

/// The patterns that parse a comment body as a sqlcommenter list in actor resolution, as SQL
/// literals for the `__STRICT_*__` and `__ESCAPED_*__` placeholders of
/// [`ACTOR_RESOLUTION_BODY_TEMPLATE`].
///
/// A list is pairs joined by `,`. In strict mode a pair is `key='value'` with no quote in the
/// value. In escape mode a key may also hold `\'`, and a value other than the `auditstream` one
/// ends at the first quote after an even number of backslashes. For each mode:
///
/// - `LIST` matches a whole list;
/// - `LEAD` matches the pairs before the first `auditstream` pair, so its length is where that
///   pair starts, or the body's length when there is none;
/// - `REST` matches what may follow the first `auditstream` pair: more pairs, none of them
///   another `auditstream` pair.
///
/// Each pair's end follows from its start, so the patterns accept exactly the lists that a
/// left-to-right parse accepts. PostgreSQL matches them with automata in time linear in the body,
/// once per row, with no state kept between rows (ADR-0010).
fn sqlcommenter_patterns() -> [(&'static str, String); 6] {
    let strict_pair = format!("{PAIR_KEY_CHAR}+='[^']*'");
    let strict_other = format!("{NOT_TAG_KEY}{strict_pair}");
    let escaped_other = format!(r"{NOT_TAG_KEY}(?:{PAIR_KEY_CHAR}|\\')+='(?:[^'\\]|\\.)*'");
    let escaped_pair = format!("(?:{TAG_PAIR}|{escaped_other})");
    [
        (
            "__STRICT_LIST__",
            format!("^{strict_pair}(?:,{strict_pair})*$"),
        ),
        ("__STRICT_LEAD__", format!("^(?:{strict_other}(?:,|$))*")),
        ("__STRICT_REST__", format!("^(?:,{strict_other})*$")),
        (
            "__ESCAPED_LIST__",
            format!("^{escaped_pair}(?:,{escaped_pair})*$"),
        ),
        ("__ESCAPED_LEAD__", format!("^(?:{escaped_other}(?:,|$))*")),
        ("__ESCAPED_REST__", format!("^(?:,{escaped_other})*$")),
    ]
    .map(|(placeholder, pattern)| (placeholder, quote_literal(&pattern)))
}

/// Actor resolution, inlined into `capture()` and `capture_move()` and the body of
/// `resolve_actor()` (`spec/transport.md`, "Reader extraction algorithm for comments"). A comment
/// body other than a single `auditstream='…'` pair is parsed with [`sqlcommenter_patterns`].
const ACTOR_RESOLUTION_BODY_TEMPLATE: &str = r#"  v_raw_setting := NULLIF(pg_catalog.current_setting('auditstream.actor', true), '');
  IF v_raw_setting IS NOT NULL THEN
    IF pg_catalog.octet_length(v_raw_setting) > 512 THEN
      __INVALID_EXIT__
    END IF;
    BEGIN
      v_payload := v_raw_setting::jsonb;
    EXCEPTION WHEN others THEN
      __INVALID_EXIT__
    END;
    v_source := 'set_config';
  ELSE
    v_q_tail := pg_catalog.right(pg_catalog.current_query(), 4096);
    v_last_ch := pg_catalog.right(v_q_tail, 1);
    IF v_last_ch = '/'
       OR (v_last_ch <> '' AND pg_catalog.strpos(E' \t\n\r\f\x0b;', v_last_ch) > 0) THEN
      IF v_last_ch <> '/' THEN
        v_q_tail := pg_catalog.rtrim(v_q_tail, E' \t\n\r\f\x0b;');
      END IF;
      v_q_len := pg_catalog.length(v_q_tail);
      IF v_q_len >= 4
         AND pg_catalog.right(v_q_tail, 2) = '*/'
         AND pg_catalog.strpos(v_q_tail, 'auditstream=''') > 0 THEN
        v_prefix := pg_catalog.left(v_q_tail, v_q_len - 2);
        v_p1 := pg_catalog.strpos(v_prefix, '/');
        IF v_p1 > 0 THEN
          IF pg_catalog.strpos(pg_catalog.substr(v_prefix, v_p1 + 1), '/') = 0 THEN
            v_open_pos := v_p1;
          ELSE
            v_open_pos := v_q_len - 1 - pg_catalog.strpos(pg_catalog.reverse(v_prefix), '/');
          END IF;
          IF pg_catalog.substr(v_prefix, v_open_pos, 2) = '/*'
             AND (CASE
               WHEN v_open_pos > 1 THEN pg_catalog.substr(v_prefix, v_open_pos - 1, 1) <> '*'
               ELSE pg_catalog.length(pg_catalog.current_query()) <= 4096
                    OR pg_catalog.left(pg_catalog.right(pg_catalog.current_query(), 4097), 1) <> '*'
             END) THEN
            v_comment_body := pg_catalog.substr(v_prefix, v_open_pos + 2);
            v_body_len := pg_catalog.length(v_comment_body);
            IF v_body_len >= 14
               AND pg_catalog.left(v_comment_body, 13) = 'auditstream='''
               AND pg_catalog.right(v_comment_body, 1) = '''' THEN
              v_raw_b64 := pg_catalog.substr(v_comment_body, 14, v_body_len - 14);
              IF pg_catalog.strpos(v_raw_b64, '''') = 0 THEN
                v_has_tag := true;
              END IF;
            END IF;
            IF NOT v_has_tag AND pg_catalog.strpos(v_comment_body, 'auditstream=''') > 0 THEN
              v_lead := v_body_len;
              IF pg_catalog.textregexeq(v_comment_body COLLATE pg_catalog."C", __STRICT_LIST__) THEN
                v_lead := pg_catalog.length(pg_catalog.substring(v_comment_body COLLATE pg_catalog."C", __STRICT_LEAD__));
                v_allow_escapes := false;
              END IF;
              IF v_lead = v_body_len
                 AND pg_catalog.strpos(v_comment_body, E'\\''') > 0
                 AND pg_catalog.textregexeq(v_comment_body COLLATE pg_catalog."C", __ESCAPED_LIST__) THEN
                v_lead := pg_catalog.length(pg_catalog.substring(v_comment_body COLLATE pg_catalog."C", __ESCAPED_LEAD__));
                v_allow_escapes := true;
              END IF;
              IF v_lead < v_body_len THEN
                v_raw_b64 := pg_catalog.split_part(pg_catalog.substr(v_comment_body, v_lead + 14), '''', 1);
                IF NOT pg_catalog.textregexeq(
                  pg_catalog.substr(v_comment_body, v_lead + 15 + pg_catalog.length(v_raw_b64)) COLLATE pg_catalog."C",
                  CASE WHEN v_allow_escapes THEN __ESCAPED_REST__ ELSE __STRICT_REST__ END
                ) THEN
                  __INVALID_EXIT__
                END IF;
                v_has_tag := true;
              END IF;
            END IF;
          END IF;
        END IF;
      END IF;
    END IF;
    IF v_has_tag THEN
      v_b64_len := pg_catalog.length(v_raw_b64);
      IF v_b64_len < 1
         OR v_b64_len > 683
         OR v_b64_len % 4 = 1
         OR pg_catalog.textregexeq(v_raw_b64 COLLATE pg_catalog."C", '[^A-Za-z0-9_-]') THEN
        __INVALID_EXIT__
      END IF;
      BEGIN
        v_decoded_bytes := pg_catalog.decode(
          pg_catalog.translate(v_raw_b64, '-_', '+/')
            || pg_catalog.repeat('=', (4 - v_b64_len % 4) % 4),
          'base64'
        );
        IF pg_catalog.octet_length(v_decoded_bytes) > 512 THEN
          __INVALID_EXIT__
        END IF;
        v_payload := pg_catalog.convert_from(v_decoded_bytes, 'UTF8')::jsonb;
      EXCEPTION WHEN others THEN
        __INVALID_EXIT__
      END;
      v_source := 'comment';
    END IF;
  END IF;

  IF v_source IS NOT NULL THEN
    IF pg_catalog.jsonb_typeof(v_payload) IS DISTINCT FROM 'object' THEN
      __INVALID_EXIT__
    END IF;
    v_type := v_payload->>'type';
    v_val := v_payload->'id';
    IF v_type IS NULL
       OR pg_catalog.jsonb_typeof(v_payload->'type') IS DISTINCT FROM 'string'
       OR v_type NOT IN ('user', 'api_key', 'ai_agent', 'service', 'system')
       OR pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'string'
       OR v_val = '""'::jsonb THEN
      __INVALID_EXIT__
    END IF;
    v_val := v_payload->'tenant';
    IF v_val IS NOT NULL
       AND (pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'string' OR v_val = '""'::jsonb) THEN
      __INVALID_EXIT__
    END IF;
    v_obo := v_payload->'onBehalfOf';
    IF v_obo IS NOT NULL THEN
      IF pg_catalog.jsonb_typeof(v_obo) IS DISTINCT FROM 'object' THEN
        __INVALID_EXIT__
      END IF;
      v_type := v_obo->>'type';
      v_val := v_obo->'id';
      IF v_type IS NULL
         OR pg_catalog.jsonb_typeof(v_obo->'type') IS DISTINCT FROM 'string'
         OR v_type NOT IN ('user', 'api_key', 'ai_agent', 'service', 'system')
         OR pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'string'
         OR v_val = '""'::jsonb
         OR v_obo->'onBehalfOf' IS NOT NULL THEN
        __INVALID_EXIT__
      END IF;
      v_val := v_obo->'tenant';
      IF v_val IS NOT NULL
         AND (pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'string' OR v_val = '""'::jsonb) THEN
        __INVALID_EXIT__
      END IF;
    END IF;
    v_ctx := v_payload->'context';
    IF v_ctx IS NOT NULL THEN
      IF pg_catalog.jsonb_typeof(v_ctx) IS DISTINCT FROM 'object' THEN
        __INVALID_EXIT__
      END IF;
      v_val := v_ctx->'requestId';
      IF v_val IS NOT NULL
         AND (pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'string' OR v_val = '""'::jsonb) THEN
        __INVALID_EXIT__
      END IF;
      v_val := v_ctx->'source';
      IF v_val IS NOT NULL
         AND (pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'string' OR v_val = '""'::jsonb) THEN
        __INVALID_EXIT__
      END IF;
      v_val := v_ctx->'ip';
      IF v_val IS NOT NULL
         AND (pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'string' OR v_val = '""'::jsonb) THEN
        __INVALID_EXIT__
      END IF;
      v_val := v_ctx->'userAgent';
      IF v_val IS NOT NULL
         AND (pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'string' OR v_val = '""'::jsonb) THEN
        __INVALID_EXIT__
      END IF;
      __CONTEXT__ := v_ctx;
      __ACTOR__ := v_payload - 'context';
    ELSE
      __CONTEXT__ := NULL;
      __ACTOR__ := v_payload;
    END IF;
    __SOURCE__ := v_source;
    __EXIT__
  END IF;

  v_raw_setting := NULLIF(pg_catalog.current_setting('request.jwt.claims', true), '');
  IF v_raw_setting IS NOT NULL THEN
    BEGIN
      v_claims := v_raw_setting::jsonb;
    EXCEPTION WHEN others THEN
      __INVALID_EXIT__
    END;
    IF pg_catalog.jsonb_typeof(v_claims) IS DISTINCT FROM 'object' THEN
      __INVALID_EXIT__
    END IF;
    v_val := v_claims->'sub';
    IF v_val IS NOT NULL
       AND pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'null' THEN
      IF pg_catalog.jsonb_typeof(v_val) IS DISTINCT FROM 'string'
         OR v_val = '""'::jsonb
         OR 21 + pg_catalog.octet_length(v_val::text) > 512 THEN
        __INVALID_EXIT__
      END IF;
      __ACTOR__ := pg_catalog.jsonb_build_object('type', 'user', 'id', v_val);
      __CONTEXT__ := NULL;
      __SOURCE__ := 'jwt';
      __EXIT__
    END IF;
  END IF;

  __ACTOR__ := NULL;
  __CONTEXT__ := NULL;
  __SOURCE__ := NULL;"#;

fn indent_lines(block: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return block.to_owned();
    }
    block
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_actor_resolution_body(targets: &ActorResolutionTargets<'_>) -> String {
    let invalid_exit = format!(
        "{} := NULL; {} := NULL; {} := 'invalid'; {}",
        targets.actor_var, targets.context_var, targets.source_var, targets.exit_stmt
    );
    let rendered = sqlcommenter_patterns()
        .iter()
        .fold(
            ACTOR_RESOLUTION_BODY_TEMPLATE.to_owned(),
            |sql, (placeholder, pattern)| sql.replace(placeholder, pattern),
        )
        .replace("__INVALID_EXIT__", &invalid_exit)
        .replace("__ACTOR__", targets.actor_var)
        .replace("__CONTEXT__", targets.context_var)
        .replace("__SOURCE__", targets.source_var)
        .replace("__EXIT__", targets.exit_stmt);
    indent_lines(&rendered, targets.indent)
}

fn resolve_actor_sql(schema_q: &str) -> String {
    let resolved_body = render_actor_resolution_body(&ActorResolutionTargets {
        actor_var: "actor",
        context_var: "context",
        source_var: "actor_source",
        exit_stmt: "RETURN;",
        indent: "",
    });
    let body = format!("DECLARE\n{ACTOR_RESOLUTION_DECLS}\nBEGIN\n{resolved_body}\nEND");
    let tag = dollar_tag_avoiding(&[schema_q, &body]);
    format!(
        "CREATE OR REPLACE FUNCTION {schema_q}.resolve_actor(\n  \
  OUT actor jsonb,\n  \
  OUT context jsonb,\n  \
  OUT actor_source text\n\
)\n\
LANGUAGE plpgsql\n\
STABLE\n\
SECURITY DEFINER\n\
SET search_path = pg_catalog, pg_temp\n\
AS {tag}\n\
{body}\n\
{tag}"
    )
}

/// Checks, before every other use in a transaction, that the row-movement marker of this
/// transaction exists and was created by the owner role. Only the owner role can own it,
/// and it is created in the same step that checks the session's state tables, so a statement in a
/// session where another role created objects under the reserved names fails with `42501`
/// instead of using them; a marker removed by `DISCARD TEMP` also fails the statement.
const MOVE_USE_TEMPLATE: &str = r"IF NOT EXISTS (
  SELECT 1
    FROM pg_catalog.pg_class AS c
   WHERE c.oid = pg_catalog.to_regclass('pg_temp.auditstream_move_tx')
     AND c.relowner = ((current_user)::pg_catalog.text::pg_catalog.regrole)::pg_catalog.oid
) THEN
  RAISE EXCEPTION 'auditstream.capture: the row-movement state of this transaction is missing or was not created by the owner role %', current_user
    USING ERRCODE = '42501';
END IF;";

/// Row-movement announcement, run by the `BEFORE UPDATE` row trigger only for rows whose
/// partition key changes (its `WHEN` clause compares the key columns).
///
/// The first announcement of a transaction creates the per-transaction marker table
/// (`ON COMMIT DROP`), after checking the session's state tables and creating them if this is the
/// session's first one; any object under the reserved names that the owner role did not
/// create fails the statement with `42501`. It also takes a transaction-level advisory lock
/// that no statement can release, so state that `DISCARD TEMP` removed in the middle of a
/// transaction is noticed instead of being recreated empty.
///
/// A state table that has grown past 8 MB, or that `ANALYZE` or `VACUUM` gave statistics, is
/// emptied when the next transaction that moves rows starts using it.
///
/// The advisory lock uses the reserved first key `1635083369`; an application that takes an
/// advisory lock with that first key itself makes the next statement that changes a partition key
/// fail.
///
/// The announcement records a hash of the row's old image and its new primary key, and sets a
/// per-depth flag in a custom setting so that PostgreSQL queues the `AFTER DELETE` and
/// `AFTER INSERT` events of the move (the triggers' `WHEN` clauses read the flag; the `INSERT`
/// half clears it). Only trigger code of the table itself runs between this trigger and the
/// queueing of the two halves. An announcement is only used by the `AFTER UPDATE` statement
/// trigger of the statement that made it (see [`MOVE_RESET_TEMPLATE`]).
const MOVE_ANNOUNCE_TEMPLATE: &str = r#"SELECT c.relowner = ((current_user)::pg_catalog.text::pg_catalog.regrole)::pg_catalog.oid
  INTO v_mv_ok
  FROM pg_catalog.pg_class AS c
 WHERE c.oid = pg_catalog.to_regclass('pg_temp.auditstream_move_tx');
IF v_mv_ok IS NULL THEN
  IF NOT EXISTS (
    SELECT 1
      FROM pg_catalog.pg_proc AS p
      JOIN pg_catalog.pg_namespace AS pn ON pn.oid = p.pronamespace
     WHERE pn.nspname = __SCHEMA_LIT__
       AND p.proname = 'capture'
       AND p.pronargs = 0
       AND pg_catalog.strpos(pg_catalog.substr(p.prosrc, 1, 200), __PROTOCOL_TOKEN__) > 0
  ) THEN
    RETURN NEW;
  END IF;
  SELECT pg_catalog.count(*)::integer,
         (pg_catalog.count(*) FILTER (
           WHERE c.relowner = ((current_user)::pg_catalog.text::pg_catalog.regrole)::pg_catalog.oid
             AND c.relpersistence = 't'
             AND c.relkind = CASE WHEN c.relname = 'auditstream_move_seq' THEN 'S' ELSE 'r' END
         ))::integer,
         pg_catalog.max(c.reltuples) FILTER (WHERE c.relname = 'auditstream_move')
    INTO v_mv_n, v_mv_m, v_mv_rt
    FROM pg_catalog.pg_class AS c
   WHERE c.relnamespace = pg_catalog.pg_my_temp_schema()
     AND c.relname IN ('auditstream_move', 'auditstream_move_seq');
  IF v_mv_m <> 2 THEN
    IF v_mv_n <> 0 THEN
      RAISE EXCEPTION 'auditstream.capture: the temporary schema of this session holds auditstream_move objects that the owner role % did not create', current_user
        USING ERRCODE = '42501';
    END IF;
    IF EXISTS (
      SELECT 1
        FROM pg_catalog.pg_locks AS l
       WHERE l.locktype = 'advisory'
         AND l.pid = pg_catalog.pg_backend_pid()
         AND l.classid = 1635083369::pg_catalog.oid
         AND l.objsubid = 2
    ) THEN
      RAISE EXCEPTION 'auditstream.capture: the row-movement state of this transaction was removed before the transaction ended'
        USING ERRCODE = '42501';
    END IF;
    CREATE TEMPORARY SEQUENCE pg_temp.auditstream_move_seq;
    CREATE TEMPORARY TABLE pg_temp.auditstream_move (
      tx xid8 NOT NULL,
      rel oid NOT NULL,
      depth integer NOT NULL,
      kind "char" NOT NULL,
      seq bigint NOT NULL DEFAULT pg_catalog.nextval('pg_temp.auditstream_move_seq'::pg_catalog.regclass),
      op "char",
      st "char",
      wd bigint,
      wi bigint,
      ts timestamp with time zone,
      h uuid,
      pk jsonb,
      image jsonb
    );
    CREATE INDEX ON pg_temp.auditstream_move (tx, rel, depth, kind, seq);
    CREATE INDEX ON pg_temp.auditstream_move (tx, rel, depth, h, seq) WHERE h IS NOT NULL;
  ELSIF v_mv_rt >= 0
     OR pg_catalog.pg_relation_size('pg_temp.auditstream_move'::pg_catalog.regclass) > 8388608 THEN
    TRUNCATE pg_temp.auditstream_move;
  END IF;
  CREATE TEMPORARY TABLE pg_temp.auditstream_move_tx () ON COMMIT DROP;
  FOR v_mv_acl IN
    SELECT pg_catalog.format(
             'REVOKE ALL ON %s FROM %s',
             c.oid::pg_catalog.regclass,
             CASE
               WHEN a.grantee = 0 THEN 'PUBLIC'
               ELSE pg_catalog.quote_ident(pg_catalog.pg_get_userbyid(a.grantee))
             END
           )
      FROM pg_catalog.pg_class AS c
      CROSS JOIN LATERAL pg_catalog.aclexplode(c.relacl) AS a
     WHERE c.relnamespace = pg_catalog.pg_my_temp_schema()
       AND c.relname IN ('auditstream_move', 'auditstream_move_seq', 'auditstream_move_tx')
       AND a.grantee <> c.relowner
  LOOP
    EXECUTE v_mv_acl;
  END LOOP;
  PERFORM pg_catalog.pg_advisory_xact_lock(1635083369, (pg_catalog.random() * 2147483646)::integer);
ELSIF NOT v_mv_ok THEN
  RAISE EXCEPTION 'auditstream.capture: the row-movement state of this transaction is missing or was not created by the owner role %', current_user
    USING ERRCODE = '42501';
END IF;
v_mv_tx := pg_catalog.pg_current_xact_id();
INSERT INTO pg_temp.auditstream_move (tx, rel, depth, kind, h, pk)
VALUES (
  v_mv_tx,
  v_relid,
  pg_catalog.pg_trigger_depth(),
  'A',
  pg_catalog.md5((CASE WHEN has_ex THEN pg_catalog.to_jsonb(OLD) - ex_cols ELSE pg_catalog.to_jsonb(OLD) END)::text)::uuid,
  CASE
    WHEN pk_single IS NOT NULL THEN pg_catalog.jsonb_build_object(pk_single, pg_catalog.to_jsonb(NEW)->pk_single)
    WHEN pg_catalog.cardinality(pk_cols) > 0 THEN (
      SELECT pg_catalog.jsonb_object_agg(k, pg_catalog.to_jsonb(NEW)->k)
        FROM pg_catalog.unnest(pk_cols) AS k
    )
  END
);
v_mv_flag := pg_catalog.chr(48 + (pg_catalog.pg_trigger_depth() - 1) % 75);
IF pg_catalog.strpos(COALESCE(pg_catalog.current_setting('auditstream.move', true), ''), v_mv_flag) = 0 THEN
  PERFORM pg_catalog.set_config(
    'auditstream.move',
    COALESCE(pg_catalog.current_setting('auditstream.move', true), '') || v_mv_flag,
    true
  );
END IF;"#;

/// Row-level half of a move (`AFTER DELETE` / `AFTER INSERT`), queued by PostgreSQL only while
/// the flag of a row whose partition key changed is set. The half is stored, in firing order,
/// under the open level of its parent and trigger depth; the level's `AFTER UPDATE` statement
/// trigger decides what it records. A half queued in a transaction that never announced a move
/// (no marker was ever created, which the advisory lock taken with the marker witnesses) comes
/// from a flag that the session set itself and is ignored: the parent's statement trigger
/// records the row. A marker that was created and is gone fails the statement.
const MOVE_HALF_TEMPLATE: &str = r"IF NOT EXISTS (
  SELECT 1
    FROM pg_catalog.pg_class AS c
   WHERE c.oid = pg_catalog.to_regclass('pg_temp.auditstream_move_tx')
     AND c.relowner = ((current_user)::pg_catalog.text::pg_catalog.regrole)::pg_catalog.oid
) THEN
  IF pg_catalog.to_regclass('pg_temp.auditstream_move_tx') IS NULL
     AND NOT EXISTS (
       SELECT 1
         FROM pg_catalog.pg_locks AS l
        WHERE l.locktype = 'advisory'
          AND l.pid = pg_catalog.pg_backend_pid()
          AND l.classid = 1635083369::pg_catalog.oid
          AND l.objsubid = 2
     ) THEN
    RETURN NULL;
  END IF;
  RAISE EXCEPTION 'auditstream.capture: the row-movement state of this transaction is missing or was not created by the owner role %', current_user
    USING ERRCODE = '42501';
END IF;
v_mv_tx := pg_catalog.pg_current_xact_id();
v_mv_depth := pg_catalog.pg_trigger_depth();
SELECT m.seq, m.op
  INTO v_mv_lvl, v_mv_lst
  FROM pg_temp.auditstream_move AS m
 WHERE m.tx = v_mv_tx
   AND m.rel = v_relid
   AND m.depth = v_mv_depth
   AND m.kind = 'L'
 ORDER BY m.seq DESC
 LIMIT 1;
IF v_mv_lvl IS NULL OR v_mv_lst <> 'o' THEN
  INSERT INTO pg_temp.auditstream_move (tx, rel, depth, kind, op)
  VALUES (v_mv_tx, v_relid, v_mv_depth, 'L', 'o');
END IF;
INSERT INTO pg_temp.auditstream_move (tx, rel, depth, kind, op, st, image)
VALUES (
  v_mv_tx,
  v_relid,
  v_mv_depth,
  'H',
  CASE WHEN TG_OP = 'DELETE' THEN 'D' ELSE 'I' END,
  'p',
  CASE
    WHEN TG_OP = 'DELETE' THEN CASE WHEN has_ex THEN pg_catalog.to_jsonb(OLD) - ex_cols ELSE pg_catalog.to_jsonb(OLD) END
    ELSE CASE WHEN has_ex THEN pg_catalog.to_jsonb(NEW) - ex_cols ELSE pg_catalog.to_jsonb(NEW) END
  END
);
RETURN NULL;";

/// `AFTER UPDATE` statement trigger of a partitioned table, queued only in transactions that
/// created the marker. It clears the flags of its depth, and when the open level of its parent
/// and depth holds unprocessed halves it falls through to resolve the actor and record them.
const MOVE_END_TEMPLATE: &str = r"__USE__
v_mv_tx := pg_catalog.pg_current_xact_id();
v_mv_depth := pg_catalog.pg_trigger_depth();
PERFORM pg_catalog.set_config(
  'auditstream.move',
  pg_catalog.replace(
    pg_catalog.replace(
      COALESCE(pg_catalog.current_setting('auditstream.move', true), ''),
      pg_catalog.chr(48 + (v_mv_depth - 1) % 75),
      ''
    ),
    pg_catalog.chr(48 + v_mv_depth % 75),
    ''
  ),
  true
);
SELECT m.seq, m.op, m.ctid
  INTO v_mv_lvl, v_mv_lst, v_mv_tid
  FROM pg_temp.auditstream_move AS m
 WHERE m.tx = v_mv_tx
   AND m.rel = v_relid
   AND m.depth = v_mv_depth
   AND m.kind = 'L'
 ORDER BY m.seq DESC
 LIMIT 1;
IF v_mv_lvl IS NULL OR v_mv_lst <> 'o' THEN
  RETURN NULL;
END IF;
IF NOT EXISTS (
  SELECT 1
    FROM pg_temp.auditstream_move AS m
   WHERE m.tx = v_mv_tx
     AND m.rel = v_relid
     AND m.depth = v_mv_depth
     AND m.kind = 'H'
     AND m.seq > v_mv_lvl
     AND m.st = 'p'
) THEN
  DELETE FROM pg_temp.auditstream_move AS m
   WHERE m.tx = v_mv_tx
     AND m.rel = v_relid
     AND m.depth = v_mv_depth
     AND m.kind = 'H'
     AND m.seq > v_mv_lvl;
  UPDATE pg_temp.auditstream_move AS m
     SET op = 'c', ts = pg_catalog.statement_timestamp()
   WHERE m.ctid = v_mv_tid;
  RETURN NULL;
END IF;
SELECT m.seq
  INTO v_mv_bnd
  FROM pg_temp.auditstream_move AS m
 WHERE m.tx = v_mv_tx
   AND m.rel = v_relid
   AND m.depth = v_mv_depth
   AND m.kind = 'B'
 ORDER BY m.seq DESC
 LIMIT 1;
v_mv_bnd := COALESCE(v_mv_bnd, 0);
v_mv_emit := 'end';";

/// `BEFORE` statement trigger (`INSERT`, `UPDATE` or `DELETE`) of a partitioned table, queued
/// only in transactions that created the marker. No other statement of the same trigger depth
/// can still be using the state of this parent and depth when a statement starts, so it removes
/// the notes a `MERGE` left for an `INSERT` statement trigger that never fired, and closes a
/// level whose `AFTER UPDATE` statement trigger never fired (an `UPDATE` that named a
/// sub-partitioned partition), discarding its halves. Every lookup is bounded by the newest
/// level, so a long transaction never walks the notes and halves of its earlier statements.
///
/// PostgreSQL fires the `BEFORE UPDATE` statement triggers of a table once per statement, before
/// any row of the statement (an `UPDATE`, or a `MERGE` with an `UPDATE` action) is announced.
/// There it closes the announcements of earlier statements by recording a boundary: the
/// `AFTER UPDATE` statement trigger only pairs rows with announcements made after the newest
/// boundary, so an announcement never outlives the statement that made it.
const MOVE_RESET_TEMPLATE: &str = r"__USE__
v_mv_tx := pg_catalog.pg_current_xact_id();
v_mv_depth := pg_catalog.pg_trigger_depth();
SELECT m.seq, m.op, m.ctid
  INTO v_mv_lvl, v_mv_lst, v_mv_tid
  FROM pg_temp.auditstream_move AS m
 WHERE m.tx = v_mv_tx
   AND m.rel = v_relid
   AND m.depth = v_mv_depth
   AND m.kind = 'L'
 ORDER BY m.seq DESC
 LIMIT 1;
IF v_mv_lvl IS NOT NULL THEN
  DELETE FROM pg_temp.auditstream_move AS m
   WHERE m.tx = v_mv_tx
     AND m.rel = v_relid
     AND m.depth = v_mv_depth
     AND m.kind = 'S'
     AND m.seq > v_mv_lvl;
END IF;
IF v_mv_lst = 'o' THEN
  DELETE FROM pg_temp.auditstream_move AS m
   WHERE m.tx = v_mv_tx
     AND m.rel = v_relid
     AND m.depth = v_mv_depth
     AND m.kind = 'H'
     AND m.seq > v_mv_lvl;
  UPDATE pg_temp.auditstream_move AS m
     SET op = 'c'
   WHERE m.ctid = v_mv_tid;
END IF;
IF TG_OP = 'UPDATE' THEN
  SELECT m.seq
    INTO v_mv_bnd
    FROM pg_temp.auditstream_move AS m
   WHERE m.tx = v_mv_tx
     AND m.rel = v_relid
     AND m.depth = v_mv_depth
     AND m.kind = 'B'
   ORDER BY m.seq DESC
   LIMIT 1;
  IF EXISTS (
    SELECT 1
      FROM pg_temp.auditstream_move AS m
     WHERE m.tx = v_mv_tx
       AND m.rel = v_relid
       AND m.depth = v_mv_depth
       AND m.kind = 'A'
       AND m.seq > COALESCE(v_mv_bnd, 0)
  ) THEN
    INSERT INTO pg_temp.auditstream_move (tx, rel, depth, kind)
    VALUES (v_mv_tx, v_relid, v_mv_depth, 'B');
  END IF;
END IF;";

/// `auditstream_insert` / `auditstream_delete` in a transaction that created the marker. While
/// the level of the parent and depth is open, halves of this statement's kind that its transition
/// table reports (compared as a multiset of images) are marked as recorded by this statement:
/// `MERGE` adds the rows it moves to its own `INSERT` and `DELETE` transition tables, and
/// data-modifying CTEs can mix plain rows with halves. When the level was just closed by the
/// `AFTER UPDATE` trigger of the same statement (a `MERGE` fires its `INSERT` statement trigger
/// after its `UPDATE` statement trigger), the `INSERT` trigger leaves out the new rows that the
/// `AFTER UPDATE` trigger already recorded.
const MOVE_CLAIM_TEMPLATE: &str = r"__USE__
v_mv_tx := pg_catalog.pg_current_xact_id();
v_mv_depth := pg_catalog.pg_trigger_depth();
SELECT m.seq,
       m.op,
       m.ctid,
       CASE WHEN TG_OP = 'INSERT' THEN m.wi ELSE m.wd END,
       m.ts = pg_catalog.statement_timestamp()
  INTO v_mv_lvl, v_mv_lst, v_mv_tid, v_mv_wm, v_mv_ok
  FROM pg_temp.auditstream_move AS m
 WHERE m.tx = v_mv_tx
   AND m.rel = v_relid
   AND m.depth = v_mv_depth
   AND m.kind = 'L'
 ORDER BY m.seq DESC
 LIMIT 1;
IF v_mv_lst = 'o' THEN
  IF TG_OP = 'INSERT' THEN
    UPDATE pg_temp.auditstream_move AS m
       SET st = 'c'
     WHERE m.tx = v_mv_tx
       AND m.rel = v_relid
       AND m.depth = v_mv_depth
       AND m.kind = 'H'
       AND m.seq > GREATEST(v_mv_lvl, COALESCE(v_mv_wm, 0))
       AND m.ctid = ANY (ARRAY(
       SELECT k.tid
         FROM (
           SELECT u.tid,
                  pg_catalog.count(*) FILTER (WHERE u.tid IS NULL) OVER (PARTITION BY u.img, u.rn) AS hit
             FROM (
               SELECT NULL::tid AS tid, s.img, pg_catalog.row_number() OVER (PARTITION BY s.img) AS rn
                 FROM (SELECT CASE WHEN has_ex THEN pg_catalog.to_jsonb(r.*) - ex_cols ELSE pg_catalog.to_jsonb(r.*) END AS img FROM new_rows AS r) AS s
               UNION ALL
               SELECT x.ctid, x.image, pg_catalog.row_number() OVER (PARTITION BY x.image ORDER BY x.seq)
                 FROM pg_temp.auditstream_move AS x
                WHERE x.tx = v_mv_tx
                  AND x.rel = v_relid
                  AND x.depth = v_mv_depth
                  AND x.kind = 'H'
                  AND x.seq > GREATEST(v_mv_lvl, COALESCE(v_mv_wm, 0))
                  AND x.op = 'I'
                  AND x.st = 'p'
             ) AS u
         ) AS k
        WHERE k.tid IS NOT NULL
          AND k.hit > 0
     ));
  ELSE
    UPDATE pg_temp.auditstream_move AS m
       SET st = 'c'
     WHERE m.tx = v_mv_tx
       AND m.rel = v_relid
       AND m.depth = v_mv_depth
       AND m.kind = 'H'
       AND m.seq > GREATEST(v_mv_lvl, COALESCE(v_mv_wm, 0))
       AND m.ctid = ANY (ARRAY(
       SELECT k.tid
         FROM (
           SELECT u.tid,
                  pg_catalog.count(*) FILTER (WHERE u.tid IS NULL) OVER (PARTITION BY u.img, u.rn) AS hit
             FROM (
               SELECT NULL::tid AS tid, s.img, pg_catalog.row_number() OVER (PARTITION BY s.img) AS rn
                 FROM (SELECT CASE WHEN has_ex THEN pg_catalog.to_jsonb(r.*) - ex_cols ELSE pg_catalog.to_jsonb(r.*) END AS img FROM old_rows AS r) AS s
               UNION ALL
               SELECT x.ctid, x.image, pg_catalog.row_number() OVER (PARTITION BY x.image ORDER BY x.seq)
                 FROM pg_temp.auditstream_move AS x
                WHERE x.tx = v_mv_tx
                  AND x.rel = v_relid
                  AND x.depth = v_mv_depth
                  AND x.kind = 'H'
                  AND x.seq > GREATEST(v_mv_lvl, COALESCE(v_mv_wm, 0))
                  AND x.op = 'D'
                  AND x.st = 'p'
             ) AS u
         ) AS k
        WHERE k.tid IS NOT NULL
          AND k.hit > 0
     ));
  END IF;
  SELECT x.seq
    INTO v_mv_wm
    FROM pg_temp.auditstream_move AS x
   WHERE x.tx = v_mv_tx
     AND x.rel = v_relid
     AND x.depth = v_mv_depth
     AND x.kind = 'H'
     AND x.seq > v_mv_lvl
   ORDER BY x.seq DESC
   LIMIT 1;
  UPDATE pg_temp.auditstream_move AS m
     SET wi = CASE WHEN TG_OP = 'INSERT' THEN COALESCE(v_mv_wm, v_mv_lvl) ELSE m.wi END,
         wd = CASE WHEN TG_OP = 'DELETE' THEN COALESCE(v_mv_wm, v_mv_lvl) ELSE m.wd END
   WHERE m.ctid = v_mv_tid;
ELSIF v_mv_lst = 'c' AND TG_OP = 'INSERT' AND v_mv_ok THEN
  v_mv_sub := EXISTS (
    SELECT 1
      FROM pg_temp.auditstream_move AS m
     WHERE m.tx = v_mv_tx
       AND m.rel = v_relid
       AND m.depth = v_mv_depth
       AND m.kind = 'S'
       AND m.seq > v_mv_lvl
  );
END IF;";

/// Records the halves of a level once its `AFTER UPDATE` statement trigger resolved the actor.
///
/// Halves are taken in firing order. PostgreSQL queues the two halves of a moved row back to
/// back, so a `DELETE` half directly followed by an `INSERT` half is a candidate pair. Each half
/// is checked against the statement's transition tables, compared as a multiset of images: an
/// `UPDATE` puts the old and the new version of every row it moved into its `OLD TABLE` and
/// `NEW TABLE`, and nothing another statement did. A half that the transition tables report stays
/// this `UPDATE`'s even when another statement's trigger claimed a row with the same image (rows
/// of a table without a primary key can be identical): both statements then record it, rather
/// than neither.
///
/// - A `DELETE` half in the `OLD TABLE` was moved by this `UPDATE`: joined with a directly
///   following `INSERT` half in the `NEW TABLE` it is one `UPDATE` event; without one, the
///   destination discarded the new row and it is a `DELETE` event.
/// - A `DELETE` half not in the `OLD TABLE` but announced by the `BEFORE UPDATE` trigger during
///   this statement (after the newest boundary that the `BEFORE UPDATE` statement trigger records)
///   was moved by a `MERGE`, which reports moved rows in its `DELETE` and `INSERT` transition
///   tables instead.
///   It is joined with a directly following `INSERT` half when that half is not in the `NEW TABLE`
///   either and its primary key is the one announced for the row; otherwise it is a `DELETE`
///   event, unless the statement's own `DELETE` trigger already recorded it. An `INSERT` half
///   that directly follows such a `DELETE` half and was not joined is an `INSERT` event. Rows
///   moved this way are noted, so the statement's own `INSERT` trigger, which fires next, leaves
///   them out.
/// - Any other half belongs to a statement whose own trigger records it.
const MOVE_EMIT_TEMPLATE: &str = r#"  IF v_mv_emit = 'end' THEN
    WITH u AS (
      SELECT 'H'::"char" AS src, m.seq, m.op, m.st, m.image AS img,
             pg_catalog.row_number() OVER (PARTITION BY m.op, m.image ORDER BY m.seq) AS rn
        FROM pg_temp.auditstream_move AS m
       WHERE m.tx = v_mv_tx
         AND m.rel = v_relid
         AND m.depth = v_mv_depth
         AND m.kind = 'H'
         AND m.seq > v_mv_lvl
      UNION ALL
      SELECT 'T'::"char", NULL::bigint, 'D'::"char", 'p'::"char", s.img,
             pg_catalog.row_number() OVER (PARTITION BY s.img)
        FROM (SELECT CASE WHEN has_ex THEN pg_catalog.to_jsonb(r.*) - ex_cols ELSE pg_catalog.to_jsonb(r.*) END AS img FROM old_rows AS r) AS s
      UNION ALL
      SELECT 'T'::"char", NULL::bigint, 'I'::"char", 'p'::"char", s.img,
             pg_catalog.row_number() OVER (PARTITION BY s.img)
        FROM (SELECT CASE WHEN has_ex THEN pg_catalog.to_jsonb(r.*) - ex_cols ELSE pg_catalog.to_jsonb(r.*) END AS img FROM new_rows AS r) AS s
    ), c AS (
      SELECT k.seq, k.op, CASE WHEN k.q THEN 'p'::"char" ELSE k.st END AS st, k.img AS image, k.q
        FROM (
          SELECT u.src, u.seq, u.op, u.st, u.img,
                 pg_catalog.count(*) FILTER (WHERE u.src = 'T') OVER (PARTITION BY u.op, u.img, u.rn) > 0 AS q
            FROM u
        ) AS k
       WHERE k.src = 'H'
    ), w AS (
      SELECT c.seq, c.op, c.st, c.image, c.q,
             pg_catalog.lag(c.op) OVER o AS p_op,
             pg_catalog.lag(c.st) OVER o AS p_st,
             pg_catalog.lag(c.q) OVER o AS p_q,
             pg_catalog.lag(c.image) OVER o AS p_image,
             pg_catalog.lead(c.op) OVER o AS n_op,
             pg_catalog.lead(c.st) OVER o AS n_st,
             pg_catalog.lead(c.q) OVER o AS n_q,
             pg_catalog.lead(c.image) OVER o AS n_image
        FROM c
      WINDOW o AS (ORDER BY c.seq)
    ), y AS (
      SELECT w.*,
             COALESCE(
               w.op = 'D' AND w.st = 'p' AND w.n_op = 'I' AND w.n_st = 'p'
               AND CASE
                 WHEN w.q THEN w.n_q
                 WHEN w.n_q THEN false
                 ELSE (pk_single IS NOT NULL OR pg_catalog.cardinality(pk_cols) > 0)
                      AND EXISTS (
                        SELECT 1
                          FROM pg_temp.auditstream_move AS a
                         WHERE a.tx = v_mv_tx
                           AND a.rel = v_relid
                           AND a.depth = v_mv_depth
                           AND a.kind = 'A'
                           AND a.h = pg_catalog.md5(w.image::text)::uuid
                           AND a.seq > v_mv_bnd
                           AND a.pk = CASE
                    WHEN pk_single IS NOT NULL THEN pg_catalog.jsonb_build_object(pk_single, w.n_image->pk_single)
                    ELSE (
                      SELECT pg_catalog.jsonb_object_agg(k, w.n_image->k)
                        FROM pg_catalog.unnest(pk_cols) AS k
                    )
                  END
                      )
               END,
               false
             ) AS pairs,
             CASE
               WHEN w.op = 'D' AND w.st = 'p' AND NOT w.q THEN EXISTS (
                 SELECT 1
                   FROM pg_temp.auditstream_move AS a
                  WHERE a.tx = v_mv_tx
                    AND a.rel = v_relid
                    AND a.depth = v_mv_depth
                    AND a.kind = 'A'
                    AND a.h = pg_catalog.md5(w.image::text)::uuid
                    AND a.seq > v_mv_bnd
               )
               WHEN w.op = 'I' AND w.st = 'p' AND NOT w.q AND w.p_op = 'D' AND (w.p_st = 'c' OR NOT w.p_q) THEN EXISTS (
                 SELECT 1
                   FROM pg_temp.auditstream_move AS a
                  WHERE a.tx = v_mv_tx
                    AND a.rel = v_relid
                    AND a.depth = v_mv_depth
                    AND a.kind = 'A'
                    AND a.h = pg_catalog.md5(w.p_image::text)::uuid
                    AND a.seq > v_mv_bnd
               )
               ELSE false
             END AS ann
        FROM w
    ), z AS (
      SELECT y.*, COALESCE(pg_catalog.lag(y.pairs) OVER (ORDER BY y.seq), false) AS paired
        FROM y
    ), ev AS (
      SELECT z.seq, 'UPDATE'::text AS op, z.image AS before, z.n_image AS after, NOT z.q AS noted
        FROM z
       WHERE z.pairs
      UNION ALL
      SELECT z.seq, 'DELETE'::text, z.image, NULL::jsonb, false
        FROM z
       WHERE z.op = 'D' AND z.st = 'p' AND NOT z.pairs AND (z.q OR z.ann)
      UNION ALL
      SELECT z.seq, 'INSERT'::text, NULL::jsonb, z.image, NOT z.q
        FROM z
       WHERE z.op = 'I' AND z.st = 'p' AND NOT z.paired AND (z.q OR z.ann)
    ), ins AS (
      INSERT INTO __S__.changes (
        source, schema_name, table_name, table_oid, op,
        record_id, before, after, changed,
        actor, context, actor_source, db_user, schema_version
      )
      SELECT
        'db',
        v_schema,
        v_table,
        v_relid,
        ev.op,
        CASE
          WHEN pk_single IS NOT NULL THEN pg_catalog.jsonb_build_object(pk_single, COALESCE(ev.after, ev.before)->pk_single)
          WHEN pg_catalog.cardinality(pk_cols) > 0 THEN (
            SELECT pg_catalog.jsonb_object_agg(k, COALESCE(ev.after, ev.before)->k)
              FROM pg_catalog.unnest(pk_cols) AS k
          )
        END,
        ev.before,
        ev.after,
        CASE
          WHEN ev.op = 'UPDATE' THEN ARRAY(
            SELECT e.k
              FROM pg_catalog.jsonb_each(ev.after) AS e(k, v)
             WHERE ev.before->e.k IS DISTINCT FROM e.v
          )
        END,
        v_actor,
        v_context,
        v_actor_source,
        session_user,
        1
      FROM ev
      WHERE ev.op <> 'UPDATE' OR ev.after <> ev.before
      ORDER BY ev.seq
      RETURNING 1
    ), s AS (
      INSERT INTO pg_temp.auditstream_move (tx, rel, depth, kind, op, image)
      SELECT v_mv_tx, v_relid, v_mv_depth, 'S', 'I', ev.after
        FROM ev
       WHERE ev.noted
      RETURNING 1
    )
    SELECT (SELECT pg_catalog.count(*) FROM ins)::integer + (SELECT pg_catalog.count(*) FROM s)::integer
      INTO v_mv_n;
    DELETE FROM pg_temp.auditstream_move AS m
     WHERE m.tx = v_mv_tx
       AND m.rel = v_relid
       AND m.depth = v_mv_depth
       AND m.kind = 'H'
       AND m.seq > v_mv_lvl;
    UPDATE pg_temp.auditstream_move AS m
       SET op = 'c', ts = pg_catalog.statement_timestamp()
     WHERE m.ctid = v_mv_tid;
    RETURN NULL;
  END IF;"#;

/// `INSERT` recording of a `MERGE` whose `AFTER UPDATE` trigger just recorded rows the statement
/// moved: those new rows (compared as a multiset of images) are left out, and the notes are
/// removed.
const MOVE_INSERT_NOTED_TEMPLATE: &str = r"    IF v_mv_sub THEN
      WITH k AS (
        SELECT u.tid, u.img,
               pg_catalog.count(*) FILTER (WHERE u.tid IS NOT NULL) OVER (PARTITION BY u.img, u.rn) AS noted
          FROM (
            SELECT NULL::tid AS tid, s.img, pg_catalog.row_number() OVER (PARTITION BY s.img) AS rn
              FROM (SELECT CASE WHEN has_ex THEN pg_catalog.to_jsonb(r.*) - ex_cols ELSE pg_catalog.to_jsonb(r.*) END AS img FROM new_rows AS r) AS s
            UNION ALL
            SELECT x.ctid, x.image, pg_catalog.row_number() OVER (PARTITION BY x.image ORDER BY x.seq)
              FROM pg_temp.auditstream_move AS x
             WHERE x.tx = v_mv_tx
               AND x.rel = v_relid
               AND x.depth = v_mv_depth
               AND x.kind = 'S'
               AND x.seq > v_mv_lvl
          ) AS u
      ), d AS (
        DELETE FROM pg_temp.auditstream_move AS m
         WHERE m.tx = v_mv_tx
           AND m.rel = v_relid
           AND m.depth = v_mv_depth
           AND m.kind = 'S'
           AND m.seq > v_mv_lvl
        RETURNING 1
      )
      INSERT INTO __S__.changes (
        source, schema_name, table_name, table_oid, op,
        record_id, before, after, changed,
        actor, context, actor_source, db_user, schema_version
      )
      SELECT
        'db',
        v_schema,
        v_table,
        v_relid,
        'INSERT',
        CASE
          WHEN pk_single IS NOT NULL THEN pg_catalog.jsonb_build_object(pk_single, k.img->pk_single)
          WHEN pg_catalog.cardinality(pk_cols) > 0 THEN (
            SELECT pg_catalog.jsonb_object_agg(c, k.img->c)
              FROM pg_catalog.unnest(pk_cols) AS c
          )
        END,
        NULL,
        k.img,
        NULL,
        v_actor,
        v_context,
        v_actor_source,
        session_user,
        1
      FROM k
      WHERE k.tid IS NULL
        AND k.noted = 0;
      RETURN NULL;
    END IF;";

/// Row-movement entry block of `capture()`, run after the audited table is resolved and the
/// arguments are parsed. `capture()` is never installed as a `BEFORE` trigger; the guard keeps the
/// row unchanged if it ever is. In transactions that created the marker, the `INSERT` and `DELETE`
/// statement triggers of partitioned tables claim the halves their transition tables report.
const CAPTURE_MOVE_ENTRY_TEMPLATE: &str = r"  IF TG_WHEN = 'BEFORE' THEN
    IF TG_LEVEL = 'ROW' THEN
      IF TG_OP = 'DELETE' THEN
        RETURN OLD;
      END IF;
      RETURN NEW;
    END IF;
    RETURN NULL;
  END IF;

  IF TG_NARGS >= 4
     AND TG_LEVEL = 'STATEMENT'
     AND TG_OP IN ('INSERT', 'DELETE')
     AND pg_catalog.to_regclass('pg_temp.auditstream_move_tx') IS NOT NULL THEN
__CLAIM__
  END IF;";

/// Entry block of `capture_move()`, run after the audited table is resolved and the arguments are
/// parsed: the `BEFORE UPDATE` row trigger (always returns `NEW` unchanged), the `BEFORE` statement
/// trigger, the two row halves, and the `AFTER UPDATE` statement trigger, which falls through to
/// resolve the actor and record the halves.
const MOVE_FUNCTION_ENTRY_TEMPLATE: &str = r"  IF TG_WHEN = 'BEFORE' THEN
    IF TG_LEVEL = 'ROW' THEN
      IF TG_OP = 'UPDATE' THEN
__ANNOUNCE__
      END IF;
      IF TG_OP = 'DELETE' THEN
        RETURN OLD;
      END IF;
      RETURN NEW;
    END IF;
__RESET__
    RETURN NULL;
  END IF;

  IF TG_LEVEL = 'ROW' THEN
    IF TG_OP = 'UPDATE' THEN
      RETURN NULL;
    END IF;
__HALF__
  END IF;

  IF TG_OP <> 'UPDATE' THEN
    RETURN NULL;
  END IF;
__END__";

const CAPTURE_BODY_TEMPLATE: &str = r#"DECLARE
  v_actor jsonb;
  v_context jsonb;
  v_actor_source text;
__ACTOR_DECLS__
  v_arg text;
  pk_json jsonb;
  pk_len integer;
  pk_single text;
  pk_cols text[];
  ex_json jsonb;
  ex_len integer;
  ex_cols text[];
  has_ex boolean;
  v_schema text;
  v_table text;
  v_relid oid;
  v_before jsonb;
  v_after jsonb;
  v_record_id jsonb;
  v_mv_depth integer;
  v_mv_lvl bigint;
  v_mv_lst "char";
  v_mv_wm bigint;
  v_mv_bnd bigint;
  v_mv_tid tid;
  v_mv_emit text;
  v_mv_sub boolean := false;
  v_mv_ok boolean;
  v_mv_n integer;
  v_mv_m integer;
  v_mv_rt real;
  v_mv_acl text;
  v_mv_flag text;
  v_mv_tx xid8;
BEGIN
  pk_cols := '{}';
  ex_cols := '{}';
  has_ex := false;

  IF TG_NARGS >= 4 THEN
    v_relid := pg_catalog.pg_partition_root(TG_RELID);
    IF v_relid IS NOT NULL
       AND v_relid::pg_catalog.regclass::pg_catalog.text
           = pg_catalog.quote_ident(TG_ARGV[2]) || '.' || pg_catalog.quote_ident(TG_ARGV[3]) THEN
      v_schema := TG_ARGV[2];
      v_table := TG_ARGV[3];
    ELSIF TG_LEVEL = 'STATEMENT' THEN
      v_schema := TG_TABLE_SCHEMA;
      v_table := TG_TABLE_NAME;
      v_relid := TG_RELID;
    ELSE
      WITH RECURSIVE chain(relid, parent) AS (
        SELECT t.tgrelid, t.tgparentid
          FROM pg_catalog.pg_trigger AS t
         WHERE t.tgrelid = TG_RELID
           AND t.tgname = TG_NAME
        UNION ALL
        SELECT p.tgrelid, p.tgparentid
          FROM chain
          JOIN pg_catalog.pg_trigger AS p ON p.oid = chain.parent
      )
      SELECT n.nspname, c.relname, c.oid
        INTO v_schema, v_table, v_relid
        FROM chain
        JOIN pg_catalog.pg_class AS c ON c.oid = chain.relid
        JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
       WHERE chain.parent = 0;
      IF NOT FOUND THEN
        RAISE EXCEPTION 'auditstream.capture: trigger % of relation % is missing from the catalog',
          TG_NAME, TG_RELID::pg_catalog.regclass;
      END IF;
    END IF;
  ELSE
    v_schema := TG_TABLE_SCHEMA;
    v_table := TG_TABLE_NAME;
    v_relid := TG_RELID;
  END IF;

  IF TG_OP <> 'TRUNCATE' THEN
    IF TG_NARGS >= 2 THEN
      v_arg := TG_ARGV[1];
      IF v_arg <> '[]' AND v_arg <> '{}' AND v_arg <> '' THEN
        IF pg_catalog.left(v_arg, 1) = '[' THEN
          ex_json := v_arg::jsonb;
          ex_len := pg_catalog.jsonb_array_length(ex_json);
          IF ex_len = 1 THEN
            ex_cols := ARRAY[ex_json->>0];
            has_ex := true;
          ELSIF ex_len > 1 THEN
            ex_cols := ARRAY(SELECT pg_catalog.jsonb_array_elements_text(ex_json));
            has_ex := true;
          END IF;
        ELSIF pg_catalog.left(v_arg, 1) = '{' THEN
          ex_cols := v_arg::text[];
          has_ex := (pg_catalog.cardinality(ex_cols) > 0);
        ELSE
          ex_cols := ARRAY[v_arg];
          has_ex := true;
        END IF;
      END IF;
    END IF;

    IF TG_NARGS >= 1 THEN
      v_arg := TG_ARGV[0];
      IF v_arg <> '[]' AND v_arg <> '{}' AND v_arg <> '' THEN
        IF pg_catalog.left(v_arg, 1) = '[' THEN
          pk_json := v_arg::jsonb;
          pk_len := pg_catalog.jsonb_array_length(pk_json);
          IF pk_len = 1 THEN
            pk_single := pk_json->>0;
          ELSIF pk_len > 1 THEN
            pk_cols := ARRAY(SELECT pg_catalog.jsonb_array_elements_text(pk_json));
          END IF;
        ELSIF pg_catalog.left(v_arg, 1) = '{' THEN
          pk_cols := v_arg::text[];
          pk_len := pg_catalog.cardinality(pk_cols);
          IF pk_len = 1 THEN
            pk_single := pk_cols[1];
            pk_cols := '{}';
          END IF;
        ELSE
          pk_single := v_arg;
        END IF;
      END IF;
    END IF;
  END IF;

__MOVE_ENTRY__

  IF TG_OP = 'UPDATE' AND TG_LEVEL = 'ROW' THEN
    IF has_ex THEN
      v_before := pg_catalog.to_jsonb(OLD) - ex_cols;
      v_after := pg_catalog.to_jsonb(NEW) - ex_cols;
    ELSE
      v_before := pg_catalog.to_jsonb(OLD);
      v_after := pg_catalog.to_jsonb(NEW);
    END IF;
    IF v_after = v_before THEN
      RETURN NULL;
    END IF;
  END IF;

  <<resolve_actor>>
  BEGIN
__ACTOR__
  END resolve_actor;

  IF TG_OP = 'TRUNCATE' THEN
    INSERT INTO __S__.changes (
      source, schema_name, table_name, table_oid, op,
      actor, context, actor_source, db_user, schema_version
    )
    VALUES (
      'db', v_schema, v_table, v_relid, 'TRUNCATE',
      v_actor, v_context, v_actor_source,
      session_user, 1
    );
    RETURN NULL;
  END IF;

__MOVE_EMIT__

  IF TG_OP = 'UPDATE' AND TG_LEVEL = 'ROW' THEN
    IF pk_single IS NOT NULL THEN
      v_record_id := pg_catalog.jsonb_build_object(pk_single, v_after->pk_single);
    ELSIF pg_catalog.cardinality(pk_cols) > 0 THEN
      SELECT pg_catalog.jsonb_object_agg(k, v_after->k)
        INTO v_record_id
        FROM pg_catalog.unnest(pk_cols) AS k;
    END IF;
    INSERT INTO __S__.changes (
      source, schema_name, table_name, table_oid, op,
      record_id, before, after, changed,
      actor, context, actor_source, db_user, schema_version
    )
    VALUES (
      'db',
      v_schema,
      v_table,
      v_relid,
      'UPDATE',
      v_record_id,
      v_before,
      v_after,
      ARRAY(
        SELECT e.k
          FROM pg_catalog.jsonb_each(v_after) AS e(k, v)
         WHERE v_before->e.k IS DISTINCT FROM e.v
      ),
      v_actor,
      v_context,
      v_actor_source,
      session_user,
      1
    );
    RETURN NULL;
  END IF;

  IF TG_OP = 'INSERT' THEN
__MOVE_INSERT_NOTED__
    IF pk_single IS NOT NULL AND NOT has_ex THEN
      INSERT INTO __S__.changes (
        source, schema_name, table_name, table_oid, op,
        record_id, before, after, changed,
        actor, context, actor_source, db_user, schema_version
      )
      SELECT
        'db',
        v_schema,
        v_table,
        v_relid,
        'INSERT',
        pg_catalog.jsonb_build_object(pk_single, s.row_after->pk_single),
        NULL,
        s.row_after,
        NULL,
        v_actor,
        v_context,
        v_actor_source,
        session_user,
        1
      FROM (
        SELECT pg_catalog.to_jsonb(r.*) AS row_after
          FROM new_rows AS r
        OFFSET 0
      ) AS s;
    ELSE
      INSERT INTO __S__.changes (
        source, schema_name, table_name, table_oid, op,
        record_id, before, after, changed,
        actor, context, actor_source, db_user, schema_version
      )
      SELECT
        'db',
        v_schema,
        v_table,
        v_relid,
        'INSERT',
        CASE
          WHEN pk_single IS NOT NULL THEN pg_catalog.jsonb_build_object(pk_single, s.row_after->pk_single)
          WHEN pg_catalog.cardinality(pk_cols) > 0 THEN (
            SELECT pg_catalog.jsonb_object_agg(k, s.row_after->k)
              FROM pg_catalog.unnest(pk_cols) AS k
          )
        END,
        NULL,
        s.row_after,
        NULL,
        v_actor,
        v_context,
        v_actor_source,
        session_user,
        1
      FROM (
        SELECT CASE WHEN has_ex THEN pg_catalog.to_jsonb(r.*) - ex_cols ELSE pg_catalog.to_jsonb(r.*) END AS row_after
          FROM new_rows AS r
        OFFSET 0
      ) AS s;
    END IF;
    RETURN NULL;
  END IF;

  IF TG_OP = 'DELETE' THEN
    IF pk_single IS NOT NULL AND NOT has_ex THEN
      INSERT INTO __S__.changes (
        source, schema_name, table_name, table_oid, op,
        record_id, before, after, changed,
        actor, context, actor_source, db_user, schema_version
      )
      SELECT
        'db',
        v_schema,
        v_table,
        v_relid,
        'DELETE',
        pg_catalog.jsonb_build_object(pk_single, s.row_before->pk_single),
        s.row_before,
        NULL,
        NULL,
        v_actor,
        v_context,
        v_actor_source,
        session_user,
        1
      FROM (
        SELECT pg_catalog.to_jsonb(r.*) AS row_before
          FROM old_rows AS r
        OFFSET 0
      ) AS s;
    ELSE
      INSERT INTO __S__.changes (
        source, schema_name, table_name, table_oid, op,
        record_id, before, after, changed,
        actor, context, actor_source, db_user, schema_version
      )
      SELECT
        'db',
        v_schema,
        v_table,
        v_relid,
        'DELETE',
        CASE
          WHEN pk_single IS NOT NULL THEN pg_catalog.jsonb_build_object(pk_single, s.row_before->pk_single)
          WHEN pg_catalog.cardinality(pk_cols) > 0 THEN (
            SELECT pg_catalog.jsonb_object_agg(k, s.row_before->k)
              FROM pg_catalog.unnest(pk_cols) AS k
          )
        END,
        s.row_before,
        NULL,
        NULL,
        v_actor,
        v_context,
        v_actor_source,
        session_user,
        1
      FROM (
        SELECT CASE WHEN has_ex THEN pg_catalog.to_jsonb(r.*) - ex_cols ELSE pg_catalog.to_jsonb(r.*) END AS row_before
          FROM old_rows AS r
        OFFSET 0
      ) AS s;
    END IF;
    RETURN NULL;
  END IF;

  RETURN NULL;
END"#;

/// Indents every non-empty line of `block` by `spaces` spaces.
fn indent_block(block: &str, spaces: usize) -> String {
    let pad = " ".repeat(spaces);
    block
        .lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{pad}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Generates `{schema}.capture()` with inlined actor resolution from
/// [`render_actor_resolution_body`], single-SPI `UPDATE` `changed[]` computation, unified
/// `TG_ARGV[0]`/`TG_ARGV[1]` decoding (JSON arrays, PostgreSQL `text[]`, and plain single column
/// names) while `append_table_triggers()` keeps emitting v0.1.x JSON arrays for lock-free
/// function-only upgrades, and the claiming of row-movement halves (ADR-0011). Its body starts
/// with [`MOVE_PROTOCOL_TOKEN`].
fn capture_function_sql(schema_q: &str) -> String {
    let inlined_actor = render_actor_resolution_body(&ActorResolutionTargets {
        actor_var: "v_actor",
        context_var: "v_context",
        source_var: "v_actor_source",
        exit_stmt: "EXIT resolve_actor;",
        indent: "  ",
    });
    let with_use = |template: &str| template.replace("__USE__", MOVE_USE_TEMPLATE);
    let move_entry = CAPTURE_MOVE_ENTRY_TEMPLATE.replace(
        "__CLAIM__",
        &indent_block(&with_use(MOVE_CLAIM_TEMPLATE), 4),
    );
    let body = format!("-- {MOVE_PROTOCOL_TOKEN}\n{CAPTURE_BODY_TEMPLATE}")
        .replace("__ACTOR_DECLS__", ACTOR_RESOLUTION_DECLS)
        .replace("__MOVE_ENTRY__", &move_entry)
        .replace("__ACTOR__", &inlined_actor)
        .replace("__MOVE_EMIT__", "")
        .replace("__MOVE_INSERT_NOTED__", MOVE_INSERT_NOTED_TEMPLATE)
        .replace("__S__", schema_q);
    trigger_function_sql(schema_q, "capture", &body)
}

/// Generates `{schema}.capture_move()`, the function of the five row-movement triggers
/// (ADR-0011): the resolution of the audited table and the argument parsing of `capture()`, then
/// the announcement, reset, halves and recording of moves, with the same inlined actor resolution.
fn capture_move_function_sql(schema_q: &str, schema_lit: &str) -> String {
    let inlined_actor = render_actor_resolution_body(&ActorResolutionTargets {
        actor_var: "v_actor",
        context_var: "v_context",
        source_var: "v_actor_source",
        exit_stmt: "EXIT resolve_actor;",
        indent: "  ",
    });
    let with_use = |template: &str| template.replace("__USE__", MOVE_USE_TEMPLATE);
    let entry = MOVE_FUNCTION_ENTRY_TEMPLATE
        .replace("__ANNOUNCE__", &indent_block(MOVE_ANNOUNCE_TEMPLATE, 8))
        .replace(
            "__RESET__",
            &indent_block(&with_use(MOVE_RESET_TEMPLATE), 4),
        )
        .replace("__HALF__", &indent_block(&with_use(MOVE_HALF_TEMPLATE), 4))
        .replace("__END__", &indent_block(&with_use(MOVE_END_TEMPLATE), 2));
    let (prelude, _) = CAPTURE_BODY_TEMPLATE
        .split_once("__MOVE_ENTRY__")
        .expect("capture body has a row-movement entry point");
    let body = format!(
        "{prelude}{entry}\n\n  <<resolve_actor>>\n  BEGIN\n__ACTOR__\n  END resolve_actor;\n\n{MOVE_EMIT_TEMPLATE}\n\n  RETURN NULL;\nEND"
    )
    .replace("__ACTOR_DECLS__", ACTOR_RESOLUTION_DECLS)
    .replace("__ACTOR__", &inlined_actor)
    .replace("__SCHEMA_LIT__", schema_lit)
    .replace("__PROTOCOL_TOKEN__", &quote_literal(MOVE_PROTOCOL_TOKEN))
    .replace("__S__", schema_q);
    trigger_function_sql(schema_q, MOVE_FUNCTION, &body)
}

/// Wraps a trigger function body into its `CREATE OR REPLACE FUNCTION` statement.
fn trigger_function_sql(schema_q: &str, name: &str, body: &str) -> String {
    let tag = dollar_tag_avoiding(&[schema_q, body]);
    format!(
        "CREATE OR REPLACE FUNCTION {schema_q}.{name}()\n\
RETURNS trigger\n\
LANGUAGE plpgsql\n\
SECURITY DEFINER\n\
SET search_path = pg_catalog, pg_temp\n\
AS {tag}\n\
{body}\n\
{tag}"
    )
}
