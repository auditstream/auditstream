//! Every `auditstream-pg` function that queries a pool, in a database whose owner planted
//! look-alike operators, functions and catalogs in `public` and put `public` ahead of
//! `pg_catalog` for every session: none binds a planted object, and none changes the session's
//! `search_path`, which a transaction-mode connection pooler would hand to other clients.

use auditstream_core::{Cursor, EventSource};
use auditstream_pg::ddl::{DEFAULT_SCHEMA, DdlOptions};
use auditstream_pg::introspect::{self, IntrospectOptions};
use auditstream_pg::migrations;
use auditstream_pg::partitions;
use auditstream_pg::reader::{self, ExportFilter, HistoryQuery, PgEventSource, ResumeVerification};
use auditstream_pg::triggers::TableTriggerSpec;
use auditstream_pg::verify;
use auditstream_testkit::{TestDb, hijack};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const TABLES: &str = "CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL); \
    CREATE TABLE public.orders (id int NOT NULL, region text NOT NULL, total int, \
      PRIMARY KEY (id, region)) PARTITION BY LIST (region); \
    CREATE TABLE public.orders_eu PARTITION OF public.orders FOR VALUES IN ('eu'); \
    CREATE TABLE public.orders_us PARTITION OF public.orders FOR VALUES IN ('us');";

async fn session_search_path(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
        .fetch_one(pool)
        .await
        .expect("read the session's search_path")
}

/// After `phase`: no planted object ran, and the pool's only session still has the database's
/// `search_path`.
async fn check(db: &TestDb, pool: &PgPool, phase: &str) {
    assert_eq!(
        db.search_path_hijack_hits().await.expect("read hits"),
        Vec::<String>::new(),
        "{phase} ran planted objects"
    );
    assert_eq!(
        session_search_path(pool).await,
        hijack::HOSTILE_SEARCH_PATH,
        "{phase} changed the session's search_path"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn library_queries_bind_no_planted_object_and_leave_the_session_search_path() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let mut db = TestDb::new().await.expect("create TestDb");
    db.execute_batch(TABLES).await.expect("create tables");
    let tables = vec![
        TableTriggerSpec::new("public", "invoice", vec!["id".to_owned()], Vec::new()),
        TableTriggerSpec::new(
            "public",
            "orders",
            vec!["id".to_owned(), "region".to_owned()],
            Vec::new(),
        )
        .partitioned(),
    ];
    db.execute_statements(
        &migrations::install_statements(&DdlOptions::default(), &tables).expect("install SQL"),
    )
    .await
    .expect("install");
    db.execute_batch(
        "INSERT INTO public.invoice VALUES (1, 'open'); \
         INSERT INTO public.orders VALUES (1, 'eu', 10);",
    )
    .await
    .expect("seed history");
    db.plant_search_path_hijacks()
        .await
        .expect("plant search_path hijacks");
    db.set_database_search_path(hijack::HOSTILE_SEARCH_PATH)
        .await
        .expect("set hostile database search_path");

    // `connect` leaves the session's settings alone.
    let connected = auditstream_pg::connect(db.url()).await.expect("connect");
    assert_eq!(
        session_search_path(&connected).await,
        hijack::HOSTILE_SEARCH_PATH,
        "connect changed the session's search_path"
    );
    connected.close().await;

    // One session, so a setting left on it shows up in the next check.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(db.url())
        .await
        .expect("connect a one-session pool");
    check(&db, &pool, "nothing").await;

    let options = IntrospectOptions::default();
    let schemas = introspect::user_schemas(&pool, &options)
        .await
        .expect("user schemas");
    assert!(schemas.contains(&"public".to_owned()), "{schemas:?}");
    check(&db, &pool, "introspect::user_schemas").await;
    let found = introspect::tables_with_options(&pool, &["public"], &options)
        .await
        .expect("introspect tables");
    let names: Vec<&str> = found.iter().map(|t| t.name.as_str()).collect();
    assert!(
        names.contains(&"invoice") && names.contains(&"orders"),
        "{names:?}"
    );
    check(&db, &pool, "introspect::tables_with_options").await;

    partitions::ensure_ahead(&pool, DEFAULT_SCHEMA, 3)
        .await
        .expect("ensure partitions");
    check(&db, &pool, "partitions::ensure_ahead").await;
    partitions::coverage(&pool, DEFAULT_SCHEMA)
        .await
        .expect("partition coverage");
    check(&db, &pool, "partitions::coverage").await;
    partitions::history_stats(&pool, DEFAULT_SCHEMA)
        .await
        .expect("history stats");
    check(&db, &pool, "partitions::history_stats").await;

    let installed = verify::installed_captures(&pool, DEFAULT_SCHEMA)
        .await
        .expect("installed captures");
    assert_eq!(installed.len(), 2, "{installed:?}");
    check(&db, &pool, "verify::installed_captures").await;
    let report = verify::check(&pool, &tables).await.expect("verify");
    assert!(!report.has_errors(), "{:?}", report.findings);
    check(&db, &pool, "verify::check").await;

    reader::database_identity(&pool, DEFAULT_SCHEMA)
        .await
        .expect("database identity");
    check(&db, &pool, "reader::database_identity").await;
    reader::check_export_rls(&pool, DEFAULT_SCHEMA)
        .await
        .expect("check export RLS");
    reader::ensure_export_rls_safe(&pool, DEFAULT_SCHEMA)
        .await
        .expect("export RLS is safe");
    check(&db, &pool, "reader RLS checks").await;

    let mut source = PgEventSource::new(
        pool.clone(),
        DEFAULT_SCHEMA,
        Cursor::new(0, 0),
        ExportFilter::default(),
    );
    let mut exported = 0;
    while let Some(batch) = source.next_batch(1).await.expect("next export batch") {
        exported += batch.events.len();
    }
    assert_eq!(exported, 2, "exported events");
    let drained = source.current_position();
    check(&db, &pool, "PgEventSource::next_batch").await;
    reader::fetch_export_lag(&pool, DEFAULT_SCHEMA, drained)
        .await
        .expect("export lag");
    check(&db, &pool, "reader::fetch_export_lag").await;
    reader::verify_resume_state(
        &pool,
        DEFAULT_SCHEMA,
        ResumeVerification {
            cursor: Cursor::new(0, 0),
            anchor: None,
            saved_timeline_id: None,
            current_timeline_id: None,
        },
    )
    .await
    .expect("verify resume state");
    check(&db, &pool, "reader::verify_resume_state").await;
    let history = reader::lookup(&pool, DEFAULT_SCHEMA, &HistoryQuery::default())
        .await
        .expect("history lookup");
    assert_eq!(history.len(), 2, "history events");
    check(&db, &pool, "reader::lookup").await;
}
