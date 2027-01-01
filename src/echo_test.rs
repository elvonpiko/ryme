//! Echo and doubled sound, through the whole microphone.
//!
//! Somebody listens on speakers and says nothing. Whatever their microphone
//! sends is the others hearing themselves. The speakers bend the sound, the
//! room rings, the microphone hisses and the two clocks differ.
//!
//! The full table takes a few minutes:
//! `cargo test --release -p ryme every_room -- --ignored --nocapture`

use std::collections::VecDeque;

use crate::dsp::{rms, FRAME, RATE};
use crate::ear::Reference;
use crate::mic::{DenoiseMode, How, Mic};
use crate::playout::PACKET;
use crate::voice_test::{speech, Dice, OPEN};
use ryme_proto::decode_voice;

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-7).log10()
}

fn decode(packets: &[(usize, Vec<u8>)]) -> Vec<f32> {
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

/// y = a * x[n - lag] + b * x[n - lag + 480]: how much sound is there twice.
fn twice(x: &[f32], y: &[f32]) -> (f32, f32) {
    let from = 2 * RATE as usize;
    let to = 7 * RATE as usize;
    let mut best = (0.0, 0.0, f64::MAX);
    for lag in (700..860).step_by(2) {
        let (mut aa, mut bb, mut ab, mut ya, mut yb, mut yy) = (0.0f64, 0.0, 0.0, 0.0, 0.0, 0.0);
        for n in (from..to).step_by(3) {
            let (Some(&a), Some(&b), Some(&y)) = (x.get(n - lag), x.get(n + 480 - lag), y.get(n))
            else {
                break;
            };
            let (a, b, y) = (f64::from(a), f64::from(b), f64::from(y));
            aa += a * a;
            bb += b * b;
            ab += a * b;
            ya += y * a;
            yb += y * b;
            yy += y * y;
        }
        let det = aa * bb - ab * ab;
        let (ka, kb) = ((ya * bb - yb * ab) / det, (yb * aa - ya * ab) / det);
        let left = yy - ka * ya - kb * yb;
        if left < best.2 {
            best = (ka as f32, kb as f32, left);
        }
    }
    (best.0, best.1)
}

struct Scene {
    name: &'static str,
    /// Speaker to microphone, in dB.
    coupling: f32,
    drive: f32,
    noise: f32,
    ppm: f64,
    /// The listener's own voice, heard before the other one starts.
    near: f32,
}

fn echo_of(far: &[f32], scene: &Scene) -> Vec<f32> {
    let mut dice = Dice(31);
    // 250 ms of decaying room after a 55 ms path.
    let mut taps = vec![(2_640usize, 1.0f32)];
    for k in 0..70 {
        let at = 40.0 + k as f64 * 150.0 + dice.roll() * 150.0;
        let fall = (-at / 48.0 / 45.0).exp();
        taps.push((
            2_640 + at as usize,
            ((dice.roll() - 0.5) * 0.9 * fall) as f32,
        ));
    }
    let power: f32 = taps.iter().map(|(_, g)| g * g).sum();
    let scale = 10f32.powf(scene.coupling / 20.0) / power.sqrt();
    let bent: Vec<f32> = far
        .iter()
        .map(|x| {
            if scene.drive > 0.0 {
                // Uneven, as a small speaker is.
                let y = x * scene.drive;
                (y + 0.25 * y * y).tanh() / scene.drive
            } else {
                *x
            }
        })
        .collect();
    let mut wet = vec![0.0f32; far.len()];
    for (delay, gain) in taps {
        for n in delay..wet.len() {
            wet[n] += bent[n - delay] * gain * scale;
        }
    }
    (0..wet.len())
        .map(|n| {
            let at = n as f64 * (1.0 + scene.ppm * 1e-6);
            let (i, part) = (at as usize, at.fract() as f32);
            let a = wet.get(i).copied().unwrap_or(0.0);
            let b = wet.get(i + 1).copied().unwrap_or(0.0);
            a + (b - a) * part + (dice.roll() * 2.0 - 1.0) as f32 * scene.noise
        })
        .collect()
}

const SCENES: [Scene; 7] = [
    Scene {
        name: "loud clean",
        coupling: -6.0,
        drive: 0.0,
        noise: 0.0005,
        ppm: 0.0,
        near: 0.05,
    },
    Scene {
        name: "laptop",
        coupling: -14.0,
        drive: 3.0,
        noise: 0.001,
        ppm: 40.0,
        near: 0.03,
    },
    Scene {
        name: "laptop, bent",
        coupling: -14.0,
        drive: 8.0,
        noise: 0.001,
        ppm: 40.0,
        near: 0.03,
    },
    Scene {
        name: "quiet echo",
        coupling: -28.0,
        drive: 2.0,
        noise: 0.001,
        ppm: 40.0,
        near: 0.02,
    },
    Scene {
        name: "quiet, low mic",
        coupling: -36.0,
        drive: 2.0,
        noise: 0.0004,
        ppm: 40.0,
        near: 0.005,
    },
    Scene {
        name: "usb mic, drift",
        coupling: -14.0,
        drive: 2.0,
        noise: 0.001,
        ppm: 250.0,
        near: 0.03,
    },
    Scene {
        name: "headset",
        coupling: -75.0,
        drive: 0.0,
        noise: 0.0005,
        ppm: 0.0,
        near: 0.03,
    },
];

/// The sound is there once. A second copy 10 ms away is a voice in a pipe.
#[test]
fn a_softened_voice_is_heard_once() {
    for pitch in [95.0, 210.0] {
        let voice = speech(7.55, pitch);
        for mode in [DenoiseMode::Balanced, DenoiseMode::Strong] {
            let mut mic = Mic::new().unwrap();
            mic.set_aec(None);
            let how = How {
                held: true,
                denoise_mode: mode,
                ..OPEN
            };
            let mut packets = Vec::new();
            for (n, frame) in voice.as_chunks::<FRAME>().0.iter().enumerate() {
                mic.frame(frame, how, |p| packets.push((n, p)));
            }
            let (voice, copy) = twice(&voice, &decode(&packets));
            println!("{mode:?} at {pitch} Hz: {voice:.2} and a copy of {copy:.2}");
            assert!(voice > 0.4, "{mode:?}: the voice is {voice}");
            assert!(copy.abs() < voice * 0.14, "{mode:?}: a copy of {copy}");
        }
    }
}

/// What a machine does to the audio loop, in frames of 10 ms.
#[derive(Clone, Copy)]
struct Machine {
    name: &'static str,
    /// The speakers run short this often.
    short: usize,
    /// The loop is held up for `stall` frames every `every` frames.
    every: usize,
    stall: usize,
}

const fn machine(name: &'static str, short: usize, every: usize, stall: usize) -> Machine {
    Machine {
        name,
        short,
        every,
        stall,
    }
}

const MACHINES: [Machine; 6] = [
    machine("steady", 0, 1, 0),
    machine("short every 4 s", 400, 1, 0),
    machine("short every 1 s", 100, 1, 0),
    machine("60 ms stall every 2 s", 0, 200, 6),
    machine("200 ms stall every 5 s", 0, 500, 20),
    machine("60 ms at a time", 0, 6, 5),
];

/// People talk through the speakers and the listener is silent. Seconds sent
/// after the first three, and how loud, next to what was played.
fn sent_back(scene: &Scene, on: &Machine, pitches: &[f64]) -> (f32, f32) {
    let mut far = vec![0.0f32; RATE as usize / 2];
    for pitch in pitches {
        far.extend(speech(8.4, *pitch).iter().map(|x| x * 1.5));
    }
    // What the speakers really played.
    let mut played = Vec::new();
    for (n, frame) in far.as_chunks::<FRAME>().0.iter().enumerate() {
        if on.short > 0 && n % on.short == on.short - 1 {
            played.extend([0.0; FRAME]);
        }
        played.extend(frame);
    }
    let capture = echo_of(&played, scene);
    let mut mic = Mic::new().unwrap();
    let mut reference = Reference::default();
    let mut mixed = far.as_chunks::<FRAME>().0.iter();
    let mut held = VecDeque::new();
    let mut packets = Vec::new();
    for (n, frame) in capture.as_chunks::<FRAME>().0.iter().enumerate() {
        let gap = on.short > 0 && n % (on.short + 1) == on.short - 1;
        if let Some(mix) = (!gap).then(|| mixed.next()).flatten() {
            reference.played(mix);
        }
        held.push_back(*frame);
        if n % on.every < on.stall {
            continue;
        }
        for frame in held.drain(..) {
            while let Some(mix) = reference.next() {
                mic.feed_render(&mix);
            }
            mic.frame(&frame, OPEN, |p| packets.push((n, p)));
        }
    }
    packets.retain(|(n, _)| *n > 300);
    let out = decode(&packets);
    let sum: f32 = out.iter().map(|x| x * x).sum();
    let whole: f32 = far.iter().map(|x| x * x).sum();
    (packets.len() as f32 * 0.02, db((sum / whole).sqrt()))
}

/// Share of the listener's own words sent while others talk over them.
fn own_voice(scene: &Scene, far: &[f32]) -> f32 {
    let own: Vec<f32> = speech(far.len() as f64 / f64::from(RATE), 165.0)
        .iter()
        .map(|x| x / 0.08 * scene.near)
        .collect();
    let echo = echo_of(far, scene);
    let heard: Vec<f32> = own.iter().zip(&echo).map(|(a, b)| a + b).collect();
    let mut mic = Mic::new().unwrap();
    let mut covered = vec![false; far.len() / FRAME + 4];
    for (render, frame) in far.as_chunks::<FRAME>().0.iter().zip(heard.as_chunks().0) {
        mic.feed_render(render);
        mic.frame(frame, OPEN, |p| {
            let at = decode_voice(&p).unwrap().timestamp as usize / FRAME;
            covered[at] = true;
            covered[at + 1] = true;
        });
    }
    let loud = |n: &usize| rms(&own[n * FRAME..(n + 1) * FRAME]) > scene.near * 0.2;
    let said: Vec<usize> = (400..own.len() / FRAME).filter(loud).collect();
    said.iter().filter(|n| covered[**n]).count() as f32 / said.len() as f32
}

#[test]
fn a_busy_machine_does_not_send_the_others_back_to_themselves() {
    for on in [&MACHINES[1], &MACHINES[3], &MACHINES[5]] {
        let (seconds, level) = sent_back(&SCENES[1], on, &[110.0, 190.0]);
        println!("{}: {seconds:.1} s sent, {level:.0} dB", on.name);
        assert!(seconds < 1.0, "{}: {seconds:.1} s of echo", on.name);
    }
}

#[test]
fn talking_over_others_is_still_heard() {
    let mut far = vec![0.0f32; RATE as usize / 2];
    for pitch in [110.0, 190.0] {
        far.extend(speech(8.4, pitch).iter().map(|x| x * 1.5));
    }
    for (scene, least) in [(&SCENES[1], 0.94), (&SCENES[6], 0.99)] {
        let kept = own_voice(scene, &far);
        println!("{}: {:.1}% of their own voice", scene.name, kept * 100.0);
        assert!(kept > least, "{}: {kept}", scene.name);
    }
}

#[test]
#[ignore = "takes minutes, run with --release"]
fn echo_in_every_room() {
    for scene in &SCENES {
        for on in &MACHINES {
            let (seconds, level) = sent_back(scene, on, &[110.0, 190.0, 140.0, 125.0]);
            println!(
                "{}, {}: {seconds:.1} s sent, {level:.0} dB",
                scene.name, on.name
            );
        }
    }
}
