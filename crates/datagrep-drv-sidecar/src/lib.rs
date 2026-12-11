#![warn(rust_2018_idioms)]
#![warn(clippy::all)]

mod breaker;
mod canceller;
mod catalog;
mod connection;
mod cursor;
mod driver;
pub mod frame;
mod install;
pub mod manifest;
mod process;
mod transaction;
mod tunnel;
pub mod wire;

pub use canceller::SidecarCanceller;
pub use catalog::SidecarCatalog;
pub use connection::SidecarConnection;
pub use cursor::SidecarCursor;
pub use driver::{is_installed, parse_url, SidecarDriver};
pub use install::{install, installable};
pub use manifest::{
    manifest, manifest_for_url, EngineManifest, BIGQUERY, CASSANDRA, CLICKHOUSE, ENGINES, ETCD,
    NEO4J, ORACLE, SNOWFLAKE, TRINO,
};
pub use transaction::SidecarTransaction;
pub use tunnel::{Dial, DialFuture, Duplex, TunnelRoute, TUNNEL_KEY};
