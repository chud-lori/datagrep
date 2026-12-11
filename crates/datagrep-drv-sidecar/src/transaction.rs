use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use datagrep_api::driver::{Cursor, Transaction};
use datagrep_api::error::DbError;
use datagrep_api::request::Request;

use crate::connection::{execute, Link};

pub struct SidecarTransaction {
    link: Arc<Link>,
    fetch_rows: u32,
    finished: bool,
}

impl SidecarTransaction {
    pub(crate) fn new(link: Arc<Link>, fetch_rows: u32) -> Self {
        Self {
            link,
            fetch_rows,
            finished: false,
        }
    }
}

#[async_trait]
impl Transaction for SidecarTransaction {
    async fn execute(&self, req: Request) -> Result<Box<dyn Cursor>, DbError> {
        execute(&self.link, self.fetch_rows, req).await
    }

    async fn commit(mut self: Box<Self>) -> Result<(), DbError> {
        self.finished = true;
        match self.link.call("commit", json!({})).await {
            Ok(_) => Ok(()),
            // Only an explicit reply is a commit; a sidecar that went away committed nothing we can vouch for.
            Err(DbError::Protocol(why)) => Err(DbError::Protocol(format!(
                "the transaction was not confirmed as committed: {why}"
            ))),
            Err(e) => Err(e),
        }
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), DbError> {
        self.finished = true;
        self.link.call("rollback", json!({})).await.map(|_| ())
    }
}

// An abandoned transaction is rolled back; without a runtime the sidecar does it when the connection closes.
impl Drop for SidecarTransaction {
    fn drop(&mut self) {
        if self.finished || !self.link.process.is_alive() {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let link = self.link.clone();
            rt.spawn(async move {
                if let Err(error) = link.call("rollback", json!({})).await {
                    tracing::debug!(target: "sidecar", %error, "rolling back a dropped transaction");
                }
            });
        }
    }
}
