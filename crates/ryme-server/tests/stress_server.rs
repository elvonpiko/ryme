//! Server stress, concurrency, isolation, fallback, and DoS integration tests.
//!
//! `ryme-server` tracks process-wide connection/handshake counters (64 global,
//! 48 per-IP connections, 16 per-IP handshakes). All tests share `TEST_LOCK`
//! so parallel test threads inside this binary never starve one another on
//! loopback `127.0.0.1`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ryme_proto::{decode_server_frame, decode_voice, encode_voice, ServerMsg, VoicePacket};
use ryme_server::{
    admin_addr, client_config, connect, connect_room, connect_tcp_invite, Door, Event, Identity,
    LinkError, Live, Server,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, Semaphore};

static TEST_LOCK: Mutex<()> = Mutex::const_new(());
static NONCE: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NONCE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ryme-stress-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn spawn_server_with_admin(
    label: &str,
) -> (
    String,
    u16,
    [u8; 32],
    [u8; 32],
    SocketAddr,
    [u8; 32],
    TempDir,
    tokio::task::JoinHandle<()>,
) {
    let dir = TempDir::new(label);
    let identity = Identity::generate().unwrap();
    let door = Door::generate().unwrap();
    let fp = identity.fingerprint;
    let pass = door.pass;
    let host_key = door.host;
    let host_addr = admin_addr(dir.path());
    let server = Server::bind_identity(
        "127.0.0.1:0".parse().unwrap(),
        identity,
        door,
        Some(host_addr),
        Some(dir.path().to_path_buf()),
    )
    .unwrap();
    let port = server.port();
    let invite = server.invite("127.0.0.1");
    let task = tokio::spawn(async move {
        server.serve().await;
    });
    // Wait until host control socket is listening.
    let _ = host_cmd(host_addr, host_key, "status").await;
    (invite, port, fp, pass, host_addr, host_key, dir, task)
}

async fn host_cmd(addr: SocketAddr, key: [u8; 32], cmd: &str) -> String {
    let mut sock = None;
    for _ in 0..50 {
        if let Ok(s) = tokio::net::TcpStream::connect(addr).await {
            sock = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut sock = sock.expect("host control socket did not listen");
    sock.write_all(&key).await.unwrap();
    sock.write_all(cmd.as_bytes()).await.unwrap();
    sock.write_all(b"\n").await.unwrap();
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut byte))
            .await
            .expect("host cmd timeout")
            .unwrap();
        if n == 0 || byte[0] == b'\n' {
            break;
        }
        out.push(byte[0]);
    }
    String::from_utf8(out).unwrap()
}

async fn wait_people(addr: SocketAddr, key: [u8; 32], expected: usize) {
    let needle = format!("people={expected}");
    for _ in 0..100 {
        let status = host_cmd(addr, key, "status").await;
        if status.contains(&needle) {
            tokio::time::sleep(Duration::from_millis(60)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let final_status = host_cmd(addr, key, "status").await;
    panic!("expected {needle}, got {final_status:?}");
}

async fn connect_retry(invite: &str, name: &str, card: u64, room: Option<&str>) -> Live {
    for attempt in 0..8 {
        match connect_room(invite, name, card, [0; 32], room).await {
            Ok(live) => return live,
            Err(err) if attempt < 7 => {
                eprintln!("retry {attempt} for {name}: {err:?}");
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            Err(err) => panic!("{name} failed to connect: {err:?}"),
        }
    }
    unreachable!()
}

async fn logout_all(clients: Vec<Live>, admin: SocketAddr, key: [u8; 32]) {
    for live in &clients {
        live.link.logout();
    }
    drop(clients);
    wait_people(admin, key, 0).await;
}

async fn wait_peer_left(events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>, target: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Some(Event::PeerLeft { user_id })) if user_id == target => return,
            Ok(Some(_)) => {}
            Ok(None) => panic!("event stream closed waiting for PeerLeft({target})"),
            Err(_) => {}
        }
    }
    panic!("timed out waiting for PeerLeft({target})");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thirty_two_speakers_in_one_room() {
    let _guard = TEST_LOCK.lock().await;
    let (invite, _port, _fp, _pass, admin, key, _dir, server_task) =
        spawn_server_with_admin("32spk").await;

    // Connect in waves of 8 so we stay comfortably below MAX_PER_IP_HANDSHAKES = 16.
    let gate = Arc::new(Semaphore::new(8));
    let mut joins = Vec::with_capacity(32);
    for idx in 0..32u64 {
        let inv = invite.clone();
        let sem = Arc::clone(&gate);
        joins.push(tokio::spawn(async move {
            let _permit = sem.acquire().await.unwrap();
            connect_retry(&inv, &format!("S{idx}"), idx + 1, Some("Lobby")).await
        }));
    }
    let mut clients = Vec::with_capacity(32);
    for handle in joins {
        let live = handle.await.unwrap();
        assert!(!live.tcp, "expected QUIC connection for 32-speaker test");
        clients.push(live);
    }
    wait_people(admin, key, 32).await;

    let frames_each = 15u32;
    let start = Instant::now();
    let mut senders = Vec::with_capacity(32);
    for (idx, live) in clients.iter().enumerate() {
        let voice = live.voice.clone();
        let tag = idx as u8;
        senders.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            for seq in 0..frames_each {
                tick.tick().await;
                let pkt = encode_voice(&VoicePacket {
                    // Deliberately spoof speaker id; server must overwrite.
                    speaker: 999,
                    seq,
                    timestamp: seq * 960,
                    flags: 0,
                    payload: vec![tag; 80],
                })
                .unwrap();
                voice.send(pkt);
            }
        }));
    }
    let mut counts = vec![0usize; 32];
    let drain_once = |counts: &mut [usize]| {
        for (idx, live) in clients.iter().enumerate() {
            while let Some((_, raw)) = live.voice.try_recv() {
                let pkt = decode_voice(&raw).unwrap();
                assert_ne!(pkt.speaker, 999, "server failed to stamp speaker");
                assert_ne!(pkt.speaker, live.me, "speaker heard itself");
                assert_eq!(pkt.payload.len(), 80);
                let first = pkt.payload[0];
                assert!(pkt.payload.iter().all(|&b| b == first));
                counts[idx] += 1;
            }
        }
    };
    loop {
        let done = senders.iter().all(|s| s.is_finished());
        drain_once(&mut counts);
        if done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for s in senders {
        s.await.unwrap();
    }
    let drain_until = Instant::now() + Duration::from_millis(350);
    while Instant::now() < drain_until {
        drain_once(&mut counts);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let elapsed = start.elapsed();

    let total_rx: usize = counts.iter().sum();
    counts.sort_unstable();
    let expected_total = 32usize * 31 * frames_each as usize;
    let pct = 100.0 * total_rx as f64 / expected_total as f64;
    let pps = total_rx as f64 / elapsed.as_secs_f64();
    eprintln!(
        "32-speaker QUIC room: sent={} rx={total_rx}/{expected_total} ({pct:.1}%) min={} med={} max={} elapsed={elapsed:?} throughput={pps:.0} pkt/s",
        32 * frames_each,
        counts[0],
        counts[16],
        counts[31]
    );
    assert!(
        total_rx > expected_total / 2,
        "too few packets forwarded: {total_rx}/{expected_total}"
    );

    logout_all(clients, admin, key).await;
    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_rooms_strict_isolation() {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new("16rooms");
    let identity = Identity::generate().unwrap();
    let door = Door::generate().unwrap();
    let host_key = door.host;
    let host_addr = admin_addr(dir.path());
    let server = Server::bind_identity(
        "127.0.0.1:0".parse().unwrap(),
        identity,
        door,
        Some(host_addr),
        Some(dir.path().to_path_buf()),
    )
    .unwrap();
    let rooms: Vec<String> = (0..16).map(|r| format!("Room-{r}")).collect();
    server.replace_rooms(rooms.clone());
    let invite = server.invite("127.0.0.1");
    let server_task = tokio::spawn(async move {
        server.serve().await;
    });
    let _ = host_cmd(host_addr, host_key, "status").await;

    let gate = Arc::new(Semaphore::new(8));
    let mut handles = Vec::with_capacity(32);
    for (r, room_name) in rooms.iter().enumerate() {
        for p in 0..2usize {
            let inv = invite.clone();
            let room = room_name.clone();
            let sem = Arc::clone(&gate);
            let card = (r * 10 + p + 1) as u64;
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.unwrap();
                let live = connect_retry(&inv, &format!("R{r}P{p}"), card, Some(&room)).await;
                (r, p, live)
            }));
        }
    }
    let mut peers = Vec::with_capacity(32);
    for h in handles {
        peers.push(h.await.unwrap());
    }
    wait_people(host_addr, host_key, 32).await;

    for (r, p, live) in &peers {
        live.link.chat(format!("msg-r{r}-p{p}"));
    }
    // One Opus frame every 20 ms. A burst older than the voice queue is dropped
    // on purpose, and a loaded Windows runner can take longer than 450 ms to
    // hand the packets back.
    for seq in 0..10u8 {
        for (r, p, live) in &peers {
            let pkt = encode_voice(&VoicePacket {
                speaker: 0,
                seq: seq as u32,
                timestamp: seq as u32 * 960,
                flags: 0,
                payload: vec![*r as u8, *p as u8, seq],
            })
            .unwrap();
            live.voice.send(pkt);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut total_voice_checked = 0usize;
    let mut total_chat_checked = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        for (r, _p, live) in &mut peers {
            let prefix = format!("msg-r{r}-");
            while let Ok(ev) = live.events.try_recv() {
                if let Event::Chat { text, .. } = ev {
                    assert!(
                        text.starts_with(&prefix),
                        "cross-room chat leak: room {r} got {text:?}"
                    );
                    total_chat_checked += 1;
                }
            }
            while let Some((_, raw)) = live.voice.try_recv() {
                let pkt = decode_voice(&raw).unwrap();
                assert_eq!(pkt.payload.len(), 3);
                assert_eq!(
                    pkt.payload[0], *r as u8,
                    "cross-room voice leak: room {r} heard room {}",
                    pkt.payload[0]
                );
                total_voice_checked += 1;
            }
        }
        if total_chat_checked >= 32 && total_voice_checked >= 160 {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    eprintln!(
        "16-room isolation: checked chat={total_chat_checked} voice={total_voice_checked}, leaks=0"
    );
    assert!(
        total_chat_checked >= 32,
        "expected chat messages in rooms, got {total_chat_checked}"
    );
    assert!(
        total_voice_checked >= 160,
        "expected voice packets in rooms, got {total_voice_checked}"
    );

    let lives = peers.into_iter().map(|(_, _, l)| l).collect();
    logout_all(lives, host_addr, host_key).await;
    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rapid_join_leave_churn() {
    let _guard = TEST_LOCK.lock().await;
    let (invite, _port, _fp, _pass, admin, key, _dir, server_task) =
        spawn_server_with_admin("churn").await;

    let mut observer = connect_retry(&invite, "Observer", 1, Some("Lobby")).await;
    let mut tasks = Vec::new();
    for worker in 0..3u64 {
        let inv = invite.clone();
        tasks.push(tokio::spawn(async move {
            for iter in 0..6u64 {
                let card = 100 + worker * 100 + iter;
                let live =
                    connect_retry(&inv, &format!("W{worker}I{iter}"), card, Some("Lobby")).await;
                live.link.chat(format!("churn-{worker}-{iter}"));
                for seq in 0..3u32 {
                    live.voice.send(
                        encode_voice(&VoicePacket {
                            speaker: 0,
                            seq,
                            timestamp: seq * 960,
                            flags: 0,
                            payload: vec![worker as u8, iter as u8, seq as u8],
                        })
                        .unwrap(),
                    );
                }
                live.link.leave();
                tokio::time::sleep(Duration::from_millis(15)).await;
                live.link.logout();
                drop(live);
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }

    wait_people(admin, key, 1).await;
    let mut joined = 0usize;
    let mut left = 0usize;
    let drain_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        while let Ok(ev) = observer.events.try_recv() {
            match ev {
                Event::PeerJoined { .. } => joined += 1,
                Event::PeerLeft { .. } => left += 1,
                _ => {}
            }
        }
        if joined == left || Instant::now() >= drain_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    eprintln!("Churn: observer saw joined={joined} left={left}");
    assert_eq!(joined, left, "leaked roster entries detected");

    observer.link.logout();
    drop(observer);
    wait_people(admin, key, 0).await;
    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handshake_flood_and_rate_limiting() {
    let _guard = TEST_LOCK.lock().await;
    let (invite, port, _fp, _pass, admin, key, _dir, server_task) =
        spawn_server_with_admin("flood").await;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));

    // Hold 40 stalled raw TCP connections (> MAX_PER_IP_HANDSHAKES = 16).
    let mut flood = Vec::new();
    for _ in 0..40 {
        if let Ok(sock) = tokio::net::TcpStream::connect(addr).await {
            flood.push(sock);
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Server must remain alive and reject/drop excess stalled sockets cleanly.
    let status_during = host_cmd(admin, key, "status").await;
    assert!(
        status_during.starts_with("ok "),
        "server unhealthy during flood: {status_during:?}"
    );

    drop(flood);
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Once flood drops, legitimate clients must connect and communicate normally.
    let alice = connect_retry(&invite, "Alice", 11, Some("Lobby")).await;
    let mut bob = connect_retry(&invite, "Bob", 12, Some("Lobby")).await;
    alice.link.chat("after-flood");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_chat = false;
    while Instant::now() < deadline && !saw_chat {
        if let Ok(Some(Event::Chat { text, .. })) =
            tokio::time::timeout(Duration::from_millis(200), bob.events.recv()).await
        {
            if text == "after-flood" {
                saw_chat = true;
            }
        }
    }
    assert!(saw_chat, "legitimate chat failed after flood cleared");

    logout_all(vec![alice, bob], admin, key).await;
    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn udp_blocked_tls_tcp_fallback_bidirectional_voice() {
    let _guard = TEST_LOCK.lock().await;
    let (invite, _port, _fp, _pass, admin, key, _dir, server_task) =
        spawn_server_with_admin("tcp").await;

    let alice = connect_tcp_invite(&invite, "Alice", 21, [0; 32])
        .await
        .expect("alice tcp connect");
    let mut bob = connect_tcp_invite(&invite, "Bob", 22, [0; 32])
        .await
        .expect("bob tcp connect");
    assert!(alice.tcp && bob.tcp);

    // Bidirectional voice stream over TLS 1.3 / TCP.
    for seq in 0..20u32 {
        alice.voice.send(
            encode_voice(&VoicePacket {
                speaker: 0,
                seq,
                timestamp: seq * 960,
                flags: 0,
                payload: vec![0xA1, seq as u8, 42],
            })
            .unwrap(),
        );
        bob.voice.send(
            encode_voice(&VoicePacket {
                speaker: 0,
                seq,
                timestamp: seq * 960,
                flags: 0,
                payload: vec![0xB2, seq as u8, 99],
            })
            .unwrap(),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;

    let mut bob_rx = 0usize;
    while let Some((_, raw)) = bob.voice.try_recv() {
        let pkt = decode_voice(&raw).unwrap();
        assert_eq!(pkt.speaker, alice.me);
        assert_eq!(pkt.payload[0], 0xA1);
        assert_eq!(pkt.payload[2], 42);
        bob_rx += 1;
    }
    let mut alice_rx = 0usize;
    while let Some((_, raw)) = alice.voice.try_recv() {
        let pkt = decode_voice(&raw).unwrap();
        assert_eq!(pkt.speaker, bob.me);
        assert_eq!(pkt.payload[0], 0xB2);
        assert_eq!(pkt.payload[2], 99);
        alice_rx += 1;
    }
    eprintln!("TCP TLS fallback voice: alice->bob={bob_rx}/20 bob->alice={alice_rx}/20");
    assert!(
        bob_rx >= 10,
        "bob received too few TCP voice frames: {bob_rx}"
    );
    assert!(
        alice_rx >= 10,
        "alice received too few TCP voice frames: {alice_rx}"
    );

    alice.link.chat("tcp-hi");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_chat = false;
    while Instant::now() < deadline && !saw_chat {
        if let Ok(Some(Event::Chat { text, .. })) =
            tokio::time::timeout(Duration::from_millis(200), bob.events.recv()).await
        {
            if text == "tcp-hi" {
                saw_chat = true;
            }
        }
    }
    assert!(saw_chat, "chat failed over TLS/TCP fallback");

    logout_all(vec![alice, bob], admin, key).await;
    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_call_disconnect_resume_rotation_and_logout() {
    let _guard = TEST_LOCK.lock().await;
    let (invite, _port, _fp, _pass, admin, key, _dir, server_task) =
        spawn_server_with_admin("resume").await;

    let mut bob = connect_retry(&invite, "Bob", 50, Some("Lobby")).await;
    let alice1 = connect_retry(&invite, "Alice", 42, Some("Lobby")).await;
    let alice1_id = alice1.me;
    let resume1 = alice1.resume;
    assert_ne!(resume1, [0; 32]);

    assert_eq!(host_cmd(admin, key, "lock").await, "ok");

    // Ungranted newcomer must be rejected while locked.
    match connect(&invite, "Carol", 99, [0; 32]).await {
        Err(LinkError::Rejected(reason)) => assert!(reason.contains("locked"), "{reason}"),
        Err(other) => panic!("expected Rejected(locked), got {other:?}"),
        Ok(_) => panic!("ungranted client entered locked server"),
    }

    // Abrupt disconnect (no logout) preserves the reconnect grant.
    drop(alice1);
    wait_peer_left(&mut bob.events, alice1_id).await;

    // Reconnect using resume1 succeeds while locked and rotates ticket.
    let mut alice2 = connect(&invite, "Alice", 42, resume1)
        .await
        .expect("resume1 grant should allow re-entry");
    let resume2 = alice2.resume;
    assert_ne!(resume2, resume1, "resume ticket did not rotate");
    assert_ne!(resume2, [0; 32]);

    // Live seat replacement using resume2 kicks alice2 and rotates ticket again.
    let alice3 = connect(&invite, "Alice", 42, resume2)
        .await
        .expect("resume2 should replace live seat");
    let alice3_id = alice3.me;
    let resume3 = alice3.resume;
    assert_ne!(resume3, resume2, "resume ticket did not rotate on replace");

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_disconnect = false;
    while Instant::now() < deadline && !saw_disconnect {
        if let Ok(Some(Event::Disconnected)) =
            tokio::time::timeout(Duration::from_millis(200), alice2.events.recv()).await
        {
            saw_disconnect = true;
        }
    }
    assert!(saw_disconnect, "replaced session did not disconnect");
    drop(alice2);

    // Old ticket resume1 must no longer be accepted on a locked server.
    match connect(&invite, "Alice", 42, resume1).await {
        Err(LinkError::Rejected(reason)) => assert!(reason.contains("locked"), "{reason}"),
        Err(other) => panic!("expected Rejected(locked) for old ticket, got {other:?}"),
        Ok(_) => panic!("old ticket resume1 was accepted"),
    }

    // Explicit logout must revoke resume3's reconnect grant.
    alice3.link.logout();
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(alice3);
    wait_peer_left(&mut bob.events, alice3_id).await;

    match connect(&invite, "Alice", 42, resume3).await {
        Err(LinkError::Rejected(reason)) => assert!(reason.contains("locked"), "{reason}"),
        Err(other) => panic!("expected Rejected(locked) after logout, got {other:?}"),
        Ok(_) => panic!("logged-out resume3 ticket was still accepted"),
    }

    bob.link.logout();
    drop(bob);
    wait_people(admin, key, 0).await;
    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_invite_banned_card_and_version_mismatch_rejection() {
    let _guard = TEST_LOCK.lock().await;
    let (invite, port, fp, pass, admin, key, _dir, server_task) =
        spawn_server_with_admin("reject").await;

    // 1. Invalid invite syntax
    assert!(matches!(
        connect("not-an-invite", "Bad", 1, [0; 32]).await,
        Err(LinkError::Invite)
    ));

    // 2. Wrong certificate pin
    let bad_pin_invite = ryme_proto::format_invite("127.0.0.1", port, &[0xAA; 32], &pass);
    assert!(matches!(
        connect(&bad_pin_invite, "BadPin", 2, [0; 32]).await,
        Err(LinkError::Pin)
    ));

    // 3. Retired / wrong pass
    let mut wrong_pass = pass;
    wrong_pass[0] ^= 0xff;
    let bad_pass_invite = ryme_proto::format_invite("127.0.0.1", port, &fp, &wrong_pass);
    match connect(&bad_pass_invite, "BadPass", 3, [0; 32]).await {
        Err(LinkError::Rejected(reason)) => assert!(reason.contains("retired"), "{reason}"),
        Err(other) => panic!("expected Rejected(retired), got {other:?}"),
        Ok(_) => panic!("wrong pass was accepted"),
    }

    // 4. Banned card rejection and unban recovery
    assert_eq!(host_cmd(admin, key, "ban 777").await, "ok");
    match connect(&invite, "Banned", 777, [0; 32]).await {
        Err(LinkError::Rejected(reason)) => assert!(reason.contains("not invited"), "{reason}"),
        Err(other) => panic!("expected Rejected(not invited), got {other:?}"),
        Ok(_) => panic!("banned card was accepted"),
    }
    assert_eq!(host_cmd(admin, key, "unban 777").await, "ok");
    let ok_client = connect(&invite, "Unbanned", 777, [0; 32])
        .await
        .expect("unbanned card should connect");
    ok_client.link.logout();
    drop(ok_client);
    wait_people(admin, key, 0).await;

    // 5. Protocol version mismatch over QUIC gets a readable Reject mentioning version
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(client_config(fp).unwrap());
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let conn = endpoint.connect(addr, "ryme").unwrap().await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&[5, 0, 0, 0, 99, 1, 2, 3, 4]).await.unwrap();

    let mut buf = Vec::new();
    let mut tmp = [0u8; 512];
    let msg = loop {
        if let Some((msg, _)) = decode_server_frame(&buf).unwrap() {
            break msg;
        }
        let n = tokio::time::timeout(Duration::from_secs(2), recv.read(&mut tmp))
            .await
            .expect("version mismatch timed out instead of rejecting")
            .unwrap()
            .expect("server closed stream without sending Reject");
        buf.extend_from_slice(&tmp[..n]);
    };
    match msg {
        ServerMsg::Reject { reason } => {
            assert!(
                reason.to_lowercase().contains("version"),
                "Reject reason did not mention version: {reason}"
            );
        }
        other => panic!("expected ServerMsg::Reject, got {other:?}"),
    }
    conn.close(quinn::VarInt::from_u32(0), b"done");
    let _ = tokio::time::timeout(Duration::from_millis(500), endpoint.wait_idle()).await;
    wait_people(admin, key, 0).await;
    server_task.abort();
}

async fn run_room_lifecycle_suite(label: &str, use_tcp: bool) {
    let _guard = TEST_LOCK.lock().await;
    let dir = TempDir::new(label);
    let identity = Identity::generate().unwrap();
    let door = Door::generate().unwrap();
    let host_key = door.host;
    let host_addr = admin_addr(dir.path());
    let server = Server::bind_identity(
        "127.0.0.1:0".parse().unwrap(),
        identity,
        door,
        Some(host_addr),
        Some(dir.path().to_path_buf()),
    )
    .unwrap();
    server.allow("Room2");
    let invite = server.invite("127.0.0.1");
    let server_task = tokio::spawn(async move {
        server.serve().await;
    });
    let _ = host_cmd(host_addr, host_key, "status").await;

    let dial_one = |name: &str, card: u64, resume: [u8; 32]| {
        let inv = invite.clone();
        let name = name.to_string();
        async move {
            if use_tcp {
                connect_tcp_invite(&inv, &name, card, resume).await
            } else {
                connect(&inv, &name, card, resume).await
            }
        }
    };

    let mut alice = dial_one("Alice", 1, [0; 32]).await.unwrap();
    let bob = dial_one("Bob", 2, [0; 32]).await.unwrap();
    let carol = dial_one("Carol", 3, [0; 32]).await.unwrap();
    assert_eq!(alice.tcp, use_tcp);
    assert_eq!(bob.tcp, use_tcp);
    assert_eq!(carol.tcp, use_tcp);
    wait_people(host_addr, host_key, 3).await;

    let send_pkt = |live: &Live, seq: u32, tag: u8| {
        live.voice.send(
            encode_voice(&VoicePacket {
                speaker: 0,
                seq,
                timestamp: seq * 960,
                flags: 0,
                payload: vec![tag, seq as u8, 7],
            })
            .unwrap(),
        );
    };
    let count_from = |live: &Live, who: u32| -> usize {
        let mut n = 0;
        while let Some((_, raw)) = live.voice.try_recv() {
            if let Ok(pkt) = decode_voice(&raw) {
                if pkt.speaker == who {
                    n += 1;
                }
            }
        }
        n
    };

    // 1. Mute blocks outgoing voice relay.
    alice.link.mute(true);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = count_from(&bob, alice.me);
    for seq in 0..6 {
        send_pkt(&alice, seq, 0xA1);
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        count_from(&bob, alice.me),
        0,
        "{label}: muted speaker leaked voice"
    );
    alice.link.mute(false);
    tokio::time::sleep(Duration::from_millis(80)).await;
    for seq in 10..16 {
        send_pkt(&alice, seq, 0xA2);
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        count_from(&bob, alice.me) >= 3,
        "{label}: unmuted speaker was not heard"
    );

    // 2. Deafen blocks incoming voice while still allowing outgoing voice.
    bob.link.deafen(true);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = count_from(&bob, alice.me);
    let _ = count_from(&alice, bob.me);
    for seq in 20..26 {
        send_pkt(&alice, seq, 0xA3);
        send_pkt(&bob, seq, 0xB3);
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        count_from(&bob, alice.me),
        0,
        "{label}: deafened listener received voice"
    );
    assert!(
        count_from(&alice, bob.me) >= 3,
        "{label}: deafened user could not speak"
    );
    bob.link.deafen(false);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 3. Channel switching isolates voice and chat cleanly.
    carol.link.join("Room2");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                alice.events.recv().await,
                Some(Event::PeerLeft { user_id }) if user_id == carol.me
            ) {
                break;
            }
        }
    })
    .await
    .expect("alice did not see carol leave Lobby for Room2");
    carol.link.release_voice();
    let _ = count_from(&alice, carol.me);
    let _ = count_from(&carol, alice.me);
    for seq in 30..36 {
        send_pkt(&carol, seq, 0xC1);
        send_pkt(&alice, seq, 0xA4);
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        count_from(&alice, carol.me),
        0,
        "{label}: Room2 voice leaked to Lobby"
    );
    assert_eq!(
        count_from(&carol, alice.me),
        0,
        "{label}: Lobby voice leaked to Room2"
    );

    // 4. Abrupt disconnect + resume reconnect on locked server + logout revocation.
    assert_eq!(host_cmd(host_addr, host_key, "lock").await, "ok");
    let bob_id = bob.me;
    let bob_resume = bob.resume;
    bob.link.cancel();
    drop(bob);
    wait_peer_left(&mut alice.events, bob_id).await;

    let bob2 = dial_one("Bob", 2, bob_resume)
        .await
        .expect("resume reconnect failed on locked server");
    let bob2_id = bob2.me;
    let bob2_resume = bob2.resume;
    assert_ne!(bob2_resume, bob_resume);

    bob2.link.logout();
    drop(bob2);
    wait_peer_left(&mut alice.events, bob2_id).await;

    match dial_one("Bob", 2, bob2_resume).await {
        Err(LinkError::Rejected(reason)) => assert!(reason.contains("locked"), "{reason}"),
        Err(other) => panic!("{label}: expected locked after logout, got {other:?}"),
        Ok(_) => panic!("{label}: logged-out resume grant was still accepted"),
    }

    logout_all(vec![alice, carol], host_addr, host_key).await;
    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_room_reconnect_channel_switch_mute_deafen_and_quit() {
    run_room_lifecycle_suite("life-tcp", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quic_room_reconnect_channel_switch_mute_deafen_and_quit() {
    run_room_lifecycle_suite("life-quic", false).await;
}
