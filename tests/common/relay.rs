//! A TCP relay that can be unplugged, to make a server look down, or upset
//! a transaction's `COMMIT` (its answer late or lost, or the `COMMIT`
//! itself never delivered), to make a commit's outcome unknown to the
//! client.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::Instant,
};

/// A `COMMIT` statement as the client sends it (in a `Query` or `Parse`
/// message), and the tag of Postgres's `CommandComplete` for one.
const COMMIT: &[u8] = b"COMMIT\0";
const CHUNK_BYTES: usize = 64 * 1024;

/// What the relay does to a transaction's `COMMIT` and Postgres's answer.
#[allow(dead_code)] // not every test binary that shares the relay upsets commits
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtCommit {
    /// Forwards both.
    Pass,
    /// Postgres commits at once; its answer (and everything after it on
    /// that connection) reaches the client this late.
    AnswerLate(Duration),
    /// Postgres commits; the connection is cut before its answer reaches
    /// the client.
    AnswerLost,
    /// The connection is cut before the `COMMIT` reaches Postgres, which
    /// rolls the transaction back.
    NeverSent,
}

/// The faults the relay applies, shared by every connection.
struct Faults {
    at_commit: AtCommit,
    /// Once a commit is upset, every answer on every connection (open or
    /// new) is held back this long.
    stall: Duration,
    stalled_until: Option<Instant>,
}

impl Faults {
    /// Starts the stall, if one is set and it hasn't started.
    fn start_stall(&mut self) {
        if !self.stall.is_zero() && self.stalled_until.is_none() {
            self.stalled_until = Some(Instant::now() + self.stall);
        }
    }

    /// Whether to cut the connection instead of sending this client chunk.
    fn cut_before_sending(&mut self, chunk: &[u8]) -> bool {
        let cut = self.at_commit == AtCommit::NeverSent && contains(chunk, COMMIT);
        if cut {
            self.start_stall();
        }
        cut
    }

    /// What to do with this answer from Postgres: `None` to cut the
    /// connection, else the instant before which it may not be sent.
    fn answer(&mut self, chunk: &[u8]) -> Option<Instant> {
        let now = Instant::now();
        let mut not_before = now;
        if contains(chunk, COMMIT) {
            match self.at_commit {
                AtCommit::AnswerLate(by) => {
                    self.start_stall();
                    not_before = now + by;
                }
                AtCommit::AnswerLost => {
                    self.start_stall();
                    return None;
                }
                AtCommit::Pass | AtCommit::NeverSent => {}
            }
        }
        Some(
            self.stalled_until
                .map_or(not_before, |until| until.max(not_before)),
        )
    }
}

fn contains(chunk: &[u8], needle: &[u8]) -> bool {
    chunk.windows(needle.len()).any(|w| w == needle)
}

/// Forwards every connection on its own loopback port to `target`.
///
/// While unplugged it closes every open connection and refuses new ones (it
/// accepts and drops them, so the port stays its own).
pub struct Relay {
    addr: SocketAddr,
    plugged: Arc<AtomicBool>,
    faults: Arc<Mutex<Faults>>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: JoinHandle<()>,
}

impl Relay {
    pub async fn start(target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind relay");
        let addr = listener.local_addr().expect("relay address");
        let plugged = Arc::new(AtomicBool::new(true));
        let faults = Arc::new(Mutex::new(Faults {
            at_commit: AtCommit::Pass,
            stall: Duration::ZERO,
            stalled_until: None,
        }));
        let connections = Arc::new(Mutex::new(Vec::new()));
        let accept = tokio::spawn({
            let plugged = Arc::clone(&plugged);
            let faults = Arc::clone(&faults);
            let connections = Arc::clone(&connections);
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    if !plugged.load(Ordering::SeqCst) {
                        continue; // dropped: the client sees the connection close
                    }
                    let faults = Arc::clone(&faults);
                    let forward = tokio::spawn(async move {
                        if let Ok(server) = TcpStream::connect(target).await {
                            forward(client, server, faults).await;
                        }
                    });
                    connections.lock().unwrap().push(forward);
                }
            }
        });
        Self {
            addr,
            plugged,
            faults,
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

    /// From now on, what happens to every `COMMIT` and its answer.
    /// `AtCommit::Pass` stops it.
    #[allow(dead_code)] // not every test binary that shares the relay upsets commits
    pub fn at_commit(&self, fault: AtCommit) {
        self.faults.lock().unwrap().at_commit = fault;
    }

    /// From the next upset commit on, every answer on every connection,
    /// open or new, is held back `by`: the server looks stalled.
    #[allow(dead_code)] // not every test binary that shares the relay upsets commits
    pub fn then_stall(&self, by: Duration) {
        let mut faults = self.faults.lock().unwrap();
        faults.stall = by;
        faults.stalled_until = None;
    }
}

/// Why a direction stopped early: the relay cut the connection.
struct Cut;

/// Relays both ways until either side closes, or a fault cuts both.
/// Aborting the task drops both sockets.
async fn forward(client: TcpStream, server: TcpStream, faults: Arc<Mutex<Faults>>) {
    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = server.into_split();
    let to_server = async {
        let mut buf = vec![0; CHUNK_BYTES];
        while let Ok(n) = client_read.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            if faults.lock().unwrap().cut_before_sending(chunk) {
                return Err(Cut);
            }
            if server_write.write_all(chunk).await.is_err() {
                break;
            }
        }
        let _ = server_write.shutdown().await;
        Ok(())
    };
    let to_client = async {
        let mut buf = vec![0; CHUNK_BYTES];
        while let Ok(n) = server_read.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            let Some(not_before) = faults.lock().unwrap().answer(chunk) else {
                return Err(Cut);
            };
            tokio::time::sleep_until(not_before).await;
            if client_write.write_all(chunk).await.is_err() {
                break;
            }
        }
        let _ = client_write.shutdown().await;
        Ok(())
    };
    // A cut returns at once; dropping both halves of both sockets closes
    // them.
    let _ = tokio::try_join!(to_server, to_client);
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.unplug();
        self.accept.abort();
    }
}
