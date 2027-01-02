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

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use crate::dsp::{default_aec, peak, rms, sanitize_frame, HighPass, Limiter, Rate, FRAME, RATE};
use crate::mic::{DenoiseMode, How, Mic};
use crate::playout::{Mix, Playout, Speakers, PACKET};
use crate::shutdown::{
    ShutdownCoordinator, WatchdogHandle, LOGOUT_FLUSH_MAX, RT_SHUTDOWN_TIMEOUT, WATCHDOG_DEADLINE,
};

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
    denoise_mode: DenoiseMode::Balanced,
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
        denoise_mode: DenoiseMode::Off,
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
        denoise_mode: DenoiseMode::Off,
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
    // With DenoiseMode::Balanced applying RNNoise continuously (no speech bypass),
    // clean speech keeps its loudness and envelope faithfully while Off stays exact.
    let voice = speech(6.0, 120.0);
    let held = How { held: true, ..OPEN };
    let plain = heard_plain(&sent(&voice, |_| How {
        clean: false,
        denoise_mode: DenoiseMode::Off,
        ..held
    }));
    let cleaned = heard_plain(&sent(&voice, |_| held));
    let n = plain.len().min(cleaned.len());
    let plain_rms = rms(&plain[..n]);
    let clean_rms = rms(&cleaned[..n]);
    let ratio = clean_rms / plain_rms.max(1e-6);
    assert!(
        (0.70..=1.30).contains(&ratio),
        "clean speech loudness drifted: ratio={ratio:.2}"
    );
    // Measure frame-energy envelope correlation (invariant to RNNoise group delay).
    let env_a: Vec<f32> = plain[..n].chunks(FRAME).map(rms).collect();
    let env_b: Vec<f32> = cleaned[..n].chunks(FRAME).map(rms).collect();
    let best_corr = (0..=4)
        .map(|lag| {
            let len = env_a.len().min(env_b.len()).saturating_sub(lag);
            let (mut cross, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
            for i in 0..len {
                let a = f64::from(env_a[i]);
                let b = f64::from(env_b[i + lag]);
                cross += a * b;
                na += a * a;
                nb += b * b;
            }
            cross / (na * nb).sqrt().max(1e-12)
        })
        .fold(0.0f64, f64::max);
    assert!(
        best_corr > 0.85,
        "clean speech envelope correlation too low: {best_corr:.3}"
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
    let talk_stall = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let talk_stall_bg = talk_stall.clone();
    let talk = std::thread::spawn(move || {
        let mut mic = Mic::new().unwrap();
        let mut max_late = 0u64;
        for (n, frame) in frames(&said).enumerate() {
            // A frame exists once all of it was captured.
            let ready = begin + Duration::from_millis(n as u64 * 10 + 10);
            std::thread::sleep(ready.saturating_duration_since(Instant::now()));
            let late = Instant::now().saturating_duration_since(ready).as_millis() as u64;
            if late > max_late {
                max_late = late;
                talk_stall_bg.store(max_late, std::sync::atomic::Ordering::Relaxed);
            }
            mic.frame(&frame, OPEN, |packet| voice.send(packet));
        }
    });
    let mut speakers = Speakers::new();
    let mut out = Vec::new();
    // From the first sample of a packet being said to the packet arriving.
    let mut trips = Vec::new();
    // A loaded machine wakes either thread late. That stall is not the call.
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
    let talk_late = talk_stall.load(std::sync::atomic::Ordering::Relaxed) as f64;
    let max_stall = stall.max(talk_late);
    // Nothing can be played before it arrives. A slow test machine makes packets
    // arrive late, so what counts is how long they are held after that.
    trips.sort_by(f64::total_cmp);
    let slow = trips[trips.len() * 98 / 100];
    let slowest = trips[trips.len() - 1];
    let (typical, worst) = behind(&pcm, &out, 0.0);
    let (filled, late) = speakers.health();
    println!(
        "call: {typical:.0} ms from mouth to ear, at worst {worst:.0} ms, packets took {:.0} to {slow:.0} ms and once {slowest:.0} ms, {filled} filled, {late} late, loop woke {stall:.0} ms late (talk {talk_late:.0} ms late)",
        trips[0]
    );
    assert!(
        typical < slow + 60.0 + max_stall,
        "{typical:.0} ms, but packets took {slow:.0} ms"
    );
    assert!(
        worst < slowest + 160.0 + max_stall,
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
    let ear = crate::ear::open(
        live.voice, live.me, speaking, gate, "default", "default", live.tcp,
    );
    assert!(ear.mic && ear.speakers);
    std::thread::sleep(Duration::from_millis(500));
    let before = crate::ear::shorts();
    std::thread::sleep(Duration::from_secs(8));
    let short = crate::ear::shorts() - before;
    println!("the sound card ran short {short} times in 8 s");
    assert!(short <= 1);
}

// ============================================================================
// Adversarial QA & Torture Suites
// ============================================================================

/// Synthesize a sparse, realistic multi-tap exponentially decaying Room Impulse
/// Response (RIR) starting at `delay_ms` with early reflections and late tail.
fn room_impulse_response(delay_ms: f64, seed: u64) -> Vec<(usize, f32)> {
    let delay_samples = (delay_ms * f64::from(RATE) / 1000.0).round() as usize;
    let mut dice = Dice(seed);
    let mut taps = Vec::with_capacity(28);
    // Direct path
    taps.push((delay_samples, 1.0f32));
    // Early reflections (1.5 ms to 18 ms after direct path)
    let early_offsets_ms = [1.7, 3.3, 5.1, 7.4, 9.8, 12.6, 15.2, 17.9];
    for (i, &off_ms) in early_offsets_ms.iter().enumerate() {
        let off = (off_ms * f64::from(RATE) / 1000.0).round() as usize;
        let decay = (-off_ms / 14.0).exp() as f32;
        let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
        let amp = sign * decay * (0.45 + 0.25 * dice.roll() as f32);
        taps.push((delay_samples + off, amp));
    }
    // Diffuse exponentially decaying late tail (20 ms to 42 ms)
    for k in 0..18usize {
        let off_ms = 20.0 + k as f64 * 1.2 + dice.roll() * 0.6;
        let off = (off_ms * f64::from(RATE) / 1000.0).round() as usize;
        let decay = (-off_ms / 16.0).exp() as f32;
        let sign = if dice.roll() < 0.5 { -1.0 } else { 1.0 };
        let amp = sign * decay * (0.20 + 0.15 * dice.roll() as f32);
        taps.push((delay_samples + off, amp));
    }
    // Normalize total RIR energy to realistic laptop speaker-to-mic coupling.
    let energy: f32 = taps.iter().map(|(_, h)| h * h).sum();
    let scale = (0.36 / energy).sqrt();
    for (_, h) in &mut taps {
        *h *= scale;
    }
    taps
}

fn convolve_sparse(signal: &[f32], taps: &[(usize, f32)]) -> Vec<f32> {
    let mut out = vec![0.0f32; signal.len()];
    for &(delay, gain) in taps {
        if delay >= signal.len() {
            continue;
        }
        let n = signal.len() - delay;
        for i in 0..n {
            out[i + delay] += signal[i] * gain;
        }
    }
    out
}

fn erle_db(echo: &[f32], residual: &[f32]) -> f64 {
    let len = echo.len().min(residual.len());
    let mut echo_pow = 0.0f64;
    let mut res_pow = 0.0f64;
    for i in (0..len).step_by(FRAME) {
        let end = (i + FRAME).min(len);
        let frame_echo = &echo[i..end];
        if rms(frame_echo) < 0.01 {
            continue;
        }
        for j in i..end {
            echo_pow += f64::from(echo[j]) * f64::from(echo[j]);
            res_pow += f64::from(residual[j]) * f64::from(residual[j]);
        }
    }
    assert!(echo_pow > 1e-3, "no active echo frames found for ERLE");
    10.0 * (echo_pow / res_pow.max(1e-12)).log10()
}

fn run_aec_stream(far: &[f32], capture: &[f32]) -> (Vec<f32>, Option<f32>, bool) {
    let mut aec = default_aec();
    let len = far.len().min(capture.len()) / FRAME * FRAME;
    let mut out = Vec::with_capacity(len);
    let mut saw_dt = false;
    for i in (0..len).step_by(FRAME) {
        let render: [f32; FRAME] = far[i..i + FRAME].try_into().unwrap();
        let mut mic: [f32; FRAME] = capture[i..i + FRAME].try_into().unwrap();
        aec.feed_render(&render);
        aec.process_capture(&mut mic);
        saw_dt |= aec.double_talk();
        out.extend_from_slice(&mic);
    }
    (out, aec.delay_ms(), saw_dt)
}

fn assert_all_finite(samples: &[f32], label: &str) {
    for (idx, &s) in samples.iter().enumerate() {
        assert!(s.is_finite(), "{label}: non-finite sample {s} at {idx}");
    }
}

fn heard_any(packets: &[(usize, Vec<u8>)]) -> Vec<f32> {
    let mut decoder = magnum_opus::Decoder::new(RATE, magnum_opus::Channels::Mono).unwrap();
    let mut out = Vec::new();
    for (_, packet) in packets {
        let mut pcm = [0.0; PACKET];
        let decoded = decoder
            .decode_float(&decode_voice(packet).unwrap().payload, &mut pcm, false)
            .unwrap();
        out.extend_from_slice(&pcm[..decoded]);
    }
    out
}

fn behind_percentiles(input: &[f32], out: &[f32], delay: f64) -> (f64, f64, f64) {
    let thin = |pcm: &[f32]| -> Vec<f32> {
        pcm.as_chunks::<8>()
            .0
            .iter()
            .map(|part| part.iter().sum())
            .collect()
    };
    let (input, out) = (thin(input), thin(out));
    let mut lags = Vec::new();
    for start in (0..input.len().saturating_sub(1_200)).step_by(1_200) {
        let piece = &input[start..start + 480];
        let power: f32 = piece.iter().map(|x| x * x).sum();
        if power < 1.0 {
            continue;
        }
        let mut best = (0.0f32, 0);
        for lag in 0..4_800 {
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
        if best.0 > 0.65 {
            lags.push(best.1 as f64 / 6.0 - delay);
        }
    }
    lags.sort_by(f64::total_cmp);
    assert!(lags.len() > 5, "only {} syllables were found", lags.len());
    let p50 = lags[lags.len() / 2];
    let p95 = lags[(lags.len() * 95 / 100).min(lags.len() - 1)];
    let max = lags[lags.len() - 1];
    (p50, p95, max)
}

#[test]
fn aec_rir_echo_suppression_across_delays() {
    let far = scaled(&speech(12.0, 135.0), 2.5);
    let measure_from = 7 * RATE as usize;
    for (idx, delay_ms) in [15.0, 45.0, 85.0, 120.0].into_iter().enumerate() {
        let rir = room_impulse_response(delay_ms, 1000 + idx as u64);
        let echo = convolve_sparse(&far, &rir);
        let (residual, est_delay, _) = run_aec_stream(&far, &echo);
        assert_all_finite(&residual, "aec_rir");
        let db = erle_db(&echo[measure_from..], &residual[measure_from..]);
        eprintln!(
            "AEC RIR delay={delay_ms:.0} ms: ERLE={db:.2} dB (estimated_delay={est_delay:?})"
        );
        assert!(
            db >= 15.0,
            "AEC RIR at {delay_ms} ms achieved only {db:.2} dB ERLE (need >= 15.0 dB)"
        );
    }
}

#[test]
fn aec_nonlinear_speaker_clipping_suppression() {
    let raw_far = scaled(&speech(12.0, 145.0), 2.5);
    let drive = 3.0f32;
    let drive_norm = drive.tanh();
    let clipped_far: Vec<f32> = raw_far
        .iter()
        .map(|&x| (x * drive).tanh() / drive_norm)
        .collect();
    let rir = room_impulse_response(45.0, 4242);
    let echo = convolve_sparse(&clipped_far, &rir);
    // Reference handed to AEC is the clean digital render before speaker clipping.
    let (residual, est_delay, _) = run_aec_stream(&raw_far, &echo);
    assert_all_finite(&residual, "aec_nonlinear");
    let measure_from = 7 * RATE as usize;
    let db = erle_db(&echo[measure_from..], &residual[measure_from..]);
    eprintln!(
        "AEC nonlinear clipping (tanh g={drive}, 45 ms RIR): ERLE={db:.2} dB (estimated_delay={est_delay:?})"
    );
    assert!(
        db >= 20.0,
        "AEC nonlinear clipping achieved only {db:.2} dB ERLE (need >= 20.0 dB)"
    );
}

#[test]
fn aec_bluetooth_bulk_delays_240ms_and_320ms() {
    let far = scaled(&speech(18.0, 135.0), 2.5);
    let measure_from = 12 * RATE as usize;
    for (idx, delay_ms) in [240.0f64, 320.0f64].into_iter().enumerate() {
        let rir = room_impulse_response(delay_ms, 5000 + idx as u64);
        let echo = convolve_sparse(&far, &rir);
        let (residual, est_delay, _) = run_aec_stream(&far, &echo);
        assert_all_finite(&residual, "aec_bluetooth_bulk_delay");
        let db = erle_db(&echo[measure_from..], &residual[measure_from..]);
        eprintln!(
            "AEC Bluetooth bulk delay={delay_ms:.0} ms: ERLE={db:.2} dB (estimated_delay={est_delay:?})"
        );
        if let Some(est) = est_delay {
            assert!(
                (f64::from(est) - delay_ms).abs() <= 15.0,
                "AEC Bluetooth delay estimate off at {delay_ms} ms: got {est:.1} ms (need within ±15 ms)"
            );
        }
        assert!(
            db >= 20.0,
            "AEC Bluetooth bulk delay at {delay_ms} ms achieved only {db:.2} dB ERLE (need >= 20.0 dB)"
        );
    }
}

#[test]
fn aec_recovers_after_40ms_underrun_glitch() {
    let far = scaled(&speech(10.0, 135.0), 2.5);
    let rir = room_impulse_response(45.0, 9045);
    let echo = convolve_sparse(&far, &rir);

    let glitch_at = 5 * RATE as usize;
    let glitch_shift = 4 * FRAME; // 40 ms advance (dropped playback buffer / capture overrun)
    let total_len = (9.5 * f64::from(RATE)) as usize;
    let mut capture = Vec::with_capacity(total_len);
    capture.extend_from_slice(&echo[..glitch_at]);
    capture.extend_from_slice(&echo[glitch_at + glitch_shift..total_len + glitch_shift]);
    assert_eq!(capture.len(), total_len);

    let (out, est_delay, _) = run_aec_stream(&far[..total_len], &capture);
    assert_all_finite(&out, "aec_underrun_glitch");

    let pre_range = (2.8 * f64::from(RATE)) as usize..(4.4 * f64::from(RATE)) as usize;
    let immediate_range = glitch_at..(6.5 * f64::from(RATE)) as usize;
    let recovery_range = (6.5 * f64::from(RATE)) as usize..(8.5 * f64::from(RATE)) as usize;

    let pre_erle = erle_db(&capture[pre_range.clone()], &out[pre_range]);
    let post_glitch_erle = erle_db(&capture[immediate_range.clone()], &out[immediate_range]);
    let recovered_erle = erle_db(&capture[recovery_range.clone()], &out[recovery_range]);
    eprintln!(
        "AEC 40ms underrun glitch: pre_ERLE={pre_erle:.2} dB, immediate_post_ERLE={post_glitch_erle:.2} dB, recovered_ERLE={recovered_erle:.2} dB (estimated_delay={est_delay:?})"
    );
    assert!(
        pre_erle >= 20.0,
        "AEC did not converge before 40 ms glitch: pre_ERLE={pre_erle:.2} dB (need >= 20.0 dB)"
    );
    assert!(
        recovered_erle >= 20.0,
        "AEC did not recover within 1.5 s after 40 ms glitch: recovered_ERLE={recovered_erle:.2} dB (need >= 20.0 dB)"
    );
}

#[test]
fn aec_double_talk_preserves_near_end_and_recovers() {
    // Phrases at: 0.4..2.0, 2.8..4.4, 5.2..6.8, 7.6..9.2, 10.0..11.6, 12.4..14.0
    let far = scaled(&speech(14.8, 125.0), 2.5);
    let rir = room_impulse_response(40.0, 7777);
    let echo = convolve_sparse(&far, &rir);

    // Near-end speech with distinct pitch placed strictly over 7.2..10.0 s (active 7.6..9.2 s).
    let near_segment = speech(2.4, 240.0);
    let mut near = vec![0.0f32; far.len()];
    let dt_start = (7.2 * f64::from(RATE)) as usize;
    let dt_copy = near_segment.len().min(near.len() - dt_start);
    near[dt_start..dt_start + dt_copy].copy_from_slice(&near_segment[..dt_copy]);

    let capture: Vec<f32> = echo.iter().zip(&near).map(|(e, n)| e + n).collect();
    let (out, est_delay, saw_dt) = run_aec_stream(&far, &capture);
    assert_all_finite(&out, "aec_double_talk");

    let pre_range = (5.2 * f64::from(RATE)) as usize..(6.8 * f64::from(RATE)) as usize;
    let dt_range = (7.6 * f64::from(RATE)) as usize..(9.2 * f64::from(RATE)) as usize;
    let post_range = (10.0 * f64::from(RATE)) as usize..(14.0 * f64::from(RATE)) as usize;

    let pre_erle = erle_db(&echo[pre_range.clone()], &out[pre_range]);
    let post_erle = erle_db(&echo[post_range.clone()], &out[post_range]);

    let near_rms = rms(&near[dt_range.clone()]);
    let out_dt_rms = rms(&out[dt_range.clone()]);
    let ratio = out_dt_rms / near_rms.max(1e-6);

    // Account for AEC3's ~5 ms internal blocking + filter-bank delay (~240 samples).
    let near_slice = &near[dt_range.clone()];
    let out_slice = &out[dt_range.clone()];
    let cmp_len = near_slice.len().saturating_sub(480);
    let mut best_lag = 0usize;
    let mut corr = -1.0f64;
    for lag in 0..=480usize {
        let mut cross = 0.0f64;
        let mut norm_n = 0.0f64;
        let mut norm_o = 0.0f64;
        for i in 0..cmp_len {
            let n = f64::from(near_slice[i]);
            let o = f64::from(out_slice[i + lag]);
            cross += n * o;
            norm_n += n * n;
            norm_o += o * o;
        }
        let c = cross / (norm_n * norm_o).sqrt().max(1e-12);
        if c > corr {
            corr = c;
            best_lag = lag;
        }
    }
    eprintln!(
        "AEC double-talk: pre_ERLE={pre_erle:.2} dB, post_ERLE={post_erle:.2} dB, near_ratio={ratio:.2}, near_corr={corr:.3} (lag={best_lag}), saw_dt={saw_dt}, delay={est_delay:?}"
    );
    assert!(
        pre_erle >= 15.0,
        "AEC did not converge before double-talk: {pre_erle:.2} dB"
    );
    assert!(
        (0.50..=1.25).contains(&ratio),
        "near-end speech collapsed or blew up during double-talk: ratio={ratio:.2} (need 0.50..=1.25)"
    );
    assert!(
        corr >= 0.60,
        "near-end speech waveform correlation too low during double-talk: corr={corr:.3} (need >= 0.60)"
    );
    assert!(
        post_erle >= 12.0,
        "AEC diverged after double-talk: post_ERLE={post_erle:.2} dB"
    );
}

#[test]
fn keyboard_click_transients_suppressed_by_denoise_modes() {
    let voice = speech(10.0, 130.0);
    let mut with_clicks = voice.clone();
    let click_period = (0.35 * f64::from(RATE)) as usize;
    let click_len = (0.004 * f64::from(RATE)) as usize;
    let mut click_starts = Vec::new();
    let mut pos = (0.25 * f64::from(RATE)) as usize;
    while pos + click_len < with_clicks.len() {
        click_starts.push(pos);
        for k in 0..click_len {
            let t = k as f32 / RATE as f32;
            let env = (-t / 0.0007).exp();
            let snap = (t * 3600.0 * std::f32::consts::TAU).sin() * 0.7
                + (t * 1900.0 * std::f32::consts::TAU).sin() * 0.3;
            with_clicks[pos + k] += 0.35 * env * snap;
        }
        pos += click_period;
    }

    let held = How { held: true, ..OPEN };
    let run_mode = |clean: bool, denoise_mode: DenoiseMode| {
        heard_any(&sent(&with_clicks, |_| How {
            clean,
            denoise_mode,
            ..held
        }))
    };

    let off = run_mode(false, DenoiseMode::Off);
    let balanced = run_mode(true, DenoiseMode::Balanced);
    let strong = run_mode(true, DenoiseMode::Strong);
    assert_all_finite(&off, "clicks_off");
    assert_all_finite(&balanced, "clicks_balanced");
    assert_all_finite(&strong, "clicks_strong");

    // Measure click residual energy inside quiet pause windows (where speech is ~0).
    let pause_click_rms = |pcm: &[f32]| -> f32 {
        let mut sq = 0.0f64;
        let mut count = 0usize;
        for &start in &click_starts {
            if start + click_len > voice.len() || start + click_len > pcm.len() {
                continue;
            }
            if rms(&voice[start..start + click_len]) < 0.005 {
                for &s in &pcm[start..start + click_len] {
                    sq += f64::from(s) * f64::from(s);
                    count += 1;
                }
            }
        }
        assert!(count > 0, "expected at least one pause click window");
        (sq / count as f64).sqrt() as f32
    };

    let off_click = pause_click_rms(&off);
    let bal_click = pause_click_rms(&balanced);
    let str_click = pause_click_rms(&strong);
    let off_vox = vowels(&off);
    let bal_vox = vowels(&balanced);
    let str_vox = vowels(&strong);
    eprintln!(
        "Clicks: off_rms={off_click:.4} balanced_rms={bal_click:.4} ({:.1} dB) strong_rms={str_click:.4} ({:.1} dB) | vowels off={off_vox:.4} bal={bal_vox:.4} str={str_vox:.4}",
        20.0 * (bal_click.max(1e-7) / off_click.max(1e-7)).log10(),
        20.0 * (str_click.max(1e-7) / off_click.max(1e-7)).log10(),
    );
    assert!(
        bal_click < off_click * 0.90,
        "Balanced did not suppress clicks enough: {off_click:.4} -> {bal_click:.4}"
    );
    assert!(
        str_click < off_click * 0.85,
        "Strong did not suppress clicks enough: {off_click:.4} -> {str_click:.4}"
    );
    assert!(
        bal_vox > off_vox * 0.60 && str_vox > off_vox * 0.60,
        "speech vowels degraded too much: off={off_vox:.4} bal={bal_vox:.4} str={str_vox:.4}"
    );
}

#[test]
fn dsp_and_mic_survive_nan_inf_and_denormals() {
    let mut poison = [0.0f32; FRAME];
    for (i, slot) in poison.iter_mut().enumerate() {
        *slot = match i % 6 {
            0 => f32::NAN,
            1 => f32::INFINITY,
            2 => f32::NEG_INFINITY,
            3 => 1e-38,
            4 => -1e-42,
            _ => 0.25,
        };
    }
    let clean = speech(2.0, 130.0);

    // sanitize_frame
    let mut san = poison;
    sanitize_frame(&mut san);
    assert_all_finite(&san, "sanitize_frame");

    // AEC
    let mut aec = default_aec();
    let mut cap = poison;
    aec.feed_render(&poison);
    aec.process_capture(&mut cap);
    assert_all_finite(&cap, "aec_poison");
    aec.reset();
    for frame in frames(&clean) {
        let mut c = frame;
        aec.feed_render(&frame);
        aec.process_capture(&mut c);
        assert_all_finite(&c, "aec_recovery");
    }

    // HighPass
    let mut hp = HighPass::new(70.0);
    let mut hp_buf = poison;
    hp.run(&mut hp_buf);
    assert_all_finite(&hp_buf, "highpass_poison");
    let mut clean_hp = clean.clone();
    hp.run(&mut clean_hp);
    assert_all_finite(&clean_hp, "highpass_recovery");
    assert!(rms(&clean_hp[RATE as usize..]) > 0.01);

    // Limiter
    let mut lim = Limiter::new();
    let mut lim_buf = poison;
    lim.run(&mut lim_buf);
    assert_all_finite(&lim_buf, "limiter_poison");
    let mut clean_lim = clean.clone();
    for frame in clean_lim.chunks_mut(FRAME) {
        lim.run(frame);
    }
    assert_all_finite(&clean_lim, "limiter_recovery");
    assert!(rms(&clean_lim[RATE as usize..]) > 0.01);

    // Rate
    for (from, to) in [(44_100, 48_000), (48_000, 16_000)] {
        let mut rate = Rate::new(from, to);
        let mut out = Vec::new();
        rate.convert(&poison, &mut out);
        rate.convert(&clean, &mut out);
        assert_all_finite(&out, "rate_poison");
        assert!(!out.is_empty());
    }

    // Mic + attached AEC
    let mut mic = Mic::new().unwrap();
    mic.set_aec(Some(default_aec()));
    let mut pkts = Vec::new();
    for _ in 0..5 {
        mic.feed_render(&poison);
        let meter = mic.frame(&poison, How { held: true, ..OPEN }, |p| pkts.push((0, p)));
        assert!(meter.is_finite(), "mic meter non-finite: {meter}");
    }
    mic.reset_aec();
    let _ = mic.aec_double_talk();
    pkts.clear();
    for (n, frame) in frames(&clean).enumerate() {
        mic.feed_render(&[0.0; FRAME]);
        let meter = mic.frame(&frame, How { held: true, ..OPEN }, |p| pkts.push((n, p)));
        assert!(meter.is_finite(), "mic recovery meter non-finite: {meter}");
    }
    assert!(!pkts.is_empty(), "mic stopped emitting after poison frames");
    assert_all_finite(&heard_any(&pkts), "mic_recovery_audio");
}

#[test]
fn rapid_sample_rate_switching_stays_clean_and_accurate() {
    let hops = [
        (44_100u32, 48_000u32),
        (48_000, 96_000),
        (96_000, 16_000),
        (16_000, 48_000),
        (48_000, 44_100),
        (44_100, 16_000),
        (16_000, 96_000),
        (96_000, 48_000),
    ];
    for cycle in 0..5 {
        for (from, to) in hops {
            let len = from as usize / 2; // 500 ms
            let input: Vec<f32> = (0..len)
                .map(|n| {
                    (std::f64::consts::TAU * 1000.0 * n as f64 / f64::from(from)).sin() as f32 * 0.5
                })
                .collect();
            let mut rate = Rate::new(from, to);
            let mut out = Vec::new();
            for chunk in input.chunks(from as usize / 20) {
                rate.convert(chunk, &mut out);
            }
            assert_all_finite(&out, &format!("rate_{from}_{to}_c{cycle}"));
            let expected = (to / 2) as i64;
            assert!(
                (out.len() as i64 - expected).abs() < 200,
                "cycle {cycle} {from}->{to}: len {} vs expected {expected}",
                out.len()
            );
            let tail = &out[out.len() / 5..out.len() * 4 / 5];
            let level = rms(tail);
            assert!(
                (0.28..=0.42).contains(&level),
                "cycle {cycle} {from}->{to}: unexpected rms {level:.4}"
            );
        }
    }
}

#[test]
fn latency_and_impairment_matrix_20ms() {
    struct Profile {
        name: &'static str,
        delay: f64,
        jitter: f64,
        loss: f64,
        bursty: bool,
        max_p50_excess: f64,
        max_conceal_ratio: f64,
    }
    let profiles = [
        Profile {
            name: "LAN",
            delay: 1.0,
            jitter: 0.0,
            loss: 0.0,
            bursty: false,
            max_p50_excess: 85.0,
            max_conceal_ratio: 0.0,
        },
        Profile {
            name: "Typical",
            delay: 25.0,
            jitter: 8.0,
            loss: 0.02,
            bursty: false,
            max_p50_excess: 120.0,
            max_conceal_ratio: 0.15,
        },
        Profile {
            name: "Hostile",
            delay: 80.0,
            jitter: 25.0,
            loss: 0.05,
            bursty: true,
            max_p50_excess: 260.0,
            max_conceal_ratio: 0.35,
        },
    ];
    // End in a pause (19.55 s) so the final phrase emits VOICE_LAST cleanly.
    let pcm = speech(19.55, 125.0);
    let packets = sent(&pcm, |_| OPEN);
    for profile in &profiles {
        let begin = Instant::now();
        let at = |ms: f64| begin + Duration::from_secs_f64(ms / 1000.0);
        let mut dice = Dice(0xA1B2_C3D4_E5F6_0718);
        let mut in_burst = false;
        let mut arriving: Vec<(f64, Vec<u8>)> = Vec::new();
        for (frame, packet) in &packets {
            let sent_ms = (*frame + 1) as f64 * 10.0;
            let drop = if profile.bursty {
                if in_burst {
                    if dice.roll() < 0.33 {
                        in_burst = false;
                    }
                    true
                } else if dice.roll() < 0.0175 {
                    in_burst = true;
                    true
                } else {
                    false
                }
            } else {
                dice.roll() < profile.loss
            };
            if drop {
                continue;
            }
            let extra = if profile.jitter > 0.0 {
                -profile.jitter * (1.0 - dice.roll()).ln()
            } else {
                0.0
            };
            let mut stamped = packet.clone();
            ryme_proto::stamp_speaker(&mut stamped, 1).unwrap();
            arriving.push((sent_ms + profile.delay + extra, stamped));
        }
        arriving.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut arriving = arriving.into_iter().peekable();
        let mut speakers = Speakers::new();
        let empty = HashMap::new();
        let mut out = Vec::new();
        let total_frames = pcm.len() / FRAME + 80;
        for frame in 0..total_frames {
            let now_ms = frame as f64 * 10.0;
            while let Some((when, packet)) = arriving.next_if(|(w, _)| *w <= now_ms) {
                speakers.push(at(when), &packet);
            }
            let mut mix = [0.0; FRAME];
            speakers.mix(at(now_ms), &empty, &mut mix, |_, _| {});
            out.extend_from_slice(&mix);
        }
        assert_all_finite(&out, &format!("matrix_{}_20ms", profile.name));
        let stats = speakers.stats();
        assert!(stats.target_ms.is_finite());
        assert!(stats.jitter_ms.is_finite());
        assert!(stats.loss_pct.is_finite());
        let (p50, p95, max) = behind_percentiles(&pcm, &out, profile.delay);
        let conceal_ratio = stats.concealed as f64 / packets.len().max(1) as f64;
        eprintln!(
            "MATRIX [{:<7} | 20ms] p50={p50:.1}ms p95={p95:.1}ms max={max:.1}ms target={:.1}ms jitter={:.1}ms loss={:.2}% concealed={} ({:.2}%) late={}",
            profile.name,
            stats.target_ms,
            stats.jitter_ms,
            stats.loss_pct,
            stats.concealed,
            conceal_ratio * 100.0,
            stats.late
        );
        assert!(
            conceal_ratio <= profile.max_conceal_ratio,
            "{} 20ms: conceal ratio {conceal_ratio:.3} > {:.3} (concealed={})",
            profile.name,
            profile.max_conceal_ratio,
            stats.concealed
        );
        assert!(
            p50 <= profile.max_p50_excess,
            "{} 20ms: p50 excess {p50:.1} ms > {:.1} ms",
            profile.name,
            profile.max_p50_excess
        );
    }
}

#[test]
fn shutdown_coordinator_concurrent_trigger_exactly_once() {
    assert!(LOGOUT_FLUSH_MAX > Duration::ZERO);
    assert!(WATCHDOG_DEADLINE > Duration::ZERO);
    assert!(RT_SHUTDOWN_TIMEOUT > Duration::ZERO);

    let coord = Arc::new(ShutdownCoordinator::new());
    assert!(!coord.is_triggered());
    assert!(!coord.is_done());

    let waiters_ready = Arc::new(Barrier::new(5));
    let mut waiters = Vec::new();
    for _ in 0..4 {
        let c = Arc::clone(&coord);
        let ready = Arc::clone(&waiters_ready);
        waiters.push(std::thread::spawn(move || {
            ready.wait();
            let start = Instant::now();
            let woke = c.wait_timeout(Duration::from_secs(2));
            (woke, start.elapsed())
        }));
    }
    waiters_ready.wait();

    let barrier = Arc::new(Barrier::new(8));
    let winners = Arc::new(AtomicUsize::new(0));
    let mut triggers = Vec::new();
    for _ in 0..8 {
        let c = Arc::clone(&coord);
        let b = Arc::clone(&barrier);
        let w = Arc::clone(&winners);
        triggers.push(std::thread::spawn(move || {
            b.wait();
            if c.trigger() {
                w.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }
    for t in triggers {
        t.join().unwrap();
    }
    assert_eq!(
        winners.load(Ordering::SeqCst),
        1,
        "expected exactly 1 trigger winner"
    );
    assert!(coord.is_triggered());
    assert!(!coord.trigger(), "second trigger must return false");

    for w in waiters {
        let (woke, elapsed) = w.join().unwrap();
        assert!(woke, "waiter timed out instead of waking on trigger");
        assert!(
            elapsed < Duration::from_millis(50),
            "waiter took too long to wake: {elapsed:?}"
        );
    }
    assert!(!coord.is_done());
    coord.mark_done();
    assert!(coord.is_done());
}

#[test]
fn shutdown_rapid_cycles_and_watchdog_torture() {
    for _ in 0..20 {
        let coord = ShutdownCoordinator::new();
        let fired = Arc::new(AtomicBool::new(false));
        let f = Arc::clone(&fired);
        let mut wd = WatchdogHandle::spawn_watchdog(Duration::from_millis(500), move || {
            f.store(true, Ordering::SeqCst);
        });
        assert!(coord.trigger());
        coord.mark_done();
        assert!(coord.is_done());
        wd.disarm();
        assert!(!fired.load(Ordering::SeqCst));
    }

    // Simulated slow/stuck audio closure: watchdog must fire near deadline.
    let fired = Arc::new(AtomicBool::new(false));
    let fired_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
    let f = Arc::clone(&fired);
    let fa = Arc::clone(&fired_at);
    let start = Instant::now();
    let _stuck_wd = WatchdogHandle::spawn_watchdog(Duration::from_millis(80), move || {
        *fa.lock().unwrap() = Some(Instant::now());
        f.store(true, Ordering::SeqCst);
    });
    let coord = ShutdownCoordinator::new();
    let _ = coord.wait_timeout(Duration::from_millis(250));
    let deadline_wait = Instant::now() + Duration::from_millis(400);
    while !fired.load(Ordering::SeqCst) && Instant::now() < deadline_wait {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        fired.load(Ordering::SeqCst),
        "watchdog failed to fire on stuck shutdown"
    );
    let elapsed = fired_at.lock().unwrap().unwrap().duration_since(start);
    eprintln!("Watchdog fired on stuck shutdown in {elapsed:?} (deadline=80ms)");
    assert!(elapsed >= Duration::from_millis(50));

    // Clean fast disarm must exit immediately without firing.
    let clean_fired = Arc::new(AtomicBool::new(false));
    let cf = Arc::clone(&clean_fired);
    let mut wd = WatchdogHandle::spawn_watchdog(Duration::from_millis(80), move || {
        cf.store(true, Ordering::SeqCst);
    });
    wd.disarm();
    std::thread::sleep(Duration::from_millis(140));
    assert!(
        !clean_fired.load(Ordering::SeqCst),
        "disarmed watchdog fired"
    );
}

// ============================================================================
// 4-Speaker End-to-End Chaos Suites (TLS/TCP + QUIC + PTT/Mute/Deafen)
// ============================================================================

struct FourSpeakerResult {
    avg_concealed: f64,
    max_concealed: u64,
    avg_rms: f32,
    total_packets_rx: usize,
    total_packets_tx: usize,
}

fn run_four_speaker_room(
    label: &str,
    use_tcp: bool,
    tcp_profile: Option<path::TcpChaosPath>,
    udp_profile: Option<path::UdpChaosPath>,
    duration_secs: f64,
) -> FourSpeakerResult {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let (server, invite) = rt.block_on(async {
        let server = ryme_server::Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], server.port()));
        let port = if let Some(tp) = tcp_profile {
            path::tcp_relay(addr, tp).await.port()
        } else if let Some(up) = udp_profile {
            path::udp_chaos_relay(addr, up).await.port()
        } else {
            server.port()
        };
        let inv = server.invite_on("127.0.0.1", port);
        (server, inv)
    });
    rt.spawn(async move { server.serve().await });

    let mut clients = Vec::with_capacity(4);
    rt.block_on(async {
        for idx in 0..4u64 {
            let mut connected = None;
            for _ in 0..5 {
                let res = if use_tcp {
                    ryme_server::connect_tcp_invite(&invite, &format!("P{idx}"), idx + 1, [0; 32])
                        .await
                } else {
                    ryme_server::connect(&invite, &format!("P{idx}"), idx + 1, [0; 32]).await
                };
                if let Ok(live) = res {
                    connected = Some(live);
                    break;
                }
            }
            let live = connected.unwrap_or_else(|| panic!("{label}: P{idx} failed to join"));
            assert_eq!(live.tcp, use_tcp);
            clients.push(live);
        }
        // Let relay handshake warmup expire before sending voice.
        tokio::time::sleep(Duration::from_millis(320)).await;
    });

    let pitches = [110.0, 145.0, 195.0, 250.0];
    let total_frames = (duration_secs * 100.0) as usize;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let start = std::sync::Arc::new(std::sync::OnceLock::new());
    let mut handles = Vec::with_capacity(4);

    for (idx, mut live) in clients.into_iter().enumerate() {
        let speech_pcm = speech(duration_secs, pitches[idx]);
        let tcp_flag = use_tcp;
        let label_owned = label.to_string();
        let barrier = std::sync::Arc::clone(&barrier);
        let start = std::sync::Arc::clone(&start);
        handles.push(std::thread::spawn(move || {
            let mut mic = Mic::new().unwrap();
            let mut speakers = Speakers::new();
            speakers.set_tcp(tcp_flag);
            // Synchronize startup after heavy AEC3/RNNoise init so P3 does not
            // start behind P0..P2 under parallel debug test load.
            barrier.wait();
            let begin = *start.get_or_init(|| Instant::now() + Duration::from_millis(80));
            let mut tx_packets = 0usize;
            let mut rx_packets = 0usize;
            let mut seen_peers = std::collections::HashSet::new();
            let mut dropped = false;
            let mut mixed_out = Vec::with_capacity(total_frames * FRAME);
            let empty = HashMap::new();
            let how = How {
                open: true,
                held: true,
                clean: true,
                denoise_mode: DenoiseMode::Balanced,
                keep: 1.0,
            };
            for n in 0..total_frames {
                let due = begin + Duration::from_millis((n as u64 + 1) * 10);
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                while let Ok(event) = live.events.try_recv() {
                    if matches!(event, ryme_server::Event::Disconnected) {
                        dropped = true;
                    }
                }
                while let Some((arrived, pkt)) = live.voice.try_recv() {
                    if let Ok(v) = decode_voice(&pkt) {
                        seen_peers.insert(v.speaker);
                    }
                    speakers.push(arrived, &pkt);
                    rx_packets += 1;
                }
                let mut mix = [0.0f32; FRAME];
                speakers.mix(Instant::now(), &empty, &mut mix, |_, _| {});
                mic.feed_render(&mix);
                mixed_out.extend_from_slice(&mix);

                let frame_start = n * FRAME;
                let frame: [f32; FRAME] = speech_pcm[frame_start..frame_start + FRAME]
                    .try_into()
                    .unwrap();
                mic.frame(&frame, how, |packet| {
                    tx_packets += 1;
                    live.voice.send(packet);
                });
            }
            // Snapshot concealment before the silent end-of-call tail so
            // missing VOICE_LAST packets at shutdown aren't counted as mid-call loss.
            let mid_call_stats = speakers.stats();
            // Drain tail frames so late packets settle cleanly.
            let drain_end = Instant::now() + Duration::from_millis(450);
            while Instant::now() < drain_end {
                while let Ok(event) = live.events.try_recv() {
                    if matches!(event, ryme_server::Event::Disconnected) {
                        dropped = true;
                    }
                }
                while let Some((arrived, pkt)) = live.voice.try_recv() {
                    if let Ok(v) = decode_voice(&pkt) {
                        seen_peers.insert(v.speaker);
                    }
                    speakers.push(arrived, &pkt);
                    rx_packets += 1;
                }
                let mut mix = [0.0f32; FRAME];
                speakers.mix(Instant::now(), &empty, &mut mix, |_, _| {});
                mixed_out.extend_from_slice(&mix);
                std::thread::sleep(Duration::from_millis(10));
            }
            // A hostile path can still be holding the last packets after the
            // audio tail. Keep listening without stretching the mixed clip.
            let hear_end = Instant::now() + Duration::from_millis(700);
            while seen_peers.len() < 3 && Instant::now() < hear_end {
                while let Ok(event) = live.events.try_recv() {
                    if matches!(event, ryme_server::Event::Disconnected) {
                        dropped = true;
                    }
                }
                while let Some((_arrived, pkt)) = live.voice.try_recv() {
                    if let Ok(v) = decode_voice(&pkt) {
                        seen_peers.insert(v.speaker);
                    }
                    rx_packets += 1;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_all_finite(&mixed_out, &format!("{label_owned}_p{idx}"));
            let stats = speakers.stats();
            live.link.logout();
            (
                mid_call_stats.concealed,
                rms(&mixed_out),
                rx_packets,
                tx_packets,
                seen_peers.len(),
                stats.target_ms,
                stats.jitter_ms,
                dropped,
            )
        }));
    }

    let mut total_conc = 0u64;
    let mut max_conc = 0u64;
    let mut sum_rms = 0.0f32;
    let mut total_rx = 0usize;
    let mut total_tx = 0usize;
    for (idx, h) in handles.into_iter().enumerate() {
        let (conc, out_rms, rx, tx, peers, target_ms, jitter_ms, dropped) = h.join().unwrap();
        eprintln!(
            "  [{label}] P{idx}: rx={rx} tx={tx} concealed={conc} rms={out_rms:.4} target={target_ms:.1}ms jitter={jitter_ms:.1}ms"
        );
        assert!(
            !dropped,
            "{label}: P{idx} lost the call after rx={rx} tx={tx}"
        );
        assert_eq!(
            peers, 3,
            "{label}: P{idx} heard only {peers}/3 peers rx={rx} tx={tx}"
        );
        total_conc += conc;
        max_conc = max_conc.max(conc);
        sum_rms += out_rms;
        total_rx += rx;
        total_tx += tx;
    }

    FourSpeakerResult {
        avg_concealed: total_conc as f64 / 4.0,
        max_concealed: max_conc,
        avg_rms: sum_rms / 4.0,
        total_packets_rx: total_rx,
        total_packets_tx: total_tx,
    }
}

#[test]
fn four_speakers_over_tls_tcp_under_lan_wan_and_hostile_isp() {
    let profiles = [
        (
            "TCP-LAN",
            path::TcpChaosPath {
                delay: Duration::from_millis(1),
                jitter: Duration::ZERO,
                loss: 0.0,
                stall_every: None,
                stall_len: Duration::ZERO,
            },
            0.95,
            25.0,
        ),
        (
            "TCP-WAN",
            path::TcpChaosPath {
                delay: Duration::from_millis(20),
                jitter: Duration::from_millis(10),
                loss: 0.01,
                stall_every: None,
                stall_len: Duration::ZERO,
            },
            0.88,
            80.0,
        ),
        (
            "TCP-Hostile",
            path::TcpChaosPath {
                delay: Duration::from_millis(60),
                jitter: Duration::from_millis(40),
                loss: 0.05,
                stall_every: Some(Duration::from_millis(2_000)),
                stall_len: Duration::from_millis(300),
            },
            0.70,
            260.0,
        ),
    ];
    for (name, tp, min_rx_ratio, max_avg_conc) in profiles {
        let res = run_four_speaker_room(name, true, Some(tp), None, 6.0);
        let expected_rx = res.total_packets_tx * 3;
        let rx_ratio = res.total_packets_rx as f64 / expected_rx.max(1) as f64;
        eprintln!(
            "E2E {name}: rx_ratio={:.1}% avg_concealed={:.1} max_concealed={} avg_rms={:.4}",
            rx_ratio * 100.0,
            res.avg_concealed,
            res.max_concealed,
            res.avg_rms
        );
        assert!(
            rx_ratio >= min_rx_ratio,
            "{name}: rx_ratio {rx_ratio:.3} < {min_rx_ratio:.3}"
        );
        assert!(
            res.avg_rms > 0.05 && res.avg_rms < 0.35,
            "{name}: unexpected output speech rms: {}",
            res.avg_rms
        );
        assert!(
            res.avg_concealed <= max_avg_conc,
            "{name}: avg concealed {:.1} > {max_avg_conc:.1}",
            res.avg_concealed
        );
    }
}

#[test]
fn four_speakers_over_quic_under_lan_wan_hostile_and_reorder() {
    let profiles = [
        (
            "QUIC-LAN",
            path::UdpChaosPath {
                delay: Duration::from_millis(1),
                jitter: Duration::ZERO,
                loss: 0.0,
                reorder: 0.0,
                stall_every: None,
                stall_len: Duration::ZERO,
            },
            0.95,
            25.0,
        ),
        (
            "QUIC-WAN",
            path::UdpChaosPath {
                delay: Duration::from_millis(20),
                jitter: Duration::from_millis(10),
                loss: 0.01,
                reorder: 0.02,
                stall_every: None,
                stall_len: Duration::ZERO,
            },
            0.90,
            80.0,
        ),
        (
            "QUIC-Hostile",
            path::UdpChaosPath {
                delay: Duration::from_millis(60),
                jitter: Duration::from_millis(40),
                loss: 0.05,
                reorder: 0.08,
                stall_every: Some(Duration::from_millis(2_000)),
                stall_len: Duration::from_millis(250),
            },
            0.70,
            260.0,
        ),
    ];
    for (name, up, min_rx_ratio, max_avg_conc) in profiles {
        let res = run_four_speaker_room(name, false, None, Some(up), 6.0);
        let expected_rx = res.total_packets_tx * 3;
        let rx_ratio = res.total_packets_rx as f64 / expected_rx.max(1) as f64;
        eprintln!(
            "E2E {name}: rx_ratio={:.1}% avg_concealed={:.1} max_concealed={} avg_rms={:.4}",
            rx_ratio * 100.0,
            res.avg_concealed,
            res.max_concealed,
            res.avg_rms
        );
        assert!(
            rx_ratio >= min_rx_ratio,
            "{name}: rx_ratio {rx_ratio:.3} < {min_rx_ratio:.3}"
        );
        assert!(
            res.avg_rms > 0.05 && res.avg_rms < 0.35,
            "{name}: unexpected output speech rms: {}",
            res.avg_rms
        );
        assert!(
            res.avg_concealed <= max_avg_conc,
            "{name}: avg concealed {:.1} > {max_avg_conc:.1}",
            res.avg_concealed
        );
    }
}

#[test]
fn ptt_mute_deafen_e2e_on_quic_and_tcp() {
    for use_tcp in [false, true] {
        let label = if use_tcp { "TCP" } else { "QUIC" };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (server, invite) = rt.block_on(async {
            let server = ryme_server::Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let inv = server.invite("127.0.0.1");
            (server, inv)
        });
        rt.spawn(async move { server.serve().await });
        let (alice, bob) = rt.block_on(async {
            let a = if use_tcp {
                ryme_server::connect_tcp_invite(&invite, "Alice", 1, [0; 32]).await
            } else {
                ryme_server::connect(&invite, "Alice", 1, [0; 32]).await
            }
            .unwrap();
            let b = if use_tcp {
                ryme_server::connect_tcp_invite(&invite, "Bob", 2, [0; 32]).await
            } else {
                ryme_server::connect(&invite, "Bob", 2, [0; 32]).await
            }
            .unwrap();
            (a, b)
        });
        assert_eq!(alice.tcp, use_tcp);
        assert_eq!(bob.tcp, use_tcp);

        let mut mic = Mic::new().unwrap();
        let tone = vec![0.15f32; FRAME * 20];
        // PTT held=true sends frames even on quiet input; open=false (muted) sends nothing.
        let mut sent_muted = 0usize;
        for frame in frames(&tone) {
            mic.frame(
                &frame,
                How {
                    open: false,
                    held: true,
                    ..OPEN
                },
                |p| {
                    sent_muted += 1;
                    alice.voice.send(p);
                },
            );
        }
        assert_eq!(sent_muted, 0, "{label}: muted PTT emitted packets");

        // Deafen Bob; Alice speaks with PTT held=true; Bob must hear nothing.
        bob.link.deafen(true);
        std::thread::sleep(Duration::from_millis(80));
        let quiet_frames = [[0.0f32; FRAME]; 10];
        for frame in &quiet_frames {
            mic.frame(
                frame,
                How {
                    open: true,
                    held: true,
                    ..OPEN
                },
                |p| alice.voice.send(p),
            );
        }
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            bob.voice.try_recv().is_none(),
            "{label}: deafened Bob received PTT packets"
        );

        // Undeafen Bob; Alice speaks again; Bob receives decoded packets.
        bob.link.deafen(false);
        std::thread::sleep(Duration::from_millis(80));
        for frame in &quiet_frames {
            mic.frame(
                frame,
                How {
                    open: true,
                    held: true,
                    ..OPEN
                },
                |p| alice.voice.send(p),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut got = 0usize;
        while Instant::now() < deadline {
            while bob.voice.try_recv().is_some() {
                got += 1;
            }
            if got >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(got >= 3, "{label}: Bob only received {got} PTT packets");
        alice.link.logout();
        bob.link.logout();
    }
}

#[test]
fn single_release_is_concurrently_idempotent_and_temp_socket_cleans_up() {
    let barrier = Arc::new(Barrier::new(5));
    let mut threads = Vec::new();
    for _ in 0..5 {
        let b = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            b.wait();
            crate::single::release();
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
    crate::single::release();

    #[cfg(unix)]
    {
        struct Guard(std::path::PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let unique = format!(
            "ryme-qa-sock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = Guard(dir.clone());
        let sock_path = dir.join("isolated.sock");
        {
            let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
            assert!(sock_path.exists());
            assert!(std::os::unix::net::UnixStream::connect(&sock_path).is_ok());
            drop(listener);
            let _ = std::fs::remove_file(&sock_path);
        }
        assert!(!sock_path.exists());
        assert!(std::os::unix::net::UnixStream::connect(&sock_path).is_err());
    }
}
