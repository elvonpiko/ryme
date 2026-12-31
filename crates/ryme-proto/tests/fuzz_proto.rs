//! Deterministic PRNG fuzz and property tests for `ryme-proto`.
//!
//! Zero external dependencies: uses an internal xorshift64 generator so every
//! failure reproduces identically across platforms and CI runs.

use ryme_proto::{
    clean_label, decode_client_frame, decode_probe, decode_server_frame, decode_tagged,
    decode_voice, encode_client, encode_probe, encode_server, encode_tagged, encode_voice,
    format_invite, parse_invite, protocol_compatible, stamp_speaker, take_client_frame, voice_ok,
    ClientFrame, ClientMsg, Member, ProtoError, ServerMsg, VoicePacket, APP_VERSION, DEFAULT_PORT,
    MAX_CHANNEL, MAX_CHAT, MAX_FRAME, MAX_NAME, MAX_VOICE_PAYLOAD, NAME_BYTES, PROBE_MAGIC,
    PROTOCOL_VERSION, TCP_CONTROL, TCP_MAX, TCP_VOICE, VOICE_EARLY, VOICE_ENCRYPTED, VOICE_HEADER,
    VOICE_LAST, VOICE_VERSION,
};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn u8(&mut self) -> u8 {
        self.next_u64() as u8
    }

    fn u32(&mut self) -> u32 {
        self.next_u64() as u32
    }

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    fn range(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next_u64() as usize) % max
        }
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.u8()).collect()
    }

    fn fixed32(&mut self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for chunk in out.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        out
    }

    fn valid_text(&mut self, max_chars: usize, max_bytes: usize) -> String {
        const POOL: &[char] = &[
            'a', 'Z', '0', '_', '-', '.', ' ', '!', '?', '名', '你', '音', 'é', 'λ', '🎧',
        ];
        let target_chars = 1 + self.range(max_chars.max(1));
        let mut out = String::new();
        for _ in 0..target_chars {
            let ch = POOL[self.range(POOL.len())];
            if out.len() + ch.len_utf8() > max_bytes {
                break;
            }
            out.push(ch);
        }
        if out.trim().is_empty() {
            out.push('x');
        }
        out.trim().to_string()
    }

    fn adversarial_string(&mut self, max_len: usize) -> String {
        const TOKENS: &[&str] = &[
            "a", "Z", "0", "-", "_", ".", ":", "/", "#", "[", "]", " ", "\t", "\n", "\r", "\0",
            "\x07", "\x1b", "\x7f", "+", "=", "%", "?", "@", "é", "你", "🎉", "://",
        ];
        let count = self.range(max_len);
        let mut out = String::new();
        for _ in 0..count {
            out.push_str(TOKENS[self.range(TOKENS.len())]);
        }
        out
    }

    fn mutate(&mut self, base: &[u8]) -> Vec<u8> {
        let mut out = base.to_vec();
        match self.range(5) {
            0 if !out.is_empty() => {
                // Single bit flip
                let idx = self.range(out.len());
                out[idx] ^= 1 << self.range(8);
            }
            1 if !out.is_empty() => {
                // Truncation
                let new_len = self.range(out.len());
                out.truncate(new_len);
            }
            2 => {
                // Random suffix
                let extra = 1 + self.range(64);
                out.extend(self.bytes(extra));
            }
            3 if out.len() >= 2 => {
                // Byte swap
                let a = self.range(out.len());
                let b = self.range(out.len());
                out.swap(a, b);
            }
            _ if !out.is_empty() => {
                // Overwrite slice with invalid UTF-8 / control bytes
                let bad = [0xff, 0xc0, 0xaf, 0xed, 0xa0, 0x80, 0x00, 0x0a];
                let idx = self.range(out.len());
                out[idx] = bad[self.range(bad.len())];
            }
            _ => {}
        }
        out
    }
}

#[test]
fn protocol_version_decoupling_invariants() {
    assert_eq!(PROTOCOL_VERSION, 2);
    assert!(protocol_compatible(PROTOCOL_VERSION));
    assert!(!protocol_compatible(PROTOCOL_VERSION + 1));
    assert!(!protocol_compatible(PROTOCOL_VERSION.saturating_sub(1)));
    assert!(!protocol_compatible(0));
    assert!(!protocol_compatible(u16::MAX));
    assert_eq!(VOICE_VERSION, PROTOCOL_VERSION as u8);

    assert!(!APP_VERSION.is_empty());
    let parts: Vec<&str> = APP_VERSION.split('.').collect();
    assert_eq!(
        parts.len(),
        3,
        "APP_VERSION should be semver: {APP_VERSION}"
    );
    for part in parts {
        assert!(
            part.parse::<u32>().is_ok(),
            "APP_VERSION segment not numeric: {APP_VERSION}"
        );
    }
}

#[test]
fn fuzz_voice_decoders_and_stamp() {
    let mut rng = Rng::new(0x1111_2222_3333_4444);

    // 10,000 random/boundary buffers across decode_voice, voice_ok, stamp_speaker, decode_probe
    for i in 0..10_000 {
        let len = match i % 20 {
            0 => 0,
            1 => VOICE_HEADER.saturating_sub(1),
            2 => VOICE_HEADER,
            3 => VOICE_HEADER + MAX_VOICE_PAYLOAD,
            4 => VOICE_HEADER + MAX_VOICE_PAYLOAD + 1,
            5 => PROBE_MAGIC.len() + 8,
            _ => rng.range(VOICE_HEADER + MAX_VOICE_PAYLOAD + 64),
        };
        let mut buf = rng.bytes(len);
        if i % 4 == 0 && !buf.is_empty() {
            buf[0] = VOICE_VERSION;
        }
        if i % 17 == 0 && buf.len() >= PROBE_MAGIC.len() {
            buf[..PROBE_MAGIC.len()].copy_from_slice(PROBE_MAGIC);
        }

        let decoded = decode_voice(&buf);
        let ok = voice_ok(&buf);
        assert_eq!(ok, decoded.is_ok(), "voice_ok mismatch on iter {i}");

        let mut stamped = buf.clone();
        let new_speaker = rng.u32();
        let stamp_res = stamp_speaker(&mut stamped, new_speaker);
        assert_eq!(stamp_res.is_ok(), ok, "stamp_speaker mismatch on iter {i}");
        if let (Ok(orig), Ok(())) = (decoded, stamp_res) {
            let after = decode_voice(&stamped).expect("stamped packet must remain valid");
            assert_eq!(after.speaker, new_speaker);
            assert_eq!(after.seq, orig.seq);
            assert_eq!(after.timestamp, orig.timestamp);
            assert_eq!(after.flags, orig.flags);
            assert_eq!(after.payload, orig.payload);
        }

        let _ = decode_probe(&buf);
    }

    // Mutate valid voice packets across every truncation boundary and header field.
    let base = encode_voice(&VoicePacket {
        speaker: 7,
        seq: 42,
        timestamp: 96_000,
        flags: VOICE_EARLY | VOICE_LAST | VOICE_ENCRYPTED,
        payload: rng.bytes(120),
    })
    .unwrap();
    for cut in 0..base.len() {
        let res = decode_voice(&base[..cut]);
        if cut < VOICE_HEADER {
            assert_eq!(res.unwrap_err(), ProtoError::Truncated);
        } else {
            assert!(res.is_ok());
        }
    }
    for _ in 0..1_000 {
        let mutated = rng.mutate(&base);
        let _ = decode_voice(&mutated);
        let _ = voice_ok(&mutated);
    }

    // Probe magic mutations must not decode.
    for _ in 0..1_000 {
        let nonce = rng.next_u64();
        let probe = encode_probe(nonce);
        assert_eq!(decode_probe(&probe), Some(nonce));
        let mutated = rng.mutate(&probe);
        if mutated.len() != probe.len() || &mutated[..PROBE_MAGIC.len()] != PROBE_MAGIC {
            assert_eq!(decode_probe(&mutated), None);
        } else {
            assert!(decode_probe(&mutated).is_some());
        }
    }
}

#[test]
fn fuzz_control_frames_and_take() {
    let mut rng = Rng::new(0x5555_6666_7777_8888);

    let seed_client = vec![
        encode_client(&ClientMsg::Hello {
            name: "Alice".into(),
            card: 1,
            pass: [0x11; 32],
            resume: [0x22; 32],
        })
        .unwrap(),
        encode_client(&ClientMsg::Join {
            channel: "Lobby".into(),
        })
        .unwrap(),
        encode_client(&ClientMsg::Chat {
            text: "hello world".into(),
        })
        .unwrap(),
        encode_client(&ClientMsg::Mute { muted: true }).unwrap(),
        encode_client(&ClientMsg::Deafen { deafened: false }).unwrap(),
        encode_client(&ClientMsg::Ping { token: 99 }).unwrap(),
        encode_client(&ClientMsg::Probe {
            pass: [0x33; 32],
            nonce: 123,
        })
        .unwrap(),
        encode_client(&ClientMsg::Leave).unwrap(),
        encode_client(&ClientMsg::Logout).unwrap(),
    ];

    let seed_server = vec![
        encode_server(&ServerMsg::Welcome {
            user_id: 1,
            resume: [0x44; 32],
            rooms: vec!["Lobby".into(), "Room 2".into()],
        })
        .unwrap(),
        encode_server(&ServerMsg::Reject {
            reason: "bad version".into(),
        })
        .unwrap(),
        encode_server(&ServerMsg::Joined {
            channel: "Lobby".into(),
            members: vec![Member {
                user_id: 1,
                name: "Alice".into(),
                muted: false,
                card: 7,
            }],
            rooms: vec!["Lobby".into()],
        })
        .unwrap(),
        encode_server(&ServerMsg::PeerJoined {
            user_id: 2,
            name: "Bob".into(),
            card: 8,
            muted: true,
        })
        .unwrap(),
        encode_server(&ServerMsg::Chat {
            user_id: 1,
            text: "hi".into(),
        })
        .unwrap(),
        encode_server(&ServerMsg::Past {
            name: "Alice".into(),
            text: "old".into(),
            mine: true,
        })
        .unwrap(),
        encode_server(&ServerMsg::Pong { token: 99 }).unwrap(),
        encode_server(&ServerMsg::ProbeAck { nonce: 123 }).unwrap(),
        encode_server(&ServerMsg::Left).unwrap(),
    ];

    // 8,000 pure random, crafted header, invalid UTF-8, and mutated frames.
    for i in 0..8_000 {
        let buf = match i % 5 {
            0 => {
                let len = if i % 100 == 0 {
                    MAX_FRAME + 32
                } else {
                    rng.range(512)
                };
                rng.bytes(len)
            }
            1 => {
                // Crafted length header with adversarial versions/lengths
                let declared_len: u32 = match rng.range(6) {
                    0 => 0,
                    1 => 1,
                    2 => MAX_FRAME as u32,
                    3 => MAX_FRAME as u32 + 1,
                    4 => u32::MAX,
                    _ => rng.range(256) as u32,
                };
                let mut b = declared_len.to_le_bytes().to_vec();
                let versions = [0u8, 1, PROTOCOL_VERSION as u8, 3, 255];
                b.push(versions[rng.range(versions.len())]);
                let body_len = rng.range(128);
                b.extend(rng.bytes(body_len));
                b
            }
            2 => {
                let base = &seed_client[rng.range(seed_client.len())];
                rng.mutate(base)
            }
            3 => {
                let base = &seed_server[rng.range(seed_server.len())];
                rng.mutate(base)
            }
            _ => {
                // Valid envelope wrapping invalid UTF-8 / control characters
                let bad_text = rng.adversarial_string(80);
                let msg = if rng.bool() {
                    ClientMsg::Chat { text: bad_text }
                } else {
                    ClientMsg::Hello {
                        name: bad_text,
                        card: rng.next_u64(),
                        pass: rng.fixed32(),
                        resume: rng.fixed32(),
                    }
                };
                encode_client(&msg).unwrap_or_else(|_| rng.bytes(16))
            }
        };

        let taken = take_client_frame(&buf);
        let decoded = decode_client_frame(&buf);
        match (&taken, &decoded) {
            (Ok(Some((ClientFrame::Refused, n))), Err(ProtoError::Invalid)) => {
                assert!(*n <= buf.len());
            }
            (Ok(Some((ClientFrame::Message(m1), n1))), Ok(Some((m2, n2)))) => {
                assert_eq!(m1, m2);
                assert_eq!(n1, n2);
                assert!(*n1 > 4 && *n1 <= buf.len());
            }
            (Ok(None), Ok(None)) => {}
            (Err(e1), Err(e2)) => assert_eq!(e1, e2),
            other => panic!("take/decode client mismatch on iter {i}: {other:?}"),
        }

        let _ = decode_server_frame(&buf);
    }

    // Cross-version refusal readability with random valid strings.
    for _ in 0..200 {
        let reason = rng.valid_text(MAX_CHAT, MAX_CHAT);
        let mut frame = encode_server(&ServerMsg::Reject {
            reason: reason.clone(),
        })
        .unwrap();
        for ver in [0u8, 1, 2, 3, 42, 255] {
            frame[4] = ver;
            let (msg, n) = decode_server_frame(&frame).unwrap().unwrap();
            assert_eq!(n, frame.len());
            assert_eq!(
                msg,
                ServerMsg::Reject {
                    reason: reason.clone()
                }
            );
        }
    }
}

#[test]
fn fuzz_tagged_tcp_framing() {
    let mut rng = Rng::new(0xAAAA_BBBB_CCCC_DDDD);

    // Boundary tests on encode_tagged
    assert_eq!(
        encode_tagged(TCP_VOICE, &vec![0u8; TCP_MAX + 1]).unwrap_err(),
        ProtoError::TooLarge
    );
    let max_payload = rng.bytes(TCP_MAX);
    let max_frame = encode_tagged(TCP_CONTROL, &max_payload).unwrap();
    let (tag, back, consumed) = decode_tagged(&max_frame).unwrap().unwrap();
    assert_eq!(tag, TCP_CONTROL);
    assert_eq!(back, max_payload.as_slice());
    assert_eq!(consumed, max_frame.len());

    for i in 0..8_000 {
        let buf = match i % 4 {
            0 => {
                let len = rng.range(512);
                rng.bytes(len)
            }
            1 => {
                let tags = [0u8, TCP_CONTROL, TCP_VOICE, 3, 255];
                let tag = tags[rng.range(tags.len())];
                let len = match rng.range(5) {
                    0 => 0,
                    1 => 1,
                    2 => TCP_MAX,
                    3 => TCP_MAX + 1,
                    _ => u16::MAX as usize,
                };
                let mut b = vec![tag];
                b.extend_from_slice(&(len as u16).to_le_bytes());
                let body = rng.range(128);
                b.extend(rng.bytes(body));
                b
            }
            2 => {
                // Multi-frame stream with optional trailing mutation
                let mut stream = Vec::new();
                let count = 1 + rng.range(5);
                for _ in 0..count {
                    let t = if rng.bool() { TCP_CONTROL } else { TCP_VOICE };
                    let len = rng.range(200);
                    let p = rng.bytes(len);
                    stream.extend(encode_tagged(t, &p).unwrap());
                }
                if rng.bool() {
                    rng.mutate(&stream)
                } else {
                    stream
                }
            }
            _ => {
                let len = rng.range(4);
                rng.bytes(len)
            }
        };

        if let Ok(Some((tag, payload, consumed))) = decode_tagged(&buf) {
            assert!(tag == TCP_CONTROL || tag == TCP_VOICE);
            assert_eq!(consumed, 3 + payload.len());
            assert!(consumed <= buf.len());
            assert_eq!(encode_tagged(tag, payload).unwrap(), buf[..consumed]);
        }
    }
}

#[test]
fn fuzz_invite_parser_adversarial() {
    let valid_tok = "A".repeat(86);
    let adversarial = [
        "".to_string(),
        "https://example.com/#127.0.0.1/".to_string() + &valid_tok,
        "http://ryme.chat/#127.0.0.1/".to_string() + &valid_tok,
        "ryme://127.0.0.1".to_string(),
        "ryme://127.0.0.1/".to_string(),
        format!("https://ryme.chat/#127.0.0.1:0/{valid_tok}"),
        format!("https://ryme.chat/#127.0.0.1:00000/{valid_tok}"),
        format!("https://ryme.chat/#127.0.0.1:65536/{valid_tok}"),
        format!("https://ryme.chat/#127.0.0.1:999999/{valid_tok}"),
        format!("https://ryme.chat/#127.0.0.1:-1/{valid_tok}"),
        format!("https://ryme.chat/#127.0.0.1:abc/{valid_tok}"),
        format!("https://ryme.chat/#127.0.0.1:1542a/{valid_tok}"),
        format!("https://ryme.chat/#:1542/{valid_tok}"),
        format!("https://ryme.chat/#[/{valid_tok}"),
        format!("https://ryme.chat/#[]/{valid_tok}"),
        format!("https://ryme.chat/#[::1/{valid_tok}"),
        format!("https://ryme.chat/#[::1]extra/{valid_tok}"),
        format!("https://ryme.chat/#[::1]:0/{valid_tok}"),
        format!("https://ryme.chat/#[::1]:65536/{valid_tok}"),
        format!("https://ryme.chat/#[notv6]/{valid_tok}"),
        format!("https://ryme.chat/#2001:db8::1/{valid_tok}"),
        format!("https://ryme.chat/#127.0.0.1/{}", "A".repeat(85)),
        format!("https://ryme.chat/#127.0.0.1/{}", "A".repeat(87)),
        format!("https://ryme.chat/#127.0.0.1/{}+", "A".repeat(85)),
        format!("https://ryme.chat/#127.0.0.1/{}/", "A".repeat(85)),
        format!("https://ryme.chat/#127.0.0.1/{}=", "A".repeat(85)),
        format!("https://ryme.chat/#127.0.0.1/{}#frag", "A".repeat(86)),
        format!("https://ryme.chat/#127.0.0.1/{}/extra", "A".repeat(86)),
        format!("https://ryme.chat/#bad host/{valid_tok}"),
        format!("https://ryme.chat/#127.0.0.1/{} ", "A".repeat(85)),
        format!("https://ryme.chat/#127.0.0.1/\t{}", "A".repeat(85)),
        format!("https://ryme.chat/#127.0.0.1/\n{}", "A".repeat(85)),
        format!("https://ryme.chat/#127.0.0.1/\0{}", "A".repeat(85)),
        format!("https://ryme.chat/#127.0.0.1/{}", "é".repeat(43)),
        format!("https://ryme.chat/#{}/{}", "a".repeat(10_000), valid_tok),
        format!("https://ryme.chat/#127.0.0.1/{}", "A".repeat(10_000)),
    ];

    for raw in &adversarial {
        assert!(parse_invite(raw).is_err(), "expected reject for {raw:?}");
    }

    // Valid edge cases
    let fp = [0x12; 32];
    let pass = [0x34; 32];
    for (host, port) in [
        ("127.0.0.1", 1),
        ("127.0.0.1", DEFAULT_PORT),
        ("127.0.0.1", 65535),
        ("::1", DEFAULT_PORT),
        ("::1", 443),
        ("2001:db8::1", 65535),
        ("voice.example.org", DEFAULT_PORT),
        ("voice.example.org", 8443),
    ] {
        let formatted = format_invite(host, port, &fp, &pass);
        let parsed = parse_invite(&formatted).expect("valid invite must parse");
        assert_eq!(parsed.host, host);
        assert_eq!(parsed.port, port);
        assert_eq!(parsed.fingerprint, fp);
        assert_eq!(parsed.pass, pass);
        let ryme_scheme = formatted.replacen("https://ryme.chat/#", "ryme://", 1);
        assert_eq!(parse_invite(&ryme_scheme).unwrap(), parsed);
        let www_scheme = formatted.replacen("https://ryme.chat/#", "https://www.ryme.chat/#", 1);
        assert_eq!(parse_invite(&format!("  {www_scheme}\n")).unwrap(), parsed);
    }

    let mut rng = Rng::new(0xDEAD_BEEF_CAFE_BABE);
    let base = format_invite("2001:db8::1", 4444, &fp, &pass);
    for i in 0..5_000 {
        let candidate = match i % 3 {
            0 => rng.adversarial_string(120),
            1 => {
                let prefix = match rng.range(3) {
                    0 => "https://ryme.chat/#",
                    1 => "https://www.ryme.chat/#",
                    _ => "ryme://",
                };
                format!("{prefix}{}", rng.adversarial_string(120))
            }
            _ => {
                let mut bytes = base.as_bytes().to_vec();
                bytes = rng.mutate(&bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            }
        };
        if let Ok(inv) = parse_invite(&candidate) {
            assert!(inv.port >= 1);
            assert!(!inv.host.is_empty());
        }
    }
}

#[test]
fn roundtrip_property_tests() {
    let mut rng = Rng::new(0x0123_4567_89AB_CDEF);

    // VoicePacket round-trips (including edge payload sizes and full u32 range)
    for i in 0..500 {
        let payload_len = match i % 10 {
            0 => 0,
            1 => MAX_VOICE_PAYLOAD,
            _ => rng.range(MAX_VOICE_PAYLOAD + 1),
        };
        let pkt = VoicePacket {
            speaker: if i == 0 { u32::MAX } else { rng.u32() },
            seq: if i == 1 { u32::MAX } else { rng.u32() },
            timestamp: if i == 2 { u32::MAX } else { rng.u32() },
            flags: rng.u8(),
            payload: rng.bytes(payload_len),
        };
        let wire = encode_voice(&pkt).unwrap();
        assert_eq!(decode_voice(&wire).unwrap(), pkt);
    }

    // ClientMsg round-trips across all variants
    for i in 0..500 {
        let msg = match i % 9 {
            0 => ClientMsg::Hello {
                name: rng.valid_text(MAX_NAME, NAME_BYTES),
                card: rng.next_u64(),
                pass: rng.fixed32(),
                resume: rng.fixed32(),
            },
            1 => ClientMsg::Join {
                channel: rng.valid_text(MAX_CHANNEL, MAX_CHANNEL),
            },
            2 => ClientMsg::Leave,
            3 => ClientMsg::Chat {
                text: rng.valid_text(MAX_CHAT, MAX_CHAT),
            },
            4 => ClientMsg::Mute { muted: rng.bool() },
            5 => ClientMsg::Deafen {
                deafened: rng.bool(),
            },
            6 => ClientMsg::Ping {
                token: rng.next_u64(),
            },
            7 => ClientMsg::Probe {
                pass: rng.fixed32(),
                nonce: rng.next_u64(),
            },
            _ => ClientMsg::Logout,
        };
        let wire = encode_client(&msg).unwrap();
        let (back, consumed) = decode_client_frame(&wire).unwrap().unwrap();
        assert_eq!(consumed, wire.len());
        assert_eq!(back, msg);
    }

    // ServerMsg round-trips across all variants
    for i in 0..500 {
        let msg = match i % 11 {
            0 => ServerMsg::Welcome {
                user_id: rng.u32(),
                resume: rng.fixed32(),
                rooms: (0..rng.range(16))
                    .map(|_| rng.valid_text(MAX_CHANNEL, MAX_CHANNEL))
                    .collect(),
            },
            1 => ServerMsg::Reject {
                reason: rng.valid_text(MAX_CHAT, MAX_CHAT),
            },
            2 => ServerMsg::Joined {
                channel: rng.valid_text(MAX_CHANNEL, MAX_CHANNEL),
                members: (0..rng.range(33))
                    .map(|id| Member {
                        user_id: id as u32,
                        name: rng.valid_text(MAX_NAME, NAME_BYTES),
                        muted: rng.bool(),
                        card: rng.next_u64(),
                    })
                    .collect(),
                rooms: (0..rng.range(16))
                    .map(|_| rng.valid_text(MAX_CHANNEL, MAX_CHANNEL))
                    .collect(),
            },
            3 => ServerMsg::Left,
            4 => ServerMsg::PeerJoined {
                user_id: rng.u32(),
                name: rng.valid_text(MAX_NAME, NAME_BYTES),
                card: rng.next_u64(),
                muted: rng.bool(),
            },
            5 => ServerMsg::PeerLeft { user_id: rng.u32() },
            6 => ServerMsg::Chat {
                user_id: rng.u32(),
                text: rng.valid_text(MAX_CHAT, MAX_CHAT),
            },
            7 => ServerMsg::Muted {
                user_id: rng.u32(),
                muted: rng.bool(),
            },
            8 => ServerMsg::Pong {
                token: rng.next_u64(),
            },
            9 => ServerMsg::Past {
                name: rng.valid_text(MAX_NAME, NAME_BYTES),
                text: rng.valid_text(MAX_CHAT, MAX_CHAT),
                mine: rng.bool(),
            },
            _ => ServerMsg::ProbeAck {
                nonce: rng.next_u64(),
            },
        };
        let wire = encode_server(&msg).unwrap();
        let (back, consumed) = decode_server_frame(&wire).unwrap().unwrap();
        assert_eq!(consumed, wire.len());
        assert_eq!(back, msg);
    }

    // Invite round-trips
    for _ in 0..500 {
        let host = if rng.bool() {
            format!("{}.{}.{}.{}", rng.u8(), rng.u8(), rng.u8(), rng.u8())
        } else if rng.bool() {
            format!("2001:db8::{:x}:{:x}", rng.u8(), rng.u8())
        } else {
            format!("srv-{}.example.test", rng.range(10_000))
        };
        let port = 1 + (rng.next_u64() % 65535) as u16;
        let fp = rng.fixed32();
        let pass = rng.fixed32();
        let url = format_invite(&host, port, &fp, &pass);
        let inv = parse_invite(&url).unwrap();
        assert_eq!(inv.host, host);
        assert_eq!(inv.port, port);
        assert_eq!(inv.fingerprint, fp);
        assert_eq!(inv.pass, pass);
    }

    // clean_label sanity
    assert!(clean_label("", 10).is_err());
    assert!(clean_label("   ", 10).is_err());
    assert!(clean_label("a\nb", 10).is_err());
    assert_eq!(clean_label("  ok  ", 10).unwrap(), "ok");
    assert!(clean_label("12345678901", 10).is_err());
}
