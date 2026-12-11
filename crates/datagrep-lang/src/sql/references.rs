use datagrep_api::SqlDialect;

use super::lexer::{lex_chunks, Chunk, QuoteKind};

// Metadata every MySQL connection can read; `mysql.*` holds grants and hashes, so it is not here.
const SHARED_SCHEMAS: &[&str] = &["information_schema", "performance_schema", "sys"];
// ClickHouse's server-wide metadata; its database names are case-sensitive.
const CLICKHOUSE_SHARED: &[&str] = &["system", "information_schema", "INFORMATION_SCHEMA"];

const TABLE_KEYWORDS: &[&str] = &["FROM", "JOIN", "STRAIGHT_JOIN", "INTO", "UPDATE", "TABLE"];
const LIST_ENDS: &[&str] = &[
    "WHERE",
    "ON",
    "USING",
    "SET",
    "GROUP",
    "ORDER",
    "HAVING",
    "SELECT",
    "RETURNING",
];
// `ARRAY JOIN` takes expressions, and `LIMIT n BY` takes columns, not tables.
const CLICKHOUSE_LIST_ENDS: &[&str] = &["ARRAY", "PREWHERE", "LIMIT"];
// Each names one table right after it, as in `DESCRIBE db.t` or `x IN db.t`.
const CLICKHOUSE_TABLE_NEXT: &[&str] = &["DESCRIBE", "DESC", "EXISTS", "IN"];
// Opening a statement, each can name one table, as in MySQL's `EXPLAIN db.t`.
const LEADING_TABLE_NEXT: &[&str] = &["EXPLAIN", "DESCRIBE", "DESC"];
// In `SHOW COLUMNS FROM t FROM db` the first FROM names a table and the second a database.
const SHOW_OF_TABLE: &[&str] = &["COLUMNS", "FIELDS", "INDEX", "INDEXES", "INDICES", "KEYS"];

#[derive(Debug)]
enum Lexeme<'a> {
    Word(&'a str),
    Quoted(String),
    Dot,
    Comma,
    Open,
    Close,
    Other,
}

impl Lexeme<'_> {
    fn name(&self) -> Option<String> {
        match self {
            Lexeme::Word(w) => Some((*w).to_string()),
            Lexeme::Quoted(q) => Some(q.clone()),
            _ => None,
        }
    }

    fn is_word(&self, set: &[&str]) -> bool {
        matches!(self, Lexeme::Word(w) if set.iter().any(|k| w.eq_ignore_ascii_case(k)))
    }
}

// Only MySQL and ClickHouse name another database inline; Postgres rejects it and SQLite has no configured name.
pub fn foreign_databases(stmt: &str, dialect: SqlDialect, current: &str) -> Vec<String> {
    type Same = fn(&str, &str) -> bool;
    let (shared, same): (&[&str], Same) = match dialect {
        SqlDialect::Mysql => (SHARED_SCHEMAS, |a, b| a.eq_ignore_ascii_case(b)),
        SqlDialect::Clickhouse => (CLICKHOUSE_SHARED, |a, b| a == b),
        _ => return Vec::new(),
    };
    let mut out: Vec<String> = databases(stmt, dialect)
        .into_iter()
        .filter(|db| !same(db, current) && !shared.iter().any(|s| same(db, s)))
        .collect();
    out.dedup();
    out
}

fn databases(stmt: &str, dialect: SqlDialect) -> Vec<String> {
    let lexemes = lexemes(stmt, dialect);
    let clickhouse = dialect == SqlDialect::Clickhouse;
    let mut out = Vec::new();

    if let [first, db, ..] = lexemes.as_slice() {
        if first.is_word(&["USE"]) {
            out.extend(db.name());
        }
    }
    if let Some(first) = lexemes.first() {
        if first.is_word(&["SHOW"]) || (clickhouse && first.is_word(&["EXISTS"])) {
            out.extend(metadata_databases(&lexemes));
        }
    }

    let mut in_list = false;
    let mut expect_table = false;
    let mut outer = Vec::new();
    for (i, lexeme) in lexemes.iter().enumerate() {
        let at_table = std::mem::take(&mut expect_table);
        let after_key = i > 0 && lexemes[i - 1].is_word(&["KEY"]);
        let after_array = clickhouse && i > 0 && lexemes[i - 1].is_word(&["ARRAY"]);
        match lexeme {
            l if l.is_word(TABLE_KEYWORDS)
                && !(after_key && l.is_word(&["UPDATE"]))
                && !(after_array && l.is_word(&["JOIN"])) =>
            {
                in_list = true;
                expect_table = true;
            }
            l if i == 0 && l.is_word(LEADING_TABLE_NEXT) => expect_table = true,
            l if clickhouse && l.is_word(CLICKHOUSE_TABLE_NEXT) => expect_table = true,
            l if l.is_word(LIST_ENDS) || (clickhouse && l.is_word(CLICKHOUSE_LIST_ENDS)) => {
                in_list = false
            }
            Lexeme::Comma => expect_table = in_list,
            Lexeme::Open => outer.push(std::mem::replace(&mut in_list, false)),
            Lexeme::Close => in_list = outer.pop().unwrap_or(false),
            _ => {}
        }
        if at_table && matches!(lexemes.get(i + 1), Some(Lexeme::Dot)) {
            if let (Some(db), Some(_)) = (lexeme.name(), lexemes.get(i + 2).and_then(Lexeme::name))
            {
                out.push(db);
            }
        }
    }
    out
}

// SHOW and ClickHouse EXISTS name a database without a dot, as in `SHOW TABLES FROM db` or `EXISTS DATABASE db`.
fn metadata_databases(lexemes: &[Lexeme<'_>]) -> Vec<String> {
    let end = lexemes
        .iter()
        .position(|l| l.is_word(&["WHERE"]))
        .unwrap_or(lexemes.len());
    let head = &lexemes[..end];
    let from_in = |l: &Lexeme<'_>| l.is_word(&["FROM", "IN"]);
    let mut table_first = head
        .iter()
        .take_while(|l| !from_in(l))
        .any(|l| l.is_word(SHOW_OF_TABLE));
    let mut out = Vec::new();
    for (i, lexeme) in head.iter().enumerate() {
        let dotted = |j: usize| matches!(head.get(j + 1), Some(Lexeme::Dot));
        if dotted(i) {
            out.extend(lexeme.name());
        }
        if from_in(lexeme) && !std::mem::take(&mut table_first) && !dotted(i + 1) {
            // `SHOW BINLOG EVENTS FROM 4` takes a position, and no bare database name is all digits.
            let bare = head
                .get(i + 1)
                .filter(|l| !matches!(l, Lexeme::Word(w) if w.bytes().all(|b| b.is_ascii_digit())));
            out.extend(bare.and_then(Lexeme::name));
        }
        if lexeme.is_word(&["DATABASE", "SCHEMA"]) {
            let db = head[i + 1..]
                .iter()
                .find(|l| !l.is_word(&["IF", "NOT", "EXISTS"]));
            out.extend(db.and_then(Lexeme::name));
        }
    }
    out
}

fn lexemes(stmt: &str, dialect: SqlDialect) -> Vec<Lexeme<'_>> {
    let bytes = stmt.as_bytes();
    let clickhouse = dialect == SqlDialect::Clickhouse;
    let mut out = Vec::new();
    for chunk in lex_chunks(stmt, dialect) {
        match chunk {
            Chunk::Quoted(range, QuoteKind::Backtick) => {
                let raw = &stmt[range.start + 1..range.end];
                let inner = raw.strip_suffix('`').unwrap_or(raw);
                out.push(Lexeme::Quoted(unquote(inner, '`', clickhouse)));
            }
            Chunk::Quoted(range, QuoteKind::DoubleIdent)
                if clickhouse || dialect == SqlDialect::Trino =>
            {
                let raw = &stmt[range.start + 1..range.end];
                let inner = raw.strip_suffix('"').unwrap_or(raw);
                out.push(Lexeme::Quoted(unquote(inner, '"', clickhouse)));
            }
            Chunk::Quoted(..) => out.push(Lexeme::Other),
            Chunk::Comment(_) => {}
            Chunk::Code(range) => {
                let mut i = range.start;
                while i < range.end {
                    let b = bytes[i];
                    let start = i;
                    i += 1;
                    match b {
                        b'.' => out.push(Lexeme::Dot),
                        b',' => out.push(Lexeme::Comma),
                        b'(' => out.push(Lexeme::Open),
                        b')' => out.push(Lexeme::Close),
                        _ if is_ident_byte(b) => {
                            while i < range.end && is_ident_byte(bytes[i]) {
                                i += 1;
                            }
                            out.push(Lexeme::Word(&stmt[start..i]));
                        }
                        _ if b.is_ascii_whitespace() => {}
                        _ => out.push(Lexeme::Other),
                    }
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Catalog,
    Schema,
    Object,
}

// Trino resolves `t`, `s.t` and `c.s.t` against the profile's catalog and schema, case-insensitively.
pub fn foreign_namespaces(stmt: &str, catalog: &str, schema: Option<&str>) -> Vec<String> {
    let lexemes = lexemes(stmt, SqlDialect::Trino);
    let mut out: Vec<String> = trino_names(&lexemes)
        .into_iter()
        .filter_map(|(level, parts)| leaves(level, &parts, catalog, schema))
        .collect();
    out.dedup();
    out
}

// The catalog or catalog.schema a name reaches outside the profile's, if any.
fn leaves(level: Level, parts: &[String], catalog: &str, schema: Option<&str>) -> Option<String> {
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let (cat, sch) = match (level, parts) {
        (Level::Object, [_]) => (None, None),
        (Level::Object, [s, _]) | (Level::Schema, [s]) => (None, Some(s)),
        (Level::Object, [c, s, _]) | (Level::Schema, [c, s]) => (Some(c), Some(s)),
        (Level::Catalog, [c]) => (Some(c), None),
        // The server refuses names with more parts; refusing here too costs nothing.
        _ => return Some(parts.join(".")),
    };
    if let Some(c) = cat {
        // The `system` catalog is server-wide metadata, like ClickHouse's `system` database.
        if same(c, "system") {
            return None;
        }
        if !same(c, catalog) {
            return Some(c.clone());
        }
    }
    match (sch, schema) {
        (Some(s), Some(current)) if !same(s, current) && !same(s, "information_schema") => {
            Some(format!("{}.{s}", cat.map_or(catalog, |c| c.as_str())))
        }
        _ => None,
    }
}

// Every name a Trino statement resolves against the session's catalog and schema, with what it names.
fn trino_names(lexemes: &[Lexeme<'_>]) -> Vec<(Level, Vec<String>)> {
    let mut out = Vec::new();
    let first = lexemes.first();
    let mut scan_from = 0;
    if first.is_some_and(|l| l.is_word(&["USE"])) {
        out.extend(qualified(lexemes, 1).map(|n| (Level::Schema, n)));
    } else if first.is_some_and(|l| l.is_word(&["DESCRIBE", "DESC", "CALL"])) {
        out.extend(qualified(lexemes, 1).map(|n| (Level::Object, n)));
    } else if first.is_some_and(|l| l.is_word(&["SHOW"])) {
        out.extend(show_names(lexemes));
        // Only a subquery, as in `SHOW STATS FOR (SELECT ...)`, reads tables the ordinary way.
        scan_from = lexemes
            .iter()
            .position(|l| matches!(l, Lexeme::Open))
            .unwrap_or(lexemes.len());
    }

    let mut in_list = false;
    let mut expect_table = false;
    let mut outer = Vec::new();
    for (i, lexeme) in lexemes.iter().enumerate().skip(scan_from) {
        if std::mem::take(&mut expect_table) {
            out.extend(qualified(lexemes, i).map(|n| (Level::Object, n)));
        }
        match lexeme {
            l if l.is_word(TABLE_KEYWORDS) => {
                in_list = true;
                expect_table = true;
            }
            l if l.is_word(LIST_ENDS) => in_list = false,
            Lexeme::Comma => expect_table = in_list,
            Lexeme::Open => outer.push(std::mem::replace(&mut in_list, false)),
            Lexeme::Close => in_list = outer.pop().unwrap_or(false),
            _ => {}
        }
    }
    out
}

// SHOW names a catalog, a schema or a table depending on what it lists.
fn show_names(lexemes: &[Lexeme<'_>]) -> Vec<(Level, Vec<String>)> {
    let end = lexemes
        .iter()
        .position(|l| matches!(l, Lexeme::Open) || l.is_word(&["LIKE"]))
        .unwrap_or(lexemes.len());
    let head = &lexemes[..end];
    let listed = head.get(1);
    let from_level = if listed.is_some_and(|l| l.is_word(&["SCHEMAS", "ROLES", "ROLE", "CURRENT"]))
    {
        Level::Catalog
    } else if listed.is_some_and(|l| l.is_word(&["COLUMNS", "BRANCHES"])) {
        Level::Object
    } else {
        Level::Schema
    };
    let kinds = ["TABLE", "VIEW", "MATERIALIZED", "FUNCTION", "SCHEMA"];
    let mut out = Vec::new();
    for (i, lexeme) in head.iter().enumerate() {
        let (level, start) = if lexeme.is_word(&["FROM", "IN"]) {
            (from_level, i + 1)
        } else if (i == 1 && lexeme.is_word(&["CREATE"])) || lexeme.is_word(&["ON", "FOR"]) {
            (Level::Object, i + 1)
        } else {
            continue;
        };
        let at = start
            + head[start..]
                .iter()
                .take_while(|l| l.is_word(&kinds))
                .count();
        let schema_kind = head[start..at].iter().any(|l| l.is_word(&["SCHEMA"]));
        let level = if schema_kind { Level::Schema } else { level };
        out.extend(qualified(head, at).map(|n| (level, n)));
    }
    out
}

// The dotted name starting at `at`, one string per part.
fn qualified(lexemes: &[Lexeme<'_>], at: usize) -> Option<Vec<String>> {
    let mut parts = vec![lexemes.get(at)?.name()?];
    let mut i = at + 1;
    while matches!(lexemes.get(i), Some(Lexeme::Dot)) {
        parts.push(lexemes.get(i + 1)?.name()?);
        i += 2;
    }
    Some(parts)
}

// A ClickHouse name with a backslash escape stays raw, so it can never match the current database.
fn unquote(inner: &str, quote: char, backslash_escapes: bool) -> String {
    if backslash_escapes && inner.contains('\\') {
        return inner.to_string();
    }
    inner.replace(&format!("{quote}{quote}"), &quote.to_string())
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    fn foreign(stmt: &str) -> Vec<String> {
        foreign_databases(stmt, SqlDialect::Mysql, "staging")
    }

    #[test]
    fn qualified_tables_name_their_database() {
        assert_eq!(foreign("SELECT * FROM prod.users"), ["prod"]);
        assert_eq!(foreign("select * from `prod`.`users`"), ["prod"]);
        assert_eq!(foreign("SELECT * FROM `we``ird`.t"), ["we`ird"]);
        assert_eq!(foreign("SELECT * FROM prod . users"), ["prod"]);
        assert_eq!(
            foreign("SELECT * FROM a JOIN prod.b ON a.id = b.id"),
            ["prod"]
        );
        assert_eq!(
            foreign("SELECT * FROM t, prod.u AS x, other.v"),
            ["prod", "other"]
        );
        assert_eq!(foreign("SELECT * FROM (SELECT 1) s, prod.u"), ["prod"]);
        assert_eq!(
            foreign("SELECT * FROM t WHERE id IN (SELECT id FROM prod.u)"),
            ["prod"]
        );
        assert_eq!(foreign("INSERT INTO prod.t (a, b) VALUES (1, 2)"), ["prod"]);
        assert_eq!(foreign("UPDATE prod.t SET a = 1"), ["prod"]);
    }

    #[test]
    fn use_switches_database() {
        assert_eq!(foreign("USE prod"), ["prod"]);
        assert_eq!(foreign("use `prod`"), ["prod"]);
        assert!(foreign("USE staging").is_empty());
        assert!(foreign("SELECT * FROM t USE INDEX (i)").is_empty());
    }

    #[test]
    fn metadata_statements_name_a_database_without_a_dot() {
        for stmt in [
            "SHOW TABLES FROM prod",
            "SHOW FULL TABLES IN `prod` LIKE 'u%'",
            "SHOW TABLE STATUS FROM prod",
            "SHOW OPEN TABLES IN prod",
            "SHOW TRIGGERS FROM prod",
            "SHOW EVENTS IN prod",
            "SHOW COLUMNS FROM t FROM prod",
            "SHOW FULL FIELDS IN t IN prod",
            "SHOW INDEX FROM t IN prod",
            "SHOW KEYS IN prod.t",
            "SHOW CREATE DATABASE prod",
            "SHOW CREATE SCHEMA IF NOT EXISTS prod",
            "SHOW CREATE VIEW prod.v",
            "SHOW CREATE PROCEDURE prod.p",
            "SHOW CREATE TRIGGER `prod`.tr",
            "EXPLAIN prod.users",
            "DESCRIBE prod.users",
        ] {
            assert_eq!(foreign(stmt), ["prod"], "{stmt}");
        }
    }

    #[test]
    fn metadata_statements_in_the_current_database_stay_local() {
        for stmt in [
            "SHOW TABLES",
            "SHOW TABLES FROM staging",
            "SHOW TABLES FROM information_schema",
            "SHOW COLUMNS FROM users",
            "SHOW INDEX IN users IN staging",
            "SHOW TABLES FROM staging WHERE Tables_in_staging IN ('a', 'b')",
            "SHOW CREATE TABLE users",
            "SHOW DATABASES",
            "SHOW BINLOG EVENTS IN 'binlog.000001' FROM 4 LIMIT 2",
            "EXPLAIN SELECT u.id FROM users u",
        ] {
            assert!(foreign(stmt).is_empty(), "{stmt}");
        }
        assert_eq!(foreign("SHOW TABLES FROM keys"), ["keys"]);
        assert_eq!(foreign("SHOW TABLES FROM `123`"), ["123"]);
        assert_eq!(
            foreign("SHOW TABLES WHERE Tables_in_staging IN (SELECT name FROM prod.t)"),
            ["prod"]
        );
    }

    #[test]
    fn columns_and_aliases_are_not_databases() {
        assert!(
            foreign("SELECT u.id, o.total FROM users u JOIN orders o ON u.id = o.uid").is_empty()
        );
        assert!(foreign("SELECT * FROM t GROUP BY t.a, t.b ORDER BY t.a, t.b").is_empty());
        assert!(foreign("UPDATE t SET t.a = 1, t.b = 2").is_empty());
        assert!(foreign("INSERT INTO t SELECT u.a, u.b FROM u").is_empty());
        assert!(
            foreign("INSERT INTO t (a) VALUES (1) ON DUPLICATE KEY UPDATE t.a = 1, t.b = 2")
                .is_empty()
        );
        assert!(foreign("SELECT 1.5, x.y FROM t").is_empty());
    }

    #[test]
    fn strings_and_comments_are_ignored() {
        assert!(foreign("SELECT 'FROM prod.users' FROM t").is_empty());
        assert!(foreign("SELECT \"FROM prod.users\" FROM t").is_empty());
        assert!(foreign("SELECT * FROM t -- FROM prod.users").is_empty());
        assert!(foreign("SELECT * FROM t # FROM prod.users").is_empty());
        assert!(foreign("SELECT * FROM t /* FROM prod.users */").is_empty());
    }

    #[test]
    fn same_database_and_shared_schemas_are_not_foreign() {
        assert!(foreign("SELECT * FROM staging.users").is_empty());
        assert!(foreign("SELECT * FROM `Staging`.users").is_empty());
        assert!(foreign("SELECT * FROM information_schema.tables").is_empty());
        assert!(foreign("SELECT * FROM performance_schema.threads").is_empty());
        assert!(foreign("SELECT * FROM sys.version").is_empty());
        assert_eq!(foreign("SELECT * FROM mysql.user"), ["mysql"]);
    }

    fn clickhouse(stmt: &str) -> Vec<String> {
        foreign_databases(stmt, SqlDialect::Clickhouse, "staging")
    }

    #[test]
    fn clickhouse_names_its_databases_in_both_quote_styles() {
        assert_eq!(clickhouse("SELECT * FROM prod.events"), ["prod"]);
        assert_eq!(clickhouse("SELECT * FROM `prod`.events"), ["prod"]);
        assert_eq!(clickhouse("SELECT * FROM \"prod\".\"events\""), ["prod"]);
        assert_eq!(clickhouse("SELECT * FROM \"we\"\"ird\".t"), ["we\"ird"]);
        assert_eq!(
            clickhouse("SELECT * FROM t ANY LEFT JOIN prod.u USING id"),
            ["prod"]
        );
        assert_eq!(
            clickhouse("SELECT * FROM t GLOBAL JOIN prod.u ON 1"),
            ["prod"]
        );
        assert_eq!(clickhouse("SELECT 1 FROM t WHERE x IN prod.ids"), ["prod"]);
        assert_eq!(clickhouse("DESCRIBE prod.t"), ["prod"]);
        assert_eq!(clickhouse("DESC TABLE prod.t"), ["prod"]);
        assert_eq!(clickhouse("EXISTS prod.t"), ["prod"]);
        assert_eq!(clickhouse("SHOW CREATE TABLE prod.t"), ["prod"]);
        assert_eq!(clickhouse("USE prod"), ["prod"]);
        assert_eq!(
            clickhouse("SELECT * FROM t WHERE id IN (SELECT id FROM prod.u)"),
            ["prod"]
        );
    }

    #[test]
    fn clickhouse_metadata_statements_name_a_database_without_a_dot() {
        for stmt in [
            "SHOW TABLES FROM prod",
            "SHOW FULL TABLES IN \"prod\" LIKE '%'",
            "SHOW DICTIONARIES FROM prod",
            "SHOW COLUMNS FROM t FROM prod",
            "SHOW INDICES IN t IN prod",
            "SHOW CREATE DATABASE prod",
            "SHOW DATABASE prod",
            "SHOW CREATE prod.t",
            "SHOW TABLE prod.t",
            "SHOW CREATE VIEW prod.v",
            "SHOW DICTIONARY prod.d",
            "SHOW ROW POLICIES ON prod.t",
            "EXISTS DATABASE prod",
            "EXISTS DICTIONARY prod.d",
            "EXISTS VIEW `prod`.v",
        ] {
            assert_eq!(clickhouse(stmt), ["prod"], "{stmt}");
        }
        for stmt in [
            "SHOW TABLES FROM staging",
            "SHOW TABLES FROM system",
            "SHOW COLUMNS FROM events",
            "SHOW CREATE DATABASE staging",
            "EXISTS DATABASE staging",
            "EXISTS DICTIONARY d",
        ] {
            assert!(clickhouse(stmt).is_empty(), "{stmt}");
        }
        assert_eq!(clickhouse("SHOW TABLES FROM Staging"), ["Staging"]);
    }

    #[test]
    fn clickhouse_database_names_are_case_sensitive() {
        assert_eq!(clickhouse("SELECT * FROM Staging.t"), ["Staging"]);
        assert!(clickhouse("SELECT * FROM staging.t").is_empty());
        assert_eq!(clickhouse("SELECT * FROM SYSTEM.tables"), ["SYSTEM"]);
    }

    #[test]
    fn clickhouse_metadata_columns_and_escapes() {
        assert!(clickhouse("SELECT * FROM system.query_log").is_empty());
        assert!(clickhouse("SELECT * FROM INFORMATION_SCHEMA.TABLES").is_empty());
        assert!(clickhouse("SELECT * FROM information_schema.tables").is_empty());
        assert!(clickhouse("SELECT n FROM t ARRAY JOIN t.nested AS n, t.other AS o").is_empty());
        assert!(clickhouse("SELECT * FROM t LEFT ARRAY JOIN t.arr AS a").is_empty());
        assert!(clickhouse("SELECT * FROM t PREWHERE t.a = 1 AND t.b = 2").is_empty());
        assert!(clickhouse("SELECT * FROM t LIMIT 1 BY t.a, t.b").is_empty());
        assert!(clickhouse("SELECT a FROM t ORDER BY a DESC, t.b").is_empty());
        assert!(clickhouse("SELECT * FROM t # FROM prod.users").is_empty());
        assert!(clickhouse("SELECT 'FROM prod.users' FROM t").is_empty());
        // `\x73` is `s` to the server; the gate does not decode it, so the name stays foreign.
        assert_eq!(clickhouse("SELECT * FROM `\\x73taging`.t").len(), 1);
    }

    fn trino(stmt: &str) -> Vec<String> {
        foreign_namespaces(stmt, "memory", Some("default"))
    }

    #[test]
    fn trino_names_resolve_against_the_profiles_catalog_and_schema() {
        for (stmt, want) in [
            ("SELECT * FROM tpch.tiny.nation", "tpch"),
            ("SELECT * FROM \"tpch\".\"tiny\".nation", "tpch"),
            ("SELECT * FROM memory.prod.t", "memory.prod"),
            ("SELECT * FROM prod.t", "memory.prod"),
            (
                "SELECT * FROM t JOIN hive.web.page_views p ON t.id = p.id",
                "hive",
            ),
            ("SELECT * FROM t, prod.u", "memory.prod"),
            (
                "SELECT * FROM t WHERE id IN (SELECT id FROM tpch.tiny.nation)",
                "tpch",
            ),
            (
                "WITH x AS (SELECT * FROM prod.t) SELECT * FROM x",
                "memory.prod",
            ),
            ("EXPLAIN SELECT * FROM tpch.tiny.nation", "tpch"),
            ("DESCRIBE tpch.tiny.nation", "tpch"),
            ("DESC prod.t", "memory.prod"),
            ("TABLE tpch.tiny.nation", "tpch"),
            ("USE tpch.tiny", "tpch"),
            ("USE prod", "memory.prod"),
            ("INSERT INTO tpch.tiny.t VALUES (1)", "tpch"),
            (
                "CALL hive.system.sync_partition_metadata('s', 't', 'ADD')",
                "hive",
            ),
            ("SELECT * FROM a.b.c.d", "a.b.c.d"),
        ] {
            assert_eq!(trino(stmt), [want], "{stmt}");
        }
    }

    #[test]
    fn trino_metadata_statements_name_catalogs_and_schemas_without_a_table() {
        for (stmt, want) in [
            ("SHOW SCHEMAS FROM tpch", "tpch"),
            ("SHOW SCHEMAS IN \"tpch\" LIKE 't%'", "tpch"),
            ("SHOW TABLES FROM prod", "memory.prod"),
            ("SHOW TABLES IN tpch.tiny", "tpch"),
            ("SHOW TABLES FROM memory.prod LIKE 'x'", "memory.prod"),
            ("SHOW FUNCTIONS FROM hive.udf", "hive"),
            ("SHOW COLUMNS FROM tpch.tiny.nation", "tpch"),
            ("SHOW COLUMNS IN prod.t", "memory.prod"),
            ("SHOW CREATE TABLE tpch.tiny.nation", "tpch"),
            ("SHOW CREATE MATERIALIZED VIEW prod.mv", "memory.prod"),
            ("SHOW CREATE SCHEMA tpch.tiny", "tpch"),
            ("SHOW CREATE SCHEMA prod", "memory.prod"),
            ("SHOW STATS FOR tpch.tiny.nation", "tpch"),
            ("SHOW STATS FOR (SELECT * FROM tpch.tiny.nation)", "tpch"),
            ("SHOW GRANTS ON TABLE prod.t", "memory.prod"),
            ("SHOW GRANTS ON SCHEMA prod", "memory.prod"),
            ("SHOW ROLES FROM hive", "hive"),
            ("SHOW ROLE GRANTS IN hive", "hive"),
            ("SHOW BRANCHES FROM TABLE iceberg.s.t", "iceberg"),
        ] {
            assert_eq!(trino(stmt), [want], "{stmt}");
        }
    }

    #[test]
    fn trino_reads_in_the_profiles_schema_stay_local() {
        for stmt in [
            "SELECT * FROM t",
            "SELECT * FROM default.t",
            "SELECT * FROM memory.default.t",
            "SELECT * FROM MEMORY.\"Default\".T",
            "SELECT t.a, s.t.b FROM t JOIN u ON t.id = u.id",
            "SELECT * FROM information_schema.tables",
            "SELECT * FROM memory.information_schema.columns",
            "SELECT * FROM system.runtime.queries",
            "SELECT * FROM \"system\".metadata.catalogs",
            "SELECT * FROM UNNEST(ARRAY[1]) AS u(x)",
            "SELECT 'FROM tpch.tiny.nation' FROM t -- FROM hive.x.y",
            "SHOW CATALOGS",
            "SHOW SCHEMAS",
            "SHOW SCHEMAS FROM memory",
            "SHOW TABLES",
            "SHOW TABLES FROM default",
            "SHOW TABLES FROM memory.default LIKE 'x'",
            "SHOW COLUMNS FROM t",
            "SHOW CREATE TABLE default.t",
            "SHOW SESSION LIKE 'query%'",
            "SHOW FUNCTIONS",
            "DESCRIBE t",
            "DESCRIBE OUTPUT q",
            "USE default",
            "USE memory.default",
        ] {
            assert!(trino(stmt).is_empty(), "{stmt}: {:?}", trino(stmt));
        }
    }

    #[test]
    fn trino_without_a_profile_schema_only_checks_the_catalog() {
        let any_schema = |s: &str| foreign_namespaces(s, "memory", None);
        assert!(any_schema("SELECT * FROM prod.t").is_empty());
        assert!(any_schema("SHOW TABLES FROM prod").is_empty());
        assert_eq!(any_schema("SELECT * FROM tpch.tiny.nation"), ["tpch"]);
        assert_eq!(any_schema("SHOW SCHEMAS FROM tpch"), ["tpch"]);
    }

    #[test]
    fn other_dialects_never_leave_their_database() {
        let pg = foreign_databases("SELECT * FROM prod.users", SqlDialect::Postgres, "staging");
        assert!(pg.is_empty(), "in Postgres `prod` is a schema");
        let lite = foreign_databases("SELECT * FROM aux.t", SqlDialect::Sqlite, "main");
        assert!(lite.is_empty());
    }
}
