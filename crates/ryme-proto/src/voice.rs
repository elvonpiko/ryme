use crate::ProtoError;

/// Voice wire version. Matches [`crate::PROTOCOL_VERSION`]; app/release
/// version strings are never compared on the wire.
pub const VOICE_VERSION: u8 = 2;
const _: () = assert!(VOICE_VERSION as u16 == crate::PROTOCOL_VERSION);
/// version, speaker, sequence, timestamp, flags.
pub const VOICE_HEADER: usize = 14;
pub const MAX_VOICE_PAYLOAD: usize = 1000;
/// Reserved. Set when the Opus bytes are encrypted for the room, not the server.
pub const VOICE_ENCRYPTED: u8 = 0b0000_0001;
/// The talker stopped after this packet. Without it a pause looks like loss.
pub const VOICE_LAST: u8 = 0b0000_0010;
/// Speech from just before the talker was noticed, so it was sent late on
/// purpose. Its arrival says nothing about the network.
pub const VOICE_EARLY: u8 = 0b0000_0100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoicePacket {
    pub speaker: u32,
    /// Counts packets sent. A hole in it is a lost packet.
    pub seq: u32,
    /// When the first sample was captured, in samples at 48 kHz. It keeps
    /// running while nobody talks.
    pub timestamp: u32,
    pub flags: u8,
    pub payload: Vec<u8>,
}

pub fn encode_voice(packet: &VoicePacket) -> Result<Vec<u8>, ProtoError> {
    if packet.payload.len() > MAX_VOICE_PAYLOAD {
        return Err(ProtoError::TooLarge);
    }
    let mut out = Vec::with_capacity(VOICE_HEADER + packet.payload.len());
    out.push(VOICE_VERSION);
    out.extend_from_slice(&packet.speaker.to_le_bytes());
    out.extend_from_slice(&packet.seq.to_le_bytes());
    out.extend_from_slice(&packet.timestamp.to_le_bytes());
    out.push(packet.flags);
    out.extend_from_slice(&packet.payload);
    Ok(out)
}

/// A path probe. It is not Opus and must not be decoded or forwarded.
pub const PROBE_MAGIC: &[u8] = b"RYMEPRB1";

pub fn encode_probe(nonce: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(PROBE_MAGIC.len() + 8);
    out.extend_from_slice(PROBE_MAGIC);
    out.extend_from_slice(&nonce.to_le_bytes());
    out
}

pub fn decode_probe(buf: &[u8]) -> Option<u64> {
    if buf.len() != PROBE_MAGIC.len() + 8 || !buf.starts_with(PROBE_MAGIC) {
        return None;
    }
    let bytes: [u8; 8] = buf[PROBE_MAGIC.len()..].try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

pub fn decode_voice(buf: &[u8]) -> Result<VoicePacket, ProtoError> {
    check_header(buf)?;
    let speaker = u32::from_le_bytes(buf[1..5].try_into().unwrap());
    let seq = u32::from_le_bytes(buf[5..9].try_into().unwrap());
    let timestamp = u32::from_le_bytes(buf[9..13].try_into().unwrap());
    Ok(VoicePacket {
        speaker,
        seq,
        timestamp,
        flags: buf[13],
        payload: buf[VOICE_HEADER..].to_vec(),
    })
}

/// The connection already knows who spoke. Overwrite whatever the client wrote.
pub fn stamp_speaker(buf: &mut [u8], speaker: u32) -> Result<(), ProtoError> {
    check_header(buf)?;
    buf[1..5].copy_from_slice(&speaker.to_le_bytes());
    Ok(())
}

/// Header-only check. Fan-out uses this so it does not copy the Opus payload.
pub fn voice_ok(buf: &[u8]) -> bool {
    check_header(buf).is_ok()
}

fn check_header(buf: &[u8]) -> Result<(), ProtoError> {
    if buf.len() < VOICE_HEADER {
        return Err(ProtoError::Truncated);
    }
    if buf[0] != VOICE_VERSION {
        return Err(ProtoError::Version);
    }
    if buf.len() - VOICE_HEADER > MAX_VOICE_PAYLOAD {
        return Err(ProtoError::TooLarge);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> VoicePacket {
        VoicePacket {
            speaker: 4,
            seq: 7,
            timestamp: 960,
            flags: 0,
            payload: vec![1, 2, 3, 4],
        }
    }

    #[test]
    fn roundtrip() {
        let packet = sample();
        let bytes = encode_voice(&packet).unwrap();
        assert_eq!(bytes.len(), VOICE_HEADER + 4);
        assert_eq!(decode_voice(&bytes).unwrap(), packet);
    }

    #[test]
    fn empty_payload_is_silence() {
        let packet = VoicePacket {
            speaker: 0,
            seq: 0,
            timestamp: 0,
            flags: 0,
            payload: vec![],
        };
        assert_eq!(
            decode_voice(&encode_voice(&packet).unwrap()).unwrap(),
            packet
        );
    }

    #[test]
    fn seq_and_timestamp_keep_high_bits() {
        let packet = VoicePacket {
            speaker: u32::MAX,
            seq: u32::MAX,
            timestamp: u32::MAX - 1,
            flags: 0xff,
            payload: vec![9],
        };
        assert_eq!(
            decode_voice(&encode_voice(&packet).unwrap()).unwrap(),
            packet
        );
    }

    #[test]
    fn short_buffer_is_truncated() {
        assert_eq!(decode_voice(&[1, 2, 3]).unwrap_err(), ProtoError::Truncated);
        assert_eq!(decode_voice(&[]).unwrap_err(), ProtoError::Truncated);
    }

    #[test]
    fn wrong_version_is_rejected() {
        let mut bytes = encode_voice(&sample()).unwrap();
        bytes[0] = VOICE_VERSION - 1;
        assert_eq!(decode_voice(&bytes).unwrap_err(), ProtoError::Version);
    }

    #[test]
    fn oversized_payload_is_rejected() {
        let packet = VoicePacket {
            speaker: 1,
            seq: 1,
            timestamp: 1,
            flags: 0,
            payload: vec![0; MAX_VOICE_PAYLOAD + 1],
        };
        assert_eq!(encode_voice(&packet).unwrap_err(), ProtoError::TooLarge);

        let mut bytes = encode_voice(&VoicePacket {
            speaker: 1,
            seq: 1,
            timestamp: 1,
            flags: 0,
            payload: vec![0; 4],
        })
        .unwrap();
        bytes.extend(std::iter::repeat_n(0, MAX_VOICE_PAYLOAD));
        assert_eq!(decode_voice(&bytes).unwrap_err(), ProtoError::TooLarge);
    }

    #[test]
    fn the_server_overwrites_a_claimed_speaker() {
        let mut bytes = encode_voice(&sample()).unwrap();
        stamp_speaker(&mut bytes, 1).unwrap();
        let heard = decode_voice(&bytes).unwrap();
        assert_eq!(heard.speaker, 1);
        assert_eq!(heard.seq, 7);
        assert_eq!(heard.payload, vec![1, 2, 3, 4]);
        assert!(stamp_speaker(&mut bytes[..4], 1).is_err());
    }
}
