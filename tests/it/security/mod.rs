//! Security regression suites, one module per rotation area in
//! `docs/security/testing.md`.
//!
//! Each test pins an attack or boundary check Garmr refuses today. A check
//! for a public hardening finding that is not yet fixed is marked
//! `#[ignore = "security: SEC-..."]`.

use std::{net::SocketAddr, time::Duration};

use axum::Router;
use garmr::accept::{self, Limits};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
};

mod admin_and_metrics;
mod model_routes;

/// A live HTTP/1.1 listener running `app` behind Garmr's own accept loop, so
/// raw-TCP tests exercise the same framing, header timeouts and `ConnectInfo`
/// wiring as `garmr serve`.
pub(super) struct LiveServer {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl LiveServer {
    pub(super) async fn start(app: Router) -> Self {
        Self::start_with_limits(app, Limits::default()).await
    }

    pub(super) async fn start_with_limits(app: Router, limits: Limits) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(accept::serve(listener, app, limits, async move {
            let _ = stopped.await;
        }));
        Self {
            addr,
            stop: Some(stop),
            task,
        }
    }

    pub(super) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Sends raw `payload` over a fresh TCP connection and reads until EOF or
    /// `wait` elapses, returning `(bytes_received, closed_by_peer)`.
    pub(super) async fn raw_send(&self, payload: &[u8], wait: Duration) -> (Vec<u8>, bool) {
        let mut stream = TcpStream::connect(self.addr).await.expect("connect");
        let _ = stream.write_all(payload).await;
        let mut received = Vec::new();
        let mut chunk = [0_u8; 8192];
        let closed = tokio::time::timeout(wait, async {
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return true,
                    Ok(n) => received.extend_from_slice(&chunk[..n]),
                }
            }
        })
        .await
        .unwrap_or(false);
        (received, closed)
    }

    /// Sends raw `payload` and returns as soon as the first HTTP response head
    /// (`\r\n\r\n`) arrives (or `wait` elapses).
    pub(super) async fn raw_send_until_head(&self, payload: &[u8], wait: Duration) -> Vec<u8> {
        let mut stream = TcpStream::connect(self.addr).await.expect("connect");
        let _ = stream.write_all(payload).await;
        let mut received = Vec::new();
        let mut chunk = [0_u8; 4096];
        let _ = tokio::time::timeout(wait, async {
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        received.extend_from_slice(&chunk[..n]);
                        if received.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
        })
        .await;
        received
    }

    pub(super) async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

/// Sends one HTTP/1.1 request over an open `TcpStream` and reads its full
/// `Content-Length` (or `0`-body) response so keep-alive sequences can run on
/// a single socket.
pub(super) async fn send_http1_on_socket(
    stream: &mut TcpStream,
    raw_request: &[u8],
) -> (u16, String, Vec<u8>) {
    stream.write_all(raw_request).await.expect("write request");
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let head_end = loop {
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .expect("response head within 5 s")
            .expect("socket read");
        assert!(read > 0, "unexpected EOF before response head");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("malformed status line in {head:?}"));
    let content_length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().expect("numeric content-length"))
        })
        .unwrap_or(0);
    while buffer.len() < head_end + 4 + content_length {
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .expect("response body within 5 s")
            .expect("socket read");
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body = buffer[head_end + 4..].to_vec();
    (status, head, body)
}
