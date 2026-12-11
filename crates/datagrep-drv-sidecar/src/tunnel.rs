use std::collections::HashMap;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use tokio::io::{AsyncRead, AsyncWrite};

use datagrep_api::config::{ConfigValue, ConnectionConfig};

// The config key that names a registered route; it never reaches the sidecar.
pub const TUNNEL_KEY: &str = "ssh_tunnel";
// Names the inherited control socket in the child's environment.
pub(crate) const TUNNEL_FD_ENV: &str = "DATAGREP_TUNNEL_FD";

pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}

pub type DialFuture = Pin<Box<dyn Future<Output = std::io::Result<Box<dyn Duplex>>> + Send>>;
// Opens one fresh stream to the profile's server through its SSH tunnel.
pub type Dial = Arc<dyn Fn() -> DialFuture + Send + Sync>;

fn routes() -> &'static Mutex<HashMap<String, Dial>> {
    static ROUTES: OnceLock<Mutex<HashMap<String, Dial>>> = OnceLock::new();
    ROUTES.get_or_init(Default::default)
}

pub(crate) fn lookup(token: &str) -> Option<Dial> {
    routes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(token)
        .cloned()
}

/// A tunnel the sidecar reaches through passed sockets; dropping it stops new connections using it.
pub struct TunnelRoute {
    token: String,
}

impl std::fmt::Debug for TunnelRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelRoute").finish_non_exhaustive()
    }
}

impl TunnelRoute {
    pub fn open(dial: Dial) -> Self {
        // Unguessable, so a config imported from elsewhere cannot borrow another profile's tunnel.
        let token = format!(
            "{:016x}{:016x}",
            std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish(),
            std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish()
        );
        routes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(token.clone(), dial);
        Self { token }
    }

    // Points `config` at this route; the host and port stay, so TLS still verifies the real server name.
    pub fn apply(&self, config: &mut ConnectionConfig) {
        config
            .values
            .insert(TUNNEL_KEY.to_string(), ConfigValue::Str(self.token.clone()));
    }
}

impl Drop for TunnelRoute {
    fn drop(&mut self) {
        routes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.token);
    }
}

#[cfg(unix)]
pub(crate) use unix::{serve_dials, socket_pair};

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::{AsRawFd, RawFd};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest};
    use tokio::net::UnixStream;

    use super::Dial;

    const DIAL_TIMEOUT: Duration = Duration::from_secs(30);
    const MAX_MESSAGE: usize = 512;
    const OK: u8 = 0;
    const FAILED: u8 = 1;

    #[cfg(target_os = "linux")]
    const SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    const SEND_FLAGS: libc::c_int = 0;

    // A write to a peer that has gone must be an error, not a SIGPIPE that kills the app.
    fn no_sigpipe(_fd: RawFd) -> io::Result<()> {
        #[cfg(target_vendor = "apple")]
        {
            let on: libc::c_int = 1;
            // SAFETY: setsockopt reads a c_int that outlives the call.
            let rc = unsafe {
                libc::setsockopt(
                    _fd,
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&on as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    // Our end ready for tokio, and the end that goes to the child.
    pub(crate) fn socket_pair() -> io::Result<(UnixStream, std::os::unix::net::UnixStream)> {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
        no_sigpipe(ours.as_raw_fd())?;
        ours.set_nonblocking(true)?;
        Ok((UnixStream::from_std(ours)?, theirs))
    }

    fn send_with_fd(sock: RawFd, data: &[u8], fd: Option<RawFd>) -> io::Result<usize> {
        let mut iov = libc::iovec {
            iov_base: data.as_ptr() as *mut libc::c_void,
            iov_len: data.len(),
        };
        // u64 storage keeps the cmsghdr aligned.
        let mut space = [0u64; 4];
        // SAFETY: msghdr is plain data; every pointer set below outlives the sendmsg call.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if let Some(fd) = fd {
            // SAFETY: CMSG_* only compute sizes and offsets inside `space`, which fits one descriptor.
            unsafe {
                let len = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
                debug_assert!(len <= std::mem::size_of_val(&space));
                msg.msg_control = space.as_mut_ptr().cast();
                msg.msg_controllen = len as _;
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
                std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), fd);
            }
        }
        // SAFETY: msg points at live buffers for the duration of the call.
        let n = unsafe { libc::sendmsg(sock, &msg, SEND_FLAGS) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    async fn reply(
        control: &mut UnixStream,
        status: u8,
        message: &str,
        fd: Option<RawFd>,
    ) -> io::Result<()> {
        let mut cut = message.len().min(MAX_MESSAGE);
        while !message.is_char_boundary(cut) {
            cut -= 1;
        }
        let mut frame = vec![status];
        frame.extend_from_slice(&(cut as u16).to_be_bytes());
        frame.extend_from_slice(&message.as_bytes()[..cut]);
        let raw = control.as_raw_fd();
        let sent = control
            .async_io(Interest::WRITABLE, || send_with_fd(raw, &frame, fd))
            .await?;
        // The descriptor rode on the first byte; the rest of a short write follows plainly.
        control.write_all(&frame[sent..]).await
    }

    async fn dial_one(dial: &Dial) -> io::Result<std::os::unix::net::UnixStream> {
        let mut far = tokio::time::timeout(DIAL_TIMEOUT, dial())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the SSH tunnel did not open a channel in time",
                )
            })??;
        let (mut near, theirs) = socket_pair()?;
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
        });
        Ok(theirs)
    }

    // One request byte per dial; the answer is status, u16 message length, message, plus the socket on success.
    pub(crate) async fn serve_dials(mut control: UnixStream, dial: Dial, engine: &'static str) {
        let mut request = [0u8; 1];
        while control.read_exact(&mut request).await.is_ok() {
            let sent = match dial_one(&dial).await {
                Ok(theirs) => reply(&mut control, OK, "", Some(theirs.as_raw_fd())).await,
                Err(e) => {
                    tracing::warn!(target: "sidecar", engine, error = %e, "SSH tunnel dial failed");
                    reply(&mut control, FAILED, &e.to_string(), None).await
                }
            };
            if sent.is_err() {
                break;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::Arc;

        fn recv_with_fd(sock: RawFd, buf: &mut [u8]) -> (usize, Option<RawFd>) {
            let mut iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let mut space = [0u64; 4];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = space.as_mut_ptr().cast();
            msg.msg_controllen = std::mem::size_of_val(&space) as _;
            let n = unsafe { libc::recvmsg(sock, &mut msg, 0) };
            assert!(n >= 0, "{}", io::Error::last_os_error());
            let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
            let fd = (!cmsg.is_null()).then(|| unsafe {
                std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>())
            });
            (n as usize, fd)
        }

        // Multi-threaded: the test blocks on the passed socket while the bridge task serves it.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_dial_passes_a_socket_that_reaches_the_far_end() {
            let dial: Dial = Arc::new(|| {
                Box::pin(async {
                    let (ours, mut theirs) = tokio::io::duplex(64);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4];
                        theirs.read_exact(&mut buf).await.unwrap();
                        theirs.write_all(&buf).await.unwrap();
                    });
                    Ok(Box::new(ours) as Box<dyn super::super::Duplex>)
                })
            });
            let (parent, child) = socket_pair().unwrap();
            tokio::spawn(serve_dials(parent, dial, "test"));
            let child_fd = child.as_raw_fd();
            let (n, fd) = tokio::task::spawn_blocking(move || {
                use std::io::Write;
                (&child).write_all(b"d").unwrap();
                let mut buf = [0u8; 16];
                let got = recv_with_fd(child_fd, &mut buf);
                drop(child);
                got
            })
            .await
            .unwrap();
            assert_eq!(n, 3);
            let fd = fd.expect("no descriptor came with the reply");
            // SAFETY: the descriptor was just received and is owned by nothing else.
            let mut passed = unsafe {
                <std::os::unix::net::UnixStream as std::os::fd::FromRawFd>::from_raw_fd(fd)
            };
            use std::io::{Read, Write};
            passed.write_all(b"ping").unwrap();
            let mut echo = [0u8; 4];
            passed.read_exact(&mut echo).unwrap();
            assert_eq!(&echo, b"ping");
        }

        #[tokio::test]
        async fn a_failed_dial_answers_with_the_reason_and_no_socket() {
            let dial: Dial = Arc::new(|| {
                Box::pin(async { Err(io::Error::other("channel open refused by sshd")) })
            });
            let (parent, child) = socket_pair().unwrap();
            tokio::spawn(serve_dials(parent, dial, "test"));
            let child_fd = child.as_raw_fd();
            let (n, fd, buf) = tokio::task::spawn_blocking(move || {
                use std::io::Write;
                (&child).write_all(b"d").unwrap();
                let mut buf = [0u8; 64];
                let (n, fd) = recv_with_fd(child_fd, &mut buf);
                drop(child);
                (n, fd, buf)
            })
            .await
            .unwrap();
            assert_eq!(fd, None);
            assert_eq!(buf[0], FAILED);
            let len = u16::from_be_bytes([buf[1], buf[2]]) as usize;
            assert_eq!(n, 3 + len);
            assert_eq!(&buf[3..n], b"channel open refused by sshd");
        }
    }
}
