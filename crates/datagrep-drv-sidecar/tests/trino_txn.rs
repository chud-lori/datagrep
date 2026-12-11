// Transactions against a live Trino: DATAGREP_TRINO="host:port user", DATAGREP_TRINO_TX_CATALOG naming a
// catalog that takes writes inside a transaction (Hive does; memory accepts writes only in autocommit),
// and DATAGREP_SIDECAR_DIR.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use datagrep_api::config::{ConfigValue, ConnectionConfig, ResolvedConfig};
use datagrep_api::driver::{ConnectCtx, Connection, Driver, FetchHint, TxOpts};
use datagrep_api::request::Request;
use datagrep_api::value::Value;
use datagrep_api::{DbError, Payload};
use datagrep_drv_sidecar::{SidecarDriver, TRINO};

fn spec() -> Option<(Vec<String>, String)> {
    let built = std::env::var_os("DATAGREP_SIDECAR_DIR")
        .is_some_and(|d| std::path::Path::new(&d).join(TRINO.program).is_file());
    let server: Vec<String> = std::env::var("DATAGREP_TRINO")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    match std::env::var("DATAGREP_TRINO_TX_CATALOG") {
        Ok(catalog) if built && server.len() == 2 && !catalog.is_empty() => Some((server, catalog)),
        _ => {
            eprintln!(
                "skipped: needs DATAGREP_TRINO, DATAGREP_TRINO_TX_CATALOG and DATAGREP_SIDECAR_DIR"
            );
            None
        }
    }
}

async fn connect(driver: &SidecarDriver, server: &[String], catalog: &str) -> Box<dyn Connection> {
    let (host, port) = server[0].rsplit_once(':').expect("host:port");
    let mut values = BTreeMap::new();
    values.insert("host".into(), ConfigValue::Str(host.into()));
    values.insert("port".into(), ConfigValue::Num(port.parse().unwrap()));
    values.insert("user".into(), ConfigValue::Str(server[1].clone()));
    values.insert("catalog".into(), ConfigValue::Str(catalog.into()));
    values.insert("schema".into(), ConfigValue::Str("dg_tx".into()));
    let cfg = ResolvedConfig::without_secrets(ConnectionConfig {
        driver: Arc::from("trino"),
        values,
    });
    driver
        .connect(&cfg, ConnectCtx::default())
        .await
        .expect("connect")
}

async fn run(conn: &dyn Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut cursor = conn.execute(Request::native(sql)).await.unwrap();
    let mut out = Vec::new();
    while let Some(batch) = cursor.next_batch(FetchHint::default()).await.unwrap() {
        if let Payload::Rows(rows) = batch.payload {
            out.extend(rows);
        }
    }
    out
}

async fn table(conn: &dyn Connection, catalog: &str) -> String {
    run(
        conn,
        &format!("CREATE SCHEMA IF NOT EXISTS {catalog}.dg_tx"),
    )
    .await;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("t_{nanos}");
    run(conn, &format!("CREATE TABLE {name} (x bigint)")).await;
    name
}

async fn count(conn: &dyn Connection, table: &str) -> Value {
    run(conn, &format!("SELECT count(*) FROM {table}")).await[0][0].clone()
}

#[tokio::test]
async fn commit_keeps_the_writes_and_rollback_discards_them() {
    let Some((server, catalog)) = spec() else {
        return;
    };
    let driver = SidecarDriver::new(&TRINO);
    let conn = connect(&driver, &server, &catalog).await;
    let table = table(&*conn, &catalog).await;

    let tx = conn.begin(TxOpts::default()).await.unwrap();
    tx.execute(Request::native(format!("INSERT INTO {table} VALUES (1)")))
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(count(&*conn, &table).await, Value::I64(0));

    let tx = conn.begin(TxOpts::default()).await.unwrap();
    tx.execute(Request::native(format!("INSERT INTO {table} VALUES (2)")))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(count(&*conn, &table).await, Value::I64(1));

    let tx = conn.begin(TxOpts::default()).await.unwrap();
    tx.execute(Request::native(format!("INSERT INTO {table} VALUES (3)")))
        .await
        .unwrap();
    drop(tx);
    // A connection holds one transaction, so a new begin succeeds only once the dropped one has ended.
    let next = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match conn.begin(TxOpts::default()).await {
                Ok(tx) => return tx,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    })
    .await
    .expect("the dropped transaction stayed open");
    next.rollback().await.unwrap();
    assert_eq!(count(&*conn, &table).await, Value::I64(1));
}

#[tokio::test]
async fn a_read_only_connection_cannot_write_inside_a_transaction() {
    let Some((server, catalog)) = spec() else {
        return;
    };
    let driver = SidecarDriver::new(&TRINO);
    let conn = connect(&driver, &server, &catalog).await;
    let table = table(&*conn, &catalog).await;
    conn.set_read_only(true).await.unwrap();
    let tx = conn.begin(TxOpts::default()).await.unwrap();
    let written = tx
        .execute(Request::native(format!("INSERT INTO {table} VALUES (1)")))
        .await;
    assert!(
        matches!(written, Err(DbError::Query { ref message, .. }) if message.contains("read-only")),
        "{:?}",
        written.err()
    );
    tx.rollback().await.unwrap();
    conn.set_read_only(false).await.unwrap();
    assert_eq!(count(&*conn, &table).await, Value::I64(0));
}
