use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use russh::client;
use russh::ChannelStream;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::error::TunnelError;
use crate::host_key::HostKeyPolicy;
use crate::tunnel::SshTunnel;

pub type Connector<P> = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<SshTunnel<P>, TunnelError>> + Send>>
        + Send
        + Sync,
>;

/// Opens channels to one fixed target over one SSH session, re-opening the session once it has dropped.
pub struct TunnelDialer<P: HostKeyPolicy + 'static> {
    session: Mutex<SshTunnel<P>>,
    connect: Connector<P>,
    target_host: String,
    target_port: u16,
}

impl<P: HostKeyPolicy + 'static> std::fmt::Debug for TunnelDialer<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelDialer")
            .field("target_host", &self.target_host)
            .field("target_port", &self.target_port)
            .finish_non_exhaustive()
    }
}

impl<P: HostKeyPolicy + 'static> TunnelDialer<P> {
    pub async fn start(
        connect: Connector<P>,
        target_host: String,
        target_port: u16,
    ) -> Result<Self, TunnelError> {
        Ok(Self {
            session: Mutex::new(connect().await?),
            connect,
            target_host,
            target_port,
        })
    }

    pub async fn open(&self) -> Result<ChannelStream<client::Msg>, TunnelError> {
        let tunnel = {
            let mut current = self.session.lock().await;
            if current.is_closed() {
                *current = (self.connect)().await?;
            }
            current.clone()
        };
        tunnel
            .open_stream(self.target_host.clone(), self.target_port)
            .await
    }
}

/// A 127.0.0.1 listener whose every accepted socket is carried over one SSH session to a fixed target.
pub struct LocalForward {
    addr: SocketAddr,
    accept: JoinHandle<()>,
}

impl std::fmt::Debug for LocalForward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalForward")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl LocalForward {
    pub async fn start<P: HostKeyPolicy + 'static>(
        connect: Connector<P>,
        target_host: String,
        target_port: u16,
    ) -> Result<Self, TunnelError> {
        let dialer = Arc::new(TunnelDialer::start(connect, target_host, target_port).await?);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let accept = tokio::spawn(async move {
            loop {
                let socket = match listener.accept().await {
                    Ok((socket, _)) => socket,
                    Err(error) => {
                        tracing::warn!(%error, "tunnel listener accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                tokio::spawn(carry(socket, dialer.clone()));
            }
        });
        Ok(Self { addr, accept })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for LocalForward {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

async fn carry<P: HostKeyPolicy + 'static>(mut socket: TcpStream, dialer: Arc<TunnelDialer<P>>) {
    match dialer.open().await {
        Ok(mut channel) => {
            let _ = tokio::io::copy_bidirectional(&mut socket, &mut channel).await;
        }
        Err(error) => tracing::warn!(%error, "could not open the forwarded channel"),
    }
}
