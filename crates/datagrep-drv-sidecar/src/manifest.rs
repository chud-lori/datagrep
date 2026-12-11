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
    // The config key the URL path fills, e.g. Oracle's service name; `a/b` takes two segments, the second optional.
    pub path_key: &'static str,
    pub path_label: &'static str,
    pub levels: &'static [(&'static str, ObjectKind)],
    // Extra variables the child may inherit on top of the shared allowlist.
    pub env: &'static [&'static str],
    // What "Open table" runs: `{limit}` is the row count, `{object}` the quoted table path.
    pub browse: &'static str,
}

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
    path_key: "service",
    path_label: "Service name",
    levels: &[
        ("schema", ObjectKind::Schema),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    env: &[],
    // The Oracle language has no directives, so the limit is in the statement.
    browse: "SELECT * FROM {object} WHERE ROWNUM <= {limit}",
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
    path_key: "database",
    path_label: "Database",
    levels: &[
        ("database", ObjectKind::Database),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    env: &[],
    browse: "-- @limit {limit}\nSELECT * FROM {object};",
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
    path_key: "catalog/schema",
    path_label: "Catalog/Schema",
    levels: &[
        ("catalog", ObjectKind::Database),
        ("schema", ObjectKind::Schema),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    env: &[],
    browse: "-- @limit {limit}\nSELECT * FROM {object};",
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
    path_key: "database",
    path_label: "Keyspace",
    levels: &[
        ("keyspace", ObjectKind::Database),
        ("table", ObjectKind::Table),
        ("column", ObjectKind::Column),
    ],
    env: &[],
    browse: "SELECT * FROM {object} LIMIT {limit}",
};

pub static ENGINES: &[&EngineManifest] = &[&ORACLE, &CLICKHOUSE, &TRINO, &CASSANDRA];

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

    // ClickHouse also reads backslash escapes inside a quoted name.
    fn quote(&self, name: &str) -> String {
        let q = self.identifier_quote;
        let mut out = String::from(q);
        for c in name.chars() {
            if c == q || (c == '\\' && self.language == LanguageId::Sql(SqlDialect::Clickhouse)) {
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
                    "host",
                    "Host",
                    FieldKind::Text,
                    true,
                    Some(ConfigValue::Str("localhost".into())),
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
                field("user", "User", FieldKind::Text, true, None, false),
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
        schema
    }
}
