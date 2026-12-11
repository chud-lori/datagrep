use std::sync::Arc;

use datagrep_api::caps::{Capabilities, Caps, LanguageId, ParamStyle, SqlDialect};
use datagrep_api::catalog::{Enumeration, LevelDef, ObjectKind};
use datagrep_api::config::{ConfigField, ConfigSchema, ConfigValue, FieldKind};

// What the app, not the sidecar, decides about an engine; the handshake must agree with it.
#[derive(Debug)]
pub struct EngineManifest {
    pub id: &'static str,
    pub display_name: &'static str,
    pub program: &'static str,
    pub url_schemes: &'static [&'static str],
    pub language: LanguageId,
    pub flags: Caps,
    pub param_style: ParamStyle,
    pub identifier_quote: char,
    pub default_port: u16,
    // The default port with TLS on; None means the engine offers no TLS option.
    pub tls_port: Option<u16>,
    // The config key the URL host fills, e.g. Snowflake's account.
    pub host_key: &'static str,
    pub host_label: &'static str,
    // The config key the URL path fills, e.g. Oracle's service name; `a/b` takes two segments, the second optional.
    pub path_key: &'static str,
    pub path_label: &'static str,
    pub levels: &'static [(&'static str, ObjectKind)],
    // URL query keys kept as optional text settings, with their labels.
    pub options: &'static [(&'static str, &'static str)],
    // Extra variables the child may inherit on top of the shared allowlist.
    pub env: &'static [&'static str],
    // What "Open table" runs: `{limit}` is the row count, `{object}` the quoted table path.
    pub browse: &'static str,
    // The engine reads a CA bundle, client certificate and key from the paths in `tls_ca`, `tls_cert`, `tls_key`.
    pub tls_files: bool,
    // False when the server may run without authentication, so the dialog does not demand a user.
    pub user_required: bool,
}

// The CA bundle replaces the system trust store; the certificate and key go together.
pub const TLS_FILES: [(&str, &str); 3] = [
    ("tls_ca", "CA certificate file"),
    ("tls_cert", "Client certificate file"),
    ("tls_key", "Client key file"),
];

pub static ORACLE: EngineManifest = EngineManifest {
    id: "oracle",
    display_name: "Oracle",
    program: "datagrep-sidecar-oracle",
    url_schemes: &["oracle"],
    // No Oracle classifier exists yet, so every statement is gated as a write.
    language: LanguageId::Unclassified,
    flags: Caps::SERVER_CANCEL
        .union(Caps::SCHEMA_DECLARED)
        .union(Caps::POSITIONAL_PARAMS),
    param_style: ParamStyle::ColonNamed,
    identifier_quote: '"',
    default_port: 1521,
    tls_port: None,
    host_key: "host",
    host_label: "Host",
    path_key: "service",
    path_label: "Service name",
    levels: &[
        ("schema", ObjectKind::Schema),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    options: &[],
    env: &[],
    // The Oracle language has no directives, so the limit is in the statement.
    browse: "SELECT * FROM {object} WHERE ROWNUM <= {limit}",
    tls_files: false,
    user_required: true,
};

pub static CLICKHOUSE: EngineManifest = EngineManifest {
    id: "clickhouse",
    display_name: "ClickHouse",
    program: "datagrep-sidecar-clickhouse",
    url_schemes: &["clickhouse"],
    language: LanguageId::Sql(SqlDialect::Clickhouse),
    flags: Caps::SERVER_CANCEL
        .union(Caps::SCHEMA_DECLARED)
        .union(Caps::READ_ONLY_SESSION)
        .union(Caps::POSITIONAL_PARAMS),
    param_style: ParamStyle::QuestionMark,
    identifier_quote: '`',
    // The native protocol port; the HTTP port is not what the sidecar dials.
    default_port: 9000,
    tls_port: Some(9440),
    host_key: "host",
    host_label: "Host",
    path_key: "database",
    path_label: "Database",
    levels: &[
        ("database", ObjectKind::Database),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    options: &[],
    env: &[],
    browse: "-- @limit {limit}\nSELECT * FROM {object};",
    tls_files: false,
    user_required: true,
};

pub static TRINO: EngineManifest = EngineManifest {
    id: "trino",
    display_name: "Trino",
    program: "datagrep-sidecar-trino",
    url_schemes: &["trino"],
    language: LanguageId::Sql(SqlDialect::Trino),
    flags: Caps::TRANSACTIONS
        .union(Caps::SERVER_CANCEL)
        .union(Caps::SCHEMA_DECLARED)
        .union(Caps::READ_ONLY_SESSION)
        .union(Caps::POSITIONAL_PARAMS),
    param_style: ParamStyle::QuestionMark,
    identifier_quote: '"',
    default_port: 8080,
    tls_port: Some(8443),
    host_key: "host",
    host_label: "Host",
    path_key: "catalog/schema",
    path_label: "Catalog/Schema",
    levels: &[
        ("catalog", ObjectKind::Database),
        ("schema", ObjectKind::Schema),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    options: &[],
    env: &[],
    browse: "-- @limit {limit}\nSELECT * FROM {object};",
    tls_files: false,
    user_required: true,
};

pub static CASSANDRA: EngineManifest = EngineManifest {
    id: "cassandra",
    display_name: "Cassandra",
    program: "datagrep-sidecar-cassandra",
    url_schemes: &["cassandra"],
    language: LanguageId::Cql,
    // The native protocol has no cancel and no read-only session; both stay client-side.
    flags: Caps::SCHEMA_DECLARED.union(Caps::POSITIONAL_PARAMS),
    param_style: ParamStyle::QuestionMark,
    identifier_quote: '"',
    default_port: 9042,
    // TLS shares the native port when the server's client encryption is on.
    tls_port: Some(9042),
    host_key: "host",
    host_label: "Host",
    path_key: "database",
    path_label: "Keyspace",
    levels: &[
        ("keyspace", ObjectKind::Database),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    options: &[],
    env: &[],
    browse: "SELECT * FROM {object} LIMIT {limit}",
    tls_files: false,
    user_required: true,
};

pub static NEO4J: EngineManifest = EngineManifest {
    id: "neo4j",
    display_name: "Neo4j",
    program: "datagrep-sidecar-neo4j",
    // `+s` asks for TLS; `+ssc`, which skips verification, is refused.
    url_schemes: &["neo4j", "bolt", "neo4j+s", "bolt+s"],
    language: LanguageId::Cypher,
    // Read-only sessions run in the server's read access mode.
    flags: Caps::SERVER_CANCEL.union(Caps::READ_ONLY_SESSION),
    param_style: ParamStyle::None,
    identifier_quote: '`',
    default_port: 7687,
    tls_port: Some(7687),
    host_key: "host",
    host_label: "Host",
    path_key: "database",
    path_label: "Database",
    levels: &[("label", ObjectKind::Table), ("property", ObjectKind::Column)],
    options: &[],
    env: &[],
    // A table rather than nodes, so the rows show in every result view.
    browse: "MATCH (n:{object}) RETURN elementId(n) AS id, labels(n) AS labels, properties(n) AS properties LIMIT {limit}",
    tls_files: false,
    user_required: true,
};

pub static ETCD: EngineManifest = EngineManifest {
    id: "etcd",
    display_name: "etcd",
    program: "datagrep-sidecar-etcd",
    url_schemes: &["etcd"],
    language: LanguageId::Etcd,
    // etcd has no read-only session, so read-only is the engine refusing put and del.
    flags: Caps::KEY_ENUMERATION,
    param_style: ParamStyle::None,
    identifier_quote: '"',
    default_port: 2379,
    tls_port: Some(2379),
    // The key prefix plays the database's part: keys outside it are foreign.
    host_key: "host",
    host_label: "Host",
    path_key: "database",
    path_label: "Key prefix",
    levels: &[("key", ObjectKind::Table)],
    options: &[],
    env: &[],
    browse: "get {object}",
    tls_files: true,
    user_required: false,
};

// Always HTTPS, so there is no TLS switch; download only, never bundled.
pub static SNOWFLAKE: EngineManifest = EngineManifest {
    id: "snowflake",
    display_name: "Snowflake",
    program: "datagrep-sidecar-snowflake",
    url_schemes: &["snowflake"],
    language: LanguageId::Sql(SqlDialect::Snowflake),
    // No read-only session: the gate, the sidecar and a role probe stand in for one.
    flags: Caps::SERVER_CANCEL
        .union(Caps::SCHEMA_DECLARED)
        .union(Caps::POSITIONAL_PARAMS),
    param_style: ParamStyle::QuestionMark,
    identifier_quote: '"',
    default_port: 443,
    tls_port: None,
    host_key: "account",
    host_label: "Account",
    path_key: "database/schema",
    path_label: "Database/Schema",
    levels: &[
        ("database", ObjectKind::Database),
        ("schema", ObjectKind::Schema),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    options: &[
        ("warehouse", "Warehouse"),
        ("role", "Role"),
        // snowflake (password), snowflake_jwt (key pair: the password field holds the key's path) or externalbrowser.
        ("authenticator", "Authenticator"),
    ],
    // What the browser sign-in needs to open a browser on Linux.
    env: &[
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
    ],
    browse: "-- @limit {limit}\nSELECT * FROM {object};",
    tls_files: false,
    user_required: true,
};

// The password field, when set, holds a service-account key's path; otherwise Application Default Credentials apply.
pub static BIGQUERY: EngineManifest = EngineManifest {
    id: "bigquery",
    display_name: "BigQuery",
    program: "datagrep-sidecar-bigquery",
    url_schemes: &["bigquery"],
    language: LanguageId::Sql(SqlDialect::Bigquery),
    flags: Caps::SERVER_CANCEL
        .union(Caps::SCHEMA_DECLARED)
        .union(Caps::POSITIONAL_PARAMS),
    param_style: ParamStyle::QuestionMark,
    identifier_quote: '`',
    default_port: 443,
    tls_port: None,
    host_key: "project",
    host_label: "Project",
    path_key: "dataset",
    path_label: "Dataset",
    levels: &[
        ("dataset", ObjectKind::Schema),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    options: &[
        ("location", "Location"),
        // Off unless set: a query that would bill more bytes fails before it runs.
        ("maximum_bytes_billed", "Maximum bytes billed"),
    ],
    env: &["GOOGLE_APPLICATION_CREDENTIALS"],
    browse: "-- @limit {limit}\nSELECT * FROM {object};",
    tls_files: false,
    user_required: true,
};

pub static ENGINES: &[&EngineManifest] = &[
    &ORACLE,
    &CLICKHOUSE,
    &TRINO,
    &CASSANDRA,
    &NEO4J,
    &ETCD,
    &SNOWFLAKE,
    &BIGQUERY,
];

pub fn manifest(id: &str) -> Option<&'static EngineManifest> {
    ENGINES.iter().copied().find(|m| m.id == id)
}

pub fn manifest_for_url(url: &str) -> Option<&'static EngineManifest> {
    let scheme = url.split_once("://")?.0;
    ENGINES
        .iter()
        .copied()
        .find(|m| m.url_schemes.contains(&scheme))
}

impl EngineManifest {
    pub fn capabilities(&self) -> Capabilities {
        Capabilities {
            flags: self.flags,
            max_statement_bytes: None,
            default_fetch_rows: 500,
            param_style: self.param_style,
            language: self.language,
            identifier_quote: self.identifier_quote,
            catalog_levels: self.levels.len() as u8,
        }
    }

    // The catalog level names down to the table, which is the path "Open table" takes.
    pub fn table_levels(&self) -> Vec<&'static str> {
        let depth = self
            .levels
            .iter()
            .position(|(_, kind)| *kind == ObjectKind::Table)
            .map_or(0, |i| i + 1);
        self.levels[..depth].iter().map(|(name, _)| *name).collect()
    }

    pub fn browse_statement(&self, path: &[String], limit: u32) -> String {
        let object: Vec<String> = path.iter().map(|p| self.quote(p)).collect();
        self.browse
            .replace("{limit}", &limit.to_string())
            .replace("{object}", &object.join("."))
    }

    // ClickHouse also reads backslash escapes inside a quoted name; etcd and BigQuery read only those.
    fn quote(&self, name: &str) -> String {
        let q = self.identifier_quote;
        let escape = matches!(
            self.language,
            LanguageId::Etcd | LanguageId::Sql(SqlDialect::Bigquery)
        );
        let backslash = escape || self.language == LanguageId::Sql(SqlDialect::Clickhouse);
        let mut out = String::from(q);
        for c in name.chars() {
            if c == q {
                out.push(if escape { '\\' } else { q });
            } else if c == '\\' && backslash {
                out.push(c);
            }
            out.push(c);
        }
        out.push(q);
        out
    }

    pub fn path_keys(&self) -> std::str::Split<'static, char> {
        self.path_key.split('/')
    }

    pub fn level_defs(&self) -> Vec<LevelDef> {
        self.levels
            .iter()
            .map(|(name, kind)| LevelDef {
                name: Arc::from(*name),
                kind: *kind,
                enumeration: Enumeration::Cheap,
            })
            .collect()
    }

    pub fn config_schema(&self) -> ConfigSchema {
        let field = |key: &str, label: &str, kind, required, default, secret| ConfigField {
            key: Arc::from(key),
            label: Arc::from(label),
            kind,
            required,
            default,
            secret,
        };
        let mut schema = ConfigSchema {
            fields: vec![
                field(
                    self.host_key,
                    self.host_label,
                    FieldKind::Text,
                    true,
                    (self.host_key == "host").then(|| ConfigValue::Str("localhost".into())),
                    false,
                ),
                field(
                    "port",
                    "Port",
                    FieldKind::Number,
                    true,
                    Some(ConfigValue::Num(f64::from(self.default_port))),
                    false,
                ),
                field(
                    "user",
                    "User",
                    FieldKind::Text,
                    self.user_required,
                    None,
                    false,
                ),
                field(
                    "password",
                    "Password",
                    FieldKind::Password,
                    false,
                    None,
                    true,
                ),
            ],
        };
        let labels = self.path_label.split('/');
        for (i, (key, label)) in self.path_keys().zip(labels).enumerate() {
            schema
                .fields
                .push(field(key, label, FieldKind::Text, i == 0, None, false));
        }
        for (key, label) in self.options {
            schema
                .fields
                .push(field(key, label, FieldKind::Text, false, None, false));
        }
        if self.tls_port.is_some() {
            schema.fields.push(field(
                "tls",
                "TLS (certificate verified)",
                FieldKind::Bool,
                false,
                Some(ConfigValue::Bool(false)),
                false,
            ));
        }
        if self.tls_files {
            for (key, label) in TLS_FILES {
                schema
                    .fields
                    .push(field(key, label, FieldKind::Path, false, None, false));
            }
        }
        schema
    }
}
