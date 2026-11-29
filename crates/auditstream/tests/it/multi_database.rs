//! End-to-end CLI journeys for several audited databases on one PostgreSQL server (#203).
//!
//! Each database is migrated the way the docs describe for managed PostgreSQL: `auditstream init`
//! writes a plain SQL migration and the database's own `LOGIN CREATEROLE` migration role applies
//! it with `psql -f`. The upgrade journey applies migrations written by the v0.1.0 CLI, taken
//! from `AUDITSTREAM_TEST_V0_1_0_BIN` (CI installs the v0.1.0 release binary).
//!
//! These tests need `psql` (`AUDITSTREAM_TEST_PSQL` or `PATH`). Outside CI they are skipped with a
//! note when `psql` or the v0.1.0 binary is missing; in CI (`CI` is set) they fail instead.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::{env, fs};

use auditstream_pg::ddl::{self, quote_ident};
use auditstream_testkit::TestDb;
use tempfile::{TempDir, tempdir};
use uuid::Uuid;

use crate::support::auditstream_std_cmd;

/// Base64url-unpadded `{"type":"user","id":"usr_42"}`.
const ACTOR_COMMENT: &str = "/*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzQyIn0'*/";

/// Owner role name the v0.1.0 CLI uses for every database on a server.
const V0_1_OWNER_ROLE: &str = "auditstream_owner";

fn running_in_ci() -> bool {
    env::var_os("CI").is_some_and(|value| !value.is_empty() && value != "false")
}

/// Returns `None` (after printing why) when a prerequisite is missing outside CI.
fn prerequisite(name: &str, found: Option<PathBuf>) -> Option<PathBuf> {
    if found.is_none() {
        assert!(!running_in_ci(), "{name} is required in CI");
        eprintln!("skipping: {name} not found");
    }
    found
}

fn psql_binary() -> Option<PathBuf> {
    let candidate = env::var_os("AUDITSTREAM_TEST_PSQL").unwrap_or_else(|| OsString::from("psql"));
    let works = Command::new(&candidate)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    prerequisite("psql", works.then(|| PathBuf::from(candidate)))
}

fn v0_1_0_binary() -> Option<PathBuf> {
    let found = env::var_os("AUDITSTREAM_TEST_V0_1_0_BIN")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    if let Some(path) = &found {
        let version = Command::new(path)
            .arg("--version")
            .output()
            .expect("run the v0.1.0 auditstream binary");
        assert!(
            String::from_utf8_lossy(&version.stdout).contains("0.1.0"),
            "AUDITSTREAM_TEST_V0_1_0_BIN is not auditstream 0.1.0: {}",
            String::from_utf8_lossy(&version.stdout)
        );
    }
    prerequisite(
        "the v0.1.0 auditstream binary (AUDITSTREAM_TEST_V0_1_0_BIN)",
        found,
    )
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

/// Superuser URL for the test database `db`.
fn superuser_url(db: &TestDb) -> String {
    url_for_database(db.admin_url(), db.database_name())
}

/// Returns `url` connecting as `role` with `password` instead of its own credentials.
fn url_as_role(url: &str, role: &str, password: &str) -> String {
    let (scheme, rest) = url.split_once("://").expect("URL scheme");
    let (_, host_and_db) = rest.split_once('@').expect("URL credentials");
    format!("{scheme}://{role}:{password}@{host_and_db}")
}

fn psql(psql: &Path, url: &str, args: &[&str]) -> Output {
    Command::new(psql)
        .args(["-X", "-q", "-v", "ON_ERROR_STOP=1", "-d", url])
        .args(args)
        .env_remove("PGSERVICE")
        .output()
        .expect("run psql")
}

fn psql_file(psql_bin: &Path, url: &str, file: &Path) -> Output {
    psql(psql_bin, url, &["-f", file.to_str().expect("UTF-8 path")])
}

fn psql_command(psql_bin: &Path, url: &str, sql: &str) -> Output {
    psql(psql_bin, url, &["-c", sql])
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Builds a command for `binary` without inherited `AUDITSTREAM_*` or `DATABASE_URL` variables.
fn clean_cmd(binary: &Path) -> Command {
    let mut cmd = Command::new(binary);
    for (key, _) in env::vars() {
        if key.starts_with("AUDITSTREAM_") || key == "DATABASE_URL" {
            cmd.env_remove(key);
        }
    }
    cmd
}

/// Runs `init --migrations sql` with `cmd` in `dir` and returns the newest migration it wrote.
fn init_sql_migration(mut cmd: Command, url: &str, dir: &Path) -> PathBuf {
    let out = cmd
        .current_dir(dir)
        .env("AUDITSTREAM_DATABASE_URL", url)
        .args(["init", "--migrations", "sql", "--table", "public.invoice"])
        .output()
        .expect("run auditstream init");
    assert!(out.status.success(), "init failed: {}", stderr(&out));
    let mut migrations: Vec<PathBuf> = fs::read_dir(dir.join("migrations"))
        .expect("migrations directory")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    migrations.sort();
    migrations.pop().expect("a migration file")
}

fn verify(url: &str, dir: &Path) -> Output {
    auditstream_std_cmd()
        .current_dir(dir)
        .env("AUDITSTREAM_DATABASE_URL", url)
        .arg("verify")
        .output()
        .expect("run auditstream verify")
}

/// Asserts that `verify` passes and reports nothing, except the findings it lists for review.
fn assert_verify_ok(url: &str, dir: &Path, what: &str) -> String {
    let out = verify(url, dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{what}: {}{}",
        stdout(&out),
        stderr(&out)
    );
    let text = stdout(&out);
    assert!(
        text.contains("ok: no findings")
            || (text.contains("ok: no errors or warnings")
                && text
                    .lines()
                    .all(|l| l.starts_with("[info]") || l.starts_with("ok: "))),
        "{what}: {text}"
    );
    text
}

async fn server_version_num(db: &TestDb) -> i64 {
    db.query_scalar_i64("SELECT pg_catalog.current_setting('server_version_num')::bigint")
        .await
        .expect("server_version_num")
}

async fn schema_owner(db: &TestDb) -> String {
    db.query_scalar_string(
        "SELECT pg_catalog.pg_get_userbyid(nspowner)::text \
           FROM pg_catalog.pg_namespace WHERE nspname = 'auditstream'",
    )
    .await
    .expect("audit schema owner")
}

/// Runs a query as a superuser in `db` and returns its single text value (`psql -At`).
fn superuser_value(psql_bin: &Path, db: &TestDb, sql: &str) -> String {
    let out = psql(psql_bin, &superuser_url(db), &["-At", "-c", sql]);
    assert!(out.status.success(), "{sql}: {}", stderr(&out));
    stdout(&out).trim().to_owned()
}

async fn create_invoice_table(db: &TestDb) {
    db.execute("CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL)")
        .await
        .expect("create public.invoice");
}

/// `GRANT <role> TO <member>` keeping only `ADMIN OPTION`, in this server version's syntax.
fn grant_admin_only(role: &str, member: &str, pg16: bool) -> String {
    let options = if pg16 {
        "WITH ADMIN TRUE, INHERIT FALSE, SET FALSE"
    } else {
        "WITH ADMIN OPTION"
    };
    format!(
        "GRANT {} TO {} {options}",
        quote_ident(role),
        quote_ident(member)
    )
}

/// SQL in which `member` grants itself `owner` and acts as it, rolled back at the end.
fn act_as_owner_role_sql(owner: &str, member: &str, pg16: bool) -> String {
    let grant = if pg16 {
        format!(
            "GRANT {} TO {} WITH INHERIT FALSE, SET TRUE",
            quote_ident(owner),
            quote_ident(member)
        )
    } else {
        format!("GRANT {} TO {}", quote_ident(owner), quote_ident(member))
    };
    format!(
        "BEGIN; {grant}; SET LOCAL ROLE {}; SELECT 1; ROLLBACK;",
        quote_ident(owner)
    )
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn two_databases_install_with_their_own_migrators_and_cannot_reach_each_other() {
    let Some(psql_bin) = psql_binary() else {
        return;
    };
    let db_a = TestDb::non_superuser().await.expect("database A");
    let db_b = TestDb::non_superuser().await.expect("database B");
    let migrator_b = db_b.role_name().expect("migrator B").to_owned();
    let pg16 = server_version_num(&db_a).await >= 160_000;
    create_invoice_table(&db_a).await;
    create_invoice_table(&db_b).await;
    let dir_a = tempdir().expect("tempdir A");
    let dir_b = tempdir().expect("tempdir B");

    // B installs first; then A's migrator installs without superuser help.
    for (db, dir, name) in [(&db_b, &dir_b, "B"), (&db_a, &dir_a, "A")] {
        let migration = init_sql_migration(auditstream_std_cmd(), db.url(), dir.path());
        let out = psql_file(&psql_bin, db.url(), &migration);
        assert!(
            out.status.success(),
            "migrator {name} installs with psql -f: {}",
            stderr(&out)
        );
    }
    let owner_a = schema_owner(&db_a).await;
    let owner_b = schema_owner(&db_b).await;
    assert_eq!(owner_a, ddl::default_owner_role(db_a.database_name()));
    assert_eq!(owner_b, ddl::default_owner_role(db_b.database_name()));

    db_a.execute(&format!(
        "INSERT INTO public.invoice VALUES (1, 'open') {ACTOR_COMMENT}"
    ))
    .await
    .expect("audited write in A");

    // B's migration role connects to database A.
    let b_in_a = url_for_database(db_b.url(), db_a.database_name());
    let attempt = psql_command(
        &psql_bin,
        &b_in_a,
        &act_as_owner_role_sql(&owner_a, &migrator_b, pg16),
    );
    if pg16 {
        assert!(
            !attempt.status.success(),
            "B's migration role must not act as A's owner role on PostgreSQL 16+"
        );
        assert!(
            stderr(&attempt).contains(&format!("permission denied to grant role \"{owner_a}\"")),
            "{}",
            stderr(&attempt)
        );
    } else {
        // Documented PostgreSQL 15 boundary: a CREATEROLE role can grant itself any
        // non-superuser role, so every CREATEROLE role is trusted with every database.
        assert!(attempt.status.success(), "{}", stderr(&attempt));
    }
    let direct = psql_command(
        &psql_bin,
        &b_in_a,
        "UPDATE auditstream.changes SET actor = NULL",
    );
    assert!(
        !direct.status.success(),
        "B has no privileges on A's history"
    );
    assert_eq!(
        superuser_value(
            &psql_bin,
            &db_a,
            "SELECT string_agg(op || ' ' || (actor->>'id'), ',' ORDER BY id) FROM auditstream.changes"
        ),
        "INSERT usr_42",
        "A's history is unchanged"
    );

    assert_verify_ok(&superuser_url(&db_a), dir_a.path(), "verify A");
    assert_verify_ok(&superuser_url(&db_b), dir_b.path(), "verify B");

    // A superuser grants B ADMIN OPTION on A's owner role: verify in A reports it and points at
    // capture.migrator_roles.
    let grant = psql_command(
        &psql_bin,
        &superuser_url(&db_a),
        &grant_admin_only(&owner_a, &migrator_b, pg16),
    );
    assert!(grant.status.success(), "{}", stderr(&grant));
    let reported = verify(&superuser_url(&db_a), dir_a.path());
    assert_eq!(reported.status.code(), Some(1), "{}", stdout(&reported));
    let text = stdout(&reported);
    let expected_entry = if pg16 {
        format!("{migrator_b} (ADMIN, not a trusted migration role)")
    } else {
        format!("{migrator_b} (MEMBER, ADMIN)")
    };
    assert!(
        text.contains("unsafe_privileges") && text.contains(&expected_entry),
        "{text}"
    );
    assert!(text.contains("capture.migrator_roles"), "{text}");
    let revoke = psql_command(
        &psql_bin,
        &superuser_url(&db_a),
        &format!(
            "REVOKE {} FROM {}",
            quote_ident(&owner_a),
            quote_ident(&migrator_b)
        ),
    );
    assert!(revoke.status.success(), "{}", stderr(&revoke));
    assert_verify_ok(&superuser_url(&db_a), dir_a.path(), "verify A after REVOKE");
}

#[tokio::test]
async fn a_migration_role_that_does_not_own_the_database_is_trusted_once_listed() {
    let Some(psql_bin) = psql_binary() else {
        return;
    };
    let mut db = TestDb::new()
        .await
        .expect("database owned by the superuser");
    let pg16 = server_version_num(&db).await >= 160_000;
    let suffix = Uuid::new_v4().simple().to_string();
    let migrator = format!("separate_migrator_{suffix}");
    let password = format!("pw_{suffix}");
    db.track_role(&migrator);
    db.execute_batch(&format!(
        "CREATE ROLE {m} LOGIN CREATEROLE PASSWORD '{password}'; \
         GRANT CREATE ON DATABASE {d} TO {m}; \
         GRANT CREATE ON SCHEMA public TO {m}",
        m = quote_ident(&migrator),
        d = quote_ident(db.database_name()),
    ))
    .await
    .expect("a CREATEROLE migration role that does not own the database");
    let migrator_url = url_as_role(db.url(), &migrator, &password);
    let table = psql_command(
        &psql_bin,
        &migrator_url,
        "CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL)",
    );
    assert!(table.status.success(), "{}", stderr(&table));
    let dir = tempdir().expect("tempdir");
    let migration = init_sql_migration(auditstream_std_cmd(), &migrator_url, dir.path());
    let out = psql_file(&psql_bin, &migrator_url, &migration);
    assert!(out.status.success(), "{}", stderr(&out));

    if !pg16 {
        // PostgreSQL 15 records no membership for the role that created the owner role.
        assert_verify_ok(db.url(), dir.path(), "verify on PostgreSQL 15");
        return;
    }
    let reported = verify(db.url(), dir.path());
    assert_eq!(reported.status.code(), Some(1), "{}", stdout(&reported));
    let text = stdout(&reported);
    for needle in [
        format!("{migrator} (ADMIN, not a trusted migration role)"),
        "verify trusts only the database owner".to_owned(),
        format!("migrator_roles = [\"{migrator}\"]"),
    ] {
        assert!(text.contains(&needle), "{needle}: {text}");
    }

    let config_path = dir.path().join("auditstream.toml");
    let config = fs::read_to_string(&config_path).expect("read auditstream.toml");
    let config = config.replacen(
        "[capture]",
        &format!("[capture]\nmigrator_roles = [\"{migrator}\"]"),
        1,
    );
    fs::write(&config_path, config).expect("write auditstream.toml");
    assert_verify_ok(db.url(), dir.path(), "verify with capture.migrator_roles");
}

/// Writes the v0.1.0 migration for `db` into `dir` with `legacy` standing in for the shared
/// `auditstream_owner` role, so the test never touches that role on a shared server.
fn v0_1_0_migration(v0_1_0: &Path, db: &TestDb, dir: &TempDir, legacy: &str) -> PathBuf {
    let migration = init_sql_migration(clean_cmd(v0_1_0), db.url(), dir.path());
    let sql = fs::read_to_string(&migration).expect("read v0.1.0 migration");
    assert!(
        sql.contains(V0_1_OWNER_ROLE),
        "v0.1.0 uses auditstream_owner"
    );
    fs::write(&migration, sql.replace(V0_1_OWNER_ROLE, legacy)).expect("write migration");
    migration
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn databases_installed_by_the_v0_1_0_cli_upgrade_to_their_own_owner_roles() {
    let (Some(psql_bin), Some(v0_1_0)) = (psql_binary(), v0_1_0_binary()) else {
        return;
    };
    let mut db_c = TestDb::non_superuser().await.expect("database C");
    let db_a = TestDb::non_superuser().await.expect("database A");
    let migrator_c = db_c.role_name().expect("migrator C").to_owned();
    let migrator_a = db_a.role_name().expect("migrator A").to_owned();
    let pg16 = server_version_num(&db_a).await >= 160_000;
    let legacy = format!("legacy_owner_{}", Uuid::new_v4().simple());
    db_c.track_role(&legacy);
    // A role no migration role created, for example one the platform provisions.
    let unrelated = format!("unrelated_{}", Uuid::new_v4().simple());
    db_c.track_role(&unrelated);
    let created = psql_command(
        &psql_bin,
        &superuser_url(&db_c),
        &format!("CREATE ROLE {} NOLOGIN", quote_ident(&unrelated)),
    );
    assert!(created.status.success(), "{}", stderr(&created));
    create_invoice_table(&db_c).await;
    create_invoice_table(&db_a).await;
    let dir_c = tempdir().expect("tempdir C");
    let dir_a = tempdir().expect("tempdir A");

    // v0.1.0: C installs first and creates the shared role.
    let migration_c = v0_1_0_migration(&v0_1_0, &db_c, &dir_c, &legacy);
    let out = psql_file(&psql_bin, db_c.url(), &migration_c);
    assert!(
        out.status.success(),
        "v0.1.0 install in C: {}",
        stderr(&out)
    );
    let migration_a = v0_1_0_migration(&v0_1_0, &db_a, &dir_a, &legacy);
    let out = psql_file(&psql_bin, db_a.url(), &migration_a);
    if pg16 {
        assert!(
            !out.status.success(),
            "on PostgreSQL 16+, v0.1.0 installs a second database only after a superuser grant"
        );
        assert!(
            stderr(&out).contains(&format!("permission denied to grant role \"{legacy}\"")),
            "{}",
            stderr(&out)
        );
        let admin_grant = psql_command(
            &psql_bin,
            &superuser_url(&db_a),
            &grant_admin_only(&legacy, &migrator_a, true),
        );
        assert!(admin_grant.status.success(), "{}", stderr(&admin_grant));
        let out = psql_file(&psql_bin, db_a.url(), &migration_a);
        assert!(
            out.status.success(),
            "v0.1.0 install in A: {}",
            stderr(&out)
        );
    } else {
        assert!(
            out.status.success(),
            "v0.1.0 install in A: {}",
            stderr(&out)
        );
    }
    for db in [&db_c, &db_a] {
        db.execute(&format!(
            "INSERT INTO public.invoice VALUES (1, 'open') {ACTOR_COMMENT}"
        ))
        .await
        .expect("audited write on v0.1.0");
    }

    // The new verify flags the v0.1 install until it is upgraded.
    let before = verify(&superuser_url(&db_a), dir_a.path());
    assert_eq!(before.status.code(), Some(1), "{}", stdout(&before));
    assert!(
        stdout(&before).contains("invalid_ownership"),
        "{}",
        stdout(&before)
    );

    // Objects, column defaults, grants and a policy added to A's audit schema as the shared role,
    // before A upgrades.
    let added = psql_command(
        &psql_bin,
        &superuser_url(&db_a),
        &format!(
            "SET ROLE {legacy}; \
             CREATE VIEW auditstream.recent_changes AS SELECT id, op FROM auditstream.changes; \
             ALTER TABLE auditstream.changes \
               ALTER COLUMN xact_id SET DEFAULT '1'::xid8, \
               ALTER COLUMN occurred_at SET DEFAULT pg_catalog.clock_timestamp() - interval '400 days'; \
             GRANT USAGE ON SCHEMA auditstream TO {c}, {u}; \
             GRANT SELECT ON auditstream.changes TO {c}, {u}; \
             GRANT EXECUTE ON FUNCTION auditstream.log_event(text, jsonb, jsonb) TO {u}; \
             ALTER TABLE auditstream.changes ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY hide_deletes ON auditstream.changes FOR SELECT USING (op <> 'DELETE'); \
             RESET ROLE;",
            legacy = quote_ident(&legacy),
            c = quote_ident(&migrator_c),
            u = quote_ident(&unrelated),
        ),
    );
    assert!(added.status.success(), "{}", stderr(&added));
    let before = stdout(&verify(&superuser_url(&db_a), dir_a.path()));
    assert!(
        before.contains("column xact_id has DEFAULT '1'::xid8, expected pg_current_xact_id()"),
        "{before}"
    );
    assert!(
        before.contains(&format!("{unrelated} (SELECT)")),
        "{before}"
    );

    // Upgrade A with the new CLI, applied by A's migrator. It refuses the view, which Auditstream
    // does not create, until it is removed.
    let upgrade_a = init_sql_migration(auditstream_std_cmd(), db_a.url(), dir_a.path());
    assert_ne!(upgrade_a, migration_a, "init writes a new migration");
    let refused = psql_file(&psql_bin, db_a.url(), &upgrade_a);
    assert!(!refused.status.success(), "the upgrade must stop");
    assert!(
        stderr(&refused).contains("view auditstream.recent_changes"),
        "{}",
        stderr(&refused)
    );
    let drop_view = psql_command(
        &psql_bin,
        &superuser_url(&db_a),
        "DROP VIEW auditstream.recent_changes",
    );
    assert!(drop_view.status.success(), "{}", stderr(&drop_view));
    let out = psql_file(&psql_bin, db_a.url(), &upgrade_a);
    assert!(out.status.success(), "upgrade A: {}", stderr(&out));
    let owner_a = ddl::default_owner_role(db_a.database_name());
    assert_eq!(schema_owner(&db_a).await, owner_a);
    if pg16 {
        // C's migration role holds ADMIN OPTION on the shared role, so the upgrade revokes what
        // it was granted. (PostgreSQL 15 records no membership for C's migration role.)
        assert_eq!(
            superuser_value(
                &psql_bin,
                &db_a,
                &format!(
                    "SELECT pg_catalog.has_schema_privilege('{migrator_c}', 'auditstream', 'USAGE')::text \
                     || ',' || pg_catalog.has_table_privilege('{migrator_c}', 'auditstream.changes', 'SELECT')::text"
                )
            ),
            "false,false"
        );
    }
    let legacy_objects = format!(
        "SELECT count(*) FROM pg_catalog.pg_shdepend s \
          WHERE s.refobjid = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = '{legacy}') \
            AND s.deptype = 'o' \
            AND s.dbid = (SELECT oid FROM pg_catalog.pg_database \
                           WHERE datname = pg_catalog.current_database())"
    );
    assert_eq!(superuser_value(&psql_bin, &db_a, &legacy_objects), "0");
    assert_eq!(
        superuser_value(
            &psql_bin,
            &db_a,
            &format!(
                "SELECT pg_catalog.has_schema_privilege('{unrelated}', 'auditstream', 'USAGE')::text \
                 || ',' || pg_catalog.has_table_privilege('{unrelated}', 'auditstream.changes', 'SELECT')::text \
                 || ',' || pg_catalog.has_function_privilege('{unrelated}', 'auditstream.log_event(text, jsonb, jsonb)', 'EXECUTE')::text"
            )
        ),
        "false,false,false",
        "the upgrade keeps privileges for the configured roles only"
    );
    db_a.execute(&format!(
        "UPDATE public.invoice SET status = 'paid' WHERE id = 1 {ACTOR_COMMENT}"
    ))
    .await
    .expect("capture after the upgrade");
    assert_eq!(
        superuser_value(
            &psql_bin,
            &db_a,
            "SELECT (xact_id::text::bigint > 1)::text || ',' \
                    || (occurred_at > pg_catalog.now() - interval '1 day')::text \
               FROM auditstream.changes ORDER BY id DESC LIMIT 1"
        ),
        "true,true",
        "the upgrade restores the column defaults"
    );
    assert_eq!(
        superuser_value(
            &psql_bin,
            &db_a,
            "SELECT string_agg(op || ' ' || (actor->>'id'), ',' ORDER BY id) FROM auditstream.changes"
        ),
        "INSERT usr_42,UPDATE usr_42",
        "the upgrade keeps the v0.1 history"
    );
    let after = assert_verify_ok(
        &superuser_url(&db_a),
        dir_a.path(),
        "verify A after the upgrade",
    );
    assert!(
        after.contains("[info]") && after.contains("rls_policy") && after.contains("hide_deletes"),
        "the policy stays and is listed for review: {after}"
    );

    // After the upgrade, neither the shared role nor C's migration role can act on A's history.
    let as_legacy = psql_command(
        &psql_bin,
        &superuser_url(&db_a),
        &format!(
            "BEGIN; SET LOCAL ROLE {}; UPDATE auditstream.changes SET actor = NULL; ROLLBACK;",
            quote_ident(&legacy)
        ),
    );
    assert!(
        !as_legacy.status.success(),
        "the shared role lost A's history"
    );
    assert!(
        stderr(&as_legacy).contains("permission denied for schema auditstream"),
        "{}",
        stderr(&as_legacy)
    );
    if pg16 {
        let c_in_a = url_for_database(db_c.url(), db_a.database_name());
        let attempt = psql_command(
            &psql_bin,
            &c_in_a,
            &act_as_owner_role_sql(&owner_a, &migrator_c, true),
        );
        assert!(
            !attempt.status.success(),
            "C's migration role cannot act as A's owner role"
        );
    }

    // C keeps working on the shared role until it is upgraded too.
    db_c.execute(&format!(
        "UPDATE public.invoice SET status = 'paid' WHERE id = 1 {ACTOR_COMMENT}"
    ))
    .await
    .expect("capture in C before its upgrade");
    let upgrade_c = init_sql_migration(auditstream_std_cmd(), db_c.url(), dir_c.path());
    let out = psql_file(&psql_bin, db_c.url(), &upgrade_c);
    assert!(out.status.success(), "upgrade C: {}", stderr(&out));
    assert_eq!(
        schema_owner(&db_c).await,
        ddl::default_owner_role(db_c.database_name())
    );
    assert_verify_ok(
        &superuser_url(&db_c),
        dir_c.path(),
        "verify C after the upgrade",
    );

    // Once every database is upgraded, the shared role owns nothing and can be dropped.
    let drop = psql_command(
        &psql_bin,
        db_c.admin_url(),
        &format!("DROP ROLE {}", quote_ident(&legacy)),
    );
    assert!(drop.status.success(), "{}", stderr(&drop));
}
