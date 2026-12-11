use std::ops::Range;

use datagrep_api::LanguageId;

use crate::directives::{extract_directive_lines, parse_directives};
use crate::{EditContext, Language, StatementClass, StatementSpan, Token, TokenKind};

const DIRECTIVE_MARKER: &str = "--";

// Server-wide schema metadata; system_auth (role hashes) and system_traces (query text) are not shared.
const SHARED_KEYSPACES: &[&str] = &[
    "system",
    "system_schema",
    "system_views",
    "system_virtual_schema",
];

// None of these is valid inside a SELECT, so seeing one there means the statement is not what it looks like.
const NEVER_IN_A_READ: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "BATCH", "APPLY", "BEGIN", "TRUNCATE", "CREATE", "ALTER", "DROP",
    "GRANT", "REVOKE", "USE", "USING", "IF", "INTO",
];

// Keywords a `(` may follow without being a function call.
const BEFORE_PAREN: &[&str] = &["SELECT", "WHERE", "AND", "IN", "DISTINCT", "JSON"];

// Native CQL functions, none of which writes; any other call (a UDF or UDA) is unproven.
const PURE_FUNCTIONS: &[&str] = &[
    "token",
    "ttl",
    "writetime",
    "maxwritetime",
    "count",
    "min",
    "max",
    "sum",
    "avg",
    "cast",
    "tojson",
    "now",
    "uuid",
    "currenttimestamp",
    "currentdate",
    "currenttime",
    "currenttimeuuid",
    "mintimeuuid",
    "maxtimeuuid",
    "dateof",
    "unixtimestampof",
    "todate",
    "totimestamp",
    "tounixtimestamp",
    "floor",
    "abs",
    "exp",
    "log",
    "log10",
    "round",
    "collection_count",
    "collection_min",
    "collection_max",
    "collection_sum",
    "collection_avg",
    "map_keys",
    "map_values",
    "mask_null",
    "mask_default",
    "mask_replace",
    "mask_inner",
    "mask_outer",
    "mask_hash",
    "similarity_cosine",
    "similarity_euclidean",
    "similarity_dot_product",
];

// Words after DESCRIBE that name what to describe rather than a keyspace.
const DESCRIBE_KINDS: &[&str] = &[
    "KEYSPACE",
    "KEYSPACES",
    "TABLE",
    "TABLES",
    "COLUMNFAMILY",
    "TYPE",
    "TYPES",
    "FUNCTION",
    "FUNCTIONS",
    "AGGREGATE",
    "AGGREGATES",
    "INDEX",
    "MATERIALIZED",
    "VIEW",
    "CLUSTER",
    "SCHEMA",
    "FULL",
    "ONLY",
];

// Each is followed by an object name that may carry a keyspace, as in `FROM ks.t` or `INDEX ON ks.t`.
const OBJECT_NEXT: &[&str] = &[
    "FROM",
    "INTO",
    "UPDATE",
    "TABLE",
    "COLUMNFAMILY",
    "TRUNCATE",
    "ON",
    "VIEW",
    "TYPE",
    "FUNCTION",
    "AGGREGATE",
    "INDEX",
    "TRIGGER",
];

const KEYWORDS: &[&str] = &[
    "SELECT",
    "DISTINCT",
    "JSON",
    "FROM",
    "WHERE",
    "AND",
    "IN",
    "CONTAINS",
    "KEY",
    "GROUP",
    "BY",
    "ORDER",
    "ASC",
    "DESC",
    "LIMIT",
    "PER",
    "PARTITION",
    "ALLOW",
    "FILTERING",
    "AS",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "USING",
    "TIMESTAMP",
    "TTL",
    "IF",
    "NOT",
    "EXISTS",
    "BEGIN",
    "UNLOGGED",
    "COUNTER",
    "BATCH",
    "APPLY",
    "TRUNCATE",
    "CREATE",
    "ALTER",
    "DROP",
    "KEYSPACE",
    "TABLE",
    "TYPE",
    "INDEX",
    "MATERIALIZED",
    "VIEW",
    "FUNCTION",
    "AGGREGATE",
    "TRIGGER",
    "WITH",
    "PRIMARY",
    "GRANT",
    "REVOKE",
    "LIST",
    "ROLE",
    "USER",
    "USE",
    "DESCRIBE",
    "NULL",
    "TRUE",
    "FALSE",
];

#[derive(Debug)]
pub struct CqlLanguage;

pub static CQL: CqlLanguage = CqlLanguage;

impl Language for CqlLanguage {
    fn id(&self) -> LanguageId {
        LanguageId::Cql
    }

    fn split(&self, src: &str) -> Vec<StatementSpan> {
        split(src)
    }

    fn classify(&self, stmt: &str) -> StatementClass {
        classify(stmt)
    }

    fn context_at(&self, src: &str, byte_offset: usize) -> EditContext {
        context_at(src, byte_offset)
    }

    fn highlight(&self, src: &str) -> Vec<Token> {
        highlight(src)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Number,
    // '...' and $$...$$ constants.
    Str,
    // "..." names, case-sensitive.
    Quoted,
    Comment,
    Punct(u8),
}

#[derive(Debug, Clone)]
struct Lexeme {
    range: Range<usize>,
    kind: Kind,
}

// Mirrors the server's lexer: no backslash escapes, `--` and `//` line comments, block comments do not nest.
fn lex(src: &str) -> Vec<Lexeme> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        let start = i;
        let kind = match b {
            b'\'' | b'"' => {
                i = scan_quoted(bytes, i, b);
                if b == b'\'' {
                    Kind::Str
                } else {
                    Kind::Quoted
                }
            }
            b'$' if bytes.get(i + 1) == Some(&b'$') => {
                i = find(bytes, i + 2, b"$$").map_or(len, |end| end + 2);
                Kind::Str
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i = line_end(bytes, i);
                Kind::Comment
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = line_end(bytes, i);
                Kind::Comment
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = find(bytes, i + 2, b"*/").map_or(len, |end| end + 2);
                Kind::Comment
            }
            b if b.is_ascii_alphabetic() => {
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                Kind::Word
            }
            // Letters after digits start a new word, so `5update` cannot hide a keyword.
            b if b.is_ascii_digit() => {
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                Kind::Number
            }
            b if b.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            b => {
                i += 1;
                while i < len && !src.is_char_boundary(i) {
                    i += 1;
                }
                Kind::Punct(b)
            }
        };
        out.push(Lexeme {
            range: start..i,
            kind,
        });
    }
    out
}

fn scan_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    i
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

fn line_end(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .position(|&b| b == b'\n' || b == b'\r')
        .map_or(bytes.len(), |p| start + p)
}

// Comments dropped; what the server parses.
fn code(src: &str) -> Vec<Lexeme> {
    lex(src)
        .into_iter()
        .filter(|l| l.kind != Kind::Comment)
        .collect()
}

fn word<'s>(src: &'s str, l: &Lexeme) -> Option<&'s str> {
    (l.kind == Kind::Word).then(|| &src[l.range.clone()])
}

fn is_word(src: &str, l: Option<&Lexeme>, set: &[&str]) -> bool {
    l.and_then(|l| word(src, l))
        .is_some_and(|w| set.iter().any(|k| w.eq_ignore_ascii_case(k)))
}

fn is_punct(l: Option<&Lexeme>, c: u8) -> bool {
    l.is_some_and(|l| l.kind == Kind::Punct(c))
}

// The name as the server resolves it: unquoted names fold to lower case, quoted ones are exact.
fn name(src: &str, l: Option<&Lexeme>) -> Option<String> {
    let l = l?;
    let text = &src[l.range.clone()];
    match l.kind {
        Kind::Word => Some(text.to_ascii_lowercase()),
        Kind::Quoted if text.len() >= 2 && text.ends_with('"') => {
            Some(text[1..text.len() - 1].replace("\"\"", "\""))
        }
        _ => None,
    }
}

pub fn split(src: &str) -> Vec<StatementSpan> {
    let lexemes = lex(src);
    let mut spans = Vec::new();
    let mut start = 0usize;
    let mut first: Option<&str> = None;
    let mut applied = false;
    let mut prev: Option<&str> = None;
    for l in &lexemes {
        match l.kind {
            Kind::Comment => continue,
            // A batch holds `;`-terminated statements until APPLY BATCH.
            Kind::Punct(b';')
                if !(first.is_some_and(|f| f.eq_ignore_ascii_case("BEGIN")) && !applied) =>
            {
                emit(&mut spans, src, &lexemes, start, l.range.start);
                start = l.range.end;
                first = None;
                applied = false;
                prev = None;
                continue;
            }
            _ => {}
        }
        let w = word(src, l);
        if first.is_none() {
            first = Some(w.unwrap_or(""));
        }
        if let (Some(p), Some(w)) = (prev, w) {
            applied |= p.eq_ignore_ascii_case("APPLY") && w.eq_ignore_ascii_case("BATCH");
        }
        prev = w;
    }
    emit(&mut spans, src, &lexemes, start, src.len());
    spans
}

fn emit(spans: &mut Vec<StatementSpan>, src: &str, lexemes: &[Lexeme], start: usize, end: usize) {
    // Only comments is no statement, and would otherwise be gated as an unprovable one.
    let Some(content) = lexemes
        .iter()
        .find(|l| l.range.start >= start && l.range.start < end && l.kind != Kind::Comment)
        .map(|l| l.range.start)
    else {
        return;
    };
    let lines = extract_directive_lines(src, content, DIRECTIVE_MARKER);
    spans.push(StatementSpan {
        range: start..end,
        directives: parse_directives(&lines),
    });
}

pub fn classify(stmt: &str) -> StatementClass {
    use StatementClass::*;
    let toks = code(stmt);
    let Some(first) = toks.first().and_then(|l| word(stmt, l)) else {
        return Unknown;
    };
    let first = first.to_ascii_uppercase();
    match first.as_str() {
        "SELECT" => select_class(stmt, &toks),
        "DESCRIBE" | "DESC" if !has_inner_semicolon(&toks) => Read,
        "INSERT" | "UPDATE" | "DELETE" | "BEGIN" => Write,
        "CREATE" | "ALTER" | "DROP" | "TRUNCATE" => Ddl,
        "GRANT" | "REVOKE" | "LIST" | "USE" => Admin,
        _ => Unknown,
    }
}

// A SELECT is a read only when every call in it is a native function and no write clause appears.
fn select_class(src: &str, toks: &[Lexeme]) -> StatementClass {
    if has_inner_semicolon(toks) {
        return StatementClass::Unknown;
    }
    for (i, l) in toks.iter().enumerate() {
        if is_word(src, Some(l), NEVER_IN_A_READ) {
            return StatementClass::Unknown;
        }
        if !is_punct(toks.get(i + 1), b'(') {
            continue;
        }
        let qualified = is_punct(i.checked_sub(1).and_then(|p| toks.get(p)), b'.');
        let vetted = match word(src, l) {
            Some(w) if !qualified => {
                is_word(src, Some(l), BEFORE_PAREN)
                    || PURE_FUNCTIONS.iter().any(|f| w.eq_ignore_ascii_case(f))
                    || is_blob_conversion(w)
            }
            _ => matches!(l.kind, Kind::Punct(_)),
        };
        if !vetted {
            return StatementClass::Unknown;
        }
    }
    StatementClass::Read
}

// blobAsInt, intAsBlob and the like convert a value and touch nothing.
fn is_blob_conversion(w: &str) -> bool {
    let w = w.to_ascii_lowercase();
    w.starts_with("blobas") || w.ends_with("asblob")
}

fn has_inner_semicolon(toks: &[Lexeme]) -> bool {
    toks.iter()
        .position(|l| l.kind == Kind::Punct(b';'))
        .is_some_and(|p| p + 1 < toks.len())
}

// Keyspaces other than `current` a statement names; shared system keyspaces are left out.
pub fn foreign_keyspaces(stmt: &str, current: &str) -> Vec<String> {
    let mut out: Vec<String> = keyspaces(stmt)
        .into_iter()
        .filter(|ks| ks != current && !SHARED_KEYSPACES.contains(&ks.as_str()))
        .collect();
    out.dedup();
    out
}

fn keyspaces(src: &str) -> Vec<String> {
    let toks = code(src);
    let at = |i: usize| toks.get(i);
    let mut out = Vec::new();
    let describe = is_word(src, at(0), &["DESCRIBE", "DESC"]);
    if is_word(src, at(0), &["USE"]) {
        out.extend(name(src, at(1)));
    }
    // `DESCRIBE x` names a keyspace or a table, so an unqualified x is held to the keyspace rule.
    if describe && !is_word(src, at(1), DESCRIBE_KINDS) && !is_punct(at(2), b'.') {
        out.extend(name(src, at(1)));
    }
    for i in 0..toks.len() {
        let qualified = |j: usize| is_punct(at(j + 1), b'.') && name(src, at(j + 2)).is_some();
        let object_keyword = is_word(src, at(i), OBJECT_NEXT) || (i == 0 && describe);
        if object_keyword || is_word(src, at(i), &["KEYSPACE"]) {
            let mut j = i + 1;
            while is_word(src, at(j), &["IF", "NOT", "EXISTS", "MATERIALIZED", "VIEW"]) {
                j += 1;
            }
            if is_word(src, at(i), &["KEYSPACE"]) || qualified(j) {
                out.extend(name(src, at(j)));
            }
        }
        // `ks.f(...)` calls a function that lives in ks.
        if qualified(i) && is_punct(at(i + 3), b'(') {
            out.extend(name(src, at(i)));
        }
    }
    out
}

fn context_at(src: &str, offset: usize) -> EditContext {
    let containing = lex(src)
        .into_iter()
        .find(|l| l.range.start <= offset && offset < l.range.end);
    match containing.map(|l| l.kind) {
        Some(Kind::Comment) => EditContext::Comment,
        Some(Kind::Str | Kind::Quoted) => EditContext::StringLiteral,
        _ => {
            let bytes = src.as_bytes();
            let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
            let before = offset.checked_sub(1).and_then(|p| bytes.get(p)).copied();
            if before.is_some_and(ident) || bytes.get(offset).copied().is_some_and(ident) {
                EditContext::Identifier
            } else {
                EditContext::Statement
            }
        }
    }
}

fn highlight(src: &str) -> Vec<Token> {
    lex(src)
        .into_iter()
        .map(|l| {
            let kind = match l.kind {
                Kind::Word if is_word(src, Some(&l), KEYWORDS) => TokenKind::Keyword,
                Kind::Word | Kind::Quoted => TokenKind::Ident,
                Kind::Number => TokenKind::Number,
                Kind::Str => TokenKind::String,
                Kind::Comment => TokenKind::Comment,
                Kind::Punct(b'=' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'%') => {
                    TokenKind::Operator
                }
                Kind::Punct(_) => TokenKind::Punct,
            };
            Token {
                range: l.range,
                kind,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use StatementClass::*;

    fn texts(src: &str) -> Vec<&str> {
        split(src).iter().map(|s| s.text(src).trim()).collect()
    }

    #[test]
    fn plain_selects_are_reads() {
        for stmt in [
            "SELECT * FROM users",
            "select id, name from ks.users where id = ? limit 10",
            "SELECT JSON * FROM t",
            "SELECT DISTINCT pk FROM t",
            "SELECT count(*) FROM t WHERE pk IN (1, 2) ALLOW FILTERING",
            "SELECT token(pk), ttl(v), writetime(v) FROM t WHERE token(pk) > token(5)",
            "SELECT CAST(v AS text), toJson(m), blobAsInt(b), intAsBlob(1) FROM t",
            "SELECT * FROM t WHERE (a, b) > (1, 2) AND c = 'it''s'",
            "SELECT * FROM t PER PARTITION LIMIT 1",
            "SELECT * FROM t WHERE id = 123e4567-e89b-12d3-a456-426614174000 AND d < 1h30m",
            "SELECT \"Mixed\", \"select\" FROM \"Ks\".\"T\"",
            "-- @limit 10\nSELECT * FROM t",
            "SELECT * FROM t // trailing note",
            "SELECT $$ DELETE FROM t $$ FROM t",
            "DESCRIBE KEYSPACES",
            "DESC TABLE t",
        ] {
            assert_eq!(classify(stmt), Read, "{stmt}");
        }
    }

    #[test]
    fn writes_ddl_and_admin_are_never_reads() {
        for (stmt, want) in [
            ("INSERT INTO t (k) VALUES (1)", Write),
            ("INSERT INTO t (k) VALUES (1) IF NOT EXISTS", Write),
            ("INSERT INTO t (k) VALUES (1) USING TIMESTAMP 1 AND TTL 5", Write),
            ("UPDATE t SET v = 1 WHERE k = 1 IF v = 0", Write),
            ("DELETE FROM t WHERE k = 1", Write),
            (
                "BEGIN BATCH INSERT INTO t (k) VALUES (1); DELETE FROM t WHERE k = 2; APPLY BATCH",
                Write,
            ),
            ("BEGIN UNLOGGED BATCH UPDATE t SET v = 1 WHERE k = 1; APPLY BATCH", Write),
            ("TRUNCATE t", Ddl),
            ("TRUNCATE TABLE ks.t", Ddl),
            ("CREATE TABLE t (k int PRIMARY KEY)", Ddl),
            (
                "CREATE MATERIALIZED VIEW mv AS SELECT * FROM t WHERE k IS NOT NULL PRIMARY KEY (k)",
                Ddl,
            ),
            (
                "CREATE FUNCTION f (x int) RETURNS NULL ON NULL INPUT RETURNS int LANGUAGE java AS 'return x;'",
                Ddl,
            ),
            (
                "CREATE AGGREGATE a (int) SFUNC f STYPE int INITCOND 0",
                Ddl,
            ),
            ("ALTER TABLE t ADD v int", Ddl),
            ("DROP KEYSPACE ks", Ddl),
            ("GRANT SELECT ON KEYSPACE ks TO r", Admin),
            ("REVOKE MODIFY ON ALL KEYSPACES FROM r", Admin),
            ("LIST ROLES", Admin),
            ("USE ks", Admin),
            ("APPLY BATCH", Unknown),
            ("CALL something()", Unknown),
            ("", Unknown),
            ("(SELECT 1)", Unknown),
        ] {
            assert_eq!(classify(stmt), want, "{stmt}");
        }
    }

    #[test]
    fn a_select_cannot_carry_a_write_or_an_unvetted_call() {
        for stmt in [
            "SELECT * FROM t USING TIMESTAMP 5",
            "SELECT * FROM t IF EXISTS",
            "SELECT my_udf(v) FROM t",
            "SELECT \"MyUdf\"(v) FROM t",
            "SELECT ks.f(v) FROM t",
            "SELECT my_uda(v) FROM t",
            "SELECT * FROM t; DELETE FROM t WHERE k = 1",
            "SELECT * FROM t; SELECT * FROM u",
            "SELECT * FROM t WHERE k = 5update",
            "SELECT * FROM t /* /* */ ; DELETE FROM t WHERE k = 1 -- */",
            "SELECT * FROM t WHERE k = 1 -- x\nAND v = 1; DROP TABLE t",
        ] {
            assert_ne!(classify(stmt), Read, "{stmt}");
        }
    }

    #[test]
    fn the_lexer_follows_the_servers_quoting() {
        // A backslash does not escape: the string ends at the second quote.
        assert_ne!(
            classify(r"SELECT * FROM t WHERE k = 'a\' ; DROP TABLE t; --'"),
            Read
        );
        // A doubled quote escapes, so all of this is one string.
        assert_eq!(
            classify("SELECT * FROM t WHERE k = 'a'' ; DELETE FROM t; --'"),
            Read
        );
        // `--` inside a string is not a comment.
        assert_eq!(classify("SELECT * FROM t WHERE k = '--' AND v = 1"), Read);
        // Block comments do not nest, so the first `*/` closes it.
        assert_ne!(
            classify("SELECT * FROM t /* /* */ USING TIMESTAMP 1 /* */"),
            Read
        );
    }

    #[test]
    fn a_batch_is_one_statement_and_other_semicolons_split() {
        let src = "SELECT * FROM t;\nBEGIN BATCH\n  INSERT INTO t (k) VALUES (1);\n  INSERT INTO t (k) VALUES (';');\nAPPLY BATCH;\nSELECT 1 FROM u";
        assert_eq!(
            texts(src),
            [
                "SELECT * FROM t",
                "BEGIN BATCH\n  INSERT INTO t (k) VALUES (1);\n  INSERT INTO t (k) VALUES (';');\nAPPLY BATCH",
                "SELECT 1 FROM u",
            ]
        );
        assert_eq!(texts("SELECT 1 FROM t; -- c;\n; ;"), ["SELECT 1 FROM t"]);
    }

    #[test]
    fn directives_attach_to_the_statement_below_them() {
        let src = "-- @limit 5\nSELECT * FROM t;\n-- @timeout 2s\nSELECT * FROM u";
        let spans = split(src);
        assert_eq!(spans[0].directives.as_ref().unwrap().limit, Some(5));
        assert_eq!(
            spans[1].directives.as_ref().unwrap().timeout,
            Some(std::time::Duration::from_secs(2))
        );
    }

    #[test]
    fn foreign_keyspaces_are_the_ones_named_outside_the_profiles() {
        for (stmt, want) in [
            ("SELECT * FROM other.t", vec!["other"]),
            ("SELECT * FROM app.t", vec![]),
            ("SELECT * FROM t", vec![]),
            ("SELECT * FROM OTHER.t", vec!["other"]),
            ("SELECT * FROM \"App\".t", vec!["App"]),
            ("SELECT * FROM \"app\".t", vec![]),
            ("SELECT * FROM other . t", vec!["other"]),
            ("SELECT * FROM /* c */ other.t", vec!["other"]),
            ("SELECT addr.city FROM t", vec![]),
            ("SELECT other.f(v) FROM t", vec!["other"]),
            ("SELECT * FROM system.local", vec![]),
            ("SELECT * FROM system_schema.tables", vec![]),
            ("SELECT * FROM system_auth.roles", vec!["system_auth"]),
            (
                "SELECT * FROM system_traces.sessions",
                vec!["system_traces"],
            ),
            ("USE other", vec!["other"]),
            ("USE app", vec![]),
            ("DESCRIBE KEYSPACE other", vec!["other"]),
            ("DESCRIBE TABLE other.t", vec!["other"]),
            ("DESCRIBE other.t", vec!["other"]),
            ("DESCRIBE other", vec!["other"]),
            ("DESCRIBE MATERIALIZED VIEW other.v", vec!["other"]),
            ("DESCRIBE TABLES", vec![]),
            ("INSERT INTO other.t (k) VALUES (1)", vec!["other"]),
            ("UPDATE other.t SET v = 1 WHERE k = 1", vec!["other"]),
            ("TRUNCATE other.t", vec!["other"]),
            (
                "CREATE TABLE IF NOT EXISTS other.t (k int PRIMARY KEY)",
                vec!["other"],
            ),
            ("CREATE INDEX i ON other.t (v)", vec!["other"]),
            ("DROP KEYSPACE IF EXISTS other", vec!["other"]),
            ("GRANT SELECT ON KEYSPACE other TO r", vec!["other"]),
            ("SELECT * FROM t WHERE k = 'other.t'", vec![]),
        ] {
            assert_eq!(foreign_keyspaces(stmt, "app"), want, "{stmt}");
        }
    }

    #[test]
    fn context_and_highlight_follow_the_lexer() {
        let src = "SELECT v FROM t WHERE k = 'x' -- note";
        assert_eq!(
            context_at(src, src.find("'x'").unwrap() + 1),
            EditContext::StringLiteral
        );
        assert_eq!(
            context_at(src, src.find("note").unwrap()),
            EditContext::Comment
        );
        assert_eq!(context_at(src, 1), EditContext::Identifier);
        let kinds: Vec<TokenKind> = highlight("SELECT v FROM t")
            .iter()
            .map(|t| t.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                TokenKind::Keyword,
                TokenKind::Ident,
                TokenKind::Keyword,
                TokenKind::Ident
            ]
        );
    }
}
