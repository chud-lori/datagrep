use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::hash::{BuildHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Map, Value as Json};

use datagrep_api::caps::{Capabilities, Caps};
use datagrep_api::config::{
    ConfigError, ConfigSchema, ConfigValue, ConnectionConfig, ResolvedConfig,
};
use datagrep_api::driver::{ConnectCtx, Connection, Driver, DriverMeta};
use datagrep_api::error::DbError;

use crate::breaker::Breaker;
use crate::connection::SidecarConnection;
use crate::install;
use crate::manifest::{EngineManifest, TLS_FILES};
use crate::process::{Process, Spawn};
use crate::tunnel::{Dial, TUNNEL_KEY};
use crate::wire::{config_json, ConnectReply};

pub struct SidecarDriver {
    manifest: &'static EngineManifest,
    command: Option<(PathBuf, Vec<OsString>)>,
    hasher: std::collections::hash_map::RandomState,
    // One process per profile: keyed by a fingerprint of the resolved config, secret included.
    processes: tokio::sync::Mutex<HashMap<u64, Weak<Process>>>,
    crashes: Arc<Breaker>,
    linger: Duration,
}

const LINGER: Duration = Duration::from_secs(30);

impl std::fmt::Debug for SidecarDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarDriver")
            .field("engine", &self.manifest.id)
            .finish()
    }
}

impl SidecarDriver {
    pub fn new(manifest: &'static EngineManifest) -> Self {
        Self {
            manifest,
            command: None,
            hasher: Default::default(),
            processes: Default::default(),
            crashes: Default::default(),
            linger: LINGER,
        }
    }

    // How long a process outlives its last connection; tests shorten it.
    pub fn with_linger(self, linger: Duration) -> Self {
        Self { linger, ..self }
    }

    // Runs `program args..` instead of looking the engine binary up; tests point this at a fake.
    pub fn with_program(
        manifest: &'static EngineManifest,
        program: impl Into<PathBuf>,
        args: Vec<OsString>,
    ) -> Self {
        Self {
            command: Some((program.into(), args)),
            ..Self::new(manifest)
        }
    }

    fn command(&self) -> Result<(PathBuf, Vec<OsString>), DbError> {
        match &self.command {
            Some(cmd) => Ok(cmd.clone()),
            None => Ok((locate_program(self.manifest)?, Vec::new())),
        }
    }

    fn fingerprint(&self, config: &Map<String, Json>, secrets: &Map<String, Json>) -> u64 {
        let mut h = self.hasher.build_hasher();
        self.manifest.id.hash(&mut h);
        Json::Object(config.clone()).to_string().hash(&mut h);
        Json::Object(secrets.clone()).to_string().hash(&mut h);
        h.finish()
    }

    async fn process_for(
        &self,
        fingerprint: u64,
        secrets: Vec<String>,
        tunnel: Option<Dial>,
    ) -> Result<Arc<Process>, DbError> {
        let mut processes = self.processes.lock().await;
        processes.retain(|_, weak| weak.strong_count() > 0);
        if let Some(process) = processes.get(&fingerprint).and_then(Weak::upgrade) {
            if process.is_alive() {
                return Ok(process);
            }
        }
        if self.crashes.is_open(fingerprint, Instant::now()) {
            return Err(DbError::Connect(format!(
                "the {} engine keeps crashing; see the log",
                self.manifest.display_name
            )));
        }
        let (program, args) = self.command()?;
        let process = Process::spawn(Spawn {
            engine: self.manifest.id,
            program,
            args,
            extra_env: self.manifest.env,
            secrets,
            linger: self.linger,
            crashes: Some((self.crashes.clone(), fingerprint)),
            tunnel,
        })
        .await?;
        self.check_handshake(&process)?;
        processes.insert(fingerprint, Arc::downgrade(&process));
        Ok(process)
    }

    // The sidecar may narrow what the manifest grants, never widen it or pick its own language.
    fn check_handshake(&self, process: &Process) -> Result<(), DbError> {
        let hello = process.hello();
        let fail = |why: String| {
            process.kill();
            Err(DbError::Protocol(why))
        };
        if hello.engine != self.manifest.id {
            return fail(format!(
                "sidecar says it serves `{}`, expected `{}`",
                hello.engine, self.manifest.id
            ));
        }
        let declared = serde_json::to_value(self.manifest.language).unwrap_or(Json::Null);
        if hello.language != declared {
            return fail(format!(
                "sidecar declares language {}, the app pins {declared}",
                hello.language
            ));
        }
        match Caps::from_bits(hello.caps) {
            Some(caps) if self.manifest.flags.contains(caps) => Ok(()),
            _ => fail(format!(
                "sidecar claims capabilities {:#x} beyond the manifest's {:#x}",
                hello.caps,
                self.manifest.flags.bits()
            )),
        }
    }
}

// DATAGREP_SIDECAR_DIR, then the bundle layout for this OS, then next to the executable, then the download cache.
fn locate_program(manifest: &EngineManifest) -> Result<PathBuf, DbError> {
    let candidates = candidates(
        manifest,
        std::env::var_os("DATAGREP_SIDECAR_DIR").map(PathBuf::from),
        std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .ok()
            .and_then(|exe| exe.parent().map(PathBuf::from)),
    );
    if let Some(found) = candidates.iter().find(|p| p.is_file()) {
        return Ok(found.clone());
    }
    if let Some(found) = install::cached(manifest).map_err(DbError::Connect)? {
        return Ok(found);
    }
    let looked: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
    Err(DbError::Connect(format!(
        "the {} engine is not installed (looked for {})",
        manifest.display_name,
        looked.join(", ")
    )))
}

pub fn is_installed(manifest: &EngineManifest) -> bool {
    locate_program(manifest).is_ok()
}

fn candidates(
    manifest: &EngineManifest,
    override_dir: Option<PathBuf>,
    exe_dir: Option<PathBuf>,
) -> Vec<PathBuf> {
    let name = manifest.program;
    let mut out: Vec<PathBuf> = override_dir.into_iter().map(|d| d.join(name)).collect();
    if let Some(dir) = exe_dir {
        if cfg!(target_os = "macos") {
            out.push(dir.join("../Helpers").join(name));
        } else {
            out.push(dir.join("../lib/datagrep/sidecars").join(name));
            // Where a Flatpak engine extension mounts.
            out.push(
                dir.join("../lib/datagrep/engines")
                    .join(manifest.id)
                    .join(name),
            );
        }
        out.push(dir.join(name));
    }
    out
}

#[async_trait]
impl Driver for SidecarDriver {
    fn meta(&self) -> DriverMeta {
        DriverMeta {
            id: Arc::from(self.manifest.id),
            display_name: Arc::from(self.manifest.display_name),
            version: Arc::from(env!("CARGO_PKG_VERSION")),
        }
    }

    fn capabilities(&self) -> Capabilities {
        self.manifest.capabilities()
    }

    fn config_schema(&self) -> ConfigSchema {
        self.manifest.config_schema()
    }

    fn parse_url(&self, url: &str) -> Result<ConnectionConfig, ConfigError> {
        parse_url(self.manifest, url)
    }

    async fn connect(
        &self,
        cfg: &ResolvedConfig,
        ctx: ConnectCtx,
    ) -> Result<Box<dyn Connection>, DbError> {
        let schema = self.manifest.config_schema();
        let mut config = config_json(&cfg.config.values);
        // Secrets leave the config and travel only inside the connect frame.
        let mut secrets = Map::new();
        for field in schema.fields.iter().filter(|f| f.secret) {
            if let Some(v) = config.remove(&*field.key) {
                secrets.insert(field.key.to_string(), v);
            }
        }
        for (k, v) in &cfg.secrets {
            secrets.insert(k.clone(), Json::from(v.expose()));
        }
        let secret_values: Vec<String> = secrets
            .values()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();

        let fingerprint = self.fingerprint(&config, &secrets);
        // A profile that asks for a tunnel gets it or no connection: never a direct dial.
        let tunnel = match config.remove(TUNNEL_KEY) {
            None => None,
            Some(token) => Some(token.as_str().and_then(crate::tunnel::lookup).ok_or_else(
                || {
                    DbError::Connect(
                        "the SSH tunnel for this connection is not open; reconnect the profile"
                            .into(),
                    )
                },
            )?),
        };
        let tunnelled = tunnel.is_some();

        let process = self.process_for(fingerprint, secret_values, tunnel).await?;
        let conn = process.next_conn();
        let params = json!({
            "conn": conn,
            "config": config,
            "secrets": secrets,
            "tunnel": tunnelled,
            "connect_timeout_ms": ctx.connect_timeout.map(|d| d.as_millis() as u64),
            "application_name": ctx.application_name.as_deref(),
        });
        let (reply, _) = process.call(Some(conn), "connect", params).await?;
        let reply: ConnectReply = serde_json::from_value(reply)
            .map_err(|e| DbError::Protocol(format!("bad connect reply: {e}")))?;
        let mut caps = self.manifest.capabilities();
        caps.flags &= Caps::from_bits_truncate(process.hello().caps);
        Ok(Box::new(SidecarConnection::new(
            process,
            conn,
            reply.server.into(),
            caps,
            self.manifest,
        )))
    }
}

// scheme://user:password@host:port/<path_key>[/<second path key>][?secure=true&<option>=<value>][&tls_ca=<path>...]
pub fn parse_url(manifest: &EngineManifest, url: &str) -> Result<ConnectionConfig, ConfigError> {
    let invalid = |reason: &str| ConfigError::InvalidUrl {
        reason: reason.to_string(),
    };
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| invalid("expected scheme://"))?;
    if scheme.ends_with("+ssc") {
        return Err(invalid(&format!(
            "`{scheme}` skips certificate verification, which datagrep never does; use `+s`"
        )));
    }
    if !manifest.url_schemes.contains(&scheme) {
        return Err(invalid(&format!(
            "`{scheme}` is not a {} URL",
            manifest.display_name
        )));
    }
    let rest = rest.split('#').next().unwrap_or("");
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let tls = url_tls(query)? || scheme.ends_with("+s");
    if tls && manifest.tls_port.is_none() {
        return Err(invalid(&format!(
            "the URL asks for TLS, which the {} engine does not offer yet",
            manifest.display_name
        )));
    }
    let mut values = BTreeMap::new();
    let host_port = match authority.rsplit_once('@') {
        Some((userinfo, host_port)) => {
            let (user, password) = match userinfo.split_once(':') {
                Some((u, p)) => (u, Some(p)),
                None => (userinfo, None),
            };
            if !user.is_empty() {
                values.insert("user".into(), ConfigValue::Str(percent_decode(user)?));
            }
            if let Some(p) = password {
                values.insert("password".into(), ConfigValue::Str(percent_decode(p)?));
            }
            host_port
        }
        None => authority,
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => {
            let port: u16 = p.parse().map_err(|_| invalid("port is not a number"))?;
            (h, port)
        }
        None => match manifest.tls_port {
            Some(port) if tls => (host_port, port),
            _ => (host_port, manifest.default_port),
        },
    };
    if host.is_empty() {
        return Err(invalid(&format!(
            "missing {}",
            manifest.host_label.to_lowercase()
        )));
    }
    values.insert(manifest.host_key.into(), ConfigValue::Str(host.to_string()));
    values.insert("port".into(), ConfigValue::Num(f64::from(port)));
    let keys = manifest.path_keys();
    let segments = path.splitn(keys.clone().count(), '/');
    for (key, segment) in keys.zip(segments).filter(|(_, s)| !s.is_empty()) {
        values.insert(key.to_string(), ConfigValue::Str(percent_decode(segment)?));
    }
    if manifest.tls_port.is_some() {
        values.insert("tls".into(), ConfigValue::Bool(tls));
    }
    let tls_files: &[(&str, &str)] = if manifest.tls_files { &TLS_FILES } else { &[] };
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let known = manifest
            .options
            .iter()
            .chain(tls_files)
            .any(|(k, _)| *k == key);
        if known && !value.is_empty() {
            values.insert(key.to_string(), ConfigValue::Str(percent_decode(value)?));
        }
    }
    Ok(ConnectionConfig {
        driver: Arc::from(manifest.id),
        values,
    })
}

// `secure` and `tls` both ask for TLS; a value that is neither true nor false is an error, not plaintext.
fn url_tls(query: &str) -> Result<bool, ConfigError> {
    let mut tls = false;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, "true"));
        if !matches!(key, "secure" | "tls") {
            continue;
        }
        tls = match value {
            "true" | "1" => true,
            "false" | "0" => false,
            other => {
                return Err(ConfigError::InvalidUrl {
                    reason: format!("`{key}={other}` is neither true nor false"),
                })
            }
        };
    }
    Ok(tls)
}

fn percent_decode(s: &str) -> Result<String, ConfigError> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or_else(|| ConfigError::InvalidUrl {
                    reason: "bad percent escape".into(),
                })?;
            out.push(hex);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ConfigError::InvalidUrl {
        reason: "percent escape is not UTF-8".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{BIGQUERY, CASSANDRA, CLICKHOUSE, ETCD, NEO4J, ORACLE, SNOWFLAKE, TRINO};

    #[test]
    fn oracle_urls_fill_the_schema_fields() {
        let url = format!("oracle://scott:{}@db.local:1522/FREEPDB1", "t%40ger");
        let cfg = parse_url(&ORACLE, &url).unwrap();
        let s = |k: &str| match cfg.values.get(k) {
            Some(ConfigValue::Str(s)) => s.clone(),
            other => panic!("{k}: {other:?}"),
        };
        assert_eq!(s("user"), "scott");
        assert_eq!(s("password"), "t@ger");
        assert_eq!(s("host"), "db.local");
        assert_eq!(s("service"), "FREEPDB1");
        assert_eq!(cfg.values.get("port"), Some(&ConfigValue::Num(1522.0)));

        let bare = parse_url(&ORACLE, "oracle://db.local").unwrap();
        assert_eq!(bare.values.get("port"), Some(&ConfigValue::Num(1521.0)));
        assert!(!bare.values.contains_key("password"));

        assert!(parse_url(&ORACLE, "postgres://h/db").is_err());
        assert!(parse_url(&ORACLE, "oracle://h:notaport/x").is_err());
        assert!(parse_url(&ORACLE, "oracle://u:%zz@h/x").is_err());
    }

    #[test]
    fn a_url_that_asks_for_tls_gets_it_or_an_error_never_plaintext() {
        let tls = |url: &str| parse_url(&CLICKHOUSE, url).map(|c| c.values.get("tls").cloned());
        let port = |url: &str| parse_url(&CLICKHOUSE, url).unwrap().values["port"].clone();
        assert_eq!(
            tls("clickhouse://h/db").unwrap(),
            Some(ConfigValue::Bool(false))
        );
        for on in [
            "clickhouse://h/db?secure=true",
            "clickhouse://h?secure=1",
            "clickhouse://h:9440/db?tls=true#x",
            "clickhouse://u:p@h/db?compress=lz4&secure",
        ] {
            assert_eq!(tls(on).unwrap(), Some(ConfigValue::Bool(true)), "{on}");
        }
        assert_eq!(
            port("clickhouse://h/db?secure=true"),
            ConfigValue::Num(9440.0)
        );
        assert_eq!(
            port("clickhouse://h:9000/db?secure=true"),
            ConfigValue::Num(9000.0)
        );
        assert_eq!(port("clickhouse://h/db"), ConfigValue::Num(9000.0));
        assert!(tls("clickhouse://h/db?secure=yes").is_err());
        assert!(parse_url(&ORACLE, "oracle://h/svc?secure=true").is_err());
        assert!(!parse_url(&ORACLE, "oracle://h/svc")
            .unwrap()
            .values
            .contains_key("tls"));
    }

    #[test]
    fn trino_urls_fill_the_catalog_and_the_schema() {
        let s = |cfg: &ConnectionConfig, k: &str| match cfg.values.get(k) {
            Some(ConfigValue::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let both = parse_url(&TRINO, "trino://alice@coord:8080/tpch/tiny").unwrap();
        assert_eq!(s(&both, "catalog").as_deref(), Some("tpch"));
        assert_eq!(s(&both, "schema").as_deref(), Some("tiny"));
        let catalog = parse_url(&TRINO, "trino://alice@coord/hive").unwrap();
        assert_eq!(s(&catalog, "catalog").as_deref(), Some("hive"));
        assert_eq!(s(&catalog, "schema"), None);
        assert_eq!(catalog.values["port"], ConfigValue::Num(8080.0));
        let tls = parse_url(&TRINO, "trino://alice@coord/hive/web?secure=true").unwrap();
        assert_eq!(tls.values["port"], ConfigValue::Num(8443.0));
        assert_eq!(tls.values["tls"], ConfigValue::Bool(true));
        let fields: Vec<(String, bool)> = TRINO
            .config_schema()
            .fields
            .iter()
            .map(|f| (f.key.to_string(), f.required))
            .collect();
        assert!(fields.contains(&("catalog".into(), true)), "{fields:?}");
        assert!(fields.contains(&("schema".into(), false)), "{fields:?}");
        assert_eq!(
            TRINO.browse_statement(&["tpch".into(), "ti\"ny".into(), "nation".into()], 500),
            "-- @limit 500\nSELECT * FROM \"tpch\".\"ti\"\"ny\".\"nation\";"
        );
    }

    #[test]
    fn a_cassandra_url_names_the_keyspace_and_keeps_tls_on_the_native_port() {
        let auth = ["app", "pw"].join(":");
        let cfg = parse_url(&CASSANDRA, &format!("cassandra://{auth}@h/shop?tls=true")).unwrap();
        assert_eq!(cfg.values["database"], ConfigValue::Str("shop".into()));
        assert_eq!(cfg.values["port"], ConfigValue::Num(9042.0));
        assert_eq!(cfg.values["tls"], ConfigValue::Bool(true));
        assert!(parse_url(&CASSANDRA, "cassandra://h/shop?tls=maybe").is_err());
    }

    #[test]
    fn a_neo4j_plus_s_url_turns_tls_on_and_plus_ssc_is_refused() {
        let auth = ["neo4j", "pw"].join(":");
        let tls = parse_url(&NEO4J, &format!("neo4j+s://{auth}@db.example.com/movies")).unwrap();
        assert_eq!(tls.values["tls"], ConfigValue::Bool(true));
        assert_eq!(tls.values["database"], ConfigValue::Str("movies".into()));
        assert_eq!(tls.values["port"], ConfigValue::Num(7687.0));
        let bolt = parse_url(&NEO4J, "bolt+s://h").unwrap();
        assert_eq!(bolt.values["tls"], ConfigValue::Bool(true));
        let plain = parse_url(&NEO4J, "bolt://h:7688").unwrap();
        assert_eq!(plain.values["tls"], ConfigValue::Bool(false));
        for url in ["neo4j+ssc://h", "bolt+ssc://h/db"] {
            let err = parse_url(&NEO4J, url).unwrap_err().to_string();
            assert!(err.contains("verification"), "{url}: {err}");
        }
        assert_eq!(
            NEO4J.browse_statement(&["Per`son".into()], 500),
            "MATCH (n:`Per``son`) RETURN elementId(n) AS id, labels(n) AS labels, \
             properties(n) AS properties LIMIT 500"
        );
    }

    #[test]
    fn an_etcd_url_names_the_prefix_and_the_tls_files() {
        let cfg = parse_url(
            &ETCD,
            "etcd://h/app%2F?tls=true&tls_ca=%2Fetc%2Fca.pem&tls_cert=c.pem&tls_key=k.pem&other=x",
        )
        .unwrap();
        assert_eq!(cfg.values["database"], ConfigValue::Str("app/".into()));
        assert_eq!(cfg.values["tls"], ConfigValue::Bool(true));
        assert_eq!(cfg.values["port"], ConfigValue::Num(2379.0));
        assert_eq!(cfg.values["tls_ca"], ConfigValue::Str("/etc/ca.pem".into()));
        assert_eq!(cfg.values["tls_cert"], ConfigValue::Str("c.pem".into()));
        assert_eq!(cfg.values["tls_key"], ConfigValue::Str("k.pem".into()));
        assert!(!cfg.values.contains_key("other"));
        let keys: Vec<String> = ETCD
            .config_schema()
            .fields
            .iter()
            .map(|f| f.key.to_string())
            .collect();
        for key in ["tls", "tls_ca", "tls_cert", "tls_key"] {
            assert!(keys.contains(&key.to_string()), "{keys:?}");
        }
        assert!(!TRINO
            .config_schema()
            .fields
            .iter()
            .any(|f| &*f.key == "tls_ca"));
        assert!(!parse_url(&TRINO, "trino://u@h/c?tls_ca=x")
            .unwrap()
            .values
            .contains_key("tls_ca"));
        assert_eq!(
            ETCD.browse_statement(&["app/a \"b\" \\c".into()], 500),
            r#"get "app/a \"b\" \\c""#
        );
    }

    #[test]
    fn cloud_urls_fill_the_account_or_project_and_their_options() {
        let s = |cfg: &ConnectionConfig, k: &str| match cfg.values.get(k) {
            Some(ConfigValue::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let url = "snowflake://alice@myorg-acct/analytics/public?warehouse=WH&role=R%201&authenticator=snowflake_jwt";
        let sf = parse_url(&SNOWFLAKE, url).unwrap();
        assert_eq!(s(&sf, "account").as_deref(), Some("myorg-acct"));
        assert_eq!(s(&sf, "host"), None);
        assert_eq!(s(&sf, "database").as_deref(), Some("analytics"));
        assert_eq!(s(&sf, "schema").as_deref(), Some("public"));
        assert_eq!(s(&sf, "warehouse").as_deref(), Some("WH"));
        assert_eq!(s(&sf, "role").as_deref(), Some("R 1"));
        assert_eq!(s(&sf, "authenticator").as_deref(), Some("snowflake_jwt"));
        assert!(!sf.values.contains_key("tls"));
        let bq = parse_url(
            &BIGQUERY,
            "bigquery://my-project/sales?maximum_bytes_billed=1000&x=y",
        )
        .unwrap();
        assert_eq!(s(&bq, "project").as_deref(), Some("my-project"));
        assert_eq!(s(&bq, "dataset").as_deref(), Some("sales"));
        assert_eq!(s(&bq, "maximum_bytes_billed").as_deref(), Some("1000"));
        assert_eq!(s(&bq, "x"), None);
        assert!(parse_url(&BIGQUERY, "bigquery:///sales").is_err());
        let keys: Vec<String> = SNOWFLAKE
            .config_schema()
            .fields
            .iter()
            .map(|f| f.key.to_string())
            .collect();
        for key in [
            "account",
            "warehouse",
            "role",
            "authenticator",
            "database",
            "schema",
        ] {
            assert!(keys.contains(&key.to_string()), "{key} in {keys:?}");
        }
        assert!(!keys.contains(&"host".to_string()) && !keys.contains(&"tls".to_string()));
        assert_eq!(
            BIGQUERY.browse_statement(&["sales".into(), "or`d\\ers".into()], 10),
            "-- @limit 10\nSELECT * FROM `sales`.`or\\`d\\\\ers`;"
        );
    }

    #[test]
    fn a_process_lingers_thirty_seconds_by_default() {
        assert_eq!(
            SidecarDriver::new(&CLICKHOUSE).linger,
            Duration::from_secs(30)
        );
    }

    #[test]
    fn etcd_without_authentication_needs_no_user() {
        let user_required = |m: &EngineManifest| {
            m.config_schema()
                .fields
                .iter()
                .any(|f| &*f.key == "user" && f.required)
        };
        assert!(!user_required(&ETCD));
        assert!(user_required(&CLICKHOUSE));
    }

    #[test]
    fn only_an_engine_with_tls_offers_the_field() {
        let has_tls =
            |m: &EngineManifest| m.config_schema().fields.iter().any(|f| &*f.key == "tls");
        assert!(has_tls(&CLICKHOUSE));
        assert!(!has_tls(&ORACLE));
    }

    #[test]
    fn the_override_wins_then_the_bundle_then_the_executable_dir() {
        let found = candidates(
            &ORACLE,
            Some(PathBuf::from("/dev/sidecars")),
            Some(PathBuf::from("/opt/datagrep/bin")),
        );
        let bundled: &[&str] = if cfg!(target_os = "macos") {
            &["/opt/datagrep/bin/../Helpers/datagrep-sidecar-oracle"]
        } else {
            &[
                "/opt/datagrep/bin/../lib/datagrep/sidecars/datagrep-sidecar-oracle",
                "/opt/datagrep/bin/../lib/datagrep/engines/oracle/datagrep-sidecar-oracle",
            ]
        };
        let mut expected = vec![PathBuf::from("/dev/sidecars/datagrep-sidecar-oracle")];
        expected.extend(bundled.iter().map(PathBuf::from));
        expected.push(PathBuf::from("/opt/datagrep/bin/datagrep-sidecar-oracle"));
        assert_eq!(found, expected);
    }

    #[test]
    fn every_schema_key_the_url_fills_is_declared() {
        for manifest in crate::manifest::ENGINES {
            let keys: Vec<String> = manifest
                .config_schema()
                .fields
                .iter()
                .map(|f| f.key.to_string())
                .collect();
            let url = format!("{}://u:p@h:1/s", manifest.url_schemes[0]);
            let cfg = parse_url(manifest, &url).unwrap();
            for k in cfg.values.keys() {
                assert!(
                    keys.contains(k),
                    "{}: {k} is not in the schema",
                    manifest.id
                );
            }
        }
    }
}
