//! Runs the reference DDL of `spec/history-table.md` as it is written there.

use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use auditstream_testkit::TestDb;
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::{AssertSqlSafe, Connection, Executor, Row};

fn spec_file(path: &str) -> String {
    let path = std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
        .join("../../spec")
        .join(path);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn reference_ddl() -> String {
    let page = spec_file("history-table.md");
    let (_, section) = page
        .split_once("\n## Reference DDL\n")
        .expect("history-table.md has a Reference DDL section");
    let (_, block) = section
        .split_once("\n```sql\n")
        .expect("the section has a sql block");
    let (sql, _) = block.split_once("\n```").expect("the block ends");
    sql.to_owned()
}

/// Every case of a transport fixture file. An `encode.json` case becomes a case whose payload
/// arrives through `set_config`.
fn cases(file: &str) -> Vec<Value> {
    let suite: Value =
        serde_json::from_str(&spec_file(&format!("conformance/transport/{file}"))).expect("parse");
    let mut cases = suite["cases"].as_array().expect("cases").clone();
    assert!(!cases.is_empty(), "{file} has no cases");
    if file == "encode.json" {
        for case in &mut cases {
            let mut actor = case["input"]["actor"].take();
            let payload = match &case["expected"]["canonical_json"] {
                Value::String(json) => json.clone(),
                _ => actor.to_string(),
            };
            let expected = if case["expected"]["canonical_json"].is_string() {
                let context = actor.as_object_mut().and_then(|a| a.remove("context"));
                json!({ "actor": actor, "context": context, "actor_source": "set_config" })
            } else {
                json!({ "actor": null, "context": null, "actor_source": "invalid" })
            };
            *case = json!({
                "name": case["name"],
                "input": { "sql": "UPDATE invoice SET status = 'e' WHERE id = 1", "set_config": payload },
                "expected": expected,
            });
        }
    }
    cases
}

async fn assert_transport_fixtures(conn: &mut PgConnection, label: &str) {
    conn.execute(
        "CREATE TABLE public.invoice (id int PRIMARY KEY, status text, total numeric, note text);
         CREATE TEMP TABLE resolved (actor jsonb, context jsonb, actor_source text);
         CREATE FUNCTION pg_temp.record() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO pg_temp.resolved SELECT * FROM auditstream.resolve_actor();
           RETURN NULL;
         END $$;
         CREATE TRIGGER record AFTER INSERT OR UPDATE ON public.invoice
           FOR EACH STATEMENT EXECUTE FUNCTION pg_temp.record()",
    )
    .await
    .expect("create the table and the trigger");

    for file in ["decode.json", "precedence.json", "encode.json"] {
        for case in cases(file) {
            let name = format!("{label}: {file} `{}`", case["name"]);
            let input = &case["input"];
            let sql = input["sql"].as_str().expect("sql").to_owned();
            let mut tx = conn.begin().await.expect("begin");
            if sql.trim_start().starts_with("UPDATE") {
                tx.execute(
                    "INSERT INTO public.invoice VALUES (1,'s',1,'a'),(2,'s',2,'b'),(3,'s',3,'c')",
                )
                .await
                .expect("seed");
                tx.execute("DELETE FROM pg_temp.resolved")
                    .await
                    .expect("clear");
            }
            for (setting, key) in [
                ("auditstream.actor", "set_config"),
                ("request.jwt.claims", "jwt_claims"),
            ] {
                if let Some(value) = input[key].as_str() {
                    sqlx::query("SELECT pg_catalog.set_config($1, $2, true)")
                        .bind(setting)
                        .bind(value)
                        .execute(&mut *tx)
                        .await
                        .unwrap_or_else(|e| panic!("{name}: {e}"));
                }
            }
            tx.execute(AssertSqlSafe(sql))
                .await
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            let row = sqlx::query(
                "SELECT actor::text, context::text, actor_source FROM pg_temp.resolved",
            )
            .fetch_one(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            let json = |column: &str| {
                row.get::<Option<String>, _>(column)
                    .map_or(Value::Null, |text| {
                        serde_json::from_str(&text).expect("json")
                    })
            };
            let expected = &case["expected"];
            assert_eq!(json("actor"), expected["actor"], "{name}");
            assert_eq!(json("context"), expected["context"], "{name}");
            assert_eq!(
                row.get::<Option<String>, _>("actor_source").as_deref(),
                expected["actor_source"].as_str(),
                "{name}"
            );
            tx.rollback().await.expect("rollback");
        }
    }
}

async fn assert_reference_ddl(mut db: TestDb, label: &str) {
    db.track_role("auditstream_app");
    db.track_role(auditstream_pg::ddl::default_owner_role(db.database_name()));
    db.execute_batch(&reference_ddl())
        .await
        .unwrap_or_else(|e| panic!("{label}: apply the reference DDL: {e}"));

    // A superuser replays the fixtures: the DDL gives nobody EXECUTE on `resolve_actor()`.
    let admin = PgConnectOptions::from_str(db.admin_url())
        .expect("admin URL")
        .database(db.database_name());
    let mut conn = PgConnection::connect_with(&admin).await.expect("connect");

    for (privilege, granted) in [("SELECT", true), ("INSERT", false), ("DELETE", false)] {
        let held: bool = sqlx::query_scalar(
            "SELECT has_table_privilege('auditstream_app', 'auditstream.changes', $1)",
        )
        .bind(privilege)
        .fetch_one(&mut conn)
        .await
        .expect("privilege");
        assert_eq!(held, granted, "{label}: auditstream_app {privilege}");
    }
    conn.execute(
        "SET ROLE auditstream_app; SELECT auditstream.log_event('user.login'); RESET ROLE",
    )
    .await
    .unwrap_or_else(|e| panic!("{label}: log_event: {e}"));
    let op: String = sqlx::query_scalar("SELECT op FROM auditstream.changes WHERE source = 'app'")
        .fetch_one(&mut conn)
        .await
        .expect("event");
    assert_eq!(op, "user.login", "{label}");

    assert_transport_fixtures(&mut conn, label).await;
    conn.close().await.expect("close");
}

#[tokio::test]
async fn reference_ddl_passes_the_transport_fixtures_as_superuser_and_as_createrole() {
    let _lock = TestDb::cluster_lock().await.expect("cluster lock");
    let db = TestDb::new().await.expect("database of a superuser");
    assert_reference_ddl(db, "superuser").await;
    let db = TestDb::non_superuser()
        .await
        .expect("database of a CREATEROLE role");
    assert_reference_ddl(db, "CREATEROLE").await;
}
