use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use datagrep_api::caps::{Caps, LanguageId, ParamStyle, SqlDialect};
use datagrep_api::config::{ConfigValue, ConnectionConfig};
use datagrep_api::request::Request;
use datagrep_api::safety::{Requirement, SafetyLevel};
use datagrep_api::{DbError, ObjectKind};
use datagrep_core::{CoreApi, Profile, ProfileId, QueryEvent};
use datagrep_drv_sidecar::{EngineManifest, SidecarDriver};

static FAKE: EngineManifest = EngineManifest {
    id: "fake",
    display_name: "Fake",
    program: "unused",
    url_schemes: &["fake"],
    language: LanguageId::Unclassified,
    flags: Caps::SERVER_CANCEL,
    param_style: ParamStyle::None,
    identifier_quote: '"',
    default_port: 1,
    tls_port: None,
    host_key: "host",
    host_label: "Host",
    path_key: "database",
    path_label: "Database",
    levels: &[("table", ObjectKind::Table)],
    options: &[],
    env: &[],
    browse: "",
    tls_files: false,
    user_required: true,
};

// The fake's handshake declares ClickHouse in any mode named `clickhouse...`.
static FAKE_CLICKHOUSE: EngineManifest = EngineManifest {
    id: "fake",
    display_name: "Fake",
    program: "unused",
    url_schemes: &["fake"],
    language: LanguageId::Sql(SqlDialect::Clickhouse),
    flags: Caps::SERVER_CANCEL,
    param_style: ParamStyle::None,
    identifier_quote: '`',
    default_port: 1,
    tls_port: None,
    host_key: "host",
    host_label: "Host",
    path_key: "database",
    path_label: "Database",
    levels: &[("table", ObjectKind::Table)],
    options: &[],
    env: &[],
    browse: "",
    tls_files: false,
    user_required: true,
};

static FAKE_CQL: EngineManifest = EngineManifest {
    id: "fake",
    display_name: "Fake",
    program: "unused",
    url_schemes: &["fake"],
    language: LanguageId::Cql,
    flags: Caps::empty(),
    param_style: ParamStyle::QuestionMark,
    identifier_quote: '"',
    default_port: 1,
    tls_port: None,
    host_key: "host",
    host_label: "Host",
    path_key: "database",
    path_label: "Keyspace",
    levels: &[("table", ObjectKind::Table)],
    options: &[],
    env: &[],
    browse: "",
    tls_files: false,
    user_required: true,
};

async fn core_with(mode: &'static str, safety: SafetyLevel) -> (CoreApi, ProfileId) {
    core_on(&FAKE, mode, safety).await
}

async fn core_on(
    manifest: &'static EngineManifest,
    mode: &'static str,
    safety: SafetyLevel,
) -> (CoreApi, ProfileId) {
    core_in(manifest, mode, safety, None).await
}

async fn core_in(
    manifest: &'static EngineManifest,
    mode: &'static str,
    safety: SafetyLevel,
    database: Option<&str>,
) -> (CoreApi, ProfileId) {
    let core = CoreApi::new();
    core.register_driver("fake", move || {
        Arc::new(SidecarDriver::with_program(
            manifest,
            env!("CARGO_BIN_EXE_datagrep-sidecar-fake"),
            vec![mode.into()],
        ))
    });
    let mut values = BTreeMap::new();
    values.insert("password".into(), ConfigValue::Str("hunter2".into()));
    if let Some(db) = database {
        values.insert("database".into(), ConfigValue::Str(db.into()));
    }
    let id = core
        .add_profile_full(Profile {
            id: ProfileId(0),
            name: Arc::from("pilot"),
            driver: Arc::from("fake"),
            config: ConnectionConfig {
                driver: Arc::from("fake"),
                values,
            },
            read_only: false,
            safety,
        })
        .await;
    (core, id)
}

// The fake exits the moment any execute frame reaches it, so a live ping proves none did.
#[tokio::test]
async fn the_safety_gate_refuses_before_a_frame_is_written_and_fails_closed_on_reads() {
    let (core, id) = core_with("no-execute", SafetyLevel::AuthWrites).await;
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    for stmt in ["UPDATE emp SET sal = 0", "SELECT 1 FROM dual"] {
        match lease.execute(Request::native(stmt)).await {
            Err(DbError::Safety { requirement, .. }) => {
                assert_eq!(requirement, Requirement::Authenticate, "{stmt}")
            }
            other => panic!("{stmt} was not gated: {:?}", other.err()),
        }
    }
    lease
        .ping()
        .await
        .expect("the sidecar never saw an execute");
}

#[tokio::test]
async fn a_clickhouse_write_never_reaches_the_sidecar_and_a_proven_read_does() {
    let (core, id) = core_on(
        &FAKE_CLICKHOUSE,
        "clickhouse-no-execute",
        SafetyLevel::AuthWrites,
    )
    .await;
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    for stmt in [
        "ALTER TABLE events DELETE WHERE 1",
        "ALTER TABLE events ADD COLUMN x UInt8",
        "INSERT INTO events SELECT * FROM staging",
        "OPTIMIZE TABLE events FINAL",
        "SYSTEM DROP DNS CACHE",
        "SET readonly = 0",
        "SELECT * FROM url('http://h/x.csv', CSV)",
        "SELECT $$'$$, sleep(3) -- '",
        "SELECT 1; DROP TABLE events",
    ] {
        match lease.execute(Request::native(stmt)).await {
            Err(DbError::Safety { requirement, .. }) => {
                assert_eq!(requirement, Requirement::Authenticate, "{stmt}")
            }
            other => panic!("{stmt} was not gated: {:?}", other.err()),
        }
    }
    lease
        .ping()
        .await
        .expect("the sidecar never saw an execute");
    drop(lease);

    let (core, id) = core_on(&FAKE_CLICKHOUSE, "clickhouse", SafetyLevel::AuthWrites).await;
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    // The fake answers any SQL with a query error, so reaching it is the proof the gate let it by.
    match lease
        .execute(Request::native(
            "SELECT toDate(ts), count() FROM events GROUP BY 1",
        ))
        .await
    {
        Err(DbError::Query { message, .. }) => assert!(message.contains("SELECT"), "{message}"),
        other => panic!("a proven read did not reach the sidecar: {:?}", other.err()),
    }
}

#[tokio::test]
async fn a_clickhouse_read_of_another_database_never_reaches_the_sidecar() {
    let (core, id) = core_in(
        &FAKE_CLICKHOUSE,
        "clickhouse-no-execute",
        SafetyLevel::AuthWrites,
        Some("staging"),
    )
    .await;
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    for stmt in [
        "SELECT * FROM prod.events",
        "SELECT * FROM events e JOIN `prod`.users u ON e.uid = u.id",
        "SELECT count() FROM events WHERE uid IN prod.banned",
        "SHOW TABLES FROM prod",
        "SHOW COLUMNS FROM events FROM prod",
        "SHOW CREATE DATABASE prod",
        "EXISTS DATABASE prod",
    ] {
        match lease.execute(Request::native(stmt)).await {
            Err(DbError::Safety { requirement, .. }) => {
                assert_eq!(requirement, Requirement::Authenticate, "{stmt}")
            }
            other => panic!("{stmt} was not gated: {:?}", other.err()),
        }
    }
    lease
        .ping()
        .await
        .expect("the sidecar never saw an execute");
}

#[tokio::test]
async fn a_query_streams_and_cancels_through_the_normal_core_path() {
    let (core, id) = core_with("ok", SafetyLevel::Silent).await;
    let mut events = core.queries().subscribe();
    let qid = core
        .run_query(id, Request::native("stream 5000"))
        .await
        .unwrap();
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.unwrap() {
                QueryEvent::Done { qid: q, stats } if q == qid => return stats,
                QueryEvent::Failed { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(done.rows, 5000);

    let qid = core.run_query(id, Request::native("hang")).await.unwrap();
    core.queries().cancel(qid).expect("tracked query");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let QueryEvent::CancelOutcome { qid: q, report } = events.recv().await.unwrap() {
                if q == qid {
                    return report;
                }
            }
        }
    })
    .await
    .expect("the cancel resolved");
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    lease.ping().await.expect("connection usable after cancel");
}

#[tokio::test]
async fn a_cql_write_or_a_read_of_another_keyspace_never_reaches_the_sidecar() {
    let (core, id) = core_in(
        &FAKE_CQL,
        "cql-no-execute",
        SafetyLevel::AuthWrites,
        Some("staging"),
    )
    .await;
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    for stmt in [
        "INSERT INTO events (k) VALUES (1)",
        "UPDATE events SET v = 1 WHERE k = 1 IF v = 0",
        "INSERT INTO events (k) VALUES (1) USING TIMESTAMP 5",
        "BEGIN BATCH DELETE FROM events WHERE k = 1; APPLY BATCH",
        "TRUNCATE events",
        "CREATE MATERIALIZED VIEW v AS SELECT * FROM events WHERE k IS NOT NULL PRIMARY KEY (k)",
        "CREATE FUNCTION f (x int) CALLED ON NULL INPUT RETURNS int LANGUAGE java AS 'return x;'",
        "GRANT MODIFY ON KEYSPACE staging TO r",
        "SELECT my_udf(v) FROM events",
        "SELECT * FROM prod.events",
        "DESCRIBE KEYSPACE prod",
        "USE prod",
    ] {
        match lease.execute(Request::native(stmt)).await {
            Err(DbError::Safety { requirement, .. }) => {
                assert_eq!(requirement, Requirement::Authenticate, "{stmt}")
            }
            other => panic!("{stmt} was not gated: {:?}", other.err()),
        }
    }
    lease
        .ping()
        .await
        .expect("the sidecar never saw an execute");
    drop(lease);

    let (core, id) = core_in(&FAKE_CQL, "cql", SafetyLevel::AuthWrites, Some("staging")).await;
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    // The fake answers any CQL with a query error, so reaching it is the proof the gate let it by.
    match lease
        .execute(Request::native("SELECT * FROM staging.events WHERE k = 1"))
        .await
    {
        Err(DbError::Query { message, .. }) => assert!(message.contains("SELECT"), "{message}"),
        other => panic!("a proven read did not reach the sidecar: {:?}", other.err()),
    }
}
