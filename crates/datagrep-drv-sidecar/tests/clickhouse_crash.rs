// Its own test binary, so the only ClickHouse sidecar this process starts is the one it kills.
// Needs the same DATAGREP_CLICKHOUSE and DATAGREP_SIDECAR_DIR as tests/clickhouse.rs.
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use datagrep_api::config::{ConfigValue, ConnectionConfig, ResolvedConfig};
use datagrep_api::driver::{ConnectCtx, Driver, FetchHint};
use datagrep_api::request::Request;
use datagrep_api::DbError;
use datagrep_drv_sidecar::{SidecarDriver, CLICKHOUSE};

#[tokio::test]
async fn a_sidecar_killed_mid_query_fails_the_query_instead_of_hanging() {
    let built = std::env::var_os("DATAGREP_SIDECAR_DIR")
        .is_some_and(|d| std::path::Path::new(&d).join(CLICKHOUSE.program).is_file());
    let spec: Vec<String> = std::env::var("DATAGREP_CLICKHOUSE")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if !built || spec.len() != 3 {
        eprintln!("skipped: needs DATAGREP_CLICKHOUSE and a sidecar build in DATAGREP_SIDECAR_DIR");
        return;
    }
    let (host, port) = spec[0].rsplit_once(':').expect("host:port");
    let mut values = BTreeMap::new();
    values.insert("host".into(), ConfigValue::Str(host.into()));
    values.insert("port".into(), ConfigValue::Num(port.parse().unwrap()));
    values.insert("user".into(), ConfigValue::Str(spec[1].clone()));
    values.insert("password".into(), ConfigValue::Str(spec[2].clone()));
    let cfg = ResolvedConfig::without_secrets(ConnectionConfig {
        driver: Arc::from("clickhouse"),
        values,
    });

    let driver = SidecarDriver::new(&CLICKHOUSE);
    let conn = driver
        .connect(&cfg, ConnectCtx::default())
        .await
        .expect("connect");
    let mut cursor = conn
        .execute(Request::native(
            "SELECT sleepEachRow(1) FROM numbers(60) SETTINGS max_block_size = 1",
        ))
        .await
        .unwrap();
    let fetch = tokio::spawn(async move { cursor.next_batch(FetchHint::default()).await });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let killed = Command::new("pkill")
        .args(["-KILL", "-P", &std::process::id().to_string(), "-f"])
        .arg(CLICKHOUSE.program)
        .status()
        .expect("pkill runs");
    assert!(killed.success(), "no sidecar child to kill");

    let err = tokio::time::timeout(Duration::from_secs(5), fetch)
        .await
        .expect("the fetch hung after the sidecar died")
        .unwrap()
        .expect_err("a fetch from a dead sidecar succeeded");
    assert!(matches!(err, DbError::Protocol(_)), "{err:?}");
    assert!(
        !err.is_recoverable(),
        "a dead sidecar must poison the connection"
    );
    assert!(conn.ping().await.is_err());
}
