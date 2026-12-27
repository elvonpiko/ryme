use std::net::SocketAddr;
use std::time::Duration;

use crate::identity::client_config;
use crate::Server;
use bytes::Bytes;
use ryme_proto::{
    decode_server_frame, decode_voice, encode_client, encode_voice, ClientMsg, ServerMsg,
    VoicePacket,
};

async fn dial(
    port: u16,
    fingerprint: [u8; 32],
) -> (
    quinn::Endpoint,
    quinn::Connection,
    quinn::SendStream,
    quinn::RecvStream,
) {
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(client_config(fingerprint).unwrap());
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let conn = endpoint.connect(addr, "ryme").unwrap().await.unwrap();
    let (send, recv) = conn.open_bi().await.unwrap();
    (endpoint, conn, send, recv)
}

async fn send_msg(send: &mut quinn::SendStream, msg: &ClientMsg) {
    send.write_all(&encode_client(msg).unwrap()).await.unwrap();
}

async fn next_msg(recv: &mut quinn::RecvStream, buf: &mut Vec<u8>) -> ServerMsg {
    let mut tmp = [0u8; 2048];
    loop {
        if let Some((msg, n)) = decode_server_frame(buf).unwrap() {
            buf.drain(..n);
            return msg;
        }
        let n = tokio::time::timeout(Duration::from_secs(2), recv.read(&mut tmp))
            .await
            .expect("timed out waiting for a server frame")
            .unwrap()
            .expect("server closed the control stream");
        buf.extend_from_slice(&tmp[..n]);
    }
}

#[tokio::test]
async fn two_clients_share_voice_until_one_mutes() {
    let server = Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = server.port();
    let fingerprint = server.fingerprint();
    let pass = server.pass();
    let invite = server.invite("127.0.0.1");
    assert!(invite.starts_with(&format!("https://ryme.chat/#127.0.0.1:{port}/")));
    assert_eq!(ryme_proto::parse_invite(&invite).unwrap().port, port);
    tokio::spawn(async move {
        server.serve().await;
    });

    let (_a_end, a_conn, mut a_send, mut a_recv) = dial(port, fingerprint).await;
    let (_b_end, b_conn, mut b_send, mut b_recv) = dial(port, fingerprint).await;
    let mut a_buf = Vec::new();
    let mut b_buf = Vec::new();

    send_msg(
        &mut a_send,
        &ClientMsg::Hello {
            name: "Mara".into(),
            card: 1,
            pass,
            resume: [0; 32],
        },
    )
    .await;
    // Ids follow the order the server reads the hellos, so one waits for the other.
    assert!(matches!(
        next_msg(&mut a_recv, &mut a_buf).await,
        ServerMsg::Welcome { user_id: 1, .. }
    ));
    send_msg(
        &mut b_send,
        &ClientMsg::Hello {
            name: "Jonas".into(),
            card: 2,
            pass,
            resume: [0; 32],
        },
    )
    .await;
    assert!(matches!(
        next_msg(&mut b_recv, &mut b_buf).await,
        ServerMsg::Welcome { user_id: 2, .. }
    ));

    send_msg(
        &mut a_send,
        &ClientMsg::Join {
            channel: "Lobby".into(),
        },
    )
    .await;
    send_msg(
        &mut b_send,
        &ClientMsg::Join {
            channel: "Lobby".into(),
        },
    )
    .await;
    assert!(matches!(
        next_msg(&mut a_recv, &mut a_buf).await,
        ServerMsg::Joined { .. }
    ));
    assert!(matches!(
        next_msg(&mut b_recv, &mut b_buf).await,
        ServerMsg::Joined { .. }
    ));
    assert!(matches!(
        next_msg(&mut a_recv, &mut a_buf).await,
        ServerMsg::PeerJoined { name, .. } if name == "Jonas"
    ));

    send_msg(
        &mut a_send,
        &ClientMsg::Chat {
            text: "pushing mid".into(),
        },
    )
    .await;
    assert!(matches!(
        next_msg(&mut b_recv, &mut b_buf).await,
        ServerMsg::Chat { text, .. } if text == "pushing mid"
    ));

    let packet = encode_voice(&VoicePacket {
        speaker: 99,
        seq: 1,
        timestamp: 960,
        flags: 0,
        payload: vec![7, 7, 7],
    })
    .unwrap();
    a_conn.send_datagram(Bytes::from(packet)).unwrap();
    let heard = tokio::time::timeout(Duration::from_secs(2), b_conn.read_datagram())
        .await
        .unwrap()
        .unwrap();
    let heard = decode_voice(&heard).unwrap();
    assert_eq!(heard.speaker, 1);
    assert_eq!(heard.payload, vec![7, 7, 7]);

    send_msg(&mut a_send, &ClientMsg::Mute { muted: true }).await;
    assert!(matches!(
        next_msg(&mut b_recv, &mut b_buf).await,
        ServerMsg::Muted { muted: true, .. }
    ));
    let dropped = encode_voice(&VoicePacket {
        speaker: 1,
        seq: 2,
        timestamp: 1920,
        flags: 0,
        payload: vec![8],
    })
    .unwrap();
    a_conn.send_datagram(Bytes::from(dropped)).unwrap();
    let none = tokio::time::timeout(Duration::from_millis(250), b_conn.read_datagram()).await;
    assert!(none.is_err(), "muted voice was relayed");
}

#[tokio::test]
async fn a_wrong_fingerprint_does_not_connect() {
    let server = Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = server.port();
    tokio::spawn(async move {
        server.serve().await;
    });

    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(client_config([0u8; 32]).unwrap());
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        endpoint.connect(addr, "ryme").unwrap(),
    )
    .await
    .expect("handshake hung");
    assert!(result.is_err());
}

/// Four people talk at once to a listener whose path loses packets. Voice
/// has to keep arriving on time. A transport that slows down after a loss
/// makes the listener hear the past instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_lossy_path_loses_packets_but_never_falls_behind() {
    let server = Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let direct = server.invite("127.0.0.1");
    let addr = SocketAddr::from(([127, 0, 0, 1], server.port()));
    let bad = crate::path::relay(
        addr,
        crate::path::Path {
            delay: Duration::from_millis(60),
            jitter: Duration::from_millis(5),
            loss: 0.05,
        },
    )
    .await;
    let far = server.invite_on("127.0.0.1", bad.port());
    tokio::spawn(async move { server.serve().await });

    let mut ear = None;
    for _ in 0..5 {
        if let Ok(live) = crate::connect(&far, "Ear", 100, [0; 32]).await {
            ear = Some(live);
            break;
        }
    }
    let ear = ear.expect("listener");
    assert!(!ear.tcp);
    let mut mouths = Vec::new();
    for n in 0..4 {
        mouths.push(
            crate::connect(&direct, "Mouth", n + 1, [0; 32])
                .await
                .unwrap(),
        );
    }
    let clock = std::time::Instant::now();
    let voices: Vec<_> = mouths.iter().map(|live| live.voice.clone()).collect();
    let frames = 750u32;
    let sender = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        for seq in 0..frames {
            tick.tick().await;
            for voice in &voices {
                voice.send(
                    encode_voice(&VoicePacket {
                        speaker: 0,
                        seq,
                        timestamp: clock.elapsed().as_micros() as u32,
                        flags: 0,
                        payload: vec![0; 160],
                    })
                    .unwrap(),
                );
            }
        }
    });
    let mut late = Vec::new();
    while !sender.is_finished() || late.len() < 10 {
        while let Some((_, packet)) = ear.voice.try_recv() {
            let sent = decode_voice(&packet).unwrap().timestamp;
            late.push(clock.elapsed().as_micros() as u32 - sent);
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    late.sort_unstable();
    let share = late.len() as f64 / (frames * 4) as f64;
    let ms = |part: f64| late[(late.len() as f64 * part) as usize] as f64 / 1000.0;
    println!(
        "arrived {:.1}%  delay p50 {:.0} ms  p95 {:.0} ms  p99 {:.0} ms",
        share * 100.0,
        ms(0.5),
        ms(0.95),
        ms(0.99)
    );
    assert!(share > 0.92, "only {:.1}% arrived", share * 100.0);
    // Windows wakes the relay up to 16 ms late, for every packet alike. A backlog
    // shows as the slow packets drifting away from the usual ones.
    assert!(ms(0.5) < 90.0, "voice usually takes {:.0} ms", ms(0.5));
    let behind = ms(0.99) - ms(0.5);
    assert!(behind < 25.0, "voice fell {behind:.0} ms behind");
}
