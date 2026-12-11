use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};

use datagrep_api::driver::{Cursor, Transaction};
use datagrep_api::error::DbError;
use datagrep_api::request::{Op, Request};
use datagrep_api::value::Value;
use datagrep_api::SqlDialect;
use datagrep_lang::sql::classifier;

use crate::actor::{ActorCmd, ExecOutcome};
use crate::connection::refuse_unsafe_in_read_only;
use crate::cursor::{AckCursor, PgCursor, SessionOwnership};

pub struct PgTransaction {
    cmd_tx: mpsc::Sender<ActorCmd>,
    read_only: bool,
}

impl PgTransaction {
    pub fn new(cmd_tx: mpsc::Sender<ActorCmd>, read_only: bool) -> Self {
        Self { cmd_tx, read_only }
    }

    fn compile(req: &Request) -> Result<(String, Vec<Value>), DbError> {
        match req {
            Request::Native { text, params, .. } => Ok((text.to_string(), params.clone())),
            Request::Op(Op::Scan { path, filter, order, project, limit, .. }) => {
                crate::sql::compile_scan(path, filter, order, project, *limit)
            }
            Request::Op(Op::Count { path, filter, exact }) => crate::sql::compile_count(path, filter, *exact),
            Request::Op(Op::Explain { inner, analyze }) => {
                let (inner_sql, params) = Self::compile(inner)?;
                Ok((crate::sql::wrap_explain(&inner_sql, *analyze), params))
            }
            Request::Op(Op::Ddl(ddl)) => Ok((crate::sql::compile_ddl(ddl)?, Vec::new())),
            Request::Op(Op::Mutate(_)) => Err(DbError::Unsupported {
                feature: "Op::Mutate inside an explicit interactive transaction is not implemented in v1 \
                          (only PgConnection::execute's auto-committing mutation path is); issue the \
                          equivalent Native UPDATE/INSERT/DELETE text instead"
                    .into(),
            }),
        }
    }
}

#[async_trait]
impl Transaction for PgTransaction {
    async fn execute(&self, req: Request) -> Result<Box<dyn Cursor>, DbError> {
        let (text, params) = Self::compile(&req)?;
        refuse_unsafe_in_read_only(&text, self.read_only)?;
        // The session is only re-pinned between acquires, which a transaction never reaches.
        if classifier::changes_lexing(&text, SqlDialect::Postgres) {
            return Err(DbError::Unsupported {
                feature: format!(
                    "`{text}` changes how statements are read, which is not allowed inside \
                     an interactive transaction"
                ),
            });
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorCmd::Execute {
                text,
                params,
                reply: reply_tx,
            })
            .await
            .map_err(|_| DbError::Closed)?;
        match reply_rx.await.map_err(|_| DbError::Closed)?? {
            ExecOutcome::Ack { affected } => Ok(Box::new(AckCursor::new(affected))),
            ExecOutcome::Cursor { portal_id, schema } => Ok(Box::new(PgCursor::new(
                self.cmd_tx.clone(),
                portal_id,
                schema,
                SessionOwnership::Borrowed,
            ))),
        }
    }

    async fn commit(self: Box<Self>) -> Result<(), DbError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorCmd::Commit { reply: reply_tx })
            .await
            .map_err(|_| DbError::Closed)?;
        reply_rx.await.map_err(|_| DbError::Closed)?
    }

    async fn rollback(self: Box<Self>) -> Result<(), DbError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorCmd::Rollback { reply: reply_tx })
            .await
            .map_err(|_| DbError::Closed)?;
        reply_rx.await.map_err(|_| DbError::Closed)?
    }
}
