//! A bad network between a client and the server, for tests.
//!
//! Provides repeatable in-process UDP and TCP relays supporting one-way delay,
//! jitter, packet loss, reordering, and burst stalls without needing root or
//! `tc qdisc netem`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

#[derive(Clone, Copy)]
pub struct Path {
    /// One way.
    pub delay: Duration,
    pub jitter: Duration,
    /// 0.0 to 1.0, each way.
    pub loss: f64,
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
pub struct UdpChaosPath {
    /// One way base delay.
    pub delay: Duration,
    /// Maximum random extra delay per packet.
    pub jitter: Duration,
    /// Independent drop probability per packet, each way.
    pub loss: f64,
    /// Probability a packet gets held briefly so the next packet overtakes it.
    pub reorder: f64,
    /// Optional periodic burst stall period and duration.
    pub stall_every: Option<Duration>,
    pub stall_len: Duration,
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
pub struct TcpChaosPath {
    /// One way base delay.
    pub delay: Duration,
    /// Maximum random extra delay per chunk.
    pub jitter: Duration,
    /// Probability a chunk triggers a head-of-line TCP retransmit wait.
    pub loss: f64,
    /// Optional periodic burst stall period and duration (models ISP freeze).
    pub stall_every: Option<Duration>,
    pub stall_len: Duration,
}

/// Small and repeatable. A test that fails should fail the same way twice.
struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Start the UDP relay and return the address a client should dial.
pub async fn relay(server: SocketAddr, path: Path) -> SocketAddr {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = front.local_addr().unwrap();
    let dice = Arc::new(Mutex::new(Dice(0x9E37_79B9_7F4A_7C15)));
    tokio::spawn(async move {
        let mut lanes: HashMap<SocketAddr, UnboundedSender<(Instant, Vec<u8>)>> = HashMap::new();
        let mut buf = vec![0u8; 65_536];
        loop {
            let Ok((n, from)) = front.recv_from(&mut buf).await else {
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = lanes.entry(from) {
                let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                back.connect(server).await.unwrap();
                slot.insert(lane(Arc::clone(&back), None));
                let down = lane(Arc::clone(&front), Some(from));
                let dice = Arc::clone(&dice);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65_536];
                    loop {
                        let Ok(n) = back.recv(&mut buf).await else {
                            continue;
                        };
                        pass(&down, &buf[..n], path, &dice);
                    }
                });
            }
            pass(&lanes[&from], &buf[..n], path, &dice);
        }
    });
    addr
}

/// Start a UDP relay with optional packet reordering and periodic burst stalls.
#[allow(dead_code)]
pub async fn udp_chaos_relay(server: SocketAddr, path: UdpChaosPath) -> SocketAddr {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = front.local_addr().unwrap();
    let dice = Arc::new(Mutex::new(Dice(0xD1B5_4A32_D192_ED03)));
    let started = Instant::now();
    tokio::spawn(async move {
        let mut lanes: HashMap<SocketAddr, UnboundedSender<(Instant, Vec<u8>)>> = HashMap::new();
        let mut buf = vec![0u8; 65_536];
        loop {
            let Ok((n, from)) = front.recv_from(&mut buf).await else {
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = lanes.entry(from) {
                let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                back.connect(server).await.unwrap();
                slot.insert(udp_chaos_lane(Arc::clone(&back), None));
                let down = udp_chaos_lane(Arc::clone(&front), Some(from));
                let dice = Arc::clone(&dice);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65_536];
                    loop {
                        let Ok(n) = back.recv(&mut buf).await else {
                            continue;
                        };
                        pass_chaos(&down, &buf[..n], path, &dice, started);
                    }
                });
            }
            pass_chaos(&lanes[&from], &buf[..n], path, &dice, started);
        }
    });
    addr
}

/// Start an in-process bidirectional TCP relay that preserves stream ordering
/// while modeling propagation delay, jitter, loss-induced retransmit waits, and
/// periodic ISP burst stalls.
#[allow(dead_code)]
pub async fn tcp_relay(server: SocketAddr, path: TcpChaosPath) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let started = Instant::now();
    let seed = Arc::new(std::sync::atomic::AtomicU64::new(0x517C_C1B7_2722_0A95));
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                continue;
            };
            let _ = client.set_nodelay(true);
            let Ok(upstream) = TcpStream::connect(server).await else {
                continue;
            };
            let _ = upstream.set_nodelay(true);
            let (c_read, c_write) = client.into_split();
            let (u_read, u_write) = upstream.into_split();
            let s1 = seed.fetch_add(0x9E37_79B9, std::sync::atomic::Ordering::Relaxed);
            let s2 = seed.fetch_add(0x9E37_79B9, std::sync::atomic::Ordering::Relaxed);
            tokio::spawn(pipe_tcp(c_read, u_write, path, s1, started));
            tokio::spawn(pipe_tcp(u_read, c_write, path, s2, started));
        }
    });
    addr
}

fn stall_wait(now: Instant, started: Instant, every: Option<Duration>, len: Duration) -> Duration {
    let Some(every) = every else {
        return Duration::ZERO;
    };
    if every.is_zero() || len.is_zero() || len >= every {
        return Duration::ZERO;
    }
    let elapsed = now.saturating_duration_since(started);
    // Skip the first period so TLS/QUIC handshakes complete before chaos begins.
    if elapsed < every {
        return Duration::ZERO;
    }
    let phase_ns = elapsed.as_nanos() % every.as_nanos();
    let len_ns = len.as_nanos();
    if phase_ns < len_ns {
        Duration::from_nanos((len_ns - phase_ns) as u64)
    } else {
        Duration::ZERO
    }
}

async fn pipe_tcp(
    mut read: tokio::net::tcp::OwnedReadHalf,
    mut write: tokio::net::tcp::OwnedWriteHalf,
    path: TcpChaosPath,
    seed: u64,
    started: Instant,
) {
    let (tx, mut rx) = unbounded_channel::<(Instant, Vec<u8>)>();
    tokio::spawn(async move {
        while let Some((due, chunk)) = rx.recv().await {
            tokio::time::sleep_until(due.into()).await;
            if write.write_all(&chunk).await.is_err() {
                break;
            }
            let _ = write.flush().await;
        }
    });

    let mut dice = Dice(seed.max(1));
    let mut last_due = Instant::now();
    let mut buf = vec![0u8; 4096];
    // Hold off impairments briefly so TLS handshake completes cleanly.
    let warmup = Duration::from_millis(250);
    while let Ok(n) = read.read(&mut buf).await {
        if n == 0 {
            break;
        }
        let now = Instant::now();
        let active = now.saturating_duration_since(started) >= warmup;
        let due = if active {
            let jitter = path.jitter.mul_f64(dice.roll());
            let rtx = if path.loss > 0.0 && dice.roll() < path.loss {
                path.delay.saturating_mul(2).max(Duration::from_millis(80))
            } else {
                Duration::ZERO
            };
            let stall = stall_wait(now, started, path.stall_every, path.stall_len);
            // TCP is strictly ordered: any delayed segment holds back later bytes.
            (now + path.delay + jitter + rtx + stall).max(last_due)
        } else {
            now.max(last_due)
        };
        last_due = due;
        if tx.send((due, buf[..n].to_vec())).is_err() {
            break;
        }
    }
}

fn pass(lane: &UnboundedSender<(Instant, Vec<u8>)>, packet: &[u8], path: Path, dice: &Mutex<Dice>) {
    let (drop, extra) = {
        let mut dice = dice.lock().unwrap();
        (dice.roll() < path.loss, path.jitter.mul_f64(dice.roll()))
    };
    if !drop {
        let _ = lane.send((Instant::now() + path.delay + extra, packet.to_vec()));
    }
}

fn pass_chaos(
    lane: &UnboundedSender<(Instant, Vec<u8>)>,
    packet: &[u8],
    path: UdpChaosPath,
    dice: &Mutex<Dice>,
    started: Instant,
) {
    let now = Instant::now();
    // Skip impairments during initial handshake window.
    if now.saturating_duration_since(started) < Duration::from_millis(250) {
        let _ = lane.send((
            now + path.delay.min(Duration::from_millis(20)),
            packet.to_vec(),
        ));
        return;
    }
    let (drop, extra, reorder_extra) = {
        let mut dice = dice.lock().unwrap();
        let drop = dice.roll() < path.loss;
        let extra = path.jitter.mul_f64(dice.roll());
        let reorder_extra = if dice.roll() < path.reorder {
            Duration::from_millis(25 + (dice.roll() * 35.0) as u64)
        } else {
            Duration::ZERO
        };
        (drop, extra, reorder_extra)
    };
    if !drop {
        let stall = stall_wait(now, started, path.stall_every, path.stall_len);
        let _ = lane.send((
            now + path.delay + extra + reorder_extra + stall,
            packet.to_vec(),
        ));
    }
}

fn lane(socket: Arc<UdpSocket>, to: Option<SocketAddr>) -> UnboundedSender<(Instant, Vec<u8>)> {
    let (tx, mut rx) = unbounded_channel::<(Instant, Vec<u8>)>();
    tokio::spawn(async move {
        while let Some((due, packet)) = rx.recv().await {
            tokio::time::sleep_until(due.into()).await;
            let _ = match to {
                Some(to) => socket.send_to(&packet, to).await,
                None => socket.send(&packet).await,
            };
        }
    });
    tx
}

/// UDP chaos lane that delivers packets by scheduled arrival time rather than
/// FIFO queue order so packet reordering actually takes effect on the wire.
fn udp_chaos_lane(
    socket: Arc<UdpSocket>,
    to: Option<SocketAddr>,
) -> UnboundedSender<(Instant, Vec<u8>)> {
    let (tx, mut rx) = unbounded_channel::<(Instant, Vec<u8>)>();
    tokio::spawn(async move {
        let mut pending: Vec<(Instant, Vec<u8>)> = Vec::new();
        loop {
            let next_due = pending.iter().map(|(due, _)| *due).min();
            tokio::select! {
                item = rx.recv() => {
                    match item {
                        Some(pair) => pending.push(pair),
                        None => break,
                    }
                }
                _ = async {
                    if let Some(due) = next_due {
                        tokio::time::sleep_until(due.into()).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
            let now = Instant::now();
            let mut i = 0;
            while i < pending.len() {
                if pending[i].0 <= now {
                    let (_, packet) = pending.swap_remove(i);
                    let _ = match to {
                        Some(to) => socket.send_to(&packet, to).await,
                        None => socket.send(&packet).await,
                    };
                } else {
                    i += 1;
                }
            }
        }
    });
    tx
}
