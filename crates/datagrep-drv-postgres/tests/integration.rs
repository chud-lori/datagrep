use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use datagrep_api::catalog::{ListOpts, ObjectKind};
use datagrep_api::config::{ConfigValue, ConnectionConfig, ResolvedConfig};
use datagrep_api::driver::{ConnectCtx, Connection, Driver, FetchHint};
use datagrep_api::request::{DdlOp, Op, Request};
use datagrep_api::shape::{ObjectPath, Shape};
use datagrep_api::value::Value;

use datagrep_drv_postgres::PostgresDriver;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

async fn connect() -> Box<dyn Connection> {
    let driver = PostgresDriver::new();
    let mut values = BTreeMap::new();
    values.insert(
        "host".to_string(),
        ConfigValue::Str(env_or("DATAGREP_TEST_PG_HOST", "localhost")),
    );
    values.insert(
        "port".to_string(),
        ConfigValue::Num(env_or("DATAGREP_TEST_PG_PORT", "5432").parse().unwrap()),
    );
    values.insert(
        "user".to_string(),
        ConfigValue::Str(env_or("DATAGREP_TEST_PG_USER", "postgres")),
    );
    values.insert(
        "database".to_string(),
        ConfigValue::Str(env_or("DATAGREP_TEST_PG_DB", "postgres")),
    );
    values.insert("tls".to_string(), ConfigValue::Str("disable".to_string()));
    if let Ok(pw) = std::env::var("DATAGREP_TEST_PG_PASSWORD") {
        values.insert("password".to_string(), ConfigValue::Str(pw));
    }
    let cfg = ResolvedConfig::without_secrets(ConnectionConfig {
        driver: Arc::from("postgres"),
        values,
    });
    driver.connect(&cfg, ConnectCtx::default()).await.expect(
        "connect to test postgres (set DATAGREP_TEST_PG_* env vars if not on localhost:5432/postgres)",
    )
}

#[tokio::test]
#[ignore]
async fn streams_100k_rows_first_batch_arrives_fast() {
    let conn = connect().await;
    let start = Instant::now();
    let mut cursor = conn
        .execute(Request::native(
            "SELECT g, repeat('x', 50) AS filler FROM generate_series(1, 100000) AS g",
        ))
        .await
        .expect("execute");

    let first_batch = cursor
        .next_batch(FetchHint {
            max_rows: 500,
            ..FetchHint::default()
        })
        .await
        .expect("first batch")
        .expect("at least one batch");
    let first_batch_elapsed = start.elapsed();
    let first_batch_rows = match &first_batch.payload {
        datagrep_api::driver::Payload::Rows(rows) => rows.len(),
        other => panic!("expected Rows, got {other:?}"),
    };
    assert!(
        first_batch_rows > 0 && first_batch_rows <= 500,
        "got {first_batch_rows} rows in first batch"
    );

    let mut total_rows = first_batch_rows as u64;
    while let Some(batch) = cursor
        .next_batch(FetchHint::default())
        .await
        .expect("batch")
    {
        if let datagrep_api::driver::Payload::Rows(rows) = &batch.payload {
            total_rows += rows.len() as u64;
        }
    }
    let total_elapsed = start.elapsed();

    assert_eq!(
        total_rows, 100_000,
        "must see every generated row exactly once"
    );
    assert!(
        first_batch_elapsed < total_elapsed / 4,
        "first batch ({first_batch_elapsed:?}) should be a small fraction of the full \
         stream's time ({total_elapsed:?}) — if it isn't, the driver is buffering \
         instead of streaming"
    );
}

#[tokio::test]
#[ignore]
async fn streaming_does_not_retain_the_whole_result_set() {
    fn rss_kb() -> Option<u64> {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    return rest.trim().trim_end_matches(" kB").trim().parse().ok();
                }
            }
        }
        let pid = std::process::id();
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }

    let before = rss_kb();
    let conn = connect().await;
    let mut cursor = conn
        .execute(Request::native(
            "SELECT g, repeat('y', 200) AS filler FROM generate_series(1, 100000) AS g",
        ))
        .await
        .expect("execute");
    let mut rows = 0u64;
    while let Some(batch) = cursor
        .next_batch(FetchHint::default())
        .await
        .expect("batch")
    {
        if let datagrep_api::driver::Payload::Rows(r) = &batch.payload {
            rows += r.len() as u64;
        }
    }
    let after = rss_kb();
    assert_eq!(rows, 100_000);

    if let (Some(before), Some(after)) = (before, after) {
        let grew_kb = after.saturating_sub(before);
        assert!(
            grew_kb < 15_000,
            "RSS grew {grew_kb} KB streaming a 100k-row result — looks like buffering, not streaming"
        );
    }
}

#[tokio::test]
#[ignore]
async fn numeric_round_trips_as_decimal_string() {
    let conn = connect().await;
    let mut cursor = conn
        .execute(Request::native(
            "SELECT 12345.6789::numeric AS n, 0.1::numeric AS tenth",
        ))
        .await
        .expect("execute");
    let batch = cursor
        .next_batch(FetchHint::default())
        .await
        .expect("batch")
        .expect("one row");
    let datagrep_api::driver::Payload::Rows(rows) = batch.payload else {
        panic!("expected rows")
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], Value::Decimal(Arc::from("12345.6789")));
    assert_eq!(rows[0][1], Value::Decimal(Arc::from("0.1")));
}

#[tokio::test]
#[ignore]
async fn cancel_mid_sleep_leaves_connection_usable() {
    let conn = connect().await;
    let canceller = conn.canceller();

    let cancel_task = {
        let canceller = canceller.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            canceller.cancel().await
        })
    };

    let result = conn.execute(Request::native("SELECT pg_sleep(5)")).await;
    let saw_cancel_effect = match result {
        Err(_) => true,
        Ok(mut cursor) => cursor.next_batch(FetchHint::default()).await.is_err(),
    };

    let outcome = cancel_task
        .await
        .expect("cancel task join")
        .expect("cancel() itself must not error");
    assert_eq!(outcome, datagrep_api::driver::CancelOutcome::Requested);
    assert!(
        saw_cancel_effect,
        "pg_sleep(5) should not have completed normally within the test"
    );

    conn.ping().await.expect("connection must survive a cancel");
    let mut cursor2 = conn
        .execute(Request::native("SELECT 1"))
        .await
        .expect("execute after cancel");
    let batch = cursor2
        .next_batch(FetchHint::default())
        .await
        .expect("batch after cancel")
        .expect("one row");
    match batch.payload {
        datagrep_api::driver::Payload::Rows(rows) => assert_eq!(rows[0][0], Value::I64(1)),
        other => panic!("expected Rows, got {other:?}"),
    }
}

#[tokio::test]
#[ignore]
async fn catalog_children_on_seeded_schema() {
    let conn = connect().await;
    conn.execute(Request::native(
        "DROP SCHEMA IF EXISTS datagrep_catalog_test CASCADE",
    ))
    .await
    .ok();
    conn.execute(Request::native("CREATE SCHEMA datagrep_catalog_test"))
        .await
        .expect("create schema");
    conn.execute(Request::native(
        "CREATE TABLE datagrep_catalog_test.widgets (id serial PRIMARY KEY, name text NOT NULL)",
    ))
    .await
    .expect("create table");

    let catalog = conn.catalog();
    let current_db_cursor = conn
        .execute(Request::native("SELECT current_database()"))
        .await
        .expect("current db");
    let mut current_db_cursor = current_db_cursor;
    let batch = current_db_cursor
        .next_batch(FetchHint::default())
        .await
        .unwrap()
        .unwrap();
    let datagrep_api::driver::Payload::Rows(rows) = batch.payload else {
        panic!()
    };
    let Value::Str(dbname) = &rows[0][0] else {
        panic!()
    };

    let schemas = catalog
        .children(
            &ObjectPath::new(vec![dbname.clone()]),
            ListOpts {
                limit: 1000,
                ..Default::default()
            },
        )
        .await
        .expect("list schemas");
    assert!(
        schemas
            .items
            .iter()
            .any(|n| &*n.path.parts()[1] == "datagrep_catalog_test"),
        "seeded schema should be listed"
    );

    let tables = catalog
        .children(
            &ObjectPath::new(vec![dbname.clone(), Arc::from("datagrep_catalog_test")]),
            ListOpts {
                limit: 1000,
                ..Default::default()
            },
        )
        .await
        .expect("list tables");
    assert_eq!(tables.items.len(), 1);
    assert_eq!(&*tables.items[0].path.parts()[2], "widgets");

    let columns = catalog
        .children(
            &ObjectPath::new(vec![
                dbname.clone(),
                Arc::from("datagrep_catalog_test"),
                Arc::from("widgets"),
            ]),
            ListOpts {
                limit: 1000,
                ..Default::default()
            },
        )
        .await
        .expect("list columns");
    let names: Vec<String> = columns
        .items
        .iter()
        .map(|n| n.path.parts()[3].to_string())
        .collect();
    assert_eq!(names, vec!["id".to_string(), "name".to_string()]);

    let detail = catalog
        .describe(&ObjectPath::new(vec![
            dbname.clone(),
            Arc::from("datagrep_catalog_test"),
            Arc::from("widgets"),
        ]))
        .await
        .expect("describe");
    let schema = detail.schema.expect("declared schema");
    assert_eq!(schema.fields.len(), 2);
    let identity = schema.identity.expect("primary key detected");
    assert_eq!(identity.field_indices, vec![0]);

    conn.execute(Request::native("DROP SCHEMA datagrep_catalog_test CASCADE"))
        .await
        .ok();
}

#[tokio::test]
#[ignore]
async fn scan_op_streams_with_identity() {
    let conn = connect().await;
    conn.execute(Request::native("DROP TABLE IF EXISTS datagrep_scan_test"))
        .await
        .ok();
    conn.execute(Request::native(
        "CREATE TABLE datagrep_scan_test (id serial PRIMARY KEY, v int NOT NULL)",
    ))
    .await
    .expect("create");
    conn.execute(Request::native(
        "INSERT INTO datagrep_scan_test (v) SELECT * FROM generate_series(1, 10)",
    ))
    .await
    .expect("seed rows");

    let op = datagrep_api::request::Op::Scan {
        path: ObjectPath::new(vec![Arc::from("datagrep_scan_test")]),
        filter: None,
        order: vec![],
        project: None,
        limit: Some(5),
        resume: None,
    };
    let mut cursor = conn.execute(Request::Op(op)).await.expect("scan");
    match cursor.shape() {
        Shape::Table(schema) => assert!(
            schema.identity.is_some(),
            "single-table scan should resolve a PK"
        ),
        other => panic!("expected Table shape, got {other:?}"),
    }
    let batch = cursor
        .next_batch(FetchHint::default())
        .await
        .unwrap()
        .unwrap();
    if let datagrep_api::driver::Payload::Rows(rows) = batch.payload {
        assert_eq!(rows.len(), 5);
    }
    assert!(
        cursor.resume_token().is_none(),
        "v1: resume_token is always None (see crate docs)"
    );

    conn.execute(Request::native("DROP TABLE datagrep_scan_test"))
        .await
        .ok();
}

#[tokio::test]
#[ignore]
async fn catalog_and_queries_work_while_a_cursor_is_open() {
    const DEADLINE: Duration = Duration::from_secs(20);
    let conn = connect().await;

    let mut cursor = conn
        .execute(Request::native(
            "SELECT g FROM generate_series(1, 10000) AS g",
        ))
        .await
        .expect("execute");
    let first = cursor
        .next_batch(FetchHint {
            max_rows: 10,
            ..FetchHint::default()
        })
        .await
        .expect("first batch")
        .expect("at least one batch");
    match &first.payload {
        datagrep_api::driver::Payload::Rows(rows) => assert_eq!(rows.len(), 10),
        other => panic!("expected Rows, got {other:?}"),
    }

    // Catalog browsing must not queue behind the open cursor.
    let catalog = conn.catalog();
    let databases = tokio::time::timeout(
        DEADLINE,
        catalog.children(
            &ObjectPath::new(vec![]),
            ListOpts {
                limit: 100,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("catalog.children() must not hang while a cursor is open")
    .expect("list databases");
    assert!(!databases.items.is_empty(), "at least one database");

    let dbname: Arc<str> = Arc::from(env_or("DATAGREP_TEST_PG_DB", "postgres"));
    let schemas = tokio::time::timeout(
        DEADLINE,
        catalog.children(
            &ObjectPath::new(vec![dbname.clone()]),
            ListOpts {
                limit: 500,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("catalog.children(schemas) must not hang while a cursor is open")
    .expect("list schemas");
    assert!(schemas
        .items
        .iter()
        .any(|n| &*n.path.parts()[1] == "pg_catalog"));

    let relations = tokio::time::timeout(
        DEADLINE,
        catalog.children(
            &ObjectPath::new(vec![dbname.clone(), Arc::from("pg_catalog")]),
            ListOpts {
                limit: 50,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("catalog.children(relations) must not hang while a cursor is open")
    .expect("list relations — decoding relkind must not panic");
    assert!(!relations.items.is_empty(), "pg_catalog has relations");
    assert!(
        relations
            .items
            .iter()
            .any(|n| n.kind == datagrep_api::catalog::ObjectKind::View),
        "pg_catalog is full of views; if none came back as View, relkind decoded wrong"
    );

    let detail = tokio::time::timeout(
        DEADLINE,
        catalog.describe(&ObjectPath::new(vec![
            dbname.clone(),
            Arc::from("pg_catalog"),
            Arc::from("pg_views"),
        ])),
    )
    .await
    .expect("describe must not hang while a cursor is open")
    .expect("describe — decoding relkind must not panic");
    assert_eq!(detail.node.kind, datagrep_api::catalog::ObjectKind::View);

    // A whole second query must not queue behind the open cursor either.
    let mut other = tokio::time::timeout(DEADLINE, conn.execute(Request::native("SELECT 42")))
        .await
        .expect("a second execute() must not hang while a cursor is open")
        .expect("second query");
    let batch = tokio::time::timeout(DEADLINE, other.next_batch(FetchHint::default()))
        .await
        .expect("second query's batch must not hang")
        .expect("batch")
        .expect("one row");
    match batch.payload {
        datagrep_api::driver::Payload::Rows(rows) => assert_eq!(rows[0][0], Value::I64(42)),
        other => panic!("expected Rows, got {other:?}"),
    }

    // …and the original cursor is still perfectly usable afterwards.
    let more = tokio::time::timeout(DEADLINE, cursor.next_batch(FetchHint::default()))
        .await
        .expect("the original cursor must still stream")
        .expect("batch")
        .expect("more rows");
    match &more.payload {
        datagrep_api::driver::Payload::Rows(rows) => assert!(!rows.is_empty()),
        other => panic!("expected Rows, got {other:?}"),
    }

    // Closing the connection must not block on the still-pinned session.
    tokio::time::timeout(DEADLINE, conn.close())
        .await
        .expect("close() must not hang behind an open cursor")
        .expect("close");
}

#[tokio::test]
#[ignore]
async fn a_query_at_the_session_cap_waits_and_is_served_not_wedged() {
    let conn = connect().await;

    let mut cursors = Vec::new();
    for _ in 0..datagrep_drv_postgres::pool::MAX_SESSIONS {
        let mut cursor = conn
            .execute(Request::native(
                "SELECT g FROM generate_series(1, 1000) AS g",
            ))
            .await
            .expect("execute");
        cursor
            .next_batch(FetchHint {
                max_rows: 10,
                ..FetchHint::default()
            })
            .await
            .expect("batch")
            .expect("rows");
        cursors.push(cursor);
    }

    let spare = cursors.pop().expect("a cursor to release");
    let (result, ()) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(15),
            conn.execute(Request::native("SELECT 7")),
        ),
        async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(spare);
        },
    );
    let mut cursor = result
        .expect("a query at the session cap must wait with a deadline, never hang")
        .expect("and must succeed once a session is released");
    let batch = cursor
        .next_batch(FetchHint::default())
        .await
        .expect("batch")
        .expect("one row");
    match batch.payload {
        datagrep_api::driver::Payload::Rows(rows) => assert_eq!(rows[0][0], Value::I64(7)),
        other => panic!("expected Rows, got {other:?}"),
    }

    // The still-pinned cursors are untouched by any of that.
    for cursor in cursors.iter_mut() {
        let more = cursor
            .next_batch(FetchHint::default())
            .await
            .expect("the pinned cursors must still stream")
            .expect("more rows");
        assert!(matches!(
            more.payload,
            datagrep_api::driver::Payload::Rows(_)
        ));
    }
}

#[tokio::test]
#[ignore]
async fn read_only_binds_every_pooled_session_not_just_the_first() {
    let conn = connect().await;
    conn.execute(Request::native("DROP TABLE IF EXISTS datagrep_ro_test"))
        .await
        .ok();
    conn.execute(Request::native("CREATE TABLE datagrep_ro_test (id int)"))
        .await
        .expect("create");

    assert_eq!(
        conn.set_read_only(true).await.expect("set read only"),
        datagrep_api::driver::Enforcement::Server
    );

    let mut cursor = conn
        .execute(Request::native(
            "SELECT g FROM generate_series(1, 1000) AS g",
        ))
        .await
        .expect("execute");
    cursor
        .next_batch(FetchHint {
            max_rows: 10,
            ..FetchHint::default()
        })
        .await
        .expect("batch")
        .expect("rows");

    let write = conn
        .execute(Request::native("INSERT INTO datagrep_ro_test VALUES (1)"))
        .await;
    match write {
        Err(datagrep_api::error::DbError::Query { code, .. }) => {
            assert_eq!(
                code.as_deref(),
                Some("25006"),
                "expected a server-side read-only refusal"
            )
        }
        Err(other) => panic!("expected a server-side read-only refusal, got {other:?}"),
        Ok(_) => panic!(
            "the write succeeded on a freshly dialled pooled session — set_read_only did not \
             bind the whole connection"
        ),
    }

    conn.set_read_only(false).await.expect("back to read-write");
    drop(cursor);
    conn.execute(Request::native("DROP TABLE datagrep_ro_test"))
        .await
        .ok();
}

#[tokio::test]
#[ignore]
async fn a_routine_cannot_lift_read_only_from_inside() {
    let conn = connect().await;
    for sql in [
        "DROP TABLE IF EXISTS datagrep_ro_call",
        "CREATE TABLE datagrep_ro_call (id int)",
        "CREATE OR REPLACE PROCEDURE datagrep_ro_lift() LANGUAGE plpgsql AS $$ BEGIN \
         PERFORM set_config('default_transaction_read_only', 'off', false); END $$",
        "CREATE OR REPLACE PROCEDURE datagrep_ro_lift_commit_write() LANGUAGE plpgsql AS $$ BEGIN \
         PERFORM set_config('default_transaction_read_only', 'off', false); COMMIT; \
         INSERT INTO datagrep_ro_call VALUES (1); END $$",
    ] {
        conn.execute(Request::native(sql)).await.expect(sql);
    }
    conn.set_read_only(true).await.expect("set read only");

    assert!(
        conn.execute(Request::native("CALL datagrep_ro_lift_commit_write()"))
            .await
            .is_err(),
        "a procedure committed its way out of read-only"
    );
    conn.execute(Request::native("CALL datagrep_ro_lift()"))
        .await
        .expect("a procedure that only changes settings still runs");
    assert!(
        conn.execute(Request::native("INSERT INTO datagrep_ro_call VALUES (2)"))
            .await
            .is_err(),
        "read-only was lifted by an earlier procedure"
    );

    conn.set_read_only(false).await.expect("back to read-write");
    let mut cursor = conn
        .execute(Request::native(
            "SELECT count(*)::int8 FROM datagrep_ro_call",
        ))
        .await
        .expect("count");
    let batch = cursor
        .next_batch(FetchHint::default())
        .await
        .expect("batch")
        .expect("rows");
    let datagrep_api::driver::Payload::Rows(rows) = batch.payload else {
        panic!("expected rows");
    };
    assert_eq!(rows, vec![vec![Value::I64(0)]], "nothing was written");
    drop(cursor);
    for sql in [
        "DROP PROCEDURE datagrep_ro_lift",
        "DROP PROCEDURE datagrep_ro_lift_commit_write",
        "DROP TABLE datagrep_ro_call",
    ] {
        conn.execute(Request::native(sql)).await.ok();
    }
}

#[tokio::test]
#[ignore]
async fn read_only_refuses_grid_edits_and_writable_transactions() {
    let conn = connect().await;
    for sql in [
        "DROP TABLE IF EXISTS datagrep_ro_edit",
        "CREATE TABLE datagrep_ro_edit (id int PRIMARY KEY, n int)",
        "INSERT INTO datagrep_ro_edit VALUES (1, 0)",
    ] {
        conn.execute(Request::native(sql)).await.expect(sql);
    }
    conn.set_read_only(true).await.expect("set read only");

    let edit = datagrep_api::MutationBatch {
        mutations: vec![datagrep_api::Mutation::Update {
            path: ObjectPath::new(vec![Arc::from("datagrep_ro_edit")]),
            key: vec![(datagrep_api::FieldPath::field("id"), Value::I64(1))],
            sets: vec![(datagrep_api::FieldPath::field("n"), Value::I64(1))],
            expect: vec![],
        }],
    };
    assert!(
        conn.execute(Request::Op(Op::Mutate(edit))).await.is_err(),
        "a grid edit wrote through a read-only connection"
    );

    let written = match conn.begin(datagrep_api::TxOpts::default()).await {
        Err(_) => false,
        Ok(tx) => match tx
            .execute(Request::native("UPDATE datagrep_ro_edit SET n = 2"))
            .await
        {
            Err(_) => false,
            Ok(_) => tx.commit().await.is_ok(),
        },
    };
    assert!(
        !written,
        "a transaction wrote through a read-only connection"
    );

    conn.set_read_only(false).await.expect("back to read-write");
    let mut cursor = conn
        .execute(Request::native("SELECT n::int8 FROM datagrep_ro_edit"))
        .await
        .expect("read back");
    let batch = cursor
        .next_batch(FetchHint::default())
        .await
        .expect("batch")
        .expect("rows");
    let datagrep_api::driver::Payload::Rows(rows) = batch.payload else {
        panic!("expected rows");
    };
    assert_eq!(rows, vec![vec![Value::I64(0)]], "nothing was written");
    drop(cursor);
    conn.execute(Request::native("DROP TABLE datagrep_ro_edit"))
        .await
        .ok();
}

// Run against a server started with `-c standard_conforming_strings=off` to cover the hostile default.
#[tokio::test]
#[ignore]
async fn lexing_stays_pinned_whatever_the_server_or_a_statement_sets() {
    const SHOW_SCS: &str = "SHOW standard_conforming_strings";
    let conn = connect().await;
    let on = Value::Str(Arc::from("on"));
    assert_eq!(
        scalar(conn.as_ref(), SHOW_SCS).await,
        on,
        "a fresh session is pinned"
    );

    for sql in [
        "SET standard_conforming_strings = off",
        "SET SESSION standard_conforming_strings TO off",
        "SELECT set_config('standard_conforming_strings', 'off', false)",
        "DO $$ BEGIN PERFORM set_config('standard_conforming_strings', 'off', false); END $$",
        "RESET ALL",
        "DISCARD ALL",
    ] {
        conn.execute(Request::native(sql)).await.expect(sql);
        assert_eq!(
            scalar(conn.as_ref(), SHOW_SCS).await,
            on,
            "re-pinned after `{sql}`"
        );
    }

    let tx = conn
        .begin(datagrep_api::TxOpts::default())
        .await
        .expect("begin");
    assert!(
        tx.execute(Request::native(
            "SET LOCAL standard_conforming_strings = off"
        ))
        .await
        .is_err(),
        "a transaction changed the lexing"
    );
    tx.rollback().await.ok();
    let tx = conn
        .begin(datagrep_api::TxOpts::default())
        .await
        .expect("begin");
    tx.execute(Request::native(
        "DO $$ BEGIN PERFORM set_config('standard_conforming_strings', 'off', false); END $$",
    ))
    .await
    .expect("do block");
    tx.commit().await.expect("commit");
    assert_eq!(
        scalar(conn.as_ref(), SHOW_SCS).await,
        on,
        "re-pinned after a transaction"
    );

    let ident = |v: Value| match v {
        Value::Str(name) => datagrep_drv_postgres::sql::quote_ident(&name).unwrap(),
        other => panic!("expected a name, got {other:?}"),
    };
    let role = ident(scalar(conn.as_ref(), "SELECT current_user::text").await);
    let db = ident(scalar(conn.as_ref(), "SELECT current_database()::text").await);
    for sql in [
        format!("ALTER ROLE {role} SET standard_conforming_strings = off"),
        format!("ALTER DATABASE {db} SET standard_conforming_strings = off"),
    ] {
        conn.execute(Request::native(sql.as_str()))
            .await
            .expect(&sql);
        let fresh = connect().await;
        assert_eq!(
            scalar(fresh.as_ref(), SHOW_SCS).await,
            on,
            "pinned despite `{sql}`"
        );
        fresh.close().await.ok();
    }
    conn.execute(Request::native(format!(
        "ALTER ROLE {role} RESET standard_conforming_strings"
    )))
    .await
    .ok();
    conn.execute(Request::native(format!(
        "ALTER DATABASE {db} RESET standard_conforming_strings"
    )))
    .await
    .ok();

    conn.set_read_only(true).await.expect("set read only");
    for sql in [
        "SET standard_conforming_strings = off",
        "SET LOCAL standard_conforming_strings = off",
        "SELECT set_config('standard_conforming_strings', 'off', false)",
        "RESET standard_conforming_strings",
    ] {
        assert!(
            conn.execute(Request::native(sql)).await.is_err(),
            "read-only ran `{sql}`"
        );
    }
    conn.execute(Request::native(
        "DO $$ BEGIN PERFORM set_config('standard_conforming_strings', 'off', false); END $$",
    ))
    .await
    .expect("a settings-only DO block runs read-only");
    assert_eq!(
        scalar(conn.as_ref(), SHOW_SCS).await,
        on,
        "re-pinned after a read-only DO block"
    );
    conn.set_read_only(false).await.expect("back to read-write");
}

#[tokio::test]
#[ignore]
async fn non_select_returns_ack_shape_without_a_portal() {
    let conn = connect().await;
    conn.execute(Request::native("DROP TABLE IF EXISTS datagrep_ack_test"))
        .await
        .ok();
    conn.execute(Request::native("CREATE TABLE datagrep_ack_test (id int)"))
        .await
        .expect("create");
    let mut cursor = conn
        .execute(Request::native(
            "INSERT INTO datagrep_ack_test VALUES (1), (2), (3)",
        ))
        .await
        .expect("insert");
    match cursor.shape() {
        Shape::Ack { affected, .. } => assert_eq!(*affected, Some(3)),
        other => panic!("expected Ack, got {other:?}"),
    }
    assert!(
        cursor
            .next_batch(FetchHint::default())
            .await
            .unwrap()
            .is_some(),
        "one empty batch, then done"
    );
    assert!(cursor
        .next_batch(FetchHint::default())
        .await
        .unwrap()
        .is_none());
    conn.execute(Request::native("DROP TABLE datagrep_ack_test"))
        .await
        .ok();
}

#[tokio::test]
#[ignore]
async fn quote_ident_survives_a_hostile_identifier() {
    let conn = connect().await;
    let hostile = "weird\"table";
    conn.execute(Request::native(format!(
        "DROP TABLE IF EXISTS {}",
        datagrep_drv_postgres::sql::quote_ident(hostile).unwrap()
    )))
    .await
    .ok();
    let create = format!(
        "CREATE TABLE {} (id int)",
        datagrep_drv_postgres::sql::quote_ident(hostile).unwrap()
    );
    conn.execute(Request::native(create))
        .await
        .expect("create with hostile identifier");
    let drop = format!(
        "DROP TABLE {}",
        datagrep_drv_postgres::sql::quote_ident(hostile).unwrap()
    );
    let result = conn.execute(Request::native(drop)).await;
    assert!(
        result.is_ok(),
        "should be able to drop the table it just created"
    );
}

async fn scalar(conn: &dyn Connection, sql: &str) -> Value {
    let mut cursor = conn.execute(Request::native(sql)).await.expect("query");
    let batch = cursor
        .next_batch(FetchHint::default())
        .await
        .expect("batch")
        .expect("a row");
    let datagrep_api::driver::Payload::Rows(rows) = batch.payload else {
        panic!("expected rows")
    };
    rows[0][0].clone()
}

async fn ddl(conn: &dyn Connection, op: DdlOp) -> Result<(), datagrep_api::DbError> {
    conn.execute(Request::Op(Op::Ddl(op))).await.map(|_| ())
}

fn p(parts: &[&str]) -> ObjectPath {
    ObjectPath::new(parts.iter().map(|s| Arc::from(*s)).collect())
}

#[tokio::test]
#[ignore]
async fn structured_ddl_round_trips_through_the_catalog() {
    let conn = connect().await;
    let schema = "datagrep_ddl_test";
    conn.execute(Request::native(format!(
        "DROP SCHEMA IF EXISTS {schema} CASCADE"
    )))
    .await
    .ok();
    conn.execute(Request::native(format!("CREATE SCHEMA {schema}")))
        .await
        .expect("create schema");
    conn.execute(Request::native(format!(
        "CREATE TABLE {schema}.widgets (id serial PRIMARY KEY, name text NOT NULL)"
    )))
    .await
    .expect("create table");
    conn.execute(Request::native(format!(
        "CREATE VIEW {schema}.widgets_v AS SELECT * FROM {schema}.widgets"
    )))
    .await
    .expect("create view");

    let Value::Str(db) = scalar(conn.as_ref(), "SELECT current_database()").await else {
        panic!("current_database is text")
    };

    let listed = conn
        .catalog()
        .children(
            &p(&[&db, schema]),
            ListOpts {
                limit: 1000,
                ..Default::default()
            },
        )
        .await
        .expect("list relations");
    let node = |name: &str| {
        listed
            .items
            .iter()
            .find(|n| &*n.path.parts()[2] == name)
            .unwrap_or_else(|| panic!("{name} should be listed"))
            .clone()
    };
    let widgets = node("widgets");
    let widgets_v = node("widgets_v");
    assert_eq!(widgets.kind, ObjectKind::Table);
    assert_eq!(widgets_v.kind, ObjectKind::View);

    ddl(
        conn.as_ref(),
        DdlOp::CreateIndex {
            path: widgets.path.clone(),
            name: Arc::from("widgets_name"),
            fields: vec![datagrep_api::FieldPath::field("name")],
            unique: true,
            if_not_exists: true,
        },
    )
    .await
    .expect("create index");
    const INDEX_COUNT: &str =
        "SELECT count(*)::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'datagrep_ddl_test' AND c.relname = 'widgets_name'";
    assert_eq!(
        scalar(conn.as_ref(), INDEX_COUNT).await,
        Value::Str(Arc::from("1"))
    );

    // Repeating it is a no-op only because `if_not_exists` reached the server.
    ddl(
        conn.as_ref(),
        DdlOp::CreateIndex {
            path: widgets.path.clone(),
            name: Arc::from("widgets_name"),
            fields: vec![datagrep_api::FieldPath::field("name")],
            unique: true,
            if_not_exists: true,
        },
    )
    .await
    .expect("create index is idempotent with the guard");

    ddl(
        conn.as_ref(),
        DdlOp::Drop {
            path: widgets.path.child("widgets_name"),
            kind: ObjectKind::Index,
            if_exists: false,
        },
    )
    .await
    .expect("drop index");
    assert_eq!(
        scalar(conn.as_ref(), INDEX_COUNT).await,
        Value::Str(Arc::from("0"))
    );

    // The view drops under the kind the catalog gave it.
    ddl(
        conn.as_ref(),
        DdlOp::Drop {
            path: widgets_v.path.clone(),
            kind: widgets_v.kind,
            if_exists: false,
        },
    )
    .await
    .expect("drop view");

    ddl(
        conn.as_ref(),
        DdlOp::Rename {
            from: widgets.path.clone(),
            to: p(&[&db, schema, "gadgets"]),
            kind: ObjectKind::Table,
        },
    )
    .await
    .expect("rename table");
    assert_eq!(
        scalar(
            conn.as_ref(),
            "SELECT count(*)::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'datagrep_ddl_test' AND c.relname = 'gadgets'"
        )
        .await,
        Value::Str(Arc::from("1"))
    );

    // `if_exists` is the server's, not ours: the same drop twice.
    let gone = p(&[&db, schema, "gadgets"]);
    ddl(
        conn.as_ref(),
        DdlOp::Drop {
            path: gone.clone(),
            kind: ObjectKind::Table,
            if_exists: true,
        },
    )
    .await
    .expect("drop table");
    ddl(
        conn.as_ref(),
        DdlOp::Drop {
            path: gone.clone(),
            kind: ObjectKind::Table,
            if_exists: true,
        },
    )
    .await
    .expect("dropping it again is a no-op");
    assert!(
        ddl(
            conn.as_ref(),
            DdlOp::Drop {
                path: gone,
                kind: ObjectKind::Table,
                if_exists: false,
            },
        )
        .await
        .is_err(),
        "without the guard a missing table must be an error"
    );

    conn.execute(Request::native(format!("DROP SCHEMA {schema} CASCADE")))
        .await
        .expect("clean up");
}

#[tokio::test]
#[ignore]
async fn a_materialized_view_refuses_the_plain_view_drop() {
    let conn = connect().await;
    let schema = "datagrep_ddl_matview";
    conn.execute(Request::native(format!(
        "DROP SCHEMA IF EXISTS {schema} CASCADE"
    )))
    .await
    .ok();
    conn.execute(Request::native(format!("CREATE SCHEMA {schema}")))
        .await
        .expect("create schema");
    conn.execute(Request::native(format!(
        "CREATE MATERIALIZED VIEW {schema}.mv AS SELECT 1 AS n"
    )))
    .await
    .expect("create matview");

    let Value::Str(db) = scalar(conn.as_ref(), "SELECT current_database()").await else {
        panic!("current_database is text")
    };
    let err = ddl(
        conn.as_ref(),
        DdlOp::Drop {
            path: p(&[&db, schema, "mv"]),
            kind: ObjectKind::View,
            if_exists: true,
        },
    )
    .await
    .expect_err("a materialized view is not a view");
    assert!(
        format!("{err}").contains("not a view"),
        "the server's own message should survive: {err}"
    );

    conn.execute(Request::native(format!("DROP SCHEMA {schema} CASCADE")))
        .await
        .expect("clean up");
}

#[tokio::test]
#[ignore]
async fn a_hostile_name_survives_a_structured_drop() {
    let conn = connect().await;
    let hostile = "ddl\"; DROP TABLE other; --";
    let quoted = datagrep_drv_postgres::sql::quote_ident(hostile).unwrap();
    conn.execute(Request::native(format!("DROP TABLE IF EXISTS {quoted}")))
        .await
        .ok();
    conn.execute(Request::native("DROP TABLE IF EXISTS other"))
        .await
        .ok();
    conn.execute(Request::native("CREATE TABLE other (id int)"))
        .await
        .expect("create bystander");
    conn.execute(Request::native(format!("CREATE TABLE {quoted} (id int)")))
        .await
        .expect("create hostile");

    let Value::Str(db) = scalar(conn.as_ref(), "SELECT current_database()").await else {
        panic!("current_database is text")
    };
    ddl(
        conn.as_ref(),
        DdlOp::Drop {
            path: p(&[&db, "public", hostile]),
            kind: ObjectKind::Table,
            if_exists: false,
        },
    )
    .await
    .expect("drop the hostile table");

    assert_eq!(
        scalar(
            conn.as_ref(),
            "SELECT count(*)::text FROM pg_class WHERE relname = 'other'"
        )
        .await,
        Value::Str(Arc::from("1")),
        "the bystander table must still be there"
    );
    conn.execute(Request::native("DROP TABLE other"))
        .await
        .expect("clean up");
}

// Needs a TLS-enabled server whose certificate chains to DATAGREP_TEST_PG_TLS_CA and names DATAGREP_TEST_PG_HOST.
#[tokio::test]
#[ignore]
async fn tls_connects_with_the_given_ca_and_refuses_without_it() {
    let ca = std::env::var("DATAGREP_TEST_PG_TLS_CA").expect("set DATAGREP_TEST_PG_TLS_CA");
    let config = |ca: Option<&str>| {
        let mut values = BTreeMap::new();
        values.insert(
            "host".to_string(),
            ConfigValue::Str(env_or("DATAGREP_TEST_PG_HOST", "localhost")),
        );
        values.insert(
            "port".to_string(),
            ConfigValue::Num(env_or("DATAGREP_TEST_PG_PORT", "5432").parse().unwrap()),
        );
        values.insert(
            "user".to_string(),
            ConfigValue::Str(env_or("DATAGREP_TEST_PG_USER", "postgres")),
        );
        values.insert(
            "database".to_string(),
            ConfigValue::Str(env_or("DATAGREP_TEST_PG_DB", "postgres")),
        );
        values.insert("tls".to_string(), ConfigValue::Str("require".to_string()));
        if let Some(ca) = ca {
            values.insert("tls_ca".to_string(), ConfigValue::Str(ca.to_string()));
        }
        ResolvedConfig::without_secrets(ConnectionConfig {
            driver: Arc::from("postgres"),
            values,
        })
    };
    let driver = PostgresDriver::new();

    let conn = driver
        .connect(&config(Some(&ca)), ConnectCtx::default())
        .await
        .expect("TLS connect with the CA");
    let mut cursor = conn
        .execute(Request::native(
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
        ))
        .await
        .expect("execute");
    let batch = cursor
        .next_batch(FetchHint::default())
        .await
        .expect("batch")
        .expect("a row");
    let datagrep_api::driver::Payload::Rows(rows) = batch.payload else {
        panic!("expected rows")
    };
    assert_eq!(rows[0][0], Value::Bool(true));

    let err = driver
        .connect(&config(None), ConnectCtx::default())
        .await
        .err()
        .expect("a self-signed server must fail against the bundled roots");
    assert!(err.to_string().contains("certificate"), "{err}");
}

#[tokio::test]
#[ignore]
async fn a_writable_connection_keeps_a_write_that_returns_rows() {
    let conn = connect().await;
    conn.execute(Request::native(
        "DROP TABLE IF EXISTS datagrep_returning_test",
    ))
    .await
    .ok();
    conn.execute(Request::native(
        "CREATE TABLE datagrep_returning_test (id int)",
    ))
    .await
    .expect("create");

    let mut cursor = conn
        .execute(Request::native(
            "INSERT INTO datagrep_returning_test VALUES (7) RETURNING id",
        ))
        .await
        .expect("INSERT ... RETURNING on a writable connection");
    let batch = cursor
        .next_batch(FetchHint::default())
        .await
        .expect("batch")
        .expect("the returned row");
    let datagrep_api::driver::Payload::Rows(rows) = batch.payload else {
        panic!("expected rows");
    };
    assert_eq!(rows[0][0], Value::I64(7));
    while cursor
        .next_batch(FetchHint::default())
        .await
        .expect("drain")
        .is_some()
    {}
    cursor.close().await.expect("close");

    let mut count = conn
        .execute(Request::native(
            "SELECT count(*) FROM datagrep_returning_test",
        ))
        .await
        .expect("count");
    let batch = count
        .next_batch(FetchHint::default())
        .await
        .unwrap()
        .unwrap();
    let datagrep_api::driver::Payload::Rows(rows) = batch.payload else {
        panic!("expected rows");
    };
    assert_eq!(rows[0][0], Value::I64(1), "the INSERT was rolled back");
}
