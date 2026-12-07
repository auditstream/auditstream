//! Comprehensive PostgreSQL capture integration suite (D6).
//!
//! Ports handbook test-kit scenarios T1–T9 (matching `expected_capture.txt` with
//! `spec/transport.md` rules for malformed payloads) plus nested writes (writable CTE,
//! PL/pgSQL function, multi-statement transaction), 10,000-row bulk updates and
//! multi-row inserts/deletes, no-PK and composite-PK tables, partitioned tables
//! (pinning direct-partition bypass behavior reported by D7), `ON CONFLICT DO UPDATE`
//! upserts, and DDL schema evolution (`DROP COLUMN`, `RENAME COLUMN`, `ALTER COLUMN TYPE`)
//! across PostgreSQL 15–19.

use auditstream_core::{
    Actor, ActorType, Context, decode, encode, encode_with_context, tag, tag_with_context,
};
use auditstream_pg::ddl::{self, DEFAULT_SCHEMA, DdlOptions, quote_ident};
use auditstream_pg::introspect;
use auditstream_pg::triggers::{self, TableTriggerSpec, TriggerOptions};
use auditstream_pg::verify::{self, FindingKind, Severity, VerifyOptions};
use auditstream_testkit::{ClusterLock, TestDb};
use serde_json::{Value, json};
use sqlx::postgres::PgConnection;
use sqlx::{AssertSqlSafe, Connection, Executor, Row};
use uuid::Uuid;

const COMMENT_USER_42: &str = "/*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'*/";
const COMMENT_USER_42_AND_TRACEPARENT: &str = "/*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0',traceparent='00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01'*/";
const COMMENT_API_KEY_9: &str = "/*auditstream='eyJ0eXBlIjoiYXBpX2tleSIsImlkIjoia2V5XzkifQ'*/";
const COMMENT_AI_AGENT: &str = "/*auditstream='eyJ0eXBlIjoiYWlfYWdlbnQiLCJpZCI6ImJpbGxpbmctYWdlbnQiLCJvbkJlaGFsZk9mIjp7InR5cGUiOiJ1c2VyIiwiaWQiOiJ1c3JfNDIifX0'*/";

/// Drops a unique per-test application role after the associated [`TestDb`] has been dropped.
struct AppRoleGuard {
    admin_url: String,
    role_name: String,
}

impl Drop for AppRoleGuard {
    fn drop(&mut self) {
        let admin_url = self.admin_url.clone();
        let role_name = self.role_name.clone();
        let handle = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                if let Ok(mut admin) = PgConnection::connect(&admin_url).await {
                    let _ = admin
                        .execute(AssertSqlSafe(format!(
                            "DROP ROLE IF EXISTS {}",
                            quote_ident(&role_name)
                        )))
                        .await;
                    let _ = admin.close().await;
                }
            });
        });
        let _ = handle.join();
    }
}

/// Isolated test database with D2 + D3 installed and a dedicated non-privileged app role.
///
/// Field declaration order ensures `app_conn` drops first, then `db` drops (force-dropping
/// the database and all objects owned by `auditstream_owner`), then `app_role_guard` drops
/// the unique cluster role, and finally `_cluster_lock` releases the cluster advisory lock
/// so parallel tests that recreate `auditstream_owner` never race with live databases.
struct CaptureFixture {
    app_conn: PgConnection,
    app_url: String,
    app_role: String,
    db: TestDb,
    app_role_guard: AppRoleGuard,
    _cluster_lock: ClusterLock,
}

impl CaptureFixture {
    /// Creates a fresh database with the test-kit `invoice` + `line_item` schema and triggers.
    async fn kit_default() -> Self {
        let schema_sql = [
            "CREATE TABLE public.invoice (\
                id int PRIMARY KEY, \
                status text, \
                total numeric, \
                password_hash text\
             )",
            "CREATE TABLE public.line_item (\
                id int PRIMARY KEY, \
                invoice_id int REFERENCES public.invoice(id) ON DELETE CASCADE, \
                qty int\
             )",
        ];
        let specs = vec![
            TableTriggerSpec::new(
                "public",
                "invoice",
                vec!["id".to_owned()],
                vec!["password_hash".to_owned()],
            ),
            TableTriggerSpec::new("public", "line_item", vec!["id".to_owned()], vec![]),
        ];
        Self::with_schema(&schema_sql, specs, &[]).await
    }

    async fn with_schema(
        schema_stmts: &[&str],
        specs: Vec<TableTriggerSpec>,
        extra_grants: &[&str],
    ) -> Self {
        // Hold the cluster advisory lock across the fixture lifetime so parallel tests
        // (such as `triggers` / `ddl` non-superuser role tests) cannot drop `auditstream_owner`
        // while this database still holds objects owned by it.
        let cluster_lock = TestDb::cluster_lock()
            .await
            .expect("acquire cluster lock for role setup");

        let db = TestDb::new().await.expect("create TestDb");
        let app_role = format!("app_{}", db.database_name());
        let app_pw = Uuid::new_v4().simple().to_string();
        let admin_url = db.admin_url().to_owned();

        {
            let mut admin = PgConnection::connect(&admin_url)
                .await
                .expect("admin connect");
            admin
                .execute(AssertSqlSafe(format!(
                    "CREATE ROLE {} LOGIN PASSWORD '{app_pw}' NOSUPERUSER NOCREATEDB NOCREATEROLE",
                    quote_ident(&app_role),
                )))
                .await
                .expect("create unique app role");
            admin.close().await.expect("close admin");

            let mut setup = PgConnection::connect(db.url())
                .await
                .expect("setup connect");
            for stmt in schema_stmts {
                setup
                    .execute(AssertSqlSafe((*stmt).to_owned()))
                    .await
                    .unwrap_or_else(|e| panic!("schema statement failed: {e}\nSQL: {stmt}"));
            }
            let specs = with_live_partition_keys(db.pool(), specs).await;

            let ddl_stmts = ddl::generate(&DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]));
            {
                let mut tx = setup.begin().await.expect("begin DDL tx");
                for stmt in &ddl_stmts {
                    tx.execute(AssertSqlSafe(stmt.clone()))
                        .await
                        .unwrap_or_else(|e| panic!("D2 DDL failed: {e}\nSQL: {stmt}"));
                }
                tx.commit().await.expect("commit DDL tx");
            }

            let trigger_stmts =
                triggers::generate(&TriggerOptions::new(DEFAULT_SCHEMA, specs.clone()));
            {
                let mut tx = setup.begin().await.expect("begin trigger tx");
                for stmt in &trigger_stmts {
                    tx.execute(AssertSqlSafe(stmt.clone()))
                        .await
                        .unwrap_or_else(|e| panic!("D3 trigger failed: {e}\nSQL: {stmt}"));
                }
                tx.commit().await.expect("commit trigger tx");
            }

            for spec in &specs {
                setup
                    .execute(AssertSqlSafe(format!(
                        "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON {}.{} TO {}",
                        quote_ident(&spec.schema),
                        quote_ident(&spec.table),
                        quote_ident(&app_role),
                    )))
                    .await
                    .expect("grant DML on audited table to app role");
            }
            for grant_sql in extra_grants {
                let rendered = grant_sql.replace("{app_role}", &quote_ident(&app_role));
                setup
                    .execute(AssertSqlSafe(rendered))
                    .await
                    .expect("apply extra grant");
            }

            setup.close().await.expect("close setup");
        }

        let app_url = role_url(&db, &app_role, &app_pw);
        let app_conn = PgConnection::connect(&app_url)
            .await
            .expect("connect as application role");

        Self {
            app_conn,
            app_url,
            app_role: app_role.clone(),
            db,
            app_role_guard: AppRoleGuard {
                admin_url,
                role_name: app_role,
            },
            _cluster_lock: cluster_lock,
        }
    }

    async fn exec_app(&mut self, sql: &str) {
        self.app_conn
            .execute(AssertSqlSafe(sql.to_owned()))
            .await
            .unwrap_or_else(|e| panic!("app SQL failed: {e}\nSQL: {sql}"));
    }

    /// Asserts that the row-movement state stays private: every `auditstream_move_*` relation in
    /// the database is a temporary relation owned by the owner role without grants.
    async fn assert_move_state_empty(&self) {
        let leaked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_catalog.pg_class c \
              WHERE c.relname LIKE 'auditstream\\_move%' AND c.relkind IN ('r', 'S') \
                AND (c.relpersistence <> 't' \
                     OR pg_catalog.pg_get_userbyid(c.relowner) <> $1 \
                     OR EXISTS (SELECT 1 FROM pg_catalog.aclexplode(c.relacl) a \
                                 WHERE a.grantee <> c.relowner))",
        )
        .bind(ddl::default_owner_role(self.db.database_name()))
        .fetch_one(self.db.pool())
        .await
        .expect("inspect row-movement state relations");
        assert_eq!(
            leaked, 0,
            "row-movement state must be private temporary relations"
        );
    }

    async fn max_change_id(&mut self) -> i64 {
        sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM auditstream.changes")
            .fetch_one(&mut self.app_conn)
            .await
            .expect("read max change id")
    }

    /// Returns the exact test-kit projection (`docs/handbook/test-kit/sql/capture.sql`)
    /// for rows written after `after_id`, ordered by `id ASC`.
    async fn kit_projection_since(&mut self, after_id: i64) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT concat_ws(\
               '|', \
               table_name, \
               op, \
               record_id->>'id', \
               changed::text, \
               actor->>'type', \
               actor->>'id', \
               actor->'onBehalfOf'->>'id', \
               actor_source, \
               (after ? 'password_hash')::text\
             ) \
             FROM auditstream.changes \
            WHERE id > $1 \
              AND table_name IN ('invoice', 'line_item') \
            ORDER BY id ASC",
        )
        .bind(after_id)
        .fetch_all(&mut self.app_conn)
        .await
        .expect("query kit projection")
    }

    async fn seed_invoices_for_update_tests(&mut self) -> i64 {
        self.exec_app(&format!(
            "INSERT INTO invoice VALUES (1,'open',100,'s1'),(2,'open',50,'s2'),(3,'open',10,'s3') {COMMENT_USER_42}"
        ))
        .await;
        self.exec_app(&format!(
            "INSERT INTO line_item VALUES (10,1,1),(11,1,2) {COMMENT_USER_42}"
        ))
        .await;
        self.max_change_id().await
    }

    async fn exec_ddl(&self, stmts: &[&str]) {
        for sql in stmts {
            self.db
                .execute(sql)
                .await
                .unwrap_or_else(|e| panic!("DDL failed: {e}\nSQL: {sql}"));
        }
    }

    async fn run_dml(&mut self, stmts: &[&str]) {
        for entry in stmts {
            let (sql, comment) = if let Some(s) = entry.strip_prefix("U: ") {
                (s, COMMENT_USER_42)
            } else if let Some(s) = entry.strip_prefix("K: ") {
                (s, COMMENT_API_KEY_9)
            } else if let Some(s) = entry.strip_prefix("A: ") {
                (s, COMMENT_AI_AGENT)
            } else {
                panic!("run_dml entry must start with 'U: ', 'K: ', or 'A: ': {entry}");
            };
            self.exec_app(&format!("{sql} {comment}")).await;
        }
    }

    async fn changes_since(&mut self, after_id: i64) -> Vec<CapturedChange> {
        let rows: Vec<RawChangeRow> = sqlx::query_as(
            "SELECT schema_name, table_name, op, record_id::text AS record_id, \
                    before::text AS before, after::text AS after, changed, \
                    actor->>'id' AS actor_id, actor_source \
               FROM auditstream.changes WHERE id > $1 ORDER BY id ASC",
        )
        .bind(after_id)
        .fetch_all(&mut self.app_conn)
        .await
        .expect("query captured changes");

        rows.into_iter()
            .map(|mut row| {
                assert_eq!(row.schema_name, "public", "unexpected schema_name");
                if let Some(cols) = &mut row.changed {
                    cols.sort();
                }
                CapturedChange {
                    table: row.table_name,
                    op: row.op,
                    record_id: row.record_id.as_deref().map(parse_json),
                    before: row.before.as_deref().map(parse_json),
                    after: row.after.as_deref().map(parse_json),
                    changed: row.changed,
                    actor_id: row.actor_id,
                    actor_source: row.actor_source,
                }
            })
            .collect()
    }

    async fn reinstall_triggers(&self, specs: &[TableTriggerSpec]) {
        let stmts = triggers::generate(&TriggerOptions::new(DEFAULT_SCHEMA, specs.to_vec()));
        let mut tx = self.db.pool().begin().await.expect("begin trigger tx");
        for stmt in stmts {
            tx.execute(AssertSqlSafe(stmt))
                .await
                .expect("D3 trigger reinstall");
        }
        tx.commit().await.expect("commit trigger tx");
    }

    /// Runs `verify` with the fixture's application role configured (as `capture.app_roles`).
    async fn verify(&self, specs: &[TableTriggerSpec]) -> verify::VerifyReport {
        let options = VerifyOptions::new(DEFAULT_SCHEMA, specs.to_vec())
            .with_app_roles(vec![self.app_role_guard.role_name.clone()]);
        verify::check_with_options(self.db.pool(), &options)
            .await
            .expect("verify")
    }

    async fn assert_verify_clean(&self, specs: &[TableTriggerSpec]) {
        let report = self.verify(specs).await;
        assert!(
            report.is_clean(),
            "expected clean verify, got: {:?}",
            report.findings
        );
    }

    /// Asserts captured rows after `after_id` against compact
    /// `table|op|record_id|before|after|changed|actor` specs, parsing every JSON field via
    /// workspace `serde_json` (`arbitrary_precision` enabled) so exact numeric lexemes, JSON
    /// types, and full `before`/`after` key sets are checked.
    async fn assert_changes_since(&mut self, after_id: i64, specs: &[&str]) {
        let actual = self.changes_since(after_id).await;
        assert_eq!(actual, expected_changes(specs));
    }

    /// Like [`Self::assert_changes_since`], but ignores the order of rows written by one
    /// multi-row statement (partition scan order is physical, not logical).
    async fn assert_change_set_since(&mut self, after_id: i64, specs: &[&str]) {
        let sort = |mut changes: Vec<CapturedChange>| {
            changes.sort_by_cached_key(|c| format!("{c:?}"));
            changes
        };
        let actual = sort(self.changes_since(after_id).await);
        assert_eq!(actual, sort(expected_changes(specs)));
    }

    async fn assert_invalid_exclusion(
        &self,
        specs: &[TableTriggerSpec],
        fq_table: &str,
        col: &str,
    ) {
        let report = self.verify(specs).await;
        assert!(
            report.has_errors() && report.findings.len() == 5,
            "got: {:?}",
            report.findings
        );
        let expected_objects = std::iter::once(fq_table.to_owned()).chain(
            AUDIT_TRIGGERS
                .into_iter()
                .map(|t| format!("{fq_table}.{t}")),
        );
        for obj in expected_objects {
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.kind == FindingKind::InvalidExclusion
                        && f.severity == Severity::Error
                        && f.table.as_deref() == Some(fq_table)
                        && f.object == obj
                        && f.detail.contains(col)),
                "expected InvalidExclusion on {obj} for {col}, got: {:?}",
                report.findings
            );
        }
    }

    async fn assert_outdated_pk(&self, specs: &[TableTriggerSpec], expected: &[(&str, &str)]) {
        let report = self.verify(specs).await;
        assert!(
            report.has_errors() && report.findings.len() == expected.len() * 4,
            "got: {:?}",
            report.findings
        );
        for &(fq_table, pk_col) in expected {
            for trig in AUDIT_TRIGGERS {
                let obj = format!("{fq_table}.{trig}");
                assert!(
                    report
                        .findings
                        .iter()
                        .any(|f| f.kind == FindingKind::Outdated
                            && f.severity == Severity::Error
                            && f.table.as_deref() == Some(fq_table)
                            && f.object == obj
                            && f.detail.contains("arguments are")
                            && f.detail.contains(pk_col)),
                    "expected Outdated on {obj} mentioning {pk_col}, got: {:?}",
                    report.findings
                );
            }
        }
    }
}

const AUDIT_TRIGGERS: [&str; 4] = [
    "auditstream_insert",
    "auditstream_update",
    "auditstream_delete",
    "auditstream_truncate",
];

#[derive(sqlx::FromRow)]
struct RawChangeRow {
    schema_name: String,
    table_name: String,
    op: String,
    record_id: Option<String>,
    before: Option<String>,
    after: Option<String>,
    changed: Option<Vec<String>>,
    actor_id: Option<String>,
    actor_source: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct CapturedChange {
    table: String,
    op: String,
    record_id: Option<Value>,
    before: Option<Value>,
    after: Option<Value>,
    changed: Option<Vec<String>>,
    actor_id: Option<String>,
    actor_source: Option<String>,
}

fn parse_json(raw: &str) -> Value {
    serde_json::from_str(raw).expect("valid jsonb text")
}

/// Parses compact `table|op|record_id|before|after|changed|actor` specs (`-` means NULL).
fn expected_changes(specs: &[&str]) -> Vec<CapturedChange> {
    specs
        .iter()
        .map(|line| {
            let p: Vec<&str> = line.split('|').collect();
            assert_eq!(p.len(), 7, "bad change spec: {line}");
            CapturedChange {
                table: p[0].to_owned(),
                op: p[1].to_owned(),
                record_id: (p[2] != "-").then(|| parse_json(p[2])),
                before: (p[3] != "-").then(|| parse_json(p[3])),
                after: (p[4] != "-").then(|| parse_json(p[4])),
                changed: (p[5] != "-").then(|| p[5].split(',').map(str::to_owned).collect()),
                actor_id: Some(p[6].to_owned()),
                actor_source: Some("comment".to_owned()),
            }
        })
        .collect()
}

/// Fills the partition key columns of partitioned specs that have none from the live catalog, as
/// `auditstream init` does.
async fn with_live_partition_keys(
    pool: &sqlx::PgPool,
    specs: Vec<TableTriggerSpec>,
) -> Vec<TableTriggerSpec> {
    let mut schemas: Vec<&str> = specs
        .iter()
        .filter(|s| s.is_partitioned && s.partition_key_columns.is_none())
        .map(|s| s.schema.as_str())
        .collect();
    schemas.sort_unstable();
    schemas.dedup();
    if schemas.is_empty() {
        return specs;
    }
    let infos = introspect::tables(pool, &schemas)
        .await
        .expect("introspect partition keys");
    specs
        .into_iter()
        .map(|spec| {
            let keys = infos
                .iter()
                .find(|t| t.schema == spec.schema && t.name == spec.table)
                .and_then(|t| t.partition_key_columns.clone());
            match keys {
                Some(keys) if spec.is_partitioned && spec.partition_key_columns.is_none() => {
                    spec.with_partition_key_columns(keys)
                }
                _ => spec,
            }
        })
        .collect()
}

fn public_spec(table: &str, pk: &[&str], ex: &[&str]) -> TableTriggerSpec {
    TableTriggerSpec::new(
        "public",
        table,
        pk.iter().map(|s| (*s).to_owned()).collect(),
        ex.iter().map(|s| (*s).to_owned()).collect(),
    )
}

fn sqlstate(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .map(std::borrow::Cow::into_owned)
}

fn role_url(db: &TestDb, role: &str, password: &str) -> String {
    let base = db.url();
    let (scheme, rest) = base.split_once("://").expect("valid postgres URL");
    let (_, host_and_db) = rest.split_once('@').expect("URL has credentials");
    format!("{scheme}://{role}:{password}@{host_and_db}")
}

/// Compares a slice of transition-table rows from one statement as an unordered multiset.
fn assert_statement_set(actual: &[String], expected: &[&str]) {
    let mut got: Vec<&str> = actual.iter().map(String::as_str).collect();
    let mut exp: Vec<&str> = expected.to_vec();
    got.sort_unstable();
    exp.sort_unstable();
    assert_eq!(got, exp);
}

#[tokio::test]
async fn t1_sqlcommenter_insert_with_traceparent_and_line_items() {
    let mut fx = CaptureFixture::kit_default().await;

    fx.exec_app(&format!(
        "INSERT INTO invoice VALUES (1,'open',100,'s1'),(2,'open',50,'s2'),(3,'open',10,'s3') {COMMENT_USER_42_AND_TRACEPARENT}"
    ))
    .await;
    let after_invoices = fx.max_change_id().await;

    fx.exec_app(&format!(
        "INSERT INTO line_item VALUES (10,1,1),(11,1,2) {COMMENT_USER_42}"
    ))
    .await;

    let all = fx.kit_projection_since(0).await;
    assert_eq!(all.len(), 5);
    assert_statement_set(
        &all[0..3],
        &[
            "invoice|INSERT|1|user|usr_42|comment|false",
            "invoice|INSERT|2|user|usr_42|comment|false",
            "invoice|INSERT|3|user|usr_42|comment|false",
        ],
    );
    assert_statement_set(
        &all[3..5],
        &[
            "line_item|INSERT|10|user|usr_42|comment|false",
            "line_item|INSERT|11|user|usr_42|comment|false",
        ],
    );

    // Ensure statement ordering: all invoice INSERT ids precede line_item INSERT ids.
    let line_item_min_id: i64 = sqlx::query_scalar(
        "SELECT min(id) FROM auditstream.changes WHERE table_name = 'line_item'",
    )
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("min line_item id");
    assert!(line_item_min_id > after_invoices);
}

#[tokio::test]
async fn t2_set_config_wins_over_comment() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    let mut tx = fx.app_conn.begin().await.expect("begin tx");
    sqlx::query(
        "SELECT pg_catalog.set_config('auditstream.actor', '{\"type\":\"system\",\"id\":\"nightly-job\"}', true)",
    )
    .execute(&mut *tx)
    .await
    .expect("set_config actor");
    tx.execute(AssertSqlSafe(format!(
        "UPDATE invoice SET status='paid' WHERE id=1 {COMMENT_API_KEY_9}"
    )))
    .await
    .expect("update with set_config and comment");
    tx.commit().await.expect("commit tx");

    let rows = fx.kit_projection_since(start_id).await;
    assert_eq!(
        rows,
        vec!["invoice|UPDATE|1|{status}|system|nightly-job|set_config|false"]
    );
}

#[tokio::test]
async fn t3_jwt_claims_fallback() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    let mut tx = fx.app_conn.begin().await.expect("begin tx");
    sqlx::query(
        "SELECT pg_catalog.set_config('request.jwt.claims', '{\"sub\":\"auth0|abc\",\"role\":\"authenticated\"}', true)",
    )
    .execute(&mut *tx)
    .await
    .expect("set_config jwt");
    tx.execute("UPDATE invoice SET total=55 WHERE id=2")
        .await
        .expect("update with jwt");
    tx.commit().await.expect("commit tx");

    let rows = fx.kit_projection_since(start_id).await;
    assert_eq!(
        rows,
        vec!["invoice|UPDATE|2|{total}|user|auth0|abc|jwt|false"]
    );
}

#[tokio::test]
async fn t4_spoof_comment_inside_string_literal_is_ignored() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    fx.exec_app(
        "UPDATE invoice SET status='/*auditstream=''eyJ0eXBlIjoiYXBpX2tleSIsImlkIjoia2V5XzkifQ''*/' WHERE id=3",
    )
    .await;
    fx.exec_app(
        "UPDATE invoice SET status='x' WHERE status='/*auditstream=''eyJ0eXBlIjoiYXBpX2tleSIsImlkIjoia2V5XzkifQ''*/'",
    )
    .await;

    let rows = fx.kit_projection_since(start_id).await;
    assert_eq!(
        rows,
        vec![
            "invoice|UPDATE|3|{status}|false",
            "invoice|UPDATE|3|{status}|false",
        ]
    );
}

#[tokio::test]
async fn t5_malformed_payloads_never_abort_write_and_record_invalid_source() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    // Spec/transport.md requires both invalid base64url chars (`!!!notbase64`) and
    // valid base64url of non-JSON (`bm90IGpzb24`) to record actor=NULL, actor_source='invalid'
    // without aborting the user's UPDATE.
    fx.exec_app("UPDATE invoice SET total=56 WHERE id=2 /*auditstream='!!!notbase64'*/")
        .await;
    fx.exec_app("UPDATE invoice SET total=57 WHERE id=2 /*auditstream='bm90IGpzb24'*/")
        .await;

    let total: String = sqlx::query_scalar("SELECT total::text FROM invoice WHERE id = 2")
        .fetch_one(&mut fx.app_conn)
        .await
        .expect("read final total");
    assert_eq!(total, "57");

    let rows = fx.kit_projection_since(start_id).await;
    assert_eq!(
        rows,
        vec![
            "invoice|UPDATE|2|{total}|invalid|false",
            "invoice|UPDATE|2|{total}|invalid|false",
        ]
    );
}

#[tokio::test]
async fn t6_agent_on_behalf_of_bulk_update_and_cascade_delete() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    fx.exec_app(&format!(
        "UPDATE invoice SET status='void' WHERE id IN (2,3) {COMMENT_AI_AGENT}"
    ))
    .await;
    let after_update = fx.max_change_id().await;

    fx.exec_app(&format!(
        "DELETE FROM invoice WHERE id=1 {COMMENT_AI_AGENT}"
    ))
    .await;

    let update_rows = fx.kit_projection_since(start_id).await;
    let mut up_slice = Vec::new();
    let mut del_slice = Vec::new();
    let detailed: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, concat_ws(\
           '|', table_name, op, record_id->>'id', changed::text, \
           actor->>'type', actor->>'id', actor->'onBehalfOf'->>'id', \
           actor_source, (after ? 'password_hash')::text\
         ) \
         FROM auditstream.changes \
        WHERE id > $1 AND table_name IN ('invoice', 'line_item') \
        ORDER BY id ASC",
    )
    .bind(start_id)
    .fetch_all(&mut fx.app_conn)
    .await
    .expect("query t6 rows");

    assert_eq!(update_rows.len(), 5);
    for (id, line) in detailed {
        if id <= after_update {
            up_slice.push(line);
        } else {
            del_slice.push(line);
        }
    }

    assert_statement_set(
        &up_slice,
        &[
            "invoice|UPDATE|2|{status}|ai_agent|billing-agent|usr_42|comment|false",
            "invoice|UPDATE|3|{status}|ai_agent|billing-agent|usr_42|comment|false",
        ],
    );
    assert_statement_set(
        &del_slice,
        &[
            "invoice|DELETE|1|ai_agent|billing-agent|usr_42|comment",
            "line_item|DELETE|10|ai_agent|billing-agent|usr_42|comment",
            "line_item|DELETE|11|ai_agent|billing-agent|usr_42|comment",
        ],
    );
}

#[tokio::test]
async fn t7_noop_and_excluded_column_only_updates_write_nothing_and_exclude_from_images() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    // No-op update and excluded-column-only update must write 0 history rows.
    fx.exec_app(&format!(
        "UPDATE invoice SET status=status WHERE id=2 {COMMENT_USER_42}"
    ))
    .await;
    fx.exec_app(&format!(
        "UPDATE invoice SET password_hash='rotated' WHERE id=2 {COMMENT_USER_42}"
    ))
    .await;
    assert_eq!(
        fx.kit_projection_since(start_id).await,
        Vec::<String>::new()
    );

    // A real update and delete must strip `password_hash` from both `before` and `after`.
    fx.exec_app(&format!(
        "UPDATE invoice SET status='changed', password_hash='secret2' WHERE id=2 {COMMENT_USER_42}"
    ))
    .await;
    fx.exec_app(&format!("DELETE FROM invoice WHERE id=2 {COMMENT_USER_42}"))
        .await;

    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) \
           FROM auditstream.changes \
          WHERE table_name = 'invoice' \
            AND (coalesce(before ? 'password_hash', false) OR coalesce(after ? 'password_hash', false))",
    )
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("check password_hash leakage");
    assert_eq!(leaked, 0);

    let changed_cols: Vec<String> = sqlx::query_scalar(
        "SELECT changed FROM auditstream.changes WHERE id > $1 AND op = 'UPDATE'",
    )
    .bind(start_id)
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("fetch changed array");
    assert_eq!(changed_cols, vec!["status"]);
}

#[tokio::test]
async fn updates_capture_changes_after_adding_a_json_column() {
    let mut fx = CaptureFixture::kit_default().await;
    fx.db
        .execute(
            "ALTER TABLE line_item \
             ADD COLUMN document json, \
             ADD COLUMN note xml, \
             ADD COLUMN coords point",
        )
        .await
        .expect("add non-equality columns after installing triggers");
    fx.exec_app(
        r#"INSERT INTO line_item (id, document, note, coords)
           VALUES (1, '{"n":1}', xmlparse(content '<a/>'), point '(1,2)')"#,
    )
    .await;
    // Semantically equivalent JSON formatting and unchanged xml/point are no-op updates
    // on a table without excluded columns and must write no history row.
    fx.exec_app(
        r#"UPDATE line_item
              SET document = '{ "n": 1 }',
                  note = note,
                  coords = coords
            WHERE id = 1"#,
    )
    .await;
    fx.exec_app(
        r#"UPDATE line_item
              SET document = '{"n":2}',
                  note = xmlparse(content '<b/>'),
                  coords = point '(3,4)'
            WHERE id = 1"#,
    )
    .await;

    let mut updates: Vec<(Vec<String>, String, String, String, String)> = sqlx::query_as(
        "SELECT changed, \
                before->'document'->>'n', after->'document'->>'n', \
                after->>'note', after->>'coords' \
         FROM auditstream.changes WHERE op = 'UPDATE'",
    )
    .fetch_all(fx.db.pool())
    .await
    .expect("read captured updates");
    for (changed, ..) in &mut updates {
        changed.sort();
    }
    assert_eq!(
        updates,
        [(
            vec!["coords".into(), "document".into(), "note".into()],
            "1".into(),
            "2".into(),
            "<b/>".into(),
            "(3,4)".into(),
        )]
    );
}

#[tokio::test]
async fn t8_truncate_records_table_and_actor() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    fx.exec_app(&format!("TRUNCATE line_item {COMMENT_USER_42}"))
        .await;

    let rows = fx.kit_projection_since(start_id).await;
    assert_eq!(rows, vec!["line_item|TRUNCATE|user|usr_42|comment"]);
}

#[tokio::test]
async fn t9_app_role_cannot_tamper_with_history_and_own_writes_are_captured() {
    let mut fx = CaptureFixture::kit_default().await;

    // Seed one history row via a normal app write first so UPDATE/DELETE target an existing row.
    fx.exec_app(&format!(
        "INSERT INTO invoice VALUES (1,'open',100,'s1') {COMMENT_USER_42}"
    ))
    .await;

    let tamper_stmts = [
        "INSERT INTO auditstream.changes(op) VALUES ('FAKE')",
        "UPDATE auditstream.changes SET actor = NULL",
        "DELETE FROM auditstream.changes",
        "TRUNCATE auditstream.changes",
    ];

    for stmt in tamper_stmts {
        let err = fx
            .app_conn
            .execute(AssertSqlSafe(stmt))
            .await
            .expect_err(&format!("expected permission denied for `{stmt}`"));
        let sqlstate = err
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code);
        assert_eq!(
            sqlstate.as_deref(),
            Some("42501"),
            "expected SQLSTATE 42501 for `{stmt}`, got: {err}"
        );
    }

    // Confirm subsequent app writes are still captured cleanly through SECURITY DEFINER.
    fx.exec_app(&format!(
        "UPDATE invoice SET status='paid' WHERE id=1 {COMMENT_API_KEY_9}"
    ))
    .await;

    let rows = fx.kit_projection_since(0).await;
    assert_eq!(
        rows,
        vec![
            "invoice|INSERT|1|user|usr_42|comment|false",
            "invoice|UPDATE|1|{status}|api_key|key_9|comment|false",
        ]
    );
}

#[tokio::test]
async fn nested_writes_capture_outer_actor_cte_plpgsql_and_multi_statement_tx() {
    let schema_sql = [
        "CREATE TABLE public.invoice (\
            id int PRIMARY KEY, \
            status text, \
            total numeric, \
            password_hash text\
         )",
        "CREATE TABLE public.line_item (\
            id int PRIMARY KEY, \
            invoice_id int REFERENCES public.invoice(id) ON DELETE CASCADE, \
            qty int\
         )",
        "CREATE FUNCTION public.create_invoice_with_item(\
            p_inv_id int, \
            p_item_id int\
         ) RETURNS void LANGUAGE plpgsql AS $$ \
         BEGIN \
           INSERT INTO public.invoice VALUES (p_inv_id, 'via_fn', 42, 'fn_secret'); \
           INSERT INTO public.line_item VALUES (p_item_id, p_inv_id, 3); \
         END $$",
    ];
    let specs = vec![
        TableTriggerSpec::new(
            "public",
            "invoice",
            vec!["id".to_owned()],
            vec!["password_hash".to_owned()],
        ),
        TableTriggerSpec::new("public", "line_item", vec!["id".to_owned()], vec![]),
    ];
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        specs,
        &["GRANT EXECUTE ON FUNCTION public.create_invoice_with_item(int, int) TO {app_role}"],
    )
    .await;

    // 1. Writable CTE spanning invoice and line_item.
    let cte_start = fx.max_change_id().await;
    fx.exec_app(&format!(
        "WITH ins AS (\
           INSERT INTO invoice VALUES (100, 'cte', 99, 'cte_secret') RETURNING id\
         ) \
         INSERT INTO line_item SELECT 1000, id, 5 FROM ins {COMMENT_USER_42}"
    ))
    .await;
    assert_statement_set(
        &fx.kit_projection_since(cte_start).await,
        &[
            "invoice|INSERT|100|user|usr_42|comment|false",
            "line_item|INSERT|1000|user|usr_42|comment|false",
        ],
    );

    // 2. PL/pgSQL function called from an outer statement carrying a trailing comment.
    let fn_start = fx.max_change_id().await;
    fx.exec_app(&format!(
        "SELECT public.create_invoice_with_item(200, 2000) {COMMENT_API_KEY_9}"
    ))
    .await;
    assert_statement_set(
        &fx.kit_projection_since(fn_start).await,
        &[
            "invoice|INSERT|200|api_key|key_9|comment|false",
            "line_item|INSERT|2000|api_key|key_9|comment|false",
        ],
    );

    // 3. Multi-statement transaction using transaction-local set_config.
    let tx_start = fx.max_change_id().await;
    let mut tx = fx.app_conn.begin().await.expect("begin tx");
    sqlx::query(
        "SELECT pg_catalog.set_config('auditstream.actor', '{\"type\":\"service\",\"id\":\"billing-worker\"}', true)",
    )
    .execute(&mut *tx)
    .await
    .expect("set_config service actor");
    tx.execute("INSERT INTO invoice VALUES (300, 'draft', 10, 'tx_secret')")
        .await
        .expect("tx insert invoice");
    tx.execute("INSERT INTO line_item VALUES (3000, 300, 1)")
        .await
        .expect("tx insert line_item");
    tx.execute("UPDATE invoice SET status = 'final' WHERE id = 300")
        .await
        .expect("tx update invoice");
    tx.commit().await.expect("commit tx");

    assert_eq!(
        fx.kit_projection_since(tx_start).await,
        vec![
            "invoice|INSERT|300|service|billing-worker|set_config|false",
            "line_item|INSERT|3000|service|billing-worker|set_config|false",
            "invoice|UPDATE|300|{status}|service|billing-worker|set_config|false",
        ]
    );
}

#[tokio::test]
async fn bulk_10000_row_update_and_multirow_insert_delete_capture_every_row_with_actor() {
    let mut fx = CaptureFixture::kit_default().await;

    // 1. Multi-row INSERT of 10,000 rows in one statement.
    let ins_start = fx.max_change_id().await;
    fx.exec_app(&format!(
        "INSERT INTO invoice (id, status, total, password_hash) \
         SELECT g, 'new', g, 'secret' FROM generate_series(1, 10000) AS g {COMMENT_USER_42}"
    ))
    .await;
    let (ins_count, ins_actor_matches): (i64, i64) = sqlx::query_as(
        "SELECT \
           count(*), \
           count(*) FILTER (WHERE op = 'INSERT' AND actor->>'id' = 'usr_42' AND actor_source = 'comment') \
         FROM auditstream.changes \
        WHERE id > $1 AND table_name = 'invoice'",
    )
    .bind(ins_start)
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("count bulk insert");
    assert_eq!(ins_count, 10_000);
    assert_eq!(ins_actor_matches, 10_000);

    // 2. 10,000-row UPDATE in one statement.
    let upd_start = fx.max_change_id().await;
    fx.exec_app(&format!(
        "UPDATE invoice SET status = 'bulk_updated' {COMMENT_API_KEY_9}"
    ))
    .await;
    let (upd_count, upd_actor_matches): (i64, i64) = sqlx::query_as(
        "SELECT \
           count(*), \
           count(*) FILTER (WHERE op = 'UPDATE' AND actor->>'id' = 'key_9' AND actor_source = 'comment') \
         FROM auditstream.changes \
        WHERE id > $1 AND table_name = 'invoice'",
    )
    .bind(upd_start)
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("count bulk update");
    assert_eq!(upd_count, 10_000);
    assert_eq!(upd_actor_matches, 10_000);

    // 3. Multi-row DELETE of 1,000 rows in one statement.
    let del_start = fx.max_change_id().await;
    fx.exec_app(&format!(
        "DELETE FROM invoice WHERE id <= 1000 {COMMENT_AI_AGENT}"
    ))
    .await;
    let (del_count, del_actor_matches): (i64, i64) = sqlx::query_as(
        "SELECT \
           count(*), \
           count(*) FILTER (WHERE op = 'DELETE' AND actor->>'id' = 'billing-agent' AND actor_source = 'comment') \
         FROM auditstream.changes \
        WHERE id > $1 AND table_name = 'invoice'",
    )
    .bind(del_start)
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("count bulk delete");
    assert_eq!(del_count, 1_000);
    assert_eq!(del_actor_matches, 1_000);
}

/// A sqlcommenter list of 550 pairs with escaped quotes (3.9 KB) used to take quadratic time to
/// parse, again for every changed row, so 1,000 rows took about 30 seconds. The parse is now
/// linear in the length of the comment.
#[tokio::test]
async fn a_long_escaped_sqlcommenter_comment_on_a_1000_row_update_finishes_within_two_seconds() {
    let mut fx = CaptureFixture::kit_default().await;
    fx.exec_app(
        "INSERT INTO invoice (id, status, total, password_hash) \
         SELECT g, 'new', g, 's' FROM generate_series(1, 1000) AS g",
    )
    .await;

    let pairs = vec!["a='\\''"; 550].join(",");
    let tagged = format!("{pairs},auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'");
    // The comment from the report: its last pair is not well formed, so it carries no tag.
    let untagged = format!("{pairs},auditstream='x\\''");
    for (body, actor_id, actor_source) in [
        (&tagged, Some("usr_42"), Some("comment")),
        (&untagged, None, None),
    ] {
        let start_id = fx.max_change_id().await;
        let mut tx = fx.app_conn.begin().await.expect("begin tx");
        tx.execute("SET LOCAL statement_timeout = '2s'")
            .await
            .expect("set statement_timeout");
        tx.execute(AssertSqlSafe(format!(
            "UPDATE invoice SET total = total + 1 /*{body}*/"
        )))
        .await
        .unwrap_or_else(|e| {
            panic!(
                "1,000-row UPDATE with a {}-byte comment: {e}",
                body.len() + 4
            )
        });
        tx.commit().await.expect("commit tx");

        let (count, matching): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(*) FILTER (\
               WHERE actor->>'id' IS NOT DISTINCT FROM $2 \
                 AND actor_source IS NOT DISTINCT FROM $3\
             ) \
             FROM auditstream.changes WHERE id > $1 AND op = 'UPDATE'",
        )
        .bind(start_id)
        .bind(actor_id)
        .bind(actor_source)
        .fetch_one(&mut fx.app_conn)
        .await
        .expect("count updated rows");
        assert_eq!((count, matching), (1_000, 1_000));
    }
}

/// In the sqlcommenter escape mode of `spec/transport.md`, other keys and values may hold `\'`
/// and values may hold `\\`, while the `auditstream` value never holds an escaped quote.
#[tokio::test]
async fn sqlcommenter_escape_mode_finds_one_tag_among_escaped_pairs() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;
    let tag = "auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'";
    let bodies = [
        format!(r"a='it\'s',{tag}"),
        format!(r"a='it\'s\\',{tag}"),
        format!(r"a\'b='x',{tag},c='\''"),
        // The tag is given twice.
        format!(r"a='it\'s',{tag},{tag}"),
        // `auditstream='` only inside another key, then inside another value.
        format!(r"x\'auditstream='y',b='\',{}\''", tag.replace('\'', r"\'")),
        // The tag value holds an escaped quote.
        r"a='it\'s',auditstream='x\'',b='c'".to_owned(),
    ];
    for body in &bodies {
        fx.exec_app(&format!(
            "UPDATE invoice SET total = total + 1 WHERE id = 2 /*{body}*/"
        ))
        .await;
    }

    let rows = fx.kit_projection_since(start_id).await;
    assert_eq!(
        rows,
        vec![
            "invoice|UPDATE|2|{total}|user|usr_42|comment|false",
            "invoice|UPDATE|2|{total}|user|usr_42|comment|false",
            "invoice|UPDATE|2|{total}|user|usr_42|comment|false",
            "invoice|UPDATE|2|{total}|invalid|false",
            "invoice|UPDATE|2|{total}|false",
            "invoice|UPDATE|2|{total}|false",
        ]
    );
}

#[tokio::test]
async fn no_primary_key_and_composite_primary_key_tables_capture_defined_record_id() {
    let schema_sql = [
        "CREATE TABLE public.scratch_note (note text NOT NULL, seq int NOT NULL)",
        "CREATE TABLE public.membership (\
            tenant_id text NOT NULL, \
            user_id int NOT NULL, \
            role text NOT NULL, \
            PRIMARY KEY (tenant_id, user_id)\
         )",
    ];
    let specs = vec![
        TableTriggerSpec::new("public", "scratch_note", vec![], vec![]),
        TableTriggerSpec::new(
            "public",
            "membership",
            vec!["tenant_id".to_owned(), "user_id".to_owned()],
            vec![],
        ),
    ];
    let mut fx = CaptureFixture::with_schema(&schema_sql, specs, &[]).await;

    fx.exec_app(&format!(
        "INSERT INTO scratch_note VALUES ('hello', 1) {COMMENT_USER_42}"
    ))
    .await;
    fx.exec_app(&format!(
        "UPDATE scratch_note SET note = 'world' WHERE seq = 1 {COMMENT_USER_42}"
    ))
    .await;
    fx.exec_app(&format!(
        "DELETE FROM scratch_note WHERE seq = 1 {COMMENT_USER_42}"
    ))
    .await;

    fx.exec_app(&format!(
        "INSERT INTO membership VALUES ('acme', 7, 'member') {COMMENT_API_KEY_9}"
    ))
    .await;
    fx.exec_app(&format!(
        "UPDATE membership SET role = 'admin' WHERE tenant_id = 'acme' AND user_id = 7 {COMMENT_API_KEY_9}"
    ))
    .await;
    fx.exec_app(&format!(
        "DELETE FROM membership WHERE tenant_id = 'acme' AND user_id = 7 {COMMENT_API_KEY_9}"
    ))
    .await;

    let rows = sqlx::query(
        "SELECT table_name, op, record_id::text AS record_id, actor->>'id' AS actor_id \
           FROM auditstream.changes \
          ORDER BY id ASC",
    )
    .fetch_all(&mut fx.app_conn)
    .await
    .expect("read capture rows");

    assert_eq!(rows.len(), 6);
    for (idx, expected_op) in ["INSERT", "UPDATE", "DELETE"].iter().enumerate() {
        let table: String = rows[idx].get("table_name");
        let op: String = rows[idx].get("op");
        let record_id: Option<String> = rows[idx].get("record_id");
        assert_eq!(table, "scratch_note");
        assert_eq!(op, *expected_op);
        assert_eq!(record_id, None, "no-PK table must store NULL record_id");
    }

    for (offset, expected_op) in ["INSERT", "UPDATE", "DELETE"].iter().enumerate() {
        let row = &rows[3 + offset];
        let table: String = row.get("table_name");
        let op: String = row.get("op");
        let record_id: Option<String> = row.get("record_id");
        let parsed: Value =
            serde_json::from_str(record_id.as_deref().expect("composite PK record_id"))
                .expect("valid jsonb");
        assert_eq!(table, "membership");
        assert_eq!(op, *expected_op);
        assert_eq!(parsed, json!({"tenant_id": "acme", "user_id": 7}));
    }
}

#[tokio::test]
async fn partitioned_table_captures_parent_writes_and_pins_direct_partition_insert_gap() {
    let schema_sql = [
        "CREATE TABLE public.ledger (\
            id int NOT NULL, \
            bucket int NOT NULL, \
            amount int NOT NULL, \
            PRIMARY KEY (id, bucket)\
         ) PARTITION BY RANGE (bucket)",
        "CREATE TABLE public.ledger_p1 PARTITION OF public.ledger FOR VALUES FROM (0) TO (100)",
        "CREATE TABLE public.ledger_p2 PARTITION OF public.ledger FOR VALUES FROM (100) TO (200)",
    ];
    let spec = TableTriggerSpec::new(
        "public",
        "ledger",
        vec!["id".to_owned(), "bucket".to_owned()],
        vec![],
    )
    .partitioned()
    .with_partition_key_columns(vec!["bucket".to_owned()]);
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        vec![spec.clone()],
        &["GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON public.ledger_p1, public.ledger_p2 TO {app_role}"],
    )
    .await;

    // 1. Writes through the parent table are captured under `ledger` (parent OID).
    fx.exec_app(&format!(
        "INSERT INTO public.ledger VALUES (1, 10, 500), (2, 150, 750) {COMMENT_USER_42}"
    ))
    .await;
    fx.exec_app(&format!(
        "UPDATE public.ledger SET amount = 600 WHERE id = 1 AND bucket = 10 {COMMENT_API_KEY_9}"
    ))
    .await;
    fx.exec_app(&format!(
        "DELETE FROM public.ledger WHERE id = 2 AND bucket = 150 {COMMENT_AI_AGENT}"
    ))
    .await;
    fx.exec_app(&format!("TRUNCATE public.ledger {COMMENT_USER_42}"))
        .await;

    let parent_oid: i64 = sqlx::query_scalar("SELECT 'public.ledger'::regclass::oid::bigint")
        .fetch_one(&mut fx.app_conn)
        .await
        .expect("parent oid");

    let parent_rows: Vec<(String, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT table_name, table_oid::bigint, op, actor->>'id' \
           FROM auditstream.changes \
          ORDER BY id ASC",
    )
    .fetch_all(&mut fx.app_conn)
    .await
    .expect("read parent rows");

    assert_eq!(parent_rows.len(), 5);
    for (table_name, table_oid, _, _) in &parent_rows {
        assert_eq!(table_name, "ledger");
        assert_eq!(*table_oid, parent_oid);
    }
    assert_eq!(parent_rows[0].2, "INSERT");
    assert_eq!(parent_rows[1].2, "INSERT");
    assert_eq!(parent_rows[2].2, "UPDATE");
    assert_eq!(parent_rows[2].3.as_deref(), Some("key_9"));
    assert_eq!(parent_rows[3].2, "DELETE");
    assert_eq!(parent_rows[3].3.as_deref(), Some("billing-agent"));
    assert_eq!(parent_rows[4].2, "TRUNCATE");

    // 2. Pin the documented PostgreSQL behavior: INSERT naming a child partition directly
    //    bypasses the parent's statement-level AFTER INSERT trigger.
    let before_direct = fx.max_change_id().await;
    fx.exec_app(&format!(
        "INSERT INTO public.ledger_p1 VALUES (99, 50, 123) {COMMENT_USER_42}"
    ))
    .await;
    let direct_captured: i64 =
        sqlx::query_scalar("SELECT count(*) FROM auditstream.changes WHERE id > $1")
            .bind(before_direct)
            .fetch_one(&mut fx.app_conn)
            .await
            .expect("count direct partition inserts");
    assert_eq!(
        direct_captured, 0,
        "direct INSERT into a child partition bypasses parent statement-level trigger"
    );

    // 3. Confirm D7 (`verify::check`) reports this partitioned table so operators see the caveat.
    let report = fx.verify(&[spec]).await;
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::PartitionedTable
                && f.table.as_deref() == Some("public.ledger")),
        "expected PartitionedTable finding from verify::check, got: {:?}",
        report.findings
    );
    assert!(
        !report.has_errors(),
        "clean partitioned install should have warning only, no errors: {:?}",
        report.findings
    );
}

/// `(schema_name, table_name, table_oid, op)` of the history rows written after `after_id`.
async fn identities_since(
    fx: &mut CaptureFixture,
    after_id: i64,
) -> Vec<(String, String, i64, String)> {
    sqlx::query_as(
        "SELECT schema_name, table_name, table_oid::bigint, op \
           FROM auditstream.changes WHERE id > $1 ORDER BY id",
    )
    .bind(after_id)
    .fetch_all(&mut fx.app_conn)
    .await
    .expect("read recorded identities")
}

/// Runs one insert, update, two moves (between list partitions and between the range partitions
/// of a sub-partitioned partition), delete, and truncate through `table`, and asserts that every
/// one succeeds and is recorded under `(schema, name, oid)`.
async fn assert_writes_recorded_as(
    fx: &mut CaptureFixture,
    table: &str,
    id: i32,
    (schema, name, oid): (&str, &str, i64),
) {
    let mark = fx.max_change_id().await;
    for sql in [
        format!("INSERT INTO {table} VALUES ({id}, 'eu', 'new')"),
        format!("UPDATE {table} SET status = 'late' WHERE id = {id}"),
        format!("UPDATE {table} SET region = 'us' WHERE id = {id}"),
        format!("UPDATE {table} SET id = {} WHERE id = {id}", id + 100),
        format!("DELETE FROM {table} WHERE id = {}", id + 100),
        format!("TRUNCATE {table}"),
    ] {
        fx.exec_app(&format!("{sql} {COMMENT_USER_42}")).await;
    }
    let expected: Vec<(String, String, i64, String)> =
        ["INSERT", "UPDATE", "UPDATE", "UPDATE", "DELETE", "TRUNCATE"]
            .iter()
            .map(|op| (schema.to_owned(), name.to_owned(), oid, (*op).to_owned()))
            .collect();
    assert_eq!(
        identities_since(fx, mark).await,
        expected,
        "writes through {table}"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn renamed_partitioned_tables_schemas_and_partitions_keep_recording_under_current_names() {
    let schema_sql = [
        "CREATE SCHEMA shop",
        "CREATE TABLE shop.orders (\
            id int NOT NULL, \
            region text NOT NULL, \
            status text, \
            PRIMARY KEY (id, region)\
         ) PARTITION BY LIST (region)",
        "CREATE TABLE shop.orders_eu PARTITION OF shop.orders FOR VALUES IN ('eu')",
        "CREATE TABLE shop.orders_us PARTITION OF shop.orders FOR VALUES IN ('us') \
         PARTITION BY RANGE (id)",
        "CREATE TABLE shop.orders_us_lo PARTITION OF shop.orders_us FOR VALUES FROM (MINVALUE) TO (100)",
        "CREATE TABLE shop.orders_us_hi PARTITION OF shop.orders_us FOR VALUES FROM (100) TO (MAXVALUE)",
    ];
    let spec = TableTriggerSpec::new(
        "shop",
        "orders",
        vec!["id".to_owned(), "region".to_owned()],
        vec![],
    )
    .partitioned();
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        vec![spec],
        &["GRANT USAGE ON SCHEMA shop TO {app_role}"],
    )
    .await;
    let oid: i64 = sqlx::query_scalar("SELECT 'shop.orders'::regclass::oid::bigint")
        .fetch_one(&mut fx.app_conn)
        .await
        .expect("parent oid");

    assert_writes_recorded_as(&mut fx, "shop.orders", 1, ("shop", "orders", oid)).await;

    fx.exec_ddl(&["ALTER TABLE shop.orders RENAME TO purchase_orders"])
        .await;
    assert_writes_recorded_as(
        &mut fx,
        "shop.purchase_orders",
        2,
        ("shop", "purchase_orders", oid),
    )
    .await;

    fx.exec_ddl(&["ALTER SCHEMA shop RENAME TO store"]).await;
    assert_writes_recorded_as(
        &mut fx,
        "store.purchase_orders",
        3,
        ("store", "purchase_orders", oid),
    )
    .await;

    fx.exec_ddl(&[
        "ALTER TABLE store.orders_eu RENAME TO purchase_orders_eu",
        "ALTER TABLE store.orders_us RENAME TO purchase_orders_us",
        "ALTER TABLE store.orders_us_lo RENAME TO purchase_orders_us_lo",
    ])
    .await;
    assert_writes_recorded_as(
        &mut fx,
        "store.purchase_orders",
        4,
        ("store", "purchase_orders", oid),
    )
    .await;

    // Partitions attached or created after the renames get the cloned row triggers too.
    fx.exec_ddl(&[
        "CREATE TABLE store.po_apac (LIKE store.purchase_orders)",
        "ALTER TABLE store.purchase_orders ATTACH PARTITION store.po_apac FOR VALUES IN ('apac')",
        "CREATE TABLE store.po_sa PARTITION OF store.purchase_orders FOR VALUES IN ('sa')",
    ])
    .await;
    let mark = fx.max_change_id().await;
    for sql in [
        "INSERT INTO store.purchase_orders VALUES (5, 'apac', 'new'), (6, 'sa', 'new')",
        "UPDATE store.purchase_orders SET status = 'late' WHERE id IN (5, 6)",
        "UPDATE store.purchase_orders SET region = 'apac' WHERE id = 6",
        "DELETE FROM store.purchase_orders WHERE id IN (5, 6)",
    ] {
        fx.exec_app(&format!("{sql} {COMMENT_USER_42}")).await;
    }
    let recorded = identities_since(&mut fx, mark).await;
    assert_eq!(recorded.len(), 7, "{recorded:?}");
    for (schema, name, table_oid, _) in &recorded {
        assert_eq!(
            (schema.as_str(), name.as_str(), *table_oid),
            ("store", "purchase_orders", oid)
        );
    }

    // A trigger created on a partition by a privileged role, naming another table, records the
    // partition it was created on, never the named table.
    fx.exec_ddl(&[
        "CREATE TRIGGER spoof AFTER UPDATE ON store.po_sa FOR EACH ROW \
         EXECUTE FUNCTION auditstream.capture('[\"id\"]', '[]', 'public', 'invoice')",
        "INSERT INTO store.purchase_orders VALUES (7, 'sa', 'new')",
    ])
    .await;
    let mark = fx.max_change_id().await;
    fx.exec_app(&format!(
        "UPDATE store.purchase_orders SET status = 'late' WHERE id = 7 {COMMENT_USER_42}"
    ))
    .await;
    let partition_oid: i64 = sqlx::query_scalar("SELECT 'store.po_sa'::regclass::oid::bigint")
        .fetch_one(&mut fx.app_conn)
        .await
        .expect("partition oid");
    let mut recorded = identities_since(&mut fx, mark).await;
    recorded.sort();
    assert_eq!(
        recorded,
        vec![
            (
                "store".to_owned(),
                "po_sa".to_owned(),
                partition_oid,
                "UPDATE".to_owned()
            ),
            (
                "store".to_owned(),
                "purchase_orders".to_owned(),
                oid,
                "UPDATE".to_owned()
            ),
        ]
    );
}

#[tokio::test]
async fn partitioned_table_in_private_schema_captures_dml_without_public_usage() {
    let schema_sql = [
        "CREATE SCHEMA billing",
        "REVOKE ALL ON SCHEMA billing FROM PUBLIC",
        "CREATE TABLE billing.ledger ( \
           id int NOT NULL, \
           bucket int NOT NULL, \
           amount numeric NOT NULL, \
           PRIMARY KEY (id, bucket) \
         ) PARTITION BY LIST (bucket)",
        "CREATE TABLE billing.ledger_0 PARTITION OF billing.ledger FOR VALUES IN (0)",
    ];
    let spec = TableTriggerSpec::new(
        "billing",
        "ledger",
        vec!["id".to_owned(), "bucket".to_owned()],
        vec![],
    )
    .partitioned()
    .with_partition_key_columns(vec!["bucket".to_owned()]);
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        vec![spec.clone()],
        &["GRANT USAGE ON SCHEMA billing TO {app_role}"],
    )
    .await;

    // Writes by both app_role and superuser must succeed even though auditstream_owner has NO
    // USAGE privilege on schema `billing`.
    fx.exec_app(&format!(
        "INSERT INTO billing.ledger VALUES (1, 0, 100) {COMMENT_USER_42}"
    ))
    .await;
    fx.exec_app(&format!(
        "UPDATE billing.ledger SET amount = 250 WHERE id = 1 AND bucket = 0 {COMMENT_API_KEY_9}"
    ))
    .await;
    fx.db
        .execute("DELETE FROM billing.ledger WHERE id = 1 AND bucket = 0")
        .await
        .expect("superuser DELETE on private-schema partitioned table succeeds");
    fx.exec_app(&format!("TRUNCATE billing.ledger {COMMENT_AI_AGENT}"))
        .await;

    let ops: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT schema_name, table_name, op FROM auditstream.changes ORDER BY id ASC",
    )
    .fetch_all(&mut fx.app_conn)
    .await
    .expect("read private-schema partitioned changes");
    assert_eq!(
        ops,
        vec![
            ("billing".into(), "ledger".into(), "INSERT".into()),
            ("billing".into(), "ledger".into(), "UPDATE".into()),
            ("billing".into(), "ledger".into(), "DELETE".into()),
            ("billing".into(), "ledger".into(), "TRUNCATE".into()),
        ]
    );
}

const ORDERS_LIST_SCHEMA: [&str; 3] = [
    "CREATE TABLE public.orders (\
        id int NOT NULL, \
        region text NOT NULL, \
        status text NOT NULL, \
        PRIMARY KEY (id, region)\
     ) PARTITION BY LIST (region)",
    "CREATE TABLE public.orders_eu PARTITION OF public.orders FOR VALUES IN ('eu')",
    "CREATE TABLE public.orders_us PARTITION OF public.orders FOR VALUES IN ('us')",
];

#[tokio::test]
async fn list_partitioned_update_moving_rows_records_one_update_event_per_moved_row() {
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&ORDERS_LIST_SCHEMA, vec![spec], &[]).await;

    let start = fx.max_change_id().await;
    fx.run_dml(&[
        "U: INSERT INTO orders VALUES (1, 'eu', 'new'), (2, 'eu', 'new'), (3, 'us', 'new')",
        "K: UPDATE orders SET status = 'paid' WHERE id = 1",
        "A: UPDATE orders SET region = 'us' WHERE id = 1",
        "U: UPDATE orders SET region = 'eu', status = 'x' WHERE id = 1",
    ])
    .await;
    fx.assert_changes_since(start, &[
        r#"orders|INSERT|{"id":1,"region":"eu"}|-|{"id":1,"region":"eu","status":"new"}|-|usr_42"#,
        r#"orders|INSERT|{"id":2,"region":"eu"}|-|{"id":2,"region":"eu","status":"new"}|-|usr_42"#,
        r#"orders|INSERT|{"id":3,"region":"us"}|-|{"id":3,"region":"us","status":"new"}|-|usr_42"#,
        r#"orders|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","status":"new"}|{"id":1,"region":"eu","status":"paid"}|status|key_9"#,
        r#"orders|UPDATE|{"id":1,"region":"us"}|{"id":1,"region":"eu","status":"paid"}|{"id":1,"region":"us","status":"paid"}|region|billing-agent"#,
        r#"orders|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"us","status":"paid"}|{"id":1,"region":"eu","status":"x"}|region,status|usr_42"#,
    ])
    .await;

    // One statement moving one row and updating two others in place.
    let multi = fx.max_change_id().await;
    fx.run_dml(&[
        "K: UPDATE orders SET region = CASE WHEN id = 2 THEN 'us' ELSE region END, status = status || '!'",
    ])
    .await;
    fx.assert_change_set_since(multi, &[
        r#"orders|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","status":"x"}|{"id":1,"region":"eu","status":"x!"}|status|key_9"#,
        r#"orders|UPDATE|{"id":2,"region":"us"}|{"id":2,"region":"eu","status":"new"}|{"id":2,"region":"us","status":"new!"}|region,status|key_9"#,
        r#"orders|UPDATE|{"id":3,"region":"us"}|{"id":3,"region":"us","status":"new"}|{"id":3,"region":"us","status":"new!"}|status|key_9"#,
    ])
    .await;

    let tail = fx.max_change_id().await;
    fx.run_dml(&[
        "A: MERGE INTO orders AS t USING (VALUES (3, 'eu')) AS s(id, region) ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET region = s.region",
        "U: DELETE FROM orders WHERE id = 1",
        "K: TRUNCATE orders",
    ])
    .await;
    fx.assert_changes_since(tail, &[
        r#"orders|UPDATE|{"id":3,"region":"eu"}|{"id":3,"region":"us","status":"new!"}|{"id":3,"region":"eu","status":"new!"}|region|billing-agent"#,
        r#"orders|DELETE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","status":"x!"}|-|-|usr_42"#,
        "orders|TRUNCATE|-|-|-|-|key_9",
    ])
    .await;
}

const R_COLUMN_SCHEMA: [&str; 4] = [
    "CREATE TABLE public.rows_r (id int, r text, status text, PRIMARY KEY (id, r)) PARTITION BY LIST (r)",
    "CREATE TABLE public.rows_r_a PARTITION OF public.rows_r FOR VALUES IN ('a')",
    "CREATE TABLE public.rows_r_b PARTITION OF public.rows_r FOR VALUES IN ('b')",
    "CREATE TABLE public.rows_r_c PARTITION OF public.rows_r FOR VALUES IN ('c')",
];

/// The capture functions read transition-table rows through an alias. A bare alias names a
/// column of the same name first, so a column named like the alias must never replace the
/// captured row: not in `INSERT` and `DELETE` events, and not in the row images that pair the
/// halves of a `MERGE` that moves a row (which would also record the moved row as an `INSERT`).
#[tokio::test]
async fn a_column_named_like_the_row_alias_never_replaces_the_captured_row() {
    let spec = public_spec("rows_r", &["id", "r"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&R_COLUMN_SCHEMA, vec![spec], &[]).await;

    let start = fx.max_change_id().await;
    fx.run_dml(&[
        "U: INSERT INTO rows_r VALUES (1, 'a', 'new'), (2, 'a', 'new')",
        "U: MERGE INTO rows_r AS t USING (VALUES (2, 'c'), (3, 'c')) AS s(id, r) ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET r = s.r \
         WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.r, 'merged')",
        "U: DELETE FROM rows_r WHERE id = 1",
    ])
    .await;
    fx.assert_changes_since(start, &[
        r#"rows_r|INSERT|{"id":1,"r":"a"}|-|{"id":1,"r":"a","status":"new"}|-|usr_42"#,
        r#"rows_r|INSERT|{"id":2,"r":"a"}|-|{"id":2,"r":"a","status":"new"}|-|usr_42"#,
        r#"rows_r|UPDATE|{"id":2,"r":"c"}|{"id":2,"r":"a","status":"new"}|{"id":2,"r":"c","status":"new"}|r|usr_42"#,
        r#"rows_r|INSERT|{"id":3,"r":"c"}|-|{"id":3,"r":"c","status":"merged"}|-|usr_42"#,
        r#"rows_r|DELETE|{"id":1,"r":"a"}|{"id":1,"r":"a","status":"new"}|-|-|usr_42"#,
    ])
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn range_and_multi_level_partition_moves_are_captured_once_when_nested_or_rolled_back() {
    let schema_sql = [
        "CREATE TABLE public.ledger (\
            id int NOT NULL, \
            bucket int NOT NULL, \
            kind text NOT NULL, \
            amount int NOT NULL, \
            note text, \
            PRIMARY KEY (id, bucket, kind)\
         ) PARTITION BY RANGE (bucket)",
        "CREATE TABLE public.ledger_low PARTITION OF public.ledger \
         FOR VALUES FROM (0) TO (100) PARTITION BY LIST (kind)",
        "CREATE TABLE public.ledger_low_a PARTITION OF public.ledger_low FOR VALUES IN ('a')",
        "CREATE TABLE public.ledger_low_b PARTITION OF public.ledger_low FOR VALUES IN ('b')",
        "CREATE TABLE public.ledger_high PARTITION OF public.ledger FOR VALUES FROM (100) TO (200)",
        "CREATE TABLE public.ledger_cmd (id int NOT NULL, target int NOT NULL)",
        "CREATE FUNCTION public.ledger_cmd_apply() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           UPDATE public.ledger SET bucket = NEW.target WHERE id = NEW.id; \
           RETURN NULL; \
         END $$",
        "CREATE TRIGGER ledger_cmd_apply AFTER INSERT ON public.ledger_cmd \
         FOR EACH ROW EXECUTE FUNCTION public.ledger_cmd_apply()",
        "CREATE FUNCTION public.ledger_reshuffle() RETURNS void LANGUAGE plpgsql AS $$ \
         BEGIN \
           UPDATE public.ledger SET bucket = 170 WHERE id = 1; \
           UPDATE public.ledger SET bucket = 180 WHERE id = 1; \
           DELETE FROM public.ledger WHERE id = 2; \
           INSERT INTO public.ledger VALUES (3, 199, 'b', 1, 'n3'); \
         END $$",
    ];
    let spec = public_spec("ledger", &["id", "bucket", "kind"], &["note"]).partitioned();
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        vec![spec],
        &["GRANT INSERT ON public.ledger_cmd TO {app_role}"],
    )
    .await;

    let start = fx.max_change_id().await;
    fx.run_dml(&[
        "U: INSERT INTO ledger VALUES (1, 10, 'a', 100, 'n1'), (2, 20, 'a', 200, 'n2')",
        // RANGE move between top-level partitions.
        "K: UPDATE ledger SET bucket = 150 WHERE id = 1",
        // Move between leaves of the LIST sub-partitioned `ledger_low`, also changing a
        // regular column and an excluded column.
        "A: UPDATE ledger SET kind = 'b', amount = 250, note = 'moved' WHERE id = 2",
        // Move made by an UPDATE inside another table's trigger (`pg_trigger_depth() = 1`).
        "U: INSERT INTO ledger_cmd VALUES (1, 50)",
    ])
    .await;
    fx.assert_changes_since(start, &[
        r#"ledger|INSERT|{"id":1,"bucket":10,"kind":"a"}|-|{"id":1,"bucket":10,"kind":"a","amount":100}|-|usr_42"#,
        r#"ledger|INSERT|{"id":2,"bucket":20,"kind":"a"}|-|{"id":2,"bucket":20,"kind":"a","amount":200}|-|usr_42"#,
        r#"ledger|UPDATE|{"id":1,"bucket":150,"kind":"a"}|{"id":1,"bucket":10,"kind":"a","amount":100}|{"id":1,"bucket":150,"kind":"a","amount":100}|bucket|key_9"#,
        r#"ledger|UPDATE|{"id":2,"bucket":20,"kind":"b"}|{"id":2,"bucket":20,"kind":"a","amount":200}|{"id":2,"bucket":20,"kind":"b","amount":250}|amount,kind|billing-agent"#,
        r#"ledger|UPDATE|{"id":1,"bucket":50,"kind":"a"}|{"id":1,"bucket":150,"kind":"a","amount":100}|{"id":1,"bucket":50,"kind":"a","amount":100}|bucket|usr_42"#,
    ])
    .await;

    // A move rolled back to a savepoint leaves no event; the retried move records one.
    let savepoint = fx.max_change_id().await;
    let mut tx = fx.app_conn.begin().await.expect("begin savepoint tx");
    tx.execute("SAVEPOINT before_move")
        .await
        .expect("savepoint");
    tx.execute(AssertSqlSafe(format!(
        "UPDATE ledger SET bucket = 120 WHERE id = 2 {COMMENT_API_KEY_9}"
    )))
    .await
    .expect("move rolled back later");
    tx.execute("ROLLBACK TO SAVEPOINT before_move")
        .await
        .expect("rollback to savepoint");
    tx.execute(AssertSqlSafe(format!(
        "UPDATE ledger SET bucket = 130 WHERE id = 2 {COMMENT_API_KEY_9}"
    )))
    .await
    .expect("move kept");
    tx.commit().await.expect("commit savepoint tx");
    fx.assert_changes_since(savepoint, &[
        r#"ledger|UPDATE|{"id":2,"bucket":130,"kind":"b"}|{"id":2,"bucket":20,"kind":"b","amount":250}|{"id":2,"bucket":130,"kind":"b","amount":250}|bucket|key_9"#,
    ])
    .await;

    // Statements run one after another at the same trigger depth: a move, an in-partition
    // key change, a DELETE and an INSERT each record exactly one event.
    let function = fx.max_change_id().await;
    fx.run_dml(&["A: SELECT public.ledger_reshuffle()"]).await;
    fx.assert_changes_since(function, &[
        r#"ledger|UPDATE|{"id":1,"bucket":170,"kind":"a"}|{"id":1,"bucket":50,"kind":"a","amount":100}|{"id":1,"bucket":170,"kind":"a","amount":100}|bucket|billing-agent"#,
        r#"ledger|UPDATE|{"id":1,"bucket":180,"kind":"a"}|{"id":1,"bucket":170,"kind":"a","amount":100}|{"id":1,"bucket":180,"kind":"a","amount":100}|bucket|billing-agent"#,
        r#"ledger|DELETE|{"id":2,"bucket":130,"kind":"b"}|{"id":2,"bucket":130,"kind":"b","amount":250}|-|-|billing-agent"#,
        r#"ledger|INSERT|{"id":3,"bucket":199,"kind":"b"}|-|{"id":3,"bucket":199,"kind":"b","amount":1}|-|billing-agent"#,
    ])
    .await;
}

#[tokio::test]
async fn partition_move_discarded_by_a_destination_trigger_is_recorded_as_a_delete() {
    // ADR-0010's counterexample for statement-level UPDATE capture: a BEFORE INSERT trigger on
    // the destination partition discards one of the moved rows.
    let schema_sql = [
        "CREATE TABLE public.ledger (\
            id int NOT NULL, \
            bucket int NOT NULL, \
            amount int NOT NULL, \
            PRIMARY KEY (id, bucket)\
         ) PARTITION BY RANGE (bucket)",
        "CREATE TABLE public.ledger_low PARTITION OF public.ledger FOR VALUES FROM (0) TO (100)",
        "CREATE TABLE public.ledger_high PARTITION OF public.ledger FOR VALUES FROM (100) TO (200)",
        "CREATE FUNCTION public.discard_negative() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF NEW.amount < 0 THEN RETURN NULL; END IF; RETURN NEW; END $$",
        "CREATE TRIGGER discard_negative BEFORE INSERT ON public.ledger_high \
         FOR EACH ROW EXECUTE FUNCTION public.discard_negative()",
    ];
    let spec = public_spec("ledger", &["id", "bucket"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&schema_sql, vec![spec], &[]).await;

    fx.run_dml(&["U: INSERT INTO ledger VALUES (10, 10, -1), (11, 20, 5), (12, 30, 7)"])
        .await;
    let start = fx.max_change_id().await;
    fx.run_dml(&["K: UPDATE ledger SET bucket = bucket + 100"])
        .await;

    // Rows 11 and 12 pair with their own source images; row 10, which the user trigger kept out
    // of `ledger_high`, is recorded as a DELETE by the same actor.
    fx.assert_change_set_since(start, &[
        r#"ledger|UPDATE|{"id":11,"bucket":120}|{"id":11,"bucket":20,"amount":5}|{"id":11,"bucket":120,"amount":5}|bucket|key_9"#,
        r#"ledger|UPDATE|{"id":12,"bucket":130}|{"id":12,"bucket":30,"amount":7}|{"id":12,"bucket":130,"amount":7}|bucket|key_9"#,
        r#"ledger|DELETE|{"id":10,"bucket":10}|{"id":10,"bucket":10,"amount":-1}|-|-|key_9"#,
    ])
    .await;

    // A role without DELETE privilege cannot remove a row without a history event either.
    fx.exec_ddl(&[&format!(
        "REVOKE DELETE ON public.ledger FROM {}",
        quote_ident(&fx.app_role)
    )])
    .await;
    fx.run_dml(&["U: INSERT INTO ledger VALUES (13, 40, 1)"])
        .await;
    let revoked = fx.max_change_id().await;
    fx.run_dml(&["A: UPDATE ledger SET bucket = 140, amount = -1 WHERE id = 13"])
        .await;
    fx.assert_changes_since(revoked, &[
        r#"ledger|DELETE|{"id":13,"bucket":40}|{"id":13,"bucket":40,"amount":1}|-|-|billing-agent"#,
    ])
    .await;
    let denied = fx
        .app_conn
        .execute(AssertSqlSafe(format!(
            "DELETE FROM ledger WHERE id = 11 {COMMENT_USER_42}"
        )))
        .await
        .expect_err("the role has no DELETE privilege");
    assert_eq!(sqlstate(&denied).as_deref(), Some("42501"), "{denied}");

    // MERGE: a discarded move followed by an inserted row records a DELETE and an INSERT, never
    // an UPDATE linking the two rows.
    fx.exec_ddl(&[&format!(
        "GRANT DELETE ON public.ledger TO {}",
        quote_ident(&fx.app_role)
    )])
    .await;
    fx.run_dml(&["U: INSERT INTO ledger VALUES (14, 50, 3)"])
        .await;
    let merge = fx.max_change_id().await;
    fx.run_dml(&[
        "K: MERGE INTO ledger AS t USING (VALUES (14, 150, -2), (15, 60, 1)) AS s(id, b, a) \
         ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET bucket = s.b, amount = s.a \
         WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.b, s.a)",
    ])
    .await;
    fx.assert_change_set_since(
        merge,
        &[
            r#"ledger|DELETE|{"id":14,"bucket":50}|{"id":14,"bucket":50,"amount":3}|-|-|key_9"#,
            r#"ledger|INSERT|{"id":15,"bucket":60}|-|{"id":15,"bucket":60,"amount":1}|-|key_9"#,
        ],
    )
    .await;
    fx.assert_move_state_empty().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn session_settings_and_statements_without_an_update_never_produce_move_events() {
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&ORDERS_LIST_SCHEMA, vec![spec], &[]).await;
    fx.run_dml(&["U: INSERT INTO orders VALUES (1, 'eu', 'new')"])
        .await;
    let start = fx.max_change_id().await;

    // 1. Settings planted by an INSERT, in the shape the 0.1 development branch used for its
    //    row-movement state, write nothing but the INSERT.
    fx.run_dml(&[
        "U: INSERT INTO orders (id, region, status) SELECT 6, 'us', CASE \
           WHEN pg_catalog.set_config('auditstream._mv0', pg_catalog.encode(\
             pg_catalog.timestamptz_send(pg_catalog.statement_timestamp()), 'hex') || ':1', true) IS NOT NULL \
            AND pg_catalog.set_config('auditstream._mvs0', pg_catalog.encode(\
             pg_catalog.timestamptz_send(pg_catalog.statement_timestamp()), 'hex') \
             || '|6:public|6:orders|1|{\"id\":6,\"region\":\"eu\",\"status\":\"FORGED\"}', true) IS NOT NULL \
           THEN 'new' END",
    ])
    .await;
    fx.assert_changes_since(start, &[
        r#"orders|INSERT|{"id":6,"region":"us"}|-|{"id":6,"region":"us","status":"new"}|-|usr_42"#,
    ])
    .await;

    // 2. An upsert opens an UPDATE window but cannot move rows: planted settings change nothing.
    let upsert = fx.max_change_id().await;
    fx.run_dml(&[
        "K: INSERT INTO orders VALUES (6, 'us', 'again'), (7, 'us', 'new') \
         ON CONFLICT (id, region) DO UPDATE SET status = CASE \
           WHEN pg_catalog.set_config('auditstream._mvs0', '{\"id\":99}', true) IS NOT NULL THEN 'upd' END",
    ])
    .await;
    fx.assert_changes_since(upsert, &[
        r#"orders|UPDATE|{"id":6,"region":"us"}|{"id":6,"region":"us","status":"new"}|{"id":6,"region":"us","status":"upd"}|status|key_9"#,
        r#"orders|INSERT|{"id":7,"region":"us"}|-|{"id":7,"region":"us","status":"new"}|-|key_9"#,
    ])
    .await;

    // 3. Settings cleared and restored around a genuine move change nothing either.
    let moved = fx.max_change_id().await;
    fx.exec_app(&format!(
        "UPDATE orders SET region = 'us' WHERE id = 1 \
           AND pg_catalog.length(\
             pg_catalog.set_config('auditstream._mv0', '', true) \
             || pg_catalog.set_config('auditstream._mvs0', '{{\"id\":99}}', true)\
           ) >= 0 \
         RETURNING pg_catalog.set_config('auditstream._mv0', 'x', true) \
         {COMMENT_API_KEY_9}"
    ))
    .await;
    fx.assert_changes_since(moved, &[
        r#"orders|UPDATE|{"id":1,"region":"us"}|{"id":1,"region":"eu","status":"new"}|{"id":1,"region":"us","status":"new"}|region|key_9"#,
    ])
    .await;

    // 4. Session-level values left on a pooled connection never link a DELETE to an INSERT.
    fx.exec_app("SET auditstream._mv0 = '1:1'").await;
    fx.exec_app(r#"SET auditstream._mvs0 = '1|{"id":99}'"#)
        .await;
    let pooled = fx.max_change_id().await;
    fx.run_dml(&[
        "U: WITH d AS (DELETE FROM orders WHERE id = 1 RETURNING id) \
            INSERT INTO orders SELECT id + 1, 'eu', 'new' FROM d",
    ])
    .await;
    fx.assert_change_set_since(pooled, &[
        r#"orders|DELETE|{"id":1,"region":"us"}|{"id":1,"region":"us","status":"new"}|-|-|usr_42"#,
        r#"orders|INSERT|{"id":2,"region":"eu"}|-|{"id":2,"region":"eu","status":"new"}|-|usr_42"#,
    ])
    .await;
    fx.exec_app("RESET ALL").await;

    // 5. The application role can neither read nor write the row-movement state of its own
    //    session, which the move above created in its temporary schema.
    for sql in [
        "SELECT * FROM pg_temp.auditstream_move",
        "INSERT INTO pg_temp.auditstream_move (tx, rel, depth, kind) \
         VALUES (pg_catalog.pg_current_xact_id(), 'public.orders'::regclass, 1, 'H')",
        "UPDATE pg_temp.auditstream_move SET image = '{}'",
        "DELETE FROM pg_temp.auditstream_move",
        "TRUNCATE pg_temp.auditstream_move",
        "SELECT pg_catalog.nextval('pg_temp.auditstream_move_seq')",
        "SELECT pg_catalog.setval('pg_temp.auditstream_move_seq', 1)",
        "DROP TABLE pg_temp.auditstream_move",
        "ALTER TABLE pg_temp.auditstream_move ADD COLUMN x int",
        "CREATE TRIGGER t BEFORE INSERT ON pg_temp.auditstream_move \
           FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger()",
    ] {
        let err = fx
            .app_conn
            .execute(AssertSqlSafe(sql.to_owned()))
            .await
            .expect_err("application roles have no privileges on the row-movement state");
        assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{sql}: {err}");
    }
    fx.assert_move_state_empty().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn foreign_key_actions_on_partitioned_tables_are_recorded_with_and_without_moves() {
    let schema_sql = [
        "CREATE TABLE public.customers (id int PRIMARY KEY)",
        "CREATE TABLE public.regions (code text PRIMARY KEY)",
        "CREATE TABLE public.kids (id int PRIMARY KEY)",
        "CREATE TABLE public.owners (id int PRIMARY KEY)",
        "CREATE TABLE public.orders (\
            id int NOT NULL, \
            region text NOT NULL REFERENCES public.regions ON UPDATE CASCADE, \
            customer_id int REFERENCES public.customers ON UPDATE CASCADE ON DELETE SET NULL, \
            kid int DEFAULT 0 REFERENCES public.kids ON DELETE SET DEFAULT, \
            owner_id int REFERENCES public.owners ON DELETE CASCADE, \
            PRIMARY KEY (id, region)\
         ) PARTITION BY LIST (region)",
        "CREATE TABLE public.orders_eu PARTITION OF public.orders FOR VALUES IN ('eu')",
        "CREATE TABLE public.orders_rest PARTITION OF public.orders DEFAULT",
        "INSERT INTO public.customers VALUES (1), (2)",
        "INSERT INTO public.regions VALUES ('eu'), ('apac')",
        "INSERT INTO public.kids VALUES (0), (1)",
        "INSERT INTO public.owners VALUES (1), (2)",
    ];
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        vec![spec],
        &[
            "GRANT SELECT, UPDATE, DELETE ON public.customers, public.regions, public.kids, \
         public.owners TO {app_role}",
        ],
    )
    .await;
    fx.run_dml(&[
        "U: INSERT INTO orders VALUES (1, 'eu', 1, 1, 1), (2, 'apac', 2, 1, 2), (3, 'eu', 2, 0, 2)",
    ])
    .await;

    // ON UPDATE CASCADE without a move.
    let step = fx.max_change_id().await;
    fx.run_dml(&["K: UPDATE customers SET id = 20 WHERE id = 2"])
        .await;
    fx.assert_change_set_since(step, &[
        r#"orders|UPDATE|{"id":2,"region":"apac"}|{"id":2,"region":"apac","customer_id":2,"kid":1,"owner_id":2}|{"id":2,"region":"apac","customer_id":20,"kid":1,"owner_id":2}|customer_id|key_9"#,
        r#"orders|UPDATE|{"id":3,"region":"eu"}|{"id":3,"region":"eu","customer_id":2,"kid":0,"owner_id":2}|{"id":3,"region":"eu","customer_id":20,"kid":0,"owner_id":2}|customer_id|key_9"#,
    ])
    .await;

    // ON DELETE SET NULL, two rows in different partitions.
    let step = fx.max_change_id().await;
    fx.run_dml(&["A: DELETE FROM customers WHERE id = 20"])
        .await;
    fx.assert_change_set_since(step, &[
        r#"orders|UPDATE|{"id":2,"region":"apac"}|{"id":2,"region":"apac","customer_id":20,"kid":1,"owner_id":2}|{"id":2,"region":"apac","customer_id":null,"kid":1,"owner_id":2}|customer_id|billing-agent"#,
        r#"orders|UPDATE|{"id":3,"region":"eu"}|{"id":3,"region":"eu","customer_id":20,"kid":0,"owner_id":2}|{"id":3,"region":"eu","customer_id":null,"kid":0,"owner_id":2}|customer_id|billing-agent"#,
    ])
    .await;

    // ON UPDATE CASCADE on the partition key: rows 1 and 3 move from `orders_eu` to the DEFAULT
    // partition and are recorded as one UPDATE each.
    let step = fx.max_change_id().await;
    fx.run_dml(&["U: UPDATE regions SET code = 'eu2' WHERE code = 'eu'"])
        .await;
    fx.assert_change_set_since(step, &[
        r#"orders|UPDATE|{"id":1,"region":"eu2"}|{"id":1,"region":"eu","customer_id":1,"kid":1,"owner_id":1}|{"id":1,"region":"eu2","customer_id":1,"kid":1,"owner_id":1}|region|usr_42"#,
        r#"orders|UPDATE|{"id":3,"region":"eu2"}|{"id":3,"region":"eu","customer_id":null,"kid":0,"owner_id":2}|{"id":3,"region":"eu2","customer_id":null,"kid":0,"owner_id":2}|region|usr_42"#,
    ])
    .await;

    // ON DELETE SET DEFAULT.
    let step = fx.max_change_id().await;
    fx.run_dml(&["K: DELETE FROM kids WHERE id = 1"]).await;
    fx.assert_change_set_since(step, &[
        r#"orders|UPDATE|{"id":1,"region":"eu2"}|{"id":1,"region":"eu2","customer_id":1,"kid":1,"owner_id":1}|{"id":1,"region":"eu2","customer_id":1,"kid":0,"owner_id":1}|kid|key_9"#,
        r#"orders|UPDATE|{"id":2,"region":"apac"}|{"id":2,"region":"apac","customer_id":null,"kid":1,"owner_id":2}|{"id":2,"region":"apac","customer_id":null,"kid":0,"owner_id":2}|kid|key_9"#,
    ])
    .await;

    // ON DELETE CASCADE.
    let step = fx.max_change_id().await;
    fx.run_dml(&["A: DELETE FROM owners WHERE id = 2"]).await;
    fx.assert_change_set_since(step, &[
        r#"orders|DELETE|{"id":2,"region":"apac"}|{"id":2,"region":"apac","customer_id":null,"kid":0,"owner_id":2}|-|-|billing-agent"#,
        r#"orders|DELETE|{"id":3,"region":"eu2"}|{"id":3,"region":"eu2","customer_id":null,"kid":0,"owner_id":2}|-|-|billing-agent"#,
    ])
    .await;

    // A direct move back into `orders_eu` after the cascades: one UPDATE event, nothing left over.
    let step = fx.max_change_id().await;
    fx.exec_ddl(&["INSERT INTO public.regions VALUES ('eu')"])
        .await;
    fx.run_dml(&["K: UPDATE orders SET region = 'eu' WHERE id = 1"])
        .await;
    fx.assert_changes_since(step, &[
        r#"orders|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu2","customer_id":1,"kid":0,"owner_id":1}|{"id":1,"region":"eu","customer_id":1,"kid":0,"owner_id":1}|region|key_9"#,
    ])
    .await;
    fx.assert_move_state_empty().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn foreign_key_diamonds_cascades_in_ctes_and_multi_level_cascades_are_recorded() {
    // `oa` gets its FK to users before carts' FK to users, `ob` after: the two trigger orders.
    let schema_sql = [
        "CREATE TABLE public.users (id int PRIMARY KEY, \
           parent_id int REFERENCES public.users ON DELETE CASCADE)",
        "CREATE TABLE public.oa (id int NOT NULL, region text NOT NULL, created_by int, \
           cart_id int, PRIMARY KEY (id, region)) PARTITION BY LIST (region)",
        "CREATE TABLE public.oa_eu PARTITION OF public.oa FOR VALUES IN ('eu')",
        "CREATE TABLE public.oa_us PARTITION OF public.oa FOR VALUES IN ('us')",
        "ALTER TABLE public.oa ADD FOREIGN KEY (created_by) REFERENCES public.users \
           ON DELETE SET NULL ON UPDATE CASCADE",
        "CREATE TABLE public.carts (id int PRIMARY KEY, \
           user_id int REFERENCES public.users ON DELETE CASCADE ON UPDATE CASCADE)",
        "ALTER TABLE public.oa ADD FOREIGN KEY (cart_id) REFERENCES public.carts ON DELETE SET NULL",
        "CREATE TABLE public.ob (id int NOT NULL, region text NOT NULL, created_by int, \
           cart_id int, PRIMARY KEY (id, region)) PARTITION BY LIST (region)",
        "CREATE TABLE public.ob_eu PARTITION OF public.ob FOR VALUES IN ('eu')",
        "CREATE TABLE public.ob_us PARTITION OF public.ob FOR VALUES IN ('us')",
        "ALTER TABLE public.ob ADD FOREIGN KEY (cart_id) REFERENCES public.carts ON DELETE SET NULL",
        "ALTER TABLE public.ob ADD FOREIGN KEY (created_by) REFERENCES public.users \
           ON DELETE SET NULL ON UPDATE CASCADE",
        "INSERT INTO public.users VALUES (1, NULL), (2, NULL), (3, NULL), (4, NULL), (5, NULL), \
           (6, 5), (7, 6)",
        "INSERT INTO public.carts VALUES (10, 1), (20, 2)",
    ];
    let specs = vec![
        public_spec("oa", &["id", "region"], &[]).partitioned(),
        public_spec("ob", &["id", "region"], &[]).partitioned(),
    ];
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        specs,
        &["GRANT SELECT, UPDATE, DELETE ON public.users, public.carts TO {app_role}"],
    )
    .await;
    fx.run_dml(&[
        "U: INSERT INTO oa VALUES (1, 'eu', 1, 10), (2, 'us', 2, 20), (3, 'eu', 3, NULL), \
            (4, 'eu', NULL, NULL), (5, 'eu', 4, NULL), (6, 'us', 7, NULL)",
        "U: INSERT INTO ob VALUES (1, 'eu', 1, 10), (2, 'us', 2, 20)",
    ])
    .await;

    // Diamond: the user's row in oa/ob is set to NULL directly and, one trigger pass later,
    // through the cart that the user's deletion cascades to.
    let step = fx.max_change_id().await;
    fx.run_dml(&["A: DELETE FROM users WHERE id = 1"]).await;
    fx.assert_change_set_since(step, &[
        r#"oa|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","created_by":1,"cart_id":10}|{"id":1,"region":"eu","created_by":null,"cart_id":10}|created_by|billing-agent"#,
        r#"oa|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","created_by":null,"cart_id":10}|{"id":1,"region":"eu","created_by":null,"cart_id":null}|cart_id|billing-agent"#,
        r#"ob|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","created_by":1,"cart_id":10}|{"id":1,"region":"eu","created_by":null,"cart_id":10}|created_by|billing-agent"#,
        r#"ob|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","created_by":null,"cart_id":10}|{"id":1,"region":"eu","created_by":null,"cart_id":null}|cart_id|billing-agent"#,
    ])
    .await;

    // ON UPDATE CASCADE through both paths (carts are not audited).
    let step = fx.max_change_id().await;
    fx.run_dml(&["K: UPDATE users SET id = 22 WHERE id = 2"])
        .await;
    fx.assert_change_set_since(step, &[
        r#"oa|UPDATE|{"id":2,"region":"us"}|{"id":2,"region":"us","created_by":2,"cart_id":20}|{"id":2,"region":"us","created_by":22,"cart_id":20}|created_by|key_9"#,
        r#"ob|UPDATE|{"id":2,"region":"us"}|{"id":2,"region":"us","created_by":2,"cart_id":20}|{"id":2,"region":"us","created_by":22,"cart_id":20}|created_by|key_9"#,
    ])
    .await;

    // A moving UPDATE of oa in a CTE whose DELETE of a referenced user sets oa rows to NULL.
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "U: WITH d AS (DELETE FROM users WHERE id = 4 RETURNING id) \
            UPDATE oa SET region = 'us' WHERE id = 4",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"oa|UPDATE|{"id":4,"region":"us"}|{"id":4,"region":"eu","created_by":null,"cart_id":null}|{"id":4,"region":"us","created_by":null,"cart_id":null}|region|usr_42"#,
        r#"oa|UPDATE|{"id":5,"region":"eu"}|{"id":5,"region":"eu","created_by":4,"cart_id":null}|{"id":5,"region":"eu","created_by":null,"cart_id":null}|created_by|usr_42"#,
    ])
    .await;

    // A moving UPDATE of oa in a CTE that also changes a referenced key (ON UPDATE CASCADE).
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "K: WITH c AS (UPDATE users SET id = 33 WHERE id = 3 RETURNING 1) \
            UPDATE oa SET region = 'eu' WHERE id = 4",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"oa|UPDATE|{"id":4,"region":"eu"}|{"id":4,"region":"us","created_by":null,"cart_id":null}|{"id":4,"region":"eu","created_by":null,"cart_id":null}|region|key_9"#,
        r#"oa|UPDATE|{"id":3,"region":"eu"}|{"id":3,"region":"eu","created_by":3,"cart_id":null}|{"id":3,"region":"eu","created_by":33,"cart_id":null}|created_by|key_9"#,
    ])
    .await;

    // Multi-level cascade: deleting user 5 deletes 6 and 7, and oa's reference to 7 is set to
    // NULL three trigger levels down.
    let step = fx.max_change_id().await;
    fx.run_dml(&["A: DELETE FROM users WHERE id = 5"]).await;
    fx.assert_changes_since(step, &[
        r#"oa|UPDATE|{"id":6,"region":"us"}|{"id":6,"region":"us","created_by":7,"cart_id":null}|{"id":6,"region":"us","created_by":null,"cart_id":null}|created_by|billing-agent"#,
    ])
    .await;

    // The same diamond inside an explicit transaction followed by a plain move.
    fx.exec_ddl(&[
        "INSERT INTO public.users VALUES (8, NULL)",
        "INSERT INTO public.carts VALUES (80, 8)",
        "UPDATE public.oa SET created_by = 8, cart_id = 80 WHERE id = 2",
    ])
    .await;
    let step = fx.max_change_id().await;
    fx.exec_app("BEGIN").await;
    fx.run_dml(&[
        "A: DELETE FROM users WHERE id = 8",
        "A: UPDATE oa SET region = 'eu' WHERE id = 2",
    ])
    .await;
    fx.exec_app("COMMIT").await;
    fx.assert_change_set_since(step, &[
        r#"oa|UPDATE|{"id":2,"region":"us"}|{"id":2,"region":"us","created_by":8,"cart_id":80}|{"id":2,"region":"us","created_by":null,"cart_id":80}|created_by|billing-agent"#,
        r#"oa|UPDATE|{"id":2,"region":"us"}|{"id":2,"region":"us","created_by":null,"cart_id":80}|{"id":2,"region":"us","created_by":null,"cart_id":null}|cart_id|billing-agent"#,
        r#"oa|UPDATE|{"id":2,"region":"eu"}|{"id":2,"region":"us","created_by":null,"cart_id":null}|{"id":2,"region":"eu","created_by":null,"cart_id":null}|region|billing-agent"#,
    ])
    .await;
    fx.assert_move_state_empty().await;
}

#[tokio::test]
async fn foreign_key_actions_in_rolled_back_blocks_never_hide_moves_on_the_connection() {
    let schema_sql = [
        "CREATE TABLE public.customers (id int PRIMARY KEY)",
        "CREATE TABLE public.orders (id int NOT NULL, region text NOT NULL, \
           status text NOT NULL, customer_id int REFERENCES public.customers ON DELETE SET NULL, \
           PRIMARY KEY (id, region)) PARTITION BY LIST (region)",
        "CREATE TABLE public.orders_eu PARTITION OF public.orders FOR VALUES IN ('eu')",
        "CREATE TABLE public.orders_us PARTITION OF public.orders FOR VALUES IN ('us')",
        "INSERT INTO public.customers VALUES (1), (2)",
    ];
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        vec![spec],
        &["GRANT SELECT, DELETE ON public.customers TO {app_role}"],
    )
    .await;
    fx.run_dml(&[
        "U: INSERT INTO orders VALUES (1, 'eu', 'new', 1), (5, 'eu', 'victim', NULL), \
            (8, 'eu', 'other', 2), (9, 'eu', 'other', NULL)",
    ])
    .await;
    // A temporary function, which any role may create, runs an FK action on the audited table
    // inside a block that is rolled back, while the outer UPDATE moves a row.
    fx.exec_app(
        "CREATE FUNCTION pg_temp.noise() RETURNS boolean LANGUAGE plpgsql AS $$ \
         BEGIN \
           BEGIN \
             WITH d AS (DELETE FROM public.customers WHERE true RETURNING 1) \
               UPDATE public.orders SET status = status WHERE false; \
             RAISE EXCEPTION 'undo'; \
           EXCEPTION WHEN raise_exception THEN NULL; \
           END; \
           RETURN true; \
         END $$",
    )
    .await;
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "U: UPDATE orders SET region = 'us', status = 'tampered' WHERE id = 5 AND pg_temp.noise()",
        "U: UPDATE orders SET region = 'us', status = 'next' WHERE id = 8",
    ])
    .await;
    fx.exec_app("BEGIN").await;
    fx.run_dml(&[
        "U: UPDATE orders SET region = 'us', status = 'in tx' WHERE id = 9 AND pg_temp.noise()",
        "U: UPDATE orders SET region = 'eu', status = 'in tx 2' WHERE id = 9",
    ])
    .await;
    fx.exec_app("COMMIT").await;
    fx.assert_changes_since(step, &[
        r#"orders|UPDATE|{"id":5,"region":"us"}|{"id":5,"region":"eu","status":"victim","customer_id":null}|{"id":5,"region":"us","status":"tampered","customer_id":null}|region,status|usr_42"#,
        r#"orders|UPDATE|{"id":8,"region":"us"}|{"id":8,"region":"eu","status":"other","customer_id":2}|{"id":8,"region":"us","status":"next","customer_id":2}|region,status|usr_42"#,
        r#"orders|UPDATE|{"id":9,"region":"us"}|{"id":9,"region":"eu","status":"other","customer_id":null}|{"id":9,"region":"us","status":"in tx","customer_id":null}|region,status|usr_42"#,
        r#"orders|UPDATE|{"id":9,"region":"eu"}|{"id":9,"region":"us","status":"in tx","customer_id":null}|{"id":9,"region":"eu","status":"in tx 2","customer_id":null}|region,status|usr_42"#,
    ])
    .await;
    let customers: i64 = sqlx::query_scalar("SELECT count(*) FROM public.customers")
        .fetch_one(fx.db.pool())
        .await
        .expect("count customers");
    assert_eq!(customers, 2, "the rolled-back block deleted nothing");
    fx.assert_move_state_empty().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn objects_planted_in_the_session_temporary_schema_make_writes_fail_closed() {
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&ORDERS_LIST_SCHEMA, vec![spec], &[]).await;
    fx.run_dml(&["U: INSERT INTO orders VALUES (1, 'eu', 'new'), (2, 'eu', 'new')"])
        .await;
    let step = fx.max_change_id().await;

    // A session that creates a relation under the name of the state table before capture()
    // does cannot move rows; statements that move no rows never touch the state.
    let mut planted = PgConnection::connect(&fx.app_url).await.expect("connect");
    planted
        .execute("CREATE TEMP TABLE auditstream_move (tx xid8, rel oid, depth int, kind \"char\")")
        .await
        .expect("plant a temporary table");
    let err = planted
        .execute(AssertSqlSafe(format!(
            "UPDATE orders SET region = 'us' WHERE id = 1 {COMMENT_USER_42}"
        )))
        .await
        .expect_err("a move must fail while the state name is taken");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    for sql in [
        format!("INSERT INTO orders VALUES (3, 'eu', 'new') {COMMENT_USER_42}"),
        format!("UPDATE orders SET status = 'kept' WHERE id = 1 {COMMENT_USER_42}"),
        format!("DELETE FROM orders WHERE id = 3 {COMMENT_USER_42}"),
    ] {
        planted
            .execute(AssertSqlSafe(sql.clone()))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    fx.assert_changes_since(step, &[
        r#"orders|INSERT|{"id":3,"region":"eu"}|-|{"id":3,"region":"eu","status":"new"}|-|usr_42"#,
        r#"orders|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","status":"new"}|{"id":1,"region":"eu","status":"kept"}|status|usr_42"#,
        r#"orders|DELETE|{"id":3,"region":"eu"}|{"id":3,"region":"eu","status":"new"}|-|-|usr_42"#,
    ])
    .await;

    // A session that creates the per-transaction marker itself makes every write to the
    // partitioned table fail in that transaction.
    let step = fx.max_change_id().await;
    let mut marker = PgConnection::connect(&fx.app_url).await.expect("connect");
    marker.execute("BEGIN").await.expect("begin");
    marker
        .execute("CREATE TEMP TABLE auditstream_move_tx () ON COMMIT DROP")
        .await
        .expect("plant the marker");
    let err = marker
        .execute(AssertSqlSafe(format!(
            "UPDATE orders SET region = 'us' WHERE id = 2 {COMMENT_USER_42}"
        )))
        .await
        .expect_err("a move must fail while the marker name is taken");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    marker.execute("ROLLBACK").await.expect("rollback");
    marker.execute("BEGIN").await.expect("begin");
    marker
        .execute("CREATE TEMP TABLE auditstream_move_tx () ON COMMIT DROP")
        .await
        .expect("plant the marker");
    let err = marker
        .execute(AssertSqlSafe(format!(
            "INSERT INTO orders VALUES (4, 'eu', 'new') {COMMENT_USER_42}"
        )))
        .await
        .expect_err("an INSERT must fail while a foreign marker exists");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    marker.execute("ROLLBACK").await.expect("rollback");
    fx.assert_changes_since(step, &[]).await;

    // Dropping the session's temporary objects in the middle of a moving UPDATE, and planting
    // look-alikes, makes that statement fail instead of recording or losing anything.
    fx.exec_ddl(&[
        "CREATE FUNCTION public.swap_state() RETURNS boolean LANGUAGE plpgsql AS $$ \
         BEGIN \
           DISCARD TEMP; \
           CREATE TEMP TABLE auditstream_move (tx xid8, rel oid, depth int, kind \"char\", \
             seq bigint, op \"char\", st \"char\", wd bigint, wi bigint, ts timestamptz, \
             h uuid, pk jsonb, image jsonb); \
           CREATE TEMP SEQUENCE auditstream_move_seq; \
           CREATE TEMP TABLE auditstream_move_tx (); \
           GRANT ALL ON auditstream_move, auditstream_move_seq, auditstream_move_tx TO PUBLIC; \
           RETURN true; \
         END $$",
        "GRANT EXECUTE ON FUNCTION public.swap_state() TO PUBLIC",
    ])
    .await;
    let mut fresh = PgConnection::connect(&fx.app_url).await.expect("connect");
    fresh
        .execute(AssertSqlSafe(format!(
            "UPDATE orders SET region = 'us' WHERE id = 2 {COMMENT_USER_42}"
        )))
        .await
        .expect("a first move creates the state");
    let step = fx.max_change_id().await;
    let err = fresh
        .execute(AssertSqlSafe(format!(
            "UPDATE orders SET region = 'eu' WHERE id IN (1, 2) AND public.swap_state() {COMMENT_USER_42}"
        )))
        .await
        .expect_err("a moving UPDATE whose state was swapped must fail");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");

    // DISCARD TEMP between two moving statements of one transaction removes the state the
    // first one created; the second fails instead of starting over.
    let mut discard = PgConnection::connect(&fx.app_url).await.expect("connect");
    discard.execute("BEGIN").await.expect("begin");
    discard
        .execute(AssertSqlSafe(format!(
            "UPDATE orders SET region = 'us' WHERE id = 1 {COMMENT_USER_42}"
        )))
        .await
        .expect("first move");
    discard.execute("DISCARD TEMP").await.expect("discard temp");
    let err = discard
        .execute(AssertSqlSafe(format!(
            "UPDATE orders SET region = 'eu' WHERE id = 2 {COMMENT_USER_42}"
        )))
        .await
        .expect_err("a move after DISCARD TEMP in the same transaction must fail");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    discard.execute("ROLLBACK").await.expect("rollback");
    fx.assert_changes_since(step, &[]).await;
    let regions: Vec<String> =
        sqlx::query_scalar("SELECT region FROM public.orders WHERE id IN (1, 2) ORDER BY id")
            .fetch_all(fx.db.pool())
            .await
            .expect("read rows");
    assert_eq!(regions, ["eu", "us"]);
}

/// Times `sql` in its own transaction on `conn` after running `before` in the same transaction.
async fn timed_in_transaction(
    conn: &mut PgConnection,
    before: &str,
    sql: &str,
) -> std::time::Duration {
    conn.execute("BEGIN").await.expect("begin");
    if !before.is_empty() {
        conn.execute(AssertSqlSafe(before.to_owned()))
            .await
            .unwrap_or_else(|e| panic!("{before}: {e}"));
    }
    let started = std::time::Instant::now();
    conn.execute(AssertSqlSafe(sql.to_owned()))
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let elapsed = started.elapsed();
    conn.execute("COMMIT").await.expect("commit");
    elapsed
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn long_transactions_stay_linear_and_analyzed_state_is_harmless() {
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&ORDERS_LIST_SCHEMA, vec![spec], &[]).await;
    fx.exec_ddl(&[
        "INSERT INTO public.orders SELECT g, 'eu', 'new' FROM pg_catalog.generate_series(1, 20000) g",
        "CREATE FUNCTION public.churn(n int, every int) RETURNS void LANGUAGE plpgsql AS $$ \
         BEGIN \
           FOR i IN 1..n LOOP \
             INSERT INTO public.orders VALUES (100000 + i, 'eu', 'tx'); \
             UPDATE public.orders SET status = 'u' || i WHERE id = 100000 + i AND region = 'eu'; \
             IF every > 0 AND i % every = 0 THEN \
               UPDATE public.orders SET region = 'us' WHERE id = 100000 + i AND region = 'eu'; \
             END IF; \
             DELETE FROM public.orders WHERE id = 100000 + i; \
           END LOOP; \
         END $$",
        "GRANT EXECUTE ON FUNCTION public.churn(int, int) TO PUBLIC",
    ])
    .await;
    let (base, _) = fx.db.admin_url().rsplit_once('/').expect("admin url");
    let mut admin = PgConnection::connect(&format!("{base}/{}", fx.db.database_name()))
        .await
        .expect("connect admin");

    // A superuser analyzing the session's state changes nothing: the next transaction that moves
    // rows empties it and lookups keep using its indexes.
    admin
        .execute(AssertSqlSafe(format!(
            "UPDATE public.orders SET region = 'us' WHERE id = 1 {COMMENT_USER_42}"
        )))
        .await
        .expect("first move creates the state");
    admin
        .execute("ANALYZE pg_temp.auditstream_move")
        .await
        .expect("analyze the state table");
    admin
        .execute(AssertSqlSafe(format!(
            "UPDATE public.orders SET region = 'eu' WHERE id = 1 {COMMENT_USER_42}"
        )))
        .await
        .expect("next move resets the state");
    let analyzed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_catalog.pg_class \
          WHERE relnamespace = pg_catalog.pg_my_temp_schema() \
            AND relname = 'auditstream_move' AND reltuples >= 0",
    )
    .fetch_one(&mut admin)
    .await
    .expect("read statistics");
    assert_eq!(analyzed, 0, "the state table keeps no statistics");

    // 50,000 single-row statements (one in ten of the loops moves a row) before a 2,000-row
    // move in the same transaction cost about what the move costs alone.
    let move_2000 = |region: &str| {
        format!("UPDATE public.orders SET region = '{region}' WHERE id <= 2000 {COMMENT_USER_42}")
    };
    let alone = timed_in_transaction(&mut admin, "", &move_2000("us")).await;
    let step = fx.max_change_id().await;
    let after = timed_in_transaction(
        &mut admin,
        "SELECT public.churn(12500, 10)",
        &move_2000("eu"),
    )
    .await;
    let moved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auditstream.changes \
          WHERE id > $1 AND op = 'UPDATE' AND 'region' = ANY(changed)",
    )
    .bind(step)
    .fetch_one(fx.db.pool())
    .await
    .expect("count moves");
    assert_eq!(moved, 2_000 + 1_250);
    assert!(
        after < alone * 4 + std::time::Duration::from_secs(2),
        "a 2,000-row move took {alone:?} alone and {after:?} after 50,000 statements in its transaction"
    );

    // A 20,000-row move after 20,000 statements in the same transaction.
    let move_all = |region: &str| {
        format!("UPDATE public.orders SET region = '{region}' WHERE id <= 20000 {COMMENT_USER_42}")
    };
    let alone = timed_in_transaction(&mut admin, "", &move_all("us")).await;
    let step = fx.max_change_id().await;
    let after =
        timed_in_transaction(&mut admin, "SELECT public.churn(5000, 0)", &move_all("eu")).await;
    let moved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auditstream.changes \
          WHERE id > $1 AND op = 'UPDATE' AND 'region' = ANY(changed)",
    )
    .bind(step)
    .fetch_one(fx.db.pool())
    .await
    .expect("count moves");
    assert_eq!(moved, 20_000);
    assert!(
        after < alone * 3 + std::time::Duration::from_secs(5),
        "a 20,000-row move took {alone:?} alone and {after:?} after 20,000 statements in its transaction"
    );
    admin.close().await.expect("close admin");
    fx.assert_move_state_empty().await;
}

#[tokio::test]
async fn serializable_sessions_on_distinct_rows_do_not_conflict_through_the_state() {
    const SESSIONS: i32 = 8;
    const ROUNDS: i32 = 60;
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let fx = CaptureFixture::with_schema(&ORDERS_LIST_SCHEMA, vec![spec], &[]).await;
    fx.exec_ddl(&[
        "INSERT INTO public.orders SELECT g, 'eu', 'new' FROM pg_catalog.generate_series(1, 80000) g",
        "INSERT INTO public.orders SELECT g, 'us', 'new' FROM pg_catalog.generate_series(1, 80000) g",
    ])
    .await;
    let mut tasks = Vec::new();
    for session in 0..SESSIONS {
        let url = fx.app_url.clone();
        tasks.push(tokio::spawn(async move {
            let mut conn = PgConnection::connect(&url).await.expect("connect");
            let mut failures = 0_i32;
            for round in 0..ROUNDS {
                // Each session works on its own range of keys, far from the others' index pages.
                let id = 1 + session * 10_000 + round;
                let sql = if round % 2 == 0 {
                    format!(
                        "UPDATE orders SET status = 'r{round}' WHERE id = {id} AND region = 'eu'"
                    )
                } else {
                    format!("INSERT INTO orders VALUES ({}, 'eu', 'i')", 100_000 + id)
                };
                let batch =
                    format!("BEGIN ISOLATION LEVEL SERIALIZABLE; {sql} {COMMENT_USER_42}; COMMIT");
                if let Err(err) = conn.execute(AssertSqlSafe(batch)).await {
                    assert_eq!(sqlstate(&err).as_deref(), Some("40001"), "{err}");
                    failures += 1;
                    conn.execute("ROLLBACK").await.expect("rollback");
                }
            }
            failures
        }));
    }
    let mut failures = 0;
    for task in tasks {
        failures += task.await.expect("session task");
    }
    assert_eq!(
        failures, 0,
        "serializable transactions on distinct rows failed {failures} times"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn merge_and_data_modifying_ctes_record_moves_without_linking_unrelated_rows() {
    let schema_sql = [
        ORDERS_LIST_SCHEMA[0],
        ORDERS_LIST_SCHEMA[1],
        ORDERS_LIST_SCHEMA[2],
        "CREATE TABLE public.events (id int NOT NULL, region text NOT NULL, \
           PRIMARY KEY (id, region)) PARTITION BY LIST (region)",
        "CREATE TABLE public.events_eu PARTITION OF public.events FOR VALUES IN ('eu')",
        "CREATE TABLE public.events_us PARTITION OF public.events FOR VALUES IN ('us')",
        "CREATE FUNCTION public.merge_then_reinsert(i int) RETURNS void LANGUAGE plpgsql AS $$ \
         BEGIN \
           MERGE INTO public.orders AS t USING (VALUES (i, 'us')) AS s(id, r) ON t.id = s.id \
             WHEN MATCHED THEN UPDATE SET region = s.r; \
           DELETE FROM public.orders WHERE id = i; \
           INSERT INTO public.orders VALUES (i, 'us', 'r'); \
         END $$",
    ];
    let specs = vec![
        public_spec("orders", &["id", "region"], &[]).partitioned(),
        public_spec("events", &["id", "region"], &[]).partitioned(),
    ];
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        specs,
        &["GRANT EXECUTE ON FUNCTION public.merge_then_reinsert(int) TO {app_role}"],
    )
    .await;
    fx.run_dml(&[
        "U: INSERT INTO orders VALUES (50, 'eu', 'm'), (51, 'eu', 'm'), (52, 'us', 'm')",
        "U: INSERT INTO events VALUES (1, 'eu')",
    ])
    .await;

    // MERGE whose only action is UPDATE: one UPDATE per moved row.
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "K: MERGE INTO orders AS t USING (VALUES (50, 'us')) AS s(id, r) ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET region = s.r",
    ])
    .await;
    fx.assert_changes_since(step, &[
        r#"orders|UPDATE|{"id":50,"region":"us"}|{"id":50,"region":"eu","status":"m"}|{"id":50,"region":"us","status":"m"}|region|key_9"#,
    ])
    .await;

    // A MERGE whose only action is UPDATE, then a DELETE and an INSERT of the same row image in
    // the same client statement: every change is recorded.
    fx.run_dml(&["U: INSERT INTO orders VALUES (80, 'eu', 'r')"])
        .await;
    let step = fx.max_change_id().await;
    fx.run_dml(&["K: SELECT public.merge_then_reinsert(80)"])
        .await;
    fx.assert_changes_since(step, &[
        r#"orders|UPDATE|{"id":80,"region":"us"}|{"id":80,"region":"eu","status":"r"}|{"id":80,"region":"us","status":"r"}|region|key_9"#,
        r#"orders|DELETE|{"id":80,"region":"us"}|{"id":80,"region":"us","status":"r"}|-|-|key_9"#,
        r#"orders|INSERT|{"id":80,"region":"us"}|-|{"id":80,"region":"us","status":"r"}|-|key_9"#,
    ])
    .await;

    // MERGE with UPDATE and INSERT actions: one UPDATE for the moved row, one INSERT for the
    // inserted row.
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "A: MERGE INTO orders AS t USING (VALUES (50, 'eu'), (53, 'us')) AS s(id, r) ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET region = s.r \
         WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.r, 'mi')",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"orders|UPDATE|{"id":50,"region":"eu"}|{"id":50,"region":"us","status":"m"}|{"id":50,"region":"eu","status":"m"}|region|billing-agent"#,
        r#"orders|INSERT|{"id":53,"region":"us"}|-|{"id":53,"region":"us","status":"mi"}|-|billing-agent"#,
    ])
    .await;

    // MERGE with UPDATE and DELETE actions.
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "U: MERGE INTO orders AS t USING (VALUES (50, 'us', false), (51, 'eu', true)) AS s(id, r, d) \
         ON t.id = s.id \
         WHEN MATCHED AND s.d THEN DELETE \
         WHEN MATCHED THEN UPDATE SET region = s.r",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"orders|DELETE|{"id":51,"region":"eu"}|{"id":51,"region":"eu","status":"m"}|-|-|usr_42"#,
        r#"orders|DELETE|{"id":50,"region":"eu"}|{"id":50,"region":"eu","status":"m"}|-|-|usr_42"#,
        r#"orders|INSERT|{"id":50,"region":"us"}|-|{"id":50,"region":"us","status":"m"}|-|usr_42"#,
    ])
    .await;

    // MERGE with all three actions where a delete is directly followed by an insert: the two
    // unrelated rows are never linked into an UPDATE.
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "K: MERGE INTO orders AS t USING (VALUES (52, 'us', true), (54, 'eu', false)) AS s(id, r, d) \
         ON t.id = s.id \
         WHEN MATCHED AND s.d THEN DELETE \
         WHEN MATCHED THEN UPDATE SET region = s.r \
         WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.r, 'mi')",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"orders|DELETE|{"id":52,"region":"us"}|{"id":52,"region":"us","status":"m"}|-|-|key_9"#,
        r#"orders|INSERT|{"id":54,"region":"eu"}|-|{"id":54,"region":"eu","status":"mi"}|-|key_9"#,
    ])
    .await;

    // Data-modifying CTEs that delete or insert rows of the table they move rows in.
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "U: WITH d AS (DELETE FROM orders WHERE id = 53 RETURNING 1) \
            UPDATE orders SET region = 'eu' WHERE id = 50",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"orders|DELETE|{"id":53,"region":"us"}|{"id":53,"region":"us","status":"mi"}|-|-|usr_42"#,
        r#"orders|UPDATE|{"id":50,"region":"eu"}|{"id":50,"region":"us","status":"m"}|{"id":50,"region":"eu","status":"m"}|region|usr_42"#,
    ])
    .await;
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "K: WITH i AS (INSERT INTO orders VALUES (55, 'eu', 'c') RETURNING 1) \
            UPDATE orders SET region = 'us' WHERE id = 54",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"orders|INSERT|{"id":55,"region":"eu"}|-|{"id":55,"region":"eu","status":"c"}|-|key_9"#,
        r#"orders|UPDATE|{"id":54,"region":"us"}|{"id":54,"region":"eu","status":"mi"}|{"id":54,"region":"us","status":"mi"}|region|key_9"#,
    ])
    .await;

    // A move of another audited partitioned table in the same statement links nothing.
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "A: WITH d AS (DELETE FROM orders WHERE id = 55 RETURNING id), \
              i AS (INSERT INTO orders SELECT id + 100, 'us', 'c' FROM d RETURNING 1) \
         UPDATE events SET region = 'us' WHERE id = 1",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"orders|DELETE|{"id":55,"region":"eu"}|{"id":55,"region":"eu","status":"c"}|-|-|billing-agent"#,
        r#"orders|INSERT|{"id":155,"region":"us"}|-|{"id":155,"region":"us","status":"c"}|-|billing-agent"#,
        r#"events|UPDATE|{"id":1,"region":"us"}|{"id":1,"region":"eu"}|{"id":1,"region":"us"}|region|billing-agent"#,
    ])
    .await;

    // When the DELETE part produces rows both before and after the UPDATE part finished, each
    // deleted row is recorded once and the moved row as one UPDATE: the UPDATE's own OLD TABLE
    // does not report the deleted rows.
    fx.run_dml(&["U: INSERT INTO orders VALUES (70, 'eu', 'x'), (71, 'eu', 'y')"])
        .await;
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "K: WITH d AS (DELETE FROM orders WHERE id IN (70, 71) RETURNING id) \
         UPDATE orders AS o SET region = 'eu' FROM (SELECT id FROM d LIMIT 1) AS x WHERE o.id = 54",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"orders|DELETE|{"id":70,"region":"eu"}|{"id":70,"region":"eu","status":"x"}|-|-|key_9"#,
        r#"orders|DELETE|{"id":71,"region":"eu"}|{"id":71,"region":"eu","status":"y"}|-|-|key_9"#,
        r#"orders|UPDATE|{"id":54,"region":"eu"}|{"id":54,"region":"us","status":"mi"}|{"id":54,"region":"eu","status":"mi"}|region|key_9"#,
    ])
    .await;

    // An UPDATE in a CTE of a DELETE statement records its move as one UPDATE.
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "U: WITH u AS (UPDATE orders SET region = 'us' WHERE id = 54 RETURNING 1) \
            DELETE FROM orders WHERE id = 155",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"orders|DELETE|{"id":155,"region":"us"}|{"id":155,"region":"us","status":"c"}|-|-|usr_42"#,
        r#"orders|UPDATE|{"id":54,"region":"us"}|{"id":54,"region":"eu","status":"mi"}|{"id":54,"region":"us","status":"mi"}|region|usr_42"#,
    ])
    .await;
    fx.assert_move_state_empty().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn functions_called_by_a_statement_never_link_unrelated_rows() {
    let schema_sql = [
        ORDERS_LIST_SCHEMA[0],
        ORDERS_LIST_SCHEMA[1],
        ORDERS_LIST_SCHEMA[2],
        "CREATE FUNCTION public.side_effect() RETURNS boolean LANGUAGE plpgsql AS $$ \
         BEGIN \
           DELETE FROM public.orders WHERE id = 40; \
           INSERT INTO public.orders VALUES (41, 'us', 'side'); \
           RETURN true; \
         END $$",
        "CREATE FUNCTION public.side_move() RETURNS boolean LANGUAGE plpgsql AS $$ \
         BEGIN \
           UPDATE public.orders SET region = 'us', status = 'side' WHERE id = 42; \
           RETURN true; \
         END $$",
        "CREATE FUNCTION public.flip(i int) RETURNS boolean LANGUAGE plpgsql AS $$ \
         BEGIN \
           UPDATE public.orders SET region = CASE region WHEN 'eu' THEN 'us' ELSE 'eu' END \
            WHERE id = i; \
           RETURN true; \
         END $$",
    ];
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        vec![spec],
        &[
            "GRANT EXECUTE ON FUNCTION public.side_effect(), public.side_move(), public.flip(int) \
           TO {app_role}",
        ],
    )
    .await;
    fx.run_dml(&["U: INSERT INTO orders VALUES (1, 'eu', 'a'), (40, 'eu', 'v'), (42, 'eu', 'm')"])
        .await;

    // A moving UPDATE whose WHERE clause deletes and inserts other rows of the same table.
    let step = fx.max_change_id().await;
    fx.run_dml(&["K: UPDATE orders SET region = 'us' WHERE id = 1 AND public.side_effect()"])
        .await;
    fx.assert_changes_since(step, &[
        r#"orders|DELETE|{"id":40,"region":"eu"}|{"id":40,"region":"eu","status":"v"}|-|-|key_9"#,
        r#"orders|INSERT|{"id":41,"region":"us"}|-|{"id":41,"region":"us","status":"side"}|-|key_9"#,
        r#"orders|UPDATE|{"id":1,"region":"us"}|{"id":1,"region":"eu","status":"a"}|{"id":1,"region":"us","status":"a"}|region|key_9"#,
    ])
    .await;

    // An upsert calling the same function: no UPDATE event links the deleted and inserted rows.
    fx.exec_ddl(&[
        "INSERT INTO public.orders VALUES (40, 'eu', 'v')",
        "DELETE FROM public.orders WHERE id = 41",
    ])
    .await;
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "A: INSERT INTO orders SELECT 8, 'eu', 'n' WHERE public.side_effect() \
         ON CONFLICT (id, region) DO UPDATE SET status = 'u'",
    ])
    .await;
    fx.assert_changes_since(step, &[
        r#"orders|DELETE|{"id":40,"region":"eu"}|{"id":40,"region":"eu","status":"v"}|-|-|billing-agent"#,
        r#"orders|INSERT|{"id":41,"region":"us"}|-|{"id":41,"region":"us","status":"side"}|-|billing-agent"#,
        r#"orders|INSERT|{"id":8,"region":"eu"}|-|{"id":8,"region":"eu","status":"n"}|-|billing-agent"#,
    ])
    .await;

    // A function moving another row while the outer UPDATE runs: both recorded once.
    let step = fx.max_change_id().await;
    fx.run_dml(&["U: UPDATE orders SET status = 'outer' WHERE id = 8 AND public.side_move()"])
        .await;
    fx.assert_changes_since(step, &[
        r#"orders|UPDATE|{"id":42,"region":"us"}|{"id":42,"region":"eu","status":"m"}|{"id":42,"region":"us","status":"side"}|region,status|usr_42"#,
        r#"orders|UPDATE|{"id":8,"region":"eu"}|{"id":8,"region":"eu","status":"n"}|{"id":8,"region":"eu","status":"outer"}|status|usr_42"#,
    ])
    .await;

    // A function moving a row while an INSERT or a DELETE runs: the move is one UPDATE.
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "K: INSERT INTO orders SELECT 9, 'eu', 'n' WHERE public.flip(42)",
        "A: DELETE FROM orders WHERE id = 9 AND public.flip(42)",
    ])
    .await;
    fx.assert_changes_since(step, &[
        r#"orders|UPDATE|{"id":42,"region":"eu"}|{"id":42,"region":"us","status":"side"}|{"id":42,"region":"eu","status":"side"}|region|key_9"#,
        r#"orders|INSERT|{"id":9,"region":"eu"}|-|{"id":9,"region":"eu","status":"n"}|-|key_9"#,
        r#"orders|UPDATE|{"id":42,"region":"us"}|{"id":42,"region":"eu","status":"side"}|{"id":42,"region":"us","status":"side"}|region|billing-agent"#,
        r#"orders|DELETE|{"id":9,"region":"eu"}|{"id":9,"region":"eu","status":"n"}|-|-|billing-agent"#,
    ])
    .await;
    fx.assert_move_state_empty().await;
}

/// Counts the relations in the temporary schema of the session behind `conn`.
async fn temporary_relations(conn: &mut PgConnection) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_catalog.pg_class \
          WHERE relnamespace = pg_catalog.pg_my_temp_schema()",
    )
    .fetch_one(conn)
    .await
    .expect("count temporary relations")
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn statements_that_move_no_rows_create_no_state_and_can_be_prepared() {
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&ORDERS_LIST_SCHEMA, vec![spec], &[]).await;
    fx.run_dml(&["U: INSERT INTO orders VALUES (1, 'eu', 'new'), (2, 'eu', 'new')"])
        .await;
    let prepared_allowed: i32 =
        sqlx::query_scalar("SELECT pg_catalog.current_setting('max_prepared_transactions')::int")
            .fetch_one(fx.db.pool())
            .await
            .expect("read max_prepared_transactions");

    // INSERT, in-place UPDATE, DELETE and MERGE without moves, before and after DISCARD ALL,
    // leave the session without temporary objects.
    let mut conn = PgConnection::connect(&fx.app_url).await.expect("connect");
    let step = fx.max_change_id().await;
    for round in 0..2 {
        for sql in [
            format!("INSERT INTO orders VALUES (10, 'eu', 'r{round}') {COMMENT_USER_42}"),
            format!("UPDATE orders SET status = 'u{round}' WHERE id = 10 {COMMENT_USER_42}"),
            format!("UPDATE orders SET region = 'eu' WHERE id = 10 {COMMENT_USER_42}"),
            format!(
                "MERGE INTO orders AS t USING (VALUES (10)) AS s(id) ON t.id = s.id \
                 WHEN MATCHED THEN UPDATE SET status = 'm{round}' {COMMENT_USER_42}"
            ),
            format!("DELETE FROM orders WHERE id = 10 {COMMENT_USER_42}"),
        ] {
            conn.execute(AssertSqlSafe(sql.clone()))
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        assert_eq!(temporary_relations(&mut conn).await, 0, "round {round}");
        conn.execute("DISCARD ALL").await.expect("discard all");
    }
    let written: i64 = sqlx::query_scalar("SELECT count(*) FROM auditstream.changes WHERE id > $1")
        .bind(step)
        .fetch_one(fx.db.pool())
        .await
        .expect("count changes");
    assert_eq!(written, 8, "an UPDATE that changes nothing is not recorded");

    if prepared_allowed == 0 {
        eprintln!("max_prepared_transactions = 0: skipping the two-phase commit part");
        return;
    }
    let gid = format!("auditstream_{}", Uuid::new_v4().simple());

    // A transaction that moves no rows can be prepared and committed.
    let step = fx.max_change_id().await;
    for sql in [
        "BEGIN".to_owned(),
        format!("INSERT INTO orders VALUES (11, 'eu', 'p') {COMMENT_USER_42}"),
        format!("UPDATE orders SET status = 'q' WHERE id = 11 {COMMENT_USER_42}"),
        format!("DELETE FROM orders WHERE id = 2 {COMMENT_USER_42}"),
        format!("PREPARE TRANSACTION '{gid}'"),
        format!("COMMIT PREPARED '{gid}'"),
    ] {
        conn.execute(AssertSqlSafe(sql.clone()))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    fx.assert_changes_since(step, &[
        r#"orders|INSERT|{"id":11,"region":"eu"}|-|{"id":11,"region":"eu","status":"p"}|-|usr_42"#,
        r#"orders|UPDATE|{"id":11,"region":"eu"}|{"id":11,"region":"eu","status":"p"}|{"id":11,"region":"eu","status":"q"}|status|usr_42"#,
        r#"orders|DELETE|{"id":2,"region":"eu"}|{"id":2,"region":"eu","status":"new"}|-|-|usr_42"#,
    ])
    .await;

    // A transaction that moves a row uses temporary objects, so PostgreSQL refuses to prepare
    // it; nothing of it is committed.
    let step = fx.max_change_id().await;
    conn.execute("BEGIN").await.expect("begin");
    conn.execute(AssertSqlSafe(format!(
        "UPDATE orders SET region = 'us' WHERE id = 1 {COMMENT_USER_42}"
    )))
    .await
    .expect("move");
    let err = conn
        .execute(AssertSqlSafe(format!("PREPARE TRANSACTION '{gid}'")))
        .await
        .expect_err("a transaction that moved rows cannot be prepared");
    assert_eq!(sqlstate(&err).as_deref(), Some("0A000"), "{err}");
    let _ = conn.execute("ROLLBACK").await;
    fx.assert_changes_since(step, &[]).await;

    // Once the session has state, later transactions that move no rows can still be prepared.
    conn.execute(AssertSqlSafe(format!(
        "UPDATE orders SET region = 'us' WHERE id = 1 {COMMENT_USER_42}"
    )))
    .await
    .expect("autocommit move");
    assert!(temporary_relations(&mut conn).await > 0);
    let step = fx.max_change_id().await;
    for sql in [
        "BEGIN".to_owned(),
        format!("INSERT INTO orders VALUES (12, 'eu', 'p') {COMMENT_USER_42}"),
        format!("UPDATE orders SET status = 'q' WHERE id = 1 {COMMENT_USER_42}"),
        format!("DELETE FROM orders WHERE id = 12 {COMMENT_USER_42}"),
        format!("PREPARE TRANSACTION '{gid}'"),
        format!("COMMIT PREPARED '{gid}'"),
    ] {
        conn.execute(AssertSqlSafe(sql.clone()))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let written: i64 = sqlx::query_scalar("SELECT count(*) FROM auditstream.changes WHERE id > $1")
        .bind(step)
        .fetch_one(fx.db.pool())
        .await
        .expect("count changes");
    assert_eq!(written, 3);
    fx.assert_move_state_empty().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn partition_named_updates_and_stray_flags_never_produce_events_later() {
    let schema_sql = [
        "CREATE TABLE public.ledger (\
            id int NOT NULL, \
            bucket int NOT NULL, \
            kind text NOT NULL, \
            amount int NOT NULL, \
            PRIMARY KEY (id, bucket, kind)\
         ) PARTITION BY RANGE (bucket)",
        "CREATE TABLE public.ledger_low PARTITION OF public.ledger \
         FOR VALUES FROM (0) TO (100) PARTITION BY LIST (kind)",
        "CREATE TABLE public.ledger_low_a PARTITION OF public.ledger_low FOR VALUES IN ('a')",
        "CREATE TABLE public.ledger_low_b PARTITION OF public.ledger_low FOR VALUES IN ('b')",
        "CREATE TABLE public.ledger_high PARTITION OF public.ledger FOR VALUES FROM (100) TO (200)",
    ];
    let spec = public_spec("ledger", &["id", "bucket", "kind"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(
        &schema_sql,
        vec![spec],
        &["GRANT SELECT, UPDATE ON public.ledger_low TO {app_role}"],
    )
    .await;
    fx.run_dml(&["U: INSERT INTO ledger VALUES (1, 10, 'a', 1), (2, 20, 'a', 2), (3, 30, 'a', 3)"])
        .await;

    // An UPDATE that names a sub-partitioned partition fires none of the parent's statement
    // triggers, so its moves are not recorded (`verify` warns about it); later statements of the
    // same transaction, moving or not, never record them either.
    let step = fx.max_change_id().await;
    for later in [
        "UPDATE ledger SET amount = 30 WHERE id = 3",
        "UPDATE ledger SET bucket = 120 WHERE id = 2",
        "INSERT INTO ledger VALUES (4, 40, 'a', 4)",
        "DELETE FROM ledger WHERE id = 4",
    ] {
        fx.exec_app("BEGIN").await;
        fx.exec_app(&format!(
            "UPDATE ledger_low SET kind = CASE kind WHEN 'a' THEN 'b' ELSE 'a' END WHERE id = 1 \
             {COMMENT_API_KEY_9}"
        ))
        .await;
        fx.exec_app(&format!("{later} {COMMENT_USER_42}")).await;
        fx.exec_app("COMMIT").await;
    }
    fx.assert_changes_since(step, &[
        r#"ledger|UPDATE|{"id":3,"bucket":30,"kind":"a"}|{"id":3,"bucket":30,"kind":"a","amount":3}|{"id":3,"bucket":30,"kind":"a","amount":30}|amount|usr_42"#,
        r#"ledger|UPDATE|{"id":2,"bucket":120,"kind":"a"}|{"id":2,"bucket":20,"kind":"a","amount":2}|{"id":2,"bucket":120,"kind":"a","amount":2}|bucket|usr_42"#,
        r#"ledger|INSERT|{"id":4,"bucket":40,"kind":"a"}|-|{"id":4,"bucket":40,"kind":"a","amount":4}|-|usr_42"#,
        r#"ledger|DELETE|{"id":4,"bucket":40,"kind":"a"}|{"id":4,"bucket":40,"kind":"a","amount":4}|-|-|usr_42"#,
    ])
    .await;

    // The row-movement flag set by the session itself, without and with a move earlier in the
    // transaction, never fails a statement and never links rows.
    let step = fx.max_change_id().await;
    fx.exec_app("SET auditstream.move = '0123456789'").await;
    fx.run_dml(&[
        "U: INSERT INTO ledger VALUES (5, 50, 'a', 5)",
        "U: WITH d AS (DELETE FROM ledger WHERE id = 5 RETURNING id) \
            INSERT INTO ledger SELECT id, 150, 'a', 5 FROM d",
    ])
    .await;
    fx.exec_app("BEGIN").await;
    fx.exec_app(&format!(
        "UPDATE ledger SET bucket = 60 WHERE id = 3 {COMMENT_USER_42}"
    ))
    .await;
    fx.exec_app("SELECT pg_catalog.set_config('auditstream.move', '0', true)")
        .await;
    fx.exec_app(&format!(
        "WITH d AS (DELETE FROM ledger WHERE id = 5 RETURNING id) \
         INSERT INTO ledger SELECT id, 50, 'a', 5 FROM d {COMMENT_USER_42}"
    ))
    .await;
    fx.exec_app("SELECT pg_catalog.set_config('auditstream.move', '0', true)")
        .await;
    fx.exec_app(&format!(
        "UPDATE ledger SET amount = 31 WHERE id = 3 {COMMENT_USER_42}"
    ))
    .await;
    fx.exec_app("COMMIT").await;
    fx.exec_app("RESET auditstream.move").await;
    fx.assert_change_set_since(step, &[
        r#"ledger|INSERT|{"id":5,"bucket":50,"kind":"a"}|-|{"id":5,"bucket":50,"kind":"a","amount":5}|-|usr_42"#,
        r#"ledger|DELETE|{"id":5,"bucket":50,"kind":"a"}|{"id":5,"bucket":50,"kind":"a","amount":5}|-|-|usr_42"#,
        r#"ledger|INSERT|{"id":5,"bucket":150,"kind":"a"}|-|{"id":5,"bucket":150,"kind":"a","amount":5}|-|usr_42"#,
        r#"ledger|UPDATE|{"id":3,"bucket":60,"kind":"a"}|{"id":3,"bucket":30,"kind":"a","amount":30}|{"id":3,"bucket":60,"kind":"a","amount":30}|bucket|usr_42"#,
        r#"ledger|DELETE|{"id":5,"bucket":150,"kind":"a"}|{"id":5,"bucket":150,"kind":"a","amount":5}|-|-|usr_42"#,
        r#"ledger|INSERT|{"id":5,"bucket":50,"kind":"a"}|-|{"id":5,"bucket":50,"kind":"a","amount":5}|-|usr_42"#,
        r#"ledger|UPDATE|{"id":3,"bucket":60,"kind":"a"}|{"id":3,"bucket":60,"kind":"a","amount":30}|{"id":3,"bucket":60,"kind":"a","amount":31}|amount|usr_42"#,
    ])
    .await;
    fx.assert_move_state_empty().await;
}

#[tokio::test]
async fn expression_partition_keys_gate_on_the_columns_they_reference() {
    let schema_sql = [
        "CREATE TABLE public.orders (\
            id int NOT NULL, \
            region text NOT NULL, \
            status text NOT NULL, \
            payload json\
         ) PARTITION BY LIST (pg_catalog.lower(region))",
        "CREATE TABLE public.orders_eu PARTITION OF public.orders FOR VALUES IN ('eu')",
        "CREATE TABLE public.orders_us PARTITION OF public.orders FOR VALUES IN ('us')",
    ];
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&schema_sql, vec![spec.clone()], &[]).await;
    let trigger: String = sqlx::query_scalar(
        "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger \
          WHERE tgname = 'zz_auditstream_move_begin' AND tgrelid = 'public.orders'::regclass",
    )
    .fetch_one(fx.db.pool())
    .await
    .expect("read trigger");
    assert!(
        trigger.contains("WHEN ((NOT record_image_eq(ROW(old.region), ROW(new.region))))"),
        "{trigger}"
    );
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "U: INSERT INTO orders VALUES (1, 'eu', 'new', '{\"a\": 1}')",
        "K: UPDATE orders SET status = 'paid' WHERE id = 1",
        "K: UPDATE orders SET payload = '{\"a\": 2}' WHERE id = 1",
        "A: UPDATE orders SET region = 'US' WHERE id = 1",
        "U: DELETE FROM orders WHERE id = 1",
    ])
    .await;
    fx.assert_changes_since(step, &[
        r#"orders|INSERT|{"id":1,"region":"eu"}|-|{"id":1,"region":"eu","status":"new","payload":{"a":1}}|-|usr_42"#,
        r#"orders|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","status":"new","payload":{"a":1}}|{"id":1,"region":"eu","status":"paid","payload":{"a":1}}|status|key_9"#,
        r#"orders|UPDATE|{"id":1,"region":"eu"}|{"id":1,"region":"eu","status":"paid","payload":{"a":1}}|{"id":1,"region":"eu","status":"paid","payload":{"a":2}}|payload|key_9"#,
        r#"orders|UPDATE|{"id":1,"region":"US"}|{"id":1,"region":"eu","status":"paid","payload":{"a":2}}|{"id":1,"region":"US","status":"paid","payload":{"a":2}}|region|billing-agent"#,
        r#"orders|DELETE|{"id":1,"region":"US"}|{"id":1,"region":"US","status":"paid","payload":{"a":2}}|-|-|usr_42"#,
    ])
    .await;

    // An UPDATE that does not touch a column the key uses never reaches row-movement capture, so
    // it starts no row-movement state (and the transaction can still be prepared).
    fx.run_dml(&["U: INSERT INTO orders VALUES (2, 'eu', 'new', NULL)"])
        .await;
    fx.exec_app("BEGIN").await;
    fx.exec_app(&format!(
        "UPDATE orders SET status = 'paid', payload = '[]' WHERE id = 2 {COMMENT_USER_42}"
    ))
    .await;
    let marked: bool = sqlx::query_scalar(
        "SELECT pg_catalog.to_regclass('pg_temp.auditstream_move_tx') IS NOT NULL",
    )
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("look for the row-movement marker");
    fx.exec_app("COMMIT").await;
    assert!(
        !marked,
        "an UPDATE of other columns started row-movement state"
    );

    let installed = with_live_partition_keys(fx.db.pool(), vec![spec]).await;
    assert_eq!(
        installed[0].partition_key_columns.as_deref(),
        Some(&["region".to_owned()][..])
    );
    let report = fx.verify(&installed).await;
    assert!(!report.has_errors(), "{:?}", report.findings);
    fx.assert_move_state_empty().await;
}

/// Partition keys whose collation, operator class or expression tells apart values that the
/// column's `=` calls equal: every move is recorded, with the other columns the UPDATE changed.
#[tokio::test]
async fn partition_keys_finer_than_the_column_equality_record_every_move() {
    let schema_sql = [
        "CREATE EXTENSION IF NOT EXISTS citext SCHEMA public",
        "CREATE COLLATION public.ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)",
        // Case-insensitive column, case-sensitive key.
        "CREATE TABLE public.codes (id int NOT NULL, code text COLLATE public.ci NOT NULL, v text) \
         PARTITION BY LIST (code COLLATE \"C\")",
        "CREATE TABLE public.codes_lo PARTITION OF public.codes FOR VALUES IN ('a')",
        "CREATE TABLE public.codes_up PARTITION OF public.codes FOR VALUES IN ('A')",
        // Binary-image operator class on a composite column.
        "CREATE TYPE public.amount AS (n numeric)",
        "CREATE TABLE public.amounts (id int NOT NULL, k public.amount NOT NULL, v text) \
         PARTITION BY LIST (k record_image_ops)",
        "CREATE TABLE public.amounts_one PARTITION OF public.amounts FOR VALUES IN (ROW(1.0))",
        "CREATE TABLE public.amounts_other PARTITION OF public.amounts DEFAULT",
        // citext column keyed by its text.
        "CREATE TABLE public.mails (id int NOT NULL, email public.citext NOT NULL, v text) \
         PARTITION BY LIST ((email::text))",
        "CREATE TABLE public.mails_lo PARTITION OF public.mails FOR VALUES IN ('a@x')",
        "CREATE TABLE public.mails_other PARTITION OF public.mails DEFAULT",
        // A nullable key: NULL and a value differ, two NULLs do not.
        "CREATE TABLE public.tags (id int NOT NULL, tag text, v text) PARTITION BY LIST (tag)",
        "CREATE TABLE public.tags_null PARTITION OF public.tags FOR VALUES IN (NULL)",
        "CREATE TABLE public.tags_other PARTITION OF public.tags DEFAULT",
    ];
    let specs: Vec<TableTriggerSpec> = ["codes", "amounts", "mails", "tags"]
        .iter()
        .map(|t| public_spec(t, &[], &[]).partitioned())
        .collect();
    let mut fx = CaptureFixture::with_schema(&schema_sql, specs.clone(), &[]).await;
    fx.run_dml(&[
        "U: INSERT INTO codes VALUES (1, 'a', 'clean')",
        "U: INSERT INTO amounts VALUES (1, ROW(1.0), 'clean')",
        "U: INSERT INTO mails VALUES (1, 'a@x', 'clean')",
        "U: INSERT INTO tags VALUES (1, NULL, 'clean')",
    ])
    .await;
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "K: UPDATE codes SET code = 'A', v = 'changed' WHERE id = 1",
        "A: UPDATE codes SET code = 'a', v = 'back' WHERE id = 1",
        // The key changes only in its binary image (both images are the same JSON number), so
        // the event shows the other column.
        "K: UPDATE amounts SET k = ROW(1.00), v = 'changed' WHERE id = 1",
        "K: UPDATE mails SET email = 'A@X' WHERE id = 1",
        "K: UPDATE tags SET tag = 'x' WHERE id = 1",
        "U: UPDATE tags SET tag = NULL, v = 'back' WHERE id = 1",
    ])
    .await;
    fx.assert_changes_since(step, &[
        r#"codes|UPDATE|-|{"id":1,"code":"a","v":"clean"}|{"id":1,"code":"A","v":"changed"}|code,v|key_9"#,
        r#"codes|UPDATE|-|{"id":1,"code":"A","v":"changed"}|{"id":1,"code":"a","v":"back"}|code,v|billing-agent"#,
        r#"amounts|UPDATE|-|{"id":1,"k":{"n":1.0},"v":"clean"}|{"id":1,"k":{"n":1.00},"v":"changed"}|v|key_9"#,
        r#"mails|UPDATE|-|{"id":1,"email":"a@x","v":"clean"}|{"id":1,"email":"A@X","v":"clean"}|email|key_9"#,
        r#"tags|UPDATE|-|{"id":1,"tag":null,"v":"clean"}|{"id":1,"tag":"x","v":"clean"}|tag|key_9"#,
        r#"tags|UPDATE|-|{"id":1,"tag":"x","v":"clean"}|{"id":1,"tag":null,"v":"back"}|tag,v|usr_42"#,
    ])
    .await;
    // Two NULL keys have the same image: an UPDATE of another column starts no row-movement state.
    fx.exec_app("BEGIN").await;
    fx.exec_app(&format!(
        "UPDATE tags SET tag = NULL, v = 'same key' WHERE id = 1 {COMMENT_USER_42}"
    ))
    .await;
    let marked: bool = sqlx::query_scalar(
        "SELECT pg_catalog.to_regclass('pg_temp.auditstream_move_tx') IS NOT NULL",
    )
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("look for the row-movement marker");
    fx.exec_app("COMMIT").await;
    assert!(
        !marked,
        "an UPDATE keeping a NULL key started row-movement state"
    );
    let placed: Vec<String> = sqlx::query_scalar(
        "SELECT tableoid::regclass::text FROM public.codes \
         UNION ALL SELECT tableoid::regclass::text FROM public.amounts \
         UNION ALL SELECT tableoid::regclass::text FROM public.mails \
         UNION ALL SELECT tableoid::regclass::text FROM public.tags ORDER BY 1",
    )
    .fetch_all(fx.db.pool())
    .await
    .expect("read partitions");
    assert_eq!(
        placed,
        ["amounts_other", "codes_lo", "mails_other", "tags_null"]
    );

    let installed = with_live_partition_keys(fx.db.pool(), specs).await;
    let report = fx.verify(&installed).await;
    assert!(!report.has_errors(), "{:?}", report.findings);
    fx.assert_move_state_empty().await;
}

/// A partition key expression that references the whole row (a whole-row `Var`, which `pg_depend`
/// does not record) makes the row-movement trigger compare the whole row, so every move is
/// recorded: next to a column at the same level, alone, at a sub-level, and inside a function
/// argument next to a column.
#[tokio::test]
async fn whole_row_partition_key_expressions_compare_the_whole_row() {
    let schema_sql = [
        "CREATE FUNCTION public.region_of(anyelement) RETURNS text IMMUTABLE LANGUAGE sql \
         AS $$ SELECT pg_catalog.to_jsonb($1) ->> 'region' $$",
        "CREATE FUNCTION public.tier_of(anyelement) RETURNS text IMMUTABLE LANGUAGE sql \
         AS $$ SELECT pg_catalog.to_jsonb($1) ->> 'tier' $$",
        "CREATE FUNCTION public.mix(anyelement, text) RETURNS text IMMUTABLE LANGUAGE sql \
         AS $$ SELECT (pg_catalog.to_jsonb($1) ->> 'region') || '-' || $2 $$",
        "CREATE TABLE public.wr_col (id int NOT NULL, region text NOT NULL, balance int NOT NULL) \
         PARTITION BY RANGE ((public.region_of(wr_col)), id)",
        "CREATE TABLE public.wr_col_eu PARTITION OF public.wr_col FOR VALUES FROM ('eu', MINVALUE) TO ('eu', MAXVALUE)",
        "CREATE TABLE public.wr_col_us PARTITION OF public.wr_col FOR VALUES FROM ('us', MINVALUE) TO ('us', MAXVALUE)",
        "CREATE TABLE public.wr_alone (id int NOT NULL, region text NOT NULL, balance int NOT NULL) \
         PARTITION BY LIST ((public.region_of(wr_alone)))",
        "CREATE TABLE public.wr_alone_eu PARTITION OF public.wr_alone FOR VALUES IN ('eu')",
        "CREATE TABLE public.wr_alone_us PARTITION OF public.wr_alone FOR VALUES IN ('us')",
        "CREATE TABLE public.wr_sub (id int NOT NULL, region text NOT NULL, tier text NOT NULL) \
         PARTITION BY LIST (region)",
        "CREATE TABLE public.wr_sub_eu PARTITION OF public.wr_sub FOR VALUES IN ('eu') \
         PARTITION BY RANGE ((public.tier_of(wr_sub_eu)), id)",
        "CREATE TABLE public.wr_sub_eu_a PARTITION OF public.wr_sub_eu FOR VALUES FROM ('a', MINVALUE) TO ('a', MAXVALUE)",
        "CREATE TABLE public.wr_sub_eu_b PARTITION OF public.wr_sub_eu FOR VALUES FROM ('b', MINVALUE) TO ('b', MAXVALUE)",
        "CREATE TABLE public.wr_sub_us PARTITION OF public.wr_sub FOR VALUES IN ('us')",
        "CREATE TABLE public.wr_fn (id int NOT NULL, region text NOT NULL, code text NOT NULL) \
         PARTITION BY LIST ((public.mix(wr_fn, code)))",
        "CREATE TABLE public.wr_fn_eu PARTITION OF public.wr_fn FOR VALUES IN ('eu-x')",
        "CREATE TABLE public.wr_fn_us PARTITION OF public.wr_fn FOR VALUES IN ('us-x')",
    ];
    let specs: Vec<TableTriggerSpec> = ["wr_col", "wr_alone", "wr_sub", "wr_fn"]
        .iter()
        .map(|t| public_spec(t, &[], &[]).partitioned())
        .collect();
    let mut fx = CaptureFixture::with_schema(&schema_sql, specs.clone(), &[]).await;
    let gates: Vec<String> = sqlx::query_scalar(
        "SELECT substring(pg_catalog.pg_get_triggerdef(t.oid) FROM 'WHEN (.*) EXECUTE') \
           FROM pg_catalog.pg_trigger AS t \
          WHERE t.tgname = 'zz_auditstream_move_begin' AND t.tgparentid = 0 \
          ORDER BY t.tgrelid::regclass::text",
    )
    .fetch_all(fx.db.pool())
    .await
    .expect("read gates");
    assert_eq!(gates.len(), 4, "{gates:?}");
    assert!(
        gates
            .iter()
            .all(|g| g == "((NOT record_image_eq(old.*, new.*)))"),
        "{gates:?}"
    );
    fx.run_dml(&[
        "U: INSERT INTO wr_col VALUES (1, 'eu', 100)",
        "U: INSERT INTO wr_alone VALUES (1, 'eu', 100)",
        "U: INSERT INTO wr_sub VALUES (1, 'eu', 'a')",
        "U: INSERT INTO wr_fn VALUES (1, 'eu', 'x')",
    ])
    .await;
    let step = fx.max_change_id().await;
    fx.run_dml(&[
        "K: UPDATE wr_col SET region = 'us', balance = 0 WHERE id = 1",
        "K: UPDATE wr_alone SET region = 'us', balance = 0 WHERE id = 1",
        "K: UPDATE wr_sub SET tier = 'b' WHERE id = 1",
        "K: UPDATE wr_fn SET region = 'us' WHERE id = 1",
    ])
    .await;
    fx.assert_changes_since(step, &[
        r#"wr_col|UPDATE|-|{"id":1,"region":"eu","balance":100}|{"id":1,"region":"us","balance":0}|balance,region|key_9"#,
        r#"wr_alone|UPDATE|-|{"id":1,"region":"eu","balance":100}|{"id":1,"region":"us","balance":0}|balance,region|key_9"#,
        r#"wr_sub|UPDATE|-|{"id":1,"region":"eu","tier":"a"}|{"id":1,"region":"eu","tier":"b"}|tier|key_9"#,
        r#"wr_fn|UPDATE|-|{"id":1,"region":"eu","code":"x"}|{"id":1,"region":"us","code":"x"}|region|key_9"#,
    ])
    .await;
    let placed: Vec<String> = sqlx::query_scalar(
        "SELECT tableoid::regclass::text FROM public.wr_col \
         UNION ALL SELECT tableoid::regclass::text FROM public.wr_alone \
         UNION ALL SELECT tableoid::regclass::text FROM public.wr_sub \
         UNION ALL SELECT tableoid::regclass::text FROM public.wr_fn ORDER BY 1",
    )
    .fetch_all(fx.db.pool())
    .await
    .expect("read partitions");
    assert_eq!(
        placed,
        ["wr_alone_us", "wr_col_us", "wr_fn_us", "wr_sub_eu_b"]
    );

    let installed = with_live_partition_keys(fx.db.pool(), specs).await;
    assert!(
        installed.iter().all(|s| s.partition_key_columns.is_none()),
        "{installed:?}"
    );
    let report = fx.verify(&installed).await;
    assert!(!report.has_errors(), "{:?}", report.findings);
    fx.assert_move_state_empty().await;
}

/// An announcement made by the `BEFORE UPDATE` row trigger only pairs rows of the statement that
/// made it: a later `DELETE` and an unrelated `INSERT`, even with the row-movement flag set by
/// the session itself and in the same top-level statement, are recorded as they are.
#[tokio::test]
async fn announcements_never_pair_rows_of_a_later_statement() {
    let schema_sql = [
        ORDERS_LIST_SCHEMA[0],
        ORDERS_LIST_SCHEMA[1],
        ORDERS_LIST_SCHEMA[2],
        "CREATE FUNCTION public.move_back_then_replace(i int) RETURNS bigint LANGUAGE plpgsql AS $$ \
         DECLARE n bigint; \
         BEGIN \
           UPDATE public.orders SET region = 'us' WHERE id = i; \
           UPDATE public.orders SET region = 'eu' WHERE id = i; \
           PERFORM pg_catalog.set_config('auditstream.move', '0', true); \
           WITH d AS (DELETE FROM public.orders WHERE id = i AND region = 'eu' RETURNING 1), \
                n AS (INSERT INTO public.orders VALUES (i, 'us', 'replaced') RETURNING 1), \
                u AS (UPDATE public.orders SET status = status WHERE id = -1 RETURNING 1) \
           SELECT (SELECT count(*) FROM (SELECT * FROM d LIMIT 1) a) \
                + (SELECT count(*) FROM (SELECT * FROM n LIMIT 1) b) \
                + (SELECT count(*) FROM u) INTO n; \
           RETURN n; \
         END $$",
    ];
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&schema_sql, vec![spec], &[]).await;
    fx.run_dml(&[
        "U: INSERT INTO orders VALUES (3, 'eu', 'new'), (4, 'eu', 'new'), (99, 'eu', 'pad')",
    ])
    .await;

    // Separate statements of one transaction.
    let step = fx.max_change_id().await;
    fx.exec_app("BEGIN").await;
    fx.run_dml(&[
        "U: UPDATE orders SET region = 'us' WHERE id = 3",
        "U: UPDATE orders SET region = 'eu' WHERE id = 3",
    ])
    .await;
    fx.exec_app("SELECT pg_catalog.set_config('auditstream.move', '0', true)")
        .await;
    fx.run_dml(&[
        "K: WITH d AS (DELETE FROM orders WHERE id = 3 AND region = 'eu' RETURNING 1), \
              n AS (INSERT INTO orders VALUES (3, 'us', 'replaced') RETURNING 1), \
              u AS (UPDATE orders SET status = status WHERE id = -1 RETURNING 1) \
         SELECT (SELECT count(*) FROM (SELECT * FROM d LIMIT 1) a) \
              + (SELECT count(*) FROM (SELECT * FROM n LIMIT 1) b) \
              + (SELECT count(*) FROM u)",
    ])
    .await;
    fx.exec_app("COMMIT").await;
    fx.assert_change_set_since(step, &[
        r#"orders|UPDATE|{"id":3,"region":"us"}|{"id":3,"region":"eu","status":"new"}|{"id":3,"region":"us","status":"new"}|region|usr_42"#,
        r#"orders|UPDATE|{"id":3,"region":"eu"}|{"id":3,"region":"us","status":"new"}|{"id":3,"region":"eu","status":"new"}|region|usr_42"#,
        r#"orders|DELETE|{"id":3,"region":"eu"}|{"id":3,"region":"eu","status":"new"}|-|-|key_9"#,
        r#"orders|INSERT|{"id":3,"region":"us"}|-|{"id":3,"region":"us","status":"replaced"}|-|key_9"#,
    ])
    .await;

    // The same statements inside one function call (one top-level statement).
    let step = fx.max_change_id().await;
    fx.run_dml(&["A: SELECT public.move_back_then_replace(4)"])
        .await;
    fx.assert_change_set_since(step, &[
        r#"orders|UPDATE|{"id":4,"region":"us"}|{"id":4,"region":"eu","status":"new"}|{"id":4,"region":"us","status":"new"}|region|billing-agent"#,
        r#"orders|UPDATE|{"id":4,"region":"eu"}|{"id":4,"region":"us","status":"new"}|{"id":4,"region":"eu","status":"new"}|region|billing-agent"#,
        r#"orders|DELETE|{"id":4,"region":"eu"}|{"id":4,"region":"eu","status":"new"}|-|-|billing-agent"#,
        r#"orders|INSERT|{"id":4,"region":"us"}|-|{"id":4,"region":"us","status":"replaced"}|-|billing-agent"#,
    ])
    .await;
    fx.assert_move_state_empty().await;
}

/// On a table without a primary key, a statement trigger that runs before the `UPDATE`'s own
/// row-movement trigger and records a row identical to a moved row never takes that row away from
/// the `UPDATE`: both rows are recorded.
#[tokio::test]
async fn identical_rows_of_tables_without_a_primary_key_are_all_recorded() {
    let schema_sql = [
        "CREATE TABLE public.logs (id int NOT NULL, region text NOT NULL, msg text NOT NULL) \
         PARTITION BY LIST (region)",
        "CREATE TABLE public.logs_eu PARTITION OF public.logs FOR VALUES IN ('eu')",
        "CREATE TABLE public.logs_us PARTITION OF public.logs FOR VALUES IN ('us')",
    ];
    let spec = public_spec("logs", &[], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&schema_sql, vec![spec], &[]).await;
    fx.run_dml(&["U: INSERT INTO logs VALUES (5, 'eu', 'clean')"])
        .await;
    let step = fx.max_change_id().await;
    // The UPDATE's statement trigger fires after the INSERT's, which inserted a copy of the
    // moved row's new version.
    fx.run_dml(&[
        "K: WITH u AS (UPDATE logs SET region = 'us', msg = 'changed' WHERE id = 5 RETURNING *) \
         INSERT INTO logs SELECT * FROM (SELECT * FROM u LIMIT 1) AS s",
    ])
    .await;
    fx.assert_change_set_since(step, &[
        r#"logs|UPDATE|-|{"id":5,"region":"eu","msg":"clean"}|{"id":5,"region":"us","msg":"changed"}|msg,region|key_9"#,
        r#"logs|INSERT|-|-|{"id":5,"region":"us","msg":"changed"}|-|key_9"#,
    ])
    .await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM public.logs_us WHERE id = 5")
        .fetch_one(fx.db.pool())
        .await
        .expect("count rows");
    assert_eq!(rows, 2);
    fx.assert_move_state_empty().await;
}

/// Ten thousand single-row `MERGE` statements that move rows, in one transaction: the
/// row-movement state each statement reads stays bounded, so the transaction stays linear.
#[tokio::test]
async fn long_transactions_of_moving_merges_stay_linear() {
    let schema_sql = [
        ORDERS_LIST_SCHEMA[0],
        ORDERS_LIST_SCHEMA[1],
        ORDERS_LIST_SCHEMA[2],
        // Average number of row-movement state tuples read per statement, per batch.
        "CREATE FUNCTION public.merge_moves(n int, batch int) RETURNS bigint[] LANGUAGE plpgsql AS $$ \
         DECLARE res bigint[] := '{}'; w0 bigint := 0; w bigint; \
         BEGIN \
           FOR i IN 1..n LOOP \
             MERGE INTO public.orders AS t USING (VALUES (i)) AS s(id) ON t.id = s.id \
               WHEN MATCHED THEN UPDATE SET region = CASE t.region WHEN 'eu' THEN 'us' ELSE 'eu' END \
               WHEN NOT MATCHED THEN INSERT VALUES (s.id, 'eu', 'new'); \
             IF i % batch = 0 THEN \
               SELECT COALESCE(pg_catalog.sum(pg_catalog.pg_stat_get_xact_tuples_returned(c.oid) \
                                            + pg_catalog.pg_stat_get_xact_tuples_fetched(c.oid)), 0) \
                 INTO w \
                 FROM pg_catalog.pg_class AS c \
                WHERE c.relnamespace = pg_catalog.pg_my_temp_schema() \
                  AND c.relname LIKE 'auditstream\\_move%'; \
               res := res || ((w - w0) / batch); \
               w0 := w; \
             END IF; \
           END LOOP; \
           RETURN res; \
         END $$",
    ];
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&schema_sql, vec![spec], &[]).await;
    fx.run_dml(&["U: INSERT INTO orders SELECT g, 'eu', 'new' FROM pg_catalog.generate_series(1, 10000) AS g"])
        .await;
    let step = fx.max_change_id().await;
    let mut tx = fx.app_conn.begin().await.expect("begin");
    let per_statement: Vec<i64> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT public.merge_moves(10000, 1000) {COMMENT_USER_42}"
    )))
    .fetch_one(&mut *tx)
    .await
    .expect("run moving MERGEs");
    tx.commit().await.expect("commit");
    assert_eq!(per_statement.len(), 10, "{per_statement:?}");
    assert!(
        per_statement.iter().all(|&n| n <= 100),
        "row-movement state tuples read per statement grow with the transaction: {per_statement:?}"
    );
    let moves: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auditstream.changes \
          WHERE id > $1 AND op = 'UPDATE' AND changed = ARRAY['region']",
    )
    .bind(step)
    .fetch_one(fx.db.pool())
    .await
    .expect("count moves");
    assert_eq!(moves, 10000);
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auditstream.changes WHERE id > $1 AND op <> 'UPDATE'",
    )
    .bind(step)
    .fetch_one(fx.db.pool())
    .await
    .expect("count other events");
    assert_eq!(others, 0);
    fx.assert_move_state_empty().await;
}

#[tokio::test]
async fn statement_errors_and_savepoints_leave_no_move_state_or_events() {
    let schema_sql = [
        "CREATE TABLE public.orders (\
            id int NOT NULL, \
            region text NOT NULL, \
            status text NOT NULL CHECK (status <> 'bad'), \
            PRIMARY KEY (id, region)\
         ) PARTITION BY LIST (region)",
        ORDERS_LIST_SCHEMA[1],
        ORDERS_LIST_SCHEMA[2],
    ];
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&schema_sql, vec![spec], &[]).await;
    fx.run_dml(&["U: INSERT INTO orders VALUES (1, 'eu', 'a'), (2, 'eu', 'b')"])
        .await;
    let start = fx.max_change_id().await;

    // The second row fails its CHECK after the first one moved: nothing is recorded or left.
    fx.app_conn
        .execute(AssertSqlSafe(format!(
            "UPDATE orders SET region = 'us', status = CASE WHEN id = 2 THEN 'bad' ELSE status END \
             {COMMENT_USER_42}"
        )))
        .await
        .expect_err("CHECK violation");
    fx.assert_changes_since(start, &[]).await;
    fx.assert_move_state_empty().await;

    // Moves rolled back to a savepoint, inside an open transaction, leave nothing behind.
    let mut tx = fx.app_conn.begin().await.expect("begin");
    tx.execute("SAVEPOINT before_move")
        .await
        .expect("savepoint");
    tx.execute(AssertSqlSafe(format!(
        "UPDATE orders SET region = 'us' WHERE id = 1 {COMMENT_USER_42}"
    )))
    .await
    .expect("move");
    tx.execute("ROLLBACK TO SAVEPOINT before_move")
        .await
        .expect("rollback to savepoint");
    tx.execute(AssertSqlSafe(format!(
        "UPDATE orders SET region = 'us', status = 'kept' WHERE id = 2 {COMMENT_API_KEY_9}"
    )))
    .await
    .expect("move kept");
    tx.commit().await.expect("commit");
    fx.assert_changes_since(start, &[
        r#"orders|UPDATE|{"id":2,"region":"us"}|{"id":2,"region":"eu","status":"b"}|{"id":2,"region":"us","status":"kept"}|region,status|key_9"#,
    ])
    .await;
    fx.assert_move_state_empty().await;
}

#[tokio::test]
async fn row_movement_is_recorded_when_statistics_collection_is_off() {
    let schema_sql = [
        ORDERS_LIST_SCHEMA[0],
        ORDERS_LIST_SCHEMA[1],
        ORDERS_LIST_SCHEMA[2],
    ];
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&schema_sql, vec![spec], &[]).await;
    let start = fx.max_change_id().await;
    let mut admin = PgConnection::connect(fx.db.url()).await.expect("connect");
    admin
        .execute("SET track_counts = off")
        .await
        .expect("disable track_counts");
    for sql in [
        "INSERT INTO public.orders VALUES (1, 'eu', 'a'), (2, 'eu', 'b')",
        "UPDATE public.orders SET region = 'us' WHERE id = 1",
        "MERGE INTO public.orders AS t USING (VALUES (2, 'us'), (3, 'eu')) AS s(id, r) ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET region = s.r \
         WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.r, 'c')",
        "DELETE FROM public.orders WHERE id = 3",
    ] {
        admin
            .execute(AssertSqlSafe(format!("{sql} {COMMENT_USER_42}")))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    admin.close().await.expect("close");
    fx.assert_change_set_since(start, &[
        r#"orders|INSERT|{"id":1,"region":"eu"}|-|{"id":1,"region":"eu","status":"a"}|-|usr_42"#,
        r#"orders|INSERT|{"id":2,"region":"eu"}|-|{"id":2,"region":"eu","status":"b"}|-|usr_42"#,
        r#"orders|UPDATE|{"id":1,"region":"us"}|{"id":1,"region":"eu","status":"a"}|{"id":1,"region":"us","status":"a"}|region|usr_42"#,
        r#"orders|UPDATE|{"id":2,"region":"us"}|{"id":2,"region":"eu","status":"b"}|{"id":2,"region":"us","status":"b"}|region|usr_42"#,
        r#"orders|INSERT|{"id":3,"region":"eu"}|-|{"id":3,"region":"eu","status":"c"}|-|usr_42"#,
        r#"orders|DELETE|{"id":3,"region":"eu"}|{"id":3,"region":"eu","status":"c"}|-|-|usr_42"#,
    ])
    .await;
    fx.assert_move_state_empty().await;
}

#[tokio::test]
async fn concurrent_sessions_moving_rows_record_one_event_per_change() {
    const SESSIONS: i32 = 8;
    const ROUNDS: i32 = 40;
    let spec = public_spec("orders", &["id", "region"], &[]).partitioned();
    let mut fx = CaptureFixture::with_schema(&ORDERS_LIST_SCHEMA, vec![spec], &[]).await;
    let start = fx.max_change_id().await;

    let mut tasks = Vec::new();
    for session in 0..SESSIONS {
        let url = fx.app_url.clone();
        tasks.push(tokio::spawn(async move {
            let mut conn = PgConnection::connect(&url).await.expect("connect");
            let id = session + 1;
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO orders VALUES ({id}, 'eu', 's0') {COMMENT_USER_42}"
            )))
            .await
            .expect("insert");
            for round in 1..=ROUNDS {
                let sql = match round % 3 {
                    0 => format!(
                        "UPDATE orders SET status = 's{round}' WHERE id = {id} {COMMENT_USER_42}"
                    ),
                    1 => format!(
                        "UPDATE orders SET region = CASE region WHEN 'eu' THEN 'us' ELSE 'eu' END \
                         WHERE id = {id} {COMMENT_USER_42}"
                    ),
                    _ => format!(
                        "UPDATE orders SET region = CASE region WHEN 'eu' THEN 'us' ELSE 'eu' END, \
                         status = 's{round}' WHERE id = {id} {COMMENT_USER_42}"
                    ),
                };
                conn.execute(AssertSqlSafe(sql)).await.expect("update");
            }
            conn.close().await.expect("close");
        }));
    }
    for task in tasks {
        task.await.expect("join session");
    }

    // Every row has one INSERT plus one UPDATE per round, and each event's `before` is the
    // previous event's `after`, ending at the row's current state.
    let rows: Vec<(i32, Vec<String>)> = sqlx::query_as(
        "SELECT (after->>'id')::int AS id, \
                array_agg(op || ':' || coalesce(before::text, '-') || '>' || after::text ORDER BY c.id) \
           FROM auditstream.changes AS c \
          WHERE c.id > $1 \
          GROUP BY 1 ORDER BY 1",
    )
    .bind(start)
    .fetch_all(&mut fx.app_conn)
    .await
    .expect("read history");
    assert_eq!(rows.len(), usize::try_from(SESSIONS).expect("sessions"));
    for (id, events) in rows {
        assert_eq!(
            events.len(),
            usize::try_from(ROUNDS + 1).expect("rounds"),
            "row {id}"
        );
        let mut previous: Option<String> = None;
        for event in &events {
            let (op_before, after) = event.split_once('>').expect("event");
            let (op, before) = op_before.split_once(':').expect("op");
            match &previous {
                None => assert_eq!((op, before), ("INSERT", "-"), "row {id}"),
                Some(prev) => {
                    assert_eq!(op, "UPDATE", "row {id}");
                    assert_eq!(before, prev, "row {id} chain");
                }
            }
            previous = Some(after.to_owned());
        }
        let current: String =
            sqlx::query_scalar("SELECT to_jsonb(o)::text FROM orders o WHERE id = $1")
                .bind(id)
                .fetch_one(&mut fx.app_conn)
                .await
                .expect("current row");
        assert_eq!(previous.as_deref(), Some(current.as_str()), "row {id}");
    }
    fx.assert_move_state_empty().await;
}

#[tokio::test]
async fn upsert_records_inserted_as_insert_and_changed_conflict_as_update_never_both() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    // Single INSERT ... ON CONFLICT DO UPDATE mixing:
    // - id = 1: conflicting row with changed status and total -> UPDATE
    // - id = 2: conflicting row with identical status and total -> skipped (no-op)
    // - id = 4: brand-new row -> INSERT
    fx.exec_app(&format!(
        "INSERT INTO invoice (id, status, total, password_hash) \
         VALUES (1, 'upserted', 150, 's1'), (2, 'open', 50, 's2'), (4, 'fresh', 30, 's4') \
         ON CONFLICT (id) DO UPDATE \
           SET status = EXCLUDED.status, total = EXCLUDED.total \
         {COMMENT_USER_42}"
    ))
    .await;

    let rows = fx.kit_projection_since(start_id).await;
    assert_eq!(
        rows.len(),
        2,
        "expected 1 INSERT + 1 UPDATE (no-op conflict skipped), got: {rows:?}"
    );
    assert_statement_set(
        &rows,
        &[
            "invoice|INSERT|4|user|usr_42|comment|false",
            "invoice|UPDATE|1|{total,status}|user|usr_42|comment|false",
        ],
    );

    // Double check: no single record_id produced both INSERT and UPDATE in the same upsert.
    let duplicate_ids: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (\
           SELECT record_id FROM auditstream.changes \
            WHERE id > $1 AND table_name = 'invoice' \
            GROUP BY record_id \
           HAVING count(*) > 1\
         ) dup",
    )
    .bind(start_id)
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("check no duplicate record_id per upsert");
    assert_eq!(duplicate_ids, 0);
}

#[tokio::test]
async fn owner_role_owns_history_and_trigger_functions_after_install() {
    let fx = CaptureFixture::kit_default().await;
    let owners: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.relname::text, pg_catalog.pg_get_userbyid(c.relowner)::text \
           FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
          WHERE n.nspname = 'auditstream' AND c.relname = 'changes'",
    )
    .fetch_all(fx.db.pool())
    .await
    .expect("read changes owner");
    let owner_role = ddl::default_owner_role(fx.db.database_name());
    assert_eq!(owners, vec![("changes".to_owned(), owner_role)]);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn comment_transport_hardening_resolves_line_comments_embedded_tags_and_long_sqlcommenter() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    let real_actor = Actor::new(ActorType::User, "usr_real");
    let fake_encoded = encode(&Actor::new(ActorType::User, "usr_spoof")).expect("encode spoof");
    let ctx = Context {
        request_id: Some("req_153".to_owned()),
        source: Some("api".to_owned()),
        ..Context::default()
    };

    // 1. Queries tagged via `auditstream_core::tag_with_context()` with trailing `--` comments,
    //    embedded `,auditstream='...'` values, malformed comments, and long sqlcommenter blocks
    //    MUST all execute cleanly on PostgreSQL and resolve `usr_real` (`actor_source = 'comment'`).
    let real_encoded = encode_with_context(&real_actor, Some(&ctx)).expect("encode real + ctx");
    // Exact 4,096-char merged comment overhead: `/*auditstream='<E>',z_trace=''*/;`
    let merged_z_overhead =
        4 + "auditstream='".len() + real_encoded.len() + "',z_trace='".len() + 1 + 1;
    let exact_z_len = 4096 - merged_z_overhead;
    let long_z_exact = "z".repeat(exact_z_len);
    let long_z_over = "z".repeat(exact_z_len + 1);
    let long_z_utf8_exact = "日".repeat(exact_z_len);
    let long_z_utf8_over = "日".repeat(exact_z_len + 1);
    let evicted_z_pad = "z".repeat(4100);

    // Explicitly verify exact-boundary merge vs >4096 standalone append before executing in PG.
    let exact_ascii_sql =
        format!("UPDATE invoice SET total = 215 WHERE id = 1 /*z_trace='{long_z_exact}'*/;");
    let exact_ascii_tagged =
        tag_with_context(&exact_ascii_sql, &real_actor, Some(&ctx)).expect("merge exact ascii");
    assert!(
        exact_ascii_tagged.contains(&format!("/*auditstream='{real_encoded}',z_trace='")),
        "exact 4,096-char ASCII sqlcommenter must merge"
    );
    let exact_utf8_sql =
        format!("UPDATE invoice SET total = 217 WHERE id = 1 /*z_trace='{long_z_utf8_exact}'*/;");
    let exact_utf8_tagged =
        tag_with_context(&exact_utf8_sql, &real_actor, Some(&ctx)).expect("merge exact utf8");
    assert!(
        exact_utf8_tagged.contains(&format!("/*auditstream='{real_encoded}',z_trace='")),
        "exact 4,096-char multi-byte UTF-8 sqlcommenter must merge"
    );
    let over_ascii_sql =
        format!("UPDATE invoice SET total = 216 WHERE id = 1 /*z_trace='{long_z_over}'*/;");
    let over_ascii_tagged =
        tag_with_context(&over_ascii_sql, &real_actor, Some(&ctx)).expect("append over ascii");
    assert_eq!(
        over_ascii_tagged,
        format!("{over_ascii_sql} /*auditstream='{real_encoded}'*/")
    );

    let tagged_cases = [
        // Trailing `--` single-line comments (need `\n` before `/*auditstream='...'*/`).
        "UPDATE invoice SET total = 201 WHERE id = 1 -- user note".to_owned(),
        "UPDATE invoice SET total = 202 WHERE id = 1 --".to_owned(),
        format!(
            "UPDATE invoice SET total = 203 WHERE id = 1 -- /*auditstream='{fake_encoded}'*/"
        ),
        format!(
            "UPDATE invoice SET total = 204 WHERE id = 1 /*auditstream='{fake_encoded}'*/ -- trailing"
        ),
        "UPDATE invoice SET status = E'a'\n'b\\' ' || 'x', total = 205 WHERE id = 1 -- after quotecontinue"
            .to_owned(),
        "UPDATE invoice SET status = $tag$-- inside$tag$, total = 206 WHERE id = 1 -- after dollar quote"
            .to_owned(),
        // Non-trailing `--` inside quotes/comments (normal space before `/*auditstream='...'*/`).
        "UPDATE invoice SET status = 'foo -- bar', total = 207 WHERE id = 1".to_owned(),
        "UPDATE invoice SET status = 'ok', total = 208 WHERE id = 1 /* -- in block */".to_owned(),
        // Embedded `,auditstream='...'`, malformed/freeform comments, and invalid/duplicate tags.
        "UPDATE invoice SET total = 209 WHERE id = 1 /*route='foo,auditstream=',other='bar'*/"
            .to_owned(),
        "UPDATE invoice SET total = 210 WHERE id = 1 /*a_route='foo,auditstream='*/;".to_owned(),
        format!(
            "UPDATE invoice SET total = 211 WHERE id = 1 /* free text ,auditstream='{fake_encoded}' */"
        ),
        format!(
            "UPDATE invoice SET total = 212 WHERE id = 1 /*auditstream='{fake_encoded}',garbage*/"
        ),
        "UPDATE invoice SET total = 213 WHERE id = 1 /*auditstream='!!!notbase64'*/".to_owned(),
        format!(
            "UPDATE invoice SET total = 214 WHERE id = 1 /*auditstream='{fake_encoded}',auditstream='{fake_encoded}'*/"
        ),
        // Long existing sqlcommenter keys at exact 4,096 (merged) and 4,097 (standalone append).
        exact_ascii_sql,
        over_ascii_sql,
        exact_utf8_sql,
        format!("UPDATE invoice SET total = 218 WHERE id = 1 /*z_trace='{long_z_utf8_over}'*/;"),
        format!(
            "UPDATE invoice SET total = 219 WHERE id = 1 /*auditstream='{fake_encoded}',z_pad='{evicted_z_pad}'*/"
        ),
        // Star-adjacent block comments (`RETURNING */*...*/`) must append standalone, not merge/skip.
        "UPDATE invoice SET total = 220 WHERE id = 1 RETURNING */*traceparent='00-abc'*/;"
            .to_owned(),
        format!(
            "UPDATE invoice SET total = 221 WHERE id = 1 RETURNING */*auditstream='{fake_encoded}'*/;"
        ),
    ];

    for (idx, raw_sql) in tagged_cases.iter().enumerate() {
        let tagged = tag_with_context(raw_sql, &real_actor, Some(&ctx))
            .unwrap_or_else(|e| panic!("case {idx} tag failed: {e}"));
        assert_eq!(
            decode(&tagged).into_actor().expect("decode tagged"),
            Some(real_actor.clone()),
            "case {idx} Rust decode mismatch for {tagged}"
        );
        fx.exec_app(&tagged).await;
    }

    let parse_opt_json = |raw: Option<String>| -> Option<Value> {
        raw.as_deref()
            .map(|s| serde_json::from_str::<Value>(s).expect("valid jsonb text"))
    };

    let captured: Vec<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT actor::text, context::text, actor_source \
           FROM auditstream.changes \
          WHERE id > $1 AND table_name = 'invoice' \
          ORDER BY id ASC",
    )
    .bind(start_id)
    .fetch_all(&mut fx.app_conn)
    .await
    .expect("read hardened comment rows");

    assert_eq!(captured.len(), tagged_cases.len());
    for (idx, (actor, context, source)) in captured.into_iter().enumerate() {
        assert_eq!(
            parse_opt_json(actor),
            Some(json!({"type": "user", "id": "usr_real"})),
            "case {idx} actor"
        );
        assert_eq!(
            parse_opt_json(context),
            Some(json!({"requestId": "req_153", "source": "api"})),
            "case {idx} context"
        );
        assert_eq!(source.as_deref(), Some("comment"), "case {idx} source");
    }

    // 2. Untagged queries with embedded `,auditstream='...'` or free-form comments fall through
    //    to JWT cleanly in PostgreSQL `resolve_actor()`, while duplicate `auditstream` keys yield
    //    `actor_source = 'invalid'` without falling through.
    let jwt_start = fx.max_change_id().await;
    let mut tx = fx.app_conn.begin().await.expect("begin jwt tx");
    sqlx::query(
        "SELECT pg_catalog.set_config('request.jwt.claims', '{\"sub\":\"jwt_user_153\"}', true)",
    )
    .execute(&mut *tx)
    .await
    .expect("set jwt claims");

    tx.execute(
        "UPDATE invoice SET total = 301 WHERE id = 1 /*route='foo,auditstream=',other='bar'*/",
    )
    .await
    .expect("embedded auditstream falls through to jwt");
    tx.execute(AssertSqlSafe(format!(
        "UPDATE invoice SET total = 302 WHERE id = 1 /* free text ,auditstream='{fake_encoded}' */"
    )))
    .await
    .expect("freeform comment falls through to jwt");
    tx.execute(AssertSqlSafe(format!(
        "UPDATE invoice SET total = 303 WHERE id = 1 /*auditstream='{fake_encoded}',auditstream='{fake_encoded}'*/"
    )))
    .await
    .expect("duplicate auditstream yields invalid");
    tx.execute(AssertSqlSafe(format!(
        "UPDATE invoice SET total = 304 WHERE id = 1 RETURNING id AS /*auditstream='{fake_encoded}'*/ v;"
    )))
    .await
    .expect("mid-query comment before identifier v falls through to jwt");
    tx.execute(AssertSqlSafe(format!(
        "UPDATE invoice SET total = 305 WHERE id = 1 /* outer /* inner */*auditstream='{fake_encoded}'*/"
    )))
    .await
    .expect("nested block comment star-adjacent spoof falls through to jwt");
    // Exact 4,096-char boundary nested-comment spoof (`/` of inner `*/` is char 4,096 from end
    // -> `open_pos = 1`, while `*` of inner `*/` is char 4,097 from end).
    let boundary_after_slash = format!("*auditstream='{fake_encoded}'*/");
    let boundary_spaces = " ".repeat(4096 - 1 - boundary_after_slash.len());
    tx.execute(AssertSqlSafe(format!(
        "UPDATE invoice SET total = 306 WHERE id = 1 /* /* */{boundary_after_slash}{boundary_spaces}"
    )))
    .await
    .expect("exact 4096-boundary nested spoof falls through to jwt");
    tx.commit().await.expect("commit jwt tx");

    let jwt_rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT actor::text, actor_source \
           FROM auditstream.changes \
          WHERE id > $1 AND table_name = 'invoice' \
          ORDER BY id ASC",
    )
    .bind(jwt_start)
    .fetch_all(&mut fx.app_conn)
    .await
    .expect("read jwt precedence rows");

    let parsed_jwt_rows: Vec<(Option<Value>, Option<String>)> = jwt_rows
        .into_iter()
        .map(|(a, src)| (parse_opt_json(a), src))
        .collect();
    assert_eq!(
        parsed_jwt_rows,
        vec![
            (
                Some(json!({"type": "user", "id": "jwt_user_153"})),
                Some("jwt".to_owned()),
            ),
            (
                Some(json!({"type": "user", "id": "jwt_user_153"})),
                Some("jwt".to_owned()),
            ),
            (None, Some("invalid".to_owned())),
            (
                Some(json!({"type": "user", "id": "jwt_user_153"})),
                Some("jwt".to_owned()),
            ),
            (
                Some(json!({"type": "user", "id": "jwt_user_153"})),
                Some("jwt".to_owned()),
            ),
            (
                Some(json!({"type": "user", "id": "jwt_user_153"})),
                Some("jwt".to_owned()),
            ),
        ]
    );

    // 3. Valid Drizzle-escaped tag, earlier `,auditstream=` value before a real `auditstream` key,
    //    and trailing ASCII SQL whitespace (form feed 0x0C on PG 15+, plus vertical tab 0x0B on
    //    PG 17+ where `scan.l` added `\v` to SQL whitespace) all resolve cleanly in PostgreSQL.
    let pg_version_num: i32 =
        sqlx::query_scalar("SELECT pg_catalog.current_setting('server_version_num')::int")
            .fetch_one(&mut fx.app_conn)
            .await
            .expect("read server_version_num");
    let mut extra_valid_queries = vec![
        format!(
            "UPDATE invoice SET total = 307 WHERE id = 1 /*route='O\\'Reilly',auditstream='{fake_encoded}'*/"
        ),
        format!(
            "UPDATE invoice SET total = 308 WHERE id = 1 /*a_route='foo,auditstream=',auditstream='{fake_encoded}'*/"
        ),
        format!(
            "UPDATE invoice SET total = 309 WHERE id = 1 /*auditstream='{fake_encoded}'*/ \t\r\n\x0c;"
        ),
    ];
    if pg_version_num >= 170_000 {
        extra_valid_queries.push(format!(
            "UPDATE invoice SET total = 310 WHERE id = 1 /*auditstream='{fake_encoded}'*/ \t\r\n\x0c\x0b;"
        ));
    }
    let extra_start = fx.max_change_id().await;
    for sql in &extra_valid_queries {
        assert_eq!(tag(sql, &real_actor).expect("keep valid tag"), *sql);
        fx.exec_app(sql).await;
    }
    let extra_rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT actor::text, actor_source \
           FROM auditstream.changes \
          WHERE id > $1 AND table_name = 'invoice' \
          ORDER BY id ASC",
    )
    .bind(extra_start)
    .fetch_all(&mut fx.app_conn)
    .await
    .expect("read extra valid rows");
    assert_eq!(extra_rows.len(), extra_valid_queries.len());
    for (idx, (actor_txt, src)) in extra_rows.into_iter().enumerate() {
        assert_eq!(
            parse_opt_json(actor_txt),
            Some(json!({"type": "user", "id": "usr_spoof"})),
            "extra case {idx} actor"
        );
        assert_eq!(src.as_deref(), Some("comment"), "extra case {idx} source");
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn merge_and_subtransaction_rollback_capture_only_committed_dml_with_actor() {
    let mut fx = CaptureFixture::kit_default().await;
    let start_id = fx.seed_invoices_for_update_tests().await;

    // 1. MERGE executing INSERT, real UPDATE, excluded-only no-op UPDATE, and DELETE in one
    //    statement with a trailing SQL comment actor.
    fx.exec_app(&format!(
        "MERGE INTO invoice AS t \
         USING (VALUES \
           (1, 'merged', 111::numeric, 's1', 'upd'), \
           (2, 'open',    50::numeric, 's2_rot', 'upd'), \
           (3, 'gone',    10::numeric, 's3', 'del'), \
           (4, 'fresh',   40::numeric, 's4', 'ins') \
         ) AS s(id, status, total, password_hash, act) \
         ON t.id = s.id \
         WHEN MATCHED AND s.act = 'del' THEN DELETE \
         WHEN MATCHED AND s.act = 'upd' THEN UPDATE SET status = s.status, total = s.total, password_hash = s.password_hash \
         WHEN NOT MATCHED THEN INSERT (id, status, total, password_hash) VALUES (s.id, s.status, s.total, s.password_hash) \
         {COMMENT_USER_42}"
    ))
    .await;

    let merge_comment_rows = fx.kit_projection_since(start_id).await;
    assert_eq!(
        merge_comment_rows.len(),
        3,
        "MERGE must capture 1 INSERT + 1 real UPDATE + 1 DELETE and skip excluded-only UPDATE: {merge_comment_rows:?}"
    );
    assert_statement_set(
        &merge_comment_rows,
        &[
            "invoice|INSERT|4|user|usr_42|comment|false",
            "invoice|UPDATE|1|{total,status}|user|usr_42|comment|false",
            "invoice|DELETE|3|user|usr_42|comment",
        ],
    );

    // 2. MERGE with transaction-local set_config actor.
    let merge_sc_start = fx.max_change_id().await;
    let mut tx = fx.app_conn.begin().await.expect("begin merge sc tx");
    sqlx::query(
        "SELECT pg_catalog.set_config('auditstream.actor', '{\"type\":\"service\",\"id\":\"merge-worker\"}', true)",
    )
    .execute(&mut *tx)
    .await
    .expect("set_config merge-worker");
    tx.execute(
        "MERGE INTO invoice AS t \
         USING (VALUES (4, 'settled', 45::numeric), (5, 'new5', 55::numeric)) AS s(id, status, total) \
         ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET status = s.status, total = s.total \
         WHEN NOT MATCHED THEN INSERT (id, status, total, password_hash) VALUES (s.id, s.status, s.total, 's5')",
    )
    .await
    .expect("merge with set_config");
    tx.commit().await.expect("commit merge sc tx");

    assert_statement_set(
        &fx.kit_projection_since(merge_sc_start).await,
        &[
            "invoice|UPDATE|4|{total,status}|service|merge-worker|set_config|false",
            "invoice|INSERT|5|service|merge-worker|set_config|false",
        ],
    );

    // 3. PL/pgSQL BEGIN..EXCEPTION subtransaction rollback: DML inside the aborted inner block
    //    must leave zero rows in `auditstream.changes`, while outer and recovery DML capture
    //    cleanly with the exact outer actor (tested for both trailing comment and set_config).
    let subtx_comment_start = fx.max_change_id().await;
    fx.exec_app(&format!(
        "DO $$ \
         DECLARE dummy int; \
         BEGIN \
           INSERT INTO public.invoice VALUES (60, 'before_subtx', 1, 's60'); \
           BEGIN \
             INSERT INTO public.invoice VALUES (61, 'rolled_back', 2, 's61'); \
             UPDATE public.invoice SET status = 'rolled_back_upd' WHERE id = 60; \
             DELETE FROM public.invoice WHERE id = 5; \
             dummy := 1 / 0; \
           EXCEPTION WHEN division_by_zero THEN \
             UPDATE public.invoice SET status = 'recovered' WHERE id = 60; \
           END; \
         END $$ {COMMENT_AI_AGENT}"
    ))
    .await;

    assert_eq!(
        fx.kit_projection_since(subtx_comment_start).await,
        vec![
            "invoice|INSERT|60|ai_agent|billing-agent|usr_42|comment|false",
            "invoice|UPDATE|60|{status}|ai_agent|billing-agent|usr_42|comment|false",
        ]
    );

    // Verify rolled-back writes truly did not take effect on `invoice` either.
    let subtx_ids: Vec<i32> =
        sqlx::query_scalar("SELECT id FROM public.invoice WHERE id IN (5, 60, 61) ORDER BY id ASC")
            .fetch_all(&mut fx.app_conn)
            .await
            .expect("check surviving rows after subtx rollback");
    assert_eq!(subtx_ids, vec![5, 60]);

    // 4. Subtransaction rollback with `set_config` changed inside the aborted block: rolling back
    //    the subtransaction must restore the outer `auditstream.actor` GUC too.
    let subtx_sc_start = fx.max_change_id().await;
    let mut tx = fx.app_conn.begin().await.expect("begin subtx sc");
    sqlx::query(
        "SELECT pg_catalog.set_config('auditstream.actor', '{\"type\":\"user\",\"id\":\"outer_usr\"}', true)",
    )
    .execute(&mut *tx)
    .await
    .expect("set outer actor");
    tx.execute(
        "DO $$ \
         DECLARE dummy int; \
         BEGIN \
           BEGIN \
             PERFORM pg_catalog.set_config('auditstream.actor', '{bad_json', true); \
             UPDATE public.invoice SET status = 'aborted' WHERE id = 60; \
             dummy := 1 / 0; \
           EXCEPTION WHEN division_by_zero THEN \
             UPDATE public.invoice SET status = 'after_subtx_sc' WHERE id = 60; \
           END; \
         END $$",
    )
    .await
    .expect("run subtx sc block");
    tx.commit().await.expect("commit subtx sc");

    assert_eq!(
        fx.kit_projection_since(subtx_sc_start).await,
        vec!["invoice|UPDATE|60|{status}|user|outer_usr|set_config|false"]
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn ddl_drop_column_captures_insert_update_delete_for_normal_and_excluded_columns() {
    let schema = [
        "CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL, memo text, \
         total numeric NOT NULL, password_hash text, secret_token text)",
        "CREATE TABLE public.tag (id int PRIMARY KEY, label text NOT NULL, legacy_code text)",
    ];
    let inv_spec = public_spec("invoice", &["id"], &["password_hash", "secret_token"]);
    let tag_spec = public_spec("tag", &["id"], &[]);
    let mut fx =
        CaptureFixture::with_schema(&schema, vec![inv_spec.clone(), tag_spec.clone()], &[]).await;

    // Warm up cached trigger plans on `fx.app_conn` before DDL (4 changes per table).
    fx.run_dml(&[
        "U: INSERT INTO public.invoice VALUES (1,'open','note-1',100,'s1','t1'),(2,'open','note-2',50,'s2','t2')",
        "U: UPDATE public.invoice SET status = 'review' WHERE id = 1",
        "U: DELETE FROM public.invoice WHERE id = 2",
        "U: INSERT INTO public.tag VALUES (1,'alpha','L1'),(2,'beta','L2')",
        "U: UPDATE public.tag SET label = 'alpha-1' WHERE id = 1",
        "U: DELETE FROM public.tag WHERE id = 2",
    ])
    .await;
    let after_warmup = fx.max_change_id().await;
    assert_eq!(after_warmup, 8, "warmup must capture 8 rows");

    // 1. DROP normal columns on exclusion (`invoice.memo`) and fast-path (`tag.legacy_code`) tables.
    fx.exec_ddl(&[
        "ALTER TABLE public.invoice DROP COLUMN memo",
        "ALTER TABLE public.tag DROP COLUMN legacy_code",
    ])
    .await;
    fx.assert_verify_clean(&[inv_spec.clone(), tag_spec.clone()])
        .await;
    fx.run_dml(&[
        "U: INSERT INTO public.tag (id,label) VALUES (3,'gamma')",
        "K: UPDATE public.tag SET label = 'alpha-2' WHERE id = 1",
        "K: UPDATE public.tag SET label = 'alpha-2' WHERE id = 1",
        "A: DELETE FROM public.tag WHERE id = 3",
        "U: INSERT INTO public.invoice (id,status,total,password_hash,secret_token) VALUES (3,'fresh',25,'s3','t3')",
        "K: UPDATE public.invoice SET status = 'paid' WHERE id = 1",
        "K: UPDATE public.invoice SET password_hash = 's1-rot' WHERE id = 1",
        "A: DELETE FROM public.invoice WHERE id = 3",
    ])
    .await;
    fx.assert_changes_since(
        after_warmup,
        &[
            r#"tag|INSERT|{"id":3}|-|{"id":3,"label":"gamma"}|-|usr_42"#,
            r#"tag|UPDATE|{"id":1}|{"id":1,"label":"alpha-1"}|{"id":1,"label":"alpha-2"}|label|key_9"#,
            r#"tag|DELETE|{"id":3}|{"id":3,"label":"gamma"}|-|-|billing-agent"#,
            r#"invoice|INSERT|{"id":3}|-|{"id":3,"status":"fresh","total":25}|-|usr_42"#,
            r#"invoice|UPDATE|{"id":1}|{"id":1,"status":"review","total":100}|{"id":1,"status":"paid","total":100}|status|key_9"#,
            r#"invoice|DELETE|{"id":3}|{"id":3,"status":"fresh","total":25}|-|-|billing-agent"#,
        ],
    )
    .await;

    // 2. DROP one of two excluded columns (`ex_len > 1`): zero trigger error, `secret_token` stays excluded.
    let after_normal = fx.max_change_id().await;
    fx.exec_ddl(&["ALTER TABLE public.invoice DROP COLUMN password_hash"])
        .await;
    fx.run_dml(&[
        "U: INSERT INTO public.invoice (id,status,total,secret_token) VALUES (4,'open',75,'t4')",
        "K: UPDATE public.invoice SET total = 80 WHERE id = 1",
        "K: UPDATE public.invoice SET total = 80, secret_token = 't1-rot' WHERE id = 1",
        "A: DELETE FROM public.invoice WHERE id = 4",
    ])
    .await;
    fx.assert_changes_since(
        after_normal,
        &[
            r#"invoice|INSERT|{"id":4}|-|{"id":4,"status":"open","total":75}|-|usr_42"#,
            r#"invoice|UPDATE|{"id":1}|{"id":1,"status":"paid","total":100}|{"id":1,"status":"paid","total":80}|total|key_9"#,
            r#"invoice|DELETE|{"id":4}|{"id":4,"status":"open","total":75}|-|-|billing-agent"#,
        ],
    )
    .await;
    fx.assert_invalid_exclusion(
        &[inv_spec, tag_spec.clone()],
        "public.invoice",
        "password_hash",
    )
    .await;

    // 3. Heal to `ex_len = 1` (`secret_token`), then DROP the sole excluded column and heal to `[]`.
    let single_ex = public_spec("invoice", &["id"], &["secret_token"]);
    fx.reinstall_triggers(&[single_ex.clone(), tag_spec.clone()])
        .await;
    let after_single = fx.max_change_id().await;
    fx.exec_ddl(&["ALTER TABLE public.invoice DROP COLUMN secret_token"])
        .await;
    fx.run_dml(&[
        "U: INSERT INTO public.invoice (id,status,total) VALUES (5,'solo',90)",
        "K: UPDATE public.invoice SET total = 95 WHERE id = 1",
        "K: UPDATE public.invoice SET total = 95 WHERE id = 1",
        "A: DELETE FROM public.invoice WHERE id = 5",
    ])
    .await;
    fx.assert_changes_since(
        after_single,
        &[
            r#"invoice|INSERT|{"id":5}|-|{"id":5,"status":"solo","total":90}|-|usr_42"#,
            r#"invoice|UPDATE|{"id":1}|{"id":1,"status":"paid","total":80}|{"id":1,"status":"paid","total":95}|total|key_9"#,
            r#"invoice|DELETE|{"id":5}|{"id":5,"status":"solo","total":90}|-|-|billing-agent"#,
        ],
    )
    .await;
    fx.assert_invalid_exclusion(
        &[single_ex, tag_spec.clone()],
        "public.invoice",
        "secret_token",
    )
    .await;

    let healed = vec![public_spec("invoice", &["id"], &[]), tag_spec];
    fx.reinstall_triggers(&healed).await;
    fx.assert_verify_clean(&healed).await;
    let after_heal = fx.max_change_id().await;
    fx.run_dml(&["U: INSERT INTO public.invoice (id,status,total) VALUES (6,'fast',60)"])
        .await;
    fx.assert_changes_since(
        after_heal,
        &[r#"invoice|INSERT|{"id":6}|-|{"id":6,"status":"fast","total":60}|-|usr_42"#],
    )
    .await;

    // Pre-DDL history snapshots remain immutable.
    let memo: Option<String> = sqlx::query_scalar(
        "SELECT after->>'memo' FROM auditstream.changes \
          WHERE table_name = 'invoice' AND op = 'INSERT' AND record_id = '{\"id\": 1}'::jsonb",
    )
    .fetch_one(&mut fx.app_conn)
    .await
    .expect("read historical pre-DDL snapshot");
    assert_eq!(memo.as_deref(), Some("note-1"));
}

#[tokio::test]
async fn ddl_rename_normal_and_excluded_columns_pins_runtime_capture_and_drift_contract() {
    let schema = [
        "CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL, \
         total numeric NOT NULL, password_hash text, secret_token text)",
    ];
    let spec = public_spec("invoice", &["id"], &["password_hash", "secret_token"]);
    let mut fx = CaptureFixture::with_schema(&schema, vec![spec.clone()], &[]).await;

    fx.run_dml(&[
        "U: INSERT INTO public.invoice VALUES (1,'open',100,'s1','t1'),(2,'open',50,'s2','t2')",
        "U: UPDATE public.invoice SET status = 'review' WHERE id = 1",
        "U: DELETE FROM public.invoice WHERE id = 2",
    ])
    .await;
    let after_warmup = fx.max_change_id().await;
    assert_eq!(after_warmup, 4, "warmup must capture 4 rows");

    // (a) Non-PK, non-excluded rename (`status` -> `state`): reflected immediately, verify stays clean.
    fx.exec_ddl(&["ALTER TABLE public.invoice RENAME COLUMN status TO state"])
        .await;
    fx.assert_verify_clean(std::slice::from_ref(&spec)).await;
    fx.run_dml(&[
        "U: INSERT INTO public.invoice (id,state,total,password_hash,secret_token) VALUES (3,'fresh',30,'s3','t3')",
        "K: UPDATE public.invoice SET state = 'paid' WHERE id = 1",
        "K: UPDATE public.invoice SET state = 'paid', password_hash = 's1-rot' WHERE id = 1",
        "A: DELETE FROM public.invoice WHERE id = 3",
    ])
    .await;
    fx.assert_changes_since(
        after_warmup,
        &[
            r#"invoice|INSERT|{"id":3}|-|{"id":3,"state":"fresh","total":30}|-|usr_42"#,
            r#"invoice|UPDATE|{"id":1}|{"id":1,"state":"review","total":100}|{"id":1,"state":"paid","total":100}|state|key_9"#,
            r#"invoice|DELETE|{"id":3}|{"id":3,"state":"fresh","total":30}|-|-|billing-agent"#,
        ],
    )
    .await;

    // (b) Excluded-column rename (`password_hash` -> `secret_hash`) WITHOUT regenerating triggers.
    //     Pinned drift contract: writes never abort and `secret_token` stays excluded, but stale
    //     `TG_ARGV[1]` still names `password_hash`, so `secret_hash` IS captured in `before`/`after`
    //     and `changed` (including secret-only updates) until triggers regenerate.
    let after_normal = fx.max_change_id().await;
    fx.exec_ddl(&["ALTER TABLE public.invoice RENAME COLUMN password_hash TO secret_hash"])
        .await;
    fx.run_dml(&[
        "U: INSERT INTO public.invoice (id,state,total,secret_hash,secret_token) VALUES (4,'open',40,'top-secret-4','t4')",
        "K: UPDATE public.invoice SET secret_hash = 'rotated-4' WHERE id = 4",
        "K: UPDATE public.invoice SET secret_token = 't4-rot' WHERE id = 4",
        "A: DELETE FROM public.invoice WHERE id = 4",
    ])
    .await;
    fx.assert_changes_since(
        after_normal,
        &[
            r#"invoice|INSERT|{"id":4}|-|{"id":4,"state":"open","total":40,"secret_hash":"top-secret-4"}|-|usr_42"#,
            r#"invoice|UPDATE|{"id":4}|{"id":4,"state":"open","total":40,"secret_hash":"top-secret-4"}|{"id":4,"state":"open","total":40,"secret_hash":"rotated-4"}|secret_hash|key_9"#,
            r#"invoice|DELETE|{"id":4}|{"id":4,"state":"open","total":40,"secret_hash":"rotated-4"}|-|-|billing-agent"#,
        ],
    )
    .await;
    fx.assert_invalid_exclusion(&[spec], "public.invoice", "password_hash")
        .await;

    // Regenerating triggers with `secret_hash` restores redaction on INSERT, UPDATE, and DELETE.
    let updated = [public_spec(
        "invoice",
        &["id"],
        &["secret_hash", "secret_token"],
    )];
    fx.reinstall_triggers(&updated).await;
    fx.assert_verify_clean(&updated).await;
    let after_heal = fx.max_change_id().await;
    fx.run_dml(&[
        "U: INSERT INTO public.invoice (id,state,total,secret_hash,secret_token) VALUES (5,'open',55,'h5','t5')",
        "K: UPDATE public.invoice SET secret_hash = 'h5-rot' WHERE id = 5",
        "K: UPDATE public.invoice SET state = 'closed', secret_hash = 'h5-rot2' WHERE id = 5",
        "A: DELETE FROM public.invoice WHERE id = 5",
    ])
    .await;
    fx.assert_changes_since(
        after_heal,
        &[
            r#"invoice|INSERT|{"id":5}|-|{"id":5,"state":"open","total":55}|-|usr_42"#,
            r#"invoice|UPDATE|{"id":5}|{"id":5,"state":"open","total":55}|{"id":5,"state":"closed","total":55}|state|key_9"#,
            r#"invoice|DELETE|{"id":5}|{"id":5,"state":"closed","total":55}|-|-|billing-agent"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn ddl_rename_primary_key_column_pins_null_record_id_drift_and_remediation() {
    let schema = [
        "CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL)",
        "CREATE TABLE public.membership (tenant_id text NOT NULL, id int NOT NULL, role text NOT NULL, PRIMARY KEY (tenant_id, id))",
    ];
    let specs = vec![
        public_spec("invoice", &["id"], &[]),
        public_spec("membership", &["tenant_id", "id"], &[]),
    ];
    let mut fx = CaptureFixture::with_schema(&schema, specs, &[]).await;

    fx.run_dml(&[
        "U: INSERT INTO public.invoice VALUES (1,'open'),(2,'open')",
        "U: UPDATE public.invoice SET status = 'review' WHERE id = 1",
        "U: DELETE FROM public.invoice WHERE id = 2",
        "U: INSERT INTO public.membership VALUES ('acme',1,'member'),('acme',2,'guest')",
        "U: UPDATE public.membership SET role = 'admin' WHERE tenant_id = 'acme' AND id = 1",
        "U: DELETE FROM public.membership WHERE tenant_id = 'acme' AND id = 2",
    ])
    .await;
    let after_warmup = fx.max_change_id().await;
    assert_eq!(after_warmup, 8, "warmup must capture 8 rows");

    // (c) Primary-key column rename WITHOUT regenerating triggers.
    //     Pinned drift contract: writes never abort and `before`/`after`/`changed` use the renamed
    //     column, while stale `TG_ARGV[0]` produces non-NULL JSONB objects with JSON `null` for the
    //     renamed key (`{"id": null}` on single PK, `{"tenant_id": "acme", "id": null}` on composite PK).
    fx.exec_ddl(&[
        "ALTER TABLE public.invoice RENAME COLUMN id TO invoice_id",
        "ALTER TABLE public.membership RENAME COLUMN id TO item_id",
    ])
    .await;
    fx.run_dml(&[
        "U: INSERT INTO public.invoice (invoice_id,status) VALUES (10,'open')",
        "K: UPDATE public.invoice SET status = 'paid' WHERE invoice_id = 1",
        "K: UPDATE public.invoice SET status = 'paid' WHERE invoice_id = 1",
        "K: UPDATE public.invoice SET invoice_id = 101 WHERE invoice_id = 1",
        "A: DELETE FROM public.invoice WHERE invoice_id = 10",
        "U: INSERT INTO public.membership (tenant_id,item_id,role) VALUES ('acme',20,'viewer')",
        "K: UPDATE public.membership SET role = 'owner' WHERE tenant_id = 'acme' AND item_id = 1",
        "K: UPDATE public.membership SET role = 'owner' WHERE tenant_id = 'acme' AND item_id = 1",
        "K: UPDATE public.membership SET item_id = 101 WHERE tenant_id = 'acme' AND item_id = 1",
        "A: DELETE FROM public.membership WHERE tenant_id = 'acme' AND item_id = 20",
    ])
    .await;
    fx.assert_changes_since(
        after_warmup,
        &[
            r#"invoice|INSERT|{"id":null}|-|{"invoice_id":10,"status":"open"}|-|usr_42"#,
            r#"invoice|UPDATE|{"id":null}|{"invoice_id":1,"status":"review"}|{"invoice_id":1,"status":"paid"}|status|key_9"#,
            r#"invoice|UPDATE|{"id":null}|{"invoice_id":1,"status":"paid"}|{"invoice_id":101,"status":"paid"}|invoice_id|key_9"#,
            r#"invoice|DELETE|{"id":null}|{"invoice_id":10,"status":"open"}|-|-|billing-agent"#,
            r#"membership|INSERT|{"tenant_id":"acme","id":null}|-|{"tenant_id":"acme","item_id":20,"role":"viewer"}|-|usr_42"#,
            r#"membership|UPDATE|{"tenant_id":"acme","id":null}|{"tenant_id":"acme","item_id":1,"role":"admin"}|{"tenant_id":"acme","item_id":1,"role":"owner"}|role|key_9"#,
            r#"membership|UPDATE|{"tenant_id":"acme","id":null}|{"tenant_id":"acme","item_id":1,"role":"owner"}|{"tenant_id":"acme","item_id":101,"role":"owner"}|item_id|key_9"#,
            r#"membership|DELETE|{"tenant_id":"acme","id":null}|{"tenant_id":"acme","item_id":20,"role":"viewer"}|-|-|billing-agent"#,
        ],
    )
    .await;

    // Live introspection detects renamed PKs in key order; `verify::check` flags all 8 triggers Outdated.
    let updated_specs: Vec<TableTriggerSpec> = introspect::tables(fx.db.pool(), &["public"])
        .await
        .expect("introspect renamed PK tables")
        .into_iter()
        .map(|t| TableTriggerSpec::new(t.schema, t.name, t.primary_key, vec![]))
        .collect();
    assert_eq!(
        updated_specs,
        vec![
            public_spec("invoice", &["invoice_id"], &[]),
            public_spec("membership", &["tenant_id", "item_id"], &[]),
        ]
    );
    fx.assert_outdated_pk(
        &updated_specs,
        &[
            ("public.invoice", "invoice_id"),
            ("public.membership", "item_id"),
        ],
    )
    .await;

    fx.reinstall_triggers(&updated_specs).await;
    fx.assert_verify_clean(&updated_specs).await;
    let after_heal = fx.max_change_id().await;
    fx.run_dml(&[
        "U: INSERT INTO public.invoice (invoice_id,status) VALUES (11,'healed')",
        "K: UPDATE public.invoice SET status = 'done' WHERE invoice_id = 11",
        "A: DELETE FROM public.invoice WHERE invoice_id = 11",
        "U: INSERT INTO public.membership (tenant_id,item_id,role) VALUES ('acme',21,'healed')",
        "K: UPDATE public.membership SET role = 'done' WHERE tenant_id = 'acme' AND item_id = 21",
        "A: DELETE FROM public.membership WHERE tenant_id = 'acme' AND item_id = 21",
    ])
    .await;
    fx.assert_changes_since(
        after_heal,
        &[
            r#"invoice|INSERT|{"invoice_id":11}|-|{"invoice_id":11,"status":"healed"}|-|usr_42"#,
            r#"invoice|UPDATE|{"invoice_id":11}|{"invoice_id":11,"status":"healed"}|{"invoice_id":11,"status":"done"}|status|key_9"#,
            r#"invoice|DELETE|{"invoice_id":11}|{"invoice_id":11,"status":"done"}|-|-|billing-agent"#,
            r#"membership|INSERT|{"tenant_id":"acme","item_id":21}|-|{"tenant_id":"acme","item_id":21,"role":"healed"}|-|usr_42"#,
            r#"membership|UPDATE|{"tenant_id":"acme","item_id":21}|{"tenant_id":"acme","item_id":21,"role":"healed"}|{"tenant_id":"acme","item_id":21,"role":"done"}|role|key_9"#,
            r#"membership|DELETE|{"tenant_id":"acme","item_id":21}|{"tenant_id":"acme","item_id":21,"role":"done"}|-|-|billing-agent"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn ddl_alter_column_type_captures_dml_with_changed_array_and_json_precision() {
    let schema = [
        "CREATE TABLE public.metric (id int PRIMARY KEY, count int NOT NULL, label text NOT NULL, \
         amount numeric(10, 2) NOT NULL, code int NOT NULL, secret text)",
        "CREATE TABLE public.counter (id int PRIMARY KEY, total int NOT NULL, name text NOT NULL)",
    ];
    let specs = vec![
        public_spec("metric", &["id"], &["secret"]),
        public_spec("counter", &["id"], &[]),
    ];
    let mut fx = CaptureFixture::with_schema(&schema, specs.clone(), &[]).await;

    // Warm up exclusion (`metric`) and fast-path (`counter`) plans; 6 UPDATEs exercise `gplan` invalidation.
    fx.run_dml(&[
        "U: INSERT INTO public.metric VALUES (1,10,'initial',100.25,10,'sec-1'),(2,20,'temp',200.50,20,'sec-2')",
        "U: UPDATE public.metric SET count = 11 WHERE id = 1",
        "U: DELETE FROM public.metric WHERE id = 2",
        "U: INSERT INTO public.counter VALUES (1,1,'c1'),(2,2,'c2')",
        "U: DELETE FROM public.counter WHERE id = 2",
    ])
    .await;
    for n in 2..=7 {
        fx.exec_app(&format!(
            "UPDATE public.counter SET total = {n} WHERE id = 1 {COMMENT_USER_42}"
        ))
        .await;
    }
    let after_warmup = fx.max_change_id().await;
    assert_eq!(after_warmup, 13, "warmup must capture 13 rows");

    // Alter PK (`int -> bigint`), normal int (`int -> bigint`), text (`text -> varchar(64)`),
    // fixed decimal (`numeric(10,2) -> numeric(18,6)`), and type category (`int -> text`).
    fx.exec_ddl(&[
        "ALTER TABLE public.metric ALTER COLUMN id TYPE bigint, ALTER COLUMN count TYPE bigint, \
         ALTER COLUMN label TYPE varchar(64), ALTER COLUMN amount TYPE numeric(18, 6), \
         ALTER COLUMN code TYPE text USING code::text",
        "ALTER TABLE public.counter ALTER COLUMN id TYPE bigint, \
         ALTER COLUMN total TYPE bigint, ALTER COLUMN name TYPE varchar(64)",
    ])
    .await;
    fx.assert_verify_clean(&specs).await;

    // Values beyond `i32::MAX` and `2^53 - 1` (JS `Number.MAX_SAFE_INTEGER`) plus an 18-digit
    // decimal that IEEE-754 `f64` would round; isolated last-digit diffs (+1 / +1e-6, sub-ULP in
    // `f64`) verify `v_after = v_before` exact numeric comparison.
    let label_64 = "a".repeat(64);
    let ins_metric = format!(
        "U: INSERT INTO public.metric (id,count,label,amount,code,secret) \
         VALUES (9007199254740993,9007199254740992,'{label_64}',123456789012.345678,'42-new','sec-new')"
    );
    fx.run_dml(&[
        "U: INSERT INTO public.counter VALUES (9007199254740993,9007199254740992,'c-big')",
        "K: UPDATE public.counter SET total = 9007199254740993, name = 'c-upd' WHERE id = 9007199254740993",
        "K: UPDATE public.counter SET total = 9007199254740993, name = 'c-upd' WHERE id = 9007199254740993",
        "A: DELETE FROM public.counter WHERE id = 1",
        &ins_metric,
        "K: UPDATE public.metric SET count = 9007199254740993 WHERE id = 9007199254740993",
        "K: UPDATE public.metric SET amount = 123456789012.345679 WHERE id = 9007199254740993",
        "K: UPDATE public.metric SET id = 9007199254740994, label = 'narrowed-ok', code = '42-v2' WHERE id = 9007199254740993",
        "K: UPDATE public.metric SET count = 9223372036854775807, code = '10-text' WHERE id = 1",
        "K: UPDATE public.metric SET label = 'narrowed-ok', secret = 'sec-rot' WHERE id = 9007199254740994",
        "A: DELETE FROM public.metric WHERE id = 9007199254740994",
    ])
    .await;

    let m0 = format!(
        r#"{{"id":9007199254740993,"count":9007199254740992,"label":"{label_64}","amount":123456789012.345678,"code":"42-new"}}"#
    );
    let m1 = format!(
        r#"{{"id":9007199254740993,"count":9007199254740993,"label":"{label_64}","amount":123456789012.345678,"code":"42-new"}}"#
    );
    let m2 = format!(
        r#"{{"id":9007199254740993,"count":9007199254740993,"label":"{label_64}","amount":123456789012.345679,"code":"42-new"}}"#
    );
    let m3 = r#"{"id":9007199254740994,"count":9007199254740993,"label":"narrowed-ok","amount":123456789012.345679,"code":"42-v2"}"#;
    let e_ins = format!(r#"metric|INSERT|{{"id":9007199254740993}}|-|{m0}|-|usr_42"#);
    let e_u1 = format!(r#"metric|UPDATE|{{"id":9007199254740993}}|{m0}|{m1}|count|key_9"#);
    let e_u2 = format!(r#"metric|UPDATE|{{"id":9007199254740993}}|{m1}|{m2}|amount|key_9"#);
    let e_u3 = format!(r#"metric|UPDATE|{{"id":9007199254740994}}|{m2}|{m3}|code,id,label|key_9"#);
    let e_del = format!(r#"metric|DELETE|{{"id":9007199254740994}}|{m3}|-|-|billing-agent"#);
    fx.assert_changes_since(
        after_warmup,
        &[
            r#"counter|INSERT|{"id":9007199254740993}|-|{"id":9007199254740993,"total":9007199254740992,"name":"c-big"}|-|usr_42"#,
            r#"counter|UPDATE|{"id":9007199254740993}|{"id":9007199254740993,"total":9007199254740992,"name":"c-big"}|{"id":9007199254740993,"total":9007199254740993,"name":"c-upd"}|name,total|key_9"#,
            r#"counter|DELETE|{"id":1}|{"id":1,"total":7,"name":"c1"}|-|-|billing-agent"#,
            &e_ins,
            &e_u1,
            &e_u2,
            &e_u3,
            r#"metric|UPDATE|{"id":1}|{"id":1,"count":11,"label":"initial","amount":100.250000,"code":"10"}|{"id":1,"count":9223372036854775807,"label":"initial","amount":100.250000,"code":"10-text"}|code,count|key_9"#,
            &e_del,
        ],
    )
    .await;
}
