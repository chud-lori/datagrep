use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use datagrep_api::config::{ConfigValue, ConnectionConfig, ResolvedConfig};
use datagrep_api::driver::{ConnectCtx, Driver};
use datagrep_drv_mysql::MySqlDriver;

const CLIENT_SSL: u32 = 0x800;

/// A protocol-10 greeting, enough for the client to choose between TLS and plaintext.
fn greeting(caps: u32) -> Vec<u8> {
    let caps = caps | 0x1 | 0x200 | 0x2000 | 0x8000 | 0x80000;
    let mut p = vec![10];
    p.extend_from_slice(b"8.0.36\0");
    p.extend_from_slice(&7u32.to_le_bytes());
    p.extend_from_slice(b"abcdefgh\0");
    p.extend_from_slice(&(caps as u16).to_le_bytes());
    p.push(0x21);
    p.extend_from_slice(&2u16.to_le_bytes());
    p.extend_from_slice(&((caps >> 16) as u16).to_le_bytes());
    p.push(21);
    p.extend_from_slice(&[0; 10]);
    p.extend_from_slice(b"ijklmnopqrst\0");
    p.extend_from_slice(b"mysql_native_password\0");
    let mut out = (p.len() as u32).to_le_bytes()[..3].to_vec();
    out.push(0);
    out.extend(p);
    out
}

/// Serves one greeting and returns what the client sent after its first packet.
async fn serve_once(caps: u32) -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        sock.write_all(&greeting(caps)).await.unwrap();
        let mut header = [0u8; 4];
        sock.read_exact(&mut header).await.unwrap();
        let len = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
        let mut body = vec![0u8; len];
        sock.read_exact(&mut body).await.unwrap();
        let mut next = [0u8; 1];
        let n = sock.read(&mut next).await.unwrap_or(0);
        let mut out = body;
        out.extend_from_slice(&next[..n]);
        out
    });
    (port, task)
}

fn config(port: u16) -> ResolvedConfig {
    let mut values = BTreeMap::new();
    values.insert("host".into(), ConfigValue::Str("127.0.0.1".into()));
    values.insert("port".into(), ConfigValue::Num(f64::from(port)));
    values.insert("user".into(), ConfigValue::Str("u".into()));
    values.insert("tls".into(), ConfigValue::Str("require".into()));
    ResolvedConfig::without_secrets(ConnectionConfig {
        driver: Arc::from("mysql"),
        values,
    })
}

#[tokio::test]
async fn require_sends_an_ssl_request_then_a_tls_client_hello() {
    let (port, server) = serve_once(CLIENT_SSL).await;
    let result = MySqlDriver::new()
        .connect(&config(port), ConnectCtx::default())
        .await;
    assert!(
        result.is_err(),
        "the fake server never finishes a handshake"
    );
    let sent = server.await.unwrap();
    assert_eq!(
        sent.len(),
        33,
        "an SSLRequest is 32 bytes, then the TLS record"
    );
    let caps = u32::from_le_bytes(sent[..4].try_into().unwrap());
    assert_ne!(caps & CLIENT_SSL, 0);
    assert_eq!(
        sent[32], 0x16,
        "a TLS handshake record follows the SSLRequest"
    );
}

#[tokio::test]
async fn require_refuses_a_server_without_tls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        sock.write_all(&greeting(0)).await.unwrap();
        let mut rest = Vec::new();
        let _ = sock.read_to_end(&mut rest).await;
    });
    let err = MySqlDriver::new()
        .connect(&config(port), ConnectCtx::default())
        .await
        .err()
        .expect("no plaintext fallback");
    assert!(err.to_string().contains("SSL"), "{err}");
}
