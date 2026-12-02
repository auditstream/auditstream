//! The CLI, and the migrations it generates, in a database whose owner planted operators,
//! functions, catalog look-alikes and same-name tables, and put its own schemas ahead of
//! `pg_catalog` on the database's `search_path`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use auditstream_testkit::{TestDb, alembic};
use serde_json::Value;
use tempfile::tempdir;

use crate::support::{
    alembic_init_layout, apply_generated_migration, auditstream_cmd, generated_migration,
};

/// Audited tables `public.invoice` (named bare on the command line) and the partitioned
/// `shop.orders` (named qualified), each with a same-name table in the other schema:
/// `shop.invoice` precedes `public.invoice` on the database's `search_path`, and `public.orders`
/// is planted next to `shop.orders`.
const TABLES: &str = "CREATE SCHEMA shop; \
    CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL); \
    CREATE TABLE shop.invoice (id int PRIMARY KEY, status text NOT NULL); \
    CREATE TABLE shop.orders (id int NOT NULL, region text NOT NULL, total int NOT NULL, \
      PRIMARY KEY (id, region)) PARTITION BY LIST (region); \
    CREATE TABLE shop.orders_eu PARTITION OF shop.orders FOR VALUES IN ('eu'); \
    CREATE TABLE shop.orders_other PARTITION OF shop.orders DEFAULT; \
    CREATE TABLE public.orders (id int PRIMARY KEY, total int NOT NULL);";

/// The database owner's `search_path`: both of its schemas before the system catalogs.
const OWNER_SEARCH_PATH: &str = "shop, public, pg_catalog";

/// Every schema-qualified table that has a trigger of its own (not internal, not cloned from a
/// partitioned parent), outside the audit schema.
const TRIGGERED_TABLES: &str = "\
SELECT n.nspname::pg_catalog.text OPERATOR(pg_catalog.||) '.' OPERATOR(pg_catalog.||) c.relname::pg_catalog.text \
  FROM pg_catalog.pg_trigger t \
  JOIN pg_catalog.pg_class c ON c.oid OPERATOR(pg_catalog.=) t.tgrelid \
  JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace \
 WHERE NOT t.tgisinternal AND t.tgparentid OPERATOR(pg_catalog.=) 0 \
   AND n.nspname OPERATOR(pg_catalog.<>) 'auditstream' \
 GROUP BY 1 ORDER BY 1";

/// Every captured change as `<schema>.<table> <id>`.
const CAPTURED_ROWS: &str = "\
SELECT c.schema_name OPERATOR(pg_catalog.||) '.' OPERATOR(pg_catalog.||) c.table_name \
       OPERATOR(pg_catalog.||) ' ' OPERATOR(pg_catalog.||) (c.after OPERATOR(pg_catalog.->>) 'id') \
  FROM auditstream.changes c ORDER BY 1";

fn run_ok(dir: &Path, db: &TestDb, args: &[&str]) -> String {
    let out = auditstream_cmd()
        .current_dir(dir)
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(args)
        .output()
        .expect("run auditstream");
    assert!(
        out.status.success(),
        "{args:?}: exit {:?}, stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

async fn assert_no_hits(db: &TestDb, phase: &str) {
    assert_eq!(
        db.search_path_hijack_hits().await.expect("read hits"),
        Vec::<String>::new(),
        "{phase} ran planted objects"
    );
}

fn history_tables(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let event: Value = serde_json::from_str(l).expect("history JSON line");
            format!(
                "{}.{}",
                event["schema_name"].as_str().expect("schema_name"),
                event["table_name"].as_str().expect("table_name")
            )
        })
        .collect()
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn cli_resolves_bare_tables_in_public_and_binds_no_planted_object() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");

    for format in ["sql", "prisma", "drizzle", "alembic"] {
        let mut db = TestDb::new().await.expect("create TestDb");
        db.execute_batch(TABLES).await.expect("create tables");
        db.plant_search_path_hijacks()
            .await
            .expect("plant search_path hijacks");
        db.set_database_search_path(OWNER_SEARCH_PATH)
            .await
            .expect("set the owner's database search_path");
        let dir = tempdir().expect("tempdir");
        if format == "alembic" {
            alembic_init_layout(dir.path());
        }

        let stdout = run_ok(
            dir.path(),
            &db,
            &[
                "init",
                "--migrations",
                format,
                "--table",
                "invoice",
                "--table",
                "shop.orders",
            ],
        );
        assert_no_hits(&db, &format!("{format}: init")).await;
        let sql_file = generated_migration(dir.path(), &stdout);
        let sql = fs::read_to_string(&sql_file).expect("read generated migration");
        let manifest = sql
            .lines()
            .find_map(|l| {
                l.strip_prefix("-- auditstream:manifest ")
                    .or_else(|| l.strip_prefix("# auditstream:manifest "))
            })
            .expect("manifest line");
        let manifest: Value = serde_json::from_str(manifest).expect("manifest JSON");
        let selected: Vec<String> = manifest["tables"]
            .as_array()
            .expect("manifest tables")
            .iter()
            .map(|t| {
                format!(
                    "{}.{}",
                    t["schema"].as_str().unwrap_or_default(),
                    t["table"].as_str().unwrap_or_default()
                )
            })
            .collect();
        assert_eq!(
            selected,
            ["public.invoice", "shop.orders"],
            "{format}: a bare --table names a table in public"
        );

        // A superuser migration runner whose session uses the owner's search_path.
        apply_generated_migration(&db, format, &sql_file).await;
        assert_no_hits(&db, &format!("{format}: applying the migration")).await;
        assert_eq!(
            db.query_strings(TRIGGERED_TABLES)
                .await
                .expect("read triggered tables"),
            ["public.invoice", "shop.orders"],
            "{format}: triggers installed on the decoys"
        );

        let verified = run_ok(dir.path(), &db, &["verify", "--format", "json"]);
        let verified: Value = serde_json::from_str(&verified).expect("verify JSON");
        let errors: Vec<&Value> = verified["findings"]
            .as_array()
            .expect("verify findings")
            .iter()
            .filter(|f| f["severity"] != "warning")
            .collect();
        assert!(errors.is_empty(), "{format}: verify: {verified}");
        run_ok(dir.path(), &db, &["status"]);
        assert_no_hits(&db, &format!("{format}: verify or status")).await;

        // The application writes with its own search_path, where bare `invoice` is `shop.invoice`
        // and bare `orders` is `shop.orders`.
        for write in [
            "INSERT INTO invoice VALUES (1, 'decoy')",
            "INSERT INTO public.invoice VALUES (2, 'open')",
            "INSERT INTO orders VALUES (3, 'eu', 10)",
            "INSERT INTO public.orders VALUES (4, 20)",
        ] {
            db.execute(write).await.expect(write);
        }
        assert_eq!(
            db.query_strings(CAPTURED_ROWS)
                .await
                .expect("read captured rows"),
            ["public.invoice 2", "shop.orders 3"],
            "{format}: captured writes"
        );

        let history = run_ok(
            dir.path(),
            &db,
            &["history", "--table", "invoice", "--format", "json"],
        );
        assert_eq!(history_tables(&history), ["public.invoice"], "{format}");
        let history = run_ok(
            dir.path(),
            &db,
            &["history", "--table", "shop.orders", "--format", "json"],
        );
        assert_eq!(history_tables(&history), ["shop.orders"], "{format}");
        // Export reads only below the cluster's snapshot xmin, which concurrent tests can hold back.
        let deadline = Instant::now() + Duration::from_secs(15);
        let exported = loop {
            let exported = run_ok(dir.path(), &db, &["export"]);
            if exported.lines().filter(|l| !l.trim().is_empty()).count() >= 2
                || Instant::now() >= deadline
            {
                break exported;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(
            exported.lines().filter(|l| !l.trim().is_empty()).count(),
            2,
            "{format}: export: {exported}"
        );
        assert_no_hits(&db, &format!("{format}: writes, history or export")).await;
    }
}

fn running_in_ci() -> bool {
    env::var_os("CI").is_some_and(|value| !value.is_empty() && value != "false")
}

/// `psql` (`AUDITSTREAM_TEST_PSQL` or `PATH`); `None`, after a note, when it is missing outside CI.
fn psql_binary() -> Option<PathBuf> {
    let candidate = env::var_os("AUDITSTREAM_TEST_PSQL").unwrap_or_else(|| OsString::from("psql"));
    let works = Command::new(&candidate)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    if !works {
        assert!(!running_in_ci(), "psql is required in CI");
        eprintln!("skipping: psql not found");
    }
    works.then(|| PathBuf::from(candidate))
}

/// `psql -f` without `-1` or `ON_ERROR_STOP`, which runs each statement on its own and ignores
/// errors, on each generated file in a database whose owner planted objects and set a hostile
/// `search_path`: the Prisma and Drizzle files, and the statements of the Alembic revision, end
/// the session at the pin check before any change, so psql exits with status 2, and then apply
/// with `psql -1 -v ON_ERROR_STOP=1`; the sql file opens its own transaction and applies either
/// way. No planted object runs.
#[tokio::test]
async fn psql_without_a_transaction_stops_before_any_change() {
    let Some(psql) = psql_binary() else {
        return;
    };
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");

    for format in ["prisma", "drizzle", "sql", "alembic"] {
        let mut db = TestDb::new().await.expect("create TestDb");
        db.execute_batch("CREATE TABLE public.invoice (id int PRIMARY KEY, status text NOT NULL);")
            .await
            .expect("create table");
        db.plant_search_path_hijacks()
            .await
            .expect("plant search_path hijacks");
        db.set_database_search_path(OWNER_SEARCH_PATH)
            .await
            .expect("set the owner's database search_path");
        let dir = tempdir().expect("tempdir");
        if format == "alembic" {
            alembic_init_layout(dir.path());
        }
        let stdout = run_ok(
            dir.path(),
            &db,
            &["init", "--migrations", format, "--table", "invoice"],
        );
        let mut sql_file = generated_migration(dir.path(), &stdout);
        if format == "alembic" {
            // The revision's statements, one per `psql` statement: an `env.py` that autocommits
            // sends each of them on its own.
            let revision = fs::read_to_string(&sql_file).expect("read revision");
            sql_file = dir.path().join("revision_statements.sql");
            let script = alembic::statement_sql(&revision).join(";\n");
            fs::write(&sql_file, script + ";\n").expect("write the statements");
        }
        let audit_schema = || async {
            db.query_strings(
                "SELECT COALESCE(pg_catalog.to_regnamespace('auditstream')::pg_catalog.text, 'none')",
            )
            .await
            .expect("look up the audit schema")
        };

        let loose = Command::new(&psql)
            .args(["-X", "-q", "-d", db.url(), "-f"])
            .arg(&sql_file)
            .output()
            .expect("run psql -f");
        let stderr = String::from_utf8_lossy(&loose.stderr);
        if format == "sql" {
            assert!(loose.status.success(), "{format}: {stderr}");
        } else {
            assert_eq!(loose.status.code(), Some(2), "{format}: {stderr}");
            assert!(
                stderr.contains("Auditstream setup is not running in one transaction"),
                "{format}: {stderr}"
            );
            assert_eq!(audit_schema().await, ["none"], "{format}: installed");
            assert_no_hits(&db, &format!("{format}: psql -f")).await;

            let tx = Command::new(&psql)
                .args([
                    "-X",
                    "-q",
                    "-1",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-d",
                    db.url(),
                    "-f",
                ])
                .arg(&sql_file)
                .output()
                .expect("run psql -1 -f");
            assert!(
                tx.status.success(),
                "{format}: {}",
                String::from_utf8_lossy(&tx.stderr)
            );
        }
        assert_eq!(
            audit_schema().await,
            ["auditstream"],
            "{format}: not installed"
        );
        assert_no_hits(&db, &format!("{format}: applying the migration")).await;
    }
}
