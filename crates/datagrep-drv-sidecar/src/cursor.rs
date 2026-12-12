use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value as Json};

use datagrep_api::driver::{Batch, Cursor, CursorStats, FetchHint, Payload, ResumeToken};
use datagrep_api::error::DbError;
use datagrep_api::shape::{GraphChunk, LogicalType, Shape};
use datagrep_api::value::Value;

use crate::connection::Link;
use crate::process::KILL_GRACE;
use crate::wire::{decode_cell, decode_nested, FetchReply};

pub struct SidecarCursor {
    link: Arc<Link>,
    id: u64,
    shape: Shape,
    types: Vec<LogicalType>,
    stats: CursorStats,
    resume: Option<ResumeToken>,
    done: bool,
    closed: bool,
}

impl SidecarCursor {
    pub(crate) fn new(link: Arc<Link>, id: u64, shape: Shape) -> Self {
        let types = match &shape {
            Shape::Table(schema) => schema.fields.iter().map(|f| f.logical).collect(),
            _ => Vec::new(),
        };
        Self {
            link,
            id,
            shape,
            types,
            stats: CursorStats::default(),
            resume: None,
            // Cursor 0 is an ack the sidecar never registered.
            done: id == 0,
            closed: false,
        }
    }
}

impl SidecarCursor {
    fn table(&self, rows: Vec<Vec<Json>>) -> Result<Vec<Vec<Value>>, DbError> {
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != self.types.len() {
                return Err(DbError::Protocol(format!(
                    "row of {} cells for {} columns",
                    row.len(),
                    self.types.len()
                )));
            }
            let cells = row
                .into_iter()
                .zip(&self.types)
                .map(|(cell, ty)| decode_cell(cell, *ty))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| DbError::Protocol(format!("bad cell: {e}")))?;
            out.push(cells);
        }
        Ok(out)
    }
}

fn two_cells(row: Vec<Json>) -> Result<(Json, Json), DbError> {
    match <[Json; 2]>::try_from(row) {
        Ok([a, b]) => Ok((a, b)),
        Err(row) => Err(DbError::Protocol(format!(
            "row of {} cells where two were due",
            row.len()
        ))),
    }
}

fn nested(cell: Json) -> Result<Value, DbError> {
    decode_nested(cell).map_err(|e| DbError::Protocol(format!("bad cell: {e}")))
}

fn pairs(rows: Vec<Vec<Json>>) -> Result<Vec<(Value, Value)>, DbError> {
    rows.into_iter()
        .map(|row| {
            let (k, v) = two_cells(row)?;
            Ok((nested(k)?, nested(v)?))
        })
        .collect()
}

fn graph(rows: Vec<Vec<Json>>) -> Result<GraphChunk, DbError> {
    let mut chunk = GraphChunk::default();
    for row in rows {
        let (kind, element) = two_cells(row)?;
        let element = nested(element)?;
        match kind.as_str() {
            Some("node") => chunk.nodes.push(element),
            Some("edge") => chunk.edges.push(element),
            _ => {
                return Err(DbError::Protocol(format!(
                    "graph row of kind {kind}, not node or edge"
                )))
            }
        }
    }
    Ok(chunk)
}

#[async_trait]
impl Cursor for SidecarCursor {
    fn shape(&self) -> &Shape {
        &self.shape
    }

    async fn next_batch(&mut self, hint: FetchHint) -> Result<Option<Batch>, DbError> {
        if self.closed {
            return Err(DbError::Closed);
        }
        if self.done {
            return Ok(None);
        }
        let (reply, bytes) = self
            .link
            .call(
                "fetch",
                json!({
                    "cursor": self.id,
                    "max_rows": hint.max_rows,
                    "max_bytes": hint.max_bytes,
                    "target_ms": hint.target_ms,
                }),
            )
            .await?;
        let reply: FetchReply = serde_json::from_value(reply)
            .map_err(|e| DbError::Protocol(format!("bad fetch reply: {e}")))?;
        self.resume = reply.resume_token().map_err(DbError::Protocol)?;
        let Some(batch) = reply.batch else {
            self.done = true;
            return Ok(None);
        };
        if batch.rows.len() > hint.max_rows.max(1) as usize {
            return Err(DbError::Protocol(format!(
                "sidecar returned {} rows for a {}-row fetch",
                batch.rows.len(),
                hint.max_rows
            )));
        }
        let count = batch.rows.len();
        let payload = match self.shape {
            Shape::Pairs { .. } => Payload::Pairs(pairs(batch.rows)?),
            Shape::Graph(_) => Payload::Graph(graph(batch.rows)?),
            _ => Payload::Rows(self.table(batch.rows)?),
        };
        let seq = self.stats.batches;
        self.stats.batches += 1;
        self.stats.rows += count as u64;
        self.stats.bytes += bytes as u64;
        Ok(Some(Batch {
            seq,
            payload,
            schema_delta: Vec::new(),
            notices: Vec::new(),
        }))
    }

    fn resume_token(&self) -> Option<ResumeToken> {
        self.resume.clone()
    }

    fn stats(&self) -> CursorStats {
        self.stats
    }

    async fn close(&mut self) -> Result<(), DbError> {
        if self.closed || self.id == 0 {
            self.closed = true;
            return Ok(());
        }
        self.closed = true;
        let close = self.link.call("close_cursor", json!({ "cursor": self.id }));
        match tokio::time::timeout(KILL_GRACE, close).await {
            Ok(result) => result.map(|_| ()),
            Err(_) => {
                self.link.process.kill();
                Err(DbError::Timeout)
            }
        }
    }
}

impl Drop for SidecarCursor {
    fn drop(&mut self) {
        if self.closed || self.id == 0 {
            return;
        }
        let link = self.link.clone();
        let id = self.id;
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = link.call("close_cursor", json!({ "cursor": id })).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn pair_and_graph_rows_decode_into_their_payloads() {
        let got = pairs(vec![
            vec![json!("app/a"), json!({"$t": "bytes", "v": "/w=="})],
            vec![json!("app/b"), json!({"$t": "absent"})],
        ])
        .unwrap();
        assert_eq!(
            got,
            [
                (
                    Value::Str(Arc::from("app/a")),
                    Value::Bytes(bytes::Bytes::from_static(b"\xff"))
                ),
                (Value::Str(Arc::from("app/b")), Value::Absent),
            ]
        );
        assert!(pairs(vec![vec![json!("k")]]).is_err());

        let node = json!({"$t": "document", "v": [["elementId", "4:x:0"], ["labels", {"$t": "array", "v": ["P"]}]]});
        let chunk = graph(vec![
            vec![json!("node"), node.clone()],
            vec![
                json!("edge"),
                json!({"$t": "document", "v": [["type", "KNOWS"]]}),
            ],
        ])
        .unwrap();
        assert_eq!((chunk.nodes.len(), chunk.edges.len()), (1, 1));
        assert!(matches!(&chunk.nodes[0], Value::Document(d) if d.len() == 2));
        assert!(graph(vec![vec![json!("path"), node.clone()]]).is_err());
        assert!(graph(vec![vec![json!("node"), json!({"x": 1})]]).is_err());
    }
}
