use serde::{de::DeserializeOwned, Serialize};

use crate::control::{normalize_client, normalize_server, ClientMsg, ServerMsg};
use crate::ProtoError;

/// A full room is 32 names of 128 bytes, plus member fields and 16 room names.
pub const MAX_FRAME: usize = 16384;
/// Control wire version. Matches [`crate::PROTOCOL_VERSION`]; app/release
/// version strings are never compared on the wire.
const CONTROL_VERSION: u8 = 2;
const _: () = assert!(CONTROL_VERSION as u16 == crate::PROTOCOL_VERSION);
/// A refusal is written the way the first version wrote it and read from any
/// version. Otherwise "you need another version" is the message that cannot be
/// read by the person who needs it.
const REFUSAL_VERSION: u8 = 1;

pub fn encode_client(msg: &ClientMsg) -> Result<Vec<u8>, ProtoError> {
    encode_frame(msg)
}

pub fn encode_server(msg: &ServerMsg) -> Result<Vec<u8>, ProtoError> {
    let mut frame = encode_frame(msg)?;
    if matches!(msg, ServerMsg::Reject { .. }) {
        frame[4] = REFUSAL_VERSION;
    }
    Ok(frame)
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClientFrame {
    Message(ClientMsg),
    /// The bytes were a whole frame. The server should skip them and refuse
    /// the request. Closing the connection here drops the call.
    Refused,
}

/// Like [`decode_client_frame`], but a name or chat line the server will not
/// keep is [`ClientFrame::Refused`] instead of a hard error.
pub fn take_client_frame(buf: &[u8]) -> Result<Option<(ClientFrame, usize)>, ProtoError> {
    match decode_frame(buf)? {
        Some((msg, n)) => match normalize_client(msg) {
            Ok(msg) => Ok(Some((ClientFrame::Message(msg), n))),
            Err(ProtoError::Invalid) => Ok(Some((ClientFrame::Refused, n))),
            Err(err) => Err(err),
        },
        None => Ok(None),
    }
}

pub fn decode_client_frame(buf: &[u8]) -> Result<Option<(ClientMsg, usize)>, ProtoError> {
    match take_client_frame(buf)? {
        Some((ClientFrame::Message(msg), n)) => Ok(Some((msg, n))),
        Some((ClientFrame::Refused, _)) => Err(ProtoError::Invalid),
        None => Ok(None),
    }
}

pub fn decode_server_frame(buf: &[u8]) -> Result<Option<(ServerMsg, usize)>, ProtoError> {
    match decode_frame(buf) {
        Ok(Some((msg, n))) => Ok(Some((normalize_server(msg)?, n))),
        Ok(None) => Ok(None),
        Err(ProtoError::Version) => match decode_body(buf) {
            Ok((msg @ ServerMsg::Reject { .. }, n)) => Ok(Some((normalize_server(msg)?, n))),
            _ => Err(ProtoError::Version),
        },
        Err(err) => Err(err),
    }
}

fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtoError> {
    let body = postcard::to_allocvec(msg).map_err(|_| ProtoError::Codec)?;
    let len = 1 + body.len();
    if len > MAX_FRAME {
        return Err(ProtoError::TooLarge);
    }
    let mut out = Vec::with_capacity(4 + len);
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.push(CONTROL_VERSION);
    out.extend_from_slice(&body);
    Ok(out)
}

fn decode_frame<T: DeserializeOwned>(buf: &[u8]) -> Result<Option<(T, usize)>, ProtoError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
    if len > MAX_FRAME || len == 0 {
        return Err(ProtoError::TooLarge);
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    if buf[4] != CONTROL_VERSION {
        return Err(ProtoError::Version);
    }
    decode_body(buf).map(Some)
}

/// The whole frame is known to be in `buf`.
fn decode_body<T: DeserializeOwned>(buf: &[u8]) -> Result<(T, usize), ProtoError> {
    let end = 4 + u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
    let msg = postcard::from_bytes(&buf[5..end]).map_err(|_| ProtoError::Codec)?;
    Ok((msg, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{ClientMsg, ServerMsg};

    #[test]
    fn control_version_matches_protocol_version() {
        assert_eq!(u16::from(CONTROL_VERSION), crate::PROTOCOL_VERSION);
        assert_eq!(REFUSAL_VERSION, 1);
    }

    /// Every decoder takes bytes from a stranger. It may refuse them, and it
    /// may not panic or claim more bytes than there are.
    #[test]
    fn broken_bytes_are_refused_without_a_panic() {
        let mut dice = 0x9E37_79B9_7F4A_7C15u64;
        let mut roll = move || {
            dice ^= dice << 13;
            dice ^= dice >> 7;
            dice ^= dice << 17;
            dice as usize
        };
        let real = [
            encode_client(&ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [7; 32],
                resume: [9; 32],
            }),
            encode_client(&ClientMsg::Chat { text: "hi".into() }),
            encode_server(&ServerMsg::Joined {
                channel: "Lobby".into(),
                members: Vec::new(),
                rooms: vec!["Lobby".into()],
            }),
            crate::encode_tagged(crate::TCP_VOICE, &[2; 40]),
        ]
        .map(Result::unwrap);
        for round in 0..50_000 {
            let mut bytes = if round % 3 == 0 {
                (0..roll() % 200).map(|_| roll() as u8).collect()
            } else {
                real[round % real.len()].clone()
            };
            for _ in 0..roll() % 4 {
                if !bytes.is_empty() {
                    let at = roll() % bytes.len();
                    bytes[at] = roll() as u8;
                }
            }
            bytes.truncate(bytes.len() - roll() % (bytes.len() / 4 + 1));
            if let Ok(Some((_, used))) = take_client_frame(&bytes) {
                assert!(used <= bytes.len());
            }
            if let Ok(Some((_, used))) = decode_server_frame(&bytes) {
                assert!(used <= bytes.len());
            }
            if let Ok(Some((_, _, used))) = crate::decode_tagged(&bytes) {
                assert!(used <= bytes.len());
            }
            let _ = crate::decode_voice(&bytes);
            let _ = crate::decode_probe(&bytes);
            let _ = crate::parse_invite(&String::from_utf8_lossy(&bytes));
        }
    }

    #[test]
    fn a_refusal_is_read_across_versions_and_nothing_else_is() {
        let refusal = ServerMsg::Reject {
            reason: "another version".into(),
        };
        let mut frame = encode_server(&refusal).unwrap();
        assert_eq!(frame[4], 1, "what the first clients can read");
        for version in [1, CONTROL_VERSION, 9] {
            frame[4] = version;
            assert_eq!(decode_server_frame(&frame).unwrap().unwrap().0, refusal);
        }
        let mut other = encode_server(&ServerMsg::Pong { token: 1 }).unwrap();
        other[4] = 1;
        assert_eq!(
            decode_server_frame(&other).unwrap_err(),
            ProtoError::Version
        );
    }

    #[test]
    fn a_full_roster_fits_in_one_frame() {
        use crate::control::{Member, ServerMsg};
        let name = "名".repeat(32);
        let members = (0..32)
            .map(|id| Member {
                user_id: id,
                name: name.clone(),
                muted: id % 2 == 0,
                card: id as u64 + 1,
            })
            .collect();
        let rooms = (0..16).map(|n| format!("房间{n}")).collect();
        let msg = ServerMsg::Joined {
            channel: "大厅".into(),
            members,
            rooms,
        };
        let frame = encode_server(&msg).expect("full roster");
        let (back, n) = decode_server_frame(&frame).unwrap().unwrap();
        assert_eq!(n, frame.len());
        assert_eq!(back, msg);
    }

    #[test]
    fn one_frame_roundtrips() {
        let frame = encode_client(&ClientMsg::Leave).unwrap();
        let (msg, n) = decode_client_frame(&frame).unwrap().unwrap();
        assert_eq!(n, frame.len());
        assert_eq!(msg, ClientMsg::Leave);
    }

    #[test]
    fn two_frames_in_one_buffer() {
        let hello = encode_client(&ClientMsg::Hello {
            name: "Mara".into(),
            card: 4,
            pass: [3; 32],
            resume: [0; 32],
        })
        .unwrap();
        let join = encode_client(&ClientMsg::Join {
            channel: "Lobby".into(),
        })
        .unwrap();
        let mut buf = hello.clone();
        buf.extend_from_slice(&join);

        let (first, n) = decode_client_frame(&buf).unwrap().unwrap();
        assert_eq!(
            first,
            ClientMsg::Hello {
                name: "Mara".into(),
                card: 4,
                pass: [3; 32],
                resume: [0; 32],
            }
        );
        let (second, m) = decode_client_frame(&buf[n..]).unwrap().unwrap();
        assert_eq!(
            second,
            ClientMsg::Join {
                channel: "Lobby".into()
            }
        );
        assert_eq!(n + m, buf.len());
    }

    #[test]
    fn partial_frame_waits() {
        let frame = encode_client(&ClientMsg::Leave).unwrap();
        assert!(decode_client_frame(&frame[..3]).unwrap().is_none());
        assert!(decode_client_frame(&frame[..frame.len() - 1])
            .unwrap()
            .is_none());
    }

    #[test]
    fn huge_length_is_rejected_without_the_body() {
        let mut buf = (1_000_000u32).to_le_bytes().to_vec();
        buf.push(CONTROL_VERSION);
        assert_eq!(decode_client_frame(&buf).unwrap_err(), ProtoError::TooLarge);
    }

    #[test]
    fn bad_version_and_garbage_are_rejected() {
        let mut frame = encode_client(&ClientMsg::Leave).unwrap();
        frame[4] = 9;
        assert_eq!(
            decode_client_frame(&frame).unwrap_err(),
            ProtoError::Version
        );

        let garbage = [4, 0, 0, 0, CONTROL_VERSION, 0xff, 0xff, 0xff];
        assert_eq!(
            decode_client_frame(&garbage).unwrap_err(),
            ProtoError::Codec
        );
    }

    #[test]
    fn hello_on_the_wire_trims_the_name() {
        let frame = encode_client(&ClientMsg::Hello {
            name: "  Ravi ".into(),
            card: 9,
            pass: [3; 32],
            resume: [0; 32],
        })
        .unwrap();
        let (msg, _) = decode_client_frame(&frame).unwrap().unwrap();
        assert_eq!(
            msg,
            ClientMsg::Hello {
                name: "Ravi".into(),
                card: 9,
                pass: [3; 32],
                resume: [0; 32],
            }
        );
    }

    #[test]
    fn invalid_name_fails_after_a_well_formed_frame() {
        let frame = encode_client(&ClientMsg::Hello {
            name: " \n ".into(),
            card: 9,
            pass: [3; 32],
            resume: [0; 32],
        })
        .unwrap();
        assert_eq!(
            decode_client_frame(&frame).unwrap_err(),
            ProtoError::Invalid
        );
        match take_client_frame(&frame).unwrap().unwrap() {
            (ClientFrame::Refused, n) => assert_eq!(n, frame.len()),
            other => panic!("expected a skippable frame, got {other:?}"),
        }
    }

    #[test]
    fn a_refused_chat_does_not_eat_the_next_frame() {
        let bad = encode_client(&ClientMsg::Chat { text: "   ".into() }).unwrap();
        let good = encode_client(&ClientMsg::Chat { text: "hey".into() }).unwrap();
        let mut buf = bad.clone();
        buf.extend_from_slice(&good);
        let (frame, n) = take_client_frame(&buf).unwrap().unwrap();
        assert_eq!(frame, ClientFrame::Refused);
        assert_eq!(n, bad.len());
        let (msg, m) = decode_client_frame(&buf[n..]).unwrap().unwrap();
        assert_eq!(msg, ClientMsg::Chat { text: "hey".into() });
        assert_eq!(n + m, buf.len());
    }
}
