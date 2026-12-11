// Runs against a live ClickHouse: DATAGREP_CLICKHOUSE="host:port user password" and
// DATAGREP_SIDECAR_DIR holding a build of the engine. Skipped when either is missing.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use datagrep_api::config::{ConfigValue, ConnectionConfig};
use datagrep_api::driver::FetchHint;
use datagrep_api::request::Request;
use datagrep_api::safety::{Requirement, SafetyLevel};
use datagrep_api::value::Value;
use datagrep_api::{DbError, Payload};
use datagrep_core::{CoreApi, Profile, ProfileId, QueryEvent};
use datagrep_drv_sidecar::{SidecarDriver, CLICKHOUSE};

fn server() -> Option<Vec<String>> {
    let built = std::env::var_os("DATAGREP_SIDECAR_DIR")
        .is_some_and(|d| std::path::Path::new(&d).join(CLICKHOUSE.program).is_file());
    let spec: Vec<String> = std::env::var("DATAGREP_CLICKHOUSE")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if built && spec.len() == 3 {
        Some(spec)
    } else {
        eprintln!("skipped: needs DATAGREP_CLICKHOUSE and a sidecar build in DATAGREP_SIDECAR_DIR");
        None
    }
}

async fn profile(core: &CoreApi, spec: &[String], safety: SafetyLevel) -> ProfileId {
    profile_in(core, spec, safety, None).await
}

async fn profile_in(
    core: &CoreApi,
    spec: &[String],
    safety: SafetyLevel,
    database: Option<&str>,
) -> ProfileId {
    let (host, port) = spec[0].rsplit_once(':').expect("host:port");
    let mut values = BTreeMap::new();
    values.insert("host".into(), ConfigValue::Str(host.into()));
    values.insert("port".into(), ConfigValue::Num(port.parse().unwrap()));
    values.insert("user".into(), ConfigValue::Str(spec[1].clone()));
    values.insert("password".into(), ConfigValue::Str(spec[2].clone()));
    if let Some(db) = database {
        values.insert("database".into(), ConfigValue::Str(db.into()));
    }
    core.add_profile_full(Profile {
        id: ProfileId(0),
        name: Arc::from("clickhouse"),
        driver: Arc::from("clickhouse"),
        config: ConnectionConfig {
            driver: Arc::from("clickhouse"),
            values,
        },
        read_only: false,
        safety,
    })
    .await
}

fn core() -> CoreApi {
    let core = CoreApi::new();
    core.register_driver("clickhouse", || Arc::new(SidecarDriver::new(&CLICKHOUSE)));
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

// How many times the server logged a statement containing `marker`, not counting this lookup.
async fn seen_by_server(core: &CoreApi, admin: ProfileId, marker: &str) -> u64 {
    rows(core, admin, "SYSTEM FLUSH LOGS").await;
    let found = rows(
        core,
        admin,
        &format!(
            "SELECT count() FROM system.query_log WHERE query LIKE '%{marker}%' \
             AND query NOT LIKE '%system.query_log%'"
        ),
    )
    .await;
    match found.first().and_then(|r| r.first()) {
        Some(Value::U64(n)) => *n,
        other => panic!("count() came back as {other:?}"),
    }
}

fn marker(name: &str) -> String {
    format!("dg_{name}_{}", std::process::id())
}

#[tokio::test]
async fn the_gate_refuses_an_alter_and_the_server_never_sees_it() {
    let Some(spec) = server() else { return };
    let core = core();
    let admin = profile(&core, &spec, SafetyLevel::Silent).await;
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites).await;
    let table = marker("gate");
    rows(
        &core,
        admin,
        &format!("CREATE TABLE IF NOT EXISTS default.{table} (x UInt8) ENGINE = Memory"),
    )
    .await;

    let lease = core.session(guarded).unwrap().acquire().await.unwrap();
    for stmt in [
        format!("ALTER TABLE default.{table} ADD COLUMN gated UInt8"),
        format!("ALTER TABLE default.{table} DELETE WHERE 1 /* {table}_mutation */"),
        format!("INSERT INTO default.{table} SELECT 1 /* {table}_insert */"),
    ] {
        match lease.execute(Request::native(stmt.as_str())).await {
            Err(DbError::Safety { requirement, .. }) => {
                assert_eq!(requirement, Requirement::Authenticate, "{stmt}")
            }
            other => panic!("{stmt} was not gated: {:?}", other.err()),
        }
    }
    let read = format!("SELECT count() FROM default.{table} /* {table}_read */");
    lease.execute(Request::native(read.as_str())).await.unwrap();
    drop(lease);

    assert_eq!(seen_by_server(&core, admin, "ADD COLUMN gated").await, 0);
    assert_eq!(
        seen_by_server(&core, admin, &format!("{table}_mutation")).await,
        0
    );
    assert_eq!(
        seen_by_server(&core, admin, &format!("{table}_insert")).await,
        0
    );
    // The control: the read went through the same gate and the server logged it.
    assert!(seen_by_server(&core, admin, &format!("{table}_read")).await > 0);
    rows(&core, admin, &format!("DROP TABLE default.{table}")).await;
}

#[tokio::test]
async fn a_read_of_another_database_is_gated_and_the_server_never_sees_it() {
    let Some(spec) = server() else { return };
    let core = core();
    let admin = profile(&core, &spec, SafetyLevel::Silent).await;
    let guarded = profile_in(&core, &spec, SafetyLevel::AuthWrites, Some("default")).await;
    let other = marker("other");
    rows(
        &core,
        admin,
        &format!("CREATE DATABASE IF NOT EXISTS {other}"),
    )
    .await;
    for table in [format!("{other}.t"), format!("default.{other}")] {
        rows(
            &core,
            admin,
            &format!("CREATE TABLE IF NOT EXISTS {table} (x UInt8) ENGINE = Memory"),
        )
        .await;
    }

    let lease = core.session(guarded).unwrap().acquire().await.unwrap();
    for foreign in [
        format!("SELECT count() FROM {other}.t /* {other}_foreign */"),
        format!("SHOW TABLES FROM {other} /* {other}_foreign */"),
        format!("SHOW COLUMNS FROM t FROM {other} /* {other}_foreign */"),
        format!("SHOW CREATE DATABASE {other} /* {other}_foreign */"),
        format!("EXISTS DATABASE {other} /* {other}_foreign */"),
    ] {
        match lease.execute(Request::native(foreign.as_str())).await {
            Err(DbError::Safety { requirement, .. }) => {
                assert_eq!(requirement, Requirement::Authenticate, "{foreign}")
            }
            other => panic!(
                "a read of another database was not gated: {foreign}: {:?}",
                other.err()
            ),
        }
    }
    let local = format!("SELECT count() FROM default.{other} /* {other}_local */");
    lease
        .execute(Request::native(local.as_str()))
        .await
        .unwrap();
    drop(lease);

    assert_eq!(
        seen_by_server(&core, admin, &format!("{other}_foreign")).await,
        0
    );
    // The control: a read of the profile's own database reached the server.
    assert!(seen_by_server(&core, admin, &format!("{other}_local")).await > 0);
    rows(&core, admin, &format!("DROP DATABASE {other}")).await;
    rows(&core, admin, &format!("DROP TABLE default.{other}")).await;
}

#[tokio::test]
async fn the_server_block_size_follows_the_first_fetch_size() {
    let Some(spec) = server() else { return };
    let core = core();
    let id = profile(&core, &spec, SafetyLevel::Silent).await;
    let got = rows(&core, id, "SELECT toString(getSetting('max_block_size'))").await;
    // The first fetch asks for 500 rows, which is below the one-granule floor.
    assert_eq!(got, [[Value::Str(Arc::from("8192"))]]);
}

// The core's result store caps what it keeps, so this counts straight off the gated lease.
#[tokio::test]
async fn a_million_rows_stream_through_the_gated_lease() {
    let Some(spec) = server() else { return };
    let core = core();
    let id = profile(&core, &spec, SafetyLevel::AuthWrites).await;
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    let started = Instant::now();
    let mut cursor = lease
        .execute(Request::native(
            "SELECT number, toString(number) AS s FROM numbers(1000000)",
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
    let mut events = core.queries().subscribe();
    let qid = core
        .run_query(
            id,
            Request::native(
                format!(
                    "SELECT sleepEachRow(1) FROM numbers(60) /* {tag} */ \
                     SETTINGS max_block_size = 1"
                )
                .as_str(),
            ),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let asked = Instant::now();
    core.queries().cancel(qid).expect("tracked query");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let QueryEvent::CancelOutcome { qid: q, .. } = events.recv().await.unwrap() {
                if q == qid {
                    return;
                }
            }
        }
    })
    .await
    .expect("the cancel resolved");
    eprintln!("cancel resolved in {:?}", asked.elapsed());

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let running = rows(
            &core,
            id,
            &format!(
                "SELECT count() FROM system.processes WHERE query LIKE '%{tag}%' \
                 AND query NOT LIKE '%system.processes%'"
            ),
        )
        .await;
        if matches!(running.first().and_then(|r| r.first()), Some(Value::U64(0))) {
            break;
        }
        assert!(Instant::now() < deadline, "the server still runs the query");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    lease.ping().await.expect("connection usable after cancel");
}

#[tokio::test]
async fn a_wrong_password_is_an_auth_error_that_does_not_echo_it() {
    let Some(mut spec) = server() else { return };
    let canary = "not-the-password-31";
    spec[2] = canary.to_string();
    let core = core();
    let id = profile(&core, &spec, SafetyLevel::Silent).await;
    let err = core
        .session(id)
        .unwrap()
        .acquire()
        .await
        .expect_err("a wrong password connected");
    assert!(matches!(err, DbError::Auth(_)), "{err:?}");
    assert!(!err.to_string().contains(canary), "{err}");
}
