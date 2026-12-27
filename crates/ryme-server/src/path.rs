//! A bad network between a client and the server, for tests.
//!
//! It is a UDP relay on this machine. Every packet waits `delay`, plus a random
//! wait up to `jitter`, and some are dropped. Packets keep their order, which is
//! what a single queue on a home router does.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

#[derive(Clone, Copy)]
pub struct Path {
    /// One way.
    pub delay: Duration,
    pub jitter: Duration,
    /// 0.0 to 1.0, each way.
    pub loss: f64,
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

/// Start the relay and return the address a client should dial.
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

fn pass(lane: &UnboundedSender<(Instant, Vec<u8>)>, packet: &[u8], path: Path, dice: &Mutex<Dice>) {
    let (drop, extra) = {
        let mut dice = dice.lock().unwrap();
        (dice.roll() < path.loss, path.jitter.mul_f64(dice.roll()))
    };
    if !drop {
        let _ = lane.send((Instant::now() + path.delay + extra, packet.to_vec()));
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
