use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use auditstream_pg::ddl::{DEFAULT_SCHEMA, DdlOptions, quote_ident, quote_literal};
use auditstream_pg::migrations::drizzle::STATEMENT_BREAKPOINT;
use auditstream_pg::migrations::{
    self, DrizzleLayout, MigrationFormat, MigrationOptions, PreviewOutcome, WriteOutcome,
};
use auditstream_pg::triggers::TableTriggerSpec;
use auditstream_pg::verify::{self, VerifyOptions};
use auditstream_testkit::{TestDb, alembic, hijack};
use sqlx::postgres::PgConnection;
use sqlx::{AssertSqlSafe, Connection, Executor};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};
use uuid::Uuid;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("auditstream_d4_{prefix}_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixed_time() -> OffsetDateTime {
    PrimitiveDateTime::new(
        Date::from_calendar_date(2026, Month::November, 24).expect("date"),
        Time::from_hms(12, 30, 0).expect("time"),
    )
    .assume_utc()
}

fn fixture_tables() -> Vec<TableTriggerSpec> {
    vec![
        TableTriggerSpec::new(
            "public",
            "invoice",
            vec!["id".to_owned()],
            vec!["password_hash".to_owned()],
        ),
        TableTriggerSpec::new("public", "line_item", vec!["id".to_owned()], Vec::new()),
    ]
}

fn app_role_url(db: &TestDb, role: &str, password: &str) -> String {
    let base = db.url();
    let (scheme, rest) = base.split_once("://").expect("valid postgres URL");
    let (_, host_and_db) = rest.split_once('@').expect("URL has credentials");
    format!("{scheme}://{role}:{password}@{host_and_db}")
}

async fn apply_drizzle_chunks(conn: &mut PgConnection, sql_text: &str) {
    let mut tx = conn.begin().await.expect("begin Drizzle migration");
    execute_drizzle_chunks(&mut tx, sql_text)
        .await
        .expect("apply Drizzle migration");
    tx.commit().await.expect("commit Drizzle migration");
}

async fn execute_drizzle_chunks(conn: &mut PgConnection, sql: &str) -> Result<(), sqlx::Error> {
    for chunk in sql.split(STATEMENT_BREAKPOINT) {
        conn.execute(AssertSqlSafe(chunk)).await?;
    }
    Ok(())
}

/// Applies an Alembic revision as `alembic upgrade head` does: Alembic opens one transaction
/// (transactional DDL on PostgreSQL) and `upgrade()` sends each statement on its own with
/// `exec_driver_sql`, without parameters.
async fn apply_alembic_revision(conn: &mut PgConnection, revision: &str) {
    let mut tx = conn.begin().await.expect("begin Alembic upgrade");
    for sql in alembic::statement_sql(revision) {
        tx.execute(AssertSqlSafe(sql))
            .await
            .expect("apply Alembic revision");
    }
    tx.commit().await.expect("commit Alembic upgrade");
}

/// The SQL a migration file holds: the file itself, or the statements of an Alembic revision.
fn migration_sql(format: MigrationFormat, text: String) -> String {
    match format {
        MigrationFormat::Alembic => alembic::statement_sql(&text).join("\n"),
        _ => text,
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn autocommit_migrations_fail_before_ddl_even_with_configured_lock_timeout() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    let dir = ScratchDir::new("autocommit_migrations");
    let drizzle_options = MigrationOptions::new(
        MigrationFormat::Drizzle,
        dir.path(),
        fixed_time(),
        DdlOptions::default(),
        vec![],
    );
    let PreviewOutcome::Sql {
        sql: drizzle_sql, ..
    } = migrations::preview(&drizzle_options).expect("preview drizzle")
    else {
        panic!("expected new drizzle migration");
    };
    let prisma_options = MigrationOptions::new(
        MigrationFormat::Prisma,
        dir.path(),
        fixed_time(),
        DdlOptions::default(),
        vec![],
    );
    let PreviewOutcome::Sql {
        sql: prisma_sql, ..
    } = migrations::preview(&prisma_options).expect("preview prisma")
    else {
        panic!("expected new prisma migration");
    };
    let alembic_options = MigrationOptions::new(
        MigrationFormat::Alembic,
        dir.path(),
        fixed_time(),
        DdlOptions::default(),
        vec![],
    );
    let PreviewOutcome::Sql {
        sql: alembic_revision,
        ..
    } = migrations::preview(&alembic_options).expect("preview alembic")
    else {
        panic!("expected new alembic revision");
    };

    // An autocommit runner loses the pinned search_path after the first statement; the second
    // statement ends the session before anything changes.
    let mut unpinned = PgConnection::connect(db.url()).await.expect("connect");
    let err = execute_drizzle_chunks(&mut unpinned, &drizzle_sql)
        .await
        .expect_err("stop autocommit Drizzle migration at the pin check");
    assert!(err.to_string().contains("terminating connection"), "{err}");
    drop(unpinned);

    // A session that pinned its own search_path passes the pin check; the transaction guard
    // still rejects autocommit runners before any DDL.
    let mut conn = PgConnection::connect(db.url()).await.expect("connect");
    conn.execute("SET search_path = pg_catalog, pg_temp")
        .await
        .expect("pin the session's search_path");
    conn.execute("SET lock_timeout = 0")
        .await
        .expect("clear timeout");
    let err = execute_drizzle_chunks(&mut conn, &drizzle_sql)
        .await
        .expect_err("reject autocommit Drizzle migration when lock_timeout = 0");
    assert!(err.to_string().contains("single transaction"), "{err}");

    // Even with a nonzero role/database lock_timeout, autocommit runners (such as Neon HTTP or
    // `psql -f` on a Prisma file) must still be rejected before DDL so role self-grant cleanup
    // and DDL atomicity cannot be broken.
    conn.execute(AssertSqlSafe(format!(
        "ALTER DATABASE {} SET lock_timeout = '2s'",
        quote_ident(db.database_name())
    )))
    .await
    .expect("configure migration database");
    let mut configured = PgConnection::connect(db.url()).await.expect("reconnect");
    configured
        .execute("SET search_path = pg_catalog, pg_temp")
        .await
        .expect("pin the session's search_path");

    let drizzle_err = execute_drizzle_chunks(&mut configured, &drizzle_sql)
        .await
        .expect_err("reject autocommit Drizzle migration even with nonzero lock_timeout");
    assert!(
        drizzle_err.to_string().contains("single transaction"),
        "{drizzle_err}"
    );

    // Simulate `psql -f` executing the first Prisma statements as separate autocommit queries
    // (pin `search_path`, check the pin, set the transaction marker).
    let prisma_stmts: Vec<&str> = prisma_sql.split(";\n\n").collect();
    assert!(
        prisma_stmts.len() >= 5,
        "expected Prisma statements separated by blank lines"
    );
    for stmt in &prisma_stmts[..3] {
        configured
            .execute(AssertSqlSafe(*stmt))
            .await
            .expect("first Prisma statements pin search_path and set the transaction marker");
    }
    let prisma_err = configured
        .execute(AssertSqlSafe(prisma_stmts[3]))
        .await
        .expect_err("second Prisma statement must reject autocommit execution");
    assert!(
        prisma_err.to_string().contains("single transaction"),
        "{prisma_err}"
    );

    // An Alembic `env.py` that autocommits (`isolation_level="AUTOCOMMIT"`), run under
    // `PGOPTIONS='-c search_path=pg_catalog,pg_temp'` as init.md advises: the pin check passes,
    // and the transaction guard rejects every statement that would change anything.
    let mut outcomes = Vec::new();
    for statement in alembic::statement_sql(&alembic_revision) {
        outcomes.push(
            configured
                .execute(AssertSqlSafe(statement))
                .await
                .map(|_| ()),
        );
    }
    assert!(outcomes[0].is_ok() && outcomes[1].is_ok(), "{outcomes:?}");
    let alembic_err = outcomes
        .iter()
        .find_map(|o| o.as_ref().err())
        .expect("the transaction guard must reject autocommit Alembic statements");
    assert!(
        alembic_err.to_string().contains("single transaction"),
        "{alembic_err}"
    );

    let schema_exists: bool =
        sqlx::query_scalar("SELECT to_regnamespace('auditstream') IS NOT NULL")
            .fetch_one(&mut configured)
            .await
            .expect("check schema");
    assert!(
        !schema_exists,
        "rejected autocommit migrations must leave the schema untouched"
    );

    apply_alembic_revision(&mut configured, &alembic_revision).await;
    let installed: bool = sqlx::query_scalar("SELECT to_regnamespace('auditstream') IS NOT NULL")
        .fetch_one(&mut configured)
        .await
        .expect("check schema after transactional run");
    assert!(installed);
    apply_drizzle_chunks(&mut configured, &drizzle_sql).await;
}

#[tokio::test]
async fn transactional_drizzle_run_keeps_its_lock_timeout_for_later_migrations() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    let dir = ScratchDir::new("drizzle_later_migrations");
    let options = MigrationOptions::new(
        MigrationFormat::Drizzle,
        dir.path(),
        fixed_time(),
        DdlOptions::default(),
        vec![],
    );
    let PreviewOutcome::Sql { sql, .. } = migrations::preview(&options).expect("preview") else {
        panic!("expected new migration");
    };

    let mut conn = PgConnection::connect(db.url()).await.expect("connect");
    conn.execute("SET lock_timeout = 0")
        .await
        .expect("clear timeout");
    // Transactional Drizzle migrators apply every pending migration in one transaction.
    let mut run = conn.begin().await.expect("begin Drizzle run");
    execute_drizzle_chunks(&mut run, &sql)
        .await
        .expect("apply Auditstream migration");
    let next_migration_timeout: String =
        sqlx::query_scalar("SELECT pg_catalog.current_setting('lock_timeout')")
            .fetch_one(&mut *run)
            .await
            .expect("read timeout");
    assert_eq!(next_migration_timeout, "0");
    run.commit().await.expect("commit Drizzle run");
}

/// Applies `sql` as a transactional runner for `format` does, then returns the `search_path`
/// that a statement after the migration's last statement, in the same transaction, sees.
async fn apply_and_probe_search_path(
    conn: &mut PgConnection,
    format: MigrationFormat,
    sql: &str,
) -> String {
    const PROBE: &str = "SELECT pg_catalog.set_config('auditstream_test.after', \
                         pg_catalog.current_setting('search_path'), false);";
    match format {
        MigrationFormat::Drizzle => {
            let mut run = conn.begin().await.expect("begin Drizzle run");
            execute_drizzle_chunks(&mut run, sql)
                .await
                .expect("apply Drizzle migration");
            run.execute(PROBE).await.expect("probe search_path");
            run.commit().await.expect("commit Drizzle run");
        }
        // Prisma sends the file as one script, which PostgreSQL runs as one implicit transaction.
        MigrationFormat::Prisma => {
            sqlx::raw_sql(AssertSqlSafe(format!("{sql}\n{PROBE}")))
                .execute(&mut *conn)
                .await
                .expect("apply Prisma migration");
        }
        MigrationFormat::Sql => {
            let body = sql
                .trim_end()
                .strip_suffix("COMMIT;")
                .expect("plain SQL migration ends with COMMIT");
            sqlx::raw_sql(AssertSqlSafe(format!("{body}{PROBE}\nCOMMIT;")))
                .execute(&mut *conn)
                .await
                .expect("apply SQL migration");
        }
        // Alembic runs `upgrade()` and then its own `UPDATE alembic_version` in one transaction.
        MigrationFormat::Alembic => {
            let mut run = conn.begin().await.expect("begin Alembic run");
            for statement in alembic::statement_sql(sql) {
                run.execute(AssertSqlSafe(statement))
                    .await
                    .expect("apply Alembic revision");
            }
            run.execute(PROBE).await.expect("probe search_path");
            run.commit().await.expect("commit Alembic run");
        }
    }
    sqlx::query_scalar("SELECT pg_catalog.current_setting('auditstream_test.after')")
        .fetch_one(&mut *conn)
        .await
        .expect("read probed search_path")
}

/// Lists the relations and functions in the audit schema and every non-internal trigger, as text
/// rendered under a pinned `search_path` so it does not depend on the session's.
async fn audit_object_inventory(conn: &mut PgConnection) -> Vec<String> {
    let mut tx = conn.begin().await.expect("begin inventory");
    tx.execute("SET LOCAL search_path = pg_catalog, pg_temp")
        .await
        .expect("pin inventory search_path");
    let rows = sqlx::query_scalar(
        "SELECT 'relation ' || c.relname || ' ' || c.relkind::text \
           FROM pg_class c WHERE c.relnamespace = 'auditstream'::regnamespace \
         UNION ALL \
         SELECT 'function ' || p.proname || '(' || pg_get_function_identity_arguments(p.oid) \
                || ') ' || md5(p.prosrc) || ' ' || coalesce(array_to_string(p.proconfig, ','), '') \
                || ' ' || p.prosecdef::text \
           FROM pg_proc p WHERE p.pronamespace = 'auditstream'::regnamespace \
         UNION ALL \
         SELECT 'trigger ' || pg_get_triggerdef(t.oid) || ' ' || t.tgenabled::text \
           FROM pg_trigger t WHERE NOT t.tgisinternal \
         ORDER BY 1",
    )
    .fetch_all(&mut *tx)
    .await
    .expect("read inventory");
    tx.rollback().await.expect("end inventory");
    rows
}

/// A database owner can plant operators, functions and catalog look-alikes in `public`, and put
/// `public` ahead of `pg_catalog` for every new session (`ALTER DATABASE ... SET search_path`).
/// Each generated migration pins `search_path` for its own statements: a superuser applying it
/// binds no planted object, it creates the same objects as without the planted ones,
/// verification is clean, the application's writes are captured, and the runner's next statement
/// in the same transaction sees the runner's `search_path` again.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn generated_migrations_bind_no_planted_object_under_a_hostile_search_path() {
    const TABLES: &str = "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
                          CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int); \
                          CREATE TABLE public.orders (id int NOT NULL, region text NOT NULL, total int, \
                            PRIMARY KEY (id, region)) PARTITION BY LIST (region); \
                          CREATE TABLE public.orders_eu PARTITION OF public.orders FOR VALUES IN ('eu'); \
                          CREATE TABLE public.orders_us PARTITION OF public.orders FOR VALUES IN ('us');";
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let mut tables = fixture_tables();
    tables.push(
        TableTriggerSpec::new(
            "public",
            "orders",
            vec!["id".to_owned(), "region".to_owned()],
            Vec::new(),
        )
        .partitioned(),
    );

    for (label, format, layout) in [
        ("prisma", MigrationFormat::Prisma, None),
        (
            "drizzle045",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V045),
        ),
        (
            "drizzle1x",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V1),
        ),
        ("sql", MigrationFormat::Sql, None),
        ("alembic", MigrationFormat::Alembic, None),
    ] {
        let dir = ScratchDir::new(&format!("hostile_{label}"));
        let mut opts = MigrationOptions::new(
            format,
            dir.path(),
            fixed_time(),
            DdlOptions::default(),
            tables.clone(),
        );
        if let Some(l) = layout {
            opts = opts.with_drizzle_layout(l);
        }
        let WriteOutcome::Written { files, .. } = migrations::write(&opts).expect("write") else {
            panic!("{label}: expected a new migration");
        };
        let sql = fs::read_to_string(&files[0]).expect("read migration");

        // Control: the same migration under the default search_path, with nothing planted.
        let control = TestDb::new().await.expect("create control TestDb");
        control.execute_batch(TABLES).await.expect("control tables");
        let mut control_conn = PgConnection::connect(control.url())
            .await
            .expect("connect control");
        apply_and_probe_search_path(&mut control_conn, format, &sql).await;
        let expected_objects = audit_object_inventory(&mut control_conn).await;
        control_conn.close().await.expect("close control");
        let control_pool = control.pool();

        // Objects planted in `public` under the default search_path bind where their argument
        // types match better than the built-in ones; with the database's search_path putting
        // `public` first, every planted object does.
        for hostile in [false, true] {
            let label = format!("{label}/{}", if hostile { "hostile" } else { "default" });
            let mut db = TestDb::new().await.expect("create TestDb");
            db.execute_batch(TABLES).await.expect("create tables");
            db.plant_search_path_hijacks()
                .await
                .expect("plant search_path hijacks");
            if hostile {
                db.set_database_search_path(hijack::HOSTILE_SEARCH_PATH)
                    .await
                    .expect("set hostile database search_path");
            }

            let mut runner = PgConnection::connect(db.url())
                .await
                .expect("connect runner");
            let runner_path: String =
                sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
                    .fetch_one(&mut runner)
                    .await
                    .expect("read runner search_path");
            if hostile {
                assert_eq!(runner_path, hijack::HOSTILE_SEARCH_PATH, "{label}");
            }

            let after = apply_and_probe_search_path(&mut runner, format, &sql).await;
            assert_eq!(
                db.search_path_hijack_hits().await.expect("hits"),
                Vec::<String>::new(),
                "{label}: applying the migration ran planted objects"
            );
            assert_eq!(
                after, runner_path,
                "{label}: later statements in the runner's transaction must see its search_path"
            );
            assert_eq!(
                audit_object_inventory(&mut runner).await,
                expected_objects,
                "{label}: objects created next to the planted ones"
            );
            runner.close().await.expect("close runner");

            // Verification and capture listing through sessions that use the database's search_path.
            let report = verify::check(db.pool(), &tables).await.expect("verify");
            assert!(!report.has_errors(), "{label}: {:?}", report.findings);
            assert_eq!(
                report,
                verify::check(control_pool, &tables)
                    .await
                    .expect("verify control"),
                "{label}: findings next to the planted objects"
            );
            let installed = verify::installed_captures(db.pool(), DEFAULT_SCHEMA)
                .await
                .expect("installed captures");
            assert_eq!(installed.len(), 3, "{label}: {installed:?}");

            // The application writes with its own (here, the database's) search_path.
            db.execute(
                "INSERT INTO invoice VALUES (1, 'open', 'secret') \
                 /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzEifQ'*/",
            )
            .await
            .expect("insert invoice");
            db.execute("INSERT INTO line_item VALUES (10, 1, 2)")
                .await
                .expect("insert line_item");
            // The application's own operators are its business; it qualifies them here so that
            // any hit below comes from Auditstream's triggers.
            db.execute("INSERT INTO orders VALUES (5, 'eu', 7)")
                .await
                .expect("insert orders");
            db.execute("UPDATE orders SET total = 8 WHERE id OPERATOR(pg_catalog.=) 5")
                .await
                .expect("update orders");
            let captured = db
                .query_strings(
                    "SELECT c.schema_name OPERATOR(pg_catalog.||) '.' OPERATOR(pg_catalog.||) c.table_name \
                            OPERATOR(pg_catalog.||) ' ' OPERATOR(pg_catalog.||) c.op \
                            OPERATOR(pg_catalog.||) ' ' OPERATOR(pg_catalog.||) c.after::pg_catalog.text \
                       FROM auditstream.changes c ORDER BY 1",
                )
                .await
                .expect("read captured rows");
            assert_eq!(
                captured,
                vec![
                    r#"public.invoice INSERT {"id": 1, "status": "open"}"#.to_owned(),
                    r#"public.line_item INSERT {"id": 10, "qty": 2, "invoice_id": 1}"#.to_owned(),
                    r#"public.orders INSERT {"id": 5, "total": 7, "region": "eu"}"#.to_owned(),
                    r#"public.orders UPDATE {"id": 5, "total": 8, "region": "eu"}"#.to_owned(),
                ],
                "{label}"
            );
            assert_eq!(
                db.search_path_hijack_hits().await.expect("hits"),
                Vec::<String>::new(),
                "{label}: verification or capture ran planted objects"
            );
        }
    }
}

/// A runner that sends each generated statement on its own and does not stop on errors (for
/// example `psql -f` without `-1` or `ON_ERROR_STOP` on a Prisma or Drizzle file) loses the pinned
/// `search_path` after the first statement. The second statement then ends the session before
/// anything changes, so no planted object binds and nothing is installed. A session that pinned
/// its own `search_path` passes that check.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn runners_that_ignore_errors_stop_at_the_pin_check_before_any_change() {
    const TABLES: &str = "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
                          CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);";
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let dir = ScratchDir::new("loose_runners");
    let preview_sql = |format| {
        let options = MigrationOptions::new(
            format,
            dir.path(),
            fixed_time(),
            DdlOptions::default(),
            fixture_tables(),
        );
        let PreviewOutcome::Sql { sql, .. } = migrations::preview(&options).expect("preview")
        else {
            panic!("expected a new migration");
        };
        sql
    };
    let prisma_sql = preview_sql(MigrationFormat::Prisma);
    let drizzle_sql = preview_sql(MigrationFormat::Drizzle);
    // An Alembic `env.py` that autocommits (`isolation_level="AUTOCOMMIT"`) sends each statement
    // of `upgrade()` on its own.
    let alembic_revision = preview_sql(MigrationFormat::Alembic);
    let sequences: Vec<(&str, Vec<String>)> = vec![
        (
            "prisma",
            prisma_sql.split(";\n\n").map(str::to_owned).collect(),
        ),
        (
            "drizzle",
            drizzle_sql
                .split(STATEMENT_BREAKPOINT)
                .map(str::to_owned)
                .collect(),
        ),
        ("alembic", alembic::statement_sql(&alembic_revision)),
        (
            "install_statements",
            migrations::install_statements(&DdlOptions::default(), &fixture_tables())
                .expect("install statements"),
        ),
    ];

    for (label, stmts) in sequences {
        let mut db = TestDb::new().await.expect("create TestDb");
        db.execute_batch(TABLES).await.expect("create tables");
        db.plant_search_path_hijacks()
            .await
            .expect("plant search_path hijacks");
        db.set_database_search_path(hijack::HOSTILE_SEARCH_PATH)
            .await
            .expect("set hostile database search_path");

        let mut runner = PgConnection::connect(db.url())
            .await
            .expect("connect runner");
        let mut outcomes = Vec::with_capacity(stmts.len());
        for stmt in &stmts {
            outcomes.push(
                runner
                    .execute(AssertSqlSafe(stmt.clone()))
                    .await
                    .map(|_| ()),
            );
        }
        assert!(outcomes[0].is_ok(), "{label}: {:?}", outcomes[0]);
        let stop = outcomes[1]
            .as_ref()
            .expect_err("the pin check must end the session");
        assert!(
            stop.to_string().contains("terminating connection"),
            "{label}: {stop}"
        );
        assert!(
            outcomes[2..].iter().all(Result::is_err),
            "{label}: statements ran after the pin check"
        );
        assert_eq!(
            db.search_path_hijack_hits().await.expect("hits"),
            Vec::<String>::new(),
            "{label}: planted objects ran"
        );
        assert_eq!(
            db.query_strings(
                "SELECT COALESCE(pg_catalog.to_regnamespace('auditstream')::pg_catalog.text, 'none')"
            )
            .await
            .expect("look up the audit schema"),
            ["none"],
            "{label}: the audit schema was created"
        );

        let mut pinned = PgConnection::connect(db.url())
            .await
            .expect("connect pinned runner");
        pinned
            .execute("SET search_path = pg_catalog, pg_temp")
            .await
            .expect("pin the session's search_path");
        for stmt in &stmts[..2] {
            pinned
                .execute(AssertSqlSafe(stmt.clone()))
                .await
                .unwrap_or_else(|err| panic!("{label}: a pinned session passes the check: {err}"));
        }
        assert_eq!(
            db.search_path_hijack_hits().await.expect("hits"),
            Vec::<String>::new(),
            "{label}: planted objects ran"
        );
    }
}

/// Without the pin, the check itself runs under the caller's `search_path`, so it must not resolve
/// type names through it either: a planted domain `public.text` whose `CHECK` rejects the
/// `search_path` value would fail the check before it ends or pins the session, and a runner that
/// ignores errors would run the remaining statements unpinned.
#[tokio::test]
async fn a_planted_type_cannot_skip_the_pin_check() {
    const TABLES: &str = "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
                          CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);";
    const PLANTED_TYPE: &str = "CREATE FUNCTION public.reject_path(v pg_catalog.text) RETURNS boolean \
                                LANGUAGE sql AS $f$ SELECT pg_catalog.strpos(v, 'pg_catalog') OPERATOR(pg_catalog.=) 0 $f$; \
                                CREATE DOMAIN public.text AS pg_catalog.text CHECK (public.reject_path(VALUE));";
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let dir = ScratchDir::new("planted_type");
    for format in [
        MigrationFormat::Prisma,
        MigrationFormat::Drizzle,
        MigrationFormat::Alembic,
    ] {
        let label = format!("{format:?}");
        let options = MigrationOptions::new(
            format,
            dir.path(),
            fixed_time(),
            DdlOptions::default(),
            fixture_tables(),
        );
        let PreviewOutcome::Sql { sql, .. } = migrations::preview(&options).expect("preview")
        else {
            panic!("expected a new migration");
        };
        let stmts = match format {
            MigrationFormat::Drizzle => {
                sql.split(STATEMENT_BREAKPOINT).map(str::to_owned).collect()
            }
            MigrationFormat::Alembic => alembic::statement_sql(&sql),
            _ => sql.split(";\n\n").map(str::to_owned).collect::<Vec<_>>(),
        };

        let mut db = TestDb::new().await.expect("create TestDb");
        db.execute_batch(TABLES).await.expect("create tables");
        db.plant_search_path_hijacks()
            .await
            .expect("plant search_path hijacks");
        db.execute_batch(PLANTED_TYPE).await.expect("plant a type");
        db.set_database_search_path(hijack::HOSTILE_SEARCH_PATH)
            .await
            .expect("set hostile database search_path");

        let mut runner = PgConnection::connect(db.url())
            .await
            .expect("connect runner");
        let mut outcomes = Vec::new();
        for stmt in stmts {
            outcomes.push(runner.execute(AssertSqlSafe(stmt)).await.map(|_| ()));
        }
        assert_eq!(
            db.search_path_hijack_hits().await.expect("hits"),
            Vec::<String>::new(),
            "{label}: planted objects ran"
        );
        let stop = outcomes[1]
            .as_ref()
            .expect_err("the pin check must end the session");
        assert!(
            stop.to_string().contains("terminating connection"),
            "{label}: {stop}"
        );
        assert!(
            outcomes[2..].iter().all(Result::is_err),
            "{label}: statements ran after the pin check"
        );
    }
}

/// When the pin check cannot end the session (`EXECUTE` on `pg_terminate_backend` revoked from
/// `PUBLIC`, with a non-superuser runner), it leaves the session pinned, so a runner that ignores
/// errors runs the remaining statements (outside one transaction) without binding any planted
/// object.
#[tokio::test]
async fn runners_that_ignore_errors_stay_pinned_when_ending_the_session_is_not_permitted() {
    assert_loose_runner_stays_pinned("revoked_terminate").await;
}

/// The database owner's `ALTER DATABASE ... SET role` makes a superuser runner's `current_user`
/// a role that may not end a superuser's session. The pin check still ends the session: through
/// a transaction-mode pooler, the remaining statements of a runner that ignores errors would
/// otherwise run on other server sessions, which are not pinned, and the statements that reset
/// the role would run planted objects as the superuser.
#[tokio::test]
async fn runners_that_ignore_errors_are_disconnected_under_a_database_role_setting() {
    assert_loose_runner_stays_pinned("database_role").await;
}

#[allow(clippy::too_many_lines)]
async fn assert_loose_runner_stays_pinned(trigger: &str) {
    const TABLES: &str = "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
                          CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);";
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let dir = ScratchDir::new("unended_sessions");
    let preview = |format| {
        let options = MigrationOptions::new(
            format,
            dir.path(),
            fixed_time(),
            DdlOptions::default(),
            fixture_tables(),
        );
        let PreviewOutcome::Sql { sql, .. } = migrations::preview(&options).expect("preview")
        else {
            panic!("expected a new migration");
        };
        sql
    };
    let prisma = preview(MigrationFormat::Prisma);
    // The statements of the Alembic revision, as an `env.py` that autocommits sends them.
    let sequences: [(&str, Vec<String>); 2] = [
        ("prisma", prisma.split(";\n\n").map(str::to_owned).collect()),
        (
            "alembic",
            alembic::statement_sql(&preview(MigrationFormat::Alembic)),
        ),
    ];

    let kind = trigger;
    for (format, stmts) in sequences {
        let trigger = format!("{kind}_{format}");
        let trigger = trigger.as_str();
        let mut db = TestDb::new().await.expect("create TestDb");
        db.execute_batch(TABLES).await.expect("create tables");
        db.plant_search_path_hijacks()
            .await
            .expect("plant search_path hijacks");
        // Before the role setting: once it is set, new sessions of the pool run as that role.
        db.set_database_search_path(hijack::HOSTILE_SEARCH_PATH)
            .await
            .expect("set hostile database search_path");
        let role = format!("s1_{trigger}_{}", Uuid::new_v4().simple());
        let password = Uuid::new_v4().simple().to_string();
        db.track_role(role.clone());
        db.execute(&format!(
            "CREATE ROLE {} LOGIN PASSWORD '{password}'",
            quote_ident(&role)
        ))
        .await
        .expect("create role");
        let runner_url = if kind == "revoked_terminate" {
            db.execute(
                "REVOKE EXECUTE ON FUNCTION pg_catalog.pg_terminate_backend(integer, bigint) FROM PUBLIC",
            )
            .await
            .expect("revoke pg_terminate_backend");
            app_role_url(&db, &role, &password)
        } else {
            db.execute(&format!(
                "ALTER DATABASE {} SET role = {}",
                quote_ident(db.database_name()),
                quote_ident(&role)
            ))
            .await
            .expect("set the database role");
            db.url().to_owned()
        };

        let mut runner = PgConnection::connect(&runner_url)
            .await
            .expect("connect runner");
        let mut outcomes = Vec::with_capacity(stmts.len());
        for stmt in &stmts {
            outcomes.push(
                runner
                    .execute(AssertSqlSafe(stmt.clone()))
                    .await
                    .map(|_| ()),
            );
        }
        if kind == "database_role" {
            let code = outcomes[1]
                .as_ref()
                .err()
                .and_then(sqlx::Error::as_database_error)
                .and_then(sqlx::error::DatabaseError::code)
                .map(std::borrow::Cow::into_owned);
            assert_eq!(
                code.as_deref(),
                Some("57P01"),
                "{trigger}: the pin check must end the session: {:?}",
                outcomes[1]
            );
            assert!(
                outcomes[2..].iter().all(Result::is_err),
                "{trigger}: statements ran after the session was ended"
            );
            assert_eq!(
                db.search_path_hijack_hits().await.expect("hits"),
                Vec::<String>::new(),
                "{trigger}: planted objects ran"
            );
            assert_eq!(
                db.query_strings(
                    "SELECT pg_catalog.count(*)::pg_catalog.text FROM pg_catalog.pg_namespace n \
                      WHERE n.nspname OPERATOR(pg_catalog.=) 'auditstream'"
                )
                .await
                .expect("read the audit schema"),
                ["0"],
                "{trigger}: the migration installed something"
            );
            continue;
        }
        assert!(
            outcomes[1].is_ok(),
            "{trigger}: the pin check must catch the failure to end the session: {:?}",
            outcomes[1]
        );
        let path: String = sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
            .fetch_one(&mut runner)
            .await
            .expect("read the runner's search_path");
        assert_eq!(path, "pg_catalog, pg_temp", "{trigger}");
        assert_eq!(
            db.search_path_hijack_hits().await.expect("hits"),
            Vec::<String>::new(),
            "{trigger}: planted objects ran"
        );
        assert_eq!(
            db.query_strings(&format!(
                "SELECT r.rolsuper::pg_catalog.text FROM pg_catalog.pg_roles r \
                  WHERE r.rolname OPERATOR(pg_catalog.=) {}",
                quote_literal(&role)
            ))
            .await
            .expect("read the role"),
            ["false"],
            "{trigger}: the role became a superuser"
        );
    }
}

/// A `CREATEROLE` migrator that owns the database, not a superuser, runs `alembic upgrade head`
/// on a revision chained to the application's own: in one transaction it installs capture and
/// keeps no membership in the owner role, and an `env.py` that autocommits each statement stops
/// at the pin check before any change.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn alembic_revision_applies_as_a_non_superuser_migrator_and_stops_in_autocommit() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let mut db = TestDb::non_superuser().await.expect("create TestDb");
    let migrator = db.role_name().expect("migrator role").to_owned();
    let owner = auditstream_pg::ddl::default_owner_role(db.database_name());
    db.track_role(owner.clone());
    db.execute_batch(
        "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
         CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);",
    )
    .await
    .expect("create tables");
    let dir = ScratchDir::new("alembic_migrator");
    fs::write(
        dir.path().join("0001_init.py"),
        "revision = \"0001\"\ndown_revision = None\n",
    )
    .expect("seed revision 0001");
    let options = MigrationOptions::new(
        MigrationFormat::Alembic,
        dir.path(),
        fixed_time(),
        DdlOptions::default(),
        fixture_tables(),
    );
    let WriteOutcome::Written { files, .. } = migrations::write(&options).expect("write") else {
        panic!("expected a new revision");
    };
    let revision = fs::read_to_string(&files[0]).expect("read revision");
    assert!(revision.contains("down_revision = \"0001\"\n"));

    let mut autocommit = PgConnection::connect(db.url()).await.expect("connect");
    let mut outcomes = Vec::new();
    for statement in alembic::statement_sql(&revision) {
        outcomes.push(
            autocommit
                .execute(AssertSqlSafe(statement))
                .await
                .map(|_| ()),
        );
    }
    assert!(outcomes[0].is_ok(), "{:?}", outcomes[0]);
    let stop = outcomes[1]
        .as_ref()
        .expect_err("the pin check must end the session");
    assert!(
        stop.to_string().contains("terminating connection"),
        "{stop}"
    );
    assert!(outcomes[2..].iter().all(Result::is_err));
    assert_eq!(
        db.query_strings("SELECT COALESCE(to_regnamespace('auditstream')::text, 'none')")
            .await
            .expect("look up the audit schema"),
        ["none"]
    );

    let mut conn = PgConnection::connect(db.url()).await.expect("connect");
    apply_alembic_revision(&mut conn, &revision).await;
    // `pg_has_role(..., 'SET')` is PostgreSQL 16 or later: try `SET ROLE` itself.
    let inherits: bool = sqlx::query_scalar("SELECT pg_has_role($1, $2, 'USAGE')")
        .bind(&migrator)
        .bind(&owner)
        .fetch_one(&mut conn)
        .await
        .expect("read the migrator's membership");
    assert!(!inherits, "the self-grant must be revoked");
    let set_role = conn
        .execute(AssertSqlSafe(format!("SET ROLE {}", quote_ident(&owner))))
        .await
        .expect_err("the migrator must not become the owner role");
    assert_eq!(
        set_role
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .as_deref(),
        Some("42501"),
        "{set_role}"
    );
    let schema_owner: String = sqlx::query_scalar(
        "SELECT nspowner::regrole::text FROM pg_namespace WHERE nspname = 'auditstream'",
    )
    .fetch_one(&mut conn)
    .await
    .expect("read the audit schema's owner");
    assert_eq!(schema_owner, owner);
    conn.execute(
        "INSERT INTO public.invoice VALUES (1, 'open', 'secret') \
         /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzEifQ'*/",
    )
    .await
    .expect("a captured write as the table owner");
    // The migrator keeps no privilege on the history; the triggers are the catalog's to show.
    let triggered: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT tgrelid::regclass::text FROM pg_trigger \
          WHERE NOT tgisinternal AND tgname LIKE 'auditstream%' ORDER BY 1",
    )
    .fetch_all(&mut conn)
    .await
    .expect("read the capture triggers");
    assert_eq!(triggered, ["invoice", "line_item"]);
    // The history, read as the superuser on the same database.
    let (server, query) = db
        .admin_url()
        .split_once('?')
        .map_or((db.admin_url(), None), |(s, q)| (s, Some(q)));
    let (server, _) = server.rsplit_once('/').expect("database in the admin URL");
    let query = query.map(|q| format!("?{q}")).unwrap_or_default();
    let admin_url = format!("{server}/{}{query}", db.database_name());
    let mut admin = PgConnection::connect(&admin_url)
        .await
        .expect("connect as admin");
    let recorded: Vec<String> = sqlx::query_scalar(
        "SELECT (actor->>'id') || ' ' || actor_source || ' ' || table_name FROM auditstream.changes",
    )
    .fetch_all(&mut admin)
    .await
    .expect("read the history");
    assert_eq!(recorded, ["usr_1 comment invoice"]);
    admin.close().await.expect("close admin");
}

/// Prisma's schema engine sends each migration file as one script, then records the outcome
/// in `_prisma_migrations` on the same connection.
#[tokio::test]
async fn failed_prisma_migration_leaves_the_connection_able_to_record_the_failure() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    let dir = ScratchDir::new("prisma_failure");
    let options = MigrationOptions::new(
        MigrationFormat::Prisma,
        dir.path(),
        fixed_time(),
        DdlOptions::default(),
        fixture_tables(),
    );
    let PreviewOutcome::Sql { sql, .. } = migrations::preview(&options).expect("preview") else {
        panic!("expected new migration");
    };

    let mut holder = PgConnection::connect(db.url()).await.expect("connect");
    holder
        .execute(
            "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
             CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);",
        )
        .await
        .expect("create tables");
    let mut busy = holder.begin().await.expect("begin");
    busy.execute("LOCK TABLE public.invoice IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("hold a conflicting lock");

    let mut prisma = PgConnection::connect(db.url()).await.expect("connect");
    prisma
        .execute("SET lock_timeout = '100ms'")
        .await
        .expect("set timeout");
    let err = prisma
        .execute(AssertSqlSafe(sql))
        .await
        .expect_err("busy table times out");
    assert_eq!(
        err.as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .as_deref(),
        Some("55P03"),
        "expected SQLSTATE 55P03 (lock_not_available), got: {err}"
    );
    let schema_exists: bool =
        sqlx::query_scalar("SELECT to_regnamespace('auditstream') IS NOT NULL")
            .fetch_one(&mut prisma)
            .await
            .expect("Prisma records the failure on this connection next");
    assert!(
        !schema_exists,
        "failed Prisma implicit transaction must roll back earlier DDL"
    );
    busy.rollback().await.expect("release lock");
}

async fn wait_until_a_lock_on_invoice_is_awaited(db: &TestDb) {
    for _ in 0..500 {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks \
              WHERE NOT granted AND relation = 'public.invoice'::pg_catalog.regclass)",
        )
        .fetch_one(db.pool())
        .await
        .expect("read locks");
        if waiting {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the refresh never waited for public.invoice");
}

#[tokio::test]
async fn refresh_in_a_later_month_does_not_deadlock_with_an_in_flight_write() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    let dir = ScratchDir::new("refresh_deadlock");
    let options = MigrationOptions::new(
        MigrationFormat::Sql,
        dir.path(),
        fixed_time(),
        DdlOptions::default(),
        fixture_tables(),
    );
    let PreviewOutcome::Sql { sql, .. } = migrations::preview(&options).expect("preview") else {
        panic!("expected new migration");
    };

    let mut app = PgConnection::connect(db.url()).await.expect("connect");
    app.execute(
        "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
         CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);",
    )
    .await
    .expect("create tables");
    app.execute(AssertSqlSafe(sql.clone()))
        .await
        .expect("install");
    app.execute("INSERT INTO public.invoice (id, status) VALUES (1, 'open')")
        .await
        .expect("insert");
    // A refresh applied in a later month must create the partition three months ahead.
    app.execute(
        "DO $$ BEGIN EXECUTE pg_catalog.format('DROP TABLE auditstream.%I', 'changes_' || \
         pg_catalog.to_char(pg_catalog.date_trunc('month', pg_catalog.now() AT TIME ZONE 'UTC') \
         + interval '3 months', 'YYYY_MM')); END $$",
    )
    .await
    .expect("drop the newest partition");

    // A long statement on an audited table holds ROW EXCLUSIVE before its trigger writes history.
    let mut writer = app.begin().await.expect("begin writer");
    writer
        .execute("UPDATE public.invoice SET status = status WHERE false")
        .await
        .expect("lock invoice");
    let url = db.url().to_owned();
    let refresh = tokio::spawn(async move {
        let mut conn = PgConnection::connect(&url).await.expect("connect");
        conn.execute(AssertSqlSafe(sql)).await.map(|_| ())
    });
    wait_until_a_lock_on_invoice_is_awaited(&db).await;

    writer
        .execute("UPDATE public.invoice SET status = 'paid' WHERE id = 1")
        .await
        .expect("the in-flight write must not deadlock with the refresh");
    writer.commit().await.expect("commit writer");
    refresh
        .await
        .expect("join refresh")
        .expect("the refresh finishes after the writer commits");
}

/// `plain_sql` snapshot at tag `auditstream-v0.1.0`: the released engine's output for
/// [`fixture_tables`] with the `app_user` application role.
const V0_1_0_PLAIN_SQL: &str = include_str!("fixtures/v0.1.0/plain_sql.sql");

async fn assert_v0_1_0_verify_drift(pool: &sqlx::PgPool) {
    let report = verify::check(pool, &fixture_tables())
        .await
        .expect("verify before refresh");
    for object in [
        "auditstream.resolve_actor()",
        "auditstream.capture()",
        "auditstream.log_event(text, jsonb, jsonb)",
        "public.invoice.auditstream_update",
    ] {
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == verify::FindingKind::Outdated && f.object == object),
            "expected outdated {object} finding before refresh, got: {:?}",
            report.findings
        );
    }
}

#[tokio::test]
async fn upgrades_a_v0_1_0_installation_in_place() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    let admin_url = db.admin_url().to_owned();
    let app_role = format!("upgrade_{}", db.database_name());
    let legacy = V0_1_0_PLAIN_SQL.replace("app_user", &app_role);
    let dir = ScratchDir::new("v0_1_0_upgrade");
    fs::write(dir.path().join("20261124123000_auditstream.sql"), &legacy)
        .expect("save v0.1.0 migration");

    let mut admin = PgConnection::connect(db.url()).await.expect("connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {} NOLOGIN",
            quote_ident(&app_role)
        )))
        .await
        .expect("create role");
    admin
        .execute(
            "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
             CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);",
        )
        .await
        .expect("create tables");
    admin
        .execute(AssertSqlSafe(legacy))
        .await
        .expect("install v0.1.0");
    admin
        .execute(
            "INSERT INTO public.invoice (id, status) VALUES (1, 'open'); \
             ALTER TABLE public.invoice ADD COLUMN document json;",
        )
        .await
        .expect("record history and add a json column");
    let legacy_update = admin
        .execute("UPDATE public.invoice SET document = '{}' WHERE id = 1")
        .await
        .expect_err("the v0.1.0 WHEN clause cannot compare json");
    assert!(
        legacy_update.to_string().contains("equality operator"),
        "{legacy_update}"
    );
    assert_v0_1_0_verify_drift(db.pool()).await;

    let options = MigrationOptions::new(
        MigrationFormat::Sql,
        dir.path(),
        fixed_time() + time::Duration::days(1),
        DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]),
        fixture_tables(),
    );
    let WriteOutcome::Written {
        files,
        dropped_tables,
    } = migrations::write(&options).expect("write refresh")
    else {
        panic!("a v0.1.0 manifest must produce a refresh migration");
    };
    assert!(dropped_tables.is_empty(), "{dropped_tables:?}");
    let refresh = fs::read_to_string(&files[0]).expect("read refresh");
    admin
        .execute(AssertSqlSafe(refresh))
        .await
        .expect("apply refresh");

    let report = verify::check_with_options(
        db.pool(),
        &VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables())
            .with_app_roles(vec![app_role.clone()]),
    )
    .await
    .expect("verify");
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert_record_index_replaced(&db).await;
    admin
        .execute("UPDATE public.invoice SET document = '{}' WHERE id = 1")
        .await
        .expect("json UPDATE after the refresh");
    let ops: Vec<String> = sqlx::query_scalar("SELECT op FROM auditstream.changes ORDER BY id")
        .fetch_all(&mut admin)
        .await
        .expect("read history");
    assert_eq!(ops, ["INSERT", "UPDATE"]);
    assert!(matches!(
        migrations::write(&options).expect("re-run"),
        WriteOutcome::UpToDate { .. }
    ));

    admin.close().await.expect("close admin");
    drop(db);
    let mut cleanup = PgConnection::connect(&admin_url)
        .await
        .expect("cleanup connect");
    cleanup
        .execute(AssertSqlSafe(format!(
            "DROP ROLE IF EXISTS {}",
            quote_ident(&app_role)
        )))
        .await
        .expect("drop role");
}

/// Asserts that the hash lookup index of releases up to 0.2 gave way to `changes_record_idx`.
async fn assert_record_index_replaced(db: &TestDb) {
    let lookup_indexes = db
        .query_strings(
            "SELECT c.relname::text FROM pg_catalog.pg_class c \
               JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
              WHERE n.nspname = 'auditstream' \
                AND c.relname IN ('changes_lookup_idx', 'changes_record_idx')",
        )
        .await
        .expect("lookup indexes");
    assert_eq!(
        lookup_indexes,
        ["changes_record_idx"],
        "the hash index of 0.1 is replaced"
    );
}

/// Output of `auditstream init --migrations sql` at tag `auditstream-v0.1.0` for the partitioned
/// table `books.ledger` of [`ledger_spec`], without application roles.
const V0_1_0_PARTITIONED_SQL: &str = include_str!("fixtures/v0.1.0/partitioned_sql.sql");

fn ledger_spec(schema: &str, table: &str) -> TableTriggerSpec {
    TableTriggerSpec::new(
        schema,
        table,
        vec!["id".to_owned(), "bucket".to_owned()],
        Vec::new(),
    )
    .partitioned()
    .with_partition_key_columns(vec!["bucket".to_owned()])
}

/// Writes through `table` and returns `schema.table:op` of the rows they record, in order.
async fn ledger_writes(db: &TestDb, table: &str, id: i32) -> Vec<String> {
    let mark = db
        .query_scalar_i64("SELECT coalesce(max(id), 0) FROM auditstream.changes")
        .await
        .expect("history mark");
    db.execute_batch(&format!(
        "INSERT INTO {table} VALUES ({id}, 10, 1); \
         UPDATE {table} SET amount = 2 WHERE id = {id}; \
         UPDATE {table} SET bucket = 150 WHERE id = {id}; \
         DELETE FROM {table} WHERE id = {id}; \
         TRUNCATE {table};"
    ))
    .await
    .unwrap_or_else(|err| panic!("writes through {table}: {err}"));
    db.query_strings(&format!(
        "SELECT schema_name || '.' || table_name || ':' || op || ':' \
                || (table_oid = '{table}'::pg_catalog.regclass)::text \
           FROM auditstream.changes WHERE id > {mark} ORDER BY id"
    ))
    .await
    .expect("recorded rows")
}

#[tokio::test]
async fn a_v0_1_0_partitioned_installation_keeps_recording_after_the_upgrade_and_renames() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let mut db = TestDb::new().await.expect("create TestDb");
    let legacy = format!("legacy_owner_{}", db.database_name());
    db.track_role(&legacy);
    db.execute_batch(
        "CREATE SCHEMA books; \
         CREATE TABLE books.ledger (\
           id int NOT NULL, bucket int NOT NULL, amount int NOT NULL, PRIMARY KEY (id, bucket)\
         ) PARTITION BY RANGE (bucket); \
         CREATE TABLE books.ledger_p1 PARTITION OF books.ledger FOR VALUES FROM (0) TO (100); \
         CREATE TABLE books.ledger_p2 PARTITION OF books.ledger FOR VALUES FROM (100) TO (200);",
    )
    .await
    .expect("partitioned table");
    db.execute_batch(
        &V0_1_0_PARTITIONED_SQL.replace(auditstream_pg::ddl::V0_1_OWNER_ROLE, &legacy),
    )
    .await
    .expect("v0.1.0 install");
    // v0.1.0's capture() looks the parent up by name and needs USAGE on its schema.
    db.execute(&format!(
        "GRANT USAGE ON SCHEMA books TO {}",
        quote_ident(&legacy)
    ))
    .await
    .expect("grant schema usage to the v0.1.0 owner");
    let v0_1_rows = ledger_writes(&db, "books.ledger", 1).await;
    assert_eq!(
        v0_1_rows.len(),
        4,
        "v0.1.0 records no row movement: {v0_1_rows:?}"
    );

    let upgrade = migrations::render_install_sql(
        &DdlOptions::new(DEFAULT_SCHEMA, Vec::new()),
        &[ledger_spec("books", "ledger")],
    )
    .expect("render upgrade");
    db.execute_batch(&upgrade).await.expect("upgrade");
    let expected = |name: &str| -> Vec<String> {
        ["INSERT", "UPDATE", "UPDATE", "DELETE", "TRUNCATE"]
            .iter()
            .map(|op| format!("{name}:{op}:true"))
            .collect()
    };
    assert_eq!(
        ledger_writes(&db, "books.ledger", 2).await,
        expected("books.ledger")
    );

    db.execute("ALTER TABLE books.ledger RENAME TO journal")
        .await
        .expect("rename table");
    assert_eq!(
        ledger_writes(&db, "books.journal", 3).await,
        expected("books.journal")
    );
    db.execute("ALTER SCHEMA books RENAME TO accounts")
        .await
        .expect("rename schema");
    db.execute("ALTER TABLE accounts.ledger_p1 RENAME TO journal_p1")
        .await
        .expect("rename partition");
    assert_eq!(
        ledger_writes(&db, "accounts.journal", 4).await,
        expected("accounts.journal")
    );
}

/// Trigger definitions the `auditstream-v0.1.0` engine generated for a LIST-partitioned
/// `public.orders (id, region)` table.
const V0_1_0_PARTITIONED_TRIGGERS: [&str; 4] = [
    "CREATE OR REPLACE TRIGGER auditstream_insert AFTER INSERT ON \"public\".\"orders\" \
     REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT \
     EXECUTE FUNCTION \"auditstream\".capture('[\"id\",\"region\"]', '[]', 'public', 'orders')",
    "CREATE OR REPLACE TRIGGER auditstream_update AFTER UPDATE ON \"public\".\"orders\" \
     FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*) \
     EXECUTE FUNCTION \"auditstream\".capture('[\"id\",\"region\"]', '[]', 'public', 'orders')",
    "CREATE OR REPLACE TRIGGER auditstream_delete AFTER DELETE ON \"public\".\"orders\" \
     REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT \
     EXECUTE FUNCTION \"auditstream\".capture('[\"id\",\"region\"]', '[]', 'public', 'orders')",
    "CREATE OR REPLACE TRIGGER auditstream_truncate AFTER TRUNCATE ON \"public\".\"orders\" \
     FOR EACH STATEMENT \
     EXECUTE FUNCTION \"auditstream\".capture('[\"id\",\"region\"]', '[]', 'public', 'orders')",
];

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn refresh_of_a_v0_1_0_installation_records_partition_moves() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    let admin_url = db.admin_url().to_owned();
    let app_role = format!("upgrade_{}", db.database_name());
    let legacy = V0_1_0_PLAIN_SQL.replace("app_user", &app_role);
    let dir = ScratchDir::new("v0_1_0_partitioned_upgrade");
    fs::write(dir.path().join("20261124123000_auditstream.sql"), &legacy)
        .expect("save v0.1.0 migration");

    let mut admin = PgConnection::connect(db.url()).await.expect("connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {} NOLOGIN",
            quote_ident(&app_role)
        )))
        .await
        .expect("create role");
    admin
        .execute(
            "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
             CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int); \
             CREATE TABLE public.orders (id int NOT NULL, region text NOT NULL, status text, \
               PRIMARY KEY (id, region)) PARTITION BY LIST (region); \
             CREATE TABLE public.orders_eu PARTITION OF public.orders FOR VALUES IN ('eu'); \
             CREATE TABLE public.orders_us PARTITION OF public.orders FOR VALUES IN ('us');",
        )
        .await
        .expect("create tables");
    admin
        .execute(AssertSqlSafe(legacy))
        .await
        .expect("install v0.1.0");
    for stmt in V0_1_0_PARTITIONED_TRIGGERS {
        admin
            .execute(stmt)
            .await
            .expect("install v0.1.0 partitioned triggers");
    }
    admin
        .execute(
            "INSERT INTO public.orders VALUES (1, 'eu', 'new'); \
             UPDATE public.orders SET region = 'us' WHERE id = 1;",
        )
        .await
        .expect("v0.1.0 writes");
    let legacy_ops: Vec<String> = sqlx::query_scalar(
        "SELECT op FROM auditstream.changes WHERE table_name = 'orders' ORDER BY id",
    )
    .fetch_all(&mut admin)
    .await
    .expect("read v0.1.0 history");
    assert_eq!(legacy_ops, ["INSERT"], "v0.1.0 does not record the move");

    let mut tables = fixture_tables();
    tables.push(
        TableTriggerSpec::new(
            "public",
            "orders",
            vec!["id".to_owned(), "region".to_owned()],
            Vec::new(),
        )
        .partitioned(),
    );
    let options = MigrationOptions::new(
        MigrationFormat::Sql,
        dir.path(),
        fixed_time() + time::Duration::days(1),
        DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]),
        tables.clone(),
    );
    let verify_options =
        VerifyOptions::new(DEFAULT_SCHEMA, tables.clone()).with_app_roles(vec![app_role.clone()]);
    let before = verify::check_with_options(db.pool(), &verify_options)
        .await
        .expect("verify before refresh");
    for object in [
        "public.orders.zz_auditstream_move_begin",
        "public.orders.auditstream_move_insert",
        "public.orders.auditstream_move_end",
        "public.orders.auditstream_move_reset",
    ] {
        assert!(
            before
                .findings
                .iter()
                .any(|f| f.kind == verify::FindingKind::Missing && f.object == object),
            "expected missing {object} before refresh, got: {:?}",
            before.findings
        );
    }
    let WriteOutcome::Written { files, .. } = migrations::write(&options).expect("write refresh")
    else {
        panic!("a v0.1.0 manifest must produce a refresh migration");
    };
    let refresh = fs::read_to_string(&files[0]).expect("read refresh");
    admin
        .execute(AssertSqlSafe(refresh))
        .await
        .expect("apply refresh");

    let report = verify::check_with_options(db.pool(), &verify_options)
        .await
        .expect("verify");
    assert!(!report.has_errors(), "{:?}", report.findings);
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.kind == verify::FindingKind::PartitionedTable),
        "{:?}",
        report.findings
    );
    admin
        .execute("UPDATE public.orders SET region = 'eu', status = 'back' WHERE id = 1")
        .await
        .expect("move after the refresh");
    let ops: Vec<(String, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT op, changed FROM auditstream.changes WHERE table_name = 'orders' ORDER BY id",
    )
    .fetch_all(&mut admin)
    .await
    .expect("read history");
    assert_eq!(
        ops,
        [
            ("INSERT".to_owned(), None),
            (
                "UPDATE".to_owned(),
                Some(vec!["region".to_owned(), "status".to_owned()])
            ),
        ]
    );
    assert!(matches!(
        migrations::write(&options).expect("re-run"),
        WriteOutcome::UpToDate { .. }
    ));

    admin.close().await.expect("close admin");
    drop(db);
    let mut cleanup = PgConnection::connect(&admin_url)
        .await
        .expect("cleanup connect");
    cleanup
        .execute(AssertSqlSafe(format!(
            "DROP ROLE IF EXISTS {}",
            quote_ident(&app_role)
        )))
        .await
        .expect("drop role");
}

/// Applies the v0.1.0 migration and its triggers for the partitioned `orders` table.
async fn apply_v0_1_0(admin: &mut PgConnection, legacy: &str) {
    admin
        .execute(AssertSqlSafe(legacy.to_owned()))
        .await
        .expect("apply the v0.1.0 migration");
    for stmt in V0_1_0_PARTITIONED_TRIGGERS {
        admin
            .execute(stmt)
            .await
            .expect("apply the v0.1.0 partitioned triggers");
    }
}

/// Reads `(op, record_id, changed)` of the `orders` history written after `after`.
async fn orders_history_since(
    conn: &mut PgConnection,
    after: i64,
) -> Vec<(String, Option<String>, Option<Vec<String>>)> {
    sqlx::query_as(
        "SELECT op, record_id::text, changed FROM auditstream.changes \
          WHERE table_name = 'orders' AND id > $1 ORDER BY id",
    )
    .bind(after)
    .fetch_all(conn)
    .await
    .expect("read orders history")
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn an_earlier_capture_over_row_movement_triggers_changes_every_row_and_forges_nothing() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    let admin_url = db.admin_url().to_owned();
    let app_role = format!("downgrade_{}", db.database_name());
    let legacy = V0_1_0_PLAIN_SQL.replace("app_user", &app_role);
    let dir = ScratchDir::new("v0_1_0_downgrade");
    fs::write(dir.path().join("20261124123000_auditstream.sql"), &legacy)
        .expect("save v0.1.0 migration");

    let mut admin = PgConnection::connect(db.url()).await.expect("connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {} NOLOGIN",
            quote_ident(&app_role)
        )))
        .await
        .expect("create role");
    admin
        .execute(
            "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
             CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int); \
             CREATE TABLE public.orders (id int NOT NULL, region text NOT NULL, status text, \
               PRIMARY KEY (id, region)) PARTITION BY LIST (region); \
             CREATE TABLE public.orders_eu PARTITION OF public.orders FOR VALUES IN ('eu'); \
             CREATE TABLE public.orders_us PARTITION OF public.orders FOR VALUES IN ('us');",
        )
        .await
        .expect("create tables");
    apply_v0_1_0(&mut admin, &legacy).await;

    // Upgrade to this release.
    let mut tables = fixture_tables();
    tables.push(
        TableTriggerSpec::new(
            "public",
            "orders",
            vec!["id".to_owned(), "region".to_owned()],
            Vec::new(),
        )
        .partitioned()
        .with_partition_key_columns(vec!["region".to_owned()]),
    );
    let options = MigrationOptions::new(
        MigrationFormat::Sql,
        dir.path(),
        fixed_time() + time::Duration::days(1),
        DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]),
        tables.clone(),
    );
    let WriteOutcome::Written { files, .. } = migrations::write(&options).expect("write refresh")
    else {
        panic!("a v0.1.0 manifest must produce a refresh migration");
    };
    let refresh = fs::read_to_string(&files[0]).expect("read refresh");
    admin
        .execute(AssertSqlSafe(refresh.clone()))
        .await
        .expect("apply refresh");
    admin
        .execute(
            "INSERT INTO public.orders VALUES (1, 'eu', 'new'), (2, 'eu', 'new'), (3, 'us', 'new'); \
             UPDATE public.orders SET region = 'us' WHERE id = 1;",
        )
        .await
        .expect("writes after the upgrade");

    // Roll back the wrong way: replace capture() with the definition of a release that does not
    // know the row-movement triggers, without dropping them, as that release's migration would.
    // (Applying the v0.1.0 migration itself over this release breaks every write, because it
    // gives the functions back to the role v0.1 shared between databases, which has no access to
    // this database's audit schema; the release before this one stops with 55000 on
    // capture_move().)
    let current: String = sqlx::query_scalar(
        "SELECT pg_catalog.pg_get_functiondef('auditstream.capture()'::pg_catalog.regprocedure)",
    )
    .fetch_one(&mut admin)
    .await
    .expect("read capture()");
    let earlier = current.replacen("-- auditstream:row-movement-protocol:1\n", "", 1);
    assert_ne!(
        earlier, current,
        "capture() starts with the protocol marker"
    );
    admin
        .execute(AssertSqlSafe(earlier))
        .await
        .expect("replace capture() with an earlier definition");
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT t.tgname::text || ':' || p.proname FROM pg_catalog.pg_trigger t \
           JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
          WHERE t.tgrelid = 'public.orders'::regclass AND t.tgname LIKE '%move%' \
          ORDER BY 1",
    )
    .fetch_all(&mut admin)
    .await
    .expect("list triggers");
    assert_eq!(
        left,
        [
            "auditstream_move_delete:capture_move",
            "auditstream_move_end:capture_move",
            "auditstream_move_insert:capture_move",
            "auditstream_move_reset:capture_move",
            "zz_auditstream_move_begin:capture_move",
        ]
    );
    let step: i64 = sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM auditstream.changes")
        .fetch_one(&mut admin)
        .await
        .expect("max id");

    // Every key-changing UPDATE still changes its rows; moves are recorded as v0.1.0 recorded
    // them (not at all), with no other event; in-place updates (row 3 below), inserts and
    // deletes are recorded as before.
    for sql in [
        "UPDATE public.orders SET region = 'eu' WHERE id = 1",
        "UPDATE public.orders SET region = 'us', status = 'both' WHERE id IN (2, 3)",
        "MERGE INTO public.orders AS t USING (VALUES (2, 'eu')) AS s(id, r) ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET region = s.r",
        "WITH d AS (DELETE FROM public.orders WHERE id = 3 RETURNING id) \
         UPDATE public.orders SET region = 'us' WHERE id = 1",
        "UPDATE public.orders SET status = 'in place' WHERE id = 2",
        "INSERT INTO public.orders VALUES (4, 'eu', 'new')",
        "DELETE FROM public.orders WHERE id = 4",
    ] {
        admin
            .execute(AssertSqlSafe(sql.to_owned()))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT id || ':' || region || ':' || status FROM public.orders ORDER BY id",
    )
    .fetch_all(&mut admin)
    .await
    .expect("read orders");
    assert_eq!(rows, ["1:us:new", "2:eu:in place"]);
    let state: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_catalog.pg_class \
          WHERE relnamespace = pg_catalog.pg_my_temp_schema() AND relname = 'auditstream_move_tx'",
    )
    .fetch_one(&mut admin)
    .await
    .expect("read marker");
    assert_eq!(
        state, 0,
        "no transaction state is started with an earlier capture()"
    );
    let history = orders_history_since(&mut admin, step).await;
    let ops: Vec<(&str, Option<Vec<String>>)> = history
        .iter()
        .map(|(op, _, changed)| (op.as_str(), changed.clone()))
        .collect();
    assert_eq!(
        ops,
        [
            ("UPDATE", Some(vec!["status".to_owned()])),
            ("DELETE", None),
            ("UPDATE", Some(vec!["status".to_owned()])),
            ("INSERT", None),
            ("DELETE", None),
        ],
        "{history:?}"
    );
    assert!(history.iter().all(|(_, record_id, _)| record_id.is_some()));

    // A flag set by the session itself still changes nothing.
    admin
        .execute(
            "SELECT pg_catalog.set_config('auditstream.move', '0123', false); \
             INSERT INTO public.orders VALUES (5, 'eu', 'flag'); \
             UPDATE public.orders SET region = 'us' WHERE id = 5; \
             DELETE FROM public.orders WHERE id = 5; \
             RESET auditstream.move;",
        )
        .await
        .expect("writes with a stray flag");

    // Upgrading again records moves again.
    admin
        .execute(AssertSqlSafe(refresh))
        .await
        .expect("re-apply refresh");
    let step: i64 = sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM auditstream.changes")
        .fetch_one(&mut admin)
        .await
        .expect("max id");
    admin
        .execute("UPDATE public.orders SET region = 'eu' WHERE id = 1")
        .await
        .expect("move after the second upgrade");
    let history = orders_history_since(&mut admin, step).await;
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(history[0].0, "UPDATE");
    assert_eq!(history[0].2.as_deref(), Some(&["region".to_owned()][..]));

    admin.close().await.expect("close admin");
    drop(db);
    let mut cleanup = PgConnection::connect(&admin_url)
        .await
        .expect("cleanup connect");
    cleanup
        .execute(AssertSqlSafe(format!(
            "DROP ROLE IF EXISTS {}",
            quote_ident(&app_role)
        )))
        .await
        .expect("drop role");
}

#[test]
fn snapshot_prisma_migration() {
    let now = fixed_time();
    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec!["app_user".to_owned()]);
    let tables = fixture_tables();

    let prisma_dir = ScratchDir::new("snap_prisma");
    let lock_path = prisma_dir.path().join("migration_lock.toml");
    let lock_content = "provider = \"postgresql\"\n";
    fs::write(&lock_path, lock_content).expect("write lock");

    let prisma_res = migrations::write(&MigrationOptions::new(
        MigrationFormat::Prisma,
        prisma_dir.path(),
        now,
        ddl,
        tables,
    ))
    .expect("write prisma");
    let WriteOutcome::Written {
        files: prisma_files,
        ..
    } = prisma_res
    else {
        panic!("expected Written");
    };
    assert_eq!(prisma_files.len(), 1);
    assert!(
        prisma_files[0].ends_with("20261124123000_auditstream/migration.sql"),
        "unexpected prisma path: {:?}",
        prisma_files[0]
    );
    assert_eq!(
        fs::read_to_string(&lock_path).expect("lock untouched"),
        lock_content
    );
    let prisma_sql = fs::read_to_string(&prisma_files[0]).expect("read prisma sql");
    insta::assert_snapshot!("prisma", prisma_sql);
}

#[test]
fn snapshot_drizzle_045_migration() {
    let now = fixed_time();
    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec!["app_user".to_owned()]);
    let tables = fixture_tables();

    let drizzle45_dir = ScratchDir::new("snap_drizzle045");
    let meta_dir = drizzle45_dir.path().join("meta");
    fs::create_dir_all(&meta_dir).expect("create meta");
    fs::write(
        meta_dir.join("_journal.json"),
        r#"{
  "version": "7",
  "dialect": "postgresql",
  "entries": [
    {
      "idx": 0,
      "version": "7",
      "when": 1763900000000,
      "tag": "0000_init_tables",
      "breakpoints": true
    }
  ]
}
"#,
    )
    .expect("seed journal");

    let d45_res = migrations::write(&MigrationOptions::new(
        MigrationFormat::Drizzle,
        drizzle45_dir.path(),
        now,
        ddl,
        tables,
    ))
    .expect("write drizzle 0.45");
    let WriteOutcome::Written {
        files: d45_files, ..
    } = d45_res
    else {
        panic!("expected Written");
    };
    assert_eq!(d45_files.len(), 2);
    assert!(d45_files[0].ends_with("0001_auditstream.sql"));
    assert!(d45_files[1].ends_with("meta/_journal.json"));
    let d45_sql = fs::read_to_string(&d45_files[0]).expect("read drizzle 0.45 sql");
    let d45_journal = fs::read_to_string(&d45_files[1]).expect("read journal");
    insta::assert_snapshot!("drizzle_045_sql", d45_sql);
    insta::assert_snapshot!("drizzle_045_journal", d45_journal);
}

#[test]
fn snapshot_drizzle_1x_migration() {
    let now = fixed_time();
    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec!["app_user".to_owned()]);
    let tables = fixture_tables();

    let drizzle1_dir = ScratchDir::new("snap_drizzle1x");
    let d1_res = migrations::write(&MigrationOptions::new(
        MigrationFormat::Drizzle,
        drizzle1_dir.path(),
        now,
        ddl,
        tables,
    ))
    .expect("write drizzle 1.x");
    let WriteOutcome::Written {
        files: d1_files, ..
    } = d1_res
    else {
        panic!("expected Written");
    };
    assert_eq!(d1_files.len(), 1);
    assert!(d1_files[0].ends_with("20261124123000_auditstream/migration.sql"));
    assert!(!drizzle1_dir.path().join("meta/_journal.json").exists());
    let d1_sql = fs::read_to_string(&d1_files[0]).expect("read drizzle 1.x sql");
    insta::assert_snapshot!("drizzle_1x_sql", d1_sql);
}

#[test]
fn snapshot_plain_sql_migration() {
    let now = fixed_time();
    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec!["app_user".to_owned()]);
    let tables = fixture_tables();

    let sql_dir = ScratchDir::new("snap_sql");
    let sql_res = migrations::write(&MigrationOptions::new(
        MigrationFormat::Sql,
        sql_dir.path(),
        now,
        ddl,
        tables,
    ))
    .expect("write plain sql");
    let WriteOutcome::Written {
        files: sql_files, ..
    } = sql_res
    else {
        panic!("expected Written");
    };
    assert_eq!(sql_files.len(), 1);
    assert!(sql_files[0].ends_with("20261124123000_auditstream.sql"));
    let plain_sql = fs::read_to_string(&sql_files[0]).expect("read plain sql");
    insta::assert_snapshot!("plain_sql", plain_sql);
}

/// Reads the `STATEMENTS` tuple of an Alembic revision back into the SQL it holds. Also returns
/// the revision with each statement cut to its first line, except the `search_path` pin, its
/// check and its restore, as an outline small enough to snapshot.
fn read_alembic_statements(revision: &str) -> (Vec<String>, String) {
    let statements = alembic::statements(revision);
    let mut outline = String::with_capacity(revision.len());
    let mut copied = 0;
    for (i, statement) in statements.iter().enumerate() {
        let start = statement.literal.as_ptr().addr() - revision.as_ptr().addr();
        outline.push_str(&revision[copied..start]);
        copied = start + statement.literal.len();
        // The pin, its check and the final restore stay whole; the others keep their first line.
        match statement.literal.split_once('\n') {
            Some((first, _)) if i >= 2 && i + 1 < statements.len() => {
                outline.push_str(first);
                outline.push_str(" …");
            }
            _ => outline.push_str(statement.literal),
        }
    }
    outline.push_str(&revision[copied..]);
    (statements.into_iter().map(|s| s.sql).collect(), outline)
}

/// The statements themselves are in the `plain_sql` snapshot; this one keeps what is Alembic's.
#[test]
fn snapshot_alembic_revision_chained_to_the_existing_head() {
    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec!["app_user".to_owned()]);
    let expected = migrations::install_statements(&ddl, &fixture_tables()).expect("statements");
    let dir = ScratchDir::new("snap_alembic");
    let existing = "\"\"\"init\n\nRevision ID: 0001\nRevises:\n\"\"\"\n\
                    revision: str = \"0001\"\n\
                    down_revision: Union[str, Sequence[str], None] = None\n";
    fs::write(dir.path().join("0001_init.py"), existing).expect("seed revision 0001");
    let options = MigrationOptions::new(
        MigrationFormat::Alembic,
        dir.path(),
        fixed_time(),
        ddl,
        fixture_tables(),
    );

    let PreviewOutcome::Sql { sql: preview, .. } =
        migrations::preview(&options).expect("preview alembic")
    else {
        panic!("expected a new revision");
    };
    let WriteOutcome::Written { files, .. } = migrations::write(&options).expect("write alembic")
    else {
        panic!("expected Written");
    };
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("20261124123000_auditstream.py"));
    let revision = fs::read_to_string(&files[0]).expect("read revision");
    assert_eq!(
        revision, preview,
        "--dry-run prints the revision it would write"
    );
    assert!(revision.contains("down_revision = \"0001\"\n"));
    assert!(revision.contains("set_config('search_path', 'pg_catalog, pg_temp', true)"));
    assert_eq!(
        fs::read_to_string(dir.path().join("0001_init.py")).expect("read 0001"),
        existing
    );
    let (statements, outline) = read_alembic_statements(&revision);
    assert_eq!(statements, expected);
    insta::assert_snapshot!("alembic", outline);

    // Same selection: up to date. Another selection chains to the Auditstream revision.
    assert_eq!(
        migrations::write(&options).expect("rerun"),
        WriteOutcome::UpToDate {
            existing: files[0].clone()
        }
    );
    let mut fewer = options.clone();
    fewer.tables.truncate(1);
    let WriteOutcome::Written {
        files: next,
        dropped_tables,
    } = migrations::write(&fewer).expect("write second revision")
    else {
        panic!("expected a second revision");
    };
    assert_eq!(
        dropped_tables,
        vec![("public".to_owned(), "line_item".to_owned())]
    );
    assert!(next[0].ends_with("20261124123001_auditstream.py"));
    let second = fs::read_to_string(&next[0]).expect("read second revision");
    assert!(second.contains("revision = \"auditstream_20261124123001\"\n"));
    assert!(second.contains("down_revision = \"auditstream_20261124123000\"\n"));
}

/// F-074: what follows the header of the current head (a string that spans lines, a call over
/// several lines) does not change the parent the generated revision chains to.
#[test]
fn alembic_chains_to_the_real_head_past_strings_and_brackets() {
    let dir = ScratchDir::new("alembic_real_head");
    fs::write(
        dir.path().join("0001_a.py"),
        "revision = \"a\"\ndown_revision = None\n",
    )
    .expect("seed revision a");
    fs::write(
        dir.path().join("0002_b.py"),
        "revision = \"b\"\ndown_revision = \"a\"\nNOTE = \"\"\"\nrevision = \"c\"\n\"\"\"\n\
         X = dict(\ndown_revision=\"a\",\n)\n",
    )
    .expect("seed revision b");
    let options = MigrationOptions::new(
        MigrationFormat::Alembic,
        dir.path(),
        fixed_time(),
        DdlOptions::new(DEFAULT_SCHEMA, vec!["app_user".to_owned()]),
        fixture_tables(),
    );
    let WriteOutcome::Written { files, .. } = migrations::write(&options).expect("write alembic")
    else {
        panic!("expected Written");
    };
    let revision = fs::read_to_string(&files[0]).expect("read revision");
    assert!(revision.contains("\ndown_revision = \"b\"\n"), "{revision}");
}

#[test]
fn rerunning_same_selection_is_up_to_date_and_changed_selection_adds_and_drops_without_editing_old_files()
 {
    let now = fixed_time();
    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec!["app_user".to_owned()]);
    let initial_tables = fixture_tables();

    for (label, format, layout) in [
        ("prisma", MigrationFormat::Prisma, None),
        (
            "drizzle045",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V045),
        ),
        (
            "drizzle1x",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V1),
        ),
        ("sql", MigrationFormat::Sql, None),
        ("alembic", MigrationFormat::Alembic, None),
    ] {
        let dir = ScratchDir::new(label);
        let mut opts =
            MigrationOptions::new(format, dir.path(), now, ddl.clone(), initial_tables.clone());
        if let Some(l) = layout {
            opts = opts.with_drizzle_layout(l);
        }

        let WriteOutcome::Written {
            files: first_files, ..
        } = migrations::write(&opts).expect("first write")
        else {
            panic!("{label}: expected first write");
        };
        let first_sql_bytes = fs::read(&first_files[0]).expect("read first sql");

        // Second run with identical input MUST write nothing and return UpToDate.
        let second = migrations::write(&opts).expect("second write");
        assert!(
            matches!(second, WriteOutcome::UpToDate { ref existing } if existing == &first_files[0]),
            "{label}: expected UpToDate pointing to first file, got {second:?}"
        );
        assert_eq!(
            fs::read(&first_files[0]).expect("re-read first sql"),
            first_sql_bytes,
            "{label}: existing file must remain byte-identical"
        );

        // Changed selection: drop `line_item`, keep `invoice`, add `customer`.
        let updated_tables = vec![
            initial_tables[0].clone(),
            TableTriggerSpec::new("public", "customer", vec!["id".to_owned()], Vec::new()),
        ];
        let mut changed_opts =
            MigrationOptions::new(format, dir.path(), now, ddl.clone(), updated_tables);
        if let Some(l) = layout {
            changed_opts = changed_opts.with_drizzle_layout(l);
        }

        let WriteOutcome::Written {
            files: second_files,
            dropped_tables,
        } = migrations::write(&changed_opts).expect("changed write")
        else {
            panic!("{label}: expected Written for changed selection");
        };
        assert_ne!(second_files[0], first_files[0]);
        assert_eq!(
            dropped_tables,
            vec![("public".to_owned(), "line_item".to_owned())]
        );
        // Earlier migration file stayed byte-identical!
        assert_eq!(
            fs::read(&first_files[0]).expect("first file unchanged"),
            first_sql_bytes
        );

        let second_sql = migration_sql(
            format,
            fs::read_to_string(&second_files[0]).expect("read second sql"),
        );
        assert!(
            second_sql
                .contains(r#"DROP TRIGGER IF EXISTS auditstream_insert ON "public"."line_item""#),
            "{label}: expected DROP TRIGGER for removed table"
        );
        assert!(
            second_sql.contains(r#"ON "public"."customer""#),
            "{label}: expected trigger creation for added table"
        );
    }
}

#[test]
fn reordered_or_duplicate_excluded_columns_stay_up_to_date() {
    let now = fixed_time();
    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec!["app_user".to_owned()]);

    for (label, format, layout) in [
        ("prisma", MigrationFormat::Prisma, None),
        (
            "drizzle045",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V045),
        ),
        (
            "drizzle1x",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V1),
        ),
        ("sql", MigrationFormat::Sql, None),
        ("alembic", MigrationFormat::Alembic, None),
    ] {
        let dir = ScratchDir::new(&format!("canon_excl_{label}"));
        let initial = vec![TableTriggerSpec::new(
            "public",
            "invoice",
            vec!["id".to_owned()],
            vec![
                "z_secret".to_owned(),
                "a_token".to_owned(),
                "z_secret".to_owned(),
            ],
        )];
        let mut opts1 = MigrationOptions::new(format, dir.path(), now, ddl.clone(), initial);
        if let Some(l) = layout {
            opts1 = opts1.with_drizzle_layout(l);
        }
        let WriteOutcome::Written { files, .. } = migrations::write(&opts1).expect("first write")
        else {
            panic!("{label}: expected Written");
        };
        let sql = migration_sql(
            format,
            fs::read_to_string(&files[0]).expect("read migration"),
        );
        assert!(
            sql.contains(r#"["a_token","z_secret"]"#),
            "{label}: expected sorted, deduplicated excluded_columns in trigger args"
        );

        let reordered = vec![TableTriggerSpec::new(
            "public",
            "invoice",
            vec!["id".to_owned()],
            vec!["a_token".to_owned(), "z_secret".to_owned()],
        )];
        let mut opts2 = MigrationOptions::new(format, dir.path(), now, ddl.clone(), reordered);
        if let Some(l) = layout {
            opts2 = opts2.with_drizzle_layout(l);
        }
        let outcome = migrations::write(&opts2).expect("second write");
        assert!(
            matches!(outcome, WriteOutcome::UpToDate { ref existing } if existing == &files[0]),
            "{label}: reordered/duplicate excluded_columns must be UpToDate, got {outcome:?}"
        );
    }
}

#[test]
fn preview_renders_identical_sql_without_modifying_filesystem_and_detects_up_to_date_and_drops() {
    let now = fixed_time();
    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec!["app_user".to_owned()]);
    let initial_tables = fixture_tables();

    for (label, format, layout) in [
        ("prisma", MigrationFormat::Prisma, None),
        (
            "drizzle045",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V045),
        ),
        (
            "drizzle1x",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V1),
        ),
        ("sql", MigrationFormat::Sql, None),
        ("alembic", MigrationFormat::Alembic, None),
    ] {
        let scratch = ScratchDir::new(&format!("preview_{label}"));
        let target_dir = scratch.path().join("migrations_not_yet_created");
        assert!(!target_dir.exists());

        let mut opts = MigrationOptions::new(
            format,
            &target_dir,
            now,
            ddl.clone(),
            initial_tables.clone(),
        );
        if let Some(l) = layout {
            opts = opts.with_drizzle_layout(l);
        }

        // 1. Preview on non-existent directory produces SQL and creates NOTHING on disk.
        let PreviewOutcome::Sql {
            sql: preview_sql,
            dropped_tables,
        } = migrations::preview(&opts).expect("initial preview")
        else {
            panic!("{label}: expected PreviewOutcome::Sql");
        };
        assert_eq!(dropped_tables, Vec::<(String, String)>::new());
        assert!(
            !target_dir.exists(),
            "{label}: preview must not create target directory"
        );

        // 2. Real write emits byte-identical SQL.
        let WriteOutcome::Written { files, .. } = migrations::write(&opts).expect("write") else {
            panic!("{label}: expected Written");
        };
        let written_sql = fs::read_to_string(&files[0]).expect("read written sql");
        assert_eq!(
            preview_sql, written_sql,
            "{label}: preview SQL must match write SQL"
        );

        // 3. Re-running preview on identical selection returns UpToDate.
        let up_to_date = migrations::preview(&opts).expect("second preview");
        assert!(
            matches!(up_to_date, PreviewOutcome::UpToDate { ref existing } if existing == &files[0]),
            "{label}: expected PreviewOutcome::UpToDate, got {up_to_date:?}"
        );

        // 4. Previewing a changed selection reports dropped_tables without writing any new files.
        let entries_before: Vec<PathBuf> = fs::read_dir(&target_dir)
            .expect("read dir before")
            .map(|e| e.expect("dir entry").path())
            .collect();
        let updated_tables = vec![
            initial_tables[0].clone(),
            TableTriggerSpec::new("public", "customer", vec!["id".to_owned()], Vec::new()),
        ];
        let mut changed_opts =
            MigrationOptions::new(format, &target_dir, now, ddl.clone(), updated_tables);
        if let Some(l) = layout {
            changed_opts = changed_opts.with_drizzle_layout(l);
        }

        let PreviewOutcome::Sql {
            sql: changed_sql,
            dropped_tables: changed_drops,
        } = migrations::preview(&changed_opts).expect("changed preview")
        else {
            panic!("{label}: expected PreviewOutcome::Sql for changed selection");
        };
        assert_eq!(
            changed_drops,
            vec![("public".to_owned(), "line_item".to_owned())]
        );
        let changed_sql = migration_sql(format, changed_sql);
        assert!(
            changed_sql
                .contains(r#"DROP TRIGGER IF EXISTS auditstream_insert ON "public"."line_item""#)
        );
        assert!(changed_sql.contains(r#"ON "public"."customer""#));

        let entries_after: Vec<PathBuf> = fs::read_dir(&target_dir)
            .expect("read dir after")
            .map(|e| e.expect("dir entry").path())
            .collect();
        assert_eq!(
            entries_after, entries_before,
            "{label}: preview must leave target directory untouched"
        );
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn live_postgres_applies_each_format_twice_and_handles_removed_table_selection_change() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let now = fixed_time();

    for (label, format, layout) in [
        ("prisma", MigrationFormat::Prisma, None),
        (
            "drizzle045",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V045),
        ),
        (
            "drizzle1x",
            MigrationFormat::Drizzle,
            Some(DrizzleLayout::V1),
        ),
        ("sql", MigrationFormat::Sql, None),
        ("alembic", MigrationFormat::Alembic, None),
    ] {
        let db = TestDb::new().await.expect("create TestDb");
        let admin_url = db.admin_url().to_owned();
        let app_role = format!("mig_{label}_{}", db.database_name());
        let app_pw = Uuid::new_v4().simple().to_string();

        let dir = ScratchDir::new(&format!("live_{label}"));
        let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]);
        let tables = fixture_tables();

        let mut opts = MigrationOptions::new(format, dir.path(), now, ddl.clone(), tables.clone());
        if let Some(l) = layout {
            opts = opts.with_drizzle_layout(l);
        }
        let WriteOutcome::Written { files, .. } = migrations::write(&opts).expect("write mig 1")
        else {
            panic!("expected Written");
        };
        let mig1_sql = fs::read_to_string(&files[0]).expect("read mig 1");

        // Setup app role & tables on fresh DB.
        let mut admin = PgConnection::connect(db.url()).await.expect("connect db");
        admin
            .execute(AssertSqlSafe(format!(
                "CREATE ROLE {} LOGIN PASSWORD '{app_pw}'",
                quote_ident(&app_role)
            )))
            .await
            .expect("create role");
        admin
            .execute(
                "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
                 CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);",
            )
            .await
            .expect("create tables");
        admin
            .execute(AssertSqlSafe(format!(
                "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON public.invoice, public.line_item TO {}",
                quote_ident(&app_role)
            )))
            .await
            .expect("grant dml");

        admin
            .execute(
                "CREATE FUNCTION observe_lock_timeout() RETURNS event_trigger LANGUAGE plpgsql AS $$
                 BEGIN
                   PERFORM set_config('test.observed_timeout', current_setting('lock_timeout'), false);
                 END $$;
                 CREATE EVENT TRIGGER observe_lock_timeout ON ddl_command_start
                 WHEN TAG IN ('CREATE SCHEMA') EXECUTE FUNCTION observe_lock_timeout();",
            )
            .await
            .expect("record the timeout in effect during migration DDL");

        for (session_timeout, expected_during_ddl) in [("0", "5s"), ("2s", "2s")] {
            sqlx::query("SELECT set_config('lock_timeout', $1, false)")
                .bind(session_timeout)
                .execute(&mut admin)
                .await
                .expect("set migration connection timeout");
            match format {
                MigrationFormat::Prisma | MigrationFormat::Sql => {
                    admin
                        .execute(AssertSqlSafe(mig1_sql.clone()))
                        .await
                        .unwrap_or_else(|err| panic!("{label} migration failed: {err}"));
                }
                MigrationFormat::Drizzle => {
                    apply_drizzle_chunks(&mut admin, &mig1_sql).await;
                }
                MigrationFormat::Alembic => {
                    apply_alembic_revision(&mut admin, &mig1_sql).await;
                }
            }
            let (during, after): (String, String) = sqlx::query_as(
                "SELECT current_setting('test.observed_timeout'), current_setting('lock_timeout')",
            )
            .fetch_one(&mut admin)
            .await
            .expect("read observed and session lock timeouts");
            assert_eq!(during, expected_during_ddl, "{label}: DDL timeout");
            assert_eq!(after, session_timeout, "{label}: session timeout");
        }

        // Verify capture works after double application (and excluded password_hash is stripped).
        let app_url = app_role_url(&db, &app_role, &app_pw);
        let mut app_conn = PgConnection::connect(&app_url).await.expect("connect app");
        app_conn
            .execute(
                "INSERT INTO public.invoice VALUES (1, 'open', 'secret_pw') \
                 /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzEifQ'*/",
            )
            .await
            .expect("insert invoice");
        app_conn
            .execute(
                "INSERT INTO public.line_item VALUES (10, 1, 2) \
                 /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzEifQ'*/",
            )
            .await
            .expect("insert line_item");

        let count_before_drop: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM auditstream.changes WHERE table_name IN ('invoice', 'line_item')",
        )
        .fetch_one(&mut admin)
        .await
        .expect("count history");
        assert_eq!(count_before_drop, 2, "{label}: expected 2 captured rows");

        let has_pw: bool = sqlx::query_scalar(
            "SELECT coalesce(after ? 'password_hash', false) FROM auditstream.changes WHERE table_name = 'invoice' LIMIT 1",
        )
        .fetch_one(&mut admin)
        .await
        .expect("check password_hash excluded");
        assert!(!has_pw, "{label}: password_hash must be excluded");

        // Now write a second migration removing `line_item` and apply it!
        let mut opts2 = MigrationOptions::new(
            format,
            dir.path(),
            now + time::Duration::seconds(10),
            ddl,
            vec![tables[0].clone()],
        );
        if let Some(l) = layout {
            opts2 = opts2.with_drizzle_layout(l);
        }
        let WriteOutcome::Written {
            files: files2,
            dropped_tables,
        } = migrations::write(&opts2).expect("write mig 2")
        else {
            panic!("expected Written for mig 2");
        };
        assert_eq!(
            dropped_tables,
            vec![("public".to_owned(), "line_item".to_owned())]
        );
        let mig2_sql = fs::read_to_string(&files2[0]).expect("read mig 2");
        match format {
            MigrationFormat::Prisma | MigrationFormat::Sql => {
                admin
                    .execute(AssertSqlSafe(mig2_sql))
                    .await
                    .expect("apply mig 2");
            }
            MigrationFormat::Drizzle => {
                apply_drizzle_chunks(&mut admin, &mig2_sql).await;
            }
            MigrationFormat::Alembic => {
                apply_alembic_revision(&mut admin, &mig2_sql).await;
            }
        }

        // Write to `line_item` (must NOT be captured) and `invoice` (MUST still be captured).
        app_conn
            .execute("INSERT INTO public.line_item VALUES (11, 1, 5)")
            .await
            .expect("insert uncaptured line_item");
        app_conn
            .execute(
                "UPDATE public.invoice SET status = 'paid' WHERE id = 1 \
                 /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzIifQ'*/",
            )
            .await
            .expect("update invoice");

        let line_item_rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM auditstream.changes WHERE table_name = 'line_item'",
        )
        .fetch_one(&mut admin)
        .await
        .expect("count line_item history");
        assert_eq!(
            line_item_rows, 1,
            "{label}: old line_item history preserved, new write not captured"
        );

        let invoice_rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM auditstream.changes WHERE table_name = 'invoice'",
        )
        .fetch_one(&mut admin)
        .await
        .expect("count invoice history");
        assert_eq!(invoice_rows, 2, "{label}: invoice still captured");

        app_conn.close().await.expect("close app");
        admin.close().await.expect("close admin");
        drop(db);

        let mut cleanup = PgConnection::connect(&admin_url)
            .await
            .expect("connect admin cleanup");
        let _ = cleanup
            .execute(AssertSqlSafe(format!(
                "DROP ROLE IF EXISTS {}",
                quote_ident(&app_role)
            )))
            .await;
        let _ = cleanup.close().await;
    }
}

#[test]
fn rejects_primary_key_column_in_excluded_columns() {
    let dir = ScratchDir::new("pk_exclude");
    let opts = MigrationOptions::new(
        MigrationFormat::Sql,
        dir.path(),
        fixed_time(),
        DdlOptions::default(),
        vec![TableTriggerSpec::new(
            "public",
            "invoice",
            vec!["id".to_owned()],
            vec!["id".to_owned()],
        )],
    );
    let err =
        migrations::preview(&opts).expect_err("preview must reject excluding a primary key column");
    assert!(
        err.to_string().contains("primary key"),
        "unexpected error: {err}"
    );
    let err2 =
        migrations::write(&opts).expect_err("write must reject excluding a primary key column");
    assert!(
        err2.to_string().contains("primary key"),
        "unexpected error: {err2}"
    );
}

#[test]
fn drizzle_journal_rejects_path_traversal_and_invalid_tags() {
    let outside_dir = ScratchDir::new("drizzle_outside_secret");
    fs::write(
        outside_dir.path().join("outside.sql"),
        "-- auditstream:manifest {\"app_roles\":[],\"schema\":\"auditstream\",\"schema_version\":1,\"tables\":[]}\n",
    )
    .expect("seed outside sql");

    let bad_tags = [
        "../outside",
        "..\\outside",
        "..",
        ".",
        "",
        "sub/0000_init",
        "sub\\0000_init",
        "/etc/passwd",
        "C:evil",
        "0000..evil",
        "0000\nevil",
        "0000\0evil",
        "CON",
        "con ",
        "PRN",
        "AUX",
        "nul.bak",
        "COM1",
        "LPT9",
    ];

    for (idx, tag) in bad_tags.iter().enumerate() {
        // Place each migration dir directly inside `outside_dir` so `"../outside"` genuinely
        // resolves to `outside_dir/outside.sql` if traversal were ever allowed.
        let mig_dir = outside_dir.path().join(format!("mig_{idx}"));
        let meta = mig_dir.join("meta");
        fs::create_dir_all(&meta).expect("create meta");
        let journal = serde_json::json!({
            "version": "7",
            "dialect": "postgresql",
            "entries": [
                { "idx": 0, "version": "7", "when": 1_763_900_000_000_i64, "tag": tag, "breakpoints": true },
                { "idx": 1, "version": "7", "when": 1_763_900_000_001_i64, "tag": "0001_valid", "breakpoints": true }
            ]
        });
        fs::write(
            meta.join("_journal.json"),
            serde_json::to_string_pretty(&journal).expect("serialize journal"),
        )
        .expect("write journal");

        let opts = MigrationOptions::new(
            MigrationFormat::Drizzle,
            &mig_dir,
            fixed_time(),
            DdlOptions::default(),
            fixture_tables(),
        )
        .with_drizzle_layout(DrizzleLayout::V045);

        let prev_err = migrations::preview(&opts)
            .expect_err(&format!("preview must reject Drizzle tag {tag:?}"));
        assert!(
            prev_err.to_string().contains("invalid Drizzle journal tag"),
            "unexpected preview error for {tag:?}: {prev_err}"
        );
        let write_err =
            migrations::write(&opts).expect_err(&format!("write must reject Drizzle tag {tag:?}"));
        assert!(
            write_err
                .to_string()
                .contains("invalid Drizzle journal tag"),
            "unexpected write error for {tag:?}: {write_err}"
        );
    }
}

#[test]
fn drizzle_journal_rejects_malformed_entries_and_avoids_overwriting_existing_files() {
    for (label, journal_json, expected_substr) in [
        (
            "non-object entry",
            r#"{"version":"7","dialect":"postgresql","entries":[null]}"#,
            "non-object entry",
        ),
        (
            "missing tag",
            r#"{"version":"7","dialect":"postgresql","entries":[{"idx":0,"when":1}]}"#,
            "missing a string `tag`",
        ),
        (
            "non-string tag",
            r#"{"version":"7","dialect":"postgresql","entries":[{"idx":0,"tag":42}]}"#,
            "missing a string `tag`",
        ),
        (
            "idx u64::MAX overflow",
            r#"{"version":"7","dialect":"postgresql","entries":[{"idx":18446744073709551615,"when":1,"tag":"0000_init"}]}"#,
            "idx overflow",
        ),
        (
            "idx u64::MAX + 1 invalid",
            r#"{"version":"7","dialect":"postgresql","entries":[{"idx":18446744073709551616,"when":1,"tag":"0000_init"}]}"#,
            "invalid `idx`",
        ),
        (
            "idx negative invalid",
            r#"{"version":"7","dialect":"postgresql","entries":[{"idx":-1,"when":1,"tag":"0000_init"}]}"#,
            "invalid `idx`",
        ),
        (
            "when i64::MAX overflow",
            r#"{"version":"7","dialect":"postgresql","entries":[{"idx":0,"when":9223372036854775807,"tag":"0000_init"}]}"#,
            "when overflow",
        ),
        (
            "when i64::MAX + 1 invalid",
            r#"{"version":"7","dialect":"postgresql","entries":[{"idx":0,"when":9223372036854775808,"tag":"0000_init"}]}"#,
            "invalid `when`",
        ),
    ] {
        let dir = ScratchDir::new(&format!(
            "drizzle_malformed_{}",
            label.replace([' ', ':', '+'], "_")
        ));
        let meta = dir.path().join("meta");
        fs::create_dir_all(&meta).expect("create meta");
        fs::write(meta.join("_journal.json"), journal_json).expect("write malformed journal");
        let opts = MigrationOptions::new(
            MigrationFormat::Drizzle,
            dir.path(),
            fixed_time(),
            DdlOptions::default(),
            fixture_tables(),
        )
        .with_drizzle_layout(DrizzleLayout::V045);
        let err = migrations::write(&opts).expect_err(&format!("{label} must fail on write"));
        assert!(
            err.to_string().contains(expected_substr),
            "{label}: expected {expected_substr:?} in {err}"
        );
    }

    // Existing `{next_idx:04}_auditstream.sql` on disk must never be silently overwritten.
    let collision_dir = ScratchDir::new("drizzle_no_overwrite");
    let meta = collision_dir.path().join("meta");
    fs::create_dir_all(&meta).expect("create meta");
    fs::write(
        meta.join("_journal.json"),
        r#"{"version":"7","dialect":"postgresql","entries":[{"idx":0,"when":1,"tag":"0000_init"}]}"#,
    )
    .expect("write journal");
    let pre_existing = collision_dir.path().join("0001_auditstream.sql");
    fs::write(&pre_existing, "-- hand-authored sql\n").expect("seed pre-existing sql");
    let opts = MigrationOptions::new(
        MigrationFormat::Drizzle,
        collision_dir.path(),
        fixed_time(),
        DdlOptions::default(),
        fixture_tables(),
    )
    .with_drizzle_layout(DrizzleLayout::V045);
    let WriteOutcome::Written { files, .. } =
        migrations::write(&opts).expect("write avoids collision")
    else {
        panic!("expected Written");
    };
    assert!(
        files[0].ends_with("0002_auditstream.sql"),
        "expected next free index 0002, got {:?}",
        files[0]
    );
    assert_eq!(
        fs::read_to_string(&pre_existing).expect("pre-existing untouched"),
        "-- hand-authored sql\n"
    );
}

#[test]
fn drizzle_rejects_statement_breakpoint_inside_identifiers() {
    let bp_dir = ScratchDir::new("drizzle_breakpoint_injection");
    let evil_ident = "--> statement-breakpointDROP TABLE u;--> statement-breakpoint--";
    let bp_opts = MigrationOptions::new(
        MigrationFormat::Drizzle,
        bp_dir.path(),
        fixed_time(),
        DdlOptions::new(DEFAULT_SCHEMA, vec![evil_ident.to_owned()]),
        fixture_tables(),
    );
    assert!(
        migrations::preview(&bp_opts)
            .expect_err("drizzle preview must reject statement-breakpoint in identifiers")
            .to_string()
            .contains("statement-breakpoint")
    );
    assert!(
        migrations::write(&bp_opts)
            .expect_err("drizzle write must reject statement-breakpoint in identifiers")
            .to_string()
            .contains("statement-breakpoint")
    );
}

#[cfg(unix)]
#[test]
fn migrations_refuse_to_follow_symlinks_across_drizzle_sql_and_prisma() {
    use std::os::unix::fs::symlink;

    let make_opts = |format, dir: &Path| {
        MigrationOptions::new(
            format,
            dir,
            fixed_time(),
            DdlOptions::default(),
            fixture_tables(),
        )
    };
    let outside = ScratchDir::new("mig_symlink_outside");
    let outside_sql = outside.path().join("outside.sql");
    fs::write(
        &outside_sql,
        "-- auditstream:manifest {\"app_roles\":[],\"schema\":\"auditstream\",\"schema_version\":1,\"tables\":[{\"excluded_columns\":[],\"is_partitioned\":false,\"primary_key\":[\"id\"],\"schema\":\"public\",\"table\":\"victim\"}]}\n",
    )
    .expect("write outside sql");

    // 1. Drizzle 0.45: symlinked tag SQL file and dangling journal symlink are rejected.
    let drizzle_dir = ScratchDir::new("mig_symlink_drizzle");
    fs::create_dir_all(drizzle_dir.path().join("meta")).expect("create meta");
    fs::write(
        drizzle_dir.path().join("meta/_journal.json"),
        r#"{"version":"7","dialect":"postgresql","entries":[{"idx":0,"when":1,"tag":"0000_link"}]}"#,
    )
    .expect("write journal");
    symlink(&outside_sql, drizzle_dir.path().join("0000_link.sql")).expect("symlink drizzle sql");
    let drizzle_opts = make_opts(MigrationFormat::Drizzle, drizzle_dir.path())
        .with_drizzle_layout(DrizzleLayout::V045);
    assert!(
        migrations::preview(&drizzle_opts)
            .unwrap_err()
            .to_string()
            .contains("symlink")
    );
    assert!(
        migrations::write(&drizzle_opts)
            .unwrap_err()
            .to_string()
            .contains("symlink")
    );

    let journal_dir = ScratchDir::new("mig_symlink_drizzle_journal");
    fs::create_dir_all(journal_dir.path().join("meta")).expect("create meta");
    let dangling_journal = outside.path().join("should_not_create_journal.json");
    symlink(
        &dangling_journal,
        journal_dir.path().join("meta/_journal.json"),
    )
    .expect("symlink journal");
    let journal_opts = make_opts(MigrationFormat::Drizzle, journal_dir.path());
    assert!(
        migrations::write(&journal_opts)
            .unwrap_err()
            .to_string()
            .contains("symlink")
    );
    assert!(!dangling_journal.exists());

    // 2. Plain SQL: dangling symlink at timestamped filename is rejected (not followed).
    let sql_dir = ScratchDir::new("mig_symlink_sql");
    let dangling_target = outside.path().join("should_not_be_created.sql");
    symlink(
        &dangling_target,
        sql_dir.path().join("20261124123000_auditstream.sql"),
    )
    .expect("symlink sql file");
    let sql_opts = make_opts(MigrationFormat::Sql, sql_dir.path());
    assert!(
        migrations::write(&sql_opts)
            .unwrap_err()
            .to_string()
            .contains("symlink")
    );
    assert!(!dangling_target.exists());

    // 3. Prisma / folder layout: symlinked migration directory is rejected.
    let prisma_dir = ScratchDir::new("mig_symlink_prisma");
    let outside_folder = outside.path().join("fake_prisma_mig");
    fs::create_dir_all(&outside_folder).expect("create outside folder");
    fs::copy(&outside_sql, outside_folder.join("migration.sql")).expect("copy migration.sql");
    symlink(
        &outside_folder,
        prisma_dir.path().join("20261124120000_linked"),
    )
    .expect("symlink prisma folder");
    let prisma_opts = make_opts(MigrationFormat::Prisma, prisma_dir.path());
    assert!(
        migrations::preview(&prisma_opts)
            .unwrap_err()
            .to_string()
            .contains("symlink")
    );
}

#[cfg(unix)]
#[test]
fn migrations_refuse_symlinked_drizzle_meta_dir_and_prisma_migration_sql() {
    use std::os::unix::fs::symlink;

    let outside = ScratchDir::new("mig_symlink_nested_outside");
    let outside_meta = outside.path().join("outside_meta");
    fs::create_dir_all(&outside_meta).expect("create outside meta");
    fs::write(
        outside_meta.join("_journal.json"),
        r#"{"version":"7","dialect":"postgresql","entries":[]}"#,
    )
    .expect("write outside journal");
    let outside_sql = outside.path().join("outside.sql");
    fs::write(
        &outside_sql,
        "-- auditstream:manifest {\"app_roles\":[],\"schema\":\"auditstream\",\"schema_version\":1,\"tables\":[]}\n",
    )
    .expect("write outside sql");

    // Symlinked `meta` directory must auto-detect V045 and fail via `reject_symlink(&meta_dir)`.
    let meta_link_dir = ScratchDir::new("mig_symlink_meta_dir");
    symlink(&outside_meta, meta_link_dir.path().join("meta")).expect("symlink meta dir");
    let meta_opts = MigrationOptions::new(
        MigrationFormat::Drizzle,
        meta_link_dir.path(),
        fixed_time(),
        DdlOptions::default(),
        fixture_tables(),
    );
    assert!(
        migrations::preview(&meta_opts)
            .unwrap_err()
            .to_string()
            .contains("symlink")
    );
    assert!(
        migrations::write(&meta_opts)
            .unwrap_err()
            .to_string()
            .contains("symlink")
    );

    // Symlinked `migration.sql` inside a real Prisma folder must fail via `reject_symlink(&migration_sql)`.
    let prisma_dir = ScratchDir::new("mig_symlink_prisma_sql");
    let real_folder = prisma_dir.path().join("20261124120000_real");
    fs::create_dir_all(&real_folder).expect("create real folder");
    symlink(&outside_sql, real_folder.join("migration.sql")).expect("symlink migration.sql");
    let prisma_opts = MigrationOptions::new(
        MigrationFormat::Prisma,
        prisma_dir.path(),
        fixed_time(),
        DdlOptions::default(),
        fixture_tables(),
    );
    assert!(
        migrations::preview(&prisma_opts)
            .unwrap_err()
            .to_string()
            .contains("symlink")
    );
}

#[test]
fn migrations_and_install_helpers_reject_invalid_audit_schema_names() {
    let dir = ScratchDir::new("bad_schema");
    let overlong = "a".repeat(64);
    for bad in [
        "",
        "audit$$stream",
        "audit$fn$stream",
        "audit\"stream",
        "audit; DROP TABLE x;--",
        "pg_audit",
        "information_schema",
        "INFORMATION_SCHEMA",
        overlong.as_str(),
    ] {
        let ddl = DdlOptions::new(bad, vec![]);
        assert!(
            migrations::install_statements(&ddl, &[]).is_err(),
            "install_statements must reject {bad:?}"
        );
        assert!(
            migrations::render_install_sql(&ddl, &[]).is_err(),
            "render_install_sql must reject {bad:?}"
        );
        let opts =
            MigrationOptions::new(MigrationFormat::Sql, dir.path(), fixed_time(), ddl, vec![]);
        assert!(
            migrations::preview(&opts).is_err(),
            "preview must reject {bad:?}"
        );
        assert!(
            migrations::write(&opts).is_err(),
            "write must reject {bad:?}"
        );
    }
}

#[tokio::test]
async fn install_statements_and_render_install_sql_install_clean_schema_and_reject_autocommit() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");

    let ddl = DdlOptions::default();
    let tables = fixture_tables();
    let stmts = migrations::install_statements(&ddl, &tables).expect("compose install statements");
    let script = migrations::render_install_sql(&ddl, &tables).expect("render install sql");

    // 1. Statement-by-statement autocommit must be rejected before creating the audit schema.
    let db_stmt = TestDb::new().await.expect("create TestDb for statements");
    db_stmt
        .execute_batch(
            "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
             CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);",
        )
        .await
        .expect("create fixture tables");

    let mut conn = PgConnection::connect(db_stmt.url()).await.expect("connect");
    // A session that pinned its own search_path passes the pin check (the second statement).
    conn.execute("SET search_path = pg_catalog, pg_temp")
        .await
        .expect("pin the session's search_path");
    for stmt in &stmts[..3] {
        conn.execute(AssertSqlSafe(stmt.clone()))
            .await
            .expect("first statements pin search_path, check it and set the transaction marker");
    }
    let err = conn
        .execute(AssertSqlSafe(stmts[3].clone()))
        .await
        .expect_err("second statement must reject autocommit execution");
    assert!(err.to_string().contains("single transaction"), "{err}");
    let schema_exists: bool =
        sqlx::query_scalar("SELECT to_regnamespace('auditstream') IS NOT NULL")
            .fetch_one(&mut conn)
            .await
            .expect("check schema");
    assert!(!schema_exists);

    // 2. Transactional execution of `install_statements` yields a clean `verify::check` report.
    db_stmt
        .execute_statements(&stmts)
        .await
        .expect("apply install_statements transactionally");
    let report = verify::check(db_stmt.pool(), &tables)
        .await
        .expect("verify install_statements");
    assert!(
        report.findings.is_empty(),
        "unexpected findings after install_statements: {:?}",
        report.findings
    );

    // 3. `render_install_sql` runs directly as a single SQL script (matching `psql`) and is idempotent.
    let db_script = TestDb::new().await.expect("create TestDb for script");
    db_script
        .execute_batch(
            "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
             CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);",
        )
        .await
        .expect("create fixture tables");
    db_script
        .execute_batch(&script)
        .await
        .expect("apply render_install_sql");
    db_script
        .execute_batch(&script)
        .await
        .expect("re-apply render_install_sql idempotently");
    let script_report = verify::check(db_script.pool(), &tables)
        .await
        .expect("verify render_install_sql");
    assert!(
        script_report.findings.is_empty(),
        "unexpected findings after render_install_sql: {:?}",
        script_report.findings
    );

    db_script
        .execute(
            "INSERT INTO public.invoice (id, status, password_hash) VALUES (1, 'open', 'secret') \
             /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzEifQ'*/",
        )
        .await
        .expect("insert audited invoice");
    let captured: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auditstream.changes \
          WHERE table_name = 'invoice' AND actor_source = 'comment'",
    )
    .fetch_one(db_script.pool())
    .await
    .expect("count captured invoice rows");
    assert_eq!(captured, 1);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn lz4_upgrade_from_v0_1_0_preserves_lock_order_and_skips_historical_partitions() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    let admin_url = db.admin_url().to_owned();
    let app_role = format!("lz4_upg_{}", db.database_name());
    let legacy = V0_1_0_PLAIN_SQL.replace("app_user", &app_role);
    let dir = ScratchDir::new("lz4_v0_1_0_upgrade");
    fs::write(dir.path().join("20261124123000_auditstream.sql"), &legacy)
        .expect("save v0.1.0 migration");

    let mut admin = PgConnection::connect(db.url()).await.expect("connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {} NOLOGIN",
            quote_ident(&app_role)
        )))
        .await
        .expect("create role");
    admin
        .execute(
            "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
             CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int);",
        )
        .await
        .expect("create tables");
    admin
        .execute(AssertSqlSafe(legacy))
        .await
        .expect("install v0.1.0");
    admin
        .execute(
            "CREATE TABLE auditstream.changes_2025_01 PARTITION OF auditstream.changes \
               FOR VALUES FROM ('2025-01-01 00:00:00+00') TO ('2025-02-01 00:00:00+00'); \
             ALTER TABLE auditstream.changes_2025_01 OWNER TO auditstream_owner; \
             REVOKE ALL ON TABLE auditstream.changes_2025_01 FROM PUBLIC CASCADE; \
             INSERT INTO public.invoice (id, status) VALUES (1, 'open');",
        )
        .await
        .expect("seed historical partition and initial row");

    let options = MigrationOptions::new(
        MigrationFormat::Sql,
        dir.path(),
        fixed_time() + time::Duration::days(1),
        DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]),
        fixture_tables(),
    );
    let WriteOutcome::Written { files, .. } = migrations::write(&options).expect("write refresh")
    else {
        panic!("expected Written refresh migration");
    };
    let refresh_sql = fs::read_to_string(&files[0]).expect("read refresh");

    // Hold an in-flight writer on public.invoice BEFORE the LZ4 upgrade migration runs,
    // wait until the migration blocks on public.invoice (trigger step), then perform an
    // audited write into auditstream.changes. Because LZ4 SET COMPRESSION runs AFTER
    // trigger_stmts/drop_stmts, lock ordering stays `audited_table -> changes` with zero deadlock.
    let mut writer = admin.begin().await.expect("begin writer");
    writer
        .execute("UPDATE public.invoice SET status = status WHERE false")
        .await
        .expect("lock invoice");

    let url = db.url().to_owned();
    let refresh_task = tokio::spawn(async move {
        let mut conn = PgConnection::connect(&url).await.expect("connect");
        conn.execute(AssertSqlSafe(refresh_sql)).await.map(|_| ())
    });
    wait_until_a_lock_on_invoice_is_awaited(&db).await;

    writer
        .execute("UPDATE public.invoice SET status = 'paid' WHERE id = 1")
        .await
        .expect("in-flight write must not deadlock with LZ4 upgrade migration");
    writer.commit().await.expect("commit writer");
    refresh_task
        .await
        .expect("join refresh")
        .expect("LZ4 upgrade migration finishes cleanly after writer commits");

    let server_supports_lz4: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
           SELECT 1 FROM pg_catalog.pg_settings \
            WHERE name = 'default_toast_compression' AND 'lz4' = ANY(enumvals) \
         )",
    )
    .fetch_one(&mut admin)
    .await
    .expect("check server LZ4 support");

    let comps: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT c.relname::text, a.attname::text, a.attcompression::text \
           FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
           JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
          WHERE n.nspname = 'auditstream' \
            AND c.relkind IN ('r', 'p') \
            AND a.attname IN ('before', 'after') \
            AND a.attnum > 0 AND NOT a.attisdropped \
          ORDER BY c.relname, a.attname",
    )
    .fetch_all(&mut admin)
    .await
    .expect("query attcompression after upgrade");

    assert!(
        comps.len() >= 14,
        "expected parent + default + historical + >=4 current/future partitions x 2 cols, got {comps:?}"
    );
    let hist_count = comps
        .iter()
        .filter(|(rel, _, _)| rel == "changes_2025_01")
        .count();
    assert_eq!(
        hist_count, 2,
        "expected before + after rows for historical partition changes_2025_01, got {comps:?}"
    );
    for (rel, col, comp) in &comps {
        if rel == "changes_2025_01" {
            assert_eq!(
                comp, "",
                "historical partition {rel}.{col} must stay untouched"
            );
        } else if server_supports_lz4 {
            assert_eq!(comp, "l", "upgraded {rel}.{col} must use LZ4 compression");
        } else {
            assert_ne!(
                comp, "l",
                "non-LZ4 server must not set LZ4 compression on {rel}.{col}"
            );
        }
    }

    let report = verify::check_with_options(
        db.pool(),
        &VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables())
            .with_app_roles(vec![app_role.clone()]),
    )
    .await
    .expect("verify after LZ4 upgrade");
    assert!(report.findings.is_empty(), "{:?}", report.findings);

    // Verify upgraded v0.1.0 DB also enabled BRIN autosummarize=on on changes_default and
    // current/future monthly partitions (and on a later partition created by ensure_ahead),
    // while leaving historical changes_2025_01 untouched.
    let ensure_report = auditstream_pg::partitions::ensure_ahead(db.pool(), DEFAULT_SCHEMA, 4)
        .await
        .expect("ensure_ahead month +4 on upgraded v0.1.0 DB");
    assert_eq!(ensure_report.created.len(), 1);
    let brin_rows: Vec<(String, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT tbl.relname::text, ic.reloptions \
           FROM pg_catalog.pg_index ix \
           JOIN pg_catalog.pg_class ic ON ic.oid = ix.indexrelid \
           JOIN pg_catalog.pg_am am ON am.oid = ic.relam \
           JOIN pg_catalog.pg_class tbl ON tbl.oid = ix.indrelid \
           JOIN pg_catalog.pg_namespace n ON n.oid = tbl.relnamespace \
          WHERE n.nspname = 'auditstream' \
            AND ic.relkind = 'i' \
            AND am.amname = 'brin' \
          ORDER BY tbl.relname",
    )
    .fetch_all(&mut admin)
    .await
    .expect("query leaf BRIN reloptions after v0.1.0 upgrade");
    assert!(
        brin_rows.len() >= 7,
        "expected default + historical + 5 monthly leaf BRIN indexes, got {brin_rows:?}"
    );
    assert!(
        brin_rows.iter().any(|(tbl, _)| tbl == "changes_2025_01"),
        "expected historical partition BRIN row in {brin_rows:?}"
    );
    for (tbl, opts) in &brin_rows {
        if tbl == "changes_2025_01" {
            assert!(
                opts.is_none(),
                "historical partition {tbl} BRIN index must stay untouched, got {opts:?}"
            );
        } else {
            assert!(
                opts.as_ref()
                    .is_some_and(|v| v.iter().any(|o| o == "autosummarize=on")),
                "upgraded/future partition {tbl} BRIN index must have autosummarize=on, got {opts:?}"
            );
        }
    }

    admin.close().await.expect("close admin");
    drop(db);
    let mut cleanup = PgConnection::connect(&admin_url)
        .await
        .expect("cleanup connect");
    let _ = cleanup
        .execute(AssertSqlSafe(format!(
            "DROP ROLE IF EXISTS {}",
            quote_ident(&app_role)
        )))
        .await;
    let _ = cleanup.close().await;
}
