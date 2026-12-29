use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

use datagrep_api::{ConnectCtx, Driver, ResolvedConfig};
use datagrep_drv_redis::RedisDriver;

#[tokio::test]
async fn rediss_opens_with_a_tls_client_hello() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut first = [0u8; 1];
        sock.read_exact(&mut first).await.unwrap();
        first[0]
    });

    let driver = RedisDriver::new();
    let cfg = driver
        .parse_url(&format!("rediss://127.0.0.1:{port}"))
        .unwrap();
    let ctx = ConnectCtx {
        connect_timeout: Some(Duration::from_secs(2)),
        ..ConnectCtx::default()
    };
    let result = driver
        .connect(&ResolvedConfig::without_secrets(cfg), ctx)
        .await;
    assert!(
        result.is_err(),
        "the fake server never answers the handshake"
    );
    let first = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap_or_else(|_| panic!("the client never dialled: {:?}", result.as_ref().err()))
        .unwrap();
    assert_eq!(first, 0x16, "the first byte is a TLS handshake record");
}
