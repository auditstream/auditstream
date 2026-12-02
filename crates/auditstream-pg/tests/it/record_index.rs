//! The record lookup index of ADR-0008 (#206): a lookup by table and key uses it on every
//! supported PostgreSQL version, and the events that other tables, or a table of the same name in
//! another schema, recorded under the same key cost it nothing.

use auditstream_pg::ddl::{self, DEFAULT_SCHEMA, DdlOptions};
use auditstream_pg::reader::{HistoryQuery, RecordIdFilter, lookup};
use auditstream_testkit::TestDb;
use sqlx::AssertSqlSafe;

/// The WHERE clause `reader::lookup` builds for a table and its whole key (see
/// `reader::push_record_key_filter`).
const LOOKUP: &str = "SELECT id FROM auditstream.changes \
     WHERE true AND schema_name = $1 AND table_name = $2 AND record_id = $3::jsonb \
       AND pg_catalog.jsonb_hash_extended(record_id, pg_catalog.hashtext(table_name)) \
         = pg_catalog.jsonb_hash_extended($4::jsonb, pg_catalog.hashtext($5::text)) \
     ORDER BY changes.occurred_at DESC, changes.id DESC LIMIT 100";

async fn record(db: &TestDb, schema: &str, table: &str, events: i64) {
    db.execute(&format!(
        "INSERT INTO auditstream.changes (source, schema_name, table_name, op, record_id) \
         SELECT 'db', '{schema}', '{table}', 'UPDATE', '{{\"id\": 1}}'::jsonb \
           FROM pg_catalog.generate_series(1, {events})"
    ))
    .await
    .unwrap_or_else(|err| panic!("record {events} events of {schema}.{table}: {err}"));
}

#[tokio::test]
async fn a_lookup_uses_the_record_index_whatever_other_tables_recorded_under_the_same_key() {
    let db = TestDb::new().await.expect("create TestDb");
    db.execute_statements(&ddl::generate(&DdlOptions::new(DEFAULT_SCHEMA, vec![])))
        .await
        .expect("install the history table");
    record(&db, "public", "invoice", 3).await;
    record(&db, "public", "counter", 100_000).await;
    record(&db, "tenant_2", "invoice", 100_000).await;
    db.execute("ANALYZE auditstream.changes")
        .await
        .expect("analyze");

    let query = HistoryQuery {
        schema_name: Some("public".to_owned()),
        table: Some("invoice".to_owned()),
        record_id_filter: Some(RecordIdFilter::Exact(r#"{"id": 1}"#.to_owned())),
        limit: 100,
        ..HistoryQuery::default()
    };
    let events = lookup(db.pool(), DEFAULT_SCHEMA, &query)
        .await
        .expect("lookup");
    assert_eq!(events.len(), 3, "{events:?}");

    let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF, TIMING OFF) {LOOKUP}"
    )))
    .bind("public")
    .bind("invoice")
    .bind(r#"{"id": 1}"#)
    .bind(r#"{"id": 1}"#)
    .bind("invoice")
    .fetch_all(db.pool())
    .await
    .expect("explain the lookup");
    let plan = plan.join("\n");
    assert!(
        plan.contains("Index Cond: ((jsonb_hash_extended(record_id")
            && plan.contains("(schema_name = 'public'::text)"),
        "the lookup must search changes_record_idx by key and schema:\n{plan}"
    );
    assert!(
        !plan.contains("Rows Removed by Filter"),
        "the lookup must not read the 200,000 other events under the same key:\n{plan}"
    );
    let buffers: u64 = plan
        .lines()
        .find_map(|line| line.trim().strip_prefix("Buffers: shared "))
        .expect("buffers of the whole plan")
        .split_whitespace()
        .filter_map(|part| {
            part.split_once('=')
                .and_then(|(_, n)| n.parse::<u64>().ok())
        })
        .sum();
    assert!(buffers < 50, "{buffers} buffers:\n{plan}");
}
