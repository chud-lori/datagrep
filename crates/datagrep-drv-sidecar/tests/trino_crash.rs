// Its own test binary, so the only Trino sidecars this process starts are the ones it kills.
// Needs the same DATAGREP_TRINO, DATAGREP_TRINO_TX_CATALOG and DATAGREP_SIDECAR_DIR as tests/trino_txn.rs.
use std::collections::BTreeMap;
use std::process::Command;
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
async fn a_sidecar_killed_mid_transaction_commits_nothing() {
    let Some((server, catalog)) = spec() else {
        return;
    };
    let setup = SidecarDriver::new(&TRINO);
    let admin = connect(&setup, &server, &catalog).await;
    let table = table(&*admin, &catalog).await;

    let doomed = SidecarDriver::new(&TRINO);
    let conn = connect(&doomed, &server, &catalog).await;
    let tx = conn.begin(TxOpts::default()).await.unwrap();
    tx.execute(Request::native(format!("INSERT INTO {table} VALUES (1)")))
        .await
        .unwrap();
    // Every Trino sidecar of this process dies, the admin's too; it reconnects below.
    let killed = Command::new("pkill")
        .args(["-KILL", "-P", &std::process::id().to_string(), "-f"])
        .arg(TRINO.program)
        .status()
        .expect("pkill runs");
    assert!(killed.success(), "no sidecar child to kill");
    let committed = tokio::time::timeout(Duration::from_secs(5), tx.commit())
        .await
        .expect("commit hung after the sidecar died");
    assert!(
        matches!(committed, Err(DbError::Protocol(ref why)) if why.contains("not confirmed as committed")),
        "{committed:?}"
    );
    let after = connect(&SidecarDriver::new(&TRINO), &server, &catalog).await;
    assert_eq!(count(&*after, &table).await, Value::I64(0));
}
