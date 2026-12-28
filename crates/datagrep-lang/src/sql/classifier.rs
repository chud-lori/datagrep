use datagrep_api::SqlDialect;

use super::lexer::{
    is_escape_string_prefix, is_unicode_string_prefix, lex_chunks, Chunk, QuoteKind,
};
use crate::StatementClass;

enum Lexeme<'a> {
    Word(&'a str),
    QuotedIdent(&'a str),
    Open,
    Close,
    Comma,
    Dot,
    Semicolon,
}

fn is_word_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_word_continue(b: u8) -> bool {
    is_word_start(b) || b.is_ascii_digit()
}

fn significant_lexemes(stmt: &str, dialect: SqlDialect) -> Vec<Lexeme<'_>> {
    let chunks = lex_chunks(stmt, dialect);
    let bytes = stmt.as_bytes();
    // Snowflake names such as `SYSTEM$CANCEL_QUERY` carry a `$`, which must not split off a vetted tail.
    let dollar_words = dialect == SqlDialect::Snowflake;
    let mut out = Vec::new();
    for chunk in chunks {
        let range = match chunk {
            Chunk::Code(range) => range,
            Chunk::Quoted(r, QuoteKind::DoubleIdent | QuoteKind::Backtick | QuoteKind::Bracket) => {
                let quoted = &stmt[r];
                let inner = quoted.get(1..quoted.len().saturating_sub(1)).unwrap_or("");
                out.push(Lexeme::QuotedIdent(inner));
                continue;
            }
            _ => continue,
        };
        let mut i = range.start;
        let end = range.end;
        while i < end {
            let b = bytes[i];
            if b.is_ascii_whitespace() {
                i += 1;
            } else if is_word_start(b) {
                let start = i;
                i += 1;
                while i < end && (is_word_continue(bytes[i]) || (dollar_words && bytes[i] == b'$'))
                {
                    i += 1;
                }
                out.push(Lexeme::Word(&stmt[start..i]));
            } else {
                match b {
                    b'(' => out.push(Lexeme::Open),
                    b')' => out.push(Lexeme::Close),
                    b',' => out.push(Lexeme::Comma),
                    b'.' => out.push(Lexeme::Dot),
                    b';' => out.push(Lexeme::Semicolon),
                    _ => {}
                }
                i += 1;
            }
        }
    }
    out
}

pub fn classify(stmt: &str, dialect: SqlDialect) -> StatementClass {
    let toks = significant_lexemes(stmt, dialect);
    match classify_from(&toks, 0, dialect).0 {
        StatementClass::Read if has_executable_comment(stmt) || has_inner_semicolon(&toks) => {
            StatementClass::Unknown
        }
        // ClickHouse quotes with `$tag$` heredocs whose rules this lexer does not mirror.
        StatementClass::Read if dialect == SqlDialect::Clickhouse && stmt.contains('$') => {
            StatementClass::Unknown
        }
        StatementClass::Read if dialect == SqlDialect::Postgres && has_plain_backslash(stmt) => {
            StatementClass::Unknown
        }
        StatementClass::Read if hides_more(stmt, &toks, dialect) => StatementClass::Unknown,
        class => class,
    }
}

// What a cloud warehouse runs or reads beyond the tokens: stages, chained statements, pipes and sequences.
fn hides_more(stmt: &str, toks: &[Lexeme<'_>], dialect: SqlDialect) -> bool {
    let marks: &[&str] = match dialect {
        // `@stage` reads files outside the database, and `->>` runs the next statement on this one's result.
        SqlDialect::Snowflake => &["@", "->>"],
        SqlDialect::Bigquery => &["|>"],
        _ => return false,
    };
    let nextval = dialect == SqlDialect::Snowflake
        && toks
            .iter()
            .any(|t| matches!(t, Lexeme::Word(w) if w.eq_ignore_ascii_case("NEXTVAL")));
    // Whether these servers nest block comments is not pinned down, so a nested opener proves nothing.
    nextval
        || lex_chunks(stmt, dialect)
            .into_iter()
            .any(|chunk| match chunk {
                Chunk::Code(r) => marks.iter().any(|m| stmt[r.clone()].contains(m)),
                Chunk::Comment(r) => stmt[r]
                    .strip_prefix("/*")
                    .is_some_and(|body| body.contains("/*")),
                _ => false,
            })
}

// With standard_conforming_strings off the server reads `\'` in a plain '' string as an escaped quote.
fn has_plain_backslash(stmt: &str) -> bool {
    lex_chunks(stmt, SqlDialect::Postgres)
        .into_iter()
        .any(|chunk| match chunk {
            Chunk::Quoted(r, QuoteKind::SingleString) => {
                let bytes = stmt.as_bytes();
                !is_escape_string_prefix(bytes, r.start)
                    && !is_unicode_string_prefix(bytes, r.start)
                    && stmt[r].contains('\\')
            }
            _ => false,
        })
}

// A custom DELIMITER leaves `;` inside one piece, and the server runs what follows it.
fn has_inner_semicolon(toks: &[Lexeme<'_>]) -> bool {
    toks.iter()
        .position(|t| matches!(t, Lexeme::Semicolon))
        .is_some_and(|at| toks[at..].iter().any(|t| !matches!(t, Lexeme::Semicolon)))
}

// Settings that decide how the server reads quotes, backslashes and bytes; the lexer assumes their defaults.
const LEXING_SETTINGS: &[&str] = &[
    "sql_mode",
    "standard_conforming_strings",
    "client_encoding",
    "names",
    "charset",
    "character",
    "character_set_client",
    "character_set_connection",
];

const READ_ONLY_SETTINGS: &[&str] = &[
    "transaction_read_only",
    "tx_read_only",
    "default_transaction_read_only",
];

// Words of each statement in `script`, quoted identifiers unquoted; `None` when executable comments hide text.
fn statement_words(script: &str, dialect: SqlDialect) -> Option<Vec<Vec<&str>>> {
    if has_executable_comment(script) {
        return None;
    }
    let toks = significant_lexemes(script, dialect);
    let statements = toks
        .split(|t| matches!(t, Lexeme::Semicolon))
        .map(|stmt| {
            stmt.iter()
                .filter_map(|t| match t {
                    Lexeme::Word(w) | Lexeme::QuotedIdent(w) => Some(*w),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .filter(|words| !words.is_empty())
        .collect();
    Some(statements)
}

fn is(word: &str, keyword: &str) -> bool {
    word.eq_ignore_ascii_case(keyword)
}

fn mentions(words: &[&str], set: &[&str]) -> bool {
    words.iter().any(|w| set.iter().any(|k| is(w, k)))
}

// True when a statement could change a setting that decides how later statement text is lexed.
pub fn changes_lexing(script: &str, dialect: SqlDialect) -> bool {
    let Some(statements) = statement_words(script, dialect) else {
        return true;
    };
    statements.iter().any(|words| {
        let first = words[0];
        // MySQL's PREPARE and EXECUTE IMMEDIATE run statement text the lexer only sees as a string.
        let runs_hidden_text =
            dialect == SqlDialect::Mysql && (is(first, "PREPARE") || is(first, "EXECUTE"));
        runs_hidden_text
            || is(first, "RESET")
            || is(first, "DISCARD")
            || mentions(words, &["set_config"])
            || (is(first, "SET") && mentions(words, LEXING_SETTINGS))
    })
}

// True when a statement could make a read-only session writable or change how its text is lexed.
pub fn unsafe_in_read_only(script: &str, dialect: SqlDialect) -> bool {
    if changes_lexing(script, dialect) {
        return true;
    }
    let Some(statements) = statement_words(script, dialect) else {
        return true;
    };
    statements.iter().any(|words| {
        let first = words[0];
        let read_write = words
            .windows(2)
            .any(|pair| is(pair[0], "READ") && is(pair[1], "WRITE"));
        if is(first, "SET") {
            read_write || mentions(words, READ_ONLY_SETTINGS)
        } else if is(first, "START") || is(first, "BEGIN") {
            read_write
        } else if is(first, "XA") {
            // The MySQL driver runs read-only calls inside an XA branch a user XA statement could close.
            true
        } else {
            is(first, "PRAGMA") && mentions(words, &["query_only"])
        }
    })
}

// MySQL runs `/*! */` and `/*M! */` bodies; raw text is searched since its quoting rules differ from the lexer's.
fn has_executable_comment(stmt: &str) -> bool {
    stmt.as_bytes()
        .windows(3)
        .enumerate()
        .any(|(i, w)| match w {
            b"/*!" => true,
            [b'/', b'*', b'M' | b'm'] => stmt.as_bytes().get(i + 3) == Some(&b'!'),
            _ => false,
        })
}

fn classify_keyword(word: &str) -> Option<StatementClass> {
    use StatementClass::*;
    const READ: &[&str] = &["SHOW"];
    const WRITE: &[&str] = &[
        "INSERT", "UPDATE", "DELETE", "MERGE", "UPSERT", "REPLACE", "COPY",
    ];
    const DDL: &[&str] = &["CREATE", "ALTER", "DROP", "TRUNCATE", "COMMENT", "RENAME"];
    const TCL: &[&str] = &["BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT", "START"];
    const ADMIN: &[&str] = &["GRANT", "REVOKE", "VACUUM", "ANALYZE", "SET", "KILL"];

    let hit = |set: &[&str]| set.iter().any(|k| word.eq_ignore_ascii_case(k));
    if hit(READ) {
        Some(Read)
    } else if hit(WRITE) {
        Some(Write)
    } else if hit(DDL) {
        Some(Ddl)
    } else if hit(TCL) {
        Some(Tcl)
    } else if hit(ADMIN) {
        Some(Admin)
    } else {
        None
    }
}

// Statements only ClickHouse has; `None` falls through to the shared table.
fn classify_clickhouse(toks: &[Lexeme<'_>], idx: usize, first: &str) -> Option<StatementClass> {
    use StatementClass::*;
    let hit = |set: &[&str]| set.iter().any(|k| first.eq_ignore_ascii_case(k));
    if hit(&["DESCRIBE", "DESC", "EXISTS"]) {
        Some(prove_read(&toks[idx..], SqlDialect::Clickhouse))
    } else if hit(&["ATTACH", "DETACH", "EXCHANGE", "UNDROP"]) {
        Some(Ddl)
    } else if hit(&["SYSTEM", "OPTIMIZE", "BACKUP", "RESTORE"]) {
        Some(Admin)
    } else if hit(&["ALTER"])
        && toks[idx..].iter().any(
            |t| matches!(t, Lexeme::Word(w) if w.eq_ignore_ascii_case("UPDATE") || w.eq_ignore_ascii_case("DELETE")),
        )
    {
        // ALTER TABLE ... UPDATE/DELETE is a mutation of rows, not of the schema.
        Some(Write)
    } else {
        None
    }
}

// Statements Trino reads differently; `None` falls through to the shared table.
fn classify_trino(toks: &[Lexeme<'_>], idx: usize, first: &str) -> Option<StatementClass> {
    use StatementClass::*;
    let hit = |set: &[&str]| set.iter().any(|k| first.eq_ignore_ascii_case(k));
    let word = |i: usize, k: &str| matches!(toks.get(idx + i), Some(Lexeme::Word(w)) if w.eq_ignore_ascii_case(k));
    if hit(&["SHOW"]) && word(1, "STATS") && word(2, "FOR") {
        // `SHOW STATS FOR (query)` plans its query, so it is a read only when the query is.
        Some(prove_read(&toks[idx + 3..], SqlDialect::Trino))
    } else if hit(&["SHOW", "DESCRIBE", "DESC"]) {
        Some(prove_read(&toks[idx..], SqlDialect::Trino))
    } else if hit(&["CALL", "REFRESH"]) {
        // Procedures and materialized view refreshes change data.
        Some(Write)
    } else if hit(&["DENY"]) {
        Some(Admin)
    } else {
        None
    }
}

// Snowflake statements outside the shared table; `None` falls through to it.
fn classify_snowflake(toks: &[Lexeme<'_>], idx: usize, first: &str) -> Option<StatementClass> {
    use StatementClass::*;
    let hit = |set: &[&str]| set.iter().any(|k| first.eq_ignore_ascii_case(k));
    let next = |set: &[&str]| matches!(toks.get(idx + 1), Some(Lexeme::Word(w)) if set.iter().any(|k| w.eq_ignore_ascii_case(k)));
    if hit(&["DESCRIBE", "DESC"]) {
        Some(prove_read(&toks[idx..], SqlDialect::Snowflake))
    } else if hit(&["PUT", "GET", "REMOVE", "RM", "CALL", "EXECUTE"]) {
        // PUT and GET move files between this machine and a stage; EXECUTE runs a string, task or alert.
        Some(Write)
    } else if hit(&["UNDROP"]) {
        Some(Ddl)
    } else if hit(&["ALTER"]) && next(&["SESSION", "WAREHOUSE", "ACCOUNT", "USER"]) {
        Some(Admin)
    } else {
        None
    }
}

// GoogleSQL statements outside the shared table; scripting and DECLARE stay Unknown.
fn classify_bigquery(first: &str) -> Option<StatementClass> {
    ["EXPORT", "LOAD", "CALL", "EXECUTE"]
        .iter()
        .any(|k| first.eq_ignore_ascii_case(k))
        .then_some(StatementClass::Write)
}

fn classify_from(toks: &[Lexeme<'_>], idx: usize, dialect: SqlDialect) -> (StatementClass, usize) {
    let Some(Lexeme::Word(first)) = toks.get(idx) else {
        return (StatementClass::Unknown, idx);
    };
    if first.eq_ignore_ascii_case("WITH") {
        return (classify_with(toks, idx + 1, dialect), toks.len());
    }
    if first.eq_ignore_ascii_case("SELECT") || first.eq_ignore_ascii_case("VALUES") {
        return (prove_read(&toks[idx..], dialect), idx + 1);
    }
    if first.eq_ignore_ascii_case("EXPLAIN") {
        return (classify_explain(toks, idx + 1, dialect), toks.len());
    }
    if dialect == SqlDialect::Clickhouse {
        if let Some(class) = classify_clickhouse(toks, idx, first) {
            return (class, toks.len());
        }
    }
    if dialect == SqlDialect::Trino {
        if let Some(class) = classify_trino(toks, idx, first) {
            return (class, toks.len());
        }
    }
    if dialect == SqlDialect::Snowflake {
        if let Some(class) = classify_snowflake(toks, idx, first) {
            return (class, toks.len());
        }
    }
    if dialect == SqlDialect::Bigquery {
        if let Some(class) = classify_bigquery(first) {
            return (class, toks.len());
        }
    }
    match classify_keyword(first) {
        Some(class) => (class, idx + 1),
        None => (StatementClass::Unknown, idx + 1),
    }
}

// EXPLAIN ANALYZE executes its statement, so it takes that statement's class.
fn classify_explain(toks: &[Lexeme<'_>], mut idx: usize, dialect: SqlDialect) -> StatementClass {
    const OPTIONS: &[&str] = &[
        "ANALYZE",
        "ANALYSE",
        "VERBOSE",
        "FORMAT",
        "TREE",
        "JSON",
        "TRADITIONAL",
        "EXTENDED",
        "PARTITIONS",
    ];
    // Postgres takes a quoted option name, and `"analyze"` or a U& escape of it runs the statement.
    let is_analyze = |t: &Lexeme<'_>| match t {
        Lexeme::Word(w) => w.eq_ignore_ascii_case("ANALYZE") || w.eq_ignore_ascii_case("ANALYSE"),
        Lexeme::QuotedIdent(_) => true,
        _ => false,
    };
    let start = idx;
    if matches!(toks.get(idx), Some(Lexeme::Open)) {
        idx = match skip_balanced(toks, idx) {
            Some(i) => i,
            None => return StatementClass::Unknown,
        };
    }
    while matches!(toks.get(idx), Some(Lexeme::Word(w)) if OPTIONS.iter().any(|o| w.eq_ignore_ascii_case(o)))
    {
        idx += 1;
    }
    // Snowflake's `EXPLAIN USING TEXT` names an output format.
    if dialect == SqlDialect::Snowflake
        && matches!(toks.get(idx), Some(Lexeme::Word(w)) if w.eq_ignore_ascii_case("USING"))
    {
        idx += 2;
    }
    let analyze = toks[start..idx].iter().any(is_analyze);
    if matches!(dialect, SqlDialect::Trino | SqlDialect::Snowflake) {
        // Planning alone resolves table functions, so even a plain EXPLAIN needs a proven statement.
        return match classify_from(toks, idx, dialect).0 {
            StatementClass::Read if analyze => StatementClass::Unknown,
            class => class,
        };
    }
    if analyze {
        classify_from(toks, idx, dialect).0
    } else {
        StatementClass::Read
    }
}

fn classify_with(toks: &[Lexeme<'_>], mut idx: usize, dialect: SqlDialect) -> StatementClass {
    if matches!(toks.get(idx), Some(Lexeme::Word(w)) if w.eq_ignore_ascii_case("RECURSIVE")) {
        idx += 1;
    }
    let mut body_class = StatementClass::Read;
    loop {
        match toks.get(idx) {
            Some(Lexeme::Word(_)) => idx += 1,
            _ => return StatementClass::Unknown,
        }
        if matches!(toks.get(idx), Some(Lexeme::Open)) {
            idx = match skip_balanced(toks, idx) {
                Some(i) => i,
                None => return StatementClass::Unknown,
            };
        }
        match toks.get(idx) {
            Some(Lexeme::Word(w)) if w.eq_ignore_ascii_case("AS") => idx += 1,
            _ => return StatementClass::Unknown,
        }
        if matches!(toks.get(idx), Some(Lexeme::Word(w)) if w.eq_ignore_ascii_case("NOT")) {
            idx += 1;
        }
        if matches!(toks.get(idx), Some(Lexeme::Word(w)) if w.eq_ignore_ascii_case("MATERIALIZED"))
        {
            idx += 1;
        }
        match toks.get(idx) {
            Some(Lexeme::Open) => {
                let end = match skip_balanced(toks, idx) {
                    Some(i) => i,
                    None => return StatementClass::Unknown,
                };
                if body_class == StatementClass::Read {
                    body_class = classify_from(&toks[idx + 1..end - 1], 0, dialect).0;
                }
                idx = end;
            }
            _ => return StatementClass::Unknown,
        }
        match toks.get(idx) {
            Some(Lexeme::Comma) => {
                idx += 1;
                continue;
            }
            _ => break,
        }
    }
    match classify_from(toks, idx, dialect).0 {
        StatementClass::Read => body_class,
        class => class,
    }
}

// Keywords and type names that take a parenthesis without calling anything.
const SYNTAX_BEFORE_PAREN: &[&str] = &[
    "AGAINST",
    "ALL",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "BETWEEN",
    "BINARY",
    "BIT",
    "BY",
    "CASE",
    "CHARACTER",
    "CUBE",
    "DECIMAL",
    "DISTINCT",
    "ELSE",
    "EXCEPT",
    "EXISTS",
    "FILTER",
    "FLOAT",
    "FROM",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INDEX",
    "INTERSECT",
    "INTERVAL",
    "IS",
    "JOIN",
    "LATERAL",
    "LIKE",
    "LIMIT",
    "MATCH",
    "MATERIALIZED",
    "NCHAR",
    "NOT",
    "NUMERIC",
    "NVARCHAR",
    "OFFSET",
    "ON",
    "OR",
    "OVER",
    "ROLLUP",
    "ROW",
    "SELECT",
    "SETS",
    "SOME",
    "THEN",
    "TIMESTAMP",
    "UNION",
    "USING",
    "VALUES",
    "VARBINARY",
    "VARCHAR",
    "VARYING",
    "WHEN",
    "WHERE",
];

// Built-ins with no side effects; grows only by review, anything absent fails the proof.
const PURE_FUNCTIONS: &[&str] = &[
    // Aggregates and window functions.
    "any_value",
    "array_agg",
    "avg",
    "bit_and",
    "bit_or",
    "bit_xor",
    "bool_and",
    "bool_or",
    "count",
    "cume_dist",
    "dense_rank",
    "every",
    "first_value",
    "group_concat",
    "grouping",
    "json_agg",
    "json_group_array",
    "json_group_object",
    "json_object_agg",
    "jsonb_agg",
    "jsonb_object_agg",
    "lag",
    "last_value",
    "lead",
    "max",
    "min",
    "mode",
    "nth_value",
    "ntile",
    "percent_rank",
    "percentile_cont",
    "percentile_disc",
    "rank",
    "row_number",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "string_agg",
    "sum",
    "total",
    "var_pop",
    "var_samp",
    "variance",
    // Conditionals and casts.
    "cast",
    "coalesce",
    "convert",
    "greatest",
    "if",
    "ifnull",
    "iif",
    "isnull",
    "least",
    "nullif",
    "try_cast",
    // Strings.
    "ascii",
    "bit_length",
    "btrim",
    "char",
    "char_length",
    "character_length",
    "chr",
    "concat",
    "concat_ws",
    "decode",
    "encode",
    "format",
    "hex",
    "initcap",
    "instr",
    "left",
    "length",
    "locate",
    "lower",
    "lpad",
    "ltrim",
    "md5",
    "octet_length",
    "overlay",
    "position",
    "quote_ident",
    "quote_literal",
    "regexp_like",
    "regexp_match",
    "regexp_matches",
    "regexp_replace",
    "regexp_substr",
    "repeat",
    "replace",
    "reverse",
    "right",
    "rpad",
    "rtrim",
    "sha1",
    "sha2",
    "soundex",
    "split_part",
    "starts_with",
    "strpos",
    "substr",
    "substring",
    "to_hex",
    "translate",
    "trim",
    "unhex",
    "upper",
    // Numbers.
    "abs",
    "ceil",
    "ceiling",
    "cos",
    "degrees",
    "div",
    "exp",
    "floor",
    "ln",
    "log",
    "log10",
    "mod",
    "pi",
    "pow",
    "power",
    "radians",
    "rand",
    "random",
    "round",
    "sign",
    "sin",
    "sqrt",
    "tan",
    "trunc",
    "truncate",
    "width_bucket",
    // Dates and times.
    "age",
    "clock_timestamp",
    "convert_tz",
    "curdate",
    "current_date",
    "current_time",
    "current_timestamp",
    "curtime",
    "date",
    "date_add",
    "date_format",
    "date_part",
    "date_sub",
    "date_trunc",
    "datediff",
    "datetime",
    "day",
    "dayofmonth",
    "dayofweek",
    "dayofyear",
    "extract",
    "from_unixtime",
    "hour",
    "julianday",
    "last_day",
    "localtime",
    "localtimestamp",
    "make_date",
    "make_interval",
    "make_timestamp",
    "minute",
    "month",
    "now",
    "quarter",
    "second",
    "statement_timestamp",
    "str_to_date",
    "strftime",
    "sysdate",
    "time",
    "timestampadd",
    "timestampdiff",
    "timezone",
    "to_char",
    "to_date",
    "to_number",
    "to_timestamp",
    "transaction_timestamp",
    "unix_timestamp",
    "unixepoch",
    "utc_timestamp",
    "week",
    "weekday",
    "year",
    // JSON.
    "json_array",
    "json_array_elements",
    "json_array_elements_text",
    "json_array_length",
    "json_build_array",
    "json_build_object",
    "json_contains",
    "json_each",
    "json_each_text",
    "json_extract",
    "json_extract_path",
    "json_extract_path_text",
    "json_keys",
    "json_length",
    "json_object",
    "json_object_keys",
    "json_type",
    "json_typeof",
    "json_unquote",
    "json_valid",
    "json_value",
    "jsonb_array_elements",
    "jsonb_array_elements_text",
    "jsonb_array_length",
    "jsonb_build_array",
    "jsonb_build_object",
    "jsonb_each",
    "jsonb_each_text",
    "jsonb_extract_path",
    "jsonb_extract_path_text",
    "jsonb_object_keys",
    "jsonb_path_query",
    "jsonb_pretty",
    "jsonb_set",
    "jsonb_typeof",
    "row_to_json",
    "to_json",
    "to_jsonb",
    // Arrays, sets and misc.
    "array_append",
    "array_cat",
    "array_length",
    "array_lower",
    "array_position",
    "array_remove",
    "array_to_string",
    "array_upper",
    "cardinality",
    "current_database",
    "current_schema",
    "gen_random_uuid",
    "generate_series",
    "string_to_array",
    "typeof",
    "unnest",
];

// ClickHouse built-ins with no side effects, matched with their exact case as ClickHouse does.
const CLICKHOUSE_PURE_FUNCTIONS: &[&str] = &[
    "addDays",
    "addHours",
    "any",
    "anyLast",
    "argMax",
    "argMin",
    "arrayJoin",
    "arrayMap",
    "arrayFilter",
    "avgIf",
    "cityHash64",
    "countIf",
    "dateDiff",
    "empty",
    "formatDateTime",
    "groupArray",
    "groupUniqArray",
    "has",
    "intDiv",
    "isNotNull",
    "isNull",
    "JSONExtract",
    "JSONExtractString",
    "lowerUTF8",
    "maxIf",
    "median",
    "minIf",
    "multiIf",
    "notEmpty",
    "numbers",
    "parseDateTimeBestEffort",
    "quantile",
    "quantileExact",
    "quantiles",
    "sipHash64",
    "splitByChar",
    "splitByString",
    "subtractDays",
    "sumIf",
    "toDate",
    "toDateTime",
    "toDateTime64",
    "toDayOfMonth",
    "toDayOfWeek",
    "toDecimal64",
    "toFloat64",
    "toHour",
    "toInt32",
    "toInt64",
    "toMinute",
    "toMonth",
    "toStartOfDay",
    "toStartOfHour",
    "toStartOfMinute",
    "toStartOfMonth",
    "toStartOfWeek",
    "toStartOfYear",
    "toString",
    "today",
    "topK",
    "toTypeName",
    "toUInt32",
    "toUInt64",
    "toUInt8",
    "toUnixTimestamp",
    "toUUID",
    "toYear",
    "toYYYYMM",
    "toYYYYMMDD",
    "uniq",
    "uniqExact",
    "upperUTF8",
    "version",
    "yesterday",
];

// Trino built-ins with no side effects, matched case-insensitively as Trino does; `TABLE(...)` is never here.
const TRINO_PURE_FUNCTIONS: &[&str] = &[
    "approx_distinct",
    "approx_most_frequent",
    "approx_percentile",
    "arbitrary",
    "array_distinct",
    "array_except",
    "array_intersect",
    "array_join",
    "array_max",
    "array_min",
    "array_sort",
    "array_union",
    "arrays_overlap",
    "at_timezone",
    "cbrt",
    "checksum",
    "codepoint",
    "contains",
    "corr",
    "count_if",
    "covar_pop",
    "covar_samp",
    "crc32",
    "date_diff",
    "date_parse",
    "day_of_week",
    "day_of_year",
    "dow",
    "doy",
    "element_at",
    "filter",
    "flatten",
    "format_datetime",
    "from_base64",
    "from_iso8601_date",
    "from_iso8601_timestamp",
    "from_utf8",
    "geometric_mean",
    "histogram",
    "human_readable_seconds",
    "is_finite",
    "is_infinite",
    "is_nan",
    "json_array_contains",
    "json_array_get",
    "json_exists",
    "json_extract_scalar",
    "json_format",
    "json_parse",
    "json_query",
    "json_size",
    "kurtosis",
    "last_day_of_month",
    "levenshtein_distance",
    "listagg",
    "log2",
    "map",
    "map_agg",
    "map_concat",
    "map_entries",
    "map_filter",
    "map_from_entries",
    "map_keys",
    "map_values",
    "max_by",
    "millisecond",
    "min_by",
    "multimap_agg",
    "normalize",
    "parse_datetime",
    "parse_duration",
    "reduce",
    "regexp_extract",
    "regexp_extract_all",
    "regexp_split",
    "sequence",
    "sha256",
    "sha512",
    "skewness",
    "slice",
    "split",
    "split_to_map",
    "to_base64",
    "to_iso8601",
    "to_milliseconds",
    "to_unixtime",
    "to_utf8",
    "transform",
    "transform_keys",
    "transform_values",
    "try",
    "url_extract_host",
    "url_extract_parameter",
    "url_extract_path",
    "uuid",
    "week_of_year",
    "with_timezone",
    "xxhash64",
    "year_of_week",
    "zip",
    "zip_with",
];

// Snowflake built-ins and clauses with no side effects; `TABLE(...)`, `SYSTEM$...` and `IDENTIFIER(...)` are never here.
const SNOWFLAKE_PURE_FUNCTIONS: &[&str] = &[
    "approx_count_distinct",
    "array_construct",
    "array_contains",
    "array_size",
    "array_slice",
    "arrayagg",
    "at",
    "before",
    "boolor_agg",
    "booland_agg",
    "contains",
    "current_account",
    "current_region",
    "current_role",
    "current_user",
    "current_warehouse",
    "date_from_parts",
    "dateadd",
    "dayname",
    "div0",
    "endswith",
    "equal_null",
    "flatten",
    "get",
    "get_path",
    "hash",
    "iff",
    "is_null_value",
    "listagg",
    "median",
    "monthname",
    "nvl",
    "nvl2",
    "object_construct",
    "object_keys",
    "parse_json",
    "pivot",
    "ratio_to_report",
    "regexp_count",
    "regexp_instr",
    "sample",
    "split",
    "square",
    "startswith",
    "strtok",
    "tablesample",
    "timeadd",
    "timediff",
    "timestamp_from_parts",
    "to_array",
    "to_boolean",
    "to_decimal",
    "to_double",
    "to_object",
    "to_time",
    "to_timestamp_ltz",
    "to_timestamp_ntz",
    "to_timestamp_tz",
    "to_varchar",
    "to_variant",
    "try_parse_json",
    "try_to_date",
    "try_to_number",
    "try_to_timestamp",
    "unpivot",
    "uuid_string",
    "zeroifnull",
];

// GoogleSQL built-ins and clauses with no side effects; anything qualified, as `SAFE.` or `ML.` are, never vets.
const BIGQUERY_PURE_FUNCTIONS: &[&str] = &[
    "approx_count_distinct",
    "approx_quantiles",
    "approx_top_count",
    "array_concat",
    "countif",
    "current_datetime",
    "date_diff",
    "datetime_add",
    "datetime_diff",
    "datetime_sub",
    "datetime_trunc",
    "ends_with",
    "farm_fingerprint",
    "format_date",
    "format_datetime",
    "format_timestamp",
    "from_base64",
    "generate_array",
    "generate_date_array",
    "generate_uuid",
    "ieee_divide",
    "json_extract_scalar",
    "json_query",
    "logical_and",
    "logical_or",
    "parse_date",
    "parse_datetime",
    "parse_json",
    "parse_timestamp",
    "pivot",
    "regexp_contains",
    "regexp_extract",
    "regexp_extract_all",
    "safe_cast",
    "safe_divide",
    "sha256",
    "sha512",
    "split",
    "struct",
    "timestamp_add",
    "timestamp_diff",
    "timestamp_micros",
    "timestamp_millis",
    "timestamp_seconds",
    "timestamp_sub",
    "timestamp_trunc",
    "to_base64",
    "to_json_string",
    "unix_micros",
    "unix_millis",
    "unix_seconds",
    "unpivot",
];

// SELECT/VALUES is Read only when proven: INTO or a locking clause is a Write, an unvetted call is Unknown.
fn prove_read(toks: &[Lexeme<'_>], dialect: SqlDialect) -> StatementClass {
    let word_at = |i: usize| match toks.get(i) {
        Some(Lexeme::Word(w)) => Some(*w),
        _ => None,
    };
    let is = |w: Option<&str>, k: &str| w.is_some_and(|w| w.eq_ignore_ascii_case(k));
    let listed = |set: &[&str], w: &str| set.iter().any(|k| w.eq_ignore_ascii_case(k));

    let mut class = StatementClass::Read;
    for (i, tok) in toks.iter().enumerate() {
        let word = word_at(i);
        let next = word_at(i + 1);
        if is(word, "INTO")
            || (is(word, "FOR") && ["UPDATE", "SHARE", "NO", "KEY"].iter().any(|k| is(next, k)))
            || (is(word, "LOCK") && is(next, "IN"))
        {
            return StatementClass::Write;
        }
        if !matches!(tok, Lexeme::Word(_) | Lexeme::QuotedIdent(_))
            || !matches!(toks.get(i + 1), Some(Lexeme::Open))
        {
            continue;
        }
        let prev = i.checked_sub(1).and_then(|p| toks.get(p));
        // `AS alias(col, ...)` names columns, it calls nothing.
        if matches!(prev, Some(Lexeme::Word(w)) if w.eq_ignore_ascii_case("AS")) {
            continue;
        }
        let vetted = !matches!(prev, Some(Lexeme::Dot))
            && word.is_some_and(|w| {
                listed(SYNTAX_BEFORE_PAREN, w)
                    || listed(PURE_FUNCTIONS, w)
                    || (dialect == SqlDialect::Clickhouse && CLICKHOUSE_PURE_FUNCTIONS.contains(&w))
                    || (dialect == SqlDialect::Trino && listed(TRINO_PURE_FUNCTIONS, w))
                    || (dialect == SqlDialect::Snowflake && listed(SNOWFLAKE_PURE_FUNCTIONS, w))
                    || (dialect == SqlDialect::Bigquery && listed(BIGQUERY_PURE_FUNCTIONS, w))
            });
        if !vetted {
            class = StatementClass::Unknown;
        }
    }
    class
}

fn skip_balanced(toks: &[Lexeme<'_>], idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = idx;
    loop {
        match toks.get(i)? {
            Lexeme::Open => depth += 1,
            Lexeme::Close => depth -= 1,
            _ => {}
        }
        i += 1;
        if depth == 0 {
            return Some(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use StatementClass::*;

    fn classify(stmt: &str) -> StatementClass {
        super::classify(stmt, SqlDialect::Postgres)
    }

    #[test]
    fn mysql_quoting_rules_decide_what_is_code() {
        let escaped_quote = r"SELECT 'a\'', (SELECT 1 INTO OUTFILE '/tmp/x') -- '";
        let hash_comment = "SELECT 1 # '\n, (SELECT 1 INTO OUTFILE '/tmp/x') -- '";
        assert_eq!(super::classify(escaped_quote, SqlDialect::Mysql), Write);
        assert_eq!(super::classify(hash_comment, SqlDialect::Mysql), Write);
        assert_eq!(classify(escaped_quote), Unknown);
        assert_eq!(classify(hash_comment), Read);
        assert_eq!(
            super::classify("SELECT `sleep`(5)", SqlDialect::Mysql),
            Unknown
        );
        assert_eq!(
            super::classify("SELECT [sleep](5)", SqlDialect::Sqlite),
            Unknown
        );
        assert_eq!(
            super::classify(
                r"SELECT `into`, 'it\'s into' FROM t # for update",
                SqlDialect::Mysql
            ),
            Read
        );
    }

    #[test]
    fn a_plain_postgres_string_with_a_backslash_is_not_a_read() {
        for stmt in [
            r"SELECT 'a\'' FROM t",
            r"SELECT 'a\', 1 FROM t",
            r"SELECT * FROM t WHERE name ~ '^\d+$'",
            r"SELECT N'\'' FROM t",
            r"SELECT 1 FROM t WHERE xu&'\' = 1",
            r"SELECT 1 FROM t WHERE a = 'x\",
        ] {
            assert_eq!(classify(stmt), Unknown, "{stmt}");
        }
        for stmt in [
            r"SELECT E'a\'' FROM t",
            r"SELECT e'\\' FROM t",
            r"SELECT U&'d\0061t' FROM t",
            r"SELECT 'it''s' FROM t",
            r"SELECT $$a\$$ FROM t",
            r#"SELECT "a\" FROM t"#,
            r"SELECT 1 FROM t -- '\'",
        ] {
            assert_eq!(classify(stmt), Read, "{stmt}");
        }
        assert_eq!(
            super::classify(r"SELECT 'a\'' FROM t", SqlDialect::Mysql),
            Read
        );
    }

    #[test]
    fn a_second_statement_inside_one_piece_is_not_a_read() {
        assert_eq!(
            super::classify("SELECT 1; DELETE FROM users", SqlDialect::Mysql),
            Unknown
        );
        assert_eq!(
            super::classify("SHOW TABLES; DROP TABLE t", SqlDialect::Mysql),
            Unknown
        );
        assert_eq!(super::classify("SELECT 1;", SqlDialect::Mysql), Read);
        assert_eq!(
            super::classify("SELECT ';' FROM t", SqlDialect::Mysql),
            Read
        );
    }

    #[test]
    fn dangerous_functions_are_not_proven_reads() {
        for call in [
            "set_config('role', 'admin', false)",
            "pg_terminate_backend(42)",
            "pg_cancel_backend(42)",
            "dblink_exec('dbname=x', 'DELETE FROM t')",
            "lo_import('/etc/passwd')",
            "lo_export(1, '/tmp/x')",
            "pg_read_file('/etc/passwd')",
            "pg_read_binary_file('/etc/passwd')",
            "pg_ls_dir('/')",
        ] {
            assert_ne!(classify(&format!("SELECT {call}")), Read, "{call}");
        }
    }

    #[test]
    fn statements_that_lift_read_only_are_recognised() {
        let mysql = |s: &str| unsafe_in_read_only(s, SqlDialect::Mysql);
        for stmt in [
            "SET SESSION TRANSACTION READ WRITE",
            "set transaction read write",
            "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED, READ WRITE",
            "SET @@SESSION.transaction_read_only = 0",
            "SET @@session.`transaction_read_only` = 0",
            "SET SESSION tx_read_only = OFF",
            "START TRANSACTION READ WRITE",
            "SELECT 1; SET SESSION TRANSACTION READ WRITE",
            "/*!80000 SET SESSION TRANSACTION READ WRITE */",
            "PREPARE s FROM 'SET SESSION TRANSACTION READ WRITE'",
            "EXECUTE IMMEDIATE 'SET SESSION TRANSACTION READ WRITE'",
            "XA END 'datagrep-read-only'",
            "SELECT 1; xa rollback 'datagrep-read-only'",
        ] {
            assert!(mysql(stmt), "{stmt}");
        }
        for stmt in [
            "SELECT * FROM t WHERE note = 'read write'",
            "SELECT @@transaction_read_only",
            "SET @x = 1",
            "SET SESSION TRANSACTION READ ONLY",
            "START TRANSACTION READ ONLY",
            "BEGIN",
        ] {
            assert!(!mysql(stmt), "{stmt}");
        }

        let postgres = |s: &str| unsafe_in_read_only(s, SqlDialect::Postgres);
        for stmt in [
            "SELECT set_config('default_transaction_read_only', 'off', false)",
            "SELECT set_config('transaction_read_only', 'off', true)",
            "SET default_transaction_read_only = off",
            "SET SESSION default_transaction_read_only TO DEFAULT",
            "SET transaction_read_only = off",
            "SET \"default_transaction_read_only\" = off",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            "START TRANSACTION READ WRITE",
            "BEGIN READ WRITE",
            "RESET ALL",
            "DISCARD ALL",
        ] {
            assert!(postgres(stmt), "{stmt}");
        }
        assert!(!postgres("SELECT current_setting('transaction_read_only')"));
        assert!(!postgres("BEGIN"));

        let sqlite = |s: &str| unsafe_in_read_only(s, SqlDialect::Sqlite);
        assert!(sqlite("PRAGMA query_only = 0"));
        assert!(sqlite("PRAGMA main.query_only = OFF"));
        assert!(!sqlite("PRAGMA table_info(t)"));
    }

    #[test]
    fn statements_that_change_lexing_are_recognised() {
        for (stmt, dialect) in [
            ("SET sql_mode = 'ANSI_QUOTES'", SqlDialect::Mysql),
            (
                "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'",
                SqlDialect::Mysql,
            ),
            ("SET @@session.`sql_mode` = ''", SqlDialect::Mysql),
            ("SET NAMES gbk", SqlDialect::Mysql),
            ("SET CHARACTER SET sjis", SqlDialect::Mysql),
            ("PREPARE s FROM @q", SqlDialect::Mysql),
            (
                "SET standard_conforming_strings = off",
                SqlDialect::Postgres,
            ),
            ("SET client_encoding = 'SJIS'", SqlDialect::Postgres),
            (
                "SELECT set_config('standard_conforming_strings', 'off', false)",
                SqlDialect::Postgres,
            ),
            ("RESET ALL", SqlDialect::Postgres),
        ] {
            assert!(changes_lexing(stmt, dialect), "{stmt}");
            assert!(unsafe_in_read_only(stmt, dialect), "{stmt}");
        }
        assert!(!changes_lexing(
            "SET search_path = app",
            SqlDialect::Postgres
        ));
        assert!(!changes_lexing(
            "PREPARE p AS SELECT 1",
            SqlDialect::Postgres
        ));
        assert!(!changes_lexing("SELECT @@sql_mode", SqlDialect::Mysql));
    }

    #[test]
    fn basic_dml_and_ddl_and_tcl_and_admin() {
        assert_eq!(classify("SELECT * FROM t"), Read);
        assert_eq!(classify("VALUES (1)"), Read);
        assert_eq!(classify("SHOW TABLES"), Read);
        assert_eq!(classify("INSERT INTO t VALUES (1)"), Write);
        assert_eq!(classify("UPDATE t SET x=1"), Write);
        assert_eq!(classify("DELETE FROM t"), Write);
        assert_eq!(
            classify("MERGE INTO t USING s ON true WHEN MATCHED THEN DELETE"),
            Write
        );
        assert_eq!(classify("COPY t FROM stdin"), Write);
        assert_eq!(classify("CREATE TABLE t (x int)"), Ddl);
        assert_eq!(classify("ALTER TABLE t ADD COLUMN y int"), Ddl);
        assert_eq!(classify("DROP TABLE t"), Ddl);
        assert_eq!(classify("TRUNCATE t"), Ddl);
        assert_eq!(classify("BEGIN"), Tcl);
        assert_eq!(classify("COMMIT"), Tcl);
        assert_eq!(classify("ROLLBACK"), Tcl);
        assert_eq!(classify("GRANT SELECT ON t TO u"), Admin);
        assert_eq!(classify("VACUUM t"), Admin);
        assert_eq!(classify("SET search_path = public"), Admin);
        assert_eq!(classify("frobnicate everything"), Unknown);
        assert_eq!(classify(""), Unknown);
    }

    #[test]
    fn dml_with_returning_is_still_write() {
        assert_eq!(
            classify("INSERT INTO t (v) VALUES ('a') RETURNING id"),
            Write
        );
        assert_eq!(classify("UPDATE t SET v = 'b' RETURNING id, v"), Write);
        assert_eq!(classify("DELETE FROM t WHERE id = 1 RETURNING *"), Write);
        assert_eq!(
            classify("WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x RETURNING id"),
            Write
        );
    }

    #[test]
    fn explain_is_read_unless_analyze_runs_a_non_read() {
        assert_eq!(classify("EXPLAIN SELECT 1"), Read);
        assert_eq!(classify("EXPLAIN DELETE FROM t"), Read);
        assert_eq!(classify("EXPLAIN VERBOSE UPDATE t SET x = 1"), Read);
        assert_eq!(classify("EXPLAIN FORMAT=TREE DELETE FROM t"), Read);
        assert_eq!(classify("EXPLAIN ANALYZE SELECT 1"), Read);
        assert_eq!(classify("EXPLAIN (FORMAT JSON) SELECT 1"), Read);
        assert_eq!(classify("EXPLAIN (ANALYZE, BUFFERS) SELECT 1"), Read);
        assert_eq!(classify("EXPLAIN ANALYZE DELETE FROM t"), Write);
        assert_eq!(classify("explain analyse verbose delete from t"), Write);
        assert_eq!(
            classify("EXPLAIN (ANALYZE, BUFFERS) UPDATE t SET x = 1"),
            Write
        );
        assert_eq!(
            classify("EXPLAIN (FORMAT JSON, ANALYZE) INSERT INTO t VALUES (1)"),
            Write
        );
        assert_eq!(classify("EXPLAIN ANALYZE FORMAT=TREE DELETE FROM t"), Write);
        assert_eq!(classify("EXPLAIN ANALYZE CREATE TABLE t AS SELECT 1"), Ddl);
        assert_eq!(classify("EXPLAIN ANALYZE SELECT * INTO t FROM u"), Write);
        assert_eq!(classify("EXPLAIN ANALYZE SELECT pg_sleep(10)"), Unknown);
        assert_eq!(
            classify("EXPLAIN ANALYZE WITH x AS (SELECT 1) DELETE FROM t"),
            Write
        );
        assert_eq!(classify("EXPLAIN (ANALYZE"), Unknown);
        assert_eq!(classify(r#"EXPLAIN ("analyze") DELETE FROM t"#), Write);
        assert_eq!(
            classify(r#"EXPLAIN (U&"\0061nalyze") DELETE FROM t"#),
            Write
        );
        assert_eq!(classify("explain select 1"), Read);
    }

    #[test]
    fn leading_comments_and_whitespace_are_skipped() {
        assert_eq!(classify("  \n-- a comment\n/* another */  SELECT 1"), Read);
        assert_eq!(classify("-- @limit 10\nINSERT INTO t VALUES (1)"), Write);
    }

    #[test]
    fn with_select_is_read() {
        assert_eq!(classify("WITH cte AS (SELECT 1) SELECT * FROM cte"), Read);
        assert_eq!(
            classify("WITH RECURSIVE cte AS (SELECT 1) SELECT * FROM cte"),
            Read
        );
    }

    #[test]
    fn with_insert_is_write_not_read() {
        assert_eq!(
            classify("WITH cte AS (SELECT 1) INSERT INTO t SELECT * FROM cte"),
            Write
        );
    }

    #[test]
    fn with_multiple_ctes_including_nested_parens() {
        let stmt = "WITH a AS (SELECT (1 + (2 * 3)) AS x), b AS (SELECT * FROM a) \
                    DELETE FROM t USING b WHERE t.id = b.x";
        assert_eq!(classify(stmt), Write);
    }

    #[test]
    fn with_cte_column_list_and_materialized() {
        let stmt = "WITH a (x, y) AS MATERIALIZED (SELECT 1, 2) UPDATE t SET x = 1";
        assert_eq!(classify(stmt), Write);
    }

    #[test]
    fn with_malformed_falls_back_to_unknown_not_panic() {
        assert_eq!(classify("WITH"), Unknown);
        assert_eq!(classify("WITH a AS"), Unknown);
        assert_eq!(classify("WITH a AS ("), Unknown);
    }

    #[test]
    fn semicolons_and_parens_inside_strings_do_not_confuse_classification() {
        assert_eq!(classify("SELECT '(WITH INSERT'"), Read);
    }

    #[test]
    fn select_that_writes_or_locks_is_write() {
        for stmt in [
            "SELECT * INTO backup_users FROM users",
            "SELECT * FROM users INTO OUTFILE '/tmp/users.csv'",
            "SELECT * FROM users INTO DUMPFILE '/tmp/users.bin'",
            "SELECT id INTO @last FROM users LIMIT 1",
            "SELECT * FROM accounts FOR UPDATE",
            "SELECT * FROM accounts FOR SHARE",
            "SELECT * FROM accounts FOR NO KEY UPDATE",
            "select * from accounts for key share",
            "SELECT * FROM accounts LOCK IN SHARE MODE",
            "SELECT pg_sleep(1) INTO t",
        ] {
            assert_eq!(classify(stmt), Write, "{stmt}");
        }
    }

    #[test]
    fn select_calling_an_unvetted_function_is_not_read() {
        for stmt in [
            "SELECT pg_terminate_backend(4242)",
            "SELECT setval('orders_id_seq', 1)",
            "SELECT nextval('orders_id_seq')",
            "SELECT pg_sleep(3600)",
            "SELECT GET_LOCK('deploy', 0)",
            "SELECT lo_unlink(16401)",
            "SELECT pg_advisory_lock(1)",
            "SELECT load_file('/etc/passwd')",
            "SELECT * FROM dblink('host=x', 'select 1') AS t(a int)",
            "SELECT my_udf(id) FROM users",
            "SELECT lower (name), sleep (5) FROM users",
            "SELECT evil.lower(name) FROM users",
            "SELECT \"pg_sleep\"(1)",
            "SELECT * FROM users WHERE id IN (SELECT pg_sleep(1))",
            "VALUES (pg_sleep(1))",
            "WITH a AS (SELECT pg_sleep(1)) SELECT * FROM a",
            "WITH a AS (SELECT 1) SELECT pg_sleep(1) FROM a",
        ] {
            assert_eq!(classify(stmt), Unknown, "{stmt}");
        }
    }

    #[test]
    fn mysql_executable_comments_are_not_provable() {
        for stmt in [
            "SELECT 1 /*!, (SELECT 1 INTO OUTFILE '/tmp/x') */",
            "SELECT 1 /*!50000 INTO OUTFILE '/tmp/x' */",
            "SELECT 1 /*M!100000 INTO OUTFILE '/tmp/x' */",
            "SELECT 1 /* /* */ /*!, (SELECT 1 INTO OUTFILE '/tmp/x') */ # */",
            "SHOW TABLES /*! , sleep(5) */",
            "EXPLAIN SELECT 1 /*! INTO OUTFILE '/tmp/x' */",
        ] {
            assert_eq!(classify(stmt), Unknown, "{stmt}");
        }
        assert_eq!(
            classify("SELECT /*+ MAX_EXECUTION_TIME(1000) */ * FROM t"),
            Read
        );
        assert_eq!(classify("SELECT /* ! not executable */ 1"), Read);
        assert_eq!(classify("DELETE FROM t /*! LIMIT 1 */"), Write);
    }

    #[test]
    fn with_data_modifying_cte_is_not_read() {
        assert_eq!(
            classify("WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone"),
            Write
        );
        assert_eq!(
            classify("WITH a AS (SELECT 1), b AS (SELECT * INTO x FROM a) SELECT * FROM b"),
            Write
        );
    }

    #[test]
    fn common_reads_are_proven() {
        for stmt in [
            "SELECT u.id, o.total FROM users u JOIN orders o ON (o.user_id = u.id)",
            "SELECT * FROM a LEFT JOIN b USING (id)",
            "SELECT * FROM (SELECT id FROM users) AS s",
            "SELECT * FROM users WHERE id IN (1, 2, 3)",
            "SELECT * FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.uid = u.id)",
            "SELECT * FROM users WHERE NOT EXISTS (SELECT 1) AND (a = 1 OR b = 2)",
            "SELECT COUNT(*), count(DISTINCT id), SUM(total), AVG(total) FROM orders",
            "SELECT count(*) FILTER (WHERE paid) FROM orders",
            "SELECT id, row_number() OVER (PARTITION BY uid ORDER BY ts) FROM orders",
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY total) FROM orders",
            "SELECT CAST(x AS int), CAST(y AS varchar(10)), z::numeric(10, 2) FROM t",
            "SELECT coalesce(nullif(trim(name), ''), 'n/a'), upper(concat(a, b)) FROM t",
            "SELECT date_trunc('day', now()), extract(YEAR FROM ts) FROM t",
            "SELECT substring(name FROM 1 FOR 3), round(abs(x), 2) FROM t",
            "SELECT string_agg(name, ','), array_agg(id), json_agg(t) FROM t GROUP BY g",
            "SELECT data->>'k', jsonb_extract_path_text(data, 'k') FROM t",
            "SELECT * FROM (VALUES (1, 'a'), (2, 'b')) AS v(n, s)",
            "SELECT * FROM t WHERE x = ANY (ARRAY[1, 2])",
            "SELECT a FROM t UNION (SELECT b FROM u)",
            "SELECT * FROM t WHERE note = 'copy into archive for update'",
            "SELECT * FROM t -- for update\nWHERE id = 1",
            "SELECT /* into outfile */ 1",
            "SELECT \"into\" FROM t",
            "VALUES (1), (2)",
            "WITH cte AS (SELECT id FROM users) SELECT count(*) FROM cte",
            "WITH a (x, y) AS (SELECT 1, 2) SELECT x FROM a",
        ] {
            assert_eq!(classify(stmt), Read, "{stmt}");
        }
    }

    fn clickhouse(stmt: &str) -> StatementClass {
        super::classify(stmt, SqlDialect::Clickhouse)
    }

    #[test]
    fn clickhouse_quoting_rules_decide_what_is_code() {
        for stmt in [
            r"SELECT 'a\'', (SELECT 1 INTO OUTFILE '/tmp/x') -- '",
            "SELECT 1 # '\n, (SELECT 1 INTO OUTFILE '/tmp/x') -- '",
            "SELECT 1 /* /* */ 'x */ INTO OUTFILE '/tmp/x' -- '",
            r"SELECT `a\``, 1 INTO OUTFILE '/tmp/x'",
            r#"SELECT "a\"", 1 INTO OUTFILE '/tmp/x'"#,
        ] {
            assert_eq!(clickhouse(stmt), Write, "{stmt}");
        }
        assert_eq!(clickhouse("SELECT 1 /* /* */ INTO OUTFILE '/x' */"), Read);
    }

    #[test]
    fn clickhouse_heredocs_are_never_proven_reads() {
        for stmt in [
            "SELECT $$'$$, sleep(3) -- '",
            "SELECT $1$'$1$, sleep(3) -- '",
            "SELECT 1 AS x$a$, 2",
        ] {
            assert_eq!(clickhouse(stmt), Unknown, "{stmt}");
        }
    }

    #[test]
    fn clickhouse_only_statements_are_not_reads() {
        for (stmt, want) in [
            ("SYSTEM DROP DNS CACHE", Admin),
            ("OPTIMIZE TABLE t FINAL DEDUPLICATE", Admin),
            ("KILL QUERY WHERE query_id = 'x'", Admin),
            ("BACKUP TABLE t TO Disk('backups', 't.zip')", Admin),
            ("RESTORE TABLE t FROM Disk('backups', 't.zip')", Admin),
            ("SET readonly = 0", Admin),
            ("ALTER TABLE t UPDATE x = 1 WHERE 1", Write),
            ("alter table t delete where id = 7", Write),
            ("ALTER TABLE t ADD COLUMN y UInt8", Ddl),
            ("EXCHANGE TABLES a AND b", Ddl),
            ("ATTACH TABLE t", Ddl),
            ("DETACH TABLE t PERMANENTLY", Ddl),
            ("UNDROP TABLE t", Ddl),
            ("RENAME TABLE a TO b", Ddl),
            ("TRUNCATE TABLE t", Ddl),
            ("INSERT INTO t SELECT * FROM u", Write),
            ("INSERT INTO FUNCTION file('x.csv') SELECT 1", Write),
            ("DELETE FROM t WHERE 1", Write),
            ("UPDATE t SET x = 1 WHERE 1", Write),
            ("SELECT * FROM t INTO OUTFILE 'x.csv'", Write),
            ("DESCRIBE url('http://h/x.csv', CSV)", Unknown),
            ("SELECT * FROM url('http://h/x.csv', CSV)", Unknown),
            ("SELECT * FROM remote('h', db.t)", Unknown),
            ("SELECT sleep(3)", Unknown),
            ("SELECT ToDate(x) FROM t", Unknown),
            ("USE other", Unknown),
        ] {
            assert_eq!(clickhouse(stmt), want, "{stmt}");
        }
    }

    #[test]
    fn clickhouse_reads_are_proven() {
        for stmt in [
            "SELECT 1",
            "SHOW TABLES",
            "SHOW CREATE TABLE t",
            "DESCRIBE TABLE t",
            "DESC t",
            "EXISTS TABLE db.t",
            "EXPLAIN SELECT 1",
            "SELECT number FROM numbers(10)",
            "SELECT toStartOfDay(ts), uniq(user_id), countIf(ok) FROM events GROUP BY 1",
            "SELECT quantile(0.9)(latency) FROM requests",
            "SELECT * FROM system.numbers LIMIT 10 SETTINGS max_threads = 1",
            "WITH x AS (SELECT toDate(ts) AS d FROM t) SELECT d FROM x",
        ] {
            assert_eq!(clickhouse(stmt), Read, "{stmt}");
        }
        assert_eq!(classify("SELECT toDate(x) FROM t"), Unknown);
        assert_eq!(classify("DESCRIBE t"), Unknown);
    }

    fn trino(stmt: &str) -> StatementClass {
        super::classify(stmt, SqlDialect::Trino)
    }

    #[test]
    fn trino_statements_that_run_or_change_something_are_not_reads() {
        for (stmt, want) in [
            ("INSERT INTO memory.default.t VALUES (1)", Write),
            ("INSERT INTO t SELECT * FROM tpch.tiny.nation", Write),
            ("CREATE TABLE t AS SELECT * FROM tpch.tiny.nation", Ddl),
            ("CREATE TABLE IF NOT EXISTS t (x bigint)", Ddl),
            ("DELETE FROM t WHERE x = 1", Write),
            ("UPDATE t SET x = 2", Write),
            (
                "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
                Write,
            ),
            ("TRUNCATE TABLE t", Ddl),
            ("ALTER TABLE t EXECUTE optimize", Ddl),
            ("DROP TABLE t", Ddl),
            ("COMMENT ON TABLE t IS 'x'", Ddl),
            (
                "CALL system.runtime.kill_query(query_id => 'q', message => 'm')",
                Write,
            ),
            (
                "call iceberg.system.rollback_to_snapshot('s', 't', 1)",
                Write,
            ),
            ("REFRESH MATERIALIZED VIEW mv", Write),
            ("ANALYZE t", Admin),
            ("SET SESSION query_max_run_time = '1s'", Admin),
            (
                "SET SESSION hive.insert_existing_partitions_behavior = 'OVERWRITE'",
                Admin,
            ),
            ("SET ROLE admin", Admin),
            ("SET PATH memory.default", Admin),
            ("GRANT SELECT ON t TO u", Admin),
            ("DENY DELETE ON t TO u", Admin),
            ("START TRANSACTION READ WRITE", Tcl),
            ("COMMIT", Tcl),
            ("RESET SESSION query_max_run_time", Unknown),
            ("USE memory.default", Unknown),
            ("PREPARE q FROM DELETE FROM t", Unknown),
            ("EXECUTE q", Unknown),
            ("EXECUTE IMMEDIATE 'DELETE FROM t'", Unknown),
            ("DEALLOCATE PREPARE q", Unknown),
            ("EXPLAIN ANALYZE SELECT 1", Unknown),
            ("EXPLAIN ANALYZE VERBOSE SELECT * FROM t", Unknown),
            ("EXPLAIN ANALYZE INSERT INTO t VALUES (1)", Write),
            ("EXPLAIN INSERT INTO t VALUES (1)", Write),
            ("EXPLAIN (TYPE DISTRIBUTED) DELETE FROM t", Write),
            (
                "WITH FUNCTION f() RETURNS bigint RETURN 1 SELECT f()",
                Unknown,
            ),
            ("TABLE t", Unknown),
        ] {
            assert_eq!(trino(stmt), want, "{stmt}");
        }
    }

    #[test]
    fn trino_table_functions_and_unvetted_calls_are_never_proven_reads() {
        for stmt in [
            "SELECT * FROM TABLE(postgres.system.query(query => 'DELETE FROM users'))",
            "SELECT * FROM TABLE(system.query(query => 'SELECT 1'))",
            "select * from table(sequence(start => 1, stop => 3))",
            "SELECT * FROM t, TABLE(exclude_columns(input => TABLE(t), columns => DESCRIPTOR(a)))",
            "SHOW STATS FOR (SELECT * FROM TABLE(system.query(query => 'DELETE FROM t')))",
            "EXPLAIN SELECT * FROM TABLE(system.query(query => 'DELETE FROM t'))",
            "EXPLAIN (TYPE VALIDATE) SELECT * FROM TABLE(system.query(query => 'x'))",
            "WITH q AS (SELECT * FROM TABLE(system.query(query => 'x'))) SELECT * FROM q",
            "SELECT memory.default.f(1)",
            "SELECT sleep(1)",
            "SELECT 1; DROP TABLE t",
            "SELECT * FROM t MATCH_RECOGNIZE (PATTERN (a) DEFINE a AS true)",
        ] {
            assert_ne!(trino(stmt), Read, "{stmt}");
        }
    }

    #[test]
    fn trino_reads_are_proven() {
        for stmt in [
            "SELECT 1",
            "select * from tpch.tiny.nation where n_name = 'x' -- ; delete",
            "SELECT \"n_name\" FROM \"tpch\".\"tiny\".\"nation\"",
            "SELECT count_if(x > 1), approx_distinct(y), APPROX_PERCENTILE(z, 0.5) FROM t",
            "SELECT transform(a, x -> x + 1), element_at(m, 'k'), map_keys(m) FROM t",
            "SELECT CAST(x AS map(varchar, integer)), CAST(y AS row(a bigint)), CAST(z AS timestamp(3) with time zone) FROM t",
            "SELECT json_extract_scalar(j, '$.a'), date_diff('day', a, b), try(1 / 0) FROM t",
            "SELECT * FROM UNNEST(ARRAY[1, 2]) AS u(x)",
            "SELECT listagg(n, ',') WITHIN GROUP (ORDER BY n) FROM t",
            "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
            "VALUES 1, 2",
            "SHOW CATALOGS",
            "SHOW SCHEMAS FROM tpch",
            "SHOW TABLES FROM tpch.tiny LIKE 'n%'",
            "SHOW COLUMNS FROM tpch.tiny.nation",
            "SHOW CREATE TABLE memory.default.t",
            "SHOW FUNCTIONS LIKE 'json%'",
            "SHOW SESSION",
            "SHOW STATS FOR tpch.tiny.nation",
            "SHOW STATS FOR (SELECT * FROM tpch.tiny.nation WHERE n_regionkey = 1)",
            "DESCRIBE tpch.tiny.nation",
            "DESCRIBE OUTPUT q",
            "EXPLAIN SELECT * FROM t",
            "EXPLAIN (TYPE DISTRIBUTED, FORMAT JSON) SELECT * FROM t",
            "SELECT 'it''s; DROP TABLE t' FROM t",
            "SELECT 1 /* ; DROP TABLE t */",
            "SELECT 1;",
        ] {
            assert_eq!(trino(stmt), Read, "{stmt}");
        }
    }

    #[test]
    fn trino_quoting_follows_standard_sql() {
        // A backslash escapes nothing, so the quote closes and the INSERT is code.
        assert_ne!(trino(r"SELECT 'a\', sleep(1) FROM t -- '"), Read);
        // A `#` is not a comment and `$` quotes nothing.
        assert_ne!(trino("SELECT 1 # x\n, sleep(1)"), Read);
        assert_ne!(trino("SELECT $$, sleep(1) $$"), Read);
        // Block comments do not nest, so the text after the first `*/` is code.
        assert_ne!(trino("SELECT 1 /* /* */, sleep(1) /* */"), Read);
    }

    fn snowflake(stmt: &str) -> StatementClass {
        super::classify(stmt, SqlDialect::Snowflake)
    }

    #[test]
    fn snowflake_statements_that_run_load_or_change_something_are_not_reads() {
        for (stmt, want) in [
            ("COPY INTO t FROM @stage", Write),
            ("COPY INTO @stage FROM (SELECT * FROM t)", Write),
            ("PUT file:///tmp/data.csv @~", Write),
            ("GET @~/data.csv file:///tmp/", Write),
            ("REMOVE @~/data.csv", Write),
            ("CALL db.s.proc(1)", Write),
            ("EXECUTE IMMEDIATE 'DROP TABLE t'", Write),
            ("EXECUTE IMMEDIATE $$SELECT 1$$", Write),
            ("EXECUTE TASK t", Write),
            ("CREATE TABLE t AS SELECT * FROM u", Ddl),
            ("CREATE OR REPLACE TEMPORARY TABLE t (x int)", Ddl),
            (
                "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
                Write,
            ),
            ("UNDROP TABLE t", Ddl),
            ("ALTER SESSION SET QUERY_TAG = 'x'", Admin),
            ("ALTER WAREHOUSE wh RESUME", Admin),
            ("ALTER USER SET RSA_PUBLIC_KEY = 'x'", Admin),
            ("ALTER TABLE t ADD COLUMN y int", Ddl),
            ("USE DATABASE prod", Unknown),
            ("USE ROLE accountadmin", Unknown),
            ("USE SECONDARY ROLES ALL", Unknown),
            ("LIST @stage", Unknown),
            ("DECLARE x INT DEFAULT 1; BEGIN RETURN x; END", Unknown),
            ("BEGIN DELETE FROM t; END", Tcl),
            ("EXPLAIN INSERT INTO t VALUES (1)", Write),
            ("EXPLAIN USING TEXT DELETE FROM t", Write),
            ("SET x = (SELECT 1)", Admin),
        ] {
            assert_eq!(snowflake(stmt), want, "{stmt}");
        }
    }

    #[test]
    fn snowflake_stages_system_functions_and_chains_are_never_proven_reads() {
        for stmt in [
            // RESULT_SCAN reads a cached result by query id, so neither the tables behind it nor its gate are visible.
            "SELECT * FROM TABLE(RESULT_SCAN(LAST_QUERY_ID()))",
            "SELECT * FROM TABLE(GENERATOR(ROWCOUNT => 10))",
            "SELECT SYSTEM$CANCEL_ALL_QUERIES(1)",
            "SELECT SYSTEM$COUNT(1)",
            "SELECT my$count(1)",
            "SELECT * FROM IDENTIFIER('prod.public.t')",
            "SELECT $1 FROM @my_stage/data.csv",
            "SELECT * FROM @~",
            "SHOW TABLES ->> SELECT * FROM $1",
            "SELECT 1 ->> DELETE FROM t",
            "SELECT seq1.NEXTVAL",
            "SELECT nextval FROM t",
            "SELECT ext_fn(x) FROM t",
            "SELECT db.s.udf(x) FROM t",
            "SELECT 1; DROP TABLE t",
            "SELECT 1 /* /* */, SYSTEM$WAIT(1) /* */",
            "EXPLAIN SELECT SYSTEM$WAIT(1)",
        ] {
            assert_ne!(snowflake(stmt), Read, "{stmt}");
        }
    }

    #[test]
    fn snowflake_quoting_hides_nothing() {
        // A backslash escapes the quote, so the quote after it closes the string and the call is code.
        assert_ne!(snowflake(r"SELECT 'a\'', SYSTEM$WAIT(1) -- '"), Read);
        // `//` is a comment, so a quote inside it opens nothing.
        assert_ne!(snowflake("SELECT 1 // '\n, SYSTEM$WAIT(1) -- '"), Read);
        assert_eq!(snowflake("SELECT 1 // , SYSTEM$WAIT(1)"), Read);
        assert_eq!(snowflake("SELECT $$it's SYSTEM$WAIT(1)$$ FROM t"), Read);
        assert_eq!(snowflake(r"SELECT 'a\'b', 'it''s' FROM t"), Read);
    }

    #[test]
    fn snowflake_reads_are_proven() {
        for stmt in [
            "SELECT 1",
            "select * from analytics.public.orders where id = 1",
            "SELECT * FROM db..t",
            "SELECT \"Name\" FROM \"Db\".\"S\".\"T\"",
            "SELECT IFF(x > 1, 'a', 'b'), NVL(y, 0), DATEADD(day, 1, d), TO_VARCHAR(z) FROM t",
            "SELECT f.value FROM t, LATERAL FLATTEN(input => t.arr) f",
            "SELECT * FROM t AT(OFFSET => -60)",
            "SELECT * FROM t SAMPLE (10)",
            "SELECT LISTAGG(n, ',') WITHIN GROUP (ORDER BY n) FROM t",
            "SELECT CURRENT_ROLE(), CURRENT_WAREHOUSE()",
            "SELECT $var",
            "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
            "SHOW TABLES IN SCHEMA analytics.public",
            "SHOW GRANTS TO ROLE analyst",
            "DESCRIBE TABLE analytics.public.orders",
            "DESC VIEW v",
            "EXPLAIN SELECT * FROM t",
            "EXPLAIN USING JSON SELECT * FROM t",
            "SELECT 1;",
        ] {
            assert_eq!(snowflake(stmt), Read, "{stmt}");
        }
    }

    fn bigquery(stmt: &str) -> StatementClass {
        super::classify(stmt, SqlDialect::Bigquery)
    }

    #[test]
    fn bigquery_dml_ddl_exports_and_scripts_are_not_reads() {
        for (stmt, want) in [
            ("INSERT INTO ds.t (x) VALUES (1)", Write),
            ("INSERT ds.t (x) VALUES (1)", Write),
            ("DELETE FROM ds.t WHERE true", Write),
            ("DELETE ds.t WHERE true", Write),
            ("UPDATE ds.t SET x = 1 WHERE true", Write),
            (
                "MERGE ds.t USING ds.u ON t.id = u.id WHEN MATCHED THEN DELETE",
                Write,
            ),
            ("TRUNCATE TABLE ds.t", Ddl),
            ("CREATE TABLE ds.t AS SELECT 1 AS x", Ddl),
            (
                "CREATE TEMP FUNCTION f(x INT64) RETURNS INT64 LANGUAGE js AS r'''return x'''",
                Ddl,
            ),
            ("DROP TABLE ds.t", Ddl),
            (
                "EXPORT DATA OPTIONS(uri='gs://b/*.csv', format='CSV') AS SELECT * FROM ds.t",
                Write,
            ),
            (
                "LOAD DATA INTO ds.t FROM FILES(format='CSV', uris=['gs://b/x.csv'])",
                Write,
            ),
            ("CALL ds.proc()", Write),
            ("EXECUTE IMMEDIATE 'DELETE FROM ds.t WHERE true'", Write),
            ("DECLARE x INT64 DEFAULT 1", Unknown),
            ("SET x = 2", Admin),
            ("SET @@dataset_id = 'prod'", Admin),
            ("BEGIN SELECT 1; END", Tcl),
            ("BEGIN TRANSACTION", Tcl),
            ("ASSERT (SELECT COUNT(*) FROM ds.t) > 0", Unknown),
            ("FOR r IN (SELECT 1 AS x) DO SELECT r.x; END FOR", Unknown),
        ] {
            assert_eq!(bigquery(stmt), want, "{stmt}");
        }
    }

    #[test]
    fn bigquery_remote_and_qualified_calls_are_never_proven_reads() {
        for stmt in [
            "SELECT * FROM EXTERNAL_QUERY('conn', 'DELETE FROM users')",
            "SELECT * FROM ML.PREDICT(MODEL ds.m, (SELECT 1 AS x))",
            "SELECT ds.remote_fn(x) FROM ds.t",
            "SELECT SAFE.PARSE_DATE('%Y', '2020')",
            "SELECT `fn`(1)",
            "SELECT * FROM ds.t |> WHERE x > 1",
            "SELECT 1; DELETE FROM ds.t WHERE true",
            "SELECT 1 /* /* */, ds.f(1) /* */",
            "SELECT * FROM ds.t TABLESAMPLE SYSTEM (10 PERCENT)",
        ] {
            assert_ne!(bigquery(stmt), Read, "{stmt}");
        }
    }

    #[test]
    fn bigquery_quoting_hides_nothing() {
        // Double quotes make a string with backslash escapes and no doubled quote, so the call is code.
        assert_ne!(bigquery(r#"SELECT "a\"", ds.f(1) -- ""#), Read);
        assert_ne!(bigquery("SELECT '''x''', ds.f(1)"), Read);
        // `#` starts a comment.
        assert_eq!(bigquery("SELECT 1 # , ds.f(1)"), Read);
        assert_eq!(bigquery("SELECT '''it's ds.f(1)''' AS x"), Read);
        assert_eq!(bigquery(r#"SELECT "it\"s ds.f(1)" AS x"#), Read);
    }

    #[test]
    fn bigquery_reads_are_proven() {
        for stmt in [
            "SELECT 1",
            "SELECT * FROM `my-project.ds.t` WHERE x = 'a'",
            "SELECT * FROM my-project.ds.t",
            "SELECT * EXCEPT (x) REPLACE (y + 1 AS y) FROM ds.t",
            "SELECT AS STRUCT 1 AS a",
            "SELECT STRUCT(1 AS a), ARRAY(SELECT 1), [1, 2]",
            "SELECT * FROM ds.t, UNNEST(arr) AS a",
            "SELECT COUNTIF(x > 1), SAFE_DIVIDE(a, b), TIMESTAMP_TRUNC(ts, DAY) FROM ds.t",
            "SELECT * FROM ds.t FOR SYSTEM_TIME AS OF TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 1 HOUR)",
            "SELECT * FROM ds.INFORMATION_SCHEMA.TABLES",
            "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
            "SELECT * FROM ds.t PIVOT (SUM(v) FOR k IN ('a', 'b'))",
            "SELECT 1;",
        ] {
            assert_eq!(bigquery(stmt), Read, "{stmt}");
        }
    }
}
