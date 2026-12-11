use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Pool};
use tokio::sync::{oneshot, Mutex};

use datagrep_api::caps::Capabilities;
use datagrep_api::catalog::Catalog;
use datagrep_api::driver::{
    Canceller, Connection, Cursor, Enforcement, ServerInfo, Transaction, TxOpts,
};
use datagrep_api::error::DbError;
use datagrep_api::request::{DdlOp, ExecOpts, Mutation, MutationBatch, Op, Request};
use datagrep_api::value::Value;

use datagrep_lang::sql::{classifier, splitter};
use datagrep_lang::StatementClass;

use crate::actor::{self, ActorCmd, ExecOutcome};
use crate::canceller::MySqlCanceller;
use crate::catalog::MySqlCatalog;
use crate::cursor::{AckCursor, MySqlCursor};
use crate::error::map_mysql_error;
use crate::sql::{self, Flavor};
use crate::transaction::MySqlTransaction;

fn request_kind(req: &Request) -> &'static str {
    match req {
        Request::Native { .. } => "native",
        Request::Op(Op::Scan { .. }) => "scan",
        Request::Op(Op::Count { .. }) => "count",
        Request::Op(Op::Mutate(_)) => "mutate",
        Request::Op(Op::Explain { .. }) => "explain",
        Request::Op(Op::Ddl(_)) => "ddl",
    }
}

pub(crate) struct Compiled {
    pub statements: Vec<String>,
    pub params: Vec<Value>,
    pub timeout: Option<Duration>,
    pub row_limit: Option<u64>,
}

pub struct MySqlConnection {
    conn: Arc<Mutex<Option<Conn>>>,
    server_info: ServerInfo,
    caps: Capabilities,
    flavor: Flavor,
    conn_id: u32,
    kill_pool: Pool,
    read_only: AtomicBool,
}

impl MySqlConnection {
    pub fn new(
        conn: Conn,
        server_info: ServerInfo,
        caps: Capabilities,
        flavor: Flavor,
        kill_pool: Pool,
    ) -> Self {
        let conn_id = conn.id();
        Self {
            conn: Arc::new(Mutex::new(Some(conn))),
            server_info,
            caps,
            flavor,
            conn_id,
            kill_pool,
            read_only: AtomicBool::new(false),
        }
    }

    pub(crate) fn compile(req: &Request, flavor: Flavor) -> Result<Compiled, DbError> {
        match req {
            Request::Native { text, params, opts } => {
                let statements = split_statements(text);
                if statements.len() > 1 && !params.is_empty() {
                    return Err(DbError::Unsupported {
                        feature: format!(
                            "positional parameters with a multi-statement script \
                             ({} statements): parameters bind to exactly one statement",
                            statements.len()
                        ),
                    });
                }
                let pinned = pin_lexing_after(&statements);
                if pinned.len() > statements.len() && !params.is_empty() {
                    return Err(DbError::Unsupported {
                        feature: "positional parameters with a statement that changes sql_mode \
                                  or the character set"
                            .into(),
                    });
                }
                let statements = pinned;
                Ok(Compiled {
                    statements,
                    params: params.clone(),
                    timeout: opts.timeout,
                    row_limit: opts.row_limit,
                })
            }
            Request::Op(op) => Self::compile_op(op, flavor, &ExecOpts::default()),
        }
    }

    fn compile_op(op: &Op, flavor: Flavor, opts: &ExecOpts) -> Result<Compiled, DbError> {
        let single = |sql: String, params: Vec<Value>| Compiled {
            statements: vec![sql],
            params,
            timeout: opts.timeout,
            row_limit: opts.row_limit,
        };
        match op {
            Op::Scan {
                path,
                filter,
                order,
                project,
                limit,
                ..
            } => {
                let (sql, params) = sql::compile_scan(path, filter, order, project, *limit)?;
                Ok(single(sql, params))
            }
            Op::Count {
                path,
                filter,
                exact,
            } => {
                let (sql, params) = sql::compile_count(path, filter, *exact)?;
                Ok(single(sql, params))
            }
            Op::Explain { inner, analyze } => {
                let mut compiled = match inner.as_ref() {
                    Request::Native { text, params, opts } => {
                        let statements = split_statements(text);
                        if statements.len() != 1 {
                            return Err(DbError::Unsupported {
                                feature: "EXPLAIN over a multi-statement script".into(),
                            });
                        }
                        Compiled {
                            statements,
                            params: params.clone(),
                            timeout: opts.timeout,
                            row_limit: opts.row_limit,
                        }
                    }
                    Request::Op(inner_op) => Self::compile_op(inner_op, flavor, opts)?,
                };
                let last = compiled.statements.pop().ok_or_else(|| DbError::Query {
                    code: None,
                    message: "nothing to explain".into(),
                    position: None,
                })?;
                compiled
                    .statements
                    .push(sql::wrap_explain(&last, *analyze, flavor));
                Ok(compiled)
            }
            Op::Ddl(DdlOp::Native { text }) => Ok(Compiled {
                statements: pin_lexing_after(&split_statements(text)),
                params: Vec::new(),
                timeout: opts.timeout,
                row_limit: None,
            }),
            Op::Ddl(ddl) => Ok(Compiled {
                statements: vec![sql::compile_ddl(ddl, flavor)?],
                params: Vec::new(),
                timeout: opts.timeout,
                row_limit: None,
            }),
            Op::Mutate(batch) => Err(DbError::Unsupported {
                feature: format!(
                    "Op::Mutate must go through MySqlConnection::execute_mutate, not the \
                     generic compiler ({} mutation(s))",
                    batch.mutations.len()
                ),
            }),
        }
    }

    async fn execute_compiled(
        &self,
        compiled: Compiled,
        contained: bool,
    ) -> Result<Box<dyn Cursor>, DbError> {
        let guard = self.conn.clone().lock_owned().await;
        if guard.is_none() {
            return Err(DbError::Closed);
        }
        let cmd_tx = if contained {
            actor::spawn_contained(guard, self.flavor)
        } else {
            actor::spawn_simple(guard, self.flavor)
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(ActorCmd::Execute {
                statements: compiled.statements,
                params: compiled.params,
                timeout: compiled.timeout,
                row_limit: compiled.row_limit,
                reply: reply_tx,
            })
            .await
            .map_err(|_| DbError::Closed)?;
        match reply_rx.await.map_err(|_| DbError::Closed)?? {
            ExecOutcome::Ack {
                affected,
                message,
                warnings,
            } => Ok(Box::new(AckCursor::new(affected, message, warnings))),
            ExecOutcome::Cursor { cursor_id, schema } => {
                Ok(Box::new(MySqlCursor::new(cmd_tx, cursor_id, schema)))
            }
        }
    }

    async fn execute_mutate(&self, batch: &MutationBatch) -> Result<Box<dyn Cursor>, DbError> {
        if self.read_only.load(Ordering::Acquire) {
            return Err(DbError::Unsupported {
                feature: "editing rows on a read-only connection, so the edit is refused".into(),
            });
        }
        if batch.mutations.is_empty() {
            return Ok(Box::new(AckCursor::new(0, None, 0)));
        }
        let guard = self.conn.clone().lock_owned().await;
        if guard.is_none() {
            return Err(DbError::Closed);
        }
        let cmd_tx = actor::spawn_transaction(guard, self.flavor, None, false);

        let mut total_affected = 0u64;
        for m in &batch.mutations {
            let compiled = sql::compile_mutation(m)?;
            let (reply_tx, reply_rx) = oneshot::channel();
            if cmd_tx
                .send(ActorCmd::Execute {
                    statements: vec![compiled.sql],
                    params: compiled.params,
                    timeout: None,
                    row_limit: None,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                return Err(DbError::Closed);
            }
            let affected = match reply_rx.await.map_err(|_| DbError::Closed)? {
                Ok(ExecOutcome::Ack { affected, .. }) => affected,
                Ok(ExecOutcome::Cursor { .. }) => {
                    Self::rollback_actor(&cmd_tx).await;
                    return Err(DbError::Unsupported {
                        feature: "mutation statement unexpectedly returned rows".into(),
                    });
                }
                Err(e) => {
                    Self::rollback_actor(&cmd_tx).await;
                    return Err(e);
                }
            };
            if !matches!(m, Mutation::Insert { .. }) && affected != 1 {
                Self::rollback_actor(&cmd_tx).await;
                return Err(DbError::Query {
                    code: None,
                    message: format!(
                        "row identity changed; refresh (expected exactly 1 row affected, got {affected})"
                    ),
                    position: None,
                });
            }
            total_affected += affected;
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        if cmd_tx
            .send(ActorCmd::Commit { reply: reply_tx })
            .await
            .is_err()
        {
            return Err(DbError::Closed);
        }
        reply_rx.await.map_err(|_| DbError::Closed)??;
        Ok(Box::new(AckCursor::new(total_affected, None, 0)))
    }

    async fn rollback_actor(cmd_tx: &tokio::sync::mpsc::Sender<ActorCmd>) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if cmd_tx
            .send(ActorCmd::Rollback { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}

// The classifier assumes backslash escapes and `'`-only strings, so the session mode must not change either.
pub(crate) const PIN_SQL_MODE: &str = "SET SESSION sql_mode = TRIM(BOTH ',' FROM \
     REPLACE(REPLACE(CONCAT(',', @@SESSION.sql_mode, ','), \
     ',NO_BACKSLASH_ESCAPES,', ','), ',ANSI_QUOTES,', ','))";

const PIN_CHARSET: &str = "SET NAMES utf8mb4";

// Restores both settings straight after any statement that may have changed them.
fn pin_lexing_after(statements: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(statements.len());
    for stmt in statements {
        out.push(stmt.clone());
        if classifier::changes_lexing(stmt, datagrep_api::SqlDialect::Mysql) {
            out.extend([PIN_SQL_MODE.to_string(), PIN_CHARSET.to_string()]);
        }
    }
    out
}

// The server enforces read-only, but the session can switch it off; refuse every statement that could.
pub(crate) fn refuse_lifting_read_only(
    compiled: &Compiled,
    read_only: bool,
) -> Result<(), DbError> {
    if !read_only {
        return Ok(());
    }
    match compiled
        .statements
        .iter()
        .find(|stmt| classifier::unsafe_in_read_only(stmt, datagrep_api::SqlDialect::Mysql))
    {
        Some(stmt) => Err(DbError::Unsupported {
            feature: format!(
                "`{stmt}` could make this read-only connection writable or change how its \
                 statements are read, so it is refused"
            ),
        }),
        None => Ok(()),
    }
}

// A routine or function call can switch read-only off from inside, where no statement text shows it.
pub(crate) fn needs_containment(compiled: &Compiled, read_only: bool) -> bool {
    read_only
        && compiled.statements.iter().any(|stmt| {
            !matches!(
                classifier::classify(stmt, datagrep_api::SqlDialect::Mysql),
                StatementClass::Read | StatementClass::Tcl
            )
        })
}

pub(crate) fn split_statements(text: &str) -> Vec<String> {
    splitter::split(text, datagrep_api::SqlDialect::Mysql)
        .into_iter()
        .map(|span| text[span.range].trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[async_trait]
impl Connection for MySqlConnection {
    fn capabilities(&self) -> Capabilities {
        self.caps.clone()
    }

    fn server_info(&self) -> &ServerInfo {
        &self.server_info
    }

    async fn ping(&self) -> Result<(), DbError> {
        let mut guard = self.conn.lock().await;
        let conn = guard.as_mut().ok_or(DbError::Closed)?;
        conn.ping().await.map_err(map_mysql_error)
    }

    #[tracing::instrument(skip(self, req), fields(kind = request_kind(&req)))]
    async fn execute(&self, req: Request) -> Result<Box<dyn Cursor>, DbError> {
        if let Request::Op(Op::Mutate(batch)) = &req {
            return self.execute_mutate(batch).await;
        }
        if let Request::Op(Op::Explain { analyze: true, .. }) = &req {
            if !self
                .caps
                .flags
                .contains(datagrep_api::Caps::EXPLAIN_ANALYZE)
            {
                return Err(DbError::Unsupported {
                    feature: format!(
                        "EXPLAIN ANALYZE requires MySQL 8.0.18+ or MariaDB 10.1+ (server is {} {})",
                        self.server_info.product, self.server_info.version
                    ),
                });
            }
        }
        let compiled = Self::compile(&req, self.flavor)?;
        let read_only = self.read_only.load(Ordering::Acquire);
        refuse_lifting_read_only(&compiled, read_only)?;
        let contained = needs_containment(&compiled, read_only);
        tracing::debug!(
            statements = compiled.statements.len(),
            param_count = compiled.params.len(),
            "compiled request"
        );
        self.execute_compiled(compiled, contained).await
    }

    fn canceller(&self) -> Arc<dyn Canceller> {
        Arc::new(MySqlCanceller::new(self.kill_pool.clone(), self.conn_id))
    }

    fn catalog(&self) -> Arc<dyn Catalog> {
        Arc::new(MySqlCatalog::new(self.conn.clone()))
    }

    async fn begin(&self, opts: TxOpts) -> Result<Box<dyn Transaction>, DbError> {
        let guard = self.conn.clone().lock_owned().await;
        if guard.is_none() {
            return Err(DbError::Closed);
        }
        let read_only = self.read_only.load(Ordering::Acquire);
        let cmd_tx = actor::spawn_transaction(
            guard,
            self.flavor,
            opts.isolation,
            opts.read_only || read_only,
        );
        Ok(Box::new(MySqlTransaction::new(
            cmd_tx,
            self.flavor,
            read_only,
        )))
    }

    async fn set_read_only(&self, on: bool) -> Result<Enforcement, DbError> {
        let mut guard = self.conn.lock().await;
        let conn = guard.as_mut().ok_or(DbError::Closed)?;
        let sql = if on {
            "SET SESSION TRANSACTION READ ONLY"
        } else {
            "SET SESSION TRANSACTION READ WRITE"
        };
        conn.query_drop(sql).await.map_err(map_mysql_error)?;
        self.read_only.store(on, Ordering::Release);
        // The server itself now refuses writes on this session.
        Ok(Enforcement::Server)
    }

    async fn close(&self) -> Result<(), DbError> {
        let conn = {
            let mut guard = self.conn.lock().await;
            guard.take()
        };
        if let Some(conn) = conn {
            if let Err(e) = conn.disconnect().await {
                tracing::debug!(error = %e, "graceful disconnect failed");
            }
        }
        // Tear the kill-pool down too (no-op if it never opened a conn).
        let pool = self.kill_pool.clone();
        if let Err(e) = pool.disconnect().await {
            tracing::debug!(error = %e, "kill-pool disconnect failed");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datagrep_api::{FieldPath, ObjectPath, Predicate};
    use std::sync::Arc as StdArc;

    #[test]
    fn split_statements_consumes_datagrep_lang() {
        let stmts = split_statements("SELECT 1; SELECT 2;");
        assert_eq!(stmts, vec!["SELECT 1", "SELECT 2"]);
        // MySQL specifics the splitter owns: # comments and backticks.
        let stmts = split_statements("# leading comment\nSELECT `a;b` FROM t; SELECT 2");
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("`a;b`"), "backticked ; must not split");
        // DELIMITER meta-command.
        let stmts = split_statements(
            "DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; END //\nDELIMITER ;\nSELECT 3;",
        );
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].starts_with("CREATE PROCEDURE"));
        assert_eq!(stmts[1], "SELECT 3");
    }

    #[test]
    fn read_only_refuses_statements_that_switch_it_off() {
        let compiled =
            |text: &str| MySqlConnection::compile(&Request::native(text), Flavor::MySql).unwrap();
        for text in [
            "SET SESSION TRANSACTION READ WRITE",
            "SELECT 1; SET SESSION TRANSACTION READ WRITE",
            "DELIMITER //\nSELECT 1; SET SESSION TRANSACTION READ WRITE //",
            "SET @@session.transaction_read_only = 0",
        ] {
            assert!(
                matches!(
                    refuse_lifting_read_only(&compiled(text), true),
                    Err(DbError::Unsupported { .. })
                ),
                "{text}"
            );
            assert!(refuse_lifting_read_only(&compiled(text), false).is_ok());
        }
        assert!(refuse_lifting_read_only(&compiled("SELECT 1; SELECT 2"), true).is_ok());
        for text in ["SET SESSION sql_mode = 'ANSI_QUOTES'", "SET NAMES gbk"] {
            assert!(
                refuse_lifting_read_only(&compiled(text), true).is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn read_only_contains_every_statement_not_proven_a_read() {
        let compiled =
            |text: &str| MySqlConnection::compile(&Request::native(text), Flavor::MySql).unwrap();
        for text in [
            "CALL report()",
            "SELECT 1; CALL app.report(7)",
            "SELECT my_udf(id) FROM t",
            "DO my_udf()",
        ] {
            assert!(needs_containment(&compiled(text), true), "{text}");
            assert!(!needs_containment(&compiled(text), false), "{text}");
        }
        for text in ["SELECT * FROM t WHERE id = 1", "SHOW TABLES", "BEGIN"] {
            assert!(!needs_containment(&compiled(text), true), "{text}");
        }
        let scan = Request::Op(Op::Scan {
            path: ObjectPath::new(vec![StdArc::from("app"), StdArc::from("users")]),
            filter: Some(Predicate::Eq {
                field: FieldPath::field("id"),
                value: Value::I64(7),
            }),
            order: vec![],
            project: None,
            limit: Some(10),
            resume: None,
        });
        let count = Request::Op(Op::Count {
            path: ObjectPath::new(vec![StdArc::from("app"), StdArc::from("users")]),
            filter: None,
            exact: true,
        });
        for req in [scan, count] {
            let c = MySqlConnection::compile(&req, Flavor::MySql).unwrap();
            assert!(!needs_containment(&c, true), "{:?}", c.statements);
        }
    }

    #[test]
    fn lexing_settings_are_restored_after_a_statement_changes_them() {
        let c = MySqlConnection::compile(
            &Request::native("SET sql_mode = 'ANSI_QUOTES'; SELECT 1"),
            Flavor::MySql,
        )
        .unwrap();
        assert_eq!(
            c.statements,
            vec![
                "SET sql_mode = 'ANSI_QUOTES'".to_string(),
                PIN_SQL_MODE.to_string(),
                PIN_CHARSET.to_string(),
                "SELECT 1".to_string(),
            ]
        );
        let req = Request::Native {
            text: StdArc::from("SET sql_mode = ?"),
            params: vec![Value::Str(StdArc::from("ANSI_QUOTES"))],
            opts: ExecOpts::default(),
        };
        assert!(MySqlConnection::compile(&req, Flavor::MySql).is_err());
        let plain = MySqlConnection::compile(&Request::native("SELECT 1"), Flavor::MySql).unwrap();
        assert_eq!(plain.statements, vec!["SELECT 1"]);
    }

    #[test]
    fn compile_native_multi_statement_with_params_is_refused() {
        let req = Request::Native {
            text: StdArc::from("SELECT ?; SELECT ?"),
            params: vec![Value::I64(1)],
            opts: ExecOpts::default(),
        };
        assert!(matches!(
            MySqlConnection::compile(&req, Flavor::MySql),
            Err(DbError::Unsupported { .. })
        ));
    }

    #[test]
    fn compile_scan_produces_single_parameterized_statement() {
        let req = Request::Op(Op::Scan {
            path: ObjectPath::new(vec![StdArc::from("app"), StdArc::from("users")]),
            filter: Some(Predicate::Eq {
                field: FieldPath::field("id"),
                value: Value::I64(7),
            }),
            order: vec![],
            project: None,
            limit: Some(10),
            resume: None,
        });
        let c = MySqlConnection::compile(&req, Flavor::MySql).unwrap();
        assert_eq!(c.statements.len(), 1);
        assert!(c.statements[0].contains("`app`.`users`"));
        assert!(c.statements[0].contains("`id` = ?"));
        assert_eq!(c.params, vec![Value::I64(7)]);
    }

    #[test]
    fn compile_explain_analyze_uses_flavor_spelling() {
        let inner = Request::native("SELECT * FROM t");
        let req = |analyze| Op::Explain {
            inner: Box::new(inner.clone()),
            analyze,
        };
        let c = MySqlConnection::compile(&Request::Op(req(true)), Flavor::MySql).unwrap();
        assert_eq!(c.statements, vec!["EXPLAIN ANALYZE SELECT * FROM t"]);
        let c = MySqlConnection::compile(&Request::Op(req(true)), Flavor::MariaDb).unwrap();
        assert_eq!(c.statements, vec!["ANALYZE SELECT * FROM t"]);
        let c = MySqlConnection::compile(&Request::Op(req(false)), Flavor::MariaDb).unwrap();
        assert_eq!(c.statements, vec!["EXPLAIN SELECT * FROM t"]);
    }
}
