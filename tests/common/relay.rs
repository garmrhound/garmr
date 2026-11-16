//! A TCP relay that can be unplugged, to make a server look down, or slow
//! down Postgres's answer to a `COMMIT`, to make a commit's outcome late.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// The tag of Postgres's `CommandComplete` for a `COMMIT`.
const COMMIT_COMPLETE: &[u8] = b"COMMIT\0";
const CHUNK_BYTES: usize = 64 * 1024;

/// Forwards every connection on its own loopback port to `target`.
///
/// While unplugged it closes every open connection and refuses new ones (it
/// accepts and drops them, so the port stays its own).
pub struct Relay {
    addr: SocketAddr,
    plugged: Arc<AtomicBool>,
    /// How long a reply holding a `COMMIT`'s completion is held back, in
    /// milliseconds; 0 for not at all.
    commit_delay_ms: Arc<AtomicU64>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: JoinHandle<()>,
}

impl Relay {
    pub async fn start(target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind relay");
        let addr = listener.local_addr().expect("relay address");
        let plugged = Arc::new(AtomicBool::new(true));
        let commit_delay_ms = Arc::new(AtomicU64::new(0));
        let connections = Arc::new(Mutex::new(Vec::new()));
        let accept = tokio::spawn({
            let plugged = Arc::clone(&plugged);
            let commit_delay_ms = Arc::clone(&commit_delay_ms);
            let connections = Arc::clone(&connections);
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    if !plugged.load(Ordering::SeqCst) {
                        continue; // dropped: the client sees the connection close
                    }
                    let delay = Arc::clone(&commit_delay_ms);
                    let forward = tokio::spawn(async move {
                        if let Ok(server) = TcpStream::connect(target).await {
                            forward(client, server, delay).await;
                        }
                    });
                    connections.lock().unwrap().push(forward);
                }
            }
        });
        Self {
            addr,
            plugged,
            commit_delay_ms,
            connections,
            accept,
        }
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Cuts every open connection and refuses new ones.
    pub fn unplug(&self) {
        self.plugged.store(false, Ordering::SeqCst);
        for connection in self.connections.lock().unwrap().drain(..) {
            connection.abort();
        }
    }

    pub fn plug(&self) {
        self.plugged.store(true, Ordering::SeqCst);
    }

    /// From now on, Postgres's answer to every `COMMIT` reaches the client
    /// `by` late (and so does everything after it on that connection).
    /// Postgres itself commits at once. `Duration::ZERO` stops it.
    #[allow(dead_code)] // not every test binary that shares the relay slows commits
    pub fn delay_commit_replies(&self, by: Duration) {
        let ms = u64::try_from(by.as_millis()).expect("a short delay");
        self.commit_delay_ms.store(ms, Ordering::SeqCst);
    }
}

/// Relays both ways until either side closes. Aborting the task drops both
/// sockets.
async fn forward(client: TcpStream, server: TcpStream, commit_delay_ms: Arc<AtomicU64>) {
    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = server.into_split();
    let to_server = async {
        let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
        let _ = server_write.shutdown().await;
    };
    let to_client = async {
        let mut buf = vec![0; CHUNK_BYTES];
        while let Ok(n) = server_read.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            let delay = commit_delay_ms.load(Ordering::SeqCst);
            if delay > 0
                && chunk
                    .windows(COMMIT_COMPLETE.len())
                    .any(|w| w == COMMIT_COMPLETE)
            {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            if client_write.write_all(chunk).await.is_err() {
                break;
            }
        }
        let _ = client_write.shutdown().await;
    };
    tokio::join!(to_server, to_client);
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.unplug();
        self.accept.abort();
    }
}
