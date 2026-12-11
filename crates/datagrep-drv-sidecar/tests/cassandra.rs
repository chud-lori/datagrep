// Runs against a live Cassandra: DATAGREP_CASSANDRA="host:port user password" for a superuser, with
// query tracing on (`nodetool settraceprobability 1`, system_traces readable at QUORUM), and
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
use datagrep_core::{CoreApi, Profile, ProfileId};
use datagrep_drv_sidecar::{SidecarDriver, CASSANDRA};

fn server() -> Option<Vec<String>> {
    let built = std::env::var_os("DATAGREP_SIDECAR_DIR")
        .is_some_and(|d| std::path::Path::new(&d).join(CASSANDRA.program).is_file());
    let spec: Vec<String> = std::env::var("DATAGREP_CASSANDRA")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if built && spec.len() == 3 {
        Some(spec)
    } else {
        eprintln!("skipped: needs DATAGREP_CASSANDRA and a sidecar build in DATAGREP_SIDECAR_DIR");
        None
    }
}

async fn profile(
    core: &CoreApi,
    spec: &[String],
    safety: SafetyLevel,
    keyspace: Option<&str>,
) -> ProfileId {
    let (host, port) = spec[0].rsplit_once(':').expect("host:port");
    let mut values = BTreeMap::new();
    values.insert("host".into(), ConfigValue::Str(host.into()));
    values.insert("port".into(), ConfigValue::Num(port.parse().unwrap()));
    values.insert("user".into(), ConfigValue::Str(spec[1].clone()));
    values.insert("password".into(), ConfigValue::Str(spec[2].clone()));
    if let Some(ks) = keyspace {
        values.insert("database".into(), ConfigValue::Str(ks.into()));
    }
    core.add_profile_full(Profile {
        id: ProfileId(0),
        name: Arc::from("cassandra"),
        driver: Arc::from("cassandra"),
        config: ConnectionConfig {
            driver: Arc::from("cassandra"),
            values,
        },
        read_only: false,
        safety,
    })
    .await
}

fn core() -> CoreApi {
    let core = CoreApi::new();
    core.register_driver("cassandra", || Arc::new(SidecarDriver::new(&CASSANDRA)));
    core
}

async fn rows(core: &CoreApi, id: ProfileId, cql: &str) -> Vec<Vec<Value>> {
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    let mut cursor = lease
        .execute(Request::native(cql))
        .await
        .unwrap_or_else(|e| panic!("{cql}: {e:?}"));
    let mut out = Vec::new();
    while let Some(batch) = cursor.next_batch(FetchHint::default()).await.unwrap() {
        if let Payload::Rows(rows) = batch.payload {
            out.extend(rows);
        }
    }
    out
}

fn marker(name: &str) -> String {
    format!("dg_{name}_{}", std::process::id())
}

async fn keyspace(core: &CoreApi, admin: ProfileId, name: &str) -> String {
    let ks = marker(name);
    rows(
        core,
        admin,
        &format!(
            "CREATE KEYSPACE IF NOT EXISTS {ks} WITH replication = \
             {{'class': 'SimpleStrategy', 'replication_factor': 1}}"
        ),
    )
    .await;
    ks
}

// Every statement text the server traced, which with tracing on is every statement it received.
async fn traced(core: &CoreApi, admin: ProfileId) -> Vec<String> {
    rows(core, admin, "SELECT parameters FROM system_traces.sessions")
        .await
        .into_iter()
        .filter_map(|r| match r.into_iter().next() {
            Some(Value::Document(doc)) => doc.iter().find_map(|(k, v)| match (k.as_ref(), v) {
                ("query", Value::Str(q)) => Some(q.to_string()),
                _ => None,
            }),
            _ => None,
        })
        .collect()
}

// Waits for the control statement's trace, then counts the traces holding `marker`.
async fn seen_by_server(core: &CoreApi, admin: ProfileId, control: &str, marker: &str) -> usize {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let queries = traced(core, admin).await;
        if queries.iter().any(|q| q.contains(control)) {
            return queries.iter().filter(|q| q.contains(marker)).count();
        }
        assert!(
            Instant::now() < deadline,
            "the control read was never traced; is tracing on (nodetool settraceprobability 1)?"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn assert_gated(core: &CoreApi, id: ProfileId, stmts: &[String]) {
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
    let admin = profile(&core, &spec, SafetyLevel::Silent, None).await;
    let ks = keyspace(&core, admin, "gate").await;
    rows(
        &core,
        admin,
        &format!("CREATE TABLE IF NOT EXISTS {ks}.t (k text PRIMARY KEY, v int)"),
    )
    .await;
    rows(
        &core,
        admin,
        &format!("INSERT INTO {ks}.t (k, v) VALUES ('keep', 1)"),
    )
    .await;
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites, Some(&ks)).await;
    let gated = marker("gated");
    assert_gated(
        &core,
        guarded,
        &[
            format!("INSERT INTO t (k, v) VALUES ('new', 1) /* {gated} */"),
            format!("INSERT INTO t (k, v) VALUES ('new', 1) USING TIMESTAMP 1 /* {gated} */"),
            format!("UPDATE t SET v = 2 WHERE k = 'keep' IF v = 1 /* {gated} */"),
            format!("DELETE FROM t WHERE k = 'keep' /* {gated} */"),
            format!(
                "BEGIN BATCH INSERT INTO t (k, v) VALUES ('new', 1); \
                 DELETE FROM t WHERE k = 'keep'; APPLY BATCH /* {gated} */"
            ),
            format!("TRUNCATE t /* {gated} */"),
            format!("CREATE TABLE gated (k int PRIMARY KEY) /* {gated} */"),
            format!("DROP TABLE t /* {gated} */"),
        ],
    )
    .await;
    let control = marker("gate_read");
    let read = rows(
        &core,
        guarded,
        &format!("SELECT k, v FROM t /* {control} */"),
    )
    .await;

    // The row is untouched, the table is still there, and the created table never appeared.
    assert_eq!(
        read,
        [[Value::Str(Arc::from("keep")), Value::I64(1)]],
        "a gated write changed the data"
    );
    let tables = rows(
        &core,
        admin,
        &format!("SELECT table_name FROM system_schema.tables WHERE keyspace_name = '{ks}'"),
    )
    .await;
    assert_eq!(tables, [[Value::Str(Arc::from("t"))]]);
    assert_eq!(seen_by_server(&core, admin, &control, &gated).await, 0);
    rows(&core, admin, &format!("DROP KEYSPACE {ks}")).await;
}

#[tokio::test]
async fn a_read_of_another_keyspace_is_gated_and_the_server_never_sees_it() {
    let Some(spec) = server() else { return };
    let core = core();
    let admin = profile(&core, &spec, SafetyLevel::Silent, None).await;
    let home = keyspace(&core, admin, "home").await;
    let other = keyspace(&core, admin, "other").await;
    for ks in [&home, &other] {
        rows(
            &core,
            admin,
            &format!("CREATE TABLE IF NOT EXISTS {ks}.t (k int PRIMARY KEY)"),
        )
        .await;
    }
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites, Some(&home)).await;
    let foreign = marker("foreign");
    assert_gated(
        &core,
        guarded,
        &[
            format!("SELECT * FROM {other}.t /* {foreign} */"),
            format!("SELECT * FROM \"{other}\".t /* {foreign} */"),
            format!("DESCRIBE KEYSPACE {other} /* {foreign} */"),
            format!("DESCRIBE TABLE {other}.t /* {foreign} */"),
            format!("SELECT * FROM system_auth.roles /* {foreign} */"),
        ],
    )
    .await;
    let control = marker("home_read");
    rows(
        &core,
        guarded,
        &format!("SELECT * FROM {home}.t /* {control} */"),
    )
    .await;
    assert_eq!(seen_by_server(&core, admin, &control, &foreign).await, 0);
    rows(&core, admin, &format!("DROP KEYSPACE {home}")).await;
    rows(&core, admin, &format!("DROP KEYSPACE {other}")).await;
}

#[tokio::test]
async fn the_cursor_hands_out_a_resume_token_while_rows_remain() {
    let Some(spec) = server() else { return };
    let core = core();
    let admin = profile(&core, &spec, SafetyLevel::Silent, None).await;
    let ks = keyspace(&core, admin, "resume").await;
    rows(
        &core,
        admin,
        &format!("CREATE TABLE IF NOT EXISTS {ks}.t (p int, c int, PRIMARY KEY (p, c))"),
    )
    .await;
    for i in 0..250 {
        rows(
            &core,
            admin,
            &format!("INSERT INTO {ks}.t (p, c) VALUES ({}, {i})", i % 4),
        )
        .await;
    }
    let lease = core.session(admin).unwrap().acquire().await.unwrap();
    let mut cursor = lease
        .execute(Request::native(format!("SELECT * FROM {ks}.t").as_str()))
        .await
        .unwrap();
    let hint = FetchHint {
        max_rows: 60,
        ..FetchHint::default()
    };
    let mut total = 0;
    let mut tokens = 0;
    while let Some(batch) = cursor.next_batch(hint).await.unwrap() {
        if let Payload::Rows(rows) = batch.payload {
            total += rows.len();
        }
        if cursor.resume_token().is_some() {
            tokens += 1;
        }
    }
    assert_eq!(total, 250);
    assert!(tokens >= 4, "only {tokens} batches carried a resume token");
    assert!(cursor.resume_token().is_none());
    drop(lease);
    rows(&core, admin, &format!("DROP KEYSPACE {ks}")).await;
}

#[tokio::test]
async fn a_wrong_password_is_an_auth_error_that_does_not_echo_it() {
    let Some(mut spec) = server() else { return };
    let canary = "not-the-password-31";
    spec[2] = canary.to_string();
    let core = core();
    let id = profile(&core, &spec, SafetyLevel::Silent, None).await;
    let err = core
        .session(id)
        .unwrap()
        .acquire()
        .await
        .expect_err("a wrong password connected");
    assert!(matches!(err, DbError::Auth(_)), "{err:?}");
    assert!(!err.to_string().contains(canary), "{err}");
}
