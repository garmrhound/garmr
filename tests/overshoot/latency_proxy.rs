//! A TCP proxy in front of Postgres that delays every chunk by a fixed time
//! in each direction, to measure the gateway as if Postgres were across a
//! network. Delay, not bandwidth: chunks queue with their due time, so
//! throughput is unchanged.
//!
//! OS threads with blocking I/O, not tokio: tokio's timer rounds every sleep
//! up to a whole millisecond, which would add more delay than it simulates.
//!
//! Set `GARMR_TEST_PG_DELAY_US=<to Postgres>,<to the gateway>` in
//! microseconds; unset means no proxy.

use std::{
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use sqlx::{PgPool, postgres::PgConnectOptions};

const DELAY_ENV: &str = "GARMR_TEST_PG_DELAY_US";
const CHUNK_BYTES: usize = 64 * 1024;
/// Round trips timed to report the effective delay.
const PROBES: usize = 200;

/// One-way delays, from [`DELAY_ENV`].
#[derive(Debug, Clone, Copy)]
pub struct Delay {
    pub to_server: Duration,
    pub to_client: Duration,
}

impl Delay {
    pub fn from_env() -> Option<Self> {
        let text = std::env::var(DELAY_ENV).ok()?;
        let (up, down) = text
            .split_once(',')
            .expect("GARMR_TEST_PG_DELAY_US=<up>,<down>");
        let us = |v: &str| Duration::from_micros(v.trim().parse().expect("microseconds"));
        Some(Self {
            to_server: us(up),
            to_client: us(down),
        })
    }
}

/// `connect`, redirected through a proxy adding `delay`, if one is set.
pub fn through_proxy(connect: PgConnectOptions, delay: Option<Delay>) -> PgConnectOptions {
    let Some(delay) = delay else {
        return connect;
    };
    let target = format!("{}:{}", connect.get_host(), connect.get_port());
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let port = listener.local_addr().expect("proxy address").port();
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            if let Ok(server) = TcpStream::connect(&target) {
                relay(client, server, delay);
            }
        }
    });
    connect.host("127.0.0.1").port(port)
}

fn relay(client: TcpStream, server: TcpStream, delay: Delay) {
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);
    let (client_out, server_out) = (
        client.try_clone().expect("clone"),
        server.try_clone().expect("clone"),
    );
    pipe(client, server_out, delay.to_server);
    pipe(server, client_out, delay.to_client);
}

/// Copies `from` to `to` on two threads, each chunk written `delay` after
/// it was read.
fn pipe(mut from: TcpStream, mut to: TcpStream, delay: Duration) {
    let (queue, due) = mpsc::channel::<(Instant, Vec<u8>)>();
    thread::spawn(move || {
        let mut buf = vec![0; CHUNK_BYTES];
        while let Ok(n) = from.read(&mut buf) {
            if n == 0
                || queue
                    .send((Instant::now() + delay, buf[..n].to_vec()))
                    .is_err()
            {
                break;
            }
        }
    });
    thread::spawn(move || {
        for (at, chunk) in due {
            let now = Instant::now();
            if at > now {
                thread::sleep(at - now);
            }
            if to.write_all(&chunk).is_err() {
                break;
            }
        }
        let _ = to.shutdown(Shutdown::Write);
    });
}

/// The median round trip of `SELECT 1` on `pool`.
pub async fn measured_round_trip(pool: &PgPool) -> Duration {
    let mut conn = pool.acquire().await.expect("connection");
    let mut samples = Vec::with_capacity(PROBES);
    for _ in 0..PROBES {
        let started = Instant::now();
        sqlx::query("SELECT 1")
            .execute(&mut *conn)
            .await
            .expect("probe");
        samples.push(started.elapsed());
    }
    samples.sort_unstable();
    samples[PROBES / 2]
}
