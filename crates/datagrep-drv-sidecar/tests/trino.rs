// Runs against a live Trino with the memory and tpch catalogs: DATAGREP_TRINO="host:port user" and
// DATAGREP_SIDECAR_DIR holding a build of the engine. Skipped when either is missing.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use datagrep_api::config::{ConfigValue, ConnectionConfig};
use datagrep_api::driver::FetchHint;
use datagrep_api::request::Request;
use datagrep_api::safety::{Requirement, SafetyLevel};
use datagrep_api::value::Value;
use datagrep_api::{DbError, Enforcement, Payload};
use datagrep_core::{CoreApi, Profile, ProfileId};
use datagrep_drv_sidecar::{SidecarDriver, TRINO};

fn server() -> Option<Vec<String>> {
    let built = std::env::var_os("DATAGREP_SIDECAR_DIR")
        .is_some_and(|d| std::path::Path::new(&d).join(TRINO.program).is_file());
    let spec: Vec<String> = std::env::var("DATAGREP_TRINO")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if built && spec.len() == 2 {
        Some(spec)
    } else {
        eprintln!("skipped: needs DATAGREP_TRINO and a sidecar build in DATAGREP_SIDECAR_DIR");
        None
    }
}

async fn profile(core: &CoreApi, spec: &[String], safety: SafetyLevel) -> ProfileId {
    profile_in(core, spec, safety, "memory", "default").await
}

async fn profile_in(
    core: &CoreApi,
    spec: &[String],
    safety: SafetyLevel,
    catalog: &str,
    schema: &str,
) -> ProfileId {
    let (host, port) = spec[0].rsplit_once(':').expect("host:port");
    let mut values = BTreeMap::new();
    values.insert("host".into(), ConfigValue::Str(host.into()));
    values.insert("port".into(), ConfigValue::Num(port.parse().unwrap()));
    values.insert("user".into(), ConfigValue::Str(spec[1].clone()));
    values.insert("catalog".into(), ConfigValue::Str(catalog.into()));
    values.insert("schema".into(), ConfigValue::Str(schema.into()));
    core.add_profile_full(Profile {
        id: ProfileId(0),
        name: Arc::from("trino"),
        driver: Arc::from("trino"),
        config: ConnectionConfig {
            driver: Arc::from("trino"),
            values,
        },
        read_only: false,
        safety,
    })
    .await
}

fn core() -> CoreApi {
    let core = CoreApi::new();
    core.register_driver("trino", || Arc::new(SidecarDriver::new(&TRINO)));
    core
}

async fn rows(core: &CoreApi, id: ProfileId, sql: &str) -> Vec<Vec<Value>> {
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    let mut cursor = lease.execute(Request::native(sql)).await.unwrap();
    let mut out = Vec::new();
    while let Some(batch) = cursor.next_batch(FetchHint::default()).await.unwrap() {
        if let Payload::Rows(rows) = batch.payload {
            out.extend(rows);
        }
    }
    out
}

// How many statements containing `marker` the coordinator has seen, not counting this lookup.
async fn seen_by_server(core: &CoreApi, admin: ProfileId, marker: &str) -> i64 {
    let found = rows(
        core,
        admin,
        &format!(
            "SELECT count(*) FROM system.runtime.queries WHERE strpos(query, '{marker}') > 0 \
             AND strpos(query, 'system.runtime') = 0"
        ),
    )
    .await;
    match found.first().and_then(|r| r.first()) {
        Some(Value::I64(n)) => *n,
        other => panic!("count(*) came back as {other:?}"),
    }
}

fn marker(name: &str) -> String {
    format!("dg_{name}_{}", std::process::id())
}

async fn refused(core: &CoreApi, id: ProfileId, stmts: &[String]) {
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    for stmt in stmts {
        match lease.execute(Request::native(stmt.as_str())).await {
            Err(DbError::Safety { requirement, .. }) => {
                assert_eq!(requirement, Requirement::Authenticate, "{stmt}")
            }
            other => panic!("{stmt} was not gated: {:?}", other.err()),
        }
    }
}

#[tokio::test]
async fn the_gate_refuses_writes_and_the_server_never_sees_them() {
    let Some(spec) = server() else { return };
    let core = core();
    let admin = profile(&core, &spec, SafetyLevel::Silent).await;
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites).await;
    let table = marker("gate");
    rows(&core, admin, &format!("CREATE TABLE {table} (x bigint)")).await;

    refused(
        &core,
        guarded,
        &[
            format!("INSERT INTO {table} VALUES (1) /* {table}_write */"),
            format!("CREATE TABLE {table}_copy AS SELECT * FROM {table} /* {table}_write */"),
            format!("DELETE FROM {table} /* {table}_write */"),
            format!("EXPLAIN ANALYZE SELECT * FROM {table} /* {table}_write */"),
            format!("SET SESSION query_max_run_time = '1h' /* {table}_write */"),
            format!("CALL system.runtime.kill_query(query_id => 'x', message => '{table}_write')"),
        ],
    )
    .await;
    let read = format!("SELECT count(*) FROM {table} /* {table}_read */");
    rows(&core, guarded, &read).await;

    assert_eq!(
        seen_by_server(&core, admin, &format!("{table}_write")).await,
        0
    );
    // The control: the read went through the same gate and the coordinator saw it.
    assert!(seen_by_server(&core, admin, &format!("{table}_read")).await > 0);
    rows(&core, admin, &format!("DROP TABLE {table}")).await;
}

#[tokio::test]
async fn a_read_of_another_catalog_or_schema_is_gated_and_the_server_never_sees_it() {
    let Some(spec) = server() else { return };
    let core = core();
    let admin = profile(&core, &spec, SafetyLevel::Silent).await;
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites).await;
    let other = marker("other");
    rows(&core, admin, &format!("CREATE SCHEMA memory.{other}")).await;
    rows(
        &core,
        admin,
        &format!("CREATE TABLE memory.{other}.t (x bigint)"),
    )
    .await;
    rows(&core, admin, &format!("CREATE TABLE {other} (x bigint)")).await;

    refused(
        &core,
        guarded,
        &[
            format!("SELECT count(*) FROM tpch.tiny.nation /* {other}_foreign */"),
            format!("SELECT count(*) FROM memory.{other}.t /* {other}_foreign */"),
            format!("SELECT count(*) FROM {other}.t /* {other}_foreign */"),
            format!("SHOW TABLES FROM {other} /* {other}_foreign */"),
            format!("SHOW TABLES FROM tpch.tiny /* {other}_foreign */"),
            format!("SHOW SCHEMAS FROM tpch /* {other}_foreign */"),
            format!("DESCRIBE tpch.tiny.nation /* {other}_foreign */"),
            format!("USE tpch.tiny /* {other}_foreign */"),
        ],
    )
    .await;
    rows(
        &core,
        guarded,
        &format!("SELECT count(*) FROM memory.default.{other} /* {other}_local */"),
    )
    .await;

    assert_eq!(
        seen_by_server(&core, admin, &format!("{other}_foreign")).await,
        0
    );
    // The control: a read of the profile's own schema reached the coordinator.
    assert!(seen_by_server(&core, admin, &format!("{other}_local")).await > 0);
    rows(&core, admin, &format!("DROP TABLE {other}")).await;
    rows(&core, admin, &format!("DROP TABLE memory.{other}.t")).await;
    rows(&core, admin, &format!("DROP SCHEMA memory.{other}")).await;
}

#[tokio::test]
async fn a_read_only_connection_is_held_by_the_server() {
    let Some(spec) = server() else { return };
    let core = core();
    let admin = profile(&core, &spec, SafetyLevel::Silent).await;
    let read_only = profile(&core, &spec, SafetyLevel::Silent).await;
    let table = marker("ro");
    rows(&core, admin, &format!("CREATE TABLE {table} (x bigint)")).await;

    let lease = core.session(read_only).unwrap().acquire().await.unwrap();
    assert_eq!(
        lease.set_read_only(true).await.unwrap(),
        Enforcement::Server
    );
    for stmt in [
        format!("INSERT INTO {table} VALUES (1)"),
        format!("DROP TABLE {table}"),
    ] {
        let err = match lease.execute(Request::native(stmt.as_str())).await {
            Ok(_) => panic!("{stmt} ran on a read-only connection"),
            Err(err) => err,
        };
        assert!(matches!(err, DbError::Query { .. }), "{stmt}: {err:?}");
    }
    drop(lease);
    let count = rows(&core, admin, &format!("SELECT count(*) FROM {table}")).await;
    assert_eq!(count, [[Value::I64(0)]]);
    rows(&core, admin, &format!("DROP TABLE {table}")).await;
}

// The core's result store caps what it keeps, so this counts straight off the gated lease.
#[tokio::test]
async fn a_million_rows_stream_through_the_gated_lease() {
    let Some(spec) = server() else { return };
    let core = core();
    let id = profile_in(&core, &spec, SafetyLevel::AuthWrites, "tpch", "sf1").await;
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    let started = Instant::now();
    let mut cursor = lease
        .execute(Request::native(
            "SELECT orderkey, orderstatus FROM orders LIMIT 1000000",
        ))
        .await
        .unwrap();
    let mut total = 0usize;
    while let Some(batch) = cursor.next_batch(FetchHint::default()).await.unwrap() {
        if let Payload::Rows(rows) = batch.payload {
            total += rows.len();
        }
    }
    assert_eq!(total, 1_000_000);
    eprintln!("1M rows in {:?}", started.elapsed());
}

#[tokio::test]
async fn cancel_stops_the_query_on_the_server_and_the_connection_recovers() {
    let Some(spec) = server() else { return };
    let core = core();
    let id = profile(&core, &spec, SafetyLevel::Silent).await;
    let tag = marker("cancel");
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    // Trino sends no columns before the first rows, so this cancel lands while execute still waits.
    let canceller = lease.canceller();
    let cancel = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        (Instant::now(), canceller.cancel().await)
    });
    let sql = format!(
        "SELECT count(*) AS {tag} FROM tpch.sf100.lineitem a CROSS JOIN tpch.sf100.lineitem b"
    );
    let err = tokio::time::timeout(
        Duration::from_secs(10),
        lease.execute(Request::native(sql.as_str())),
    )
    .await
    .expect("the cancel ended the execute")
    .err()
    .expect("a cancelled query has no result");
    assert!(matches!(err, DbError::Cancelled), "{err:?}");
    let (asked, outcome) = cancel.await.unwrap();
    outcome.unwrap();
    eprintln!("cancel resolved in {:?}", asked.elapsed());
    drop(lease);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = rows(
            &core,
            id,
            &format!(
                "SELECT state, error_code FROM system.runtime.queries \
                 WHERE starts_with(query, 'SELECT count(*) AS {tag}')"
            ),
        )
        .await;
        if state
            == [[
                Value::Str(Arc::from("FAILED")),
                Value::Str(Arc::from("USER_CANCELED")),
            ]]
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the server still runs the query: {state:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    lease.ping().await.expect("connection usable after cancel");
}
