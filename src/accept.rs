//! Garmr's own accept loop, in place of `axum::serve` (milestone 7's
//! listener part, pulled forward into stream A on 2026-12-12).
//!
//! Every listener (the gateway's, the admin API's and the metrics') is
//! served by [`serve`], which gives each connection:
//!
//! - **HTTP/1 only.** hyper's HTTP/1 server alone: a cleartext HTTP/2
//!   attempt (prior knowledge, the `PRI * HTTP/2.0` preface) is refused and
//!   the connection closed. `axum::serve` also accepted HTTP/2 under hyper's
//!   default settings.
//! - **A header-read timeout** ([`Limits::header_read_timeout`]). hyper
//!   starts it whenever the connection waits for a request's head, so it
//!   bounds both a client that trickles its headers and an idle keep-alive
//!   connection between requests. A connection that runs out of it is closed.
//! - **A write stall timeout** ([`Limits::write_stall_timeout`]). A write
//!   to the client that makes no progress for this long closes the
//!   connection ([`stall`]), so a client that stops reading its responses
//!   (pipelining requests it never reads, or leaving a stream unread) can't
//!   hold a slot: hyper's header timer never runs while a response is stuck.
//! - **A cap on open connections** ([`Limits::max_connections`]). The loop
//!   takes a slot before it accepts, so past the cap new connections wait in
//!   the kernel's backlog, unanswered, until one closes; nothing already
//!   open is dropped.
//! - **The peer's address** as axum's `ConnectInfo<SocketAddr>`, which the
//!   rejected-key logs read, as `into_make_service_with_connect_info` gave.
//! - **Graceful shutdown.** When `stop` resolves, the listener is closed,
//!   each open connection finishes the request in hand and closes, and
//!   [`serve`] returns once every one has, or at [`Limits::drain_limit`]
//!   ([`crate::shutdown::DRAIN_LIMIT`] by default), when the connections
//!   still open are aborted. Aborting drops each one's response, so a stream
//!   cut there still writes its usage record and settlement before the
//!   settlement queue's flush, not after it (the 4b plan's follow-up from
//!   the shutdown bound's review: `axum::serve` left them running).

use std::{future::Future, io, sync::Arc, time::Duration};

use axum::{Router, extract::ConnectInfo};
use hyper::{Request, body::Incoming, server::conn::http1};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::GracefulShutdown,
};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinSet};
use tower::ServiceExt;

mod stall;

/// How long a connection may take to send a request's headers, and how long
/// it may sit idle between requests. Go's guidance for `ReadHeaderTimeout`
/// and nginx's `client_header_timeout` are in this range; a client on a slow
/// link still sends a few kilobytes of headers in well under a second.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Open connections per listener. Each costs a task and hyper's buffers
/// (tens of kilobytes) until it closes, so this bounds what idle or slow
/// connections can hold, well inside a default `ulimit -n` of 1024 plus
/// the upstream and database connections.
pub const MAX_CONNECTIONS: usize = 512;

/// How long a write to the client may make no progress before the
/// connection is closed: a client that reads nothing for this long has
/// stopped reading. Long enough for a congested link or a paused client
/// process; a slow but steady reader resets it with every write.
pub const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the gateway's routes may take to receive a request's whole
/// body, from its headers (`server.body_deadline_ms`). A 32 MB body, the
/// most the gateway reads, arrives in this time at about 4 Mbit/s.
pub const BODY_DEADLINE: Duration = Duration::from_secs(60);

/// How long the loop rests after an accept error that is not about one
/// connection (out of file descriptors, say), as `axum::serve` did, so it
/// doesn't spin.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_secs(1);

/// Open files a gateway needs besides its sockets: standard streams, the
/// runtime's event queue, the resolver, config and secret files, logs.
/// Generous, since the count it pads is an estimate.
pub const OTHER_OPEN_FILES: u64 = 64;

/// About how many open files the process needs with every listener at its
/// cap: per gateway connection two (the client's socket and, while its
/// request is sent, the provider's), per admin or metrics connection one,
/// each listening socket, `database_connections` (the most the store opens,
/// [`crate::store::connections_at_most`]), and [`OTHER_OPEN_FILES`].
/// `other_listeners`: the admin and metrics listeners of their own (none in
/// single-port mode, where they share the gateway's cap).
#[must_use]
pub fn open_files_at_caps(limits: &Limits, other_listeners: u64, database_connections: u32) -> u64 {
    let cap = u64::try_from(limits.max_connections.max(1)).unwrap_or(u64::MAX);
    cap.saturating_mul(other_listeners.saturating_add(2))
        .saturating_add(other_listeners.saturating_add(1))
        .saturating_add(u64::from(database_connections))
        .saturating_add(OTHER_OPEN_FILES)
}

/// This process's soft limit on open files (`RLIMIT_NOFILE`), read from
/// `/proc/self/limits`; `None` where there is no such file (not Linux), it
/// can't be read, or the limit is unlimited.
#[must_use]
pub fn soft_open_file_limit() -> Option<u64> {
    std::fs::read_to_string("/proc/self/limits")
        .ok()
        .and_then(|limits| soft_open_files(&limits))
}

/// The soft limit in `/proc/<pid>/limits`' "Max open files" row.
fn soft_open_files(limits: &str) -> Option<u64> {
    let row = limits
        .lines()
        .find(|line| line.starts_with("Max open files"))?;
    row.split_whitespace().nth(3)?.parse().ok()
}

/// The warning `garmr check` and startup give when the caps could need
/// more open files than the soft limit allows; `None` when they fit or the
/// limit is unknown. Past the limit, accepting fails (`EMFILE`, logged once
/// a second) and so do new provider and database connections.
#[must_use]
pub fn open_files_warning(needed: u64, soft_limit: Option<u64>) -> Option<String> {
    let soft_limit = soft_limit?;
    (needed > soft_limit).then(|| {
        format!(
            "at their connection caps the listeners, provider connections and Postgres pools \
             may need about {needed} open files, above this process's soft limit of \
             {soft_limit} (RLIMIT_NOFILE): past it new connections fail; raise the limit \
             (ulimit -n, LimitNOFILE= under systemd, --ulimit nofile= in Docker) or lower \
             server.max_connections"
        )
    })
}

/// One listener's limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// See [`HEADER_READ_TIMEOUT`].
    pub header_read_timeout: Duration,
    /// See [`MAX_CONNECTIONS`]. At least 1.
    pub max_connections: usize,
    /// See [`WRITE_STALL_TIMEOUT`].
    pub write_stall_timeout: Duration,
    /// From `stop` to aborting the connections still open.
    pub drain_limit: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            header_read_timeout: HEADER_READ_TIMEOUT,
            max_connections: MAX_CONNECTIONS,
            write_stall_timeout: WRITE_STALL_TIMEOUT,
            drain_limit: crate::shutdown::DRAIN_LIMIT,
        }
    }
}

/// The limits in force, in one line: the banner's `limits` line and
/// `garmr check`'s. `body_deadline` is the gateway's (`server.body_deadline_ms`).
#[must_use]
pub fn describe(limits: &Limits, body_deadline: Duration) -> String {
    format!(
        "HTTP/1.1 only; headers within {}; at most {} connections per listener; a response \
         unread for {} closes its connection; request bodies within {} on the gateway's routes",
        human(limits.header_read_timeout),
        limits.max_connections,
        human(limits.write_stall_timeout),
        human(body_deadline),
    )
}

/// Whole seconds as `N s`, anything else as `N ms` (the keys are in
/// milliseconds, so nothing finer is configurable).
fn human(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis.is_multiple_of(1_000) {
        format!("{} s", millis / 1_000)
    } else {
        format!("{millis} ms")
    }
}

/// Serves `app` on `listener` until `stop` resolves, then closes the
/// listener and waits for the open connections to finish, aborting those
/// still open at [`Limits::drain_limit`] (see the module docs). Accept errors never end it: one about a single connection is
/// skipped, any other is logged and retried after a pause.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    limits: Limits,
    stop: impl Future<Output = ()>,
) {
    let slots = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    let graceful = GracefulShutdown::new();
    let mut connections = JoinSet::new();
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout);
    tokio::pin!(stop);

    loop {
        let permit = tokio::select! {
            biased;
            () = &mut stop => break,
            permit = Arc::clone(&slots).acquire_owned() => match permit {
                Ok(permit) => permit,
                // The semaphore is never closed.
                Err(_) => break,
            },
        };
        let (stream, peer) = tokio::select! {
            biased;
            () = &mut stop => break,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) if is_connection_error(&error) => continue,
                Err(error) => {
                    tracing::error!(%error, "failed to accept a connection");
                    // The pause gives way to `stop`, so shutdown never waits it out.
                    tokio::select! {
                        biased;
                        () = &mut stop => break,
                        () = tokio::time::sleep(ACCEPT_ERROR_PAUSE) => continue,
                    }
                }
            },
        };

        // Forget the connections that have finished, so the set holds only
        // open ones (at most `max_connections`).
        while connections.try_join_next().is_some() {}

        let app = app.clone();
        let service = hyper::service::service_fn(move |mut request: Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            app.clone().oneshot(request)
        });
        let connection = graceful.watch(builder.serve_connection(
            TokioIo::new(stall::StallGuard::new(stream, limits.write_stall_timeout)),
            service,
        ));
        connections.spawn(async move {
            if let Err(error) = connection.await {
                // A header timeout, a refused HTTP/2 preface, a client that
                // left: the connection's own business, not the server's.
                tracing::debug!(%error, "connection closed with an error");
            }
            drop(permit);
        });
    }

    drop(listener);
    if tokio::time::timeout(limits.drain_limit, graceful.shutdown())
        .await
        .is_err()
    {
        // Forget the connections that finished during the drain, so the
        // count is of those about to be aborted.
        while connections.try_join_next().is_some() {}
        tracing::warn!(
            open = connections.len(),
            "drain timed out, closing remaining connections"
        );
    }
    connections.shutdown().await;
}

/// Errors about one connection that went away before it was accepted.
fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::{extract::ConnectInfo, routing::get};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::oneshot,
        task::JoinHandle,
        time::{Instant, timeout},
    };

    use super::*;

    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nhost: x\r\n\r\n";
    const CLOSING_REQUEST: &[u8] = b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";
    const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

    struct Server {
        addr: SocketAddr,
        stop: Option<oneshot::Sender<()>>,
        task: JoinHandle<()>,
    }

    impl Server {
        async fn start(app: Router, limits: Limits) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (stop, stopped) = oneshot::channel::<()>();
            let task = tokio::spawn(serve(listener, app, limits, async move {
                let _ = stopped.await;
            }));
            Self {
                addr,
                stop: Some(stop),
                task,
            }
        }

        fn stop(&mut self) {
            let _ = self.stop.take().unwrap().send(());
        }
    }

    fn hello() -> Router {
        Router::new().route("/", get(|| async { "hello" }))
    }

    fn limits(header_read_timeout: Duration, max_connections: usize) -> Limits {
        Limits {
            header_read_timeout,
            max_connections,
            ..Limits::default()
        }
    }

    /// Reads until the server closes the connection, or `within` passes.
    async fn read_to_close(stream: &mut TcpStream, within: Duration) -> Option<Vec<u8>> {
        let mut read = Vec::new();
        match timeout(within, stream.read_to_end(&mut read)).await {
            Ok(_) => Some(read),
            Err(_) => None,
        }
    }

    /// Reads one response's head and body (`hello`'s fixed length).
    async fn read_response(stream: &mut TcpStream, within: Duration) -> Option<String> {
        let mut read = Vec::new();
        let mut buffer = [0_u8; 1024];
        let deadline = Instant::now() + within;
        while !String::from_utf8_lossy(&read).ends_with("hello") {
            let n = match tokio::time::timeout_at(deadline, stream.read(&mut buffer)).await {
                Ok(Ok(0)) | Err(_) => return None,
                Ok(Ok(n)) => n,
                Ok(Err(error)) => panic!("read failed: {error}"),
            };
            read.extend_from_slice(&buffer[..n]);
        }
        Some(String::from_utf8_lossy(&read).into_owned())
    }

    #[test]
    fn the_defaults_are_the_documented_ones() {
        assert_eq!(
            Limits::default(),
            Limits {
                header_read_timeout: Duration::from_secs(10),
                max_connections: 512,
                write_stall_timeout: Duration::from_secs(30),
                drain_limit: Duration::from_secs(6),
            },
            "the README, SECURITY.md and docs/operations.md state these"
        );
    }

    #[test]
    fn the_limits_are_described_in_one_line_for_the_banner_and_garmr_check() {
        // Arrange
        let custom = Limits {
            header_read_timeout: Duration::from_millis(2_500),
            max_connections: 64,
            write_stall_timeout: Duration::from_millis(1_500),
            ..Limits::default()
        };

        // Act
        let default = describe(&Limits::default(), BODY_DEADLINE);
        let custom = describe(&custom, Duration::from_secs(120));

        // Assert
        assert_eq!(
            default,
            "HTTP/1.1 only; headers within 10 s; at most 512 connections per listener; \
             a response unread for 30 s closes its connection; \
             request bodies within 60 s on the gateway's routes"
        );
        assert_eq!(
            custom,
            "HTTP/1.1 only; headers within 2500 ms; at most 64 connections per listener; \
             a response unread for 1500 ms closes its connection; \
             request bodies within 120 s on the gateway's routes"
        );
    }

    #[tokio::test]
    async fn an_http1_request_is_answered() {
        // Arrange
        let server = Server::start(hello(), Limits::default()).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();

        // Act
        client.write_all(REQUEST).await.unwrap();
        let response = read_response(&mut client, Duration::from_secs(5)).await;

        // Assert
        let response = response.expect("a response");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    }

    #[tokio::test]
    async fn the_handler_sees_the_peers_address() {
        // Arrange
        let app = Router::new().route(
            "/",
            get(
                |ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { format!("{peer} hello") },
            ),
        );
        let server = Server::start(app, Limits::default()).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        let local = client.local_addr().unwrap();

        // Act
        client.write_all(REQUEST).await.unwrap();
        let response = read_response(&mut client, Duration::from_secs(5)).await;

        // Assert
        assert!(
            response
                .expect("a response")
                .contains(&format!("{local} hello")),
            "the client's own address"
        );
    }

    #[tokio::test]
    async fn headers_that_never_finish_are_cut_off_at_the_timeout() {
        // Arrange
        let server = Server::start(hello(), limits(Duration::from_millis(200), 8)).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        let started = Instant::now();

        // Act: a request line, one header, and then nothing.
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n")
            .await
            .unwrap();
        let read = read_to_close(&mut client, Duration::from_secs(5)).await;

        // Assert
        let read = read.expect("the server closes the connection");
        assert!(started.elapsed() >= Duration::from_millis(200));
        let text = String::from_utf8_lossy(&read);
        assert!(
            text.is_empty() || text.starts_with("HTTP/1.1 408"),
            "nothing, or a 408: {text}"
        );
    }

    #[tokio::test]
    async fn headers_trickled_a_byte_at_a_time_are_cut_off_at_the_timeout() {
        // Arrange
        let server = Server::start(hello(), limits(Duration::from_millis(300), 8)).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        let started = Instant::now();

        // Act: one byte every 50 ms, each well inside any per-read timeout.
        let mut cut_off = false;
        for byte in REQUEST.iter().take(REQUEST.len() - 1).cycle().take(200) {
            if client.write_all(&[*byte]).await.is_err() {
                cut_off = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            if started.elapsed() > Duration::from_secs(2) {
                break;
            }
        }
        let read = read_to_close(&mut client, Duration::from_secs(2)).await;

        // Assert
        assert!(
            cut_off || read.is_some(),
            "the connection is closed though bytes kept coming"
        );
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[tokio::test]
    async fn an_idle_keep_alive_connection_is_closed_at_the_timeout() {
        // Arrange
        let server = Server::start(hello(), limits(Duration::from_millis(200), 8)).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client.write_all(REQUEST).await.unwrap();
        read_response(&mut client, Duration::from_secs(5))
            .await
            .expect("the first response");

        // Act: send nothing more.
        let read = read_to_close(&mut client, Duration::from_secs(5)).await;

        // Assert
        assert!(read.is_some(), "the idle connection is closed");
    }

    #[tokio::test]
    async fn cleartext_http2_with_prior_knowledge_is_refused() {
        // Arrange
        let server = Server::start(hello(), Limits::default()).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();

        // Act: the HTTP/2 connection preface, then an empty SETTINGS frame.
        client.write_all(H2_PREFACE).await.unwrap();
        client
            .write_all(&[0, 0, 0, 0x4, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        let read = read_to_close(&mut client, Duration::from_secs(5)).await;

        // Assert: closed, and never an HTTP/2 SETTINGS frame back (a frame
        // header whose type byte, the fourth, is 0x4).
        let read = read.expect("the server closes the connection");
        assert!(
            read.len() < 9 || read[3] != 0x4 || read.starts_with(b"HTTP/1.1"),
            "an HTTP/2 answer: {read:?}"
        );
        let text = String::from_utf8_lossy(&read);
        assert!(
            text.is_empty() || text.starts_with("HTTP/1.1 "),
            "nothing, or an HTTP/1.1 error: {text}"
        );
    }

    #[tokio::test]
    async fn past_the_cap_a_connection_waits_until_one_closes() {
        // Arrange: a cap of one, held by an idle keep-alive connection.
        let server = Server::start(hello(), limits(Duration::from_secs(30), 1)).await;
        let mut first = TcpStream::connect(server.addr).await.unwrap();
        first.write_all(REQUEST).await.unwrap();
        read_response(&mut first, Duration::from_secs(5))
            .await
            .expect("the first connection is served");

        // Act
        let mut second = TcpStream::connect(server.addr).await.unwrap();
        second.write_all(REQUEST).await.unwrap();
        let while_capped = read_response(&mut second, Duration::from_millis(300)).await;
        drop(first);
        let once_freed = read_response(&mut second, Duration::from_secs(5)).await;

        // Assert
        assert!(while_capped.is_none(), "answered past the cap");
        assert!(
            once_freed
                .expect("answered once a slot frees")
                .starts_with("HTTP/1.1 200"),
            "a 200"
        );
    }

    #[tokio::test]
    async fn a_client_that_never_reads_its_responses_loses_its_slot() {
        // Arrange: a cap of one, and a client with a small receive buffer
        // that pipelines requests and never reads an answer, so the server's
        // writes stall and hyper's header timer (30 s here) never starts.
        let stall = Limits {
            header_read_timeout: Duration::from_secs(30),
            max_connections: 1,
            write_stall_timeout: Duration::from_millis(300),
            ..Limits::default()
        };
        let server = Server::start(hello(), stall).await;
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(1024).unwrap();
        let mut silent = socket.connect(server.addr).await.unwrap();
        let pipelined = REQUEST.repeat(50_000);
        let writer = tokio::spawn(async move {
            // The server stops reading once its writes stall, so this
            // blocks, then fails when the connection is closed.
            let _ = silent.write_all(&pipelined).await;
            silent
        });

        // Act
        let mut next = TcpStream::connect(server.addr).await.unwrap();
        next.write_all(REQUEST).await.unwrap();
        let answered = read_response(&mut next, Duration::from_secs(5)).await;

        // Assert
        assert!(
            answered
                .expect("the next client is served once the silent one is closed")
                .starts_with("HTTP/1.1 200"),
            "a 200"
        );
        writer.abort();
    }

    #[tokio::test]
    async fn on_stop_a_request_in_hand_finishes_and_the_listener_closes() {
        // Arrange: a handler that takes 300 ms.
        let app = Router::new().route(
            "/",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                "hello"
            }),
        );
        let mut server = Server::start(app, Limits::default()).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client.write_all(CLOSING_REQUEST).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Act
        server.stop();
        let response = read_response(&mut client, Duration::from_secs(5)).await;
        let finished = timeout(Duration::from_secs(5), &mut server.task).await;

        // Assert
        assert!(
            response
                .expect("the request in hand is answered")
                .starts_with("HTTP/1.1 200"),
            "a 200"
        );
        assert!(finished.is_ok(), "serve returns once the connection closes");
        assert!(
            TcpStream::connect(server.addr).await.is_err(),
            "the listener is closed"
        );
    }

    #[tokio::test]
    async fn on_stop_an_idle_connection_is_closed_and_serve_returns() {
        // Arrange
        let mut server = Server::start(hello(), Limits::default()).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client.write_all(REQUEST).await.unwrap();
        read_response(&mut client, Duration::from_secs(5))
            .await
            .expect("the first response");

        // Act
        server.stop();
        let finished = timeout(Duration::from_secs(5), &mut server.task).await;
        let read = read_to_close(&mut client, Duration::from_secs(5)).await;

        // Assert
        assert!(
            finished.is_ok(),
            "serve returns without waiting for the timeout"
        );
        assert!(read.is_some(), "the idle connection is closed");
    }

    #[tokio::test]
    async fn on_stop_while_waiting_for_a_slot_at_the_cap_serve_returns() {
        // Arrange: a cap of one, held by an idle keep-alive connection, and a
        // second connection waiting in the backlog, so the loop is parked on
        // the slot, not on `accept`.
        let mut server = Server::start(hello(), limits(Duration::from_secs(30), 1)).await;
        let mut first = TcpStream::connect(server.addr).await.unwrap();
        first.write_all(REQUEST).await.unwrap();
        read_response(&mut first, Duration::from_secs(5))
            .await
            .expect("the first connection is served");
        let mut second = TcpStream::connect(server.addr).await.unwrap();
        second.write_all(REQUEST).await.unwrap();
        let while_capped = read_response(&mut second, Duration::from_millis(200)).await;

        // Act
        server.stop();
        let finished = timeout(Duration::from_secs(2), &mut server.task).await;

        // Assert
        assert!(while_capped.is_none(), "answered past the cap");
        assert!(
            finished.is_ok(),
            "serve returns on stop while waiting for a slot, well inside the drain limit"
        );
        assert!(
            read_to_close(&mut first, Duration::from_secs(5))
                .await
                .is_some(),
            "the idle connection is closed"
        );
    }

    #[tokio::test]
    async fn at_the_drain_limit_a_request_still_open_is_aborted() {
        // Arrange: a handler that never finishes, and tells when it is dropped.
        struct Dropped(Option<oneshot::Sender<()>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _ = self.0.take().map(|tell| tell.send(()));
            }
        }
        let (tell, mut dropped) = oneshot::channel::<()>();
        let tell = Arc::new(std::sync::Mutex::new(Some(tell)));
        let app = Router::new().route(
            "/",
            get(move || {
                let guard = Dropped(tell.lock().unwrap().take());
                async move {
                    let _guard = guard;
                    std::future::pending::<()>().await;
                    "never"
                }
            }),
        );
        let drain = Limits {
            drain_limit: Duration::from_millis(200),
            ..Limits::default()
        };
        let mut server = Server::start(app, drain).await;
        let mut client = TcpStream::connect(server.addr).await.unwrap();
        client.write_all(REQUEST).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();

        // Act
        server.stop();
        let finished = timeout(Duration::from_secs(5), &mut server.task).await;

        // Assert
        assert!(finished.is_ok(), "serve returns at the drain limit");
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(
            matches!(dropped.try_recv(), Ok(())),
            "the request's future was dropped before serve returned"
        );
    }

    #[test]
    fn the_open_files_at_the_caps_count_two_per_gateway_connection() {
        // Arrange
        let limits = limits(HEADER_READ_TIMEOUT, 512);

        // Act
        let gateway_only = open_files_at_caps(&limits, 0, 0);
        let with_both = open_files_at_caps(&limits, 2, 30);

        // Assert
        assert_eq!(gateway_only, 2 * 512 + 1 + OTHER_OPEN_FILES);
        assert_eq!(with_both, 4 * 512 + 3 + 30 + OTHER_OPEN_FILES);
    }

    #[test]
    fn the_soft_open_file_limit_is_read_from_the_limits_table() {
        // Arrange
        let table = "Limit                     Soft Limit           Hard Limit           Units     \n\
                     Max processes             63704                63704                processes \n\
                     Max open files            1024                 524288               files     \n";
        let unlimited =
            "Max open files            unlimited            unlimited            files     \n";

        // Act / Assert
        assert_eq!(soft_open_files(table), Some(1024));
        assert_eq!(soft_open_files(unlimited), None);
        assert_eq!(soft_open_files("no such row"), None);
    }

    #[test]
    fn the_default_caps_warn_under_a_soft_limit_of_1024_only() {
        // Arrange: the defaults, durable with admin and metrics listeners of
        // their own and the default database pool of 16.
        let needed = open_files_at_caps(
            &Limits::default(),
            2,
            crate::store::connections_at_most(16, true),
        );

        // Act
        let at_1024 = open_files_warning(needed, Some(1024));
        let at_a_million = open_files_warning(needed, Some(1_048_576));
        let unknown = open_files_warning(needed, None);

        // Assert
        let warning = at_1024.expect("the defaults exceed 1024");
        assert!(
            warning.contains(&format!("about {needed} open files")),
            "{warning}"
        );
        assert!(warning.contains("soft limit of 1024"), "{warning}");
        assert!(warning.contains("server.max_connections"), "{warning}");
        assert_eq!(at_a_million, None);
        assert_eq!(unknown, None);
    }

    #[test]
    fn only_per_connection_accept_errors_are_skipped_silently() {
        assert!(is_connection_error(&io::Error::from(
            io::ErrorKind::ConnectionAborted
        )));
        assert!(!is_connection_error(&io::Error::other(
            "too many open files"
        )));
    }
}
