//! A room that stays up: full, with people coming and going, with a server
//! that restarts, with clients that die, and with clients that send rubbish.
//!
//! Connection counters are process-wide, so these tests take turns.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ryme_proto::{decode_voice, encode_voice, parse_invite, VoicePacket};
use ryme_server::{
    client_config, connect, connect_room, connect_tcp_invite, Event, LinkError, Live, Server,
    VoicePipe,
};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;

static TURN: Mutex<()> = Mutex::const_new(());
const FRAME: Duration = Duration::from_millis(20);

fn voice(seq: u32) -> Vec<u8> {
    encode_voice(&VoicePacket {
        speaker: 0,
        seq,
        timestamp: seq.wrapping_mul(960),
        flags: 0,
        payload: vec![seq as u8; 120],
    })
    .unwrap()
}

/// Talk for `frames` frames, starting at `first`.
fn talk(voice_to: VoicePipe, first: u32, frames: u32) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(FRAME);
        for seq in first..first + frames {
            tick.tick().await;
            voice_to.send(voice(seq));
        }
    })
}

/// How many packets of each speaker this client has heard, added to `heard`.
fn listen(live: &Live, heard: &mut HashMap<u32, u32>) {
    while let Some((_, packet)) = live.voice.try_recv() {
        if let Ok(packet) = decode_voice(&packet) {
            *heard.entry(packet.speaker).or_default() += 1;
        }
    }
}

async fn join(invite: &str, card: u64, tcp: bool) -> Live {
    let name = format!("p{card}");
    let joined = if tcp {
        connect_tcp_invite(invite, &name, card, [0; 32]).await
    } else {
        connect(invite, &name, card, [0; 32]).await
    };
    let live = joined.unwrap_or_else(|err| panic!("{name} did not join: {err:?}"));
    assert_eq!(live.tcp, tcp);
    live
}

/// In process, with the Lobby. The handle reads the number of people.
async fn serve() -> (
    String,
    ryme_server::HealthHandle,
    tokio::task::JoinHandle<()>,
) {
    let server = Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let invite = server.invite("127.0.0.1");
    let health = server.health_handle();
    let task = tokio::spawn(async move { server.serve().await });
    (invite, health, task)
}

async fn people(health: &ryme_server::HealthHandle, wanted: usize, within: Duration) {
    let start = Instant::now();
    while health.routes_stats().1 != wanted {
        assert!(
            start.elapsed() < within,
            "{} people after {within:?}, expected {wanted}",
            health.routes_stats().1
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn empty(health: &ryme_server::HealthHandle, room: Vec<Live>) {
    for live in &room {
        live.link.logout();
    }
    people(health, 0, Duration::from_secs(5)).await;
    drop(room);
    // The seats of this process are given back just after the people are.
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// 32 people, a quarter of them on TCP, and six of them talk at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_mixed_room_hears_every_talker() {
    let _turn = TURN.lock().await;
    let (invite, health, server) = serve().await;
    let mut room = Vec::new();
    for card in 1..=32u64 {
        room.push(join(&invite, card, card % 4 == 0).await);
    }
    people(&health, 32, Duration::from_secs(2)).await;

    const FRAMES: u32 = 100;
    // Places 3 and 7 are on TCP.
    let talkers = [0usize, 1, 2, 3, 7, 30];
    let talking: Vec<_> = talkers
        .iter()
        .map(|at| talk(room[*at].voice.clone(), 0, FRAMES))
        .collect();
    let mut heard = vec![HashMap::new(); room.len()];
    let until = Instant::now() + FRAME * FRAMES + Duration::from_millis(500);
    while Instant::now() < until {
        for (live, heard) in room.iter().zip(&mut heard) {
            listen(live, heard);
        }
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
    for task in talking {
        task.await.unwrap();
    }
    for (at, heard) in heard.iter().enumerate() {
        for talker in talkers {
            let want = if talker == at { 0 } else { FRAMES };
            let got = heard.get(&room[talker].me).copied().unwrap_or(0);
            assert_eq!(got, want, "place {at} heard {got} of place {talker}");
        }
    }
    empty(&health, room).await;
    server.abort();
}

/// Others arrive, talk, and go in every way there is. The people who stay must
/// not lose a packet over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn people_coming_and_going_cost_the_others_nothing() {
    let _turn = TURN.lock().await;
    let (invite, health, server) = serve().await;
    let stay = vec![
        join(&invite, 1, false).await,
        join(&invite, 2, false).await,
        join(&invite, 3, true).await,
    ];

    const FRAMES: u32 = 150;
    let talking = [
        talk(stay[0].voice.clone(), 0, FRAMES),
        talk(stay[2].voice.clone(), 0, FRAMES),
    ];
    let over = Arc::new(AtomicBool::new(false));
    let mut churn = Vec::new();
    for worker in 0..4u64 {
        let (invite, over) = (invite.clone(), Arc::clone(&over));
        churn.push(tokio::spawn(async move {
            let mut visits = 0u64;
            while !over.load(Ordering::Relaxed) {
                let card = 100 + worker * 1000 + visits;
                let live = join(&invite, card, worker == 3).await;
                talk(live.voice.clone(), 0, 3).await.unwrap();
                match visits % 3 {
                    0 => live.link.logout(),
                    1 => live.link.leave(),
                    // No goodbye at all.
                    _ => {}
                }
                drop(live);
                visits += 1;
            }
            visits
        }));
    }
    let mut heard = vec![HashMap::new(); stay.len()];
    let until = Instant::now() + FRAME * FRAMES + Duration::from_millis(500);
    while Instant::now() < until {
        for (live, heard) in stay.iter().zip(&mut heard) {
            listen(live, heard);
        }
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
    for task in talking {
        task.await.unwrap();
    }
    over.store(true, Ordering::Relaxed);
    let mut visits = 0;
    for worker in churn {
        visits += worker.await.unwrap();
    }
    assert!(visits >= 12, "only {visits} visits");
    for (at, talker) in [(0, 2), (1, 0), (1, 2), (2, 0)] {
        let got = heard[at].get(&stay[talker].me).copied().unwrap_or(0);
        assert_eq!(
            got, FRAMES,
            "{at} heard {got} of {talker} in {visits} visits"
        );
    }
    people(&health, 3, Duration::from_secs(5)).await;
    empty(&health, stay).await;
    server.abort();
}

/// Friends behind one tunnel or one router share an address. When it is full,
/// one of them still has to be able to come back while the old connection is
/// not closed yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn someone_in_a_full_room_behind_one_address_can_reconnect() {
    let _turn = TURN.lock().await;
    let (invite, health, server) = serve().await;
    let mut room = Vec::new();
    for card in 1..=32u64 {
        room.push(join(&invite, card, false).await);
    }
    let back = connect(&invite, "p5", 5, room[4].resume).await;
    let back = back.unwrap_or_else(|err| panic!("could not come back: {err:?}"));
    assert_eq!(back.members.len(), 32);
    people(&health, 32, Duration::from_secs(2)).await;
    room.push(back);
    empty(&health, room).await;
    server.abort();
}

/// A path that can be cut, as when a laptop lid closes. UDP takes `delay`
/// longer each way. TCP on the same port goes straight through.
async fn cable(server: SocketAddr, delay: Duration) -> (SocketAddr, Arc<AtomicBool>) {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = front.local_addr().unwrap();
    let cut = Arc::new(AtomicBool::new(false));
    let gone = Arc::clone(&cut);
    let tcp = tokio::net::TcpListener::bind(addr).await.unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = tcp.accept().await {
            let mut server = tokio::net::TcpStream::connect(server).await.unwrap();
            let _ = (client.set_nodelay(true), server.set_nodelay(true));
            tokio::spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    tokio::spawn(async move {
        let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        back.connect(server).await.unwrap();
        let mut client = None;
        let (mut up, mut down) = (vec![0u8; 2048], vec![0u8; 2048]);
        loop {
            tokio::select! {
                got = front.recv_from(&mut up) => {
                    let Ok((n, from)) = got else { continue };
                    client = Some(from);
                    if !gone.load(Ordering::Relaxed) {
                        let (back, packet) = (Arc::clone(&back), up[..n].to_vec());
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            let _ = back.send(&packet).await;
                        });
                    }
                }
                got = back.recv(&mut down) => {
                    let (Ok(n), Some(client)) = (got, client) else { continue };
                    if !gone.load(Ordering::Relaxed) {
                        let (front, packet) = (Arc::clone(&front), down[..n].to_vec());
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            let _ = front.send_to(&packet, client).await;
                        });
                    }
                }
            }
        }
    });
    (addr, cut)
}

fn through(invite: &str, port: u16) -> String {
    let parsed = parse_invite(invite).unwrap();
    ryme_proto::format_invite("127.0.0.1", port, &parsed.fingerprint, &parsed.pass)
}

/// A client whose network dies says nothing. It comes back on a new path and
/// takes its own seat, and the others do not notice more than that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_died_takes_its_own_seat_back() {
    let _turn = TURN.lock().await;
    let (invite, health, server) = serve().await;
    let port = parse_invite(&invite).unwrap().port;
    let (path, cut) = cable(SocketAddr::from(([127, 0, 0, 1], port)), Duration::ZERO).await;
    let mut ear = join(&invite, 1, false).await;
    let mouth = join(&invite, 2, false).await;
    let dead = join(&through(&invite, path.port()), 3, false).await;
    people(&health, 3, Duration::from_secs(2)).await;

    let talking = talk(mouth.voice.clone(), 0, 100);
    tokio::time::sleep(Duration::from_millis(200)).await;
    cut.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let back = connect(&invite, "p3", 3, dead.resume).await.expect("back");
    assert_eq!(back.members.len(), 3, "the dead one is still listed");
    talking.await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut heard = HashMap::new();
    listen(&ear, &mut heard);
    assert_eq!(heard.get(&mouth.me), Some(&100));
    let mut seen = Vec::new();
    while let Ok(event) = ear.events.try_recv() {
        match event {
            Event::PeerJoined { user_id, .. } => seen.push((true, user_id)),
            Event::PeerLeft { user_id } => seen.push((false, user_id)),
            _ => {}
        }
    }
    assert_eq!(
        seen,
        [
            (true, mouth.me),
            (true, dead.me),
            (false, dead.me),
            (true, back.me)
        ]
    );
    empty(&health, vec![ear, mouth, back]).await;
    server.abort();
}

/// Without a reconnect the seat is free once the idle time is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "waits for the 15 second idle timeout"]
async fn a_client_that_died_leaves_the_room() {
    let _turn = TURN.lock().await;
    let (invite, health, server) = serve().await;
    let port = parse_invite(&invite).unwrap().port;
    let (path, cut) = cable(SocketAddr::from(([127, 0, 0, 1], port)), Duration::ZERO).await;
    let _dead = join(&through(&invite, path.port()), 3, false).await;
    people(&health, 1, Duration::from_secs(2)).await;
    cut.store(true, Ordering::Relaxed);
    people(&health, 0, Duration::from_secs(17)).await;
    server.abort();
}

/// Raw bytes on every QUIC path: the stream, the datagrams, and the socket.
/// Two people talk to each other all the while.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rubbish_from_one_client_does_not_reach_the_others() {
    let _turn = TURN.lock().await;
    let (invite, health, server) = serve().await;
    let parsed = parse_invite(&invite).unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], parsed.port));
    let ear = join(&invite, 1, false).await;
    let mouth = join(&invite, 2, true).await;
    let talking = talk(mouth.voice.clone(), 0, 100);

    let mut dice = 0x9E37_79B9_7F4A_7C15u64;
    let mut roll = move || {
        dice ^= dice << 13;
        dice ^= dice >> 7;
        dice ^= dice << 17;
        dice
    };
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for round in 0..40u32 {
        let mut noise: Vec<u8> = (0..roll() % 900).map(|_| roll() as u8).collect();
        let _ = socket.send_to(&noise, addr).await;
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        endpoint.set_default_client_config(client_config(parsed.fingerprint).unwrap());
        let conn = endpoint.connect(addr, "ryme").unwrap().await.unwrap();
        let (mut send, _recv) = conn.open_bi().await.unwrap();
        // Half of them say hello first, so the noise arrives from a member.
        if round % 2 == 0 {
            for msg in [
                ryme_proto::ClientMsg::Hello {
                    name: "noise".into(),
                    card: 1000 + u64::from(round),
                    pass: parsed.pass,
                    resume: [0; 32],
                },
                ryme_proto::ClientMsg::Join {
                    channel: "Lobby".into(),
                },
            ] {
                let frame = ryme_proto::encode_client(&msg).unwrap();
                send.write_all(&frame).await.unwrap();
            }
        }
        for _ in 0..8 {
            let _ = conn.send_datagram(noise.clone().into());
            noise.rotate_left(1);
        }
        if let Some(len) = noise.first_chunk_mut::<4>() {
            // A length that is believable makes the server read the rest.
            *len = ((roll() % 600) as u32).to_le_bytes();
        }
        let _ = send.write_all(&noise).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        conn.close(0u32.into(), b"");
    }
    talking.await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut heard = HashMap::new();
    listen(&ear, &mut heard);
    assert_eq!(heard.get(&mouth.me), Some(&100), "{heard:?}");
    people(&health, 2, Duration::from_secs(3)).await;
    empty(&health, vec![ear, mouth]).await;
    server.abort();
}

/// The real program, so it can be killed.
#[cfg(unix)]
struct Process {
    child: std::process::Child,
    invite: String,
}

#[cfg(unix)]
impl Process {
    fn program() -> String {
        std::env::var("RYME_SERVER_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_ryme-server").into())
    }

    fn start(data: &std::path::Path, port: u16) -> Self {
        use std::io::BufRead;
        // Another release can be named, to see that the two still get along.
        let mut child = std::process::Command::new(Self::program())
            .env("RYME_DATA", data)
            .env("RYME_BIND", format!("127.0.0.1:{port}"))
            .env("RYME_PUBLIC", "")
            .env_remove("RYME_HEALTH_BIND")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        let invite = loop {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "the server stopped");
            if line.starts_with("https://ryme.chat/#") {
                break line.trim().to_string();
            }
        };
        // The log goes to the same pipe. Nobody reading it would stop the server.
        std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));
        Self { child, invite }
    }

    fn signal(&self, name: &str) {
        let sent = std::process::Command::new("kill")
            .args([name, &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    fn lock(data: &std::path::Path) {
        let out = std::process::Command::new(Self::program())
            .env("RYME_DATA", data)
            .arg("--lock")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "lock failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
fn free_port() -> u16 {
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    tcp.local_addr().unwrap().port()
}

#[cfg(unix)]
async fn disconnected(live: &mut Live, within: Duration) -> Duration {
    let start = Instant::now();
    let told = tokio::time::timeout(within, async {
        while !matches!(live.events.recv().await, Some(Event::Disconnected)) {}
    });
    assert!(
        told.await.is_ok(),
        "the client still waits after {within:?}"
    );
    start.elapsed()
}

/// Comes back the way the client does: the same ticket, again and again.
#[cfg(unix)]
async fn come_back(invite: &str, card: u64, ticket: [u8; 32]) -> Live {
    let start = Instant::now();
    loop {
        match connect_room(invite, "p", card, ticket, Some("Room 1")).await {
            Ok(live) => return live,
            Err(LinkError::Rejected(reason)) => panic!("{reason}"),
            Err(err) => assert!(start.elapsed() < Duration::from_secs(10), "{err:?}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The power goes and comes back. The server knows nothing of the old calls,
/// and has to say so, or everyone sits in a dead call until it times out.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_was_killed_gets_its_people_back() {
    let _turn = TURN.lock().await;
    let data = std::env::temp_dir().join(format!("ryme-killed-{}", std::process::id()));
    let port = free_port();
    let first = Process::start(&data, port);
    let mut room = Vec::new();
    for card in 1..=3u64 {
        let live = connect_room(&first.invite, "p", card, [0; 32], Some("Room 1")).await;
        room.push(live.unwrap());
    }
    first.signal("-KILL");
    drop(first);
    let second = Process::start(&data, port);

    let mut back = Vec::new();
    for (live, card) in room.iter_mut().zip(1u64..) {
        // Somebody who talks or is pinged sends a packet within four seconds.
        live.voice.send(voice(1));
        let took = disconnected(live, Duration::from_secs(5)).await;
        eprintln!("client {card} noticed the restart after {took:?}");
        back.push(come_back(&second.invite, card, live.resume).await);
    }
    talk(back[0].voice.clone(), 0, 10).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut heard = HashMap::new();
    listen(&back[2], &mut heard);
    assert_eq!(heard.get(&back[0].me), Some(&10));
    drop(second);
    let _ = std::fs::remove_dir_all(&data);
}

/// A lock keeps strangers out. People who were already in, and people whose
/// welcome never arrived, still have to get back after the server restarts.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_locked_server_lets_its_people_back_after_a_restart() {
    let _turn = TURN.lock().await;
    let data = std::env::temp_dir().join(format!("ryme-locked-{}", std::process::id()));
    let port = free_port();
    let first = Process::start(&data, port);
    let mara = connect_room(&first.invite, "p", 1, [0; 32], Some("Room 1"))
        .await
        .unwrap();
    let jonas = connect_room(&first.invite, "p", 2, [0; 32], Some("Room 1"))
        .await
        .unwrap();
    Process::lock(&data);
    match connect_room(&first.invite, "ned", 3, [0; 32], Some("Room 1")).await {
        Err(LinkError::Rejected(reason)) => assert!(reason.contains("locked"), "{reason}"),
        Err(other) => panic!("expected locked, got {other:?}"),
        Ok(_) => panic!("a stranger entered a locked server"),
    }
    first.signal("-KILL");
    drop(first);
    let second = Process::start(&data, port);
    let mara_back = come_back(&second.invite, 1, mara.resume).await;
    let jonas_back = come_back(&second.invite, 2, jonas.resume).await;
    assert_eq!(jonas_back.members.len(), 2);
    match connect_room(&second.invite, "ned", 3, [0; 32], Some("Room 1")).await {
        Err(LinkError::Rejected(reason)) => assert!(reason.contains("locked"), "{reason}"),
        Err(other) => panic!("expected locked after restart, got {other:?}"),
        Ok(_) => panic!("a stranger entered a locked server after restart"),
    }
    drop((mara, jonas, mara_back, jonas_back, second));
    let _ = std::fs::remove_dir_all(&data);
}

/// An update stops the server with SIGTERM. It hangs up properly and is gone
/// quickly, so the restart is short and the clients start to call at once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_is_stopped_hangs_up_first() {
    let _turn = TURN.lock().await;
    let data = std::env::temp_dir().join(format!("ryme-stopped-{}", std::process::id()));
    let mut server = Process::start(&data, free_port());
    let mut live = connect_room(&server.invite, "p", 1, [0; 32], Some("Room 1"))
        .await
        .unwrap();
    assert!(!live.tcp);
    server.signal("-TERM");
    let took = disconnected(&mut live, Duration::from_secs(2)).await;
    eprintln!("told after {took:?}");
    let start = Instant::now();
    while server.child.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(2), "still running");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&data);
}

/// UDP is slow to answer, so the call starts on TCP and moves to QUIC later.
/// Speech and chat have to work in both directions afterwards.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_that_starts_on_tcp_moves_to_quic() {
    let _turn = TURN.lock().await;
    let data = std::env::temp_dir().join(format!("ryme-moves-{}", std::process::id()));
    let server = Process::start(&data, free_port());
    let port = parse_invite(&server.invite).unwrap().port;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let (path, _cut) = cable(addr, Duration::from_millis(120)).await;
    let mut friend = connect_room(&server.invite, "friend", 1, [0; 32], Some("Room 1"))
        .await
        .unwrap();
    let slow = through(&server.invite, path.port());
    let mut live = connect_room(&slow, "slow", 2, [0; 32], Some("Room 1"))
        .await
        .unwrap();
    assert!(live.tcp);
    let moved = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            match live.events.recv().await.expect("events") {
                Event::Moved { user_id, .. } => break user_id,
                Event::Disconnected => panic!("the call dropped"),
                _ => {}
            }
        }
    });
    let me = moved.await.expect("the call did not move");
    talk(live.voice.clone(), 0, 20).await.unwrap();
    talk(friend.voice.clone(), 0, 20).await.unwrap();
    live.link.chat("moved");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (mut here, mut there) = (HashMap::new(), HashMap::new());
    listen(&live, &mut here);
    listen(&friend, &mut there);
    assert_eq!(here.get(&friend.me), Some(&20));
    assert_eq!(there.get(&me), Some(&20));
    let mut said = Vec::new();
    while let Ok(event) = friend.events.try_recv() {
        if let Event::Chat { user_id, text } = event {
            said.push((user_id, text));
        }
    }
    assert_eq!(said, [(me, "moved".to_string())]);
    drop(server);
    let _ = std::fs::remove_dir_all(&data);
}

/// Minutes of calls with people coming and going, against the real program.
/// `RYME_SOAK` is the number of seconds, 180 when it is not set.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "takes minutes"]
async fn a_long_evening_does_not_grow_the_server() {
    let _turn = TURN.lock().await;
    let seconds = std::env::var("RYME_SOAK")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(180u64);
    let data = std::env::temp_dir().join(format!("ryme-soak-{}", std::process::id()));
    let server = Process::start(&data, free_port());
    let pid = server.child.id();
    let rss = || {
        let text = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let line = text.lines().find(|line| line.starts_with("VmRSS:"));
        line.and_then(|line| line.split_whitespace().nth(1)?.parse::<u64>().ok())
            .unwrap()
    };
    let files = || {
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .count()
    };
    let idle = (rss(), files());

    let over = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for worker in 0..12u64 {
        let (invite, over) = (server.invite.clone(), Arc::clone(&over));
        workers.push(tokio::spawn(async move {
            let (mut visits, mut ticket) = (0u64, [0u8; 32]);
            while !over.load(Ordering::Relaxed) {
                let live = if worker % 4 == 3 {
                    connect_tcp_invite(&invite, "p", worker + 1, ticket).await
                } else {
                    connect_room(&invite, "p", worker + 1, ticket, Some("Room 1")).await
                };
                let live = live.unwrap_or_else(|err| panic!("visit {visits}: {err:?}"));
                live.link.chat("x".repeat(300));
                talk(live.voice.clone(), 0, 50).await.unwrap();
                while live.voice.try_recv().is_some() {}
                visits += 1;
                // A goodbye ends the ticket. Just going away keeps it.
                if visits % 2 == 0 {
                    ticket = [0; 32];
                    live.link.logout();
                    drop(live);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                } else {
                    ticket = live.resume;
                }
            }
            visits
        }));
    }
    let start = Instant::now();
    let mut samples = Vec::new();
    while start.elapsed() < Duration::from_secs(seconds) {
        tokio::time::sleep(Duration::from_secs((seconds / 12).max(1))).await;
        samples.push(rss());
        eprintln!(
            "{:>4} s rss {} kB files {}",
            start.elapsed().as_secs(),
            rss(),
            files()
        );
    }
    over.store(true, Ordering::Relaxed);
    let mut visits = 0;
    for worker in workers {
        visits += worker.await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(17)).await;
    eprintln!(
        "{visits} visits, idle {idle:?}, after {:?}",
        (rss(), files())
    );
    assert_eq!(files(), idle.1, "sockets were left open");
    let (early, late) = (samples[samples.len() / 3], *samples.last().unwrap());
    assert!(late < early + 1024, "rss grew from {early} to {late} kB");
    drop(server);
    let _ = std::fs::remove_dir_all(&data);
}
