//! Per-database and configurable owner roles for the history schema (issue #203).
//!
//! Every test creates its own databases and roles. A stand-in replaces the v0.1 role name
//! `auditstream_owner` so these tests never alter the role other suites share on the server.

use std::collections::HashSet;

use auditstream_pg::ddl::{self, DEFAULT_SCHEMA, DdlOptions, quote_ident, quote_literal};
use auditstream_pg::migrations;
use auditstream_pg::triggers::{self, TableTriggerSpec, TriggerOptions};
use auditstream_pg::verify::{self, FindingKind, VerifyOptions};
use auditstream_testkit::TestDb;
use sqlx::postgres::PgConnection;
use sqlx::{AssertSqlSafe, Connection, Executor};
use uuid::Uuid;

const V0_1_0_PLAIN_SQL: &str = include_str!("fixtures/v0.1.0/plain_sql.sql");

fn t_table() -> TableTriggerSpec {
    TableTriggerSpec::new("public", "t", vec!["id".to_owned()], Vec::new())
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

/// Returns `url` with its database path replaced by `database`, keeping credentials and query.
fn url_for_database(url: &str, database: &str) -> String {
    let (base, query) = url
        .split_once('?')
        .map_or((url, None), |(b, q)| (b, Some(q)));
    let (prefix, _) = base.rsplit_once('/').expect("URL has a database path");
    match query {
        Some(query) => format!("{prefix}/{database}?{query}"),
        None => format!("{prefix}/{database}"),
    }
}

async fn server_version_num(db: &TestDb) -> i64 {
    db.query_scalar_i64("SELECT pg_catalog.current_setting('server_version_num')::bigint")
        .await
        .expect("server_version_num")
}

async fn install(db: &TestDb, ddl: &DdlOptions) -> Result<(), auditstream_testkit::Error> {
    db.execute("CREATE TABLE IF NOT EXISTS public.t (id int PRIMARY KEY, v text)")
        .await?;
    let stmts = migrations::install_statements(ddl, &[t_table()]).expect("install statements");
    db.execute_statements(&stmts).await
}

async fn schema_owner(db: &TestDb) -> String {
    db.query_scalar_string(
        "SELECT pg_catalog.pg_get_userbyid(nspowner)::text \
           FROM pg_catalog.pg_namespace WHERE nspname = 'auditstream'",
    )
    .await
    .expect("audit schema owner")
}

/// Number of objects `role` owns in the database `db` is connected to.
async fn owned_objects_here(db: &TestDb, role: &str) -> i64 {
    db.query_scalar_i64(&format!(
        "SELECT count(*) FROM pg_catalog.pg_shdepend s \
          WHERE s.refclassid = 'pg_catalog.pg_authid'::pg_catalog.regclass \
            AND s.refobjid = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = {}) \
            AND s.deptype = 'o' \
            AND s.dbid = (SELECT oid FROM pg_catalog.pg_database \
                           WHERE datname = pg_catalog.current_database())",
        quote_literal(role)
    ))
    .await
    .expect("count owned objects")
}

fn sqlstate(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .map(std::borrow::Cow::into_owned)
}

#[tokio::test]
async fn an_explicit_owner_role_owns_every_history_object_and_verifies_clean() {
    let mut db = TestDb::new().await.expect("database");
    let owner = format!("custom_owner_{}", Uuid::new_v4().simple());
    db.track_role(&owner);
    db.execute("CREATE TABLE public.t (id int PRIMARY KEY, v text)")
        .await
        .expect("table");

    let ddl = DdlOptions::default().with_owner_role(&owner);
    let stmts = migrations::install_statements(&ddl, &[t_table()]).expect("statements");
    db.execute_statements(&stmts).await.expect("install");
    let foreign_owned = db
        .query_scalar_i64(&format!(
            "SELECT count(*) FROM ( \
               SELECT nspowner AS owner FROM pg_catalog.pg_namespace WHERE nspname = 'auditstream' \
               UNION ALL SELECT relowner FROM pg_catalog.pg_class \
                WHERE relnamespace = 'auditstream'::pg_catalog.regnamespace \
               UNION ALL SELECT proowner FROM pg_catalog.pg_proc \
                WHERE pronamespace = 'auditstream'::pg_catalog.regnamespace \
             ) o WHERE o.owner <> {}::pg_catalog.regrole",
            quote_literal(&owner)
        ))
        .await
        .expect("owners");
    assert_eq!(foreign_owned, 0, "the configured role owns every object");

    let trigger_stmts = triggers::generate(
        &TriggerOptions::new(DEFAULT_SCHEMA, vec![t_table()]).with_owner_role(&owner),
    );
    db.execute_statements(&trigger_stmts)
        .await
        .expect("standalone trigger statements reuse the configured role");
    let report = verify::check_with_options(
        db.pool(),
        &VerifyOptions::new(DEFAULT_SCHEMA, vec![t_table()]).with_owner_role(&owner),
    )
    .await
    .expect("verify");
    assert!(report.findings.is_empty(), "{:?}", report.findings);

    let too_long = "o".repeat(64);
    for bad in [
        "",
        "Owner",
        "1owner",
        "owner-role",
        "pg_owner",
        "public",
        too_long.as_str(),
    ] {
        assert!(
            migrations::install_statements(&DdlOptions::default().with_owner_role(bad), &[])
                .is_err(),
            "{bad:?} must be rejected"
        );
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn upgrade_moves_a_shared_v0_1_owner_to_the_databases_owner_role_without_losing_history() {
    let mut db_a = TestDb::non_superuser().await.expect("database A");
    let db_b = TestDb::non_superuser().await.expect("database B");
    let migrator_a = db_a.role_name().expect("migrator A").to_owned();
    let migrator_b = db_b.role_name().expect("migrator B").to_owned();
    let version = server_version_num(&db_a).await;

    // Stand-ins for `auditstream_owner` and `app_user`, unique to this test.
    let suffix = Uuid::new_v4().simple().to_string();
    let legacy = format!("legacy_owner_{suffix}");
    let app_role = format!("legacy_app_{suffix}");
    let owner_a = ddl::default_owner_role(db_a.database_name());
    let v0_1 = V0_1_0_PLAIN_SQL
        .replace(ddl::V0_1_OWNER_ROLE, &legacy)
        .replace("app_user", &app_role);
    let mut admin = PgConnection::connect(db_a.admin_url())
        .await
        .expect("admin connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {} NOLOGIN",
            quote_ident(&app_role)
        )))
        .await
        .expect("create app role");
    // db_a is dropped last, so these roles outlive both databases.
    db_a.track_role(&app_role);
    db_a.track_role(&legacy);

    let tables = "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
                  CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int)";
    db_a.execute_batch(tables).await.expect("tables in A");
    db_b.execute_batch(tables).await.expect("tables in B");
    db_a.execute_batch(&v0_1)
        .await
        .expect("v0.1.0 install in A");
    if version >= 160_000 {
        // On PostgreSQL 16+, a second database installs v0.1 only after this superuser grant.
        admin
            .execute(AssertSqlSafe(format!(
                "GRANT {} TO {} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE",
                quote_ident(&legacy),
                quote_ident(&migrator_b)
            )))
            .await
            .expect("superuser grants ADMIN to migrator B");
    }
    db_b.execute_batch(&v0_1)
        .await
        .expect("v0.1.0 install in B");
    for db in [&db_a, &db_b] {
        db.execute("INSERT INTO public.invoice (id, status) VALUES (1, 'open')")
            .await
            .expect("history before the upgrade");
    }

    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]);
    let upgrade = migrations::install_statements(&ddl, &fixture_tables()).expect("statements");
    db_a.execute_statements(&upgrade)
        .await
        .expect("migrator A upgrades database A");
    assert_eq!(schema_owner(&db_a).await, owner_a);
    assert_eq!(
        owned_objects_here(&db_a, &legacy).await,
        0,
        "nothing left on the old role in A"
    );
    assert!(
        owned_objects_here(&db_b, &legacy).await > 0,
        "B keeps using the old role"
    );

    db_a.execute_statements(&upgrade)
        .await
        .expect("the upgrade is idempotent");
    assert_eq!(schema_owner(&db_a).await, owner_a);

    for db in [&db_a, &db_b] {
        db.execute("UPDATE public.invoice SET status = 'paid' WHERE id = 1")
            .await
            .expect("capture still works after the upgrade");
    }
    let superuser_url_a = url_for_database(db_a.admin_url(), db_a.database_name());
    let mut su_a = PgConnection::connect(&superuser_url_a)
        .await
        .expect("superuser in A");
    let ops: Vec<String> = sqlx::query_scalar("SELECT op FROM auditstream.changes ORDER BY id")
        .fetch_all(&mut su_a)
        .await
        .expect("history in A");
    assert_eq!(ops, ["INSERT", "UPDATE"], "the upgrade keeps every row");

    // The previous owner role has no privileges on A's history after the upgrade.
    let err = su_a
        .execute(AssertSqlSafe(format!(
            "BEGIN; SET LOCAL ROLE {}; DELETE FROM auditstream.changes; COMMIT;",
            quote_ident(&legacy)
        )))
        .await
        .expect_err("the old role must not modify A's history");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    su_a.execute("ROLLBACK").await.expect("rollback");

    // The upgrade leaves no INHERIT or SET membership behind for migrator A.
    let leftover = db_a
        .query_scalar_i64(&format!(
            "SELECT count(*) FROM pg_catalog.pg_auth_members m \
              WHERE m.member = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = {}) \
                AND m.roleid IN (SELECT oid FROM pg_catalog.pg_roles WHERE rolname IN ({}, {})) \
                AND {}",
            quote_literal(&migrator_a),
            quote_literal(&legacy),
            quote_literal(&owner_a),
            if version >= 160_000 {
                "(m.inherit_option OR m.set_option)"
            } else {
                "true"
            }
        ))
        .await
        .expect("leftover memberships");
    assert_eq!(leftover, 0, "no elevated membership survives the upgrade");

    let su_pool_a = auditstream_pg::connect(&superuser_url_a)
        .await
        .expect("superuser pool in A");
    let report = verify::check_with_options(
        &su_pool_a,
        &VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables())
            .with_app_roles(vec![app_role.clone()]),
    )
    .await
    .expect("verify A");
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    su_pool_a.close().await;
    su_a.close().await.expect("close");
    admin.close().await.expect("close admin");
}

#[tokio::test]
async fn createrole_migrators_of_two_databases_install_and_cannot_reach_each_other() {
    let db_a = TestDb::non_superuser().await.expect("database A");
    let db_b = TestDb::non_superuser().await.expect("database B");
    let migrator_b = db_b.role_name().expect("migrator B").to_owned();

    // B installs first, then A runs its own migration without superuser help.
    install(&db_b, &DdlOptions::default())
        .await
        .expect("migrator B installs in database B");
    install(&db_a, &DdlOptions::default())
        .await
        .expect("migrator A installs in database A without superuser help");
    let owner_a = schema_owner(&db_a).await;
    let owner_b = schema_owner(&db_b).await;
    assert_ne!(owner_a, owner_b, "each database needs its own owner role");

    let b_memberships_in_owner_a = db_a
        .query_scalar_i64(&format!(
            "SELECT count(*) FROM pg_catalog.pg_auth_members m \
              WHERE m.roleid = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = {}) \
                AND m.member = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = {})",
            quote_literal(&owner_a),
            quote_literal(&migrator_b)
        ))
        .await
        .expect("memberships");
    assert_eq!(
        b_memberships_in_owner_a, 0,
        "B holds no membership in A's owner role"
    );

    db_a.execute("INSERT INTO public.t VALUES (1, 'x')")
        .await
        .expect("audited write in A");

    // On PostgreSQL 16+, B's migration role cannot act as A's owner role.
    if server_version_num(&db_a).await >= 160_000 {
        let mut b_in_a = PgConnection::connect(&url_for_database(db_b.url(), db_a.database_name()))
            .await
            .expect("migrator B connects to database A");
        let err = b_in_a
            .execute(AssertSqlSafe(format!(
                "BEGIN; \
                 GRANT {owner} TO {b} WITH INHERIT FALSE, SET TRUE; \
                 SET LOCAL ROLE {owner}; \
                 ROLLBACK;",
                owner = quote_ident(&owner_a),
                b = quote_ident(&migrator_b),
            )))
            .await
            .expect_err("B's migration role must not act as A's owner role");
        assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
        b_in_a.close().await.expect("close");
    }
    let mut su_a = PgConnection::connect(&url_for_database(db_a.admin_url(), db_a.database_name()))
        .await
        .expect("superuser in A");
    let actors: Vec<Option<String>> =
        sqlx::query_scalar("SELECT actor::text FROM auditstream.changes ORDER BY id")
            .fetch_all(&mut su_a)
            .await
            .expect("history in A");
    assert_eq!(actors, [None], "A's history is unchanged");
    su_a.close().await.expect("close");
}

#[tokio::test]
async fn default_owner_role_matches_its_sql_form_for_unusual_database_names() {
    let db = TestDb::new().await.expect("database");
    let long_ascii = "Tenant_".repeat(9);
    let long_unicode = "Ä".repeat(31);
    let names = [
        "postgres",
        "gx_a",
        "GX_A",
        "Gx A",
        "tenant-42.prod",
        "über_db",
        "\"quoted\" name's $$",
        long_ascii.as_str(),
        long_unicode.as_str(),
    ];
    let mut seen = HashSet::new();
    for name in names {
        let from_sql = ddl::default_owner_role_on_server(db.pool(), name)
            .await
            .expect("derive in SQL");
        let from_rust = ddl::default_owner_role(name);
        assert_eq!(from_sql, from_rust, "{name:?}");
        assert!(from_rust.len() <= ddl::MAX_IDENTIFIER_BYTES, "{from_rust}");
        ddl::validate_owner_role_name(&from_rust).expect("derived names need no quoting");
        assert!(seen.insert(from_rust), "{name:?} must not collide");
    }
    assert_eq!(
        ddl::default_owner_role("gx_a"),
        "auditstream_owner_gx_a_17dd11be5f14"
    );

    install(&db, &DdlOptions::default()).await.expect("install");
    assert_eq!(
        schema_owner(&db).await,
        ddl::default_owner_role(db.database_name())
    );
}

#[tokio::test]
async fn an_owner_role_that_owns_objects_in_another_database_is_refused() {
    let mut db_a = TestDb::new().await.expect("database A");
    let db_b = TestDb::new().await.expect("database B");
    let shared = format!("shared_owner_{}", Uuid::new_v4().simple());
    db_a.track_role(&shared);
    let ddl = DdlOptions::default().with_owner_role(&shared);

    install(&db_b, &ddl)
        .await
        .expect("B installs with an explicit owner role");
    let report = verify::check_with_options(
        db_b.pool(),
        &VerifyOptions::new(DEFAULT_SCHEMA, vec![t_table()]).with_owner_role(&shared),
    )
    .await
    .expect("verify B");
    assert!(report.findings.is_empty(), "{:?}", report.findings);

    let err = install(&db_a, &ddl)
        .await
        .expect_err("A must not reuse an owner role that serves database B");
    let pg_err = pg_error(&err);
    assert!(
        pg_err
            .message()
            .contains("already owns objects in database")
            && pg_err.message().contains(db_b.database_name()),
        "{}",
        pg_err.message()
    );
    let hint = pg_err.hint().expect("hint");
    assert!(
        hint.contains(db_b.database_name()) && hint.contains("copy of this database"),
        "{hint}"
    );
}

/// The PostgreSQL error behind a failed install.
fn pg_error(err: &auditstream_testkit::Error) -> &sqlx::postgres::PgDatabaseError {
    let auditstream_testkit::Error::Sqlx(sqlx_err) = err else {
        panic!("unexpected error: {err}");
    };
    sqlx_err
        .as_database_error()
        .and_then(|e| e.try_downcast_ref::<sqlx::postgres::PgDatabaseError>())
        .unwrap_or_else(|| panic!("not a PostgreSQL error: {sqlx_err}"))
}

async fn audit_schema_exists(db: &TestDb) -> bool {
    db.query_scalar_i64(
        "SELECT count(*) FROM pg_catalog.pg_namespace WHERE nspname = 'auditstream'",
    )
    .await
    .expect("audit schema lookup")
        > 0
}

/// Creates `creator` as a `CREATEROLE` role and, acting as it, the owner role name `owner`
/// (with `extra` appended to `CREATE ROLE`) followed by `then` (run as `creator`).
async fn create_owner_role_as(
    admin: &mut PgConnection,
    creator: &str,
    owner: &str,
    extra: &str,
    then: &str,
) {
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {s} CREATEROLE; SET ROLE {s}; CREATE ROLE {o} {extra}; {then} RESET ROLE;",
            s = quote_ident(creator),
            o = quote_ident(owner),
        )))
        .await
        .expect("another CREATEROLE role takes the owner role name first");
}

#[tokio::test]
async fn an_owner_role_created_by_another_role_is_not_adopted() {
    let mut db = TestDb::non_superuser().await.expect("database");
    if server_version_num(&db).await < 160_000 {
        // PostgreSQL 15 records no membership for a role's creator.
        return;
    }
    let migrator = db.role_name().expect("migrator").to_owned();
    let owner = ddl::default_owner_role(db.database_name());
    let creator = format!("creator_{}", Uuid::new_v4().simple());
    db.track_role(&creator);
    let mut admin = PgConnection::connect(db.admin_url())
        .await
        .expect("admin connect");
    create_owner_role_as(&mut admin, &creator, &owner, "NOLOGIN", "").await;

    let err = install(&db, &DdlOptions::default())
        .await
        .expect_err("the creator of the owner role keeps ADMIN OPTION on it");
    let pg_err = pg_error(&err);
    assert_eq!(pg_err.code(), "42501");
    assert!(
        pg_err.message().contains(&format!(
            "other roles hold memberships in it: {creator} (ADMIN)"
        )),
        "{}",
        pg_err.message()
    );
    let hint = pg_err.hint().expect("actionable hint");
    for needle in [
        format!("REVOKE {owner} FROM {creator} CASCADE"),
        format!("GRANT {owner} TO {migrator} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE"),
        "capture.migrator_roles".to_owned(),
        "capture.owner_role".to_owned(),
    ] {
        assert!(hint.contains(&needle), "{needle}: {hint}");
    }
    assert!(!audit_schema_exists(&db).await, "nothing was installed");

    // Follow the hint as a superuser.
    admin
        .execute(AssertSqlSafe(format!(
            "REVOKE {o} FROM {s} CASCADE; GRANT {o} TO {m} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE",
            o = quote_ident(&owner),
            s = quote_ident(&creator),
            m = quote_ident(&migrator),
        )))
        .await
        .expect("follow the hint");
    install(&db, &DdlOptions::default())
        .await
        .expect("the install succeeds once only the migrator holds ADMIN OPTION");
    let su_pool = auditstream_pg::connect(&url_for_database(db.admin_url(), db.database_name()))
        .await
        .expect("superuser pool");
    let report = verify::check_with_options(
        &su_pool,
        &VerifyOptions::new(DEFAULT_SCHEMA, vec![t_table()]),
    )
    .await
    .expect("verify");
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    su_pool.close().await;
    admin.close().await.expect("close admin");
}

#[tokio::test]
async fn an_owner_role_whose_creator_granted_admin_to_the_migrator_is_not_adopted() {
    let mut db = TestDb::non_superuser().await.expect("database");
    if server_version_num(&db).await < 160_000 {
        return;
    }
    let migrator = db.role_name().expect("migrator").to_owned();
    let owner = ddl::default_owner_role(db.database_name());
    let creator = format!("creator_{}", Uuid::new_v4().simple());
    db.track_role(&creator);
    let mut admin = PgConnection::connect(db.admin_url())
        .await
        .expect("admin connect");
    // The creating role hands ADMIN OPTION to the migration role so the install would succeed,
    // and keeps its own.
    create_owner_role_as(
        &mut admin,
        &creator,
        &owner,
        "NOLOGIN",
        &format!(
            "GRANT {} TO {} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE;",
            quote_ident(&owner),
            quote_ident(&migrator)
        ),
    )
    .await;

    let err = install(&db, &DdlOptions::default())
        .await
        .expect_err("the creating role still holds ADMIN OPTION");
    let pg_err = pg_error(&err);
    assert_eq!(pg_err.code(), "42501");
    assert!(pg_err.message().contains(&creator), "{}", pg_err.message());
    assert!(!audit_schema_exists(&db).await, "nothing was installed");

    // Trusting the creating role explicitly lets the install proceed.
    install(
        &db,
        &DdlOptions::default().with_migrator_roles(vec![creator.clone()]),
    )
    .await
    .expect("a role listed as a trusted migration role may hold memberships");
    admin.close().await.expect("close admin");
}

#[tokio::test]
async fn an_owner_role_with_login_is_not_adopted() {
    let mut db = TestDb::non_superuser().await.expect("database");
    let owner = ddl::default_owner_role(db.database_name());
    let creator = format!("creator_{}", Uuid::new_v4().simple());
    db.track_role(&creator);
    let mut admin = PgConnection::connect(db.admin_url())
        .await
        .expect("admin connect");
    create_owner_role_as(
        &mut admin,
        &creator,
        &owner,
        "LOGIN PASSWORD 'owner-login'",
        "",
    )
    .await;
    if server_version_num(&db).await >= 160_000 {
        // Only the LOGIN attribute should stop this install.
        admin
            .execute(AssertSqlSafe(format!(
                "REVOKE {o} FROM {s} CASCADE; GRANT {o} TO {m} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE",
                o = quote_ident(&owner),
                s = quote_ident(&creator),
                m = quote_ident(db.role_name().expect("migrator")),
            )))
            .await
            .expect("leave only the migrator as a member");
    }

    let err = install(&db, &DdlOptions::default())
        .await
        .expect_err("a LOGIN role must not own the history");
    let pg_err = pg_error(&err);
    assert_eq!(pg_err.code(), "42501");
    assert!(
        pg_err
            .message()
            .contains("already exists with attribute(s) LOGIN"),
        "{}",
        pg_err.message()
    );
    assert!(!audit_schema_exists(&db).await, "nothing was installed");
    admin.close().await.expect("close admin");
}

#[tokio::test]
async fn an_owner_role_that_owns_objects_in_this_database_is_not_adopted() {
    let db = TestDb::new().await.expect("database");
    let mut owner_db = db;
    let owner = format!("preowned_{}", Uuid::new_v4().simple());
    owner_db.track_role(&owner);
    owner_db
        .execute_batch(&format!(
            "CREATE ROLE {o} NOLOGIN; \
             CREATE FUNCTION public.existing_helper() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT 1'; \
             ALTER FUNCTION public.existing_helper() OWNER TO {o}",
            o = quote_ident(&owner)
        ))
        .await
        .expect("a role that owns a function in this database");

    let err = install(&owner_db, &DdlOptions::default().with_owner_role(&owner))
        .await
        .expect_err("the owner role must own nothing but the audit schema");
    let pg_err = pg_error(&err);
    assert_eq!(pg_err.code(), "42501");
    assert!(
        pg_err
            .message()
            .contains("already owns objects in this database: function public.existing_helper()"),
        "{}",
        pg_err.message()
    );
    assert!(
        !audit_schema_exists(&owner_db).await,
        "nothing was installed"
    );

    owner_db
        .execute("DROP FUNCTION public.existing_helper()")
        .await
        .expect("drop the existing function");
    install(&owner_db, &DdlOptions::default().with_owner_role(&owner))
        .await
        .expect("an empty NOLOGIN role without members is adopted");
    install(&owner_db, &DdlOptions::default().with_owner_role(&owner))
        .await
        .expect("re-runs in the same database are not adoptions");
}

#[tokio::test]
async fn a_superuser_created_owner_role_needs_admin_option_for_the_migrator() {
    let mut db = TestDb::non_superuser().await.expect("database");
    let migrator = db.role_name().expect("migrator").to_owned();
    let owner = ddl::default_owner_role(db.database_name());
    db.track_role(&owner);
    let mut admin = PgConnection::connect(db.admin_url())
        .await
        .expect("admin connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {} NOLOGIN",
            quote_ident(&owner)
        )))
        .await
        .expect("a superuser creates the owner role in advance");

    if server_version_num(&db).await >= 160_000 {
        let err = install(&db, &DdlOptions::default())
            .await
            .expect_err("the migrator holds no ADMIN OPTION on the existing role");
        let pg_err = pg_error(&err);
        assert_eq!(pg_err.code(), "42501");
        assert!(
            pg_err.message().contains("holds no ADMIN OPTION"),
            "{}",
            pg_err.message()
        );
        let hint = pg_err.hint().expect("actionable hint");
        assert!(
            hint.contains(&format!(
                "Have a superuser run GRANT {owner} TO {migrator} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE"
            )),
            "{hint}"
        );
        admin
            .execute(AssertSqlSafe(format!(
                "GRANT {} TO {} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE",
                quote_ident(&owner),
                quote_ident(&migrator)
            )))
            .await
            .expect("follow the hint");
    }
    install(&db, &DdlOptions::default())
        .await
        .expect("the install adopts a role whose only member is the migrator");
    admin.close().await.expect("close admin");
}

#[tokio::test]
async fn concurrent_installs_in_two_databases_cannot_both_adopt_one_owner_role() {
    let mut db_a = TestDb::new().await.expect("database A");
    let db_b = TestDb::new().await.expect("database B");
    let shared = format!("shared_owner_{}", Uuid::new_v4().simple());
    db_a.track_role(&shared);
    db_a.execute(&format!("CREATE ROLE {} NOLOGIN", quote_ident(&shared)))
        .await
        .expect("an existing, unused owner role");
    for db in [&db_a, &db_b] {
        db.execute("CREATE TABLE public.t (id int PRIMARY KEY, v text)")
            .await
            .expect("table");
    }
    let stmts = migrations::install_statements(
        &DdlOptions::default().with_owner_role(&shared),
        &[t_table()],
    )
    .expect("statements");

    // A runs its whole migration, including the final checks, and has not committed yet.
    let mut conn_a = PgConnection::connect(db_a.url()).await.expect("connect A");
    let mut tx_a = conn_a.begin().await.expect("begin A");
    for stmt in &stmts {
        tx_a.execute(AssertSqlSafe(stmt.as_str()))
            .await
            .expect("A's migration runs");
    }

    // B passes the checks that run before it creates anything, because A has not committed.
    let url_b = db_b.url().to_owned();
    let stmts_b = stmts.clone();
    let b = tokio::spawn(async move {
        let mut conn_b = PgConnection::connect(&url_b).await.expect("connect B");
        let mut tx_b = conn_b.begin().await.expect("begin B");
        for stmt in &stmts_b {
            tx_b.execute(AssertSqlSafe(stmt.as_str())).await?;
        }
        tx_b.commit().await
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!b.is_finished(), "B waits for A at the final check");
    tx_a.commit().await.expect("A commits");

    let err = b
        .await
        .expect("join B")
        .expect_err("B must not share the owner role with A");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    assert!(
        err.to_string().contains("already owns objects in database")
            && err.to_string().contains(db_a.database_name()),
        "{err}"
    );
    assert!(!audit_schema_exists(&db_b).await, "B rolled back");
    assert_eq!(schema_owner(&db_a).await, shared);
    conn_a.close().await.expect("close A");
}

#[tokio::test]
async fn verify_reports_owner_role_admins_that_are_not_trusted_migration_roles() {
    let db = TestDb::non_superuser().await.expect("database");
    let migrator = db.role_name().expect("migrator").to_owned();
    install(&db, &DdlOptions::default()).await.expect("install");
    let owner = schema_owner(&db).await;
    let version = server_version_num(&db).await;

    // Cluster-wide role changes stay uncommitted and are rolled back at the end.
    let mut su = PgConnection::connect(&url_for_database(db.admin_url(), db.database_name()))
        .await
        .expect("superuser connect");
    let mut tx = su.begin().await.expect("begin");
    let foreign = format!("foreign_migrator_{}", Uuid::new_v4().simple());
    let admin_only = if version >= 160_000 {
        "WITH ADMIN TRUE, INHERIT FALSE, SET FALSE"
    } else {
        "WITH ADMIN OPTION"
    };
    tx.execute(AssertSqlSafe(format!(
        "CREATE ROLE {f} LOGIN CREATEROLE; GRANT {o} TO {f} {admin_only}",
        f = quote_ident(&foreign),
        o = quote_ident(&owner),
    )))
    .await
    .expect("a migration role of another database gets ADMIN on this owner role");

    let options = VerifyOptions::new(DEFAULT_SCHEMA, vec![t_table()]);
    // Membership entries read `<role> (<options>)`; the advice text names roles differently.
    let reported = |report: &verify::VerifyReport, role: &str| {
        report.findings.iter().any(|f| {
            f.kind == FindingKind::UnsafePrivileges
                && f.object == owner
                && f.detail.contains(&format!("{role} ("))
        })
    };
    let by_default = verify::check_in_transaction(&mut tx, &options)
        .await
        .expect("verify");
    assert!(reported(&by_default, &foreign), "{:?}", by_default.findings);
    assert!(
        !reported(&by_default, &migrator),
        "the database owner is trusted by default: {:?}",
        by_default.findings
    );

    if version >= 160_000 {
        let both = options
            .clone()
            .with_migrator_roles(vec![migrator.clone(), foreign.clone()]);
        let listed = verify::check_in_transaction(&mut tx, &both)
            .await
            .expect("verify");
        assert!(listed.findings.is_empty(), "{:?}", listed.findings);

        let only_foreign = options.with_migrator_roles(vec![foreign.clone()]);
        let replaced = verify::check_in_transaction(&mut tx, &only_foreign)
            .await
            .expect("verify");
        assert!(
            reported(&replaced, &migrator) && !reported(&replaced, &foreign),
            "a configured list replaces the default: {:?}",
            replaced.findings
        );
    }
    tx.rollback().await.expect("rollback");
    su.close().await.expect("close");
}

#[tokio::test]
async fn verify_reports_an_owner_role_that_owns_objects_in_another_database() {
    let mut db_a = TestDb::new().await.expect("database A");
    let db_b = TestDb::new().await.expect("database B");
    let suffix = Uuid::new_v4().simple().to_string();
    let shared = format!("legacy_owner_{suffix}");
    let app_role = format!("legacy_app_{suffix}");
    db_a.execute(&format!("CREATE ROLE {} NOLOGIN", quote_ident(&app_role)))
        .await
        .expect("app role");
    db_a.track_role(&app_role);
    db_a.track_role(&shared);
    let v0_1 = V0_1_0_PLAIN_SQL
        .replace(ddl::V0_1_OWNER_ROLE, &shared)
        .replace("app_user", &app_role);
    for db in [&db_a, &db_b] {
        db.execute_batch(
            "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
             CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int)",
        )
        .await
        .expect("tables");
        db.execute_batch(&v0_1).await.expect("v0.1.0 install");
    }

    let report = verify::check_with_options(
        db_a.pool(),
        &VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables()).with_owner_role(&shared),
    )
    .await
    .expect("verify A");
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::UnsafePrivileges
                && f.detail.contains("also owns objects in database")
                && f.detail.contains(db_b.database_name())
        }),
        "{:?}",
        report.findings
    );
}

/// Installs the v0.1.0 migration in `db` with `legacy` standing in for `auditstream_owner` and
/// `app_role` for `app_user`.
async fn install_v0_1(db: &TestDb, legacy: &str, app_role: &str) {
    db.execute_batch(
        "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
         CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int)",
    )
    .await
    .expect("tables");
    let v0_1 = V0_1_0_PLAIN_SQL
        .replace(ddl::V0_1_OWNER_ROLE, legacy)
        .replace("app_user", app_role);
    db.execute_batch(&v0_1).await.expect("v0.1.0 install");
}

/// Returns `url` connecting as `role` with `password` instead of its own credentials.
fn url_as_role(url: &str, role: &str, password: &str) -> String {
    let (scheme, rest) = url.split_once("://").expect("URL scheme");
    let (_, host_and_db) = rest.split_once('@').expect("URL credentials");
    format!("{scheme}://{role}:{password}@{host_and_db}")
}

#[tokio::test]
async fn verify_warns_about_roles_that_reach_the_owner_role_through_a_trusted_migrator() {
    let db = TestDb::non_superuser().await.expect("database");
    if server_version_num(&db).await < 160_000 {
        // PostgreSQL 15 lets every CREATEROLE role act as any non-superuser role anyway.
        return;
    }
    let migrator = db.role_name().expect("migrator").to_owned();
    install(&db, &DdlOptions::default()).await.expect("install");
    let owner = schema_owner(&db).await;

    let mut su = PgConnection::connect(&url_for_database(db.admin_url(), db.database_name()))
        .await
        .expect("superuser connect");
    let suffix = Uuid::new_v4().simple().to_string();
    let creator = format!("role_creator_{suffix}");
    let deployer = format!("deployer_{suffix}");
    let options = VerifyOptions::new(DEFAULT_SCHEMA, vec![t_table()]);

    // A CREATEROLE role holding ADMIN OPTION on the trusted migrator, such as the role that
    // created it, can grant itself the migrator and use its ADMIN OPTION on the owner role.
    let mut tx = su.begin().await.expect("begin");
    tx.execute(AssertSqlSafe(format!(
        "CREATE ROLE {c} LOGIN CREATEROLE; GRANT {m} TO {c} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE",
        c = quote_ident(&creator),
        m = quote_ident(&migrator),
    )))
    .await
    .expect("ADMIN OPTION on the migrator");
    let report = verify::check_in_transaction(&mut tx, &options)
        .await
        .expect("verify");
    let warning = report
        .warnings()
        .find(|f| f.kind == FindingKind::UnsafePrivileges && f.object == owner)
        .unwrap_or_else(|| panic!("expected a warning: {:?}", report.findings));
    assert!(
        warning
            .detail
            .contains(&format!("{creator} (indirect ADMIN via {migrator})")),
        "{}",
        warning.detail
    );
    assert!(!report.has_errors(), "{:?}", report.findings);
    let accepted = verify::check_in_transaction(
        &mut tx,
        &options
            .clone()
            .with_migrator_roles(vec![migrator.clone(), creator.clone()]),
    )
    .await
    .expect("verify");
    assert!(accepted.findings.is_empty(), "{:?}", accepted.findings);
    tx.rollback().await.expect("rollback");

    // SET on the migrator is an error, as is ADMIN OPTION held by a role without CREATEROLE.
    for (attrs, opts) in [
        ("LOGIN CREATEROLE", "WITH INHERIT FALSE, SET TRUE"),
        ("LOGIN", "WITH ADMIN TRUE, INHERIT FALSE, SET FALSE"),
    ] {
        let mut tx = su.begin().await.expect("begin");
        tx.execute(AssertSqlSafe(format!(
            "CREATE ROLE {d} {attrs}; GRANT {m} TO {d} {opts}",
            d = quote_ident(&deployer),
            m = quote_ident(&migrator),
        )))
        .await
        .expect("membership in the migrator");
        let report = verify::check_in_transaction(&mut tx, &options)
            .await
            .expect("verify");
        assert!(
            report.errors().any(|f| f.object == owner
                && f.detail
                    .contains(&format!("{deployer} (indirect ADMIN via {migrator})"))),
            "{attrs} {opts}: {:?}",
            report.findings
        );
        tx.rollback().await.expect("rollback");
    }
    su.close().await.expect("close");
}

#[tokio::test]
async fn verify_explains_capture_migrator_roles_when_the_migrator_does_not_own_the_database() {
    let mut db = TestDb::new()
        .await
        .expect("database owned by the superuser");
    let suffix = Uuid::new_v4().simple().to_string();
    let migrator = format!("separate_migrator_{suffix}");
    let password = format!("pw_{suffix}");
    db.track_role(&migrator);
    db.execute_batch(&format!(
        "CREATE ROLE {m} LOGIN CREATEROLE PASSWORD {p}; \
         GRANT CREATE ON DATABASE {d} TO {m}; \
         GRANT CREATE ON SCHEMA public TO {m}",
        m = quote_ident(&migrator),
        p = quote_literal(&password),
        d = quote_ident(db.database_name()),
    ))
    .await
    .expect("a migration role that does not own the database");
    let mut conn = PgConnection::connect(&url_as_role(db.url(), &migrator, &password))
        .await
        .expect("connect as the migrator");
    conn.execute("CREATE TABLE public.t (id int PRIMARY KEY, v text)")
        .await
        .expect("table");
    let stmts =
        migrations::install_statements(&DdlOptions::default(), &[t_table()]).expect("statements");
    let mut tx = conn.begin().await.expect("begin");
    for stmt in &stmts {
        tx.execute(AssertSqlSafe(stmt.as_str()))
            .await
            .expect("install");
    }
    tx.commit().await.expect("commit");
    conn.close().await.expect("close");

    let options = VerifyOptions::new(DEFAULT_SCHEMA, vec![t_table()]);
    let report = verify::check_with_options(db.pool(), &options)
        .await
        .expect("verify");
    if server_version_num(&db).await < 160_000 {
        // PostgreSQL 15 records no membership for the role that created the owner role.
        assert!(report.findings.is_empty(), "{:?}", report.findings);
        return;
    }
    let finding = report
        .errors()
        .find(|f| f.kind == FindingKind::UnsafePrivileges)
        .unwrap_or_else(|| panic!("expected an error: {:?}", report.findings));
    let database_owner = db
        .query_scalar_string(
            "SELECT pg_catalog.pg_get_userbyid(datdba)::text FROM pg_catalog.pg_database \
              WHERE datname = pg_catalog.current_database()",
        )
        .await
        .expect("database owner");
    for needle in [
        format!("{migrator} (ADMIN, not a trusted migration role)"),
        format!("verify trusts only the database owner `{database_owner}`"),
        format!("migrator_roles = [\"{migrator}\"]"),
    ] {
        assert!(
            finding.detail.contains(&needle),
            "{needle}: {}",
            finding.detail
        );
    }
    let accepted = verify::check_with_options(
        db.pool(),
        &options.with_migrator_roles(vec![migrator.clone()]),
    )
    .await
    .expect("verify");
    assert!(accepted.findings.is_empty(), "{:?}", accepted.findings);
}

#[tokio::test]
async fn upgrade_refuses_objects_in_the_audit_schema_that_auditstream_does_not_create() {
    let mut db = TestDb::new().await.expect("database");
    let suffix = Uuid::new_v4().simple().to_string();
    let legacy = format!("legacy_owner_{suffix}");
    let app_role = format!("legacy_app_{suffix}");
    db.execute(&format!("CREATE ROLE {} NOLOGIN", quote_ident(&app_role)))
        .await
        .expect("app role");
    db.track_role(&app_role);
    db.track_role(&legacy);
    install_v0_1(&db, &legacy, &app_role).await;
    db.execute_batch(&format!(
        "SET ROLE {legacy}; \
         CREATE FUNCTION auditstream.changes_summary() RETURNS bigint LANGUAGE sql SECURITY DEFINER \
           SET search_path = pg_catalog AS 'SELECT count(*) FROM auditstream.changes'; \
         CREATE VIEW auditstream.recent_changes AS SELECT id, op FROM auditstream.changes; \
         CREATE SEQUENCE auditstream.export_batches; \
         CREATE TYPE auditstream.export_state AS ENUM ('pending', 'done'); \
         CREATE COLLATION auditstream.extra_collation FROM \"C\"; \
         CREATE RULE keep_changes AS ON DELETE TO auditstream.changes DO INSTEAD NOTHING; \
         RESET ROLE",
        legacy = quote_ident(&legacy)
    ))
    .await
    .expect("objects owned by the previous owner role that Auditstream does not create");

    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]);
    let upgrade = migrations::install_statements(&ddl, &fixture_tables()).expect("statements");
    let err = db
        .execute_statements(&upgrade)
        .await
        .expect_err("the upgrade hands over only Auditstream's own objects");
    let pg_err = pg_error(&err);
    assert_eq!(pg_err.code(), "55000");
    for object in [
        "collation auditstream.extra_collation",
        "function auditstream.changes_summary()",
        "rule keep_changes on auditstream.changes",
        "sequence auditstream.export_batches",
        "type auditstream.export_state",
        "view auditstream.recent_changes",
    ] {
        assert!(
            pg_err.message().contains(object),
            "{object}: {}",
            pg_err.message()
        );
    }
    assert!(
        pg_err.hint().is_some_and(|h| h.contains("SET SCHEMA")),
        "{:?}",
        pg_err.hint()
    );
    assert_eq!(schema_owner(&db).await, legacy, "nothing changed");

    db.execute_batch(
        "DROP FUNCTION auditstream.changes_summary(); DROP VIEW auditstream.recent_changes; \
         DROP SEQUENCE auditstream.export_batches; DROP TYPE auditstream.export_state; \
         DROP COLLATION auditstream.extra_collation; DROP RULE keep_changes ON auditstream.changes",
    )
    .await
    .expect("remove the other objects");
    db.execute_statements(&upgrade)
        .await
        .expect("the upgrade succeeds once the schema holds only Auditstream's objects");
    assert_eq!(
        schema_owner(&db).await,
        ddl::default_owner_role(db.database_name())
    );
    assert_eq!(owned_objects_here(&db, &legacy).await, 0);
    let report = verify::check_with_options(
        db.pool(),
        &VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables())
            .with_app_roles(vec![app_role.clone()]),
    )
    .await
    .expect("verify");
    assert!(report.findings.is_empty(), "{:?}", report.findings);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn upgrade_revokes_privileges_that_other_members_of_the_previous_owner_role_could_grant() {
    let mut db = TestDb::non_superuser().await.expect("database");
    let version = server_version_num(&db).await;
    let suffix = Uuid::new_v4().simple().to_string();
    let legacy = format!("legacy_owner_{suffix}");
    let app_role = format!("legacy_app_{suffix}");
    let other = format!("other_migrator_{suffix}");
    let helper = format!("other_helper_{suffix}");
    let unrelated = format!("unrelated_{suffix}");
    // Dropped in reverse order after the database.
    for role in [&legacy, &app_role, &other, &helper, &unrelated] {
        db.track_role(role);
    }
    let mut admin = PgConnection::connect(db.admin_url())
        .await
        .expect("admin connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {} NOLOGIN; CREATE ROLE {} LOGIN CREATEROLE; CREATE ROLE {} NOLOGIN",
            quote_ident(&app_role),
            quote_ident(&other),
            quote_ident(&unrelated)
        )))
        .await
        .expect("roles");
    install_v0_1(&db, &legacy, &app_role).await;

    // Another database's migration role holds ADMIN OPTION on the previous owner role, and
    // grants made as that role reach it, a role it created, and a role outside its memberships.
    let admin_only = if version >= 160_000 {
        "WITH ADMIN TRUE, INHERIT FALSE, SET FALSE"
    } else {
        "WITH ADMIN OPTION"
    };
    let mut su = PgConnection::connect(&url_for_database(db.admin_url(), db.database_name()))
        .await
        .expect("superuser in the database");
    su.execute(AssertSqlSafe(format!(
        "GRANT {l} TO {o} {admin_only}; \
         SET ROLE {o}; CREATE ROLE {h} NOLOGIN; RESET ROLE; \
         SET ROLE {l}; \
         GRANT USAGE ON SCHEMA auditstream TO {o}, {h}, {u}; \
         GRANT SELECT ON auditstream.changes TO {o}, {h}, {u}; \
         GRANT SELECT (before, after) ON auditstream.changes TO {u}, {a}; \
         GRANT EXECUTE ON FUNCTION auditstream.log_event(text, jsonb, jsonb) TO {o}, {u}; \
         ALTER DEFAULT PRIVILEGES IN SCHEMA auditstream GRANT SELECT ON TABLES TO {o}; \
         RESET ROLE",
        l = quote_ident(&legacy),
        o = quote_ident(&other),
        h = quote_ident(&helper),
        u = quote_ident(&unrelated),
        a = quote_ident(&app_role),
    )))
    .await
    .expect("grants made as the previous owner role");

    let upgrade = migrations::install_statements(
        &DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]),
        &fixture_tables(),
    )
    .expect("statements");
    db.execute_statements(&upgrade).await.expect("upgrade");

    let privileges = |role: &str| {
        format!(
            "SELECT pg_catalog.has_schema_privilege({r}, 'auditstream', 'USAGE')::text || ',' || \
                    pg_catalog.has_table_privilege({r}, 'auditstream.changes', 'SELECT')::text || ',' || \
                    pg_catalog.has_function_privilege({r}, 'auditstream.log_event(text, jsonb, jsonb)', 'EXECUTE')::text",
            r = quote_literal(role)
        )
    };
    let fetch = |sql: String| {
        let su_url = url_for_database(db.admin_url(), db.database_name());
        async move {
            let mut conn = PgConnection::connect(&su_url).await.expect("connect");
            let value: String = sqlx::query_scalar(AssertSqlSafe(sql))
                .fetch_one(&mut conn)
                .await
                .expect("privileges");
            conn.close().await.expect("close");
            value
        }
    };
    assert_eq!(
        fetch(privileges(&other)).await,
        "false,false,false",
        "the other migration role keeps nothing"
    );
    if version >= 160_000 {
        // PostgreSQL 15 records no membership for a role's creator.
        assert_eq!(fetch(privileges(&helper)).await, "false,false,false");
    }
    assert_eq!(
        fetch(privileges(&unrelated)).await,
        "false,false,false",
        "a role that is not a configured application role keeps nothing"
    );
    assert_eq!(
        fetch(privileges(&app_role)).await,
        "true,true,true",
        "configured application role grants stay"
    );
    assert_eq!(
        fetch(
            "SELECT count(*)::text FROM pg_catalog.pg_attribute \
              WHERE attrelid = 'auditstream.changes'::pg_catalog.regclass AND attacl IS NOT NULL"
                .to_owned()
        )
        .await,
        "0",
        "no column privileges are left"
    );
    assert_eq!(
        fetch(
            "SELECT count(*)::text FROM pg_catalog.pg_default_acl \
              WHERE defaclnamespace = 'auditstream'::pg_catalog.regnamespace"
                .to_owned()
        )
        .await,
        "0",
        "the previous role's default privileges in the schema are gone"
    );

    su.close().await.expect("close");
    admin.close().await.expect("close admin");
}

#[tokio::test]
async fn a_role_created_between_the_adoption_checks_and_create_role_is_checked_before_commit() {
    let mut db = TestDb::non_superuser().await.expect("database");
    let version = server_version_num(&db).await;
    let migrator = db.role_name().expect("migrator").to_owned();
    let owner = ddl::default_owner_role(db.database_name());
    let other = format!("other_creator_{suffix}", suffix = Uuid::new_v4().simple());
    db.track_role(&other);
    db.execute("CREATE TABLE public.t (id int PRIMARY KEY, v text)")
        .await
        .expect("table");
    let stmts =
        migrations::install_statements(&DdlOptions::default(), &[t_table()]).expect("statements");
    let split = stmts
        .iter()
        .position(|stmt| stmt.contains("'auditstream._owner_adopted', 'new'"))
        .expect("adoption checks statement");

    let mut conn = PgConnection::connect(db.url()).await.expect("connect");
    let mut tx = conn.begin().await.expect("begin");
    for stmt in &stmts[..=split] {
        tx.execute(AssertSqlSafe(stmt.as_str()))
            .await
            .expect("statements up to the adoption checks");
    }
    // Another session commits the owner role, with ADMIN OPTION for the migrator, right now.
    let (admin_option, self_grant) = if version >= 160_000 {
        ("WITH ADMIN TRUE, INHERIT FALSE, SET FALSE", String::new())
    } else {
        (
            "WITH ADMIN OPTION",
            format!("GRANT {} TO {};", quote_ident(&owner), quote_ident(&other)),
        )
    };
    let mut admin = PgConnection::connect(db.admin_url())
        .await
        .expect("admin connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {c} CREATEROLE; SET ROLE {c}; CREATE ROLE {o} NOLOGIN; \
             GRANT {o} TO {m} {admin_option}; {self_grant} RESET ROLE;",
            c = quote_ident(&other),
            o = quote_ident(&owner),
            m = quote_ident(&migrator),
        )))
        .await
        .expect("the owner role appears in another session");

    let mut failure = None;
    for stmt in &stmts[split + 1..] {
        if let Err(err) = tx.execute(AssertSqlSafe(stmt.as_str())).await {
            failure = Some(err);
            break;
        }
    }
    let err = failure.expect("the final checks must refuse the role");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    assert!(
        err.to_string().contains("other roles hold memberships")
            && err.to_string().contains(&other),
        "{err}"
    );
    tx.rollback().await.expect("rollback");
    conn.close().await.expect("close");
    admin.close().await.expect("close admin");
}

#[tokio::test]
async fn a_concurrent_create_role_of_the_owner_role_fails_with_an_actionable_error() {
    let mut db = TestDb::new().await.expect("database");
    let owner = ddl::default_owner_role(db.database_name());
    db.track_role(&owner);
    db.execute("CREATE TABLE public.t (id int PRIMARY KEY, v text)")
        .await
        .expect("table");
    let stmts =
        migrations::install_statements(&DdlOptions::default(), &[t_table()]).expect("statements");

    let mut holder = PgConnection::connect(db.admin_url())
        .await
        .expect("admin connect");
    let mut holder_tx = holder.begin().await.expect("begin");
    holder_tx
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {} NOLOGIN",
            quote_ident(&owner)
        )))
        .await
        .expect("another session creates the owner role and has not committed");

    let url = db.url().to_owned();
    let install = tokio::spawn(async move {
        let mut conn = PgConnection::connect(&url).await.expect("connect");
        let mut tx = conn.begin().await.expect("begin");
        for stmt in &stmts {
            tx.execute(AssertSqlSafe(stmt.as_str())).await?;
        }
        tx.commit().await
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !install.is_finished(),
        "CREATE ROLE waits for the other session"
    );
    holder_tx.commit().await.expect("commit");
    let err = install
        .await
        .expect("join")
        .expect_err("the install must stop");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    assert!(
        err.to_string()
            .contains("was created by another session while this migration ran"),
        "{err}"
    );
    holder.close().await.expect("close");
}

#[tokio::test]
async fn trusted_migration_roles_may_be_members_of_an_adopted_owner_role_except_on_postgresql_15() {
    let mut db = TestDb::non_superuser().await.expect("database");
    let version = server_version_num(&db).await;
    let migrator = db.role_name().expect("migrator").to_owned();
    let owner = ddl::default_owner_role(db.database_name());
    let listed = format!("listed_migrator_{}", Uuid::new_v4().simple());
    db.track_role(&listed);
    db.track_role(&owner);
    let migrator_admin = if version >= 160_000 {
        format!(
            "GRANT {} TO {} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE;",
            quote_ident(&owner),
            quote_ident(&migrator)
        )
    } else {
        String::new()
    };
    let mut admin = PgConnection::connect(db.admin_url())
        .await
        .expect("admin connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {l} NOLOGIN; CREATE ROLE {o} NOLOGIN; GRANT {o} TO {l}; {migrator_admin}",
            l = quote_ident(&listed),
            o = quote_ident(&owner),
        )))
        .await
        .expect("an owner role with a member");
    let ddl = DdlOptions::default().with_migrator_roles(vec![migrator.clone(), listed.clone()]);
    let result = install(&db, &ddl).await;
    if version >= 160_000 {
        result.expect("a listed migration role may be a member on PostgreSQL 16+");
    } else {
        // PostgreSQL 15 verify reports every member, so setup does not adopt such a role.
        let err = result.expect_err("PostgreSQL 15 refuses any other member");
        assert!(
            pg_error(&err)
                .message()
                .contains(&format!("{listed} (MEMBER)")),
            "{}",
            pg_error(&err).message()
        );
    }
    admin.close().await.expect("close admin");
}

#[tokio::test]
async fn an_owner_role_that_owns_shared_objects_is_refused() {
    let mut db = TestDb::new().await.expect("database");
    let suffix = Uuid::new_v4().simple().to_string();
    let role = format!("db_owning_role_{suffix}");
    let owned_db = format!("auditstream_test_{suffix}_owned");
    db.track_role(&role);
    let mut admin = PgConnection::connect(db.admin_url())
        .await
        .expect("admin connect");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE ROLE {} NOLOGIN",
            quote_ident(&role)
        )))
        .await
        .expect("role");
    admin
        .execute(AssertSqlSafe(format!(
            "CREATE DATABASE {} OWNER {}",
            quote_ident(&owned_db),
            quote_ident(&role)
        )))
        .await
        .expect("a database owned by the role");
    let result = install(&db, &DdlOptions::default().with_owner_role(&role)).await;
    admin
        .execute(AssertSqlSafe(format!(
            "DROP DATABASE {}",
            quote_ident(&owned_db)
        )))
        .await
        .expect("drop the owned database");
    let err = result.expect_err("an owner role must own nothing outside its database");
    let pg_err = pg_error(&err);
    assert_eq!(pg_err.code(), "42501");
    assert!(
        pg_err
            .message()
            .contains("owns shared objects (a database or tablespace)"),
        "{}",
        pg_err.message()
    );
    admin.close().await.expect("close admin");
}

#[tokio::test]
async fn verify_reports_objects_and_default_privileges_auditstream_does_not_create() {
    let db = TestDb::new().await.expect("database");
    install(&db, &DdlOptions::default()).await.expect("install");
    let owner = schema_owner(&db).await;
    let mut su = PgConnection::connect(db.url()).await.expect("connect");
    let mut tx = su.begin().await.expect("begin");
    tx.execute(AssertSqlSafe(format!(
        "CREATE VIEW auditstream.recent_changes AS SELECT id, op FROM auditstream.changes; \
         CREATE FUNCTION auditstream.changes_summary() RETURNS bigint LANGUAGE sql AS 'SELECT 1'; \
         ALTER DEFAULT PRIVILEGES FOR ROLE {} IN SCHEMA auditstream GRANT SELECT ON TABLES TO PUBLIC",
        quote_ident(&owner)
    )))
    .await
    .expect("objects and default privileges Auditstream does not create");
    let report = verify::check_in_transaction(
        &mut tx,
        &VerifyOptions::new(DEFAULT_SCHEMA, vec![t_table()]),
    )
    .await
    .expect("verify");
    for object in [
        "view auditstream.recent_changes",
        "function auditstream.changes_summary()",
    ] {
        assert!(
            report
                .errors()
                .any(|f| f.kind == FindingKind::TamperedHistory && f.object == object),
            "{object}: {:?}",
            report.findings
        );
    }
    assert!(
        report
            .errors()
            .any(|f| f.kind == FindingKind::UnsafePrivileges
                && f.detail.contains(&format!(
                    "default privileges for role `{owner}` in schema `auditstream`"
                ))),
        "{:?}",
        report.findings
    );
    tx.rollback().await.expect("rollback");
    su.close().await.expect("close");
}

/// Installs `invoice` and `line_item` capture with `app_roles` and returns the owner role.
async fn install_fixture(db: &TestDb, app_roles: &[&String]) -> String {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS public.invoice (id int PRIMARY KEY, status text, password_hash text); \
         CREATE TABLE IF NOT EXISTS public.line_item (id int PRIMARY KEY, invoice_id int, qty int)",
    )
    .await
    .expect("tables");
    let ddl = DdlOptions::new(
        DEFAULT_SCHEMA,
        app_roles.iter().map(|r| (*r).clone()).collect(),
    );
    let stmts = migrations::install_statements(&ddl, &fixture_tables()).expect("statements");
    db.execute_statements(&stmts).await.expect("install");
    ddl::default_owner_role(db.database_name())
}

/// The history column defaults, nullability, `id` identity and sequence, and storage
/// parameters, as one string per relation.
async fn history_definition(db: &TestDb) -> Vec<String> {
    db.query_strings(
        "SELECT c.relname || ': ' || pg_catalog.string_agg( \
                  a.attname || '=' || COALESCE(pg_catalog.pg_get_expr(d.adbin, d.adrelid), '-') \
                  || CASE WHEN a.attnotnull THEN ' not null' ELSE '' END \
                  || CASE WHEN a.attidentity <> '' THEN ' identity ' || a.attidentity::text ELSE '' END, \
                  ', ' ORDER BY a.attnum) \
                || ' options=' || COALESCE(c.reloptions::text, '-') \
                || ' replica identity=' || c.relreplident::text \
           FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
           LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
          WHERE c.oid IN ('auditstream.changes'::pg_catalog.regclass, 'auditstream.changes_default'::pg_catalog.regclass) \
            AND a.attname IN ('id', 'event_id', 'occurred_at', 'xact_id', 'source', 'op') \
          GROUP BY c.relname, c.reloptions, c.relreplident \
         UNION ALL \
         SELECT 'changes_id_seq: ' || s.seqincrement || ' ' || s.seqmax || ' ' || s.seqcache || ' ' || s.seqcycle::text \
           FROM pg_catalog.pg_sequence s WHERE s.seqrelid = 'auditstream.changes_id_seq'::pg_catalog.regclass \
         ORDER BY 1",
    )
    .await
    .expect("history definition")
}

/// `USAGE` on the schema, `SELECT` on `changes`, `EXECUTE` on `log_event()` for `role`.
async fn history_privileges(db: &TestDb, role: &str) -> String {
    db.query_scalar_string(&format!(
        "SELECT pg_catalog.has_schema_privilege({r}, 'auditstream', 'USAGE')::text || ',' || \
                pg_catalog.has_table_privilege({r}, 'auditstream.changes', 'SELECT')::text || ',' || \
                pg_catalog.has_function_privilege({r}, 'auditstream.log_event(text, jsonb, jsonb)', 'EXECUTE')::text",
        r = quote_literal(role)
    ))
    .await
    .expect("privileges")
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_migration_resets_the_history_tables_and_privileges_to_their_generated_definition() {
    let mut db = TestDb::new().await.expect("database");
    let suffix = Uuid::new_v4().simple().to_string();
    let app_role = format!("hist_app_{suffix}");
    let other = format!("hist_other_{suffix}");
    db.execute_batch(&format!(
        "CREATE ROLE {} NOLOGIN; CREATE ROLE {} NOLOGIN",
        quote_ident(&app_role),
        quote_ident(&other)
    ))
    .await
    .expect("roles");
    db.track_role(&app_role);
    db.track_role(&other);
    let owner = install_fixture(&db, &[&app_role]).await;
    let generated = history_definition(&db).await;

    db.execute_batch(&format!(
        "SET ROLE {o}; \
         ALTER TABLE auditstream.changes \
           ALTER COLUMN xact_id SET DEFAULT '1'::xid8, \
           ALTER COLUMN occurred_at SET DEFAULT pg_catalog.clock_timestamp() - interval '400 days', \
           ALTER COLUMN event_id SET DEFAULT '00000000-0000-0000-0000-000000000000'::uuid, \
           ALTER COLUMN op DROP NOT NULL, \
           ALTER COLUMN id SET GENERATED BY DEFAULT; \
         ALTER TABLE ONLY auditstream.changes_default ALTER COLUMN source SET DEFAULT 'app'; \
         ALTER TABLE auditstream.changes_default SET (autovacuum_enabled = false); \
         ALTER TABLE auditstream.changes REPLICA IDENTITY FULL; \
         ALTER TABLE auditstream.changes_default REPLICA IDENTITY NOTHING; \
         ALTER SEQUENCE auditstream.changes_id_seq INCREMENT BY 10 MAXVALUE 1000000 CACHE 20 CYCLE; \
         ALTER TABLE auditstream.changes DROP CONSTRAINT changes_source_check; \
         GRANT USAGE ON SCHEMA auditstream TO {other}; \
         GRANT SELECT ON auditstream.changes TO {other}; \
         GRANT SELECT (before, after) ON auditstream.changes TO {other}, {app}; \
         GRANT EXECUTE ON FUNCTION auditstream.log_event(text, jsonb, jsonb) TO {other}; \
         ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO {other}; \
         ALTER DEFAULT PRIVILEGES IN SCHEMA auditstream GRANT SELECT ON TABLES TO {other}; \
         RESET ROLE",
        o = quote_ident(&owner),
        other = quote_ident(&other),
        app = quote_ident(&app_role),
    ))
    .await
    .expect("changes made as the owner role");
    assert_ne!(history_definition(&db).await, generated);

    let options =
        VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables()).with_app_roles(vec![app_role.clone()]);
    let report = verify::check_with_options(db.pool(), &options)
        .await
        .expect("verify");
    let reported = |kind: FindingKind, object: &str, text: &str| {
        report
            .findings
            .iter()
            .any(|f| f.kind == kind && f.object == object && f.detail.contains(text))
    };
    for (object, text) in [
        (
            "auditstream.changes",
            "column xact_id has DEFAULT '1'::xid8, expected pg_current_xact_id() (also on",
        ),
        (
            "auditstream.changes",
            "column occurred_at has DEFAULT (clock_timestamp() - '400 days'::interval), expected clock_timestamp()",
        ),
        (
            "auditstream.changes",
            "column event_id has DEFAULT '00000000-0000-0000-0000-000000000000'::uuid, expected gen_random_uuid()",
        ),
        (
            "auditstream.changes",
            "column op is nullable, expected NOT NULL",
        ),
        (
            "auditstream.changes",
            "column id is GENERATED BY DEFAULT, expected GENERATED ALWAYS",
        ),
        (
            "auditstream.changes",
            "constraint changes_source_check is missing",
        ),
        (
            "auditstream.changes_default",
            "column source has DEFAULT 'app'::text, expected 'db'::text",
        ),
        (
            "auditstream.changes_default",
            "has storage parameters autovacuum_enabled=false",
        ),
        (
            "auditstream.changes_id_seq",
            "INCREMENT 10 MINVALUE 1 MAXVALUE 1000000 START 1 CACHE 20 CYCLE",
        ),
        (
            "auditstream.changes",
            "has REPLICA IDENTITY FULL, expected DEFAULT",
        ),
        (
            "auditstream.changes_default",
            "has REPLICA IDENTITY NOTHING, expected DEFAULT",
        ),
    ] {
        assert!(
            reported(FindingKind::Outdated, object, text),
            "{object} {text}: {:?}",
            report.findings
        );
    }
    for (object, text) in [
        ("auditstream", format!("{other} (USAGE)")),
        ("auditstream.changes", format!("{other} (SELECT)")),
        ("auditstream.changes", format!("{other} (SELECT (before))")),
        (
            "auditstream.changes",
            format!("{app_role} (SELECT (after))"),
        ),
        (
            "auditstream.log_event(text, jsonb, jsonb)",
            format!("{other} (EXECUTE)"),
        ),
        (
            "auditstream",
            format!("role `{owner}` in every schema grant new tables"),
        ),
        (
            "auditstream",
            format!("in schema `auditstream` grant new tables: {other} (SELECT)"),
        ),
    ] {
        assert!(
            reported(FindingKind::UnsafePrivileges, object, &text),
            "{object} {text}: {:?}",
            report.findings
        );
    }

    // Applying the migration again resets all of it.
    install_fixture(&db, &[&app_role]).await;
    assert_eq!(history_definition(&db).await, generated);
    assert_eq!(history_privileges(&db, &other).await, "false,false,false");
    assert_eq!(history_privileges(&db, &app_role).await, "true,true,true");
    assert_eq!(
        db.query_scalar_i64(
            "SELECT count(*) FROM pg_catalog.pg_attribute \
              WHERE attrelid = 'auditstream.changes'::pg_catalog.regclass AND attacl IS NOT NULL"
        )
        .await
        .expect("column privileges"),
        0
    );
    assert_eq!(
        db.query_scalar_i64(&format!(
            "SELECT count(*) FROM pg_catalog.pg_default_acl \
              WHERE defaclrole = {}::pg_catalog.regrole",
            quote_literal(&owner)
        ))
        .await
        .expect("default privileges"),
        0
    );
    let report = verify::check_with_options(db.pool(), &options)
        .await
        .expect("verify after the migration");
    assert!(report.findings.is_empty(), "{:?}", report.findings);

    db.execute("INSERT INTO public.invoice VALUES (1, 'open', 'x')")
        .await
        .expect("audited write");
    assert_eq!(
        db.query_scalar_string(
            "SELECT (xact_id::text::bigint > 1)::text || ',' \
                    || (occurred_at > pg_catalog.now() - interval '1 day')::text || ',' \
                    || (event_id <> '00000000-0000-0000-0000-000000000000')::text || ',' || source \
               FROM auditstream.changes ORDER BY id DESC LIMIT 1"
        )
        .await
        .expect("captured row"),
        "true,true,true,db"
    );
}

#[tokio::test]
async fn a_migration_stops_on_history_table_changes_it_cannot_reset() {
    let db = TestDb::new().await.expect("database");
    let owner = install_fixture(&db, &[]).await;
    let publication = format!("hist_pub_{}", Uuid::new_v4().simple());
    db.execute_batch(&format!(
        "SET ROLE {o}; \
         ALTER TABLE auditstream.changes ADD COLUMN note text; \
         ALTER TABLE auditstream.changes ADD CONSTRAINT changes_note_check CHECK (note <> ''); \
         ALTER TABLE auditstream.changes ALTER COLUMN db_user TYPE varchar(64); \
         RESET ROLE; \
         CREATE PUBLICATION {p} FOR TABLE auditstream.changes",
        o = quote_ident(&owner),
        p = quote_ident(&publication),
    ))
    .await
    .expect("changes Auditstream cannot reset");

    let report = verify::check_with_options(
        db.pool(),
        &VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables()),
    )
    .await
    .expect("verify");
    for text in [
        "column note, which Auditstream does not create",
        "constraint changes_note_check (CHECK ((note <> ''::text))), which Auditstream does not create",
        "column db_user is character varying(64), expected text",
        &format!("is in publication {publication}"),
    ] {
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == FindingKind::TamperedHistory
                    && f.object == "auditstream.changes"
                    && f.detail.contains(text)),
            "{text}: {:?}",
            report.findings
        );
    }

    let stmts =
        migrations::install_statements(&DdlOptions::default(), &fixture_tables()).expect("stmts");
    let err = db
        .execute_statements(&stmts)
        .await
        .expect_err("the migration stops");
    let pg_err = pg_error(&err);
    assert_eq!(pg_err.code(), "55000");
    for text in [
        "auditstream.changes has column note",
        "auditstream.changes has constraint changes_note_check",
        "auditstream.changes column db_user is character varying(64), expected text",
        &format!("auditstream.changes is in publication {publication}"),
    ] {
        assert!(
            pg_err.message().contains(text),
            "{text}: {}",
            pg_err.message()
        );
    }
    assert!(
        !pg_err.message().contains("changes_default"),
        "what partitions inherit is named once: {}",
        pg_err.message()
    );

    db.execute_batch(&format!(
        "DROP PUBLICATION {}; \
         ALTER TABLE auditstream.changes DROP COLUMN note, ALTER COLUMN db_user TYPE text",
        quote_ident(&publication)
    ))
    .await
    .expect("undo the changes");
    db.execute_statements(&stmts)
        .await
        .expect("the migration runs once they are gone");
}

#[tokio::test]
async fn verify_lists_every_policy_on_the_history_table_and_migrations_keep_them() {
    let mut db = TestDb::new().await.expect("database");
    let app_role = format!("hist_tenant_{}", Uuid::new_v4().simple());
    db.execute(&format!("CREATE ROLE {} NOLOGIN", quote_ident(&app_role)))
        .await
        .expect("role");
    db.track_role(&app_role);
    let owner = install_fixture(&db, &[&app_role]).await;
    db.execute_batch(&format!(
        "SET ROLE {o}; \
         ALTER TABLE auditstream.changes ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY tenant_rows ON auditstream.changes FOR SELECT TO {a} \
           USING (actor->>'tenant' = pg_catalog.current_setting('app.tenant', true)); \
         CREATE POLICY hide_deletes ON auditstream.changes AS RESTRICTIVE FOR SELECT \
           USING (op <> 'DELETE'); \
         RESET ROLE",
        o = quote_ident(&owner),
        a = quote_ident(&app_role),
    ))
    .await
    .expect("policies");

    install_fixture(&db, &[&app_role]).await;
    assert_eq!(
        db.query_strings(
            "SELECT polname::text FROM pg_catalog.pg_policy \
              WHERE polrelid = 'auditstream.changes'::pg_catalog.regclass ORDER BY 1"
        )
        .await
        .expect("policies"),
        ["hide_deletes", "tenant_rows"],
        "the migration keeps the policies"
    );

    let report = verify::check_with_options(
        db.pool(),
        &VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables())
            .with_app_roles(vec![app_role.clone()]),
    )
    .await
    .expect("verify");
    assert!(report.is_clean(), "{:?}", report.findings);
    let policies: Vec<(&str, &str)> = report
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::RlsPolicy)
        .map(|f| (f.object.as_str(), f.detail.as_str()))
        .collect();
    assert_eq!(policies.len(), 2, "{:?}", report.findings);
    assert!(policies.iter().any(|(object, detail)| {
        *object == "auditstream.changes.hide_deletes"
            && detail.contains("RESTRICTIVE FOR SELECT TO PUBLIC USING ((op <> 'DELETE'::text))")
    }));
    assert!(policies.iter().any(|(object, detail)| {
        *object == "auditstream.changes.tenant_rows"
            && detail.contains(&format!("PERMISSIVE FOR SELECT TO {app_role} USING"))
    }));
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.severity == verify::Severity::Info)
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_reader_role_keeps_select_without_log_event_across_upgrade_and_refresh() {
    let mut db = TestDb::new().await.expect("database");
    let suffix = Uuid::new_v4().simple().to_string();
    let legacy = format!("legacy_owner_{suffix}");
    let app_role = format!("legacy_app_{suffix}");
    let reader = format!("tenant_reader_{suffix}");
    let other = format!("other_reader_{suffix}");
    db.execute_batch(&format!(
        "CREATE ROLE {} NOLOGIN; CREATE ROLE {} NOLOGIN; CREATE ROLE {} NOLOGIN",
        quote_ident(&app_role),
        quote_ident(&reader),
        quote_ident(&other)
    ))
    .await
    .expect("roles");
    for role in [&app_role, &reader, &other, &legacy] {
        db.track_role(role);
    }
    install_v0_1(&db, &legacy, &app_role).await;
    db.execute_batch(&format!(
        "SET ROLE {l}; \
         GRANT USAGE ON SCHEMA auditstream TO {r}, {o}; \
         GRANT SELECT ON auditstream.changes TO {r}, {o}; \
         RESET ROLE",
        l = quote_ident(&legacy),
        r = quote_ident(&reader),
        o = quote_ident(&other),
    ))
    .await
    .expect("read-only grants made in v0.1");

    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()])
        .with_reader_roles(vec![reader.clone()]);
    let options = VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables())
        .with_app_roles(vec![app_role.clone()])
        .with_reader_roles(vec![reader.clone()]);
    let stmts = migrations::install_statements(&ddl, &fixture_tables()).expect("statements");
    for run in ["upgrade", "refresh"] {
        db.execute_statements(&stmts).await.expect(run);
        assert_eq!(
            schema_owner(&db).await,
            ddl::default_owner_role(db.database_name())
        );
        assert_eq!(
            history_privileges(&db, &app_role).await,
            "true,true,true",
            "{run}"
        );
        assert_eq!(
            history_privileges(&db, &reader).await,
            "true,true,false",
            "{run}"
        );
        assert_eq!(
            history_privileges(&db, &other).await,
            "false,false,false",
            "{run}"
        );
        let report = verify::check_with_options(db.pool(), &options)
            .await
            .expect("verify");
        assert!(report.findings.is_empty(), "{run}: {:?}", report.findings);
        // A grant made outside the migration is reported, and the next run revokes it.
        db.execute(&format!(
            "GRANT EXECUTE ON FUNCTION auditstream.log_event(text, jsonb, jsonb) TO {}",
            quote_ident(&reader)
        ))
        .await
        .expect("grant outside the migration");
        let report = verify::check_with_options(db.pool(), &options)
            .await
            .expect("verify");
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == FindingKind::UnsafePrivileges
                    && f.object == "auditstream.log_event(text, jsonb, jsonb)"
                    && f.detail.contains(&format!("{reader} (EXECUTE)"))),
            "{run}: {:?}",
            report.findings
        );
    }
    db.execute_statements(&stmts).await.expect("refresh again");
    assert_eq!(history_privileges(&db, &reader).await, "true,true,false");

    db.execute("INSERT INTO public.invoice VALUES (1, 'open', 'x')")
        .await
        .expect("audited write");
    let mut su = PgConnection::connect(&url_for_database(db.admin_url(), db.database_name()))
        .await
        .expect("superuser in the database");
    su.execute(AssertSqlSafe(format!("SET ROLE {}", quote_ident(&reader))))
        .await
        .expect("act as the reader role");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM auditstream.changes")
        .fetch_one(&mut su)
        .await
        .expect("the reader reads the history");
    assert_eq!(count, 1);
    let err = sqlx::query("SELECT auditstream.log_event('reader.note', NULL, NULL)")
        .execute(&mut su)
        .await
        .expect_err("a reader role cannot call log_event");
    assert_eq!(
        err.as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .as_deref(),
        Some("42501")
    );
    su.close().await.expect("close");
}

#[tokio::test]
async fn upgrade_stops_on_large_objects_of_the_previous_owner_role_and_verify_reports_them() {
    let mut db = TestDb::new().await.expect("database");
    let suffix = Uuid::new_v4().simple().to_string();
    let legacy = format!("legacy_owner_{suffix}");
    let app_role = format!("legacy_app_{suffix}");
    db.execute(&format!("CREATE ROLE {} NOLOGIN", quote_ident(&app_role)))
        .await
        .expect("app role");
    db.track_role(&app_role);
    db.track_role(&legacy);
    install_v0_1(&db, &legacy, &app_role).await;
    let large_object = db
        .query_scalar_string("SELECT pg_catalog.lo_from_bytea(0, '\\x00'::bytea)::text")
        .await
        .expect("large object");
    db.execute(&format!(
        "ALTER LARGE OBJECT {large_object} OWNER TO {}",
        quote_ident(&legacy)
    ))
    .await
    .expect("owned by the previous owner role");

    let ddl = DdlOptions::new(DEFAULT_SCHEMA, vec![app_role.clone()]);
    let upgrade = migrations::install_statements(&ddl, &fixture_tables()).expect("statements");
    let err = db
        .execute_statements(&upgrade)
        .await
        .expect_err("the upgrade stops on large objects of the previous owner role");
    let pg_err = pg_error(&err);
    assert_eq!(pg_err.code(), "55000");
    assert!(
        pg_err.message().contains(&format!(
            "owns large objects in this database: {large_object}"
        )),
        "{}",
        pg_err.message()
    );
    assert!(
        pg_err.hint().is_some_and(|h| h.contains("lo_unlink")),
        "{:?}",
        pg_err.hint()
    );
    assert_eq!(schema_owner(&db).await, legacy, "nothing changed");

    db.execute(&format!("SELECT pg_catalog.lo_unlink({large_object})"))
        .await
        .expect("remove the large object");
    db.execute_statements(&upgrade)
        .await
        .expect("the upgrade runs once the large object is gone");
    let owner = ddl::default_owner_role(db.database_name());
    assert_eq!(schema_owner(&db).await, owner);
    let options =
        VerifyOptions::new(DEFAULT_SCHEMA, fixture_tables()).with_app_roles(vec![app_role.clone()]);
    let report = verify::check_with_options(db.pool(), &options)
        .await
        .expect("verify");
    assert!(report.findings.is_empty(), "{:?}", report.findings);

    let later = db
        .query_scalar_string("SELECT pg_catalog.lo_from_bytea(0, '\\x00'::bytea)::text")
        .await
        .expect("large object");
    db.execute(&format!(
        "ALTER LARGE OBJECT {later} OWNER TO {}",
        quote_ident(&owner)
    ))
    .await
    .expect("owned by the owner role");
    let report = verify::check_with_options(db.pool(), &options)
        .await
        .expect("verify");
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::UnsafePrivileges
                && f.severity == verify::Severity::Error
                && f.object == owner
                && f.detail.contains(&format!("owns large object(s) {later}"))),
        "{:?}",
        report.findings
    );
}

/// Moves a row of `public.p` in `conn`, which leaves the row-movement state of that session (a
/// temporary table and sequence owned by the owner role) behind.
async fn move_p_row(conn: &mut PgConnection, id: i32) -> Result<(), sqlx::Error> {
    conn.execute(AssertSqlSafe(format!(
        "UPDATE public.p SET k = CASE k WHEN 'a' THEN 'b' ELSE 'a' END WHERE id = {id}"
    )))
    .await
    .map(|_| ())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn row_movement_state_of_open_sessions_never_stops_setup_or_verify() {
    let mut db = TestDb::new().await.expect("database");
    let owner_a = format!("own_a_{}", Uuid::new_v4().simple());
    let owner_b = format!("own_b_{}", Uuid::new_v4().simple());
    db.track_role(&owner_a);
    db.track_role(&owner_b);
    db.execute_batch(
        "CREATE TABLE public.p (id int NOT NULL, k text NOT NULL, PRIMARY KEY (id, k)) \
           PARTITION BY LIST (k); \
         CREATE TABLE public.p_a PARTITION OF public.p FOR VALUES IN ('a'); \
         CREATE TABLE public.p_b PARTITION OF public.p FOR VALUES IN ('b'); \
         INSERT INTO public.p SELECT g, 'a' FROM pg_catalog.generate_series(1, 10) g",
    )
    .await
    .expect("partitioned table");
    let tables = vec![
        TableTriggerSpec::new(
            "public",
            "p",
            vec!["id".to_owned(), "k".to_owned()],
            Vec::new(),
        )
        .partitioned()
        .with_partition_key_columns(vec!["k".to_owned()]),
    ];
    let setup = |owner: &str| {
        migrations::install_statements(&DdlOptions::default().with_owner_role(owner), &tables)
            .expect("install statements")
    };
    let verify_as =
        |owner: &str| VerifyOptions::new(DEFAULT_SCHEMA, tables.clone()).with_owner_role(owner);
    let assert_clean = |report: &verify::VerifyReport| {
        assert!(
            report
                .findings
                .iter()
                .all(|f| f.kind == FindingKind::PartitionedTable),
            "{:?}",
            report.findings
        );
    };
    db.execute_statements(&setup(&owner_a))
        .await
        .expect("install with owner A");

    // Two sessions move rows and keep their row-movement state, owned by owner A.
    let mut s1 = PgConnection::connect(db.url()).await.expect("session 1");
    let mut s2 = PgConnection::connect(db.url()).await.expect("session 2");
    move_p_row(&mut s1, 1).await.expect("move in session 1");
    move_p_row(&mut s2, 2).await.expect("move in session 2");
    let state_of = |role: &str| {
        format!(
            "SELECT count(*) FROM pg_catalog.pg_class c \
               JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
              WHERE n.nspname ~ '^pg_temp_[0-9]+$' AND c.relname LIKE 'auditstream\\_move%' \
                AND c.relkind IN ('r', 'S') AND c.relowner = {}::pg_catalog.regrole",
            quote_literal(role)
        )
    };
    assert_eq!(
        db.query_scalar_i64(&state_of(&owner_a))
            .await
            .expect("state"),
        4
    );

    // A refresh while that state exists, and verify, see nothing wrong.
    db.execute_statements(&setup(&owner_a))
        .await
        .expect("refresh with owner A");
    assert_clean(
        &verify::check_with_options(db.pool(), &verify_as(&owner_a))
            .await
            .expect("verify"),
    );

    // Handing the history over to owner B leaves the sessions' state with owner A; the sessions
    // cannot move rows under owner B until they reconnect or run DISCARD TEMP, and nothing is
    // recorded or changed by the failed statement.
    db.execute_statements(&setup(&owner_b))
        .await
        .expect("hand over to owner B");
    assert_clean(
        &verify::check_with_options(db.pool(), &verify_as(&owner_b))
            .await
            .expect("verify"),
    );
    let err = move_p_row(&mut s1, 1)
        .await
        .expect_err("state owned by the previous owner role is not used");
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");

    // Handing it back to owner A adopts a role that owns only that state in this database: the
    // adoption checks accept it, the sessions move rows again, and verify is clean.
    db.execute_statements(&setup(&owner_a))
        .await
        .expect("adopt owner A again while sessions hold its row-movement state");
    move_p_row(&mut s1, 1).await.expect("move in session 1");
    move_p_row(&mut s2, 2).await.expect("move in session 2");
    assert_clean(
        &verify::check_with_options(db.pool(), &verify_as(&owner_a))
            .await
            .expect("verify"),
    );

    // Any other object owned by the role still stops the adoption, temporary or not.
    db.execute_statements(&setup(&owner_b))
        .await
        .expect("hand over to owner B again");
    s2.execute(AssertSqlSafe(format!(
        "CREATE TEMP TABLE other_state (id int); ALTER TABLE pg_temp.other_state OWNER TO {}",
        quote_ident(&owner_a)
    )))
    .await
    .expect("a temporary table owned by owner A");
    let err = db
        .execute_statements(&setup(&owner_a))
        .await
        .expect_err("the owner role must own nothing but its row-movement state");
    let pg_err = pg_error(&err);
    assert_eq!(pg_err.code(), "42501");
    assert!(
        pg_err.message().contains("other_state"),
        "{}",
        pg_err.message()
    );
    assert!(
        !pg_err.message().contains("auditstream_move"),
        "{}",
        pg_err.message()
    );

    s1.close().await.expect("close session 1");
    s2.close().await.expect("close session 2");
}
