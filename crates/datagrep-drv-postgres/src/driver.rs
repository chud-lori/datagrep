use std::str::FromStr as _;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use tokio_postgres::config::{Host, SslMode};

use datagrep_api::{
    caps::{Capabilities, Caps, LanguageId, ParamStyle, SqlDialect},
    config::{
        ConfigError, ConfigField, ConfigSchema, ConfigValue, ConnectionConfig, FieldKind,
        ResolvedConfig,
    },
    driver::{ConnectCtx, Connection, Driver, DriverMeta, ServerInfo},
    error::DbError,
};

use crate::connection::PgConnection;
use crate::error::TlsMode;
use crate::pool::PgPool;
use crate::tls::MakeRustls;

pub const PG_CAPS: Caps = Caps::TRANSACTIONS
    .union(Caps::DDL)
    .union(Caps::EXPLAIN)
    .union(Caps::EDITABLE_RESULTS)
    .union(Caps::SERVER_CANCEL)
    .union(Caps::EXACT_COUNT_CHEAP)
    .union(Caps::RANDOM_ACCESS_PAGE)
    .union(Caps::SCHEMA_DECLARED)
    .union(Caps::KEY_ENUMERATION)
    .union(Caps::READ_ONLY_SESSION)
    .union(Caps::ATOMIC_BATCH);

pub fn pg_capabilities() -> Capabilities {
    Capabilities {
        flags: PG_CAPS,
        max_statement_bytes: None,
        default_fetch_rows: 500,
        param_style: ParamStyle::DollarNumbered,
        language: LanguageId::Sql(SqlDialect::Postgres),
        identifier_quote: '"',
        catalog_levels: 4, // database -> schema -> table|view|matview -> column
    }
}

#[derive(Debug, Default)]
pub struct PostgresDriver;

impl PostgresDriver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Driver for PostgresDriver {
    fn meta(&self) -> DriverMeta {
        DriverMeta {
            id: Arc::from("postgres"),
            display_name: Arc::from("PostgreSQL"),
            version: Arc::from(env!("CARGO_PKG_VERSION")),
        }
    }

    fn capabilities(&self) -> Capabilities {
        pg_capabilities()
    }

    fn config_schema(&self) -> ConfigSchema {
        ConfigSchema {
            fields: vec![
                ConfigField {
                    key: Arc::from("host"),
                    label: Arc::from("Host"),
                    kind: FieldKind::Text,
                    required: true,
                    default: Some(ConfigValue::Str("localhost".into())),
                    secret: false,
                },
                ConfigField {
                    key: Arc::from("port"),
                    label: Arc::from("Port"),
                    kind: FieldKind::Number,
                    required: true,
                    default: Some(ConfigValue::Num(5432.0)),
                    secret: false,
                },
                ConfigField {
                    key: Arc::from("user"),
                    label: Arc::from("User"),
                    kind: FieldKind::Text,
                    required: true,
                    default: None,
                    secret: false,
                },
                ConfigField {
                    key: Arc::from("password"),
                    label: Arc::from("Password"),
                    kind: FieldKind::Password,
                    required: false,
                    default: None,
                    secret: true,
                },
                ConfigField {
                    key: Arc::from("database"),
                    label: Arc::from("Database"),
                    kind: FieldKind::Text,
                    required: true,
                    default: None,
                    secret: false,
                },
                ConfigField {
                    key: Arc::from("tls"),
                    label: Arc::from("TLS mode"),
                    kind: FieldKind::Select {
                        options: vec![
                            Arc::from("disable"),
                            Arc::from("require"),
                            Arc::from("verify-ca"),
                            Arc::from("verify-full"),
                        ],
                    },
                    required: true,
                    default: Some(ConfigValue::Str("disable".into())),
                    secret: false,
                },
                ConfigField {
                    key: Arc::from("tls_ca"),
                    label: Arc::from("CA certificate file"),
                    kind: FieldKind::Path,
                    required: false,
                    default: None,
                    secret: false,
                },
            ],
        }
    }

    fn parse_url(&self, url: &str) -> Result<ConnectionConfig, ConfigError> {
        let (url, verify_mode, ca) = take_tls_params(url);
        let cfg = tokio_postgres::Config::from_str(&url).map_err(|e| ConfigError::InvalidUrl {
            reason: e.to_string(),
        })?;

        let mut values = std::collections::BTreeMap::new();
        if let Some(user) = cfg.get_user() {
            values.insert("user".to_string(), ConfigValue::Str(user.to_string()));
        }
        if let Some(pw) = cfg.get_password() {
            let pw = String::from_utf8_lossy(pw).into_owned();
            values.insert("password".to_string(), ConfigValue::Str(pw));
        }
        if let Some(db) = cfg.get_dbname() {
            values.insert("database".to_string(), ConfigValue::Str(db.to_string()));
        }
        if let Some(Host::Tcp(host)) = cfg.get_hosts().first() {
            values.insert("host".to_string(), ConfigValue::Str(host.clone()));
        }
        if let Some(&port) = cfg.get_ports().first() {
            values.insert("port".to_string(), ConfigValue::Num(port as f64));
        }
        let tls = verify_mode.unwrap_or(match cfg.get_ssl_mode() {
            SslMode::Disable | SslMode::Prefer => TlsMode::Disable,
            SslMode::Require => TlsMode::Require,
            _ => TlsMode::Require,
        });
        values.insert(
            "tls".to_string(),
            ConfigValue::Str(tls.as_str().to_string()),
        );
        if let Some(ca) = ca {
            values.insert("tls_ca".to_string(), ConfigValue::Str(ca));
        }

        Ok(ConnectionConfig {
            driver: Arc::from("postgres"),
            values,
        })
    }

    #[tracing::instrument(skip(self, cfg, ctx))]
    async fn connect(
        &self,
        cfg: &ResolvedConfig,
        ctx: ConnectCtx,
    ) -> Result<Box<dyn Connection>, DbError> {
        let host = str_field(cfg, "host")?.unwrap_or_else(|| "localhost".to_string());
        let port = num_field(cfg, "port")?.unwrap_or(5432.0) as u16;
        tracing::info!(%host, port, "connecting to postgres");
        let user = str_field(cfg, "user")?
            .ok_or_else(|| DbError::Config(ConfigError::MissingField { key: "user".into() }))?;
        let database = str_field(cfg, "database")?.ok_or_else(|| {
            DbError::Config(ConfigError::MissingField {
                key: "database".into(),
            })
        })?;
        let password = cfg
            .secrets
            .get("password")
            .map(|s| s.expose().to_string())
            .or_else(|| str_field(cfg, "password").ok().flatten());
        let tls_str = str_field(cfg, "tls")?.unwrap_or_else(|| "disable".to_string());
        let tls_mode = TlsMode::parse(&tls_str).ok_or_else(|| {
            DbError::Config(ConfigError::InvalidValue {
                key: "tls".into(),
                reason: format!("unknown tls mode {tls_str:?}"),
            })
        })?;
        let tls = match tls_mode {
            TlsMode::Disable => None,
            // Every TLS mode verifies the chain and the host name; there is no unverified mode.
            TlsMode::Require | TlsMode::VerifyCa | TlsMode::VerifyFull => {
                let ca = str_field(cfg, "tls_ca")?.filter(|p| !p.is_empty());
                Some(MakeRustls::new(ca.as_deref().map(std::path::Path::new))?)
            }
        };

        let mut pg_cfg = tokio_postgres::Config::new();
        pg_cfg.host(host).port(port).user(user).dbname(database);
        if let Some(pw) = password.as_deref() {
            pg_cfg.password(pw);
        }
        if let Some(app) = ctx.application_name.as_deref() {
            pg_cfg.application_name(app);
        }
        let timeout = ctx.connect_timeout.unwrap_or(Duration::from_secs(15));
        pg_cfg.connect_timeout(timeout);

        pg_cfg.ssl_mode(if tls.is_some() {
            SslMode::Require
        } else {
            SslMode::Disable
        });

        let connect_fut = crate::tls::connect(&pg_cfg, tls.as_ref());
        let client = tokio::time::timeout(timeout, connect_fut)
            .await
            .map_err(|_| DbError::Timeout)??;

        let server_info = ServerInfo {
            product: Arc::from("PostgreSQL"),
            version: Arc::from("unknown"), // refined below via `server_version()`
            details: Vec::new(),
        };

        let pool = PgPool::with_primary(pg_cfg, tls, timeout, client);
        Ok(Box::new(PgConnection::new(pool, server_info)))
    }
}

/// tokio-postgres parses neither the verify-* sslmodes nor sslrootcert, so they leave the URL first.
fn take_tls_params(url: &str) -> (String, Option<TlsMode>, Option<String>) {
    let Some((base, query)) = url.split_once('?') else {
        return (url.to_string(), None, None);
    };
    let (mut mode, mut ca, mut rest) = (None, None, Vec::new());
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("sslmode", v @ ("verify-ca" | "verify-full"))) => mode = TlsMode::parse(v),
            Some(("sslrootcert", v)) => {
                ca = Some(percent_decode_str(v).decode_utf8_lossy().into_owned())
            }
            _ => rest.push(pair),
        }
    }
    let url = if rest.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", rest.join("&"))
    };
    (url, mode, ca)
}

fn str_field(cfg: &ResolvedConfig, key: &str) -> Result<Option<String>, DbError> {
    match cfg.config.values.get(key) {
        None => Ok(None),
        Some(ConfigValue::Str(s)) => Ok(Some(s.clone())),
        Some(other) => Err(DbError::Config(ConfigError::InvalidValue {
            key: key.into(),
            reason: format!("expected a string, got {other:?}"),
        })),
    }
}

fn num_field(cfg: &ResolvedConfig, key: &str) -> Result<Option<f64>, DbError> {
    match cfg.config.values.get(key) {
        None => Ok(None),
        Some(ConfigValue::Num(n)) => Ok(Some(*n)),
        Some(other) => Err(DbError::Config(ConfigError::InvalidValue {
            key: key.into(),
            reason: format!("expected a number, got {other:?}"),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datagrep_api::config::ConnectionConfig;

    #[test]
    fn parse_url_extracts_fields() {
        let driver = PostgresDriver::new();
        let cfg: ConnectionConfig = driver
            .parse_url("postgres://alice@db.example.com:6543/appdb")
            .unwrap();
        assert_eq!(&*cfg.driver, "postgres");
        assert_eq!(
            cfg.values.get("user"),
            Some(&ConfigValue::Str("alice".into()))
        );
        assert_eq!(
            cfg.values.get("host"),
            Some(&ConfigValue::Str("db.example.com".into()))
        );
        assert_eq!(cfg.values.get("port"), Some(&ConfigValue::Num(6543.0)));
        assert_eq!(
            cfg.values.get("database"),
            Some(&ConfigValue::Str("appdb".into()))
        );
    }

    #[test]
    fn parse_url_with_password() {
        let driver = PostgresDriver::new();
        let cfg = driver
            .parse_url("postgres://bob:hunter2@localhost/db")
            .unwrap();
        assert_eq!(
            cfg.values.get("password"),
            Some(&ConfigValue::Str("hunter2".into()))
        );
        assert_eq!(cfg.values.get("port"), Some(&ConfigValue::Num(5432.0)));
    }

    #[tokio::test]
    async fn tls_modes_build_a_verified_connector_before_dialling() {
        let driver = PostgresDriver::new();
        for mode in ["require", "verify-ca", "verify-full"] {
            let mut cfg = driver.parse_url("postgres://u@127.0.0.1:1/db").unwrap();
            cfg.values
                .insert("tls".into(), ConfigValue::Str(mode.into()));
            cfg.values.insert(
                "tls_ca".into(),
                ConfigValue::Str("/nonexistent/ca.pem".into()),
            );
            let err = driver
                .connect(&ResolvedConfig::without_secrets(cfg), ConnectCtx::default())
                .await
                .err()
                .expect("a missing CA file must fail the connect");
            assert!(
                matches!(&err, DbError::Tls(m) if m.contains("/nonexistent/ca.pem")),
                "{mode}: {err:?}"
            );
        }
    }

    #[test]
    fn parse_url_maps_sslmode_require_to_tls_require() {
        let driver = PostgresDriver::new();
        let cfg = driver
            .parse_url("postgres://u@db.example.com/db?sslmode=require")
            .unwrap();
        assert_eq!(
            cfg.values.get("tls"),
            Some(&ConfigValue::Str("require".into()))
        );
    }

    #[test]
    fn parse_url_takes_verify_modes_and_sslrootcert() {
        let driver = PostgresDriver::new();
        let cfg = driver
            .parse_url("postgresql://u@db.example.com/db?sslmode=verify-full&sslrootcert=/etc/my%20ca.pem&application_name=x")
            .unwrap();
        assert_eq!(
            cfg.values.get("tls"),
            Some(&ConfigValue::Str("verify-full".into()))
        );
        assert_eq!(
            cfg.values.get("tls_ca"),
            Some(&ConfigValue::Str("/etc/my ca.pem".into()))
        );
        assert_eq!(
            cfg.values.get("database"),
            Some(&ConfigValue::Str("db".into()))
        );
    }

    #[test]
    fn parse_url_rejects_garbage() {
        let driver = PostgresDriver::new();
        assert!(driver.parse_url("not a url at all \0").is_err());
    }

    #[test]
    fn capabilities_match_ticket_intersection_with_real_caps() {
        let driver = PostgresDriver::new();
        let caps = driver.capabilities();
        assert!(caps.flags.contains(Caps::TRANSACTIONS));
        assert!(caps.flags.contains(Caps::DDL));
        assert!(caps.flags.contains(Caps::EXPLAIN));
        assert!(caps.flags.contains(Caps::SERVER_CANCEL));
        assert!(caps.flags.contains(Caps::EXACT_COUNT_CHEAP));
        assert!(caps.flags.contains(Caps::RANDOM_ACCESS_PAGE));
        assert!(caps.flags.contains(Caps::SCHEMA_DECLARED));
        assert!(caps.flags.contains(Caps::KEY_ENUMERATION));
        assert!(caps.flags.contains(Caps::READ_ONLY_SESSION));
        assert!(caps.flags.contains(Caps::EDITABLE_RESULTS));
        assert_eq!(caps.param_style, ParamStyle::DollarNumbered);
        assert_eq!(caps.default_fetch_rows, 500);
        assert_eq!(caps.catalog_levels, 4);
    }

    #[test]
    fn config_schema_flags_password_as_secret() {
        let driver = PostgresDriver::new();
        let schema = driver.config_schema();
        let pw = schema
            .fields
            .iter()
            .find(|f| &*f.key == "password")
            .unwrap();
        assert!(pw.secret);
    }
}
