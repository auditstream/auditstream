//! Integration tests for `auditstream init` (F2).

use std::fs;
use std::path::PathBuf;

use auditstream_testkit::TestDb;
use insta_cmd::assert_cmd_snapshot;
use predicates::prelude::*;
use tempfile::tempdir;

use crate::support::{apply_generated_migration, auditstream_cmd, auditstream_std_cmd};

async fn create_fixture_tables(db: &TestDb) {
    db.execute_batch(
        "CREATE TABLE public.invoice ( \
           id integer PRIMARY KEY, \
           status text NOT NULL, \
           password_hash text \
         ); \
         CREATE TABLE public.line_item ( \
           id integer PRIMARY KEY, \
           invoice_id integer NOT NULL, \
           qty integer NOT NULL \
         ); \
         CREATE TABLE public.customer ( \
           id integer PRIMARY KEY, \
           tier text NOT NULL \
         );",
    )
    .await
    .expect("create fixture tables");
}

#[test]
fn init_help_matches_snapshot() {
    let mut cmd = auditstream_std_cmd();
    cmd.args(["init", "--help"]);
    assert_cmd_snapshot!(cmd);
}

#[tokio::test]
async fn no_table_selected_exits_2_and_lists_discovered_tables_on_stderr() {
    let db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let dir = tempdir().expect("tempdir");

    auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["init", "--migrations", "sql"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("public.customer"))
        .stderr(predicate::str::contains("public.invoice"))
        .stderr(predicate::str::contains("public.line_item"));

    // Under `--log-format json`, every stderr line (both discovered tables and exit-2 error) is JSON.
    let json_out = auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["--log-format", "json", "init", "--migrations", "sql"])
        .output()
        .expect("run init --log-format json");
    assert_eq!(json_out.status.code(), Some(2));
    assert_eq!(json_out.stdout.as_slice(), b"");
    let stderr = String::from_utf8(json_out.stderr).expect("utf8 stderr");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 JSON lines, got: {stderr}");
    let first: serde_json::Value = serde_json::from_str(lines[0]).expect("valid JSON info line");
    assert_eq!(first["level"], "INFO");
    let first_msg = first["message"].as_str().expect("info message");
    assert!(first_msg.contains("public.invoice"), "{first_msg}");
    let second: serde_json::Value = serde_json::from_str(lines[1]).expect("valid JSON error line");
    assert_eq!(second["level"], "ERROR");
    assert_eq!(second["exit_code"], 2);
}

#[tokio::test]
async fn unknown_table_and_unknown_excluded_column_exit_2_and_name_them() {
    let db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let dir = tempdir().expect("tempdir");

    auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args([
            "init",
            "--migrations",
            "sql",
            "--table",
            "public.does_not_exist",
        ])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("public.does_not_exist"));

    auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args([
            "init",
            "--migrations",
            "sql",
            "--table",
            "public.invoice",
            "--exclude",
            "public.invoice.no_such_col",
        ])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("public.invoice.no_such_col"));

    // Primary key columns must also be rejected in `--exclude` and in `auditstream.toml`.
    auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args([
            "init",
            "--migrations",
            "sql",
            "--table",
            "public.invoice",
            "--exclude",
            "public.invoice.id",
        ])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("primary key"))
        .stderr(predicate::str::contains("public.invoice.id"));

    fs::write(
        dir.path().join("auditstream.toml"),
        "[capture]\ntables = [\"public.invoice\"]\nexclude = [\"public.invoice.id\"]\n",
    )
    .expect("write config with PK exclusion");
    auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["init", "--migrations", "sql", "--dry-run"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("primary key"))
        .stderr(predicate::str::contains("public.invoice.id"));
}

#[tokio::test]
async fn dry_run_prints_sql_to_stdout_and_writes_no_files() {
    let db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let dir = tempdir().expect("tempdir");

    auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args([
            "init",
            "--migrations",
            "sql",
            "--table",
            "public.invoice",
            "--exclude",
            "public.invoice.password_hash",
            "--dry-run",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("CREATE SCHEMA IF NOT EXISTS"))
        .stdout(predicate::str::contains(r#"ON "public"."invoice""#))
        .stdout(predicate::str::contains("password_hash"));

    assert!(
        !dir.path().join("migrations").exists(),
        "dry-run must not create migration directory"
    );
    assert!(
        !dir.path().join("auditstream.toml").exists(),
        "dry-run must not create auditstream.toml"
    );
}

#[tokio::test]
async fn creates_and_updates_config_preserving_comments_and_other_keys_without_secrets() {
    let db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let dir = tempdir().expect("tempdir");

    // 1. Fresh run creates auditstream.toml with [capture] and [migrations], never database_url.
    let out = auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args([
            "init",
            "--migrations",
            "sql",
            "--table",
            "public.invoice",
            "--exclude",
            "public.invoice.password_hash",
        ])
        .output()
        .expect("run initial init");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout_paths: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(PathBuf::from)
        .collect();
    assert_eq!(stdout_paths.len(), 1);
    assert!(dir.path().join(&stdout_paths[0]).exists());

    let created_toml =
        fs::read_to_string(dir.path().join("auditstream.toml")).expect("read created config");
    assert!(created_toml.contains("[capture]"));
    assert!(created_toml.contains("public.invoice"));
    assert!(created_toml.contains("public.invoice.password_hash"));
    assert!(created_toml.contains("[migrations]"));
    assert!(created_toml.contains(r#"format = "sql""#));
    assert!(created_toml.contains(r#"dir = "migrations""#));
    assert!(
        !created_toml.contains("database_url"),
        "init must never write database_url into auditstream.toml"
    );

    // 2. Re-running with identical selection (using auditstream.toml) writes nothing and says "up to date".
    auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["init"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("up to date"));

    // 3. Seed comments, schema, and [export] into auditstream.toml, then change selection via flags.
    let annotated_toml = "\
# Team configuration comment
schema = \"auditstream\"

[capture]
# Existing capture comment
tables = [\"public.invoice\"]
exclude = [\"public.invoice.password_hash\"]

[migrations]
format = \"sql\"
dir = \"migrations\"

# Export settings must stay untouched
[export]
cursor_file = \".auditstream.cursor\"
batch_size = 500
";
    fs::write(dir.path().join("auditstream.toml"), annotated_toml).expect("write annotated toml");

    let out2 = auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args([
            "init",
            "--table",
            "public.invoice",
            "--table",
            "public.line_item",
        ])
        .output()
        .expect("run updated init");
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );

    let updated_toml =
        fs::read_to_string(dir.path().join("auditstream.toml")).expect("read updated config");
    assert!(updated_toml.contains("# Team configuration comment"));
    assert!(updated_toml.contains("# Existing capture comment"));
    assert!(updated_toml.contains("# Export settings must stay untouched"));
    assert!(updated_toml.contains(r#"cursor_file = ".auditstream.cursor""#));
    assert!(updated_toml.contains("batch_size = 500"));
    assert!(updated_toml.contains("public.line_item"));
    assert!(!updated_toml.contains("database_url"));
}

#[tokio::test]
async fn per_format_generated_migrations_capture_writes_without_excluded_column() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");

    for (format, default_dir) in [
        ("prisma", "prisma/migrations"),
        ("drizzle", "drizzle"),
        ("sql", "migrations"),
    ] {
        let db = TestDb::new().await.expect("create TestDb");
        create_fixture_tables(&db).await;
        let dir = tempdir().expect("tempdir");

        let out = auditstream_cmd()
            .current_dir(dir.path())
            .env("AUDITSTREAM_DATABASE_URL", db.url())
            .args([
                "init",
                "--migrations",
                format,
                "--table",
                "public.invoice",
                "--exclude",
                "public.invoice.password_hash",
            ])
            .output()
            .expect("run init");
        assert!(
            out.status.success(),
            "{format}: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let paths: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| dir.path().join(l.trim()))
            .collect();
        assert!(!paths.is_empty(), "{format}: expected printed written path");
        assert!(
            paths[0].starts_with(dir.path().join(default_dir)),
            "{format}: expected path under {default_dir}, got {:?}",
            paths[0]
        );

        // Apply the generated SQL file directly on TestDb (no Prisma or Drizzle CLI).
        let sql_file = paths
            .iter()
            .find(|p| p.extension().is_some_and(|e| e == "sql"))
            .expect("generated sql path");
        apply_generated_migration(&db, format, sql_file).await;

        db.execute(
            "INSERT INTO public.invoice (id, status, password_hash) VALUES (1, 'open', 'top_secret') \
             /*auditstream='eyJ0eXBlIjoidXNlciIsImlkIjoidXNyXzEifQ'*/",
        )
        .await
        .expect("insert invoice");

        let count = db
            .query_scalar_i64(
                "SELECT count(*) FROM auditstream.changes WHERE table_name = 'invoice'",
            )
            .await
            .expect("count captured invoice rows");
        assert_eq!(count, 1, "{format}: expected 1 captured row");

        let after_json = db
            .query_scalar_string(
                "SELECT after::text FROM auditstream.changes WHERE table_name = 'invoice' LIMIT 1",
            )
            .await
            .expect("fetch after json");
        assert!(
            after_json.contains("open"),
            "{format}: expected status in after image: {after_json}"
        );
        assert!(
            !after_json.contains("password_hash") && !after_json.contains("top_secret"),
            "{format}: excluded column must not appear in after image: {after_json}"
        );
    }
}

#[tokio::test]
async fn changed_selection_writes_new_migration_and_applying_both_captures_only_new_selection() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let dir = tempdir().expect("tempdir");

    // Migration 1: invoice + line_item
    let out1 = auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args([
            "init",
            "--migrations",
            "sql",
            "--table",
            "public.invoice",
            "--table",
            "public.line_item",
        ])
        .output()
        .expect("run init 1");
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let mig1_rel = String::from_utf8_lossy(&out1.stdout).trim().to_owned();
    let mig1_path = dir.path().join(&mig1_rel);
    let mig1_bytes = fs::read(&mig1_path).expect("read mig1");

    // Migration 2: drop line_item, keep invoice, add customer
    let out2 = auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args([
            "init",
            "--migrations",
            "sql",
            "--table",
            "public.invoice",
            "--table",
            "public.customer",
        ])
        .output()
        .expect("run init 2");
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let mig2_rel = String::from_utf8_lossy(&out2.stdout).trim().to_owned();
    let mig2_path = dir.path().join(&mig2_rel);
    assert_ne!(mig1_path, mig2_path);
    assert_eq!(
        fs::read(&mig1_path).expect("re-read mig1"),
        mig1_bytes,
        "first migration file must stay byte-identical"
    );

    // Apply both migrations in order on live PostgreSQL.
    apply_generated_migration(&db, "sql", &mig1_path).await;
    apply_generated_migration(&db, "sql", &mig2_path).await;

    // Write to all three tables: only invoice and customer must be captured (not removed line_item).
    db.execute("INSERT INTO public.invoice (id, status) VALUES (1, 'open')")
        .await
        .expect("insert invoice");
    db.execute("INSERT INTO public.line_item (id, invoice_id, qty) VALUES (10, 1, 2)")
        .await
        .expect("insert removed line_item");
    db.execute("INSERT INTO public.customer (id, tier) VALUES (5, 'pro')")
        .await
        .expect("insert customer");

    let captured_tables = db
        .query_strings("SELECT table_name FROM auditstream.changes ORDER BY table_name ASC")
        .await
        .expect("query captured tables");
    assert_eq!(
        captured_tables,
        vec!["customer".to_owned(), "invoice".to_owned()]
    );
}

#[tokio::test]
async fn unqualified_table_autodetects_prisma_and_drizzle_and_normalizes_config() {
    let db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;

    // 1. Prisma project (`prisma/` directory present) with unqualified `--table invoice`.
    let prisma_dir = tempdir().expect("prisma tempdir");
    fs::create_dir(prisma_dir.path().join("prisma")).expect("create prisma dir");
    let prisma_out = auditstream_cmd()
        .current_dir(prisma_dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["init", "--table", "invoice"])
        .output()
        .expect("run init in prisma project");
    assert!(
        prisma_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&prisma_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&prisma_out.stderr).contains("detected migration format: prisma")
    );
    let prisma_stdout = String::from_utf8_lossy(&prisma_out.stdout);
    assert!(
        prisma_stdout.trim().starts_with("prisma/migrations/"),
        "expected prisma/migrations path, got {prisma_stdout:?}"
    );
    let prisma_toml =
        fs::read_to_string(prisma_dir.path().join("auditstream.toml")).expect("read prisma toml");
    assert!(
        prisma_toml.contains(r#"tables = ["public.invoice"]"#),
        "{prisma_toml}"
    );
    assert!(
        prisma_toml.contains(r#"format = "prisma""#),
        "{prisma_toml}"
    );

    // 2. Drizzle project (`drizzle.config.ts` present) with unqualified `--table invoice`.
    let drizzle_dir = tempdir().expect("drizzle tempdir");
    fs::write(
        drizzle_dir.path().join("drizzle.config.ts"),
        "export default {};\n",
    )
    .expect("write drizzle.config.ts");
    let drizzle_out = auditstream_cmd()
        .current_dir(drizzle_dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["init", "--table", "invoice"])
        .output()
        .expect("run init in drizzle project");
    assert!(
        drizzle_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&drizzle_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&drizzle_out.stderr).contains("detected migration format: drizzle")
    );
    let drizzle_stdout = String::from_utf8_lossy(&drizzle_out.stdout);
    assert!(
        drizzle_stdout.trim().starts_with("drizzle/"),
        "expected drizzle/ path, got {drizzle_stdout:?}"
    );
    let drizzle_toml =
        fs::read_to_string(drizzle_dir.path().join("auditstream.toml")).expect("read drizzle toml");
    assert!(
        drizzle_toml.contains(r#"tables = ["public.invoice"]"#),
        "{drizzle_toml}"
    );
    assert!(
        drizzle_toml.contains(r#"format = "drizzle""#),
        "{drizzle_toml}"
    );

    // 3. Ambiguous project (both Prisma and Drizzle present) exits 2 without `--migrations`.
    let both_dir = tempdir().expect("both tempdir");
    fs::create_dir(both_dir.path().join("prisma")).expect("create prisma dir");
    fs::write(both_dir.path().join("drizzle.config.ts"), "").expect("write drizzle.config.ts");
    auditstream_cmd()
        .current_dir(both_dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["init", "--table", "invoice"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("--migrations"));

    // 4. Unqualified table inside `auditstream.toml` stays rejected (exit 2).
    let cfg_dir = tempdir().expect("cfg tempdir");
    fs::write(
        cfg_dir.path().join("auditstream.toml"),
        "[capture]\ntables = [\"invoice\"]\n[migrations]\nformat = \"sql\"\n",
    )
    .expect("write invalid config");
    auditstream_cmd()
        .current_dir(cfg_dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["init"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("in config"));
}

#[test]
fn missing_or_ambiguous_migration_layout_exits_2_without_connecting() {
    let unreachable_url = "postgresql://postgres:secret@127.0.0.1:1/nope";

    let empty_dir = tempdir().expect("empty tempdir");
    auditstream_cmd()
        .current_dir(empty_dir.path())
        .env("AUDITSTREAM_DATABASE_URL", unreachable_url)
        .args(["init", "--table", "invoice"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("missing migration format"));

    let both_dir = tempdir().expect("both tempdir");
    fs::create_dir(both_dir.path().join("prisma")).expect("create prisma dir");
    fs::write(both_dir.path().join("drizzle.config.ts"), "").expect("write drizzle.config.ts");
    auditstream_cmd()
        .current_dir(both_dir.path())
        .env("AUDITSTREAM_DATABASE_URL", unreachable_url)
        .args(["init", "--table", "invoice"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("multiple migration layouts"));
}

#[tokio::test]
async fn alembic_revision_goes_to_the_versions_directory_of_alembic_ini_and_chains_to_the_head() {
    let db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let dir = tempdir().expect("tempdir");
    let init = |args: &[&str]| {
        let mut cmd = auditstream_cmd();
        cmd.current_dir(dir.path())
            .env("AUDITSTREAM_DATABASE_URL", db.url())
            .args(["init", "--table", "invoice"])
            .args(args);
        cmd
    };
    init(&["--migrations", "alembic"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "no alembic.ini in the working directory or in migrations/: pass --out",
        ));

    // `alembic init --template pyproject`: `script_location` is in `pyproject.toml`, not read.
    let ini = "[alembic]\nsqlalchemy.url = x\n";
    fs::write(dir.path().join("alembic.ini"), ini).expect("write alembic.ini");
    init(&[]).assert().code(2).stderr(predicate::str::contains(
        "sets no script_location (Alembic may read it from pyproject.toml); pass --out",
    ));
    assert!(!dir.path().join("versions").exists() && !dir.path().join("auditstream.toml").exists());

    // Flask-Migrate, autodetected: `migrations/alembic.ini` has no `script_location`.
    fs::remove_file(dir.path().join("alembic.ini")).expect("remove alembic.ini");
    let versions = dir.path().join("migrations/versions");
    fs::create_dir_all(&versions).expect("create versions");
    fs::write(dir.path().join("migrations/alembic.ini"), "[alembic]\n").expect("write ini");
    let revision = |id: &str, down: &str| format!("revision = \"{id}\"\ndown_revision = {down}\n");
    fs::write(versions.join("0001_init.py"), revision("0001", "None")).expect("write 0001");
    let out = init(&[]).output().expect("run init");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let detected = stderr.contains("detected migration format: alembic");
    assert!(out.status.success() && detected, "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let written = stdout.trim();
    assert!(
        written.starts_with("migrations/versions/") && written.ends_with("_auditstream.py"),
        "{written}"
    );
    let text = fs::read_to_string(dir.path().join(written)).expect("read revision");
    assert!(text.contains("down_revision = \"0001\""), "{text}");
    let toml = fs::read_to_string(dir.path().join("auditstream.toml")).expect("read toml");
    let expected = "format = \"alembic\"\ndir = \"migrations/versions\"";
    assert!(toml.contains(expected), "{toml}");

    // Several heads: exit 2, naming them, and nothing written.
    fs::remove_file(dir.path().join(written)).expect("remove revision");
    fs::write(versions.join("a.py"), revision("0002a", "\"0001\"")).expect("write 0002a");
    fs::write(versions.join("b.py"), revision("0002b", "\"0001\"")).expect("write 0002b");
    init(&[])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("several heads (0002a, 0002b)"));
    assert_eq!(fs::read_dir(&versions).expect("read versions").count(), 3);
}

/// F-046: configparser ends `[alembic]` at a header followed by a comment, so the
/// `version_locations` below it belongs to `[post_write_hooks]` and Alembic reads
/// `alembic/versions`; the revision must be written there, not in `other/`.
#[tokio::test]
async fn alembic_section_ends_at_a_header_followed_by_a_comment() {
    let db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let dir = tempdir().expect("tempdir");
    let ini = "[alembic]\nscript_location = %(here)s/alembic\n\
               [post_write_hooks] ; formatting hooks\nversion_locations = %(here)s/other\n";
    fs::write(dir.path().join("alembic.ini"), ini).expect("write alembic.ini");
    let versions = dir.path().join("alembic/versions");
    fs::create_dir_all(&versions).expect("create versions");
    let first = "revision = \"0001\"\ndown_revision = None\n";
    fs::write(versions.join("0001_init.py"), first).expect("write 0001");

    let out = auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["init", "--migrations", "alembic", "--table", "invoice"])
        .output()
        .expect("run init");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let written = stdout.trim();
    assert!(
        written.starts_with("alembic/versions/") && written.ends_with("_auditstream.py"),
        "{written}"
    );
    let text = fs::read_to_string(dir.path().join(written)).expect("read revision");
    assert!(text.contains("down_revision = \"0001\""), "{text}");
    assert!(!dir.path().join("other").exists());
}

#[tokio::test]
async fn legacy_manifest_refreshes_outdated_functions_and_preserves_history() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let dir = tempdir().expect("tempdir");
    let run = |args: &[&str]| {
        auditstream_cmd()
            .current_dir(dir.path())
            .env("AUDITSTREAM_DATABASE_URL", db.url())
            .args(args)
            .assert()
    };
    let first = run(&["init", "--migrations", "sql", "--table", "public.invoice"]).success();
    let path = dir.path().join(
        std::str::from_utf8(&first.get_output().stdout)
            .expect("path")
            .trim(),
    );
    let sql = fs::read_to_string(&path).expect("read migration");

    // Reproduce the v0.1.0 selection-only manifest and a previous function body.
    let manifest = r#"-- auditstream:manifest {"app_roles":[],"schema":"auditstream","schema_version":1,"tables":[{"excluded_columns":[],"is_partitioned":false,"primary_key":["id"],"schema":"public","table":"invoice"}]}"#;
    let current = sql
        .lines()
        .find(|line| line.starts_with("-- auditstream:manifest "))
        .expect("manifest");
    let previous = sql
        .replace(current, manifest)
        .replace("AS $fn$\n", "AS $fn$\n-- previous generator\n");
    fs::write(&path, &previous).expect("save previous migration");
    db.execute_batch(&previous)
        .await
        .expect("install previous migration");
    db.execute("INSERT INTO public.invoice (id, status) VALUES (1, 'open')")
        .await
        .expect("capture history");

    run(&["verify"])
        .code(1)
        .stdout(predicate::str::contains("outdated"));
    let upgrade = run(&["init"])
        .success()
        .stdout(predicate::str::is_empty().not());
    let upgrade_path = dir.path().join(
        std::str::from_utf8(&upgrade.get_output().stdout)
            .expect("upgrade path")
            .trim(),
    );
    assert_ne!(path, upgrade_path);
    assert_eq!(
        fs::read_to_string(path).expect("read previous migration"),
        previous
    );
    apply_generated_migration(&db, "sql", &upgrade_path).await;
    run(&["verify"]).success();
    let inserts = db
        .query_scalar_i64("SELECT count(*) FROM auditstream.changes WHERE table_name = 'invoice' AND op = 'INSERT'")
        .await
        .expect("preserved history");
    assert_eq!(inserts, 1);
    run(&["init"])
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("up to date"));
}

/// `USAGE` on the schema, `SELECT` on `changes`, `EXECUTE` on `log_event()` for `role`.
async fn history_privileges(db: &TestDb, role: &str) -> String {
    db.query_scalar_string(&format!(
        "SELECT pg_catalog.has_schema_privilege('{role}', 'auditstream', 'USAGE')::text || ',' || \
                pg_catalog.has_table_privilege('{role}', 'auditstream.changes', 'SELECT')::text || ',' || \
                pg_catalog.has_function_privilege('{role}', 'auditstream.log_event(text, jsonb, jsonb)', 'EXECUTE')::text"
    ))
    .await
    .expect("privileges")
}

#[tokio::test]
async fn app_and_reader_roles_receive_only_their_privileges_from_the_migration() {
    let mut db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let suffix = db.database_name().replace("auditstream_test_", "");
    let app = format!("init_app_{suffix}");
    let reader = format!("init_reader_{suffix}");
    let other = format!("init_other_{suffix}");
    for role in [&app, &reader, &other] {
        db.track_role(role);
    }
    db.execute_batch(&format!(
        "CREATE ROLE \"{app}\" NOLOGIN; CREATE ROLE \"{reader}\" NOLOGIN; CREATE ROLE \"{other}\" NOLOGIN"
    ))
    .await
    .expect("roles");
    let dir = tempdir().expect("tempdir");
    fs::write(
        dir.path().join("auditstream.toml"),
        format!("[capture]\napp_roles = [\"{app}\"]\nreader_roles = [\"{reader}\"]\n"),
    )
    .expect("write auditstream.toml");

    let out = auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["init", "--migrations", "sql", "--table", "public.invoice"])
        .output()
        .expect("run init");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let migration = dir.path().join(String::from_utf8_lossy(&out.stdout).trim());
    apply_generated_migration(&db, "sql", &migration).await;
    assert_eq!(history_privileges(&db, &app).await, "true,true,true");
    assert_eq!(history_privileges(&db, &reader).await, "true,true,false");
    assert_eq!(history_privileges(&db, &other).await, "false,false,false");

    // Privileges granted outside the migration are reported, then revoked by the next run.
    db.execute_batch(&format!(
        "GRANT USAGE ON SCHEMA auditstream TO \"{other}\"; \
         GRANT SELECT ON auditstream.changes TO \"{other}\"; \
         GRANT EXECUTE ON FUNCTION auditstream.log_event(text, jsonb, jsonb) TO \"{reader}\""
    ))
    .await
    .expect("grants made outside the migration");
    auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["verify"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains(format!("{other} (USAGE)")))
        .stdout(predicate::str::contains(format!("{reader} (EXECUTE)")));
    apply_generated_migration(&db, "sql", &migration).await;
    assert_eq!(history_privileges(&db, &reader).await, "true,true,false");
    assert_eq!(history_privileges(&db, &other).await, "false,false,false");
    auditstream_cmd()
        .current_dir(dir.path())
        .env("AUDITSTREAM_DATABASE_URL", db.url())
        .args(["verify", "--fail-on", "warning"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ok: no findings"));
}

/// `init --app-role` grants what `capture.app_roles` grants, adds to the configured roles instead
/// of revoking them, and is written to `auditstream.toml` (#205).
#[tokio::test]
async fn app_role_flag_adds_to_the_configured_roles() {
    let mut db = TestDb::new().await.expect("create TestDb");
    create_fixture_tables(&db).await;
    let suffix = db.database_name().replace("auditstream_test_", "");
    let configured = format!("init_cfg_{suffix}");
    let flag = format!("init_flag_{suffix}");
    let owner = format!("init_owner_{suffix}");
    for role in [&configured, &flag, &owner] {
        db.track_role(role);
        db.execute_batch(&format!("CREATE ROLE \"{role}\" NOLOGIN"))
            .await
            .expect("create role");
    }
    let dir = tempdir().expect("tempdir");
    let config = dir.path().join("auditstream.toml");
    fs::write(
        &config,
        format!("[capture]\n# kept\napp_roles = [\"{configured}\"] # kept too\n"),
    )
    .expect("write auditstream.toml");
    let run = |args: &[&str]| {
        auditstream_cmd()
            .current_dir(dir.path())
            .env("AUDITSTREAM_DATABASE_URL", db.url())
            .args(args)
            .assert()
    };

    let first = run(&["init", "--migrations", "sql", "--table", "public.invoice"]).success();
    let path = |assert: &assert_cmd::assert::Assert| {
        dir.path()
            .join(String::from_utf8_lossy(&assert.get_output().stdout).trim())
    };
    apply_generated_migration(&db, "sql", &path(&first)).await;
    assert!(
        fs::read_to_string(&config)
            .expect("read config")
            .contains(&format!("app_roles = [\"{configured}\"] # kept too")),
        "an unchanged list keeps its formatting"
    );

    let second = run(&["init", "--app-role", &flag, "--app-role", &configured]).success();
    let migration = path(&second);
    let sql = fs::read_to_string(&migration).expect("read migration");
    assert!(
        sql.contains(&format!("\"app_roles\":[\"{configured}\",\"{flag}\"]")),
        "the manifest records both roles"
    );
    apply_generated_migration(&db, "sql", &migration).await;
    for role in [&configured, &flag] {
        assert_eq!(history_privileges(&db, role).await, "true,true,true");
        let writes = db
            .query_scalar_string(&format!(
                "SELECT pg_catalog.has_table_privilege('{role}', 'auditstream.changes', 'INSERT, UPDATE, DELETE, TRUNCATE')::text"
            ))
            .await
            .expect("write privileges");
        assert_eq!(writes, "false");
    }
    let written = fs::read_to_string(&config).expect("read config");
    assert!(
        written.contains(&format!("app_roles = [\"{configured}\", \"{flag}\"]")),
        "{written}"
    );
    run(&["verify", "--fail-on", "warning"]).success();

    // `verify --app-role` checks that role and still accepts the grants of the configured ones.
    db.execute_batch(&format!("ALTER TABLE public.invoice OWNER TO \"{owner}\""))
        .await
        .expect("role that owns the audited table");
    run(&["verify"]).success();
    run(&["verify", "--app-role", &owner])
        .code(1)
        .stdout(predicate::str::contains(
            "owns, or is a member of the owner of, public.invoice",
        ))
        .stdout(predicate::str::contains(format!("{configured} (USAGE)")).not());
}
