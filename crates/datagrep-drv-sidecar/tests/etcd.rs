// Runs against a live etcd: DATAGREP_ETCD="host:port" and DATAGREP_SIDECAR_DIR holding a build
// of the engine. Skipped when either is missing.
use std::collections::BTreeMap;
use std::sync::Arc;

use datagrep_api::config::{ConfigValue, ConnectionConfig};
use datagrep_api::driver::FetchHint;
use datagrep_api::request::Request;
use datagrep_api::safety::{Requirement, SafetyLevel};
use datagrep_api::value::Value;
use datagrep_api::{DbError, Enforcement, Payload};
use datagrep_core::{CoreApi, Profile, ProfileId};
use datagrep_drv_sidecar::{SidecarDriver, ETCD};

fn server() -> Option<String> {
    let built = std::env::var_os("DATAGREP_SIDECAR_DIR")
        .is_some_and(|d| std::path::Path::new(&d).join(ETCD.program).is_file());
    match std::env::var("DATAGREP_ETCD") {
        Ok(spec) if built && !spec.trim().is_empty() => Some(spec.trim().to_string()),
        _ => {
            eprintln!("skipped: needs DATAGREP_ETCD and a sidecar build in DATAGREP_SIDECAR_DIR");
            None
        }
    }
}

async fn profile(core: &CoreApi, spec: &str, safety: SafetyLevel, prefix: &str) -> ProfileId {
    let (host, port) = spec.rsplit_once(':').expect("host:port");
    let mut values = BTreeMap::new();
    values.insert("host".into(), ConfigValue::Str(host.into()));
    values.insert("port".into(), ConfigValue::Num(port.parse().unwrap()));
    values.insert("database".into(), ConfigValue::Str(prefix.into()));
    core.add_profile_full(Profile {
        id: ProfileId(0),
        name: Arc::from("etcd"),
        driver: Arc::from("etcd"),
        config: ConnectionConfig {
            driver: Arc::from("etcd"),
            values,
        },
        read_only: false,
        safety,
    })
    .await
}

fn core() -> CoreApi {
    let core = CoreApi::new();
    core.register_driver("etcd", || Arc::new(SidecarDriver::new(&ETCD)));
    core
}

async fn pairs(core: &CoreApi, id: ProfileId, cmd: &str) -> Vec<(Value, Value)> {
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    let mut cursor = lease.execute(Request::native(cmd)).await.unwrap();
    let mut out = Vec::new();
    while let Some(batch) = cursor.next_batch(FetchHint::default()).await.unwrap() {
        if let Payload::Pairs(pairs) = batch.payload {
            out.extend(pairs);
        }
    }
    out
}

fn prefix(name: &str) -> String {
    format!("dg/{name}/{}/", std::process::id())
}

fn pair(key: &str, value: &str) -> (Value, Value) {
    (Value::Str(Arc::from(key)), Value::Str(Arc::from(value)))
}

async fn refused(core: &CoreApi, id: ProfileId, cmds: &[String]) {
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    for cmd in cmds {
        match lease.execute(Request::native(cmd.as_str())).await {
            Err(DbError::Safety { requirement, .. }) => {
                assert_eq!(requirement, Requirement::Authenticate, "{cmd}")
            }
            other => panic!("{cmd} was not gated: {:?}", other.err()),
        }
    }
}

#[tokio::test]
async fn the_gate_refuses_writes_and_the_keys_are_unchanged() {
    let Some(spec) = server() else { return };
    let core = core();
    let p = prefix("gate");
    let admin = profile(&core, &spec, SafetyLevel::Silent, "").await;
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites, &p).await;
    pairs(&core, admin, &format!("put {p}a 1")).await;

    refused(
        &core,
        guarded,
        &[
            format!("put {p}a 2"),
            format!("put {p}b 2"),
            format!("del {p}a"),
            format!("del {p} --prefix"),
            "txn".into(),
            "lease grant 60".into(),
            "compaction 1".into(),
            format!("watch {p}a"),
        ],
    )
    .await;
    // The control: a read inside the prefix takes the same gate and runs.
    let read = pairs(&core, guarded, &format!("get {p} --prefix")).await;
    assert_eq!(read, [pair(&format!("{p}a"), "1")]);
    pairs(&core, admin, &format!("del {p} --prefix")).await;
}

#[tokio::test]
async fn a_read_outside_the_key_prefix_is_gated() {
    let Some(spec) = server() else { return };
    let core = core();
    let p = prefix("scope");
    let guarded = profile(&core, &spec, SafetyLevel::AuthWrites, &p).await;
    refused(
        &core,
        guarded,
        &[
            "get other".into(),
            "get dg/ --prefix".into(),
            format!("get {p}a --from-key"),
            format!("get {p}a zzz"),
            "get \"\" --prefix".into(),
        ],
    )
    .await;
    assert!(pairs(&core, guarded, &format!("get {p}a {p}b"))
        .await
        .is_empty());
}

#[tokio::test]
async fn a_read_only_connection_refuses_put_and_del() {
    let Some(spec) = server() else { return };
    let core = core();
    let p = prefix("ro");
    let admin = profile(&core, &spec, SafetyLevel::Silent, "").await;
    let read_only = profile(&core, &spec, SafetyLevel::Silent, "").await;
    pairs(&core, admin, &format!("put {p}a 1")).await;

    let lease = core.session(read_only).unwrap().acquire().await.unwrap();
    assert_eq!(
        lease.set_read_only(true).await.unwrap(),
        Enforcement::Client
    );
    for cmd in [format!("put {p}a 2"), format!("del {p}a")] {
        let err = match lease.execute(Request::native(cmd.as_str())).await {
            Ok(_) => panic!("{cmd} ran on a read-only connection"),
            Err(err) => err,
        };
        assert!(matches!(err, DbError::Query { .. }), "{cmd}: {err:?}");
    }
    drop(lease);
    let left = pairs(&core, admin, &format!("get {p} --prefix")).await;
    assert_eq!(left, [pair(&format!("{p}a"), "1")]);
    pairs(&core, admin, &format!("del {p} --prefix")).await;
}
