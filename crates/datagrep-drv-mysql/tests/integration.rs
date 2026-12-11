use std::sync::Arc;
use std::time::{Duration, Instant};

use datagrep_api::config::ResolvedConfig;
use datagrep_api::driver::{ConnectCtx, Connection, FetchHint, Payload};
use datagrep_api::request::{DdlOp, ExecOpts, Op, Request};
use datagrep_api::value::{TzSpec, Value};
use datagrep_api::{Caps, DbError, Driver, ObjectKind, ObjectPath};

use datagrep_drv_mysql::MySqlDriver;

fn test_url() -> String {
    std::env::var("DATAGREP_TEST_MYSQL")
        .expect("set DATAGREP_TEST_MYSQL=mysql://root:secret@127.0.0.1:3306/mysql to run")
}

async fn connect() -> Box<dyn Connection> {
    let driver = MySqlDriver::new();
    let cfg = driver.parse_url(&test_url()).expect("parse test url");
    let resolved = ResolvedConfig::without_secrets(cfg);
    driver
        .connect(&resolved, ConnectCtx::default())
        .await
        .expect("connect to test server")
}

fn native(sql: impl Into<Arc<str>>) -> Request {
    Request::native(sql)
}

fn native_params(sql: impl Into<Arc<str>>, params: Vec<Value>) -> Request {
    Request::Native {
        text: sql.into(),
        params,
        opts: ExecOpts::default(),
    }
}

async fn run_ddl(conn: &dyn Connection, sql: &str) {
    let mut cur = conn.execute(native(sql)).await.unwrap_or_else(|e| {
        panic!("statement failed: {sql}: {e}");
    });
    while cur
        .next_batch(FetchHint::default())
        .await
        .expect("ack")
        .is_some()
    {}
}

async fn collect_rows(conn: &dyn Connection, req: Request) -> Vec<Vec<Value>> {
    let mut cur = conn.execute(req).await.expect("execute");
    let mut rows = Vec::new();
    while let Some(batch) = cur.next_batch(FetchHint::default()).await.expect("batch") {
        if let Payload::Rows(mut r) = batch.payload {
            rows.append(&mut r);
        }
    }
    rows
}

fn seq_100k_sql() -> String {
    let digits = "(SELECT 0 x UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL \
         SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL \
         SELECT 8 UNION ALL SELECT 9)";
    format!(
        "SELECT t1.x + t2.x*10 + t3.x*100 + t4.x*1000 + t5.x*10000 AS n \
         FROM {digits} t1, {digits} t2, {digits} t3, {digits} t4, {digits} t5"
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn server_info_reports_actual_product_and_version() {
    let conn = connect().await;
    let info = conn.server_info();
    assert!(
        &*info.product == "MySQL" || &*info.product == "MariaDB",
        "product: {}",
        info.product
    );
    assert!(!info.version.is_empty());
    // MariaDB must be reported as MariaDB, not mislabeled MySQL.
    if info.version.to_ascii_lowercase().contains("mariadb") {
        assert_eq!(&*info.product, "MariaDB");
    }
    let caps = conn.capabilities();
    assert!(caps.flags.contains(Caps::SERVER_CANCEL));
    println!(
        "connected to {} {} (EXPLAIN_ANALYZE={})",
        info.product,
        info.version,
        caps.flags.contains(Caps::EXPLAIN_ANALYZE)
    );
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn streaming_100k_rows_first_batch_arrives_before_completion() {
    let conn = connect().await;
    let started = Instant::now();
    let mut cur = conn.execute(native(seq_100k_sql())).await.expect("execute");

    let hint = FetchHint {
        max_rows: 500,
        ..FetchHint::default()
    };
    let first = cur
        .next_batch(hint)
        .await
        .expect("first batch")
        .expect("at least one batch");
    let t_first = started.elapsed();
    let first_len = match &first.payload {
        Payload::Rows(rows) => rows.len(),
        other => panic!("expected rows, got {other:?}"),
    };
    assert!(
        first_len <= 500,
        "first batch must respect the hint, got {first_len} rows"
    );
    assert_eq!(
        cur.stats().rows,
        first_len as u64,
        "stats must show only the streamed prefix, not a buffered result"
    );

    let mut total = first_len as u64;
    while let Some(batch) = cur.next_batch(hint).await.expect("batch") {
        if let Payload::Rows(rows) = batch.payload {
            total += rows.len() as u64;
        }
    }
    let t_done = started.elapsed();
    assert_eq!(total, 100_000);
    assert!(
        t_first < t_done,
        "first batch ({t_first:?}) must arrive before completion ({t_done:?})"
    );
    println!("first batch after {t_first:?}, full 100k after {t_done:?}");
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn decimal_round_trips_as_string() {
    let conn = connect().await;
    let db = "dgit_decimal";
    run_ddl(&*conn, &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(&*conn, &format!("CREATE DATABASE {db}")).await;
    run_ddl(
        &*conn,
        &format!("CREATE TABLE {db}.d (v DECIMAL(38,18) NOT NULL)"),
    )
    .await;

    // The value is bound as a Decimal parameter, and cannot survive f64.
    let exact = "12345678901234567890.123456789012345678";
    run_ddl_req(
        &*conn,
        native_params(
            format!("INSERT INTO {db}.d (v) VALUES (?)"),
            vec![Value::Decimal(Arc::from(exact))],
        ),
    )
    .await;

    let rows = collect_rows(&*conn, native(format!("SELECT v FROM {db}.d"))).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0][0],
        Value::Decimal(Arc::from(exact)),
        "DECIMAL must survive byte-exact"
    );

    run_ddl(&*conn, &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}

async fn run_ddl_req(conn: &dyn Connection, req: Request) {
    let mut cur = conn.execute(req).await.expect("execute");
    while cur
        .next_batch(FetchHint::default())
        .await
        .expect("ack")
        .is_some()
    {}
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn cancel_mid_sleep_returns_cancelled_and_connection_survives() {
    let conn = connect().await;
    let canceller = conn.canceller();
    assert_eq!(
        canceller.kind(),
        datagrep_api::CancelKind::ServerSide,
        "MySQL cancellation is a real server-side kill"
    );

    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        canceller.cancel().await
    });

    let started = Instant::now();
    let outcome: Result<(), DbError> = async {
        let mut cur = conn.execute(native("SELECT SLEEP(30)")).await?;
        while cur.next_batch(FetchHint::default()).await?.is_some() {}
        Ok(())
    }
    .await;
    let elapsed = started.elapsed();

    match outcome {
        Err(DbError::Cancelled) => {}
        Ok(()) => {}
        Err(other) => panic!("expected Cancelled (or early end), got {other}"),
    }
    assert!(
        elapsed < Duration::from_secs(15),
        "cancel must not wait out the sleep; took {elapsed:?}"
    );
    let cancel_outcome = cancel_task.await.expect("join").expect("cancel");
    println!("cancel outcome: {cancel_outcome:?}, elapsed {elapsed:?}");

    // The connection must be reusable after the kill.
    let rows = collect_rows(&*conn, native("SELECT 41 + 1")).await;
    assert_eq!(rows, vec![vec![Value::I64(42)]]);
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn undrained_result_does_not_poison_connection() {
    let conn = connect().await;

    {
        let mut cur = conn.execute(native(seq_100k_sql())).await.expect("execute");
        let first = cur
            .next_batch(FetchHint {
                max_rows: 100,
                ..FetchHint::default()
            })
            .await
            .expect("first batch");
        assert!(first.is_some());
        // cur dropped here, ~99_900 rows still on the wire.
    }
    let rows = collect_rows(&*conn, native("SELECT 1 + 1")).await;
    assert_eq!(rows, vec![vec![Value::I64(2)]], "conn poisoned by drop");

    // Drop the cursor without fetching anything at all.
    {
        let cur = conn.execute(native(seq_100k_sql())).await.expect("execute");
        drop(cur);
    }
    let rows = collect_rows(&*conn, native("SELECT 2 + 2")).await;
    assert_eq!(rows, vec![vec![Value::I64(4)]], "conn poisoned by drop");

    // Explicit close() mid-stream.
    {
        let mut cur = conn.execute(native(seq_100k_sql())).await.expect("execute");
        let _ = cur
            .next_batch(FetchHint {
                max_rows: 10,
                ..FetchHint::default()
            })
            .await
            .expect("batch");
        cur.close().await.expect("close");
    }
    let rows = collect_rows(&*conn, native("SELECT 3 + 3")).await;
    assert_eq!(rows, vec![vec![Value::I64(6)]], "conn poisoned by close");

    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn catalog_lists_levels_and_describe_reports_indexes() {
    let conn = connect().await;
    let db = "dgit_catalog";
    run_ddl(&*conn, &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(&*conn, &format!("CREATE DATABASE {db}")).await;
    run_ddl(
        &*conn,
        &format!(
            "CREATE TABLE {db}.users (\
               tenant INT NOT NULL, \
               id INT NOT NULL AUTO_INCREMENT, \
               email VARCHAR(100), \
               first_name VARCHAR(50), \
               last_name VARCHAR(50), \
               PRIMARY KEY (tenant, id), \
               KEY idx_id (id), \
               UNIQUE KEY idx_email (email), \
               KEY idx_name (last_name, first_name))"
        ),
    )
    .await;
    run_ddl(
        &*conn,
        &format!("CREATE VIEW {db}.v_users AS SELECT id, email FROM {db}.users"),
    )
    .await;

    let catalog = conn.catalog();

    // Level shape: database → table → column, no fake schema tier.
    let levels = catalog.levels();
    assert_eq!(levels.len(), 3);

    // Root: databases (one bounded query).
    let dbs = catalog
        .children(&ObjectPath::root(), Default::default())
        .await
        .expect("databases");
    assert!(
        dbs.items.iter().any(|n| n.path.to_string() == db),
        "created database must be listed"
    );

    // Tables under the database, with table/view distinction.
    let tables = catalog
        .children(&ObjectPath::root().child(db), Default::default())
        .await
        .expect("tables");
    let users = tables
        .items
        .iter()
        .find(|n| n.path.parts().last().map(|s| &**s) == Some("users"))
        .expect("users listed");
    assert_eq!(users.kind, datagrep_api::ObjectKind::Table);
    let view = tables
        .items
        .iter()
        .find(|n| n.path.parts().last().map(|s| &**s) == Some("v_users"))
        .expect("view listed");
    assert_eq!(view.kind, datagrep_api::ObjectKind::View);

    // Columns in declared order.
    let cols = catalog
        .children(
            &ObjectPath::root().child(db).child("users"),
            Default::default(),
        )
        .await
        .expect("columns");
    let names: Vec<String> = cols
        .items
        .iter()
        .map(|n| n.path.parts().last().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        ["tenant", "id", "email", "first_name", "last_name"],
        "columns must come back in ordinal order"
    );

    // describe(): schema + identity + the indexes array.
    let detail = catalog
        .describe(&ObjectPath::root().child(db).child("users"))
        .await
        .expect("describe");
    let schema = detail.schema.expect("declared schema");
    assert_eq!(schema.fields.len(), 5);
    let identity = schema.identity.expect("pk identity");
    assert_eq!(
        identity.field_indices,
        vec![0, 1],
        "composite pk (tenant, id)"
    );
    let id_field = &schema.fields[1];
    assert!(id_field
        .flags
        .contains(datagrep_api::FieldFlags::AUTO_GENERATED));

    let indexes = detail
        .extra
        .iter()
        .find(|(k, _)| &**k == "indexes")
        .map(|(_, v)| v.to_string())
        .expect("indexes array present");
    assert!(
        indexes
            .contains(r#""name":"PRIMARY","columns":["tenant","id"],"unique":true,"primary":true"#),
        "PRIMARY with ordered columns: {indexes}"
    );
    assert!(
        indexes.contains(r#""name":"idx_email","columns":["email"],"unique":true,"primary":false"#),
        "unique secondary index: {indexes}"
    );
    assert!(
        indexes
            .contains(r#""name":"idx_name","columns":["last_name","first_name"],"unique":false"#),
        "composite non-unique index keeps column order: {indexes}"
    );

    // Completion: bounded server-side prefix query.
    let completions = catalog
        .complete(datagrep_api::CompletionCtx {
            text: Arc::from("SELECT * FROM use"),
            offset: 17,
            scope: Some(ObjectPath::root().child(db)),
        })
        .await
        .expect("complete");
    assert!(
        completions.iter().any(|c| &*c.label == "users"),
        "prefix completion should find the table: {completions:?}"
    );

    run_ddl(&*conn, &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn type_menagerie_decodes_honestly() {
    let conn = connect().await;
    let db = "dgit_types";
    run_ddl(&*conn, &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(&*conn, &format!("CREATE DATABASE {db}")).await;
    run_ddl(
        &*conn,
        &format!(
            "CREATE TABLE {db}.t (\
               id INT NOT NULL PRIMARY KEY, \
               b TINYINT(1), \
               u BIGINT UNSIGNED, \
               dec38 DECIMAL(38,10), \
               f DOUBLE, \
               s VARCHAR(50), \
               bin VARBINARY(16), \
               d DATE, \
               tm TIME, \
               dt DATETIME, \
               ts TIMESTAMP NULL, \
               yr YEAR, \
               js JSON, \
               en ENUM('red','green'), \
               st SET('a','b'), \
               bt BIT(8), \
               nul INT)"
        ),
    )
    .await;
    run_ddl(
        &*conn,
        &format!(
            "INSERT INTO {db}.t VALUES (\
               1, TRUE, 18446744073709551615, '1234567890.1234567890', 1.5, 'héllo', \
               X'DEADBEEF', '2024-03-01', '-838:59:59', \
               '2024-01-02 03:04:05', '2024-01-02 03:04:05', 2024, \
               '{{\"k\": [1, 2]}}', 'green', 'a,b', b'10100001', NULL)"
        ),
    )
    .await;

    for req in [
        native(format!("SELECT * FROM {db}.t")),
        native_params(
            format!("SELECT * FROM {db}.t WHERE id = ?"),
            vec![Value::I64(1)],
        ),
    ] {
        let rows = collect_rows(&*conn, req).await;
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r[0], Value::I64(1));
        assert_eq!(r[1], Value::Bool(true), "TINYINT(1) is Bool");
        assert_eq!(r[2], Value::U64(u64::MAX), "BIGINT UNSIGNED max");
        assert_eq!(
            r[3],
            Value::Decimal(Arc::from("1234567890.1234567890")),
            "DECIMAL exact, string-backed"
        );
        assert_eq!(r[4], Value::F64(1.5));
        assert_eq!(r[5], Value::Str(Arc::from("héllo")));
        assert_eq!(
            r[6],
            Value::Bytes(bytes::Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF]))
        );
        assert_eq!(r[7], Value::Date(19783), "2024-03-01");
        assert_eq!(
            r[8],
            Value::Time {
                nanos: -((838 * 3600 + 59 * 60 + 59) * 1_000_000_000i64)
            },
            "TIME is a signed duration"
        );
        let expected_micros = 19724 * 86_400_000_000i64 // 2024-01-02
            + (3 * 3600 + 4 * 60 + 5) * 1_000_000;
        assert_eq!(
            r[9],
            Value::Timestamp {
                micros: expected_micros,
                tz: TzSpec::Naive
            },
            "DATETIME is naive"
        );
        assert_eq!(
            r[10],
            Value::Timestamp {
                micros: expected_micros,
                tz: TzSpec::Utc
            },
            "TIMESTAMP is UTC (session pinned to +00:00)"
        );
        assert_eq!(r[11], Value::I64(2024), "YEAR");
        let is_mariadb = &*conn.server_info().product == "MariaDB";
        match (&r[12], is_mariadb) {
            (Value::Json(j), false) => assert!(j.contains("\"k\""), "raw JSON text: {j}"),
            (Value::Str(j), true) => assert!(j.contains("\"k\""), "JSON-as-longtext: {j}"),
            (other, _) => panic!("unexpected JSON decode (mariadb={is_mariadb}): {other:?}"),
        }
        assert_eq!(r[13], Value::Str(Arc::from("green")), "ENUM");
        assert_eq!(r[14], Value::Str(Arc::from("a,b")), "SET");
        assert_eq!(
            r[15],
            Value::Bytes(bytes::Bytes::from_static(&[0b1010_0001])),
            "BIT"
        );
        assert_eq!(r[16], Value::Null);
    }

    run_ddl(&*conn, &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn multi_statement_script_streams_last_result() {
    let conn = connect().await;
    let db = "dgit_multi";
    run_ddl(&*conn, &format!("DROP DATABASE IF EXISTS {db}")).await;
    let script = format!(
        "CREATE DATABASE {db}; \
         CREATE TABLE {db}.t (n INT); \
         INSERT INTO {db}.t VALUES (1), (2), (3); \
         SELECT COUNT(*) FROM {db}.t"
    );
    let rows = collect_rows(&*conn, native(script)).await;
    assert_eq!(rows, vec![vec![Value::I64(3)]]);
    run_ddl(&*conn, &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn set_read_only_is_server_enforced() {
    let conn = connect().await;
    let db = "dgit_ro";
    run_ddl(&*conn, &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(&*conn, &format!("CREATE DATABASE {db}")).await;
    run_ddl(&*conn, &format!("CREATE TABLE {db}.t (n INT)")).await;

    let enforcement = conn.set_read_only(true).await.expect("set read only");
    assert_eq!(enforcement, datagrep_api::Enforcement::Server);

    let write = conn
        .execute(native(format!("INSERT INTO {db}.t VALUES (1)")))
        .await;
    let failed = match write {
        Err(_) => true,
        Ok(mut cur) => cur.next_batch(FetchHint::default()).await.is_err(),
    };
    assert!(failed, "the server itself must refuse the write");

    conn.set_read_only(false).await.expect("set read write");
    run_ddl(&*conn, &format!("INSERT INTO {db}.t VALUES (1)")).await;

    run_ddl(&*conn, &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn a_routine_cannot_lift_read_only_from_inside() {
    let conn = connect().await;
    let db = "dgit_ro_call";
    run_ddl(&*conn, &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(&*conn, &format!("CREATE DATABASE {db}")).await;
    run_ddl(&*conn, &format!("CREATE TABLE {db}.t (n INT)")).await;
    run_ddl(
        &*conn,
        &format!(
            "DELIMITER //\n\
             CREATE PROCEDURE {db}.lift() BEGIN SET SESSION TRANSACTION READ WRITE; END //\n\
             CREATE PROCEDURE {db}.lift_write() BEGIN SET SESSION TRANSACTION READ WRITE; \
             INSERT INTO {db}.t VALUES (1); END //\n\
             CREATE PROCEDURE {db}.lift_commit_write() BEGIN SET SESSION TRANSACTION READ WRITE; \
             COMMIT; INSERT INTO {db}.t VALUES (2); END //\n\
             CREATE PROCEDURE {db}.report() BEGIN SELECT COUNT(*) FROM {db}.t; END //\n\
             DELIMITER ;"
        ),
    )
    .await;

    conn.set_read_only(true).await.expect("set read only");
    for call in ["lift_write", "lift_commit_write"] {
        let outcome = conn.execute(native(format!("CALL {db}.{call}()"))).await;
        let failed = match outcome {
            Err(_) => true,
            Ok(mut cur) => cur.next_batch(FetchHint::default()).await.is_err(),
        };
        assert!(failed, "{call} must not write on a read-only session");
    }
    run_ddl(&*conn, &format!("CALL {db}.lift()")).await;
    let rows = collect_rows(&*conn, native("SELECT @@session.transaction_read_only")).await;
    assert_eq!(rows, vec![vec![Value::I64(1)]], "read-only is re-applied");
    let rows = collect_rows(&*conn, native(format!("CALL {db}.report()"))).await;
    assert_eq!(
        rows,
        vec![vec![Value::I64(0)]],
        "a reading procedure still runs"
    );

    conn.set_read_only(false).await.expect("set read write");
    run_ddl(&*conn, &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn read_only_refuses_grid_edits_and_writable_transactions() {
    let conn = connect().await;
    let db = "dgit_ro_edit";
    run_ddl(&*conn, &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(&*conn, &format!("CREATE DATABASE {db}")).await;
    run_ddl(
        &*conn,
        &format!("CREATE TABLE {db}.t (id INT PRIMARY KEY, n INT)"),
    )
    .await;
    run_ddl(&*conn, &format!("INSERT INTO {db}.t VALUES (1, 0)")).await;
    conn.set_read_only(true).await.expect("set read only");

    let edit = datagrep_api::MutationBatch {
        mutations: vec![datagrep_api::Mutation::Update {
            path: ObjectPath::new(vec![Arc::from(db), Arc::from("t")]),
            key: vec![(datagrep_api::FieldPath::field("id"), Value::I64(1))],
            sets: vec![(datagrep_api::FieldPath::field("n"), Value::I64(1))],
            expect: vec![],
        }],
    };
    assert!(
        matches!(
            conn.execute(Request::Op(Op::Mutate(edit))).await,
            Err(DbError::Unsupported { .. })
        ),
        "a grid edit must be refused before it reaches the server"
    );

    let written = match conn.begin(datagrep_api::TxOpts::default()).await {
        Err(_) => false,
        Ok(tx) => match tx.execute(native(format!("UPDATE {db}.t SET n = 2"))).await {
            Err(_) => false,
            Ok(_) => tx.commit().await.is_ok(),
        },
    };
    assert!(
        !written,
        "a transaction wrote through a read-only connection"
    );

    conn.set_read_only(false).await.expect("set read write");
    let rows = collect_rows(&*conn, native(format!("SELECT n FROM {db}.t"))).await;
    assert_eq!(rows, vec![vec![Value::I64(0)]], "nothing was written");
    run_ddl(&*conn, &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn explain_and_explain_analyze_respect_capability() {
    let conn = connect().await;
    let explain = Request::Op(Op::Explain {
        inner: Box::new(native("SELECT 1")),
        analyze: false,
    });
    let rows = collect_rows(&*conn, explain).await;
    assert!(!rows.is_empty(), "EXPLAIN produces a plan");

    let analyze = Request::Op(Op::Explain {
        inner: Box::new(native("SELECT 1")),
        analyze: true,
    });
    if conn.capabilities().flags.contains(Caps::EXPLAIN_ANALYZE) {
        let rows = collect_rows(&*conn, analyze).await;
        assert!(!rows.is_empty(), "EXPLAIN ANALYZE produces timed plan rows");
    } else {
        assert!(matches!(
            conn.execute(analyze).await,
            Err(DbError::Unsupported { .. })
        ));
    }
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn transactions_commit_rollback_and_savepoints() {
    let conn = connect().await;
    let db = "dgit_txn";
    run_ddl(&*conn, &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(&*conn, &format!("CREATE DATABASE {db}")).await;
    run_ddl(&*conn, &format!("CREATE TABLE {db}.t (n INT)")).await;

    // Rollback discards.
    let txn = conn.begin(Default::default()).await.expect("begin");
    let mut cur = txn
        .execute(native(format!("INSERT INTO {db}.t VALUES (1)")))
        .await
        .expect("insert in txn");
    while cur
        .next_batch(FetchHint::default())
        .await
        .unwrap()
        .is_some()
    {}
    drop(cur);
    txn.rollback().await.expect("rollback");
    let rows = collect_rows(&*conn, native(format!("SELECT COUNT(*) FROM {db}.t"))).await;
    assert_eq!(rows, vec![vec![Value::I64(0)]], "rollback must discard");

    // Commit persists; a savepoint (NESTED_TRANSACTIONS) partially unwinds.
    let txn = conn.begin(Default::default()).await.expect("begin");
    for sql in [
        format!("INSERT INTO {db}.t VALUES (1)"),
        "SAVEPOINT sp1".to_string(),
        format!("INSERT INTO {db}.t VALUES (2)"),
        "ROLLBACK TO SAVEPOINT sp1".to_string(),
    ] {
        let mut cur = txn.execute(native(sql)).await.expect("txn stmt");
        while cur
            .next_batch(FetchHint::default())
            .await
            .unwrap()
            .is_some()
        {}
    }
    txn.commit().await.expect("commit");
    let rows = collect_rows(&*conn, native(format!("SELECT COUNT(*) FROM {db}.t"))).await;
    assert_eq!(
        rows,
        vec![vec![Value::I64(1)]],
        "only the pre-savepoint insert survives"
    );

    run_ddl(&*conn, &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}

async fn ddl_op(conn: &dyn Connection, op: DdlOp) -> Result<(), DbError> {
    let mut cur = conn.execute(Request::Op(Op::Ddl(op))).await?;
    while cur.next_batch(FetchHint::default()).await?.is_some() {}
    Ok(())
}

fn p(parts: &[&str]) -> ObjectPath {
    ObjectPath::new(parts.iter().map(|s| Arc::from(*s)).collect())
}

async fn count_of(conn: &dyn Connection, sql: &str) -> i64 {
    match &collect_rows(conn, native(sql)).await[0][0] {
        Value::I64(n) => *n,
        Value::U64(n) => *n as i64,
        other => panic!("expected a count, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn structured_ddl_round_trips_through_the_catalog() {
    let conn = connect().await;
    let db = "datagrep_ddl_test";
    run_ddl(conn.as_ref(), &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(conn.as_ref(), &format!("CREATE DATABASE {db}")).await;
    run_ddl(
        conn.as_ref(),
        &format!("CREATE TABLE {db}.widgets (id int PRIMARY KEY, name varchar(64) NOT NULL)"),
    )
    .await;
    run_ddl(
        conn.as_ref(),
        &format!("CREATE VIEW {db}.widgets_v AS SELECT * FROM {db}.widgets"),
    )
    .await;

    let listed = conn
        .catalog()
        .children(
            &p(&[db]),
            datagrep_api::catalog::ListOpts {
                limit: 1000,
                ..Default::default()
            },
        )
        .await
        .expect("list tables");
    let widgets = listed
        .items
        .iter()
        .find(|n| &*n.path.parts()[1] == "widgets")
        .expect("widgets should be listed")
        .clone();

    ddl_op(
        conn.as_ref(),
        DdlOp::CreateIndex {
            path: widgets.path.clone(),
            name: Arc::from("widgets_name"),
            fields: vec![datagrep_api::FieldPath::field("name")],
            unique: true,
            if_not_exists: false,
        },
    )
    .await
    .expect("create index");
    let index_count = format!(
        "SELECT COUNT(*) FROM information_schema.statistics WHERE table_schema = '{db}' \
         AND index_name = 'widgets_name'"
    );
    assert_eq!(count_of(conn.as_ref(), &index_count).await, 1);

    // The index is addressed as the table's path plus the index name.
    ddl_op(
        conn.as_ref(),
        DdlOp::Rename {
            from: widgets.path.child("widgets_name"),
            to: widgets.path.child("widgets_label"),
            kind: ObjectKind::Index,
        },
    )
    .await
    .expect("rename index");
    assert_eq!(count_of(conn.as_ref(), &index_count).await, 0);

    ddl_op(
        conn.as_ref(),
        DdlOp::Drop {
            path: widgets.path.child("widgets_label"),
            kind: ObjectKind::Index,
            if_exists: false,
        },
    )
    .await
    .expect("drop index");

    // A view renames through `RENAME TABLE`, and drops as the kind it is.
    ddl_op(
        conn.as_ref(),
        DdlOp::Rename {
            from: p(&[db, "widgets_v"]),
            to: p(&[db, "widgets_view"]),
            kind: ObjectKind::View,
        },
    )
    .await
    .expect("rename view");
    ddl_op(
        conn.as_ref(),
        DdlOp::Drop {
            path: p(&[db, "widgets_view"]),
            kind: ObjectKind::View,
            if_exists: true,
        },
    )
    .await
    .expect("drop view");

    ddl_op(
        conn.as_ref(),
        DdlOp::Rename {
            from: widgets.path.clone(),
            to: p(&[db, "gadgets"]),
            kind: ObjectKind::Table,
        },
    )
    .await
    .expect("rename table");
    assert_eq!(
        count_of(
            conn.as_ref(),
            &format!(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = '{db}' \
                 AND table_name = 'gadgets'"
            )
        )
        .await,
        1
    );

    ddl_op(
        conn.as_ref(),
        DdlOp::Drop {
            path: p(&[db, "gadgets"]),
            kind: ObjectKind::Table,
            if_exists: true,
        },
    )
    .await
    .expect("drop table");
    ddl_op(
        conn.as_ref(),
        DdlOp::Drop {
            path: p(&[db, "gadgets"]),
            kind: ObjectKind::Table,
            if_exists: true,
        },
    )
    .await
    .expect("dropping it again is a no-op");
    assert!(
        ddl_op(
            conn.as_ref(),
            DdlOp::Drop {
                path: p(&[db, "gadgets"]),
                kind: ObjectKind::Table,
                if_exists: false,
            },
        )
        .await
        .is_err(),
        "without the guard a missing table must be an error"
    );

    ddl_op(
        conn.as_ref(),
        DdlOp::Drop {
            path: p(&[db]),
            kind: ObjectKind::Database,
            if_exists: true,
        },
    )
    .await
    .expect("drop database");
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn index_existence_guards_follow_the_flavor() {
    let conn = connect().await;
    let is_mariadb = &*conn.server_info().product == "MariaDB";
    let db = "datagrep_ddl_guard";
    run_ddl(conn.as_ref(), &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(conn.as_ref(), &format!("CREATE DATABASE {db}")).await;
    run_ddl(
        conn.as_ref(),
        &format!("CREATE TABLE {db}.t (id int PRIMARY KEY, name varchar(64))"),
    )
    .await;

    let table = p(&[db, "t"]);
    let guarded_create = DdlOp::CreateIndex {
        path: table.clone(),
        name: Arc::from("t_name"),
        fields: vec![datagrep_api::FieldPath::field("name")],
        unique: false,
        if_not_exists: true,
    };
    let guarded_drop = DdlOp::Drop {
        path: table.child("t_name"),
        kind: ObjectKind::Index,
        if_exists: true,
    };

    if is_mariadb {
        ddl_op(conn.as_ref(), guarded_create.clone())
            .await
            .expect("MariaDB accepts CREATE INDEX IF NOT EXISTS");
        ddl_op(conn.as_ref(), guarded_create)
            .await
            .expect("and so it is idempotent");
        ddl_op(conn.as_ref(), guarded_drop.clone())
            .await
            .expect("MariaDB accepts DROP INDEX IF EXISTS");
        ddl_op(conn.as_ref(), guarded_drop)
            .await
            .expect("and so that is idempotent too");
    } else {
        let err = ddl_op(conn.as_ref(), guarded_create)
            .await
            .expect_err("MySQL has no CREATE INDEX IF NOT EXISTS");
        assert!(matches!(err, DbError::Unsupported { .. }), "{err:?}");
        let err = ddl_op(conn.as_ref(), guarded_drop)
            .await
            .expect_err("MySQL has no DROP INDEX IF EXISTS");
        assert!(matches!(err, DbError::Unsupported { .. }), "{err:?}");

        // Unguarded, the same operations work on both.
        ddl_op(
            conn.as_ref(),
            DdlOp::CreateIndex {
                path: table.clone(),
                name: Arc::from("t_name"),
                fields: vec![datagrep_api::FieldPath::field("name")],
                unique: false,
                if_not_exists: false,
            },
        )
        .await
        .expect("create index");
        ddl_op(
            conn.as_ref(),
            DdlOp::Drop {
                path: table.child("t_name"),
                kind: ObjectKind::Index,
                if_exists: false,
            },
        )
        .await
        .expect("drop index");
    }

    run_ddl(conn.as_ref(), &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live server: set DATAGREP_TEST_MYSQL"]
async fn a_hostile_name_survives_a_structured_drop() {
    let conn = connect().await;
    let db = "datagrep_ddl_hostile";
    let hostile = "ddl`; DROP TABLE bystander; --";
    run_ddl(conn.as_ref(), &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_ddl(conn.as_ref(), &format!("CREATE DATABASE {db}")).await;
    run_ddl(
        conn.as_ref(),
        &format!("CREATE TABLE {db}.bystander (id int)"),
    )
    .await;
    run_ddl(
        conn.as_ref(),
        &format!(
            "CREATE TABLE {db}.{} (id int)",
            datagrep_drv_mysql::sql::quote_ident(hostile).unwrap()
        ),
    )
    .await;

    ddl_op(
        conn.as_ref(),
        DdlOp::Drop {
            path: p(&[db, hostile]),
            kind: ObjectKind::Table,
            if_exists: false,
        },
    )
    .await
    .expect("drop the hostile table");
    assert_eq!(
        count_of(
            conn.as_ref(),
            &format!(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = '{db}' \
                 AND table_name = 'bystander'"
            )
        )
        .await,
        1,
        "the bystander table must still be there"
    );

    run_ddl(conn.as_ref(), &format!("DROP DATABASE {db}")).await;
    conn.close().await.unwrap();
}
