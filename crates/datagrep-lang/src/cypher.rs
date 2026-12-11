use std::ops::Range;

use datagrep_api::LanguageId;

use crate::directives::{extract_directive_lines, parse_directives};
use crate::{EditContext, Language, StatementClass, StatementSpan, Token, TokenKind};

const DIRECTIVE_MARKER: &str = "//";

// Clauses that change the graph; anywhere outside a name, the statement is no read.
const WRITES: &[&str] = &[
    "CREATE", "MERGE", "SET", "DELETE", "DETACH", "NODETACH", "REMOVE", "FOREACH", "INSERT",
];

// Administration, file and URL loading, batching and profiling: never part of a proven read.
const UNPROVEN: &[&str] = &[
    "LOAD",
    "DROP",
    "ALTER",
    "RENAME",
    "GRANT",
    "DENY",
    "REVOKE",
    "SHOW",
    "START",
    "STOP",
    "TERMINATE",
    "ENABLE",
    "DEALLOCATE",
    "REALLOCATE",
    "TRANSACTIONS",
    "PERIODIC",
    "COMMIT",
    "PROFILE",
    "EXPLAIN",
    "CYPHER",
];

const READ_STARTS: &[&str] = &[
    "MATCH", "OPTIONAL", "WITH", "UNWIND", "RETURN", "CALL", "USE",
];

// Procedures that only read metadata; every other procedure is unproven.
const READ_PROCEDURES: &[&str] = &[
    "db.labels",
    "db.relationshipTypes",
    "db.propertyKeys",
    "db.schema.visualization",
    "db.schema.nodeTypeProperties",
    "db.schema.relTypeProperties",
    "db.info",
    "db.ping",
    "dbms.components",
];

// Built-in namespaced functions; any other qualified call is a user-defined function.
const BUILTIN_QUALIFIED: &[&str] = &[
    "date.realtime",
    "date.statement",
    "date.transaction",
    "date.truncate",
    "datetime.fromepoch",
    "datetime.fromepochmillis",
    "datetime.realtime",
    "datetime.statement",
    "datetime.transaction",
    "datetime.truncate",
    "localdatetime.realtime",
    "localdatetime.statement",
    "localdatetime.transaction",
    "localdatetime.truncate",
    "localtime.realtime",
    "localtime.statement",
    "localtime.transaction",
    "localtime.truncate",
    "time.realtime",
    "time.statement",
    "time.transaction",
    "time.truncate",
    "duration.between",
    "duration.indays",
    "duration.inmonths",
    "duration.inseconds",
    "point.distance",
    "point.withinbbox",
    "vector.similarity.cosine",
    "vector.similarity.euclidean",
    "db.namefromelementid",
];

const KEYWORDS: &[&str] = &[
    "MATCH", "OPTIONAL", "WHERE", "RETURN", "WITH", "UNWIND", "AS", "ORDER", "BY", "ASC", "DESC",
    "SKIP", "LIMIT", "DISTINCT", "UNION", "ALL", "CALL", "YIELD", "USE", "AND", "OR", "XOR", "NOT",
    "IN", "IS", "NULL", "TRUE", "FALSE", "CASE", "WHEN", "THEN", "ELSE", "END", "EXISTS", "COUNT",
    "COLLECT", "STARTS", "ENDS", "CONTAINS", "EXPLAIN", "PROFILE", "CREATE", "MERGE", "SET",
    "DELETE", "DETACH", "REMOVE", "FOREACH", "ON", "LOAD", "CSV", "DROP", "SHOW",
];

#[derive(Debug)]
pub struct CypherLanguage;

pub static CYPHER: CypherLanguage = CypherLanguage;

impl Language for CypherLanguage {
    fn id(&self) -> LanguageId {
        LanguageId::Cypher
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
    Str,
    // `...` names, with doubled backticks inside.
    Quoted,
    Comment,
    Punct(u8),
}

#[derive(Debug, Clone)]
struct Lexeme {
    range: Range<usize>,
    kind: Kind,
}

// Mirrors the server's lexer: backslash escapes in both string quotes, `//` and non-nesting `/* */` comments.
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
                i = scan_string(bytes, i, b);
                Kind::Str
            }
            b'`' => {
                i = scan_backtick(bytes, i);
                Kind::Quoted
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = bytes[i..]
                    .iter()
                    .position(|&b| b == b'\n' || b == b'\r')
                    .map_or(len, |p| i + p);
                Kind::Comment
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = bytes[i + 2..]
                    .windows(2)
                    .position(|w| w == b"*/")
                    .map_or(len, |p| i + 2 + p + 2);
                Kind::Comment
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                Kind::Word
            }
            // Letters after digits start a new word, so `5delete` cannot hide a keyword.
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

fn scan_string(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn scan_backtick(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            if bytes.get(i + 1) == Some(&b'`') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

// Comments dropped; what the server parses.
fn code(src: &str) -> Vec<Lexeme> {
    lex(src)
        .into_iter()
        .filter(|l| l.kind != Kind::Comment)
        .collect()
}

fn word<'s>(src: &'s str, l: Option<&Lexeme>) -> Option<&'s str> {
    l.filter(|l| l.kind == Kind::Word)
        .map(|l| &src[l.range.clone()])
}

fn is_word(src: &str, l: Option<&Lexeme>, set: &[&str]) -> bool {
    word(src, l).is_some_and(|w| set.iter().any(|k| w.eq_ignore_ascii_case(k)))
}

fn is_punct(l: Option<&Lexeme>, c: u8) -> bool {
    l.is_some_and(|l| l.kind == Kind::Punct(c))
}

// A name part as the server reads it: a plain word, or a backticked name without its quotes.
fn part(src: &str, l: Option<&Lexeme>) -> Option<String> {
    let l = l?;
    let text = &src[l.range.clone()];
    match l.kind {
        Kind::Word => Some(text.to_string()),
        Kind::Quoted if text.len() >= 2 && text.ends_with('`') => {
            Some(text[1..text.len() - 1].replace("``", "`"))
        }
        _ => None,
    }
}

// `a.b.c` starting at `at`: the dotted name and the index just past it.
fn dotted(src: &str, toks: &[Lexeme], at: usize) -> Option<(String, usize)> {
    let mut name = part(src, toks.get(at))?;
    let mut i = at + 1;
    while is_punct(toks.get(i), b'.') {
        let Some(next) = part(src, toks.get(i + 1)) else {
            break;
        };
        name.push('.');
        name.push_str(&next);
        i += 2;
    }
    Some((name, i))
}

// A word right after `.`, `:` or `$` is a property, label, type or parameter name, not a keyword.
fn is_name_position(toks: &[Lexeme], i: usize) -> bool {
    i.checked_sub(1)
        .and_then(|p| toks.get(p))
        .is_some_and(|l| matches!(l.kind, Kind::Punct(b'.' | b':' | b'$')))
}

pub fn split(src: &str) -> Vec<StatementSpan> {
    let lexemes = lex(src);
    let mut spans = Vec::new();
    let mut start = 0usize;
    for l in &lexemes {
        if l.kind == Kind::Punct(b';') {
            emit(&mut spans, src, &lexemes, start, l.range.start);
            start = l.range.end;
        }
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
    let Some(first) = word(stmt, toks.first()) else {
        return Unknown;
    };
    let first = first.to_ascii_uppercase();
    let next = toks.get(1);
    match first.as_str() {
        // EXPLAIN plans without running, so any query is a read; admin commands stay unproven.
        "EXPLAIN" => match classify(&stmt[toks[0].range.end..]) {
            Read | Write => Read,
            other => other,
        },
        // PROFILE runs the query it measures.
        "PROFILE" => match classify(&stmt[toks[0].range.end..]) {
            Read => Unknown,
            other => other,
        },
        "CREATE" if is_punct(next, b'(') => scan(stmt, &toks),
        "CREATE" | "DROP"
            if is_word(
                stmt,
                next,
                &[
                    "INDEX",
                    "CONSTRAINT",
                    "RANGE",
                    "TEXT",
                    "POINT",
                    "LOOKUP",
                    "FULLTEXT",
                    "VECTOR",
                ],
            ) =>
        {
            Ddl
        }
        "CREATE" | "DROP" | "ALTER" | "RENAME" | "GRANT" | "DENY" | "REVOKE" | "SHOW" | "START"
        | "STOP" | "TERMINATE" | "ENABLE" | "DEALLOCATE" | "REALLOCATE" => Admin,
        f if READ_STARTS.contains(&f) || WRITES.contains(&f) => scan(stmt, &toks),
        _ => Unknown,
    }
}

// Read unless a write clause, an unproven keyword, or an unvetted procedure or function appears.
fn scan(src: &str, toks: &[Lexeme]) -> StatementClass {
    let inner_semicolon = toks
        .iter()
        .position(|l| l.kind == Kind::Punct(b';'))
        .is_some_and(|p| p + 1 < toks.len());
    if inner_semicolon {
        return StatementClass::Unknown;
    }
    let mut class = StatementClass::Read;
    let mut i = 0;
    while i < toks.len() {
        let l = &toks[i];
        let keyword = l.kind == Kind::Word && !is_name_position(toks, i);
        if keyword && is_word(src, Some(l), UNPROVEN) {
            return StatementClass::Unknown;
        }
        if keyword && is_word(src, Some(l), WRITES) {
            class = StatementClass::Write;
        }
        if keyword && is_word(src, Some(l), &["CALL"]) {
            // `CALL {` and `CALL (x) {` are subqueries, scanned like the rest.
            if is_punct(toks.get(i + 1), b'{') || is_punct(toks.get(i + 1), b'(') {
                i += 1;
                continue;
            }
            match dotted(src, toks, i + 1) {
                Some((name, end)) if READ_PROCEDURES.contains(&name.as_str()) => {
                    i = end;
                    continue;
                }
                _ => return StatementClass::Unknown,
            }
        }
        // Functions outside the root namespace are user-defined unless they are built-ins.
        if let Some((name, end)) = dotted(src, toks, i) {
            if name.contains('.') && is_punct(toks.get(end), b'(') {
                if !BUILTIN_QUALIFIED.contains(&name.to_ascii_lowercase().as_str()) {
                    return StatementClass::Unknown;
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    class
}

// Databases other than `current` a statement points `USE` at; with no current database every USE is foreign.
pub fn foreign_databases(stmt: &str, current: Option<&str>) -> Vec<String> {
    let toks = code(stmt);
    let mut out = Vec::new();
    for i in 0..toks.len() {
        if !is_word(stmt, toks.get(i), &["USE"]) || is_name_position(&toks, i) {
            continue;
        }
        if is_punct(toks.get(i + 1), b'$') {
            out.push("$".to_string());
            continue;
        }
        let Some((name, end)) = dotted(stmt, &toks, i + 1) else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        // `USE graph.byName(...)` and `USE a-b` name a graph this check cannot resolve.
        let resolved = toks.get(end).is_none_or(|l| l.kind == Kind::Word);
        if !resolved || current.is_none_or(|c| !c.eq_ignore_ascii_case(&name)) {
            out.push(name);
        }
    }
    out.dedup();
    out
}

fn context_at(src: &str, offset: usize) -> EditContext {
    let containing = lex(src)
        .into_iter()
        .find(|l| l.range.start <= offset && offset < l.range.end);
    match containing.map(|l| l.kind) {
        Some(Kind::Comment) => EditContext::Comment,
        Some(Kind::Str) => EditContext::StringLiteral,
        Some(Kind::Quoted) => EditContext::Identifier,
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
    let lexemes = lex(src);
    lexemes
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let kind = match l.kind {
                Kind::Word if is_word(src, Some(l), KEYWORDS) && !is_name_position(&lexemes, i) => {
                    TokenKind::Keyword
                }
                Kind::Word | Kind::Quoted => TokenKind::Ident,
                Kind::Number => TokenKind::Number,
                Kind::Str => TokenKind::String,
                Kind::Comment => TokenKind::Comment,
                Kind::Punct(b'=' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'%' | b'^') => {
                    TokenKind::Operator
                }
                Kind::Punct(_) => TokenKind::Punct,
            };
            Token {
                range: l.range.clone(),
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
    fn plain_reads_are_reads() {
        for stmt in [
            "MATCH (n) RETURN n",
            "match (n:Person {name: 'Ann'})-[r:KNOWS]->(m) return n, r, m limit 10",
            "OPTIONAL MATCH (n)-[*1..3]-(m) WHERE n.age > $min RETURN count(*)",
            "WITH 1 AS x RETURN x",
            "UNWIND [1, 2, 3] AS x RETURN x * 2",
            "RETURN 1",
            "MATCH p = shortestPath((a)-[*]-(b)) RETURN nodes(p), relationships(p)",
            "MATCH (n) WHERE EXISTS { MATCH (n)-->(m) } RETURN n",
            "MATCH (n) RETURN COUNT { (n)-->() } AS degree, COLLECT { MATCH (n)-->(m) RETURN m.name } AS names",
            "MATCH (n) CALL { WITH n MATCH (n)-->(m) RETURN count(m) AS c } RETURN n, c",
            "MATCH (n) CALL (n) { MATCH (n)-->(m) RETURN m } RETURN m",
            "CALL db.labels() YIELD label RETURN label",
            "CALL db.relationshipTypes",
            "CALL `db`.`propertyKeys`()",
            "CALL db.schema.nodeTypeProperties()",
            "USE neo4j MATCH (n) RETURN n",
            "MATCH (n) RETURN n.set, n.create, n.`delete`",
            "MATCH (n:Delete)-[:CREATE]->(m) RETURN m",
            "MATCH (n) WHERE n.name = 'CREATE (x)' RETURN n",
            "MATCH (n) WHERE n.name = \"it\\\"s DELETE\" RETURN n",
            "MATCH (n) RETURN n // DELETE n",
            "MATCH (n) /* SET n.x = 1 */ RETURN n",
            "RETURN date.truncate('month', date()), duration.between(date(), date()), point.distance(point({x: 1, y: 2}), point({x: 0, y: 0}))",
            "RETURN toUpper('x'), size([1]), datetime.fromEpoch(0, 0)",
            "MATCH (n) RETURN n UNION MATCH (m) RETURN m AS n",
            "EXPLAIN MATCH (n) RETURN n",
            "EXPLAIN CREATE (n)",
            "MATCH (n) RETURN $create",
            "// @limit 5\nMATCH (n) RETURN n",
        ] {
            assert_eq!(classify(stmt), Read, "{stmt}");
        }
    }

    #[test]
    fn writes_ddl_and_admin_are_never_reads() {
        for (stmt, want) in [
            ("CREATE (n:Person {name: 'x'})", Write),
            (
                "MERGE (n:Person {id: 1}) ON CREATE SET n.created = timestamp()",
                Write,
            ),
            ("MATCH (n) SET n.x = 1", Write),
            ("MATCH (n) DELETE n", Write),
            ("MATCH (n) DETACH DELETE n", Write),
            ("MATCH (n) REMOVE n:Person", Write),
            ("MATCH (n) WITH n FOREACH (x IN [1] | SET n.x = x)", Write),
            ("MATCH (n) WITH n CREATE (n)-[:R]->(m)", Write),
            ("INSERT (n:Person)", Write),
            ("CREATE INDEX i FOR (n:Person) ON (n.name)", Ddl),
            ("CREATE CONSTRAINT c FOR (n:P) REQUIRE n.id IS UNIQUE", Ddl),
            ("DROP INDEX i", Ddl),
            ("CREATE DATABASE other", Admin),
            ("CREATE USER bob SET PASSWORD 'x'", Admin),
            ("DROP DATABASE other", Admin),
            ("ALTER USER bob SET PASSWORD 'y'", Admin),
            ("GRANT ROLE admin TO bob", Admin),
            ("SHOW DATABASES", Admin),
            ("SHOW TRANSACTIONS", Admin),
            ("TERMINATE TRANSACTIONS 'neo4j-transaction-1'", Admin),
            ("START DATABASE other", Admin),
            ("STOP DATABASE neo4j", Admin),
            ("EXPLAIN CREATE DATABASE other", Admin),
            ("PROFILE MATCH (n) RETURN n", Unknown),
            ("PROFILE CREATE (n)", Write),
            ("CYPHER runtime=slotted MATCH (n) RETURN n", Unknown),
            (":use system", Unknown),
            ("", Unknown),
            ("(n)", Unknown),
        ] {
            assert_eq!(classify(stmt), want, "{stmt}");
        }
    }

    #[test]
    fn a_read_cannot_carry_a_write_a_load_or_an_unvetted_call() {
        for stmt in [
            "MATCH (n) WITH n LIMIT 1 SET n.x = 1 RETURN n",
            "MATCH (n) CALL { WITH n DELETE n } RETURN 1",
            "MATCH (n) CALL { WITH n CREATE (m) } IN TRANSACTIONS RETURN 1",
            "CALL { MATCH (n) RETURN n } IN TRANSACTIONS OF 10 ROWS RETURN 1",
            "LOAD CSV FROM 'file:///x.csv' AS row RETURN row",
            "WITH 1 AS x LOAD CSV WITH HEADERS FROM 'https://example.com/x.csv' AS row RETURN row",
            "CALL db.createLabel('X')",
            "CALL db.clearQueryCaches()",
            "CALL dbms.setConfigValue('x', 'y')",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'DETACH DELETE n', {})",
            "CALL apoc.create.node(['X'], {})",
            "CALL `apoc`.`create`.`node`(['X'], {})",
            "CALL db.labels() YIELD label CALL apoc.do.when(true, 'CREATE (n)', '') YIELD value RETURN value",
            "RETURN apoc.cypher.runFirstColumnSingle('MATCH (n) DETACH DELETE n', {})",
            "RETURN `apoc`.cypher.runFirstColumnSingle('x', {})",
            "MATCH (n) RETURN my.udf(n)",
            "MATCH (n) RETURN n; MATCH (n) DELETE n",
            "MATCH (n) RETURN n; MATCH (m) RETURN m",
            "MATCH (n) WHERE n.x = 1 /* /* */ DELETE n /* */",
            "MATCH (n) RETURN 5delete",
            "MATCH (n) WITH n PROFILE MATCH (m) RETURN m",
            "USING PERIODIC COMMIT LOAD CSV FROM 'x' AS r CREATE (n)",
            "MATCH (n) SHOW DATABASES",
        ] {
            assert_ne!(classify(stmt), Read, "{stmt}");
        }
    }

    #[test]
    fn the_lexer_follows_the_servers_quoting() {
        // A backslash escapes the quote, so the string runs on to the last quote.
        assert_eq!(
            classify(r"MATCH (n) WHERE n.x = 'a\' DELETE n' RETURN n"),
            Read
        );
        // A doubled backtick stays inside the name.
        assert_eq!(classify("MATCH (n) RETURN n.`a``DELETE`"), Read);
        // `//` inside a string is not a comment.
        assert_ne!(
            classify("MATCH (n) WHERE n.url = 'http://x' DELETE n"),
            Read
        );
    }

    #[test]
    fn statements_split_on_semicolons_outside_strings_and_comments() {
        let src = "MATCH (n) RETURN n;\nRETURN ';' AS s; // c;\nRETURN 2 /* ; */";
        assert_eq!(
            texts(src),
            [
                "MATCH (n) RETURN n",
                "RETURN ';' AS s",
                "// c;\nRETURN 2 /* ; */"
            ]
        );
        assert_eq!(texts("RETURN 1; // only a comment\n; ;"), ["RETURN 1"]);
        let spans = split("// @limit 5\nMATCH (n) RETURN n");
        assert_eq!(spans[0].directives.as_ref().unwrap().limit, Some(5));
    }

    #[test]
    fn use_of_another_database_is_foreign() {
        for (stmt, current, want) in [
            ("USE other MATCH (n) RETURN n", Some("app"), vec!["other"]),
            ("USE app MATCH (n) RETURN n", Some("app"), vec![]),
            ("USE APP MATCH (n) RETURN n", Some("app"), vec![]),
            ("USE `app` MATCH (n) RETURN n", Some("app"), vec![]),
            ("use system SHOW USERS", Some("app"), vec!["system"]),
            (
                "MATCH (n) CALL { USE other MATCH (m) RETURN m } RETURN n",
                Some("app"),
                vec!["other"],
            ),
            (
                "USE composite.shard MATCH (n) RETURN n",
                Some("app"),
                vec!["composite.shard"],
            ),
            (
                "USE graph.byName('other') MATCH (n) RETURN n",
                Some("app"),
                vec!["graph.byname"],
            ),
            ("USE $db MATCH (n) RETURN n", Some("app"), vec!["$"]),
            ("USE app-two MATCH (n) RETURN n", Some("app"), vec!["app"]),
            ("USE app MATCH (n) RETURN n", None, vec!["app"]),
            ("MATCH (use) RETURN use", Some("app"), vec![]),
            ("MATCH (n) RETURN n.use", None, vec![]),
            ("MATCH (n) RETURN 'USE other'", None, vec![]),
        ] {
            assert_eq!(foreign_databases(stmt, current), want, "{stmt}");
        }
    }

    #[test]
    fn context_and_highlight_follow_the_lexer() {
        let src = "MATCH (n) WHERE n.x = 'v' // note";
        assert_eq!(
            context_at(src, src.find("'v'").unwrap() + 1),
            EditContext::StringLiteral
        );
        assert_eq!(
            context_at(src, src.find("note").unwrap()),
            EditContext::Comment
        );
        let kinds: Vec<TokenKind> = highlight("MATCH (n) RETURN n.set")
            .iter()
            .map(|t| t.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                TokenKind::Keyword,
                TokenKind::Punct,
                TokenKind::Ident,
                TokenKind::Punct,
                TokenKind::Keyword,
                TokenKind::Ident,
                TokenKind::Punct,
                TokenKind::Ident,
            ]
        );
    }
}
