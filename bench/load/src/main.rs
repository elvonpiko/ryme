//! Speakers for the Pi measurement. 120 payload bytes, one packet every 20 ms,
//! which is what the client sends while somebody talks. A card is required by
//! the current hello; it is not sent anywhere except this process.
//!
//!   ryme-load INVITE PEOPLE SECONDS [TALKERS] [TCP]
//!
//! TALKERS of the PEOPLE talk and everyone listens. It is all of them when it
//! is left out. The last TCP people use TLS on TCP. `RYME_PID` names the
//! server process: its CPU and memory are then read from /proc for exactly the
//! time people talk, so joining is not counted.
use std::time::{Duration, Instant};

use ryme_proto::{decode_voice, encode_voice, VoicePacket};
use ryme_server::{connect, connect_tcp_invite, Event, Live};

const PAYLOAD: usize = 120;
const FRAME: Duration = Duration::from_millis(20);

#[tokio::main]
async fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if let Ok(invite) = std::env::var("RYME_INVITE") {
        args.insert(0, invite);
    }
    let number = |at: usize| {
        args.get(at)
            .map(|text| text.parse::<usize>().expect("number"))
    };
    let invite = args.first().expect("invite").clone();
    let people = number(1).expect("people");
    let seconds = number(2).unwrap_or(12) as u64;
    let talkers = number(3).unwrap_or(people).min(people);
    let tcp = number(4).unwrap_or(0).min(people);
    let pid = std::env::var("RYME_PID").ok();

    let started = Instant::now();
    let mut room: Vec<Live> = Vec::with_capacity(people);
    // Eight at a time. One address may only have so many open handshakes.
    while room.len() < people {
        let mut pending = Vec::new();
        for index in room.len()..people.min(room.len() + 8) {
            let invite = invite.clone();
            pending.push(tokio::spawn(async move {
                let (name, card) = (format!("p{index}"), index as u64 + 1);
                let live = if index >= people - tcp {
                    connect_tcp_invite(&invite, &name, card, [0; 32]).await
                } else {
                    connect(&invite, &name, card, [0; 32]).await
                };
                enter(live.expect("join")).await
            }));
        }
        for joined in pending {
            room.push(joined.await.expect("task"));
        }
    }
    eprintln!("joined {people} in {} ms", started.elapsed().as_millis());
    tokio::time::sleep(Duration::from_millis(500)).await;

    let clock = Instant::now();
    let before = pid.as_deref().map(ticks);
    let mut senders = Vec::new();
    for (index, live) in room.iter().take(talkers).enumerate() {
        let voice = live.voice.clone();
        // People do not talk in step.
        let phase = FRAME.mul_f64(index as f64 / talkers.max(1) as f64);
        senders.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + phase, FRAME);
            let mut seq = 0u32;
            while clock.elapsed() < Duration::from_secs(seconds) {
                tick.tick().await;
                let mut payload = vec![0; PAYLOAD];
                payload[..8].copy_from_slice(&(clock.elapsed().as_micros() as u64).to_le_bytes());
                let packet = VoicePacket {
                    speaker: 0,
                    seq,
                    timestamp: seq.wrapping_mul(960),
                    flags: 0,
                    payload,
                };
                voice.send(encode_voice(&packet).expect("voice"));
                seq = seq.wrapping_add(1);
            }
            seq as u64
        }));
    }

    let mut late: Vec<u64> = Vec::new();
    let mut used = None;
    let stop = Duration::from_secs(seconds);
    while clock.elapsed() < stop + Duration::from_millis(500) {
        if used.is_none() && clock.elapsed() >= stop {
            used = Some((pid.as_deref().map(ticks), clock.elapsed()));
        }
        for live in &room {
            while let Some((at, packet)) = live.voice.try_recv() {
                let heard = decode_voice(&packet).expect("voice");
                let sent = u64::from_le_bytes(heard.payload[..8].try_into().unwrap());
                let at = at.saturating_duration_since(clock).as_micros() as u64;
                late.push(at.saturating_sub(sent));
            }
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let mut sent = 0;
    for sender in senders {
        sent += sender.await.expect("sender");
    }
    let expected = sent * (people as u64 - 1);
    late.sort_unstable();
    let ms = |part: f64| {
        let at = (late.len() as f64 * part) as usize;
        late.get(at.min(late.len().saturating_sub(1)))
            .map_or(0.0, |us| *us as f64 / 1000.0)
    };
    println!(
        "people={people} talkers={talkers} tcp={tcp} seconds={seconds} expected={expected} arrived={} lost={:.3}%",
        late.len(),
        100.0 * (1.0 - late.len() as f64 / expected.max(1) as f64)
    );
    println!(
        "delay_ms p50={:.2} p95={:.2} p99={:.2} p99.9={:.2} max={:.2}",
        ms(0.5),
        ms(0.95),
        ms(0.99),
        ms(0.999),
        ms(1.0)
    );
    if let (Some(before), Some((Some(after), wall)), Some(pid)) = (before, used, pid) {
        // USER_HZ is 100 on every Linux this runs on.
        let cpu = (after - before) as f64 / 100.0 / wall.as_secs_f64() * 100.0;
        println!("server cpu={cpu:.1}% of one core rss_kb={}", rss_kb(&pid));
    }
    for person in &room {
        person.link.logout();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// A server names its own rooms. Only one called Lobby is entered by `connect`,
/// and without a room nobody hears anything.
async fn enter(mut live: Live) -> Live {
    if live.channel.is_empty() {
        live.link.join(live.rooms.first().expect("a room").clone());
        loop {
            match live.events.recv().await.expect("still connected") {
                Event::Joined { channel, .. } => {
                    live.channel = channel;
                    break;
                }
                Event::Rejected { reason } => panic!("{reason}"),
                _ => {}
            }
        }
        live.link.release_voice();
    }
    live
}

/// User and system time of a process, in clock ticks.
fn ticks(pid: &str) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("server process");
    // The name is in parentheses and may hold spaces.
    let rest = stat.rsplit_once(')').expect("stat").1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
}

fn rss_kb(pid: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|text| {
            let line = text.lines().find(|line| line.starts_with("VmRSS:"))?;
            line.split_whitespace().nth(1)?.parse().ok()
        })
        .unwrap_or(0)
}
