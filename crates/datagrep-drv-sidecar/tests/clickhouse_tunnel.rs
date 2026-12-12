// Runs ClickHouse through a live SSH server: DATAGREP_SSH="host:port user password",
// DATAGREP_CLICKHOUSE_BEHIND_SSH="host:port user password" as the SSH server reaches it,
// DATAGREP_CLICKHOUSE as this machine reaches it, and DATAGREP_SIDECAR_DIR. Skipped when any is missing.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use datagrep_api::config::{ConfigValue, ConnectionConfig};
use datagrep_api::driver::FetchHint;
use datagrep_api::request::Request;
use datagrep_api::safety::SafetyLevel;
use datagrep_api::value::Value;
use datagrep_api::{DbError, Payload, SecretString};
use datagrep_core::{CoreApi, Profile, ProfileId};
use datagrep_drv_sidecar::{Duplex, SidecarDriver, TunnelRoute, CLICKHOUSE};
use datagrep_tunnel::{Auth, Connector, SshTunnel, TofuStore, TunnelDialer};

struct Env {
    ssh: Vec<String>,
    behind: Vec<String>,
    direct: Vec<String>,
}

fn words(name: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn env() -> Option<Env> {
    let built = std::env::var_os("DATAGREP_SIDECAR_DIR")
        .is_some_and(|d| std::path::Path::new(&d).join(CLICKHOUSE.program).is_file());
    let env = Env {
        ssh: words("DATAGREP_SSH"),
        behind: words("DATAGREP_CLICKHOUSE_BEHIND_SSH"),
        direct: words("DATAGREP_CLICKHOUSE"),
    };
    if built && env.ssh.len() == 3 && env.behind.len() == 3 && env.direct.len() == 3 {
        Some(env)
    } else {
        eprintln!("skipped: needs DATAGREP_SSH, DATAGREP_CLICKHOUSE_BEHIND_SSH, DATAGREP_CLICKHOUSE and DATAGREP_SIDECAR_DIR");
        None
    }
}

fn host_port(spec: &str) -> (String, u16) {
    let (host, port) = spec.rsplit_once(':').expect("host:port");
    (host.to_string(), port.parse().expect("port"))
}

// Trusts the test server's key on first use, as the app does after the user accepts it.
async fn connector(ssh: &[String]) -> Connector<TofuStore> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    // One file per test, so tests running side by side do not race to pin the key.
    let known_hosts = std::env::temp_dir().join(format!(
        "datagrep-sidecar-tunnel-known-hosts-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let (store, mut decisions) = TofuStore::open(&known_hosts).await.expect("known_hosts");
    tokio::spawn(async move {
        while let Some(decision) = decisions.recv().await {
            decision.accept();
        }
    });
    let store = Arc::new(store);
    let (host, port) = host_port(&ssh[0]);
    let (user, password) = (ssh[1].clone(), ssh[2].clone());
    Arc::new(move || {
        let (host, user, password, store) =
            (host.clone(), user.clone(), password.clone(), store.clone());
        Box::pin(async move {
            SshTunnel::connect(
                host,
                port,
                user,
                Auth::Password(SecretString::new(password)),
                store,
            )
            .await
        })
    })
}

async fn route(ssh: &[String], target: &str) -> TunnelRoute {
    let (host, port) = host_port(target);
    let dialer = Arc::new(
        TunnelDialer::start(connector(ssh).await, host, port)
            .await
            .expect("SSH session"),
    );
    TunnelRoute::open(Arc::new(move || {
        let dialer = dialer.clone();
        Box::pin(async move {
            let channel = dialer.open().await.map_err(std::io::Error::other)?;
            Ok(Box::new(channel) as Box<dyn Duplex>)
        })
    }))
}

async fn profile(core: &CoreApi, server: &[String], route: &TunnelRoute) -> ProfileId {
    let (host, port) = host_port(&server[0]);
    let mut values = BTreeMap::new();
    values.insert("host".into(), ConfigValue::Str(host));
    values.insert("port".into(), ConfigValue::Num(f64::from(port)));
    values.insert("user".into(), ConfigValue::Str(server[1].clone()));
    values.insert("password".into(), ConfigValue::Str(server[2].clone()));
    let mut config = ConnectionConfig {
        driver: Arc::from("clickhouse"),
        values,
    };
    route.apply(&mut config);
    core.add_profile_full(Profile {
        id: ProfileId(0),
        name: Arc::from("clickhouse-over-ssh"),
        driver: Arc::from("clickhouse"),
        config,
        read_only: false,
        safety: SafetyLevel::Silent,
    })
    .await
}

fn core() -> CoreApi {
    let core = CoreApi::new();
    core.register_driver("clickhouse", || Arc::new(SidecarDriver::new(&CLICKHOUSE)));
    core
}

#[tokio::test(flavor = "multi_thread")]
async fn clickhouse_answers_through_the_ssh_tunnel() {
    let Some(env) = env() else { return };
    let route = route(&env.ssh, &env.behind[0]).await;
    let core = core();
    let id = profile(&core, &env.behind, &route).await;
    let lease = core.session(id).unwrap().acquire().await.unwrap();
    let mut cursor = lease
        .execute(Request::native("SELECT count() FROM numbers(100000)"))
        .await
        .unwrap();
    let mut rows = Vec::new();
    while let Some(batch) = cursor.next_batch(FetchHint::default()).await.unwrap() {
        if let Payload::Rows(r) = batch.payload {
            rows.extend(r);
        }
    }
    assert_eq!(rows, vec![vec![Value::U64(100000)]]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tunnel_that_cannot_reach_the_server_never_falls_back_to_a_direct_dial() {
    let Some(env) = env() else { return };
    let (host, _) = host_port(&env.behind[0]);
    // The SSH session is up, but nothing listens on this port behind it.
    let route = route(&env.ssh, &format!("{host}:1")).await;
    let core = core();
    // The config names a server this machine reaches directly; only the tunnel may be used.
    let id = profile(&core, &env.direct, &route).await;
    match core.session(id).unwrap().acquire().await {
        Err(DbError::Connect(why)) => assert!(why.contains("tunnel"), "{why}"),
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("connected directly although the tunnel failed"),
    }
}
