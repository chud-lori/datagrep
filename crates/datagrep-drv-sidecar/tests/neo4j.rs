// Runs against a live Neo4j: DATAGREP_NEO4J="host:port user password" and
// DATAGREP_SIDECAR_DIR holding a build of the engine. Skipped when either is missing.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow_array::{Array, StringArray};
use datagrep_api::config::{ConfigValue, ConnectionConfig};
use datagrep_api::driver::FetchHint;
use datagrep_api::request::Request;
use datagrep_api::safety::{Requirement, SafetyLevel};
use datagrep_api::value::Value;
use datagrep_api::{DbError, Enforcement, Payload};
use datagrep_core::{CoreApi, Profile, ProfileId, WindowSlice};
use datagrep_drv_sidecar::{SidecarDriver, NEO4J};

fn server() -> Option<Vec<String>> {
    let built = std::env::var_os("DATAGREP_SIDECAR_DIR")
        .is_some_and(|d| std::path::Path::new(&d).join(NEO4J.program).is_file());
    let spec: Vec<String> = std::env::var("DATAGREP_NEO4J")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if built && spec.len() == 3 {
        Some(spec)
    } else {
        eprintln!("skipped: needs DATAGREP_NEO4J and a sidecar build in DATAGREP_SIDECAR_DIR");
        None
    }
}

async fn profile(core: &CoreApi, spec: &[String], safety: SafetyLevel) -> ProfileId {
    let (host, port) = spec[0].rsplit_once(':').expect("host:port");
    let mut values = BTreeMap::new();
    values.insert("host".into(), ConfigValue::Str(host.into()));
    values.insert("port".into(), ConfigValue::Num(port.parse().unwrap()));
    values.insert("user".into(), ConfigValue::Str(spec[1].clone()));
    values.insert("password".into(), ConfigValue::Str(spec[2].clone()));
    values.insert("database".into(), ConfigValue::Str("neo4j".into()));
    core.add_profile_full(Profile {
        id: ProfileId(0),
        name: Arc::from("neo4j"),
        driver: Arc::from("neo4j"),
        config: ConnectionConfig {
            driver: Arc::from("neo4j"),
            values,
        },
        read_only: false,
        safety,
    })
    .await
}

fn core() -> CoreApi {
    let core = CoreApi::new();
    core.register_driver("neo4j", || Arc::new(SidecarDriver::new(&NEO4J)));
    core
}

async fn rows(core: &CoreApi, id: ProfileId, cypher: &str) -> Vec<Vec<Value>> {
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    let mut cursor = lease.execute(Request::native(cypher)).await.unwrap();
    let mut out = Vec::new();
    while let Some(batch) = cursor.next_batch(FetchHint::default()).await.unwrap() {
        if let Payload::Rows(rows) = batch.payload {
            out.extend(rows);
        }
    }
    out
}

async fn count(core: &CoreApi, id: ProfileId, label: &str) -> i64 {
    match rows(core, id, &format!("MATCH (n:{label}) RETURN count(n)"))
        .await
        .first()
        .and_then(|r| r.first())
    {
        Some(Value::I64(n)) => *n,
        other => panic!("count(n) came back as {other:?}"),
    }
}

fn marker(name: &str) -> String {
    format!("Dg_{name}_{}", std::process::id())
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
async fn the_gate_refuses_writes_and_the_graph_is_unchanged() {
    let Some(spec) = server() else { return };
    let core = core();
    let admin = profile(&core, &spec, SafetyLevel::Silent).await;
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites).await;
    let label = marker("gate");
    rows(&core, admin, &format!("CREATE (:{label} {{v: 1}})")).await;

    refused(
        &core,
        guarded,
        &[
            format!("CREATE (:{label} {{v: 2}})"),
            format!("MATCH (n:{label}) SET n.v = 3"),
            format!("MATCH (n:{label}) DETACH DELETE n"),
            format!("MERGE (:{label} {{v: 4}})"),
            format!("MATCH (n:{label}) CALL {{ WITH n CREATE (:{label} {{v: 5}}) }} RETURN n"),
            format!("UNWIND [1] AS x FOREACH (y IN [x] | CREATE (:{label}))"),
            format!("PROFILE MATCH (n:{label}) RETURN n"),
            format!("CALL db.createLabel('{label}_new')"),
            format!("CALL apoc.create.node(['{label}'], {{}})"),
            format!("CREATE INDEX {label}_idx FOR (n:{label}) ON (n.v)"),
        ],
    )
    .await;
    // The control: a read takes the same gate and runs.
    assert_eq!(count(&core, guarded, &label).await, 1);
    let props = rows(&core, admin, &format!("MATCH (n:{label}) RETURN n.v")).await;
    assert_eq!(props, [[Value::I64(1)]]);
    rows(&core, admin, &format!("MATCH (n:{label}) DELETE n")).await;
}

// The grid UIs read what the store holds, not the cursor.
async fn stored_rows(core: &CoreApi, id: ProfileId, cypher: &str) -> Vec<Vec<Option<String>>> {
    let qid = core.run_query(id, Request::native(cypher)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !core.queries().state(qid).unwrap().phase.is_terminal() {
        assert!(Instant::now() < deadline, "{cypher} never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let window = core.get_rows(qid, 0..1000).await.unwrap();
    let mut out = Vec::new();
    for slice in &window.slices {
        let WindowSlice::Table {
            batch, offset, len, ..
        } = slice
        else {
            panic!("{cypher} was not stored as a table: {slice:?}");
        };
        for r in *offset..*offset + *len {
            out.push(
                batch
                    .columns()
                    .iter()
                    .map(|c| {
                        let text = c.as_any().downcast_ref::<StringArray>().expect("text");
                        text.is_valid(r).then(|| text.value(r).to_string())
                    })
                    .collect(),
            );
        }
    }
    core.close_query(qid).await;
    out
}

#[tokio::test]
async fn graph_results_show_as_rows() {
    let Some(spec) = server() else { return };
    let core = core();
    let id = profile(&core, &spec, SafetyLevel::Silent).await;
    let label = marker("graph");
    rows(
        &core,
        id,
        &format!(
            "CREATE (:{label} {{name: 'a'}})-[:{label}_TO {{w: 1}}]->(:{label} {{name: 'b'}})"
        ),
    )
    .await;

    let mut nodes = stored_rows(&core, id, &format!("MATCH (n:{label}) RETURN n")).await;
    nodes.sort_by(|a, b| a[5].cmp(&b[5]));
    assert_eq!(nodes.len(), 2, "{nodes:?}");
    for (row, name) in nodes.iter().zip(["a", "b"]) {
        assert_eq!(row[0].as_deref(), Some("node"));
        assert!(row[1].is_some());
        assert_eq!(row[2].as_deref(), Some(label.as_str()));
        assert_eq!((&row[3], &row[4]), (&None, &None));
        assert_eq!(row[5], Some(format!(r#"{{"name":"{name}"}}"#)));
    }

    let path = stored_rows(&core, id, &format!("MATCH p = (:{label})-->() RETURN p")).await;
    assert_eq!(path.len(), 3, "{path:?}");
    let edge = &path[2];
    assert_eq!(edge[0].as_deref(), Some("relationship"));
    assert_eq!(edge[2], Some(format!("{label}_TO")));
    assert_eq!(edge[3], nodes[0][1]);
    assert_eq!(edge[4], nodes[1][1]);
    assert_eq!(edge[5].as_deref(), Some(r#"{"w":1}"#));

    rows(&core, id, &format!("MATCH (n:{label}) DETACH DELETE n")).await;
}

#[tokio::test]
async fn a_read_of_another_database_is_gated() {
    let Some(spec) = server() else { return };
    let core = core();
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites).await;
    refused(
        &core,
        guarded,
        &[
            "USE system MATCH (n) RETURN count(n)".into(),
            "USE other MATCH (n) RETURN count(n)".into(),
            "CALL { USE system RETURN 1 AS x } RETURN x".into(),
        ],
    )
    .await;
    // The control: naming the profile's own database is a plain read.
    let own = rows(&core, guarded, "USE neo4j RETURN 1 AS x").await;
    assert_eq!(own, [[Value::I64(1)]]);
}

#[tokio::test]
async fn a_read_only_connection_is_held_by_the_server() {
    let Some(spec) = server() else { return };
    let core = core();
    let admin = profile(&core, &spec, SafetyLevel::Silent).await;
    let read_only = profile(&core, &spec, SafetyLevel::Silent).await;
    let label = marker("ro");

    let lease = core.session(read_only).unwrap().acquire().await.unwrap();
    assert_eq!(
        lease.set_read_only(true).await.unwrap(),
        Enforcement::Server
    );
    for stmt in [format!("CREATE (:{label})"), format!("MERGE (:{label})")] {
        let err = match lease.execute(Request::native(stmt.as_str())).await {
            Ok(_) => panic!("{stmt} ran on a read-only connection"),
            Err(err) => err,
        };
        assert!(matches!(err, DbError::Query { .. }), "{stmt}: {err:?}");
    }
    drop(lease);
    assert_eq!(count(&core, admin, &label).await, 0);
}

#[tokio::test]
async fn cancel_stops_the_query_on_the_server_and_the_connection_recovers() {
    let Some(spec) = server() else { return };
    let core = core();
    let id = profile(&core, &spec, SafetyLevel::Silent).await;
    let tag = marker("cancel");
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    let canceller = lease.canceller();
    let cancel = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        (Instant::now(), canceller.cancel().await)
    });
    let cypher =
        format!("UNWIND range(1, 2000000000) AS x WITH x WHERE x < 0 RETURN count(x) AS {tag}");
    let err = tokio::time::timeout(
        Duration::from_secs(10),
        lease.execute(Request::native(cypher.as_str())),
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
        let running = rows(
            &core,
            id,
            &format!(
                "SHOW TRANSACTIONS YIELD currentQuery WHERE currentQuery CONTAINS 'AS {tag}' \
                 AND NOT currentQuery CONTAINS 'SHOW' RETURN count(*)"
            ),
        )
        .await;
        if running == [[Value::I64(0)]] {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the server still runs the query: {running:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    lease.ping().await.expect("connection usable after cancel");
}
