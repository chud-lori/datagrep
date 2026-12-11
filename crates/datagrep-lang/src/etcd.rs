use datagrep_api::LanguageId;

use crate::redis::{context_at, highlight, split, tokenize_args, Arg};
use crate::{EditContext, Language, StatementClass, StatementSpan, Token};

// One command per line, tokenized like redis-cli: `get`, `put` and `del` take etcdctl's arguments.
#[derive(Debug)]
pub struct EtcdLanguage;

pub static ETCD: EtcdLanguage = EtcdLanguage;

impl Language for EtcdLanguage {
    fn id(&self) -> LanguageId {
        LanguageId::Etcd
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    // The key alone.
    Key,
    // Every key starting with the key.
    Prefix,
    // Every key from the key on.
    FromKey,
    // Up to, not including, this key.
    Before(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRange {
    pub key: String,
    pub end: End,
}

const GET_FLAGS: &[&str] = &["--prefix", "--from-key", "--keys-only"];
const GET_VALUE_FLAGS: &[&str] = &["--limit", "--rev"];
const DEL_FLAGS: &[&str] = &["--prefix", "--from-key"];

fn command(args: &[Arg]) -> Option<String> {
    args.first()
        .filter(|a| !a.quoted)
        .map(|a| a.value.to_ascii_lowercase())
}

pub fn classify(stmt: &str) -> StatementClass {
    let Ok(args) = tokenize_args(stmt) else {
        return StatementClass::Unknown;
    };
    match command(&args).as_deref() {
        Some("get") if parse_range(&args[1..], GET_FLAGS, GET_VALUE_FLAGS).is_some() => {
            StatementClass::Read
        }
        Some("put" | "del" | "txn" | "lease" | "lock" | "elect") => StatementClass::Write,
        Some(
            "compaction" | "defrag" | "member" | "auth" | "user" | "role" | "alarm" | "move-leader"
            | "snapshot" | "downgrade" | "make-mirror",
        ) => StatementClass::Admin,
        _ => StatementClass::Unknown,
    }
}

// The keys a `get`, `put` or `del` reaches, or None when the arguments are not ones the engine accepts.
pub fn key_range(stmt: &str) -> Option<KeyRange> {
    let args = tokenize_args(stmt).ok()?;
    match command(&args)?.as_str() {
        "get" => parse_range(&args[1..], GET_FLAGS, GET_VALUE_FLAGS),
        "del" => parse_range(&args[1..], DEL_FLAGS, &[]),
        "put" => match &args[1..] {
            [key, _] if !is_flag(key) => Some(KeyRange {
                key: key.value.clone(),
                end: End::Key,
            }),
            _ => None,
        },
        _ => None,
    }
}

// A quoted argument is always a key or a value, never a flag.
fn is_flag(arg: &Arg) -> bool {
    !arg.quoted && arg.value.starts_with("--")
}

fn parse_range(args: &[Arg], flags: &[&str], value_flags: &[&str]) -> Option<KeyRange> {
    let mut positional = Vec::new();
    let (mut prefix, mut from_key) = (false, false);
    for arg in args {
        if !is_flag(arg) {
            positional.push(arg.value.clone());
            continue;
        }
        let (name, value) = match arg.value.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg.value.as_str(), None),
        };
        match value {
            None if flags.contains(&name) => {
                prefix |= name == "--prefix";
                from_key |= name == "--from-key";
            }
            Some(v)
                if value_flags.contains(&name)
                    && !v.is_empty()
                    && v.bytes().all(|b| b.is_ascii_digit()) =>
            {
                v.parse::<i64>().ok()?;
            }
            _ => return None,
        }
    }
    let end = match (positional.as_slice(), prefix, from_key) {
        ([_], false, false) => End::Key,
        ([_], true, false) => End::Prefix,
        ([_], false, true) => End::FromKey,
        ([_, end], false, false) if end.is_empty() => End::Key,
        ([_, end], false, false) if end == "\0" => End::FromKey,
        ([_, end], false, false) => End::Before(end.clone()),
        _ => return None,
    };
    Some(KeyRange {
        key: positional.swap_remove(0),
        end,
    })
}

// The keys a command reaches outside `prefix`, the profile's boundary; empty when it stays inside.
pub fn foreign_keys(stmt: &str, prefix: &str) -> Vec<String> {
    let Some(range) = key_range(stmt) else {
        return Vec::new();
    };
    let inside = range.key.starts_with(prefix)
        && match &range.end {
            End::Key | End::Prefix => true,
            End::FromKey => prefix.is_empty(),
            End::Before(end) => prefix_end(prefix).is_none_or(|limit| end.as_bytes() <= &limit[..]),
        };
    if inside {
        Vec::new()
    } else {
        vec![range.key]
    }
}

// The first key after every key that starts with `prefix`; None when no such key exists.
fn prefix_end(prefix: &str) -> Option<Vec<u8>> {
    let mut end = prefix.as_bytes().to_vec();
    while let Some(last) = end.pop() {
        if last < 0xff {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use StatementClass::*;

    #[test]
    fn only_a_well_formed_get_is_a_read() {
        for stmt in [
            "get app/a",
            "GET app/a",
            "get app/ --prefix",
            "get app/a app/z",
            "get app/ --prefix --keys-only --limit=10 --rev=4",
            "get \"app/with space\"",
            "get \"--prefix\"",
            "get app/a \"\"",
        ] {
            assert_eq!(classify(stmt), Read, "{stmt}");
        }
        for (stmt, want) in [
            ("put app/a 1", Write),
            ("del app/a", Write),
            ("del app/ --prefix", Write),
            ("txn", Write),
            ("lease grant 10", Write),
            ("lock app/l", Write),
            ("compaction 5", Admin),
            ("defrag", Admin),
            ("member add x", Admin),
            ("auth enable", Admin),
            ("user add bob", Admin),
            ("role grant-permission r readwrite /", Admin),
            ("snapshot save x.db", Admin),
            ("watch app/a", Unknown),
            ("get", Unknown),
            ("get a b c", Unknown),
            ("get a --prefix --from-key", Unknown),
            ("get a b --prefix", Unknown),
            ("get a --limit 5", Unknown),
            ("get a --limit=x", Unknown),
            ("get a --rev=99999999999999999999", Unknown),
            ("get a --print-value-only", Unknown),
            ("get a --prefix=true", Unknown),
            ("\"get\" a", Unknown),
            ("get \"a", Unknown),
            ("", Unknown),
        ] {
            assert_eq!(classify(stmt), want, "{stmt}");
        }
    }

    #[test]
    fn keys_outside_the_prefix_are_foreign() {
        for (stmt, want) in [
            ("get app/a", vec![]),
            ("get app/ --prefix", vec![]),
            ("get app/sub/ --prefix", vec![]),
            ("get app/a app/z", vec![]),
            ("get app/a app0", vec![]),
            ("get app/a \"\"", vec![]),
            ("get other/a", vec!["other/a"]),
            ("get ap --prefix", vec!["ap"]),
            ("get \"\" --prefix", vec![""]),
            ("get app/a --from-key", vec!["app/a"]),
            ("get app/a \"\\x00\"", vec!["app/a"]),
            ("get app/a app1", vec!["app/a"]),
            ("get app/a zzz", vec!["app/a"]),
            ("del other --prefix", vec!["other"]),
            ("put other/a 1", vec!["other/a"]),
            ("put app/a 1", vec![]),
            ("watch other", vec![]),
        ] {
            assert_eq!(foreign_keys(stmt, "app/"), want, "{stmt}");
        }
        assert!(foreign_keys("get \"\" --from-key", "").is_empty());
    }

    #[test]
    fn a_browsed_key_reads_back_as_itself() {
        let range = key_range(r#"get "app/a \"b\" \\c""#).unwrap();
        assert_eq!(range.key, r#"app/a "b" \c"#);
        assert_eq!(range.end, End::Key);
    }

    #[test]
    fn the_range_end_of_a_prefix_is_its_last_byte_plus_one() {
        assert_eq!(prefix_end("app/").as_deref(), Some(&b"app0"[..]));
        assert_eq!(prefix_end("a\u{7f}").as_deref(), Some(&b"a\x80"[..]));
        assert_eq!(prefix_end(""), None);
    }

    #[test]
    fn commands_split_one_per_line_and_comments_drop() {
        let src = "# @limit 5\nget app/a\nput app/b \"two\nlines\"\n# note\n";
        let spans = split(src);
        let texts: Vec<&str> = spans.iter().map(|s| s.text(src).trim()).collect();
        assert_eq!(texts, ["get app/a", "put app/b \"two\nlines\""]);
        assert_eq!(spans[0].directives.as_ref().unwrap().limit, Some(5));
    }
}
