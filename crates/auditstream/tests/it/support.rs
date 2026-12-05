//! Shared test helpers for `auditstream` CLI integration tests.

use std::path::Path;
use std::process::Command;
use std::{env, fs};

use auditstream_pg::ddl::{self, DdlOptions};
use auditstream_pg::migrations::{self, drizzle::STATEMENT_BREAKPOINT};
use auditstream_pg::triggers::TableTriggerSpec;
use auditstream_testkit::{TestDb, alembic};

/// Builds a fresh `auditstream` [`Command`] with all `AUDITSTREAM_*` variables and `DATABASE_URL` removed.
pub(crate) fn auditstream_std_cmd() -> Command {
    let bin = env::var_os("CARGO_BIN_EXE_auditstream")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_auditstream").into());
    let mut cmd = Command::new(bin);
    for (key, _) in env::vars() {
        if key.starts_with("AUDITSTREAM_") || key == "DATABASE_URL" {
            cmd.env_remove(key);
        }
    }
    cmd
}

/// Builds an [`assert_cmd::Command`] wrapping [`auditstream_std_cmd`].
pub(crate) fn auditstream_cmd() -> assert_cmd::Command {
    assert_cmd::Command::from_std(auditstream_std_cmd())
}

/// Applies the file as a transactional migration runner would.
pub(crate) async fn apply_generated_migration(db: &TestDb, format: &str, path: &Path) {
    let sql = fs::read_to_string(path).expect("read generated migration");
    if format == "drizzle" {
        let chunks = std::iter::once("BEGIN")
            .chain(sql.split(STATEMENT_BREAKPOINT))
            .chain(std::iter::once("COMMIT"))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        db.execute_statements(&chunks)
            .await
            .expect("apply Drizzle migration");
    } else if format == "alembic" {
        // `alembic upgrade head`: one transaction, one `exec_driver_sql` call per statement.
        db.execute_statements(&alembic::statement_sql(&sql))
            .await
            .expect("apply Alembic revision");
    } else {
        db.execute_batch(&sql)
            .await
            .expect("apply Prisma/SQL migration");
    }
}

/// The project of `alembic init --template generic alembic`: `alembic.ini` at the root, whose
/// `script_location` is `%(here)s/alembic`, and the versions directory `alembic/versions`.
pub(crate) fn alembic_init_layout(dir: &Path) {
    fs::create_dir_all(dir.join("alembic/versions")).expect("create alembic/versions");
    fs::write(
        dir.join("alembic.ini"),
        "# A generic, single-database configuration.\n\n[alembic]\n\
         script_location = %(here)s/alembic\n\
         prepend_sys_path = .\n\
         path_separator = os\n\
         sqlalchemy.url = driver://user:pass@localhost/dbname\n\n\
         [loggers]\nkeys = root,sqlalchemy,alembic\n",
    )
    .expect("write alembic.ini");
}

/// The path of the migration file among the lines `auditstream init` printed.
pub(crate) fn generated_migration(dir: &Path, stdout: &str) -> std::path::PathBuf {
    stdout
        .lines()
        .map(str::trim)
        .map(|l| dir.join(l))
        .find(|p| p.extension().is_some_and(|e| e == "sql" || e == "py"))
        .expect("generated migration path")
}

/// `plain_sql` migration at tag `auditstream-v0.1.0`, whose `log_event()` only checks the length
/// of `action`, that it is not only spaces, and that it is no reserved name once spaces are
/// trimmed.
const V0_1_0_PLAIN_SQL: &str =
    include_str!("../../../auditstream-pg/tests/it/fixtures/v0.1.0/plain_sql.sql");

/// Actions that `log_event()` of v0.1.0 stores and the current write rule rejects (#225),
/// including the whitespace-only action and the padded reserved names that v0.1.0's own reader
/// already rejected.
pub(crate) const LEGACY_ACTIONS: [&str; 11] = [
    " user.login",
    "user.login ",
    "user\u{1b}[31m.login",
    "user\u{0085}.login",
    "\u{00A0}user.login",
    "user.login\u{3000}",
    "\t",
    "\n\t\r",
    "insert\t",
    "\tINSERT",
    "INSERT\u{1b}",
];

/// Installs the v0.1.0 migration on fresh `invoice` and `line_item` tables, with its own owner
/// and application roles (dropped with `db`), and returns the application role.
pub(crate) async fn install_v0_1_0(db: &mut TestDb) -> String {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let legacy = format!("legacy_owner_{}", db.database_name());
    let app_role = format!("legacy_app_{}", db.database_name());
    db.execute(&format!(
        "CREATE ROLE {} NOLOGIN",
        ddl::quote_ident(&app_role)
    ))
    .await
    .expect("create app role");
    db.track_role(&app_role);
    db.track_role(&legacy);
    db.execute_batch(
        "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, password_hash text); \
         CREATE TABLE public.line_item (id int PRIMARY KEY, invoice_id int, qty int)",
    )
    .await
    .expect("tables");
    db.execute_batch(
        &V0_1_0_PLAIN_SQL
            .replace("auditstream_owner", &legacy)
            .replace("app_user", &app_role),
    )
    .await
    .expect("v0.1.0 install");
    app_role
}

/// Records `action` through the installed `auditstream.log_event()`.
pub(crate) async fn log_event(db: &TestDb, action: &str) {
    db.execute(&format!(
        "SELECT auditstream.log_event({})",
        ddl::quote_literal(action)
    ))
    .await
    .unwrap_or_else(|err| panic!("log_event({action:?}): {err}"));
}

/// Applies this release's migration over the v0.1.0 install of [`install_v0_1_0`].
pub(crate) async fn upgrade_v0_1_0(db: &TestDb, app_role: &str) {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let tables = [
        TableTriggerSpec::new(
            "public",
            "invoice",
            vec!["id".to_owned()],
            vec!["password_hash".to_owned()],
        ),
        TableTriggerSpec::new("public", "line_item", vec!["id".to_owned()], Vec::new()),
    ];
    let sql = migrations::render_install_sql(
        &DdlOptions::new(ddl::DEFAULT_SCHEMA, vec![app_role.to_owned()]),
        &tables,
    )
    .expect("render upgrade");
    db.execute_batch(&sql)
        .await
        .expect("upgrade v0.1.0 install");
}
