//! Voice, one step at a time and then all of it.
//!
//! The speech here is synthetic: a buzzing throat, moving vowels, hissing
//! consonants and pauses. It is the same on every run, and the noise remover
//! and the voice detector both take it for a person.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ryme_proto::{decode_voice, VOICE_EARLY, VOICE_LAST};

#[path = "../crates/ryme-server/src/path.rs"]
mod path;

use crate::dsp::{peak, rms, FRAME, RATE};
use crate::mic::{How, Mic};
use crate::playout::{Mix, Playout, Speakers, PACKET};

pub struct Dice(pub u64);

impl Dice {
    pub fn roll(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// A voice at about -20 dBFS. Phrases of 1.6 s with 0.8 s between them,
/// starting after 0.4 s. End a recording in a pause, such as 7.55 or 19.55 s.
pub fn speech(seconds: f64, pitch: f64) -> Vec<f32> {
    const VOWELS: [[f64; 3]; 5] = [
        [730.0, 1090.0, 2440.0],
        [270.0, 2290.0, 3010.0],
        [570.0, 840.0, 2410.0],
        [530.0, 1840.0, 2480.0],
        [300.0, 870.0, 2240.0],
    ];
    let rate = f64::from(RATE);
    let mut dice = Dice(77);
    let mut phase = 0.0f64;
    let mut state = [[0.0f64; 2]; 3];
    let mut hiss = 0.0f64;
    let mut out = Vec::new();
    for n in 0..(seconds * rate) as usize {
        let t = n as f64 / rate;
        let place = (t - 0.4).rem_euclid(2.4);
        let on = t >= 0.4 && place < 1.6;
        let part = place / 0.2;
        let (syllable, inside) = (part as usize, part.fract());
        let from = VOWELS[(syllable * 2) % 5];
        let to = VOWELS[(syllable * 2 + 1) % 5];
        let hz = pitch * (1.0 + 0.12 * (t * 5.0).sin() - 0.08 * place);
        phase += hz / rate;
        let pulse = if phase >= 1.0 {
            phase -= 1.0;
            1.0
        } else {
            0.0
        };
        let noise = dice.roll() * 2.0 - 1.0;
        let consonant = inside < 0.25;
        let source = if !on || consonant {
            0.0
        } else {
            pulse * 8.0 + noise * 0.02
        };
        let mut sum = 0.0;
        for (k, state) in state.iter_mut().enumerate() {
            let formant = from[k] + (to[k] - from[k]) * inside;
            let r = (-std::f64::consts::PI * (60.0 + 30.0 * k as f64) / rate).exp();
            let w = std::f64::consts::TAU * formant / rate;
            let y = source * (1.0 - r) + 2.0 * r * w.cos() * state[0] - r * r * state[1];
            *state = [y, state[0]];
            sum += y * [1.0, 0.6, 0.3][k];
        }
        let high = noise - hiss;
        hiss = noise;
        let swell = (inside * std::f64::consts::PI).sin();
        let s = if on && consonant {
            high * 0.03 * (inside * 4.0 * std::f64::consts::PI).sin()
        } else {
            0.0
        };
        out.push((sum * (0.4 + 0.6 * swell) + s) as f32);
    }
    let level = rms(&out);
    for sample in &mut out {
        *sample *= 0.08 / level;
    }
    out
}

pub const OPEN: How = How {
    open: true,
    held: false,
    clean: true,
    keep: 1.0,
};

fn frames(pcm: &[f32]) -> impl Iterator<Item = [f32; FRAME]> + '_ {
    pcm.as_chunks::<FRAME>().0.iter().copied()
}

/// Packets, each with the frame it was sent in.
fn sent(pcm: &[f32], how: impl Fn(usize) -> How) -> Vec<(usize, Vec<u8>)> {
    let mut mic = Mic::new().unwrap();
    let mut out = Vec::new();
    for (n, frame) in frames(pcm).enumerate() {
        mic.frame(&frame, how(n), |packet| out.push((n, packet)));
    }
    out
}

fn scaled(pcm: &[f32], by: f32) -> Vec<f32> {
    pcm.iter().map(|sample| sample * by).collect()
}

fn heard_plain(packets: &[(usize, Vec<u8>)]) -> Vec<f32> {
    let mut decoder = magnum_opus::Decoder::new(RATE, magnum_opus::Channels::Mono).unwrap();
    let mut out = Vec::new();
    for (_, packet) in packets {
        let mut pcm = [0.0; PACKET];
        decoder
            .decode_float(&decode_voice(packet).unwrap().payload, &mut pcm, false)
            .unwrap();
        out.extend_from_slice(&pcm);
    }
    out
}

/// Loudness of the vowels: the level only the loudest fifth of frames exceed.
fn vowels(pcm: &[f32]) -> f32 {
    let mut levels: Vec<f32> = pcm.chunks(FRAME).map(rms).collect();
    levels.sort_by(f32::total_cmp);
    levels[levels.len() * 4 / 5]
}

#[test]
fn a_speaker_is_heard_again_after_the_output_was_away() {
    // The talk key is held, so the talker never pauses and nothing resets playback.
    let held = How { held: true, ..OPEN };
    let packets = sent(&speech(19.2, 140.0), |_| held);
    let begin = Instant::now();
    let mut playout = Playout::new(begin).unwrap();
    let mut next = 0usize;
    let play = |playout: &mut Playout, next: &mut usize, until: u64, from: u64| {
        let mut loud = 0.0f32;
        for n in from..until {
            let now = begin + Duration::from_millis(n * 10);
            while *next < packets.len() && packets[*next].0 as u64 <= n {
                playout.push(now, decode_voice(&packets[*next].1).unwrap());
                *next += 1;
            }
            let mut out = [0.0; FRAME];
            playout.pull(now, &mut out);
            if n + 20 > until {
                loud = loud.max(rms(&out));
            }
        }
        loud
    };
    // Two packets make 20 ms, and the sender counts frames of 10 ms.
    let before = play(&mut playout, &mut next, 150, 0);
    // The speakers ask for nothing for three seconds, and the talker does not pause.
    for n in 150..450u64 {
        let now = begin + Duration::from_millis(n * 10);
        while next < packets.len() && packets[next].0 as u64 <= n {
            playout.push(now, decode_voice(&packets[next].1).unwrap());
            next += 1;
        }
    }
    let after = play(&mut playout, &mut next, 600, 450);
    assert!(before > 0.02, "nothing was heard before: {before}");
    assert!(after > before * 0.3, "{before} became {after}");
}

// The sending side.

#[test]
fn speech_is_sent_whole_and_the_pauses_are_not() {
    let pcm = speech(12.4, 120.0);
    let packets = sent(&pcm, |_| OPEN);
    let mut covered = vec![false; pcm.len() / FRAME + 4];
    for (_, packet) in &packets {
        let at = decode_voice(packet).unwrap().timestamp as usize / FRAME;
        covered[at] = true;
        covered[at + 1] = true;
    }
    // Phrases start at 0.4 s and every 2.4 s.
    for phrase in 0..5 {
        let start = 40 + phrase * 240;
        let missed = (start..start + 160).filter(|n| !covered[*n]).count();
        assert!(missed <= 2, "phrase {phrase} lost {missed} frames");
        // Hangover keeps the end of the sentence. The rest of the pause stays here.
        let idle = (start + 234..start + 240).filter(|n| covered[*n]).count();
        assert_eq!(idle, 0, "phrase {phrase} sent its pause");
    }
}

#[test]
fn each_phrase_says_where_it_ends_and_what_was_sent_late() {
    let packets = sent(&speech(12.4, 120.0), |_| OPEN);
    let voices: Vec<_> = packets
        .iter()
        .map(|(_, packet)| decode_voice(packet).unwrap())
        .collect();
    assert_eq!(
        voices.iter().filter(|v| v.flags & VOICE_LAST != 0).count(),
        5
    );
    assert_eq!(
        voices.iter().filter(|v| v.flags & VOICE_EARLY != 0).count(),
        5
    );
    for pair in voices.windows(2) {
        assert_eq!(pair[1].seq, pair[0].seq + 1);
        let step = pair[1].timestamp - pair[0].timestamp;
        if pair[0].flags & VOICE_LAST != 0 {
            assert!(step > 2_400, "a pause of {step} samples");
        } else {
            assert_eq!(step as usize, PACKET);
        }
    }
}

#[test]
fn quiet_and_hot_microphones_end_up_equally_loud() {
    let pcm = speech(19.2, 120.0);
    for by in [0.1, 0.3, 1.0, 3.0] {
        let packets = sent(&scaled(&pcm, by), |_| OPEN);
        let late: Vec<_> = packets.into_iter().filter(|(n, _)| *n > 1_000).collect();
        let level = vowels(&heard_plain(&late));
        assert!(
            (0.06..0.22).contains(&level),
            "at {by} the voice is {level}"
        );
    }
}

#[test]
fn room_noise_is_not_sent_and_is_removed_from_speech() {
    let mut dice = Dice(5);
    let noise: Vec<f32> = (0..RATE * 10)
        .map(|_| (dice.roll() * 2.0 - 1.0) as f32 * 0.01)
        .collect();
    let packets = sent(&noise, |_| OPEN);
    assert!(packets.len() < 15, "{} packets of noise", packets.len());

    // Held open, so the pauses can be compared.
    let voice = speech(10.0, 120.0);
    let both: Vec<f32> = voice.iter().zip(&noise).map(|(a, b)| a + b).collect();
    let held = How { held: true, ..OPEN };
    let raw = heard_plain(&sent(&both, |_| How {
        clean: false,
        ..held
    }));
    let clean = heard_plain(&sent(&both, |_| held));
    // The pause after the third phrase.
    let pause = 6 * RATE as usize + 48_000..7 * RATE as usize + 7_200;
    let (raw, clean) = (rms(&raw[pause.clone()]), rms(&clean[pause]));
    assert!(clean < raw * 0.2, "{raw} became {clean}");
}

#[test]
fn a_fan_is_turned_down_between_phrases() {
    let fan: Vec<f32> = (0..RATE * 10)
        .map(|n| {
            let t = n as f32 / RATE as f32;
            0.012 * (t * 90.0 * std::f32::consts::TAU).sin()
                + 0.006 * (t * 180.0 * std::f32::consts::TAU).sin()
        })
        .collect();
    let packets = sent(&fan, |_| OPEN);
    assert!(packets.len() < 60, "{} packets of fan", packets.len());

    let voice = speech(10.0, 120.0);
    let both: Vec<f32> = voice.iter().zip(&fan).map(|(a, b)| a + b).collect();
    let held = How { held: true, ..OPEN };
    let raw = heard_plain(&sent(&both, |_| How {
        clean: false,
        ..held
    }));
    let clean = heard_plain(&sent(&both, |_| held));
    // The pause after the third phrase, once the fan has been heard as a fan.
    let pause = 7 * RATE as usize + 9_600..7 * RATE as usize + 28_800;
    let (raw, clean) = (rms(&raw[pause.clone()]), rms(&clean[pause]));
    assert!(clean < raw * 0.5, "{raw} became {clean}");
}

#[test]
fn a_clean_voice_is_not_rewritten() {
    let voice = speech(6.0, 120.0);
    let held = How { held: true, ..OPEN };
    let plain = heard_plain(&sent(&voice, |_| How {
        clean: false,
        ..held
    }));
    let cleaned = heard_plain(&sent(&voice, |_| held));
    let n = plain.len().min(cleaned.len());
    let mut err = 0.0f32;
    let mut power = 0.0f32;
    for i in 0..n {
        let d = plain[i] - cleaned[i];
        err += d * d;
        power += plain[i] * plain[i];
    }
    assert!(
        err < power * 0.02,
        "clean speech changed by {:.1}%",
        100.0 * (err / power).sqrt()
    );
}

#[test]
fn the_talk_key_sends_everything_and_mute_sends_nothing() {
    let quiet = vec![0.0f32; RATE as usize];
    let held = sent(&quiet, |n| How {
        open: (20..60).contains(&n),
        held: true,
        ..OPEN
    });
    assert!((19..=22).contains(&held.len()), "{}", held.len());
    assert!(decode_voice(&held.last().unwrap().1).unwrap().flags & VOICE_LAST != 0);
    // Nothing from before the key went down.
    assert!(decode_voice(&held[0].1).unwrap().timestamp >= 20 * FRAME as u32);
    assert!(sent(&speech(3.0, 120.0), |_| How {
        open: false,
        ..OPEN
    })
    .is_empty());
}

// The network and the receiving side, on a pretend clock.

struct Net {
    delay: f64,
    /// Mean of an exponential extra wait, in ms.
    jitter: f64,
    loss: f64,
    /// Everything sent in this window, in ms, arrives at the end of it.
    stall: Option<(f64, f64)>,
    /// Frames the sound card takes at once.
    burst: usize,
}

const GOOD: Net = Net {
    delay: 30.0,
    jitter: 0.0,
    loss: 0.0,
    stall: None,
    burst: 1,
};

struct Heard {
    pcm: Vec<f32>,
    /// Share of 20 ms packets worth of speech that had to be filled in.
    damaged: f64,
    /// Typical and worst time from capture to playing, without the network's
    /// own delay, in ms.
    behind: (f64, f64),
}

/// Play what a microphone sent through a network.
fn listen(input: &[f32], packets: &[(usize, Vec<u8>)], net: &Net) -> Heard {
    let begin = Instant::now();
    let at = |ms: f64| begin + Duration::from_secs_f64(ms / 1000.0);
    let mut dice = Dice(99);
    let mut arriving: Vec<(f64, &Vec<u8>)> = Vec::new();
    for (frame, packet) in packets {
        let sent = (frame + 1) as f64 * 10.0;
        let wait = -net.jitter * (1.0 - dice.roll()).ln();
        if dice.roll() < net.loss {
            continue;
        }
        let mut arrives = sent + net.delay + wait;
        if let Some((from, to)) = net.stall {
            if (from..to).contains(&arrives) {
                arrives = to;
            }
        }
        arriving.push((arrives, packet));
    }
    arriving.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut arriving = arriving.into_iter().peekable();
    let mut playout = Playout::new(begin).unwrap();
    let mut out = Vec::new();
    let total = input.len() / FRAME + 60;
    for frame in 0..total {
        let now = (frame / net.burst * net.burst) as f64 * 10.0;
        while let Some((when, packet)) = arriving.next_if(|(when, _)| *when <= now) {
            playout.push(at(when), decode_voice(packet).unwrap());
        }
        let mut pcm = [0.0; FRAME];
        playout.pull(at(now), &mut pcm);
        out.extend_from_slice(&pcm);
    }
    Heard {
        damaged: playout.concealed as f64 / packets.len() as f64,
        behind: behind(input, &out, net.delay),
        pcm: out,
    }
}

/// Find each syllable of the input in the output.
fn behind(input: &[f32], out: &[f32], delay: f64) -> (f64, f64) {
    let thin = |pcm: &[f32]| -> Vec<f32> {
        pcm.as_chunks::<8>()
            .0
            .iter()
            .map(|part| part.iter().sum())
            .collect()
    };
    let (input, out) = (thin(input), thin(out));
    // Six samples to the millisecond.
    let mut lags = Vec::new();
    for start in (0..input.len().saturating_sub(1_200)).step_by(1_200) {
        let piece = &input[start..start + 480];
        let power: f32 = piece.iter().map(|x| x * x).sum();
        if power < 1.0 {
            continue;
        }
        let mut best = (0.0f32, 0);
        for lag in 0..4_200 {
            let Some(there) = out.get(start + lag..start + lag + 480) else {
                break;
            };
            let (mut cross, mut other) = (0.0f32, 1e-6f32);
            for (a, b) in piece.iter().zip(there) {
                cross += a * b;
                other += b * b;
            }
            let alike = cross / (power * other).sqrt();
            if alike > best.0 {
                best = (alike, lag);
            }
        }
        if best.0 > 0.7 {
            lags.push(best.1 as f64 / 6.0 - delay);
        }
    }
    lags.sort_by(f64::total_cmp);
    assert!(lags.len() > 5, "only {} syllables were found", lags.len());
    (lags[lags.len() / 2], lags[lags.len() - 1])
}

/// The largest step between two samples, compared with speech itself.
fn clicks(pcm: &[f32]) -> f32 {
    pcm.windows(2)
        .fold(0.0f32, |most, pair| most.max((pair[1] - pair[0]).abs()))
}

#[test]
fn a_path_that_gets_faster_does_not_stay_late() {
    let held = How { held: true, ..OPEN };
    let pcm = speech(12.0, 120.0);
    let packets = sent(&pcm, |_| held);
    let begin = Instant::now();
    let mut playout = Playout::new(begin).unwrap();
    let mut next = 0usize;
    let mut out = Vec::new();
    // Four seconds late, then the path is fast again.
    for n in 0..900u64 {
        let now = begin + Duration::from_millis(n * 10);
        let delay = if n < 400 { 150 } else { 20 };
        while next < packets.len() {
            let sent = packets[next].0 as u64 * 10 + 10;
            if sent + delay > n * 10 {
                break;
            }
            let arrived = begin + Duration::from_millis(sent + delay);
            playout.push(arrived, decode_voice(&packets[next].1).unwrap());
            next += 1;
        }
        let mut frame = [0.0; FRAME];
        playout.pull(now, &mut frame);
        out.extend_from_slice(&frame);
    }
    // Two seconds after the path recovered, the old delay must be gone.
    let tail = 6 * RATE as usize;
    let late = behind(&pcm[tail..], &out[tail..], 0.0);
    println!("faster path: {late:?}");
    assert!(late.0 < 90.0, "still {late:?} after the path got faster");
}

#[test]
fn a_good_network_adds_nothing_but_the_packet_and_the_cushion() {
    // Ends in the pause, after the hangover and before the next sentence.
    let pcm = speech(19.55, 120.0);
    let packets = sent(&pcm, |_| OPEN);
    let heard = listen(&pcm, &packets, &GOOD);
    println!("good: {:?} {:.2}%", heard.behind, heard.damaged * 100.0);
    assert_eq!(heard.damaged, 0.0);
    assert!(heard.behind.0 < 75.0, "{:?}", heard.behind);
}

#[test]
fn a_rough_network_is_covered_without_falling_behind() {
    let pcm = speech(60.0, 120.0);
    let packets = sent(&pcm, |_| OPEN);
    for (name, jitter, loss, burst, most, slowest) in [
        ("wifi", 5.0, 0.0, 1, 0.02, 95.0),
        ("wifi, slow sound card", 5.0, 0.0, 4, 0.03, 130.0),
        ("busy wifi", 10.0, 0.01, 1, 0.04, 120.0),
        ("mobile", 20.0, 0.01, 2, 0.05, 170.0),
    ] {
        let net = Net {
            jitter,
            loss,
            burst,
            ..GOOD
        };
        let heard = listen(&pcm, &packets, &net);
        println!(
            "{name}: behind {:?} damaged {:.2}%",
            heard.behind,
            heard.damaged * 100.0
        );
        assert!(
            heard.damaged < most,
            "{name}: {:.1}% damaged",
            heard.damaged * 100.0
        );
        assert!(heard.behind.0 < slowest, "{name}: {:?}", heard.behind);
    }
}

#[test]
fn a_stall_is_caught_up_with_and_does_not_click() {
    let pcm = speech(19.55, 120.0);
    let packets = sent(&pcm, |_| OPEN);
    let calm = listen(&pcm, &packets, &GOOD);
    for long in [150.0, 400.0, 900.0] {
        let net = Net {
            stall: Some((5_600.0, 5_600.0 + long)),
            ..GOOD
        };
        let heard = listen(&pcm, &packets, &net);
        // Two phrases later nothing is left of it.
        let tail = 480_000;
        let late = behind(&pcm[tail..], &heard.pcm[tail..], GOOD.delay);
        println!("stall {long}: {late:?}");
        assert!(late.0 < calm.behind.0 + 25.0, "{long} ms left {late:?}");
        assert!(
            clicks(&heard.pcm) < clicks(&calm.pcm) * 1.5,
            "{long} ms clicked"
        );
    }
}

#[test]
fn losing_the_end_of_a_phrase_does_not_disturb_the_next_one() {
    let pcm = speech(12.4, 120.0);
    let packets: Vec<_> = sent(&pcm, |_| OPEN)
        .into_iter()
        .filter(|(_, packet)| decode_voice(packet).unwrap().flags & VOICE_LAST == 0)
        .collect();
    let heard = listen(&pcm, &packets, &GOOD);
    // A few milliseconds of fill after each of five phrases, then silence.
    assert!(heard.damaged < 0.08, "{}", heard.damaged);
    assert!(heard.behind.1 < 90.0, "{:?}", heard.behind);
}

#[test]
fn packets_out_of_order_and_twice_are_played_once_in_order() {
    let pcm = speech(7.55, 120.0);
    let packets = sent(&pcm, |_| OPEN);
    let mut mixed = Vec::new();
    for pair in packets.chunks(2) {
        // Sent together and swapped, as two routes would do.
        let when = pair.last().unwrap().0;
        for (_, packet) in pair.iter().rev() {
            mixed.push((when, packet.clone()));
            mixed.push((when, packet.clone()));
        }
    }
    let heard = listen(&pcm, &mixed, &GOOD);
    assert!(heard.damaged < 0.03, "{}", heard.damaged);
}

#[test]
fn counters_that_wrap_are_only_counters() {
    let pcm = speech(7.55, 120.0);
    let packets: Vec<_> = sent(&pcm, |_| OPEN)
        .into_iter()
        .map(|(n, packet)| {
            let mut voice = decode_voice(&packet).unwrap();
            voice.seq = voice.seq.wrapping_sub(40);
            voice.timestamp = voice.timestamp.wrapping_sub(70_000);
            (n, ryme_proto::encode_voice(&voice).unwrap())
        })
        .collect();
    assert_eq!(listen(&pcm, &packets, &GOOD).damaged, 0.0);
}

#[test]
fn several_people_are_mixed_without_breaking_up() {
    let voices: Vec<_> = [95.0, 120.0, 180.0, 220.0]
        .iter()
        .map(|pitch| sent(&speech(7.2, *pitch), |_| OPEN))
        .collect();
    let begin = Instant::now();
    let mut speakers = Speakers::new();
    let levels = HashMap::from([(
        3,
        Mix {
            gain: 1.0,
            quiet: true,
        },
    )]);
    let mut loudest = 0.0f32;
    let mut most = 0;
    for frame in 0..800usize {
        let now = begin + Duration::from_millis(frame as u64 * 10);
        for (id, packets) in voices.iter().enumerate() {
            for (_, packet) in packets.iter().filter(|(n, _)| *n == frame) {
                let mut packet = packet.clone();
                ryme_proto::stamp_speaker(&mut packet, id as u32).unwrap();
                speakers.push(now, &packet);
            }
        }
        let mut out = [0.0; FRAME];
        let mut on = 0;
        speakers.mix(now, &levels, &mut out, |_, talking| {
            on += usize::from(talking)
        });
        most = most.max(on);
        loudest = loudest.max(peak(&out));
    }
    assert_eq!(most, 4, "a person turned down is still shown talking");
    assert!(loudest > 0.2 && loudest <= 0.91, "{loudest}");
}

// Everything: microphone, client, network, server, network, client, speakers.

/// Two people talk in real time over a path that loses packets both ways. What
/// the listener's speakers play is compared with what was said.
#[test]
fn a_call_over_a_bad_network_sounds_like_the_person_talking() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (server, far) = rt.block_on(async {
        let server = ryme_server::Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], server.port()));
        let bad = path::relay(
            addr,
            path::Path {
                delay: Duration::from_millis(25),
                jitter: Duration::from_millis(8),
                loss: 0.02,
            },
        )
        .await;
        let far = server.invite_on("127.0.0.1", bad.port());
        (server, far)
    });
    rt.spawn(async move { server.serve().await });
    let join = |name: &'static str, id: u64| {
        rt.block_on(async {
            for _ in 0..5 {
                if let Ok(live) = ryme_server::connect(&far, name, id, [0; 32]).await {
                    return live;
                }
            }
            panic!("{name} could not join");
        })
    };
    let ear = join("Ear", 1);
    let mouth = join("Mouth", 2);
    assert!(!ear.tcp && !mouth.tcp);

    let pcm = speech(12.4, 120.0);
    let begin = Instant::now();
    let voice = mouth.voice.clone();
    let said = pcm.clone();
    let talk = std::thread::spawn(move || {
        let mut mic = Mic::new().unwrap();
        for (n, frame) in frames(&said).enumerate() {
            // A frame exists once all of it was captured.
            let ready = begin + Duration::from_millis(n as u64 * 10 + 10);
            std::thread::sleep(ready.saturating_duration_since(Instant::now()));
            mic.frame(&frame, OPEN, |packet| voice.send(packet));
        }
    });
    let mut speakers = Speakers::new();
    let mut out = Vec::new();
    // From the first sample of a packet being said to the packet arriving.
    let mut trips = Vec::new();
    // A loaded machine wakes this loop late. That stall is not the call.
    let mut stall = 0.0f64;
    for n in 0..1_290u64 {
        let due = begin + Duration::from_millis(n * 10);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        stall = stall.max(Instant::now().saturating_duration_since(due).as_secs_f64() * 1000.0);
        while let Some((arrived, packet)) = ear.voice.try_recv() {
            let said = decode_voice(&packet).unwrap().timestamp as f64 / 48.0;
            trips.push((arrived - begin).as_secs_f64() * 1000.0 - said);
            speakers.push(arrived, &packet);
        }
        let mut mix = [0.0; FRAME];
        speakers.mix(Instant::now(), &HashMap::new(), &mut mix, |_, _| {});
        out.extend_from_slice(&mix);
    }
    talk.join().unwrap();
    // Nothing can be played before it arrives. A slow test machine makes packets
    // arrive late, so what counts is how long they are held after that.
    trips.sort_by(f64::total_cmp);
    let slow = trips[trips.len() * 98 / 100];
    let slowest = trips[trips.len() - 1];
    let (typical, worst) = behind(&pcm, &out, 0.0);
    let (filled, late) = speakers.health();
    println!(
        "call: {typical:.0} ms from mouth to ear, at worst {worst:.0} ms, packets took {:.0} to {slow:.0} ms and once {slowest:.0} ms, {filled} filled, {late} late, loop woke {stall:.0} ms late",
        trips[0]
    );
    assert!(
        typical < slow + 50.0 + stall,
        "{typical:.0} ms, but packets took {slow:.0} ms"
    );
    assert!(
        worst < slowest + 100.0 + stall,
        "{worst:.0} ms at worst, but no packet took over {slowest:.0} ms"
    );
    // About 420 packets were sent and 17 were lost on the way.
    assert!(filled < 30, "{filled} gaps were guessed");
    let (level, was) = (vowels(&out), vowels(&pcm));
    assert!(
        level > was * 0.7 && level < was * 2.5,
        "{was} became {level}"
    );
}

/// The real sound card, with nobody in the room. Set RYME_SOUND=1 on a machine
/// that has one.
#[test]
fn the_sound_card_is_fed_without_running_short() {
    if std::env::var("RYME_SOUND").is_err() {
        return;
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let live = rt.block_on(async {
        let server = ryme_server::Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let invite = server.invite("127.0.0.1");
        tokio::spawn(async move { server.serve().await });
        ryme_server::connect(&invite, "Me", 1, [0; 32])
            .await
            .unwrap()
    });
    let (speaking, _hear) = tokio::sync::mpsc::unbounded_channel();
    let gate = crate::ear::Gate {
        muted: true,
        deaf: false,
        ptt: false,
        denoise: true,
        speakerphone: false,
    };
    let ear = crate::ear::open(live.voice, live.me, speaking, gate, "default", "default");
    assert!(ear.mic && ear.speakers);
    std::thread::sleep(Duration::from_millis(500));
    let before = crate::ear::shorts();
    std::thread::sleep(Duration::from_secs(8));
    let short = crate::ear::shorts() - before;
    println!("the sound card ran short {short} times in 8 s");
    assert!(short <= 1);
}
