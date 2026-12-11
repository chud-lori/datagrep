use datagrep_api::safety::{Requirement, SafetyLevel};
use datagrep_api::{LanguageId, SqlDialect};
use datagrep_core::safety::SafetyGate;
use datagrep_core::ProfileId;

fn requirement(language: LanguageId, text: &str) -> Requirement {
    let gate = SafetyGate::new(
        ProfileId(1),
        "prod",
        language,
        None,
        SafetyLevel::WarnWrites,
    );
    gate.plan(text).requirement
}

fn assert_gated(language: LanguageId, text: &str) {
    assert_eq!(requirement(language, text), Requirement::Warn, "{text}");
}

fn assert_read(language: LanguageId, text: &str) {
    assert_eq!(requirement(language, text), Requirement::None, "{text}");
}

const MYSQL: LanguageId = LanguageId::Sql(SqlDialect::Mysql);
const POSTGRES: LanguageId = LanguageId::Sql(SqlDialect::Postgres);
const SQLITE: LanguageId = LanguageId::Sql(SqlDialect::Sqlite);

#[test]
fn mysql_double_dash_needs_a_space_to_start_a_comment() {
    assert_gated(MYSQL, "SELECT 1 --1; DELETE FROM users");
    assert_gated(MYSQL, "SELECT id --1 INTO OUTFILE '/tmp/x' FROM users");
}

#[test]
fn mysql_delimiter_piece_with_a_second_statement_is_not_a_read() {
    assert_gated(MYSQL, "DELIMITER //\nSELECT 1; DELETE FROM users //");
}

#[test]
fn postgres_escape_string_cannot_hide_a_call_or_into() {
    assert_gated(POSTGRES, r"SELECT E'\'', pg_terminate_backend(42) -- '");
    assert_gated(POSTGRES, r"SELECT E'\'', 1 INTO new_table -- '");
}

#[test]
fn postgres_dollar_inside_an_identifier_does_not_open_a_quote() {
    assert_gated(POSTGRES, "SELECT 1 AS a$$ INTO stolen FROM users AS b$$");
    assert_gated(POSTGRES, "SELECT 1 AS a$$, pg_terminate_backend(42) AS b$$");
}

#[test]
fn sqlite_backtick_identifier_cannot_hide_a_call() {
    assert_gated(SQLITE, "SELECT 1 AS `'`, load_extension('x') -- '");
}

#[test]
fn es_path_tricks_are_not_reads() {
    for text in [
        "POST /_search/../myindex/_delete_by_query\n{\"query\":{\"match_all\":{}}}",
        "POST /myindex/_delete_by_query#/_search\n{\"query\":{\"match_all\":{}}}",
        "POST /myindex/_doc/_search\n{\"a\":1}",
    ] {
        assert_gated(LanguageId::EsDsl, text);
    }
}

#[test]
fn mongo_aggregate_with_out_is_not_a_read() {
    assert_gated(
        LanguageId::MongoShell,
        r#"db.users.aggregate([{ "$match": {} }, { "$out": "users" }])"#,
    );
}

#[test]
fn mongo_find_and_modify_is_not_a_read() {
    assert_gated(
        LanguageId::MongoShell,
        r#"{ "findAndModify": "users", "query": {}, "remove": true }"#,
    );
}

#[test]
fn mongo_aggregate_command_with_merge_is_not_a_read() {
    assert_gated(
        LanguageId::MongoShell,
        r#"{ "aggregate": "users", "pipeline": [{ "$merge": { "into": "users" } }], "cursor": {} }"#,
    );
}

#[test]
fn cql_writes_and_unproven_selects_are_not_reads() {
    for text in [
        "INSERT INTO t (k) VALUES (1)",
        "INSERT INTO t (k) VALUES (1) USING TIMESTAMP 1",
        "UPDATE t SET v = 1 WHERE k = 1 IF v = 0",
        "DELETE FROM t WHERE k = 1",
        "BEGIN BATCH INSERT INTO t (k) VALUES (1); APPLY BATCH",
        "SELECT * FROM t;\nBEGIN BATCH DELETE FROM t WHERE k = 1; APPLY BATCH;",
        "TRUNCATE t",
        "CREATE MATERIALIZED VIEW v AS SELECT * FROM t WHERE k IS NOT NULL PRIMARY KEY (k)",
        "CREATE FUNCTION f (x int) CALLED ON NULL INPUT RETURNS int LANGUAGE java AS 'return x;'",
        "CREATE AGGREGATE a (int) SFUNC f STYPE int",
        "GRANT MODIFY ON KEYSPACE ks TO r",
        "USE ks",
        "SELECT my_udf(v) FROM t",
        "SELECT * FROM t USING TIMESTAMP 1",
        "SELECT * FROM t /* /* */ ; DELETE FROM t WHERE k = 1 -- */",
    ] {
        assert_gated(LanguageId::Cql, text);
    }
}

#[test]
fn cypher_writes_and_unproven_reads_are_not_reads() {
    for text in [
        "CREATE (n:X)",
        "MATCH (n) DETACH DELETE n",
        "MATCH (n) SET n.x = 1 RETURN n",
        "MERGE (n:X {id: 1})",
        "MATCH (n) RETURN n;\nMATCH (n) DELETE n;",
        "LOAD CSV FROM 'https://example.com/x.csv' AS row RETURN row",
        "CALL db.createLabel('X')",
        "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'DELETE n', {})",
        "RETURN apoc.cypher.runFirstColumnSingle('MATCH (n) DELETE n', {})",
        "CALL { MATCH (n) RETURN n } IN TRANSACTIONS RETURN 1",
        "PROFILE MATCH (n) RETURN n",
        "SHOW DATABASES",
        "USE system MATCH (n) RETURN n",
    ] {
        assert_gated(LanguageId::Cypher, text);
    }
}

#[test]
fn etcd_writes_and_unknown_commands_are_not_reads() {
    for text in [
        "put k v",
        "del k --prefix",
        "txn",
        "lease grant 60",
        "compaction 10",
        "watch k",
        "get k --print-value-only",
        "get k\nput k v",
    ] {
        assert_gated(LanguageId::Etcd, text);
    }
}

#[test]
fn legitimate_reads_still_pass_without_a_prompt() {
    assert_read(LanguageId::Cql, "SELECT * FROM t WHERE k = 'a;b' -- note");
    assert_read(
        LanguageId::Cql,
        "-- @limit 5\nSELECT * FROM t;\nSELECT count(*) FROM u;",
    );
    assert_read(
        LanguageId::Cql,
        "SELECT token(k), writetime(v) FROM t ALLOW FILTERING",
    );
    assert_read(
        LanguageId::Cypher,
        "// @limit 5\nMATCH (n:Person)-[r]->(m) RETURN n, r, m;\nCALL db.labels();",
    );
    assert_read(LanguageId::Etcd, "# @limit 5\nget app/ --prefix\nget app/a");
    assert_read(MYSQL, "SELECT id FROM users -- trailing comment");
    assert_read(MYSQL, "SELECT id FROM users --\tsame with a tab");
    assert_read(MYSQL, "SELECT 2 --1");
    assert_read(MYSQL, "DELIMITER //\nSELECT 1 //");
    assert_read(POSTGRES, "SELECT id FROM users -- trailing comment");
    assert_read(POSTGRES, "SELECT E'it''s', E'a\\'b' FROM users");
    assert_read(POSTGRES, "SELECT U&'d\\0061t' FROM users");
    assert_read(POSTGRES, "SELECT $$it's$$, $t$x;y$t$, 1$$z$$ FROM users");
    assert_read(SQLITE, "SELECT `id` FROM `users`");
    assert_read(LanguageId::EsDsl, "POST /_search\n{}");
    assert_read(LanguageId::EsDsl, "POST /idx/_search\n{}");
    assert_read(LanguageId::EsDsl, "POST /idx/_count");
    assert_read(LanguageId::EsDsl, "GET /idx/_doc/1");
    assert_read(
        LanguageId::MongoShell,
        r#"db.users.aggregate([{ "$match": { "a": 1 } }, { "$group": { "_id": "$b" } }])"#,
    );
    assert_read(
        LanguageId::MongoShell,
        r#"{ "aggregate": "users", "pipeline": [{ "$match": {} }], "cursor": {} }"#,
    );
    assert_read(LanguageId::MongoShell, r#"db.users.find({ "a": 1 })"#);
    assert_read(
        LanguageId::MongoShell,
        r#"{ "find": "users", "filter": {} }"#,
    );
}
