use datagrep_api::SqlDialect;
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chunk {
    Code(Range<usize>),
    Quoted(Range<usize>, QuoteKind),
    Comment(Range<usize>),
}

impl Chunk {
    pub fn range(&self) -> Range<usize> {
        match self {
            Chunk::Code(r) | Chunk::Quoted(r, _) | Chunk::Comment(r) => r.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteKind {
    SingleString,
    DoubleIdent,
    Backtick,
    Bracket,
    DollarQuote,
}

pub fn lex_chunks(src: &str, dialect: SqlDialect) -> Vec<Chunk> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut chunks = Vec::new();
    let mut code_start = 0usize;
    let mut i = 0usize;
    let mysql_like = matches!(dialect, SqlDialect::Mysql | SqlDialect::Clickhouse);
    let bigquery = dialect == SqlDialect::Bigquery;

    macro_rules! flush_code {
        ($end:expr) => {
            if code_start < $end {
                chunks.push(Chunk::Code(code_start..$end));
            }
        };
    }

    while i < len {
        let b = bytes[i];
        match b {
            b'\'' | b'"' if bigquery => {
                flush_code!(i);
                let end = scan_bigquery_string(bytes, i);
                chunks.push(Chunk::Quoted(i..end, QuoteKind::SingleString));
                i = end;
                code_start = i;
            }
            b'\'' => {
                flush_code!(i);
                let backslash_escapes = mysql_like
                    || dialect == SqlDialect::Snowflake
                    || (dialect == SqlDialect::Postgres && is_escape_string_prefix(bytes, i));
                let end = scan_simple_quoted(bytes, i, b'\'', backslash_escapes);
                chunks.push(Chunk::Quoted(i..end, QuoteKind::SingleString));
                i = end;
                code_start = i;
            }
            b'"' => {
                flush_code!(i);
                let end = scan_simple_quoted(bytes, i, b'"', mysql_like);
                chunks.push(Chunk::Quoted(i..end, QuoteKind::DoubleIdent));
                i = end;
                code_start = i;
            }
            b'`' if mysql_like || bigquery || dialect == SqlDialect::Sqlite => {
                flush_code!(i);
                let backslash_escapes =
                    matches!(dialect, SqlDialect::Clickhouse | SqlDialect::Bigquery);
                let end = scan_simple_quoted(bytes, i, b'`', backslash_escapes);
                chunks.push(Chunk::Quoted(i..end, QuoteKind::Backtick));
                i = end;
                code_start = i;
            }
            b'[' if matches!(dialect, SqlDialect::Sqlite | SqlDialect::Mssql) => {
                flush_code!(i);
                let end = scan_bracket_quoted(bytes, i);
                chunks.push(Chunk::Quoted(i..end, QuoteKind::Bracket));
                i = end;
                code_start = i;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') && starts_line_comment(bytes, i, dialect) => {
                flush_code!(i);
                let end = scan_line_comment(bytes, i);
                chunks.push(Chunk::Comment(i..end));
                i = end;
                code_start = i;
            }
            b'/' if dialect == SqlDialect::Snowflake && bytes.get(i + 1) == Some(&b'/') => {
                flush_code!(i);
                let end = scan_line_comment(bytes, i);
                chunks.push(Chunk::Comment(i..end));
                i = end;
                code_start = i;
            }
            b'#' if mysql_like || bigquery => {
                flush_code!(i);
                let end = scan_line_comment(bytes, i);
                chunks.push(Chunk::Comment(i..end));
                i = end;
                code_start = i;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                flush_code!(i);
                let nest = matches!(dialect, SqlDialect::Postgres | SqlDialect::Clickhouse);
                let end = scan_block_comment(bytes, i, nest);
                chunks.push(Chunk::Comment(i..end));
                i = end;
                code_start = i;
            }
            // Snowflake's `$$ ... $$` takes no tag; `$name` is a session variable.
            b'$' if dialect == SqlDialect::Snowflake
                && bytes.get(i + 1) == Some(&b'$')
                && !continues_identifier(bytes, i) =>
            {
                flush_code!(i);
                let (_, close_end) = try_scan_dollar_quote(bytes, i).unwrap_or((i + 2, len));
                chunks.push(Chunk::Quoted(i..close_end, QuoteKind::DollarQuote));
                i = close_end;
                code_start = i;
            }
            b'$' if dialect == SqlDialect::Postgres && !continues_identifier(bytes, i) => {
                if let Some((tag_end, close_end)) = try_scan_dollar_quote(bytes, i) {
                    flush_code!(i);
                    let _ = tag_end;
                    chunks.push(Chunk::Quoted(i..close_end, QuoteKind::DollarQuote));
                    i = close_end;
                    code_start = i;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    flush_code!(len);
    chunks
}

fn scan_simple_quoted(bytes: &[u8], start: usize, quote: u8, backslash_escapes: bool) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if backslash_escapes && bytes[i] == b'\\' {
            i += 2;
            continue;
        }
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

// GoogleSQL strings: `'`, `"` or a tripled quote, each with backslash escapes and no doubled quote.
fn scan_bigquery_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    if bytes.get(start + 1) != Some(&quote) || bytes.get(start + 2) != Some(&quote) {
        let mut i = start + 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b if b == quote => return i + 1,
                _ => i += 1,
            }
        }
        return bytes.len();
    }
    let mut i = start + 3;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i..].starts_with(&[quote; 3]) {
            return i + 3;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

// Postgres `E'...'`: the `E` must stand alone, or `SOME'x'` would count.
pub(super) fn is_escape_string_prefix(bytes: &[u8], quote: usize) -> bool {
    let Some(prefix) = quote.checked_sub(1) else {
        return false;
    };
    matches!(bytes[prefix], b'E' | b'e')
        && !prefix
            .checked_sub(1)
            .is_some_and(|p| is_ident_byte(bytes[p]))
}

// Postgres `U&'...'`, which the server refuses outright when standard_conforming_strings is off.
pub(super) fn is_unicode_string_prefix(bytes: &[u8], quote: usize) -> bool {
    let Some(prefix) = quote.checked_sub(2) else {
        return false;
    };
    bytes[prefix + 1] == b'&'
        && matches!(bytes[prefix], b'U' | b'u')
        && !prefix
            .checked_sub(1)
            .is_some_and(|p| is_ident_byte(bytes[p]))
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

// `a$$` is one identifier in Postgres, so only a number or a non-identifier byte may precede a dollar quote.
fn continues_identifier(bytes: &[u8], at: usize) -> bool {
    let start = bytes[..at]
        .iter()
        .rposition(|&b| !is_ident_byte(b))
        .map_or(0, |p| p + 1);
    start < at && !bytes[start].is_ascii_digit()
}

// MySQL needs whitespace or a control character after `--`; `--1` is two minus signs.
fn starts_line_comment(bytes: &[u8], start: usize, dialect: SqlDialect) -> bool {
    dialect != SqlDialect::Mysql
        || bytes
            .get(start + 2)
            .is_none_or(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

fn scan_bracket_quoted(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b']' {
            if bytes.get(i + 1) == Some(&b']') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    i
}

fn scan_line_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn scan_block_comment(bytes: &[u8], start: usize, nest: bool) -> usize {
    let mut i = start + 2;
    let mut depth = 1u32;
    while i < bytes.len() {
        if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else if nest && bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    i
}

fn is_dollar_tag_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_dollar_tag_continue(b: u8) -> bool {
    is_dollar_tag_start(b) || b.is_ascii_digit()
}

fn try_scan_dollar_quote(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    debug_assert_eq!(bytes[start], b'$');
    let mut j = start + 1;
    if bytes.get(j) != Some(&b'$') {
        if !bytes.get(j).copied().is_some_and(is_dollar_tag_start) {
            return None;
        }
        j += 1;
        while bytes.get(j).copied().is_some_and(is_dollar_tag_continue) {
            j += 1;
        }
        if bytes.get(j) != Some(&b'$') {
            return None;
        }
    }
    let tag_end = j + 1; // just past the opening tag's closing '$'
    let tag = &bytes[start + 1..j];
    // Search forward for the matching close: '$' + tag + '$'.
    let mut k = tag_end;
    while k < bytes.len() {
        if bytes[k] == b'$' {
            let candidate_end = k + 1 + tag.len();
            if bytes.len() > candidate_end
                && &bytes[k + 1..k + 1 + tag.len()] == tag
                && bytes[candidate_end] == b'$'
            {
                return Some((tag_end, candidate_end + 1));
            }
        }
        k += 1;
    }
    Some((tag_end, bytes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(src: &str, dialect: SqlDialect) -> Vec<Range<usize>> {
        lex_chunks(src, dialect)
            .into_iter()
            .filter_map(|c| match c {
                Chunk::Code(r) => Some(r),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn single_quote_escaping() {
        let src = "select 'it''s fine'";
        let chunks = lex_chunks(src, SqlDialect::Postgres);
        assert_eq!(
            chunks,
            vec![
                Chunk::Code(0..7),
                Chunk::Quoted(7..19, QuoteKind::SingleString),
            ]
        );
        assert_eq!(&src[7..19], "'it''s fine'");
    }

    #[test]
    fn nested_block_comment_postgres_only() {
        let src = "/* a /* b */ c */ select 1";
        let chunks = lex_chunks(src, SqlDialect::Postgres);
        // The whole "/* a /* b */ c */" must be ONE comment chunk.
        assert_eq!(chunks[0], Chunk::Comment(0..17));

        let mysql_chunks = lex_chunks(src, SqlDialect::Mysql);
        // MySQL doesn't nest: closes at the first `*/`.
        assert_eq!(mysql_chunks[0], Chunk::Comment(0..12));
    }

    #[test]
    fn dollar_quote_anonymous_and_tagged() {
        let src = "select $$a;b$$, $tag$c;d$tag$";
        let chunks = lex_chunks(src, SqlDialect::Postgres);
        let quoted: Vec<_> = chunks
            .iter()
            .filter_map(|c| match c {
                Chunk::Quoted(r, QuoteKind::DollarQuote) => Some(&src[r.clone()]),
                _ => None,
            })
            .collect();
        assert_eq!(quoted, vec!["$$a;b$$", "$tag$c;d$tag$"]);
    }

    #[test]
    fn dollar_inside_an_identifier_does_not_open_a_quote() {
        let src = "select 1 as a$$ into t from u as b$$";
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..src.len()]);
        let src = "select x$tag$ from t";
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..src.len()]);
        let src = "select 1$$a$$";
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..8]);
        let src = "select ($$a$$)";
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..8, 13..14]);
    }

    #[test]
    fn dollar_bind_param_is_not_a_dollar_quote() {
        let src = "select * from t where id = $1";
        let chunks = lex_chunks(src, SqlDialect::Postgres);
        assert!(chunks
            .iter()
            .all(|c| !matches!(c, Chunk::Quoted(_, QuoteKind::DollarQuote))));
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..src.len()]);
    }

    #[test]
    fn mysql_backtick_and_hash_comment() {
        let src = "select `col#name` # trailing comment\nfrom t";
        let chunks = lex_chunks(src, SqlDialect::Mysql);
        assert!(chunks
            .iter()
            .any(|c| matches!(c, Chunk::Quoted(_, QuoteKind::Backtick))));
        assert!(chunks.iter().any(|c| matches!(c, Chunk::Comment(_))));
    }

    #[test]
    fn mysql_strings_honour_backslash_escapes() {
        let src = r"select 'a\'', 1";
        assert_eq!(code(src, SqlDialect::Mysql), vec![0..7, 12..src.len()]);
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..7]);
        let src = r#"select "a\"", 1"#;
        assert_eq!(code(src, SqlDialect::Mysql), vec![0..7, 12..src.len()]);
    }

    #[test]
    fn mysql_double_dash_needs_whitespace_to_comment() {
        assert_eq!(code("select 1 --1", SqlDialect::Mysql), vec![0..12]);
        assert_eq!(code("select 1 -- c", SqlDialect::Mysql), vec![0..9]);
        assert_eq!(code("select 1 --\tc", SqlDialect::Mysql), vec![0..9]);
        assert_eq!(code("select 1 --", SqlDialect::Mysql), vec![0..9]);
        assert_eq!(code("select 1 --1", SqlDialect::Postgres), vec![0..9]);
    }

    #[test]
    fn postgres_escape_strings_honour_backslash_escapes() {
        let src = r"select E'a\'', 1";
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..8, 13..src.len()]);
        let src = r"select e'a\\', 1";
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..8, 13..src.len()]);
        // Only a standalone E prefixes; `some'..'` is an ordinary string.
        let src = r"select some'a\', 1";
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..11, 15..src.len()]);
        let src = r"select U&'a\', 1";
        assert_eq!(code(src, SqlDialect::Postgres), vec![0..9, 13..src.len()]);
    }

    #[test]
    fn sqlite_accepts_backtick_identifiers() {
        let src = "select `a'b` from t";
        let chunks = lex_chunks(src, SqlDialect::Sqlite);
        assert!(chunks.iter().any(
            |c| matches!(c, Chunk::Quoted(r, QuoteKind::Backtick) if &src[r.clone()] == "`a'b`")
        ));
    }

    #[test]
    fn sqlite_bracket_ident_with_escaped_bracket() {
        let src = "select [a]]b] from t";
        let chunks = lex_chunks(src, SqlDialect::Sqlite);
        let bracket = chunks
            .iter()
            .find_map(|c| match c {
                Chunk::Quoted(r, QuoteKind::Bracket) => Some(&src[r.clone()]),
                _ => None,
            })
            .unwrap();
        assert_eq!(bracket, "[a]]b]");
    }

    #[test]
    fn unicode_in_strings_and_idents_is_transparent() {
        let src = "select 'héllo wörld', \"名前\" from t";
        let chunks = lex_chunks(src, SqlDialect::Postgres);
        let s = chunks
            .iter()
            .find_map(|c| match c {
                Chunk::Quoted(r, QuoteKind::SingleString) => Some(&src[r.clone()]),
                _ => None,
            })
            .unwrap();
        assert_eq!(s, "'héllo wörld'");
        let ident = chunks
            .iter()
            .find_map(|c| match c {
                Chunk::Quoted(r, QuoteKind::DoubleIdent) => Some(&src[r.clone()]),
                _ => None,
            })
            .unwrap();
        assert_eq!(ident, "\"名前\"");
    }

    #[test]
    fn unterminated_string_runs_to_end_without_panicking() {
        let src = "select 'unterminated";
        let chunks = lex_chunks(src, SqlDialect::Postgres);
        assert_eq!(
            chunks.last().unwrap(),
            &Chunk::Quoted(7..src.len(), QuoteKind::SingleString)
        );
    }

    #[test]
    fn snowflake_strings_escape_with_backslashes_and_comments_take_slashes() {
        let src = r"select 'a\'', 1 // ', 2";
        assert_eq!(code(src, SqlDialect::Snowflake), vec![0..7, 12..16]);
        let dollar = "select $$it's$$, x$$y, $1 from t";
        assert_eq!(
            code(dollar, SqlDialect::Snowflake),
            vec![0..7, 15..dollar.len()]
        );
        assert_eq!(code("select 4 // 2", SqlDialect::Trino), vec![0..13]);
    }

    #[test]
    fn bigquery_quotes_both_ways_with_triples_and_hash_comments() {
        let src = r#"select "a\"b", 'c' # ', x"#;
        assert_eq!(code(src, SqlDialect::Bigquery), vec![0..7, 13..15, 18..19]);
        let triple = "select '''it's ''' , x";
        assert_eq!(
            code(triple, SqlDialect::Bigquery),
            vec![0..7, 18..triple.len()]
        );
        let ident = r"select * from `my-project.ds\``.t";
        assert_eq!(
            code(ident, SqlDialect::Bigquery),
            vec![0..14, 31..ident.len()]
        );
    }
}
