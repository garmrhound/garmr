//! A TCP relay that can be unplugged, to make a server look down, or upset
//! a transaction's `COMMIT` (its answer late or lost, or the `COMMIT`
//! itself late or never delivered), to make a commit's outcome unknown to
//! the client, or silence the connections already open (a network path
//! that died with no reset) while new ones still pass.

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
    /// The `COMMIT` (and everything after it on that connection) reaches
    /// Postgres this late.
    SentLate(Duration),
    /// The `COMMIT`, and everything after it from the client, is dropped;
    /// the connection to Postgres closes when the client's does, so
    /// Postgres rolls the transaction back then.
    Swallowed,
    /// As `Swallowed`, but the connection to Postgres stays open after the
    /// client's closes: Postgres sees a session idle in its transaction,
    /// holding its locks, until it ends the session itself.
    BlackHoled,
}

/// What to do with a chunk from the client.
enum Sending {
    /// Forward it, not before this instant.
    At(Instant),
    /// Cut the connection.
    Cut,
    /// Drop it and everything after it; when the client closes, close the
    /// connection to Postgres too, or (`keep_open`) never.
    Swallow { keep_open: bool },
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

    /// What to do with this chunk from the client.
    fn sending(&mut self, chunk: &[u8]) -> Sending {
        let now = Instant::now();
        if !contains(chunk, COMMIT) {
            return Sending::At(now);
        }
        let sending = match self.at_commit {
            AtCommit::Pass | AtCommit::AnswerLate(_) | AtCommit::AnswerLost => {
                return Sending::At(now);
            }
            AtCommit::NeverSent => Sending::Cut,
            AtCommit::SentLate(by) => Sending::At(now + by),
            AtCommit::Swallowed => Sending::Swallow { keep_open: false },
            AtCommit::BlackHoled => Sending::Swallow { keep_open: true },
        };
        self.start_stall();
        sending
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
                AtCommit::Pass
                | AtCommit::NeverSent
                | AtCommit::SentLate(_)
                | AtCommit::Swallowed
                | AtCommit::BlackHoled => {}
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
    /// One flag per connection: once set, it forwards nothing more either
    /// way and never closes.
    silenced: Arc<Mutex<Vec<Arc<AtomicBool>>>>,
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
        let silenced = Arc::new(Mutex::new(Vec::new()));
        let accept = tokio::spawn({
            let plugged = Arc::clone(&plugged);
            let faults = Arc::clone(&faults);
            let connections = Arc::clone(&connections);
            let silenced = Arc::clone(&silenced);
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    if !plugged.load(Ordering::SeqCst) {
                        continue; // dropped: the client sees the connection close
                    }
                    let faults = Arc::clone(&faults);
                    let silent = Arc::new(AtomicBool::new(false));
                    silenced.lock().unwrap().push(Arc::clone(&silent));
                    let forward = tokio::spawn(async move {
                        if let Ok(server) = TcpStream::connect(target).await {
                            forward(client, server, faults, silent).await;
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
            silenced,
            accept,
        }
    }

    /// Every connection open now forwards nothing more, either way, and
    /// stays open: to the client its server went silent, with no reset, as
    /// when a NAT or load balancer drops the path. New connections pass.
    pub fn silence_open(&self) {
        for silent in self.silenced.lock().unwrap().drain(..) {
            silent.store(true, Ordering::SeqCst);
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
    pub fn at_commit(&self, fault: AtCommit) {
        self.faults.lock().unwrap().at_commit = fault;
    }

    /// From the next upset commit on, every answer on every connection,
    /// open or new, is held back `by`: the server looks stalled.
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
/// Once `silent` is set, whatever arrives either way is dropped and both
/// sockets are kept open for good.
async fn forward(
    client: TcpStream,
    server: TcpStream,
    faults: Arc<Mutex<Faults>>,
    silent: Arc<AtomicBool>,
) {
    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = server.into_split();
    let to_server = async {
        let mut buf = vec![0; CHUNK_BYTES];
        // Set once a `COMMIT` is swallowed: whether to keep the connection
        // to Postgres open after the client's closes.
        let mut swallowing = None;
        while let Ok(n) = client_read.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if swallowing.is_some() {
                continue;
            }
            if silent.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            let chunk = &buf[..n];
            let sending = faults.lock().unwrap().sending(chunk);
            match sending {
                Sending::At(not_before) => tokio::time::sleep_until(not_before).await,
                Sending::Cut => return Err(Cut),
                Sending::Swallow { keep_open } => {
                    swallowing = Some(keep_open);
                    continue;
                }
            }
            if server_write.write_all(chunk).await.is_err() {
                break;
            }
        }
        if swallowing == Some(true) {
            // Postgres never hears that the client went.
            std::future::pending::<()>().await;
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
            if silent.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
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
