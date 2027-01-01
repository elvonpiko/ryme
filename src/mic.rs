//! Microphone samples in, voice packets out.
//!
//! One 10 ms frame at a time: sanitize, cancel acoustic echo, remove rumble,
//! run RNNoise for continuous suppression and speech detection, bring the
//! level to where a listener expects it, and send it in 20 ms Opus packets
//! while somebody is talking.

use std::collections::VecDeque;

use magnum_opus::{Application, Bitrate, Channels, Encoder};
use nnnoiseless::DenoiseState;
use ryme_proto::{encode_voice, VoicePacket, VOICE_EARLY, VOICE_LAST};

use crate::dsp::{
    default_aec, peak, rms, sanitize_frame, EchoCanceller, HighPass, Limiter, FRAME, RATE,
};
use crate::playout::PACKET;

const BITRATE: i32 = 64_000;
/// Frames kept from before speech was noticed. The first consonant is in them.
const BEFORE: usize = 4;
/// Quiet frames sent after speech. A short hangover ends a sentence early
/// and the next word starts a new run, which is heard as a gap.
const HOLD: u32 = 70;

/// Speech in the middle of a word sits about here, 18 dB below full scale.
const LEVEL: f32 = 0.12;
const GAIN: (f32, f32) = (0.5, 16.0);
const FIRST_GAIN: f32 = 2.0;

/// The speakers were playing something the microphone could have picked up.
const FAR: f32 = 0.003;
/// Frames an echo is still expected for after one was taken out.
const ECHO_HOLD: u32 = 15;
/// Speech frames in a row that open the microphone while an echo is being
/// taken out. What is left of an echo comes in scraps. The wait is made up for
/// by sending as much more from before it.
const SURE: u32 = 4;

type Pcm = [f32; FRAME];

/// Noise suppression strength.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DenoiseMode {
    Off,
    #[default]
    Balanced,
    Strong,
}

/// What the person chose, read again for every frame.
#[derive(Clone, Copy)]
pub struct How {
    /// In the room, not muted, and push-to-talk is up to `held`.
    pub open: bool,
    /// The talk key is down. Everything is sent, as asked.
    pub held: bool,
    /// Soften noise. When false, noise suppression is forced off.
    pub clean: bool,
    /// Noise suppression aggressiveness when `clean` is true.
    pub denoise_mode: DenoiseMode,
    /// How much of the microphone to keep. Below one while speakers are loud.
    pub keep: f32,
}

pub struct Mic {
    aec: Option<Box<dyn EchoCanceller>>,
    high: HighPass,
    denoise: Box<DenoiseState<'static>>,
    level: Level,
    limiter: Limiter,
    /// The frame before this one, as it was before the noise remover.
    dry: Pcm,
    /// 1 while the noise remover is in use. Its output is one frame late.
    late: f32,
    /// How loud the speakers were a moment ago.
    far: f32,
    /// Frames left in which an echo is expected.
    echo: u32,
    kept: f32,
    notice: Notice,
    room: Room,
    recent: VecDeque<Pcm>,
    encoder: Encoder,
    /// First half of a 20 ms packet.
    half: Option<Pcm>,
    talking: bool,
    seq: u32,
    /// Capture time of the current frame.
    clock: u32,
}

impl Mic {
    pub fn new() -> Option<Self> {
        let mut encoder = Encoder::new(RATE, Channels::Mono, Application::Voip).ok()?;
        encoder.set_bitrate(Bitrate::Bits(BITRATE)).ok()?;
        encoder.set_vbr(true).ok()?;
        // Each packet carries a small copy of the one before it, so a single
        // loss is rebuilt instead of guessed.
        encoder.set_inband_fec(true).ok()?;
        encoder.set_packet_loss_perc(8).ok()?;
        Some(Self {
            aec: Some(default_aec()),
            high: HighPass::new(70.0),
            denoise: DenoiseState::new(),
            level: Level::new(),
            limiter: Limiter::new(),
            dry: [0.0; FRAME],
            late: 0.0,
            far: 0.0,
            echo: 0,
            kept: 1.0,
            notice: Notice::new(),
            room: Room::new(),
            recent: VecDeque::with_capacity(BEFORE + SURE as usize),
            encoder,
            half: None,
            talking: false,
            seq: 0,
            clock: 0,
        })
    }

    pub fn talking(&self) -> bool {
        self.talking
    }

    pub fn set_aec(&mut self, aec: Option<Box<dyn EchoCanceller>>) {
        self.aec = aec;
    }

    #[cfg(test)]
    pub fn aec_enabled(&self) -> bool {
        self.aec.is_some()
    }

    pub fn feed_render(&mut self, render: &Pcm) {
        if let Some(aec) = self.aec.as_mut() {
            let mut clean = *render;
            sanitize_frame(&mut clean);
            self.far = self.far.max(rms(&clean));
            aec.feed_render(&clean);
        }
    }

    pub fn reset_aec(&mut self) {
        if let Some(aec) = self.aec.as_mut() {
            aec.reset();
        }
    }

    #[cfg(test)]
    pub fn aec_double_talk(&self) -> bool {
        self.aec.as_ref().is_some_and(|aec| aec.double_talk())
    }

    /// Captured sound was thrown away. The clock still has to pass over it.
    pub fn skip(&mut self, samples: u32) {
        self.clock = self.clock.wrapping_add(samples);
    }

    /// Take one frame, and hand each finished packet to `send`. Returns the
    /// peak after processing, which is what the meter shows.
    pub fn frame(&mut self, input: &Pcm, how: How, mut send: impl FnMut(Vec<u8>)) -> f32 {
        let mut pcm = *input;
        // One sample that is not a number would stay in the filter for good.
        sanitize_frame(&mut pcm);
        // Cancel echo before HighPass so the capture matches the un-filtered render path.
        self.echo = self.echo.saturating_sub(1);
        if let Some(aec) = self.aec.as_mut() {
            let before = rms(&pcm);
            aec.process_capture(&mut pcm);
            sanitize_frame(&mut pcm);
            // Half of it gone while the speakers play: that was mostly them.
            if self.far > FAR && rms(&pcm) < before * 0.5 {
                self.echo = ECHO_HOLD;
            }
        }
        self.far *= 0.93;
        let echo = self.echo > 0;
        self.high.run(&mut pcm);
        // The detector is the same network that removes the room, so it runs
        // either way. It works in 16-bit units.
        let loud = pcm.map(|sample| sample * 32_768.0);
        let mut clean = [0.0; FRAME];
        let speech = self.denoise.process_frame(&mut clean, &loud);
        let cleaned = clean.map(|sample| sample / 32_768.0);
        let mode = if !how.clean {
            DenoiseMode::Off
        } else {
            how.denoise_mode
        };
        // Apply RNNoise continuously in Balanced/Strong modes so keyboard and
        // mouse transients during speech are suppressed instead of bypassed.
        let wet = self.room.hear(&pcm, speech, mode);
        let tone = self.room.tone();
        let wet_from = std::mem::replace(&mut self.room.mixed, wet);
        // The remover hands back the frame before this one. What is kept of the
        // original has to be that same frame: mixed with a copy 10 ms away from
        // it, every voice sounds as if it came through a pipe.
        let dry = std::mem::replace(&mut self.dry, pcm);
        let late = if mode == DenoiseMode::Off { 0.0 } else { 1.0 };
        let late_from = std::mem::replace(&mut self.late, late);
        if late_from > 0.0 || late > 0.0 {
            for (n, sample) in pcm.iter_mut().enumerate() {
                let part = n as f32 / FRAME as f32;
                let mix = wet_from + (wet - wet_from) * part;
                let soft = dry[n] + (cleaned[n] - dry[n]) * mix;
                *sample += (soft - *sample) * (late_from + (late - late_from) * part);
            }
        }
        // After a sentence the remover still takes a fan for a voice. A fan
        // that has sat still is turned down instead.
        let hush = if mode != DenoiseMode::Off && tone {
            0.0
        } else {
            1.0
        };
        let was = self.room.open();
        self.room.set_open(hush);
        ramp(&mut pcm, was, hush);
        ramp(
            &mut pcm,
            std::mem::replace(&mut self.kept, how.keep),
            how.keep,
        );
        let level = rms(&pcm);
        let noticed = self.notice.tick(speech, level, tone, echo);
        // A fan is not a quiet talker, and neither is somebody else's voice from
        // the speakers. Following either would turn it back up.
        let own = speech > 0.8 && how.keep > 0.99 && !tone && !echo;
        self.level.run(&mut pcm, level, own);
        self.limiter.run(&mut pcm);
        let shown = peak(&pcm);

        if self.recent.len() == BEFORE + SURE as usize {
            self.recent.pop_front();
        }
        self.recent.push_back(pcm);

        let on = how.open && (how.held || noticed);
        match (self.talking, on) {
            (false, true) => {
                let waited = if echo && !how.held { SURE as usize } else { 0 };
                self.begin(BEFORE + waited, &mut send);
            }
            (true, true) => self.add(pcm, 0, &mut send),
            (true, false) => self.finish(pcm, how.open, &mut send),
            (false, false) => {}
        }
        if !how.open {
            // What was said while muted stays here.
            self.recent.clear();
        }
        self.clock = self.clock.wrapping_add(FRAME as u32);
        shown
    }

    /// Start with up to `count` frames that were captured already.
    fn begin(&mut self, count: usize, send: &mut impl FnMut(Vec<u8>)) {
        self.talking = true;
        self.half = None;
        let _ = self.encoder.reset_state();
        let mut frames = [[0.0f32; FRAME]; BEFORE + SURE as usize];
        let count = count.min(self.recent.len());
        let old = self.recent.len() - count;
        for (slot, pcm) in frames.iter_mut().zip(self.recent.drain(..).skip(old)) {
            *slot = pcm;
        }
        let now = self.clock;
        for (index, pcm) in frames[..count].iter().enumerate() {
            let ago = count - 1 - index;
            self.clock = now.wrapping_sub((ago * FRAME) as u32);
            self.add(*pcm, if ago > 0 { VOICE_EARLY } else { 0 }, send);
        }
        self.clock = now;
    }

    fn add(&mut self, pcm: Pcm, flags: u8, send: &mut impl FnMut(Vec<u8>)) {
        match self.half.take() {
            None => self.half = Some(pcm),
            Some(first) => {
                let start = self.clock.wrapping_sub(FRAME as u32);
                let mut buf = [0.0; PACKET];
                buf[..FRAME].copy_from_slice(&first);
                buf[FRAME..].copy_from_slice(&pcm);
                self.packet_samples(&buf, start, flags, send);
            }
        }
    }

    fn finish(&mut self, mut pcm: Pcm, open: bool, send: &mut impl FnMut(Vec<u8>)) {
        self.talking = false;
        if !open {
            // Muted in the middle of a word. Nothing after the click is sent.
            pcm.fill(0.0);
        }
        let silent = [0.0; FRAME];
        match self.half.take() {
            Some(mut first) => {
                if !open {
                    ramp(&mut first, 1.0, 0.0);
                }
                let start = self.clock.wrapping_sub(FRAME as u32);
                let mut buf = [0.0; PACKET];
                buf[..FRAME].copy_from_slice(&first);
                buf[FRAME..].copy_from_slice(&pcm);
                self.packet_samples(&buf, start, VOICE_LAST, send);
            }
            None => {
                // The last packet ended on the boundary. Fade out from where it
                // stopped, so the end is not a click.
                let mut tail = silent;
                let from = pcm[FRAME - 1];
                for (n, sample) in tail[..FRAME / 2].iter_mut().enumerate() {
                    *sample = from * (1.0 - n as f32 / (FRAME / 2) as f32);
                }
                let mut buf = [0.0; PACKET];
                buf[..FRAME].copy_from_slice(&tail);
                self.packet_samples(&buf, self.clock, VOICE_LAST, send);
            }
        }
    }

    fn packet_samples(
        &mut self,
        pcm: &[f32],
        timestamp: u32,
        flags: u8,
        send: &mut impl FnMut(Vec<u8>),
    ) {
        let mut opus = [0u8; 1000];
        let Ok(size) = self.encoder.encode_float(pcm, &mut opus) else {
            // The packet is gone. The next one must not reuse this number.
            self.seq = self.seq.wrapping_add(1);
            return;
        };
        let packet = VoicePacket {
            speaker: 0,
            seq: self.seq,
            timestamp,
            flags,
            payload: opus[..size].to_vec(),
        };
        if let Ok(packet) = encode_voice(&packet) {
            self.seq = self.seq.wrapping_add(1);
            send(packet);
        }
    }
}

/// Smoothly controls RNNoise wet/dry mix across Off, Balanced, and Strong modes.
struct Room {
    floor: f32,
    wet: f32,
    last: f32,
    /// Frames in a row with no speech. A consonant is shorter than a pause.
    quiet: u32,
    /// Recent frame levels. A fan stays flat. A voice does not.
    hist: [f32; 20],
    filled: usize,
    at: usize,
    /// 1 while a voice may pass. 0 while a fan is turned down.
    open: f32,
    /// Mix used on the previous frame, so a change can be faded.
    mixed: f32,
}

impl Room {
    fn new() -> Self {
        Self {
            floor: 0.001,
            wet: 0.0,
            last: 0.0,
            quiet: 0,
            hist: [0.0; 20],
            filled: 0,
            at: 0,
            open: 1.0,
            mixed: 0.0,
        }
    }

    fn open(&self) -> f32 {
        self.open
    }

    fn set_open(&mut self, open: f32) {
        self.open = open;
    }

    fn tone(&self) -> bool {
        if self.filled < self.hist.len() {
            return false;
        }
        let mean = self.hist.iter().sum::<f32>() / self.hist.len() as f32;
        // A quiet talker still moves. A fan does not, and it stays below a voice.
        if !(0.0015..=0.02).contains(&mean) {
            return false;
        }
        let var = self
            .hist
            .iter()
            .map(|level| (level - mean) * (level - mean))
            .sum::<f32>()
            / self.hist.len() as f32;
        var.sqrt() / mean < 0.12
    }

    /// A fan or a hiss stays flat. The air in a clean pause does not.
    fn steady(&self) -> bool {
        if self.filled < self.hist.len() {
            return false;
        }
        let mean = self.hist.iter().sum::<f32>() / self.hist.len() as f32;
        if !(0.003..=0.025).contains(&mean) {
            return false;
        }
        let var = self
            .hist
            .iter()
            .map(|level| (level - mean) * (level - mean))
            .sum::<f32>()
            / self.hist.len() as f32;
        var.sqrt() / mean < 0.15
    }

    fn hear(&mut self, pcm: &Pcm, speech: f32, mode: DenoiseMode) -> f32 {
        let level = rms(pcm);
        // The floor follows a pause that lasts. A consonant or a word starting
        // is too short, and a jump in level is not the room.
        let steady = level < self.last * 1.8 + 0.0015;
        self.last = level;
        self.hist[self.at] = level;
        self.at = (self.at + 1) % self.hist.len();
        self.filled = (self.filled + 1).min(self.hist.len());
        if speech < 0.4 {
            self.quiet = self.quiet.saturating_add(1);
        } else {
            self.quiet = 0;
        }
        if level < self.floor {
            self.floor = self.floor * 0.9 + level * 0.1;
        } else if (self.quiet > 15 || self.tone()) && steady {
            self.floor += (level - self.floor) * 0.12;
        }
        self.floor = self.floor.clamp(0.000_01, 0.05);
        let near_floor = level < (self.floor * 2.2).max(0.006);
        let want = match mode {
            DenoiseMode::Off => 0.0,
            DenoiseMode::Strong => 1.0,
            DenoiseMode::Balanced => {
                // Keep 78% denoised mix during speech so keyboard/mouse clicks
                // are suppressed continuously without robotic voice artifacts.
                if self.tone() || self.steady() || (near_floor && speech < 0.35) {
                    1.0
                } else {
                    0.78
                }
            }
        };
        let step = if mode == DenoiseMode::Off {
            0.5
        } else if want < self.wet && speech > 0.5 {
            0.45
        } else {
            0.35
        };
        self.wet += (want - self.wet) * step;
        if self.wet < 0.01 && want == 0.0 {
            self.wet = 0.0;
        } else if self.wet > 0.99 && want == 1.0 {
            self.wet = 1.0;
        }
        self.wet
    }
}

/// Decides when somebody is talking.
struct Notice {
    hold: u32,
    /// Frames of speech in a row.
    sure: u32,
    /// The quiet level of this room.
    floor: f32,
}

impl Notice {
    fn new() -> Self {
        Self {
            hold: 0,
            sure: 0,
            floor: 0.001,
        }
    }

    /// Starting takes a clear sign. Continuing takes much less, or a soft
    /// syllable in the middle of a sentence would end it.
    fn tick(&mut self, speech: f32, level: f32, tone: bool, echo: bool) -> bool {
        let above = level > (self.floor * 4.0).max(0.002);
        self.floor = if level < self.floor {
            self.floor * 0.9 + level * 0.1
        } else {
            // A fan that starts is learned in a second or two. A long sentence
            // is not mistaken for one.
            (self.floor * if speech < 0.5 { 1.01 } else { 1.001 }).min(0.02)
        }
        .max(0.000_01);
        // A fan can look like speech to the detector. It does not move.
        let sign = if tone {
            false
        } else if self.hold > 0 {
            speech > 0.5 || (speech > 0.25 && above)
        } else {
            level > 0.0005 && (speech > 0.7 || (speech > 0.5 && above))
        };
        self.sure = if sign { self.sure + 1 } else { 0 };
        if sign && (self.hold > 0 || !echo || self.sure >= SURE) {
            self.hold = HOLD;
        } else {
            self.hold = self.hold.saturating_sub(1);
        }
        self.hold > 0
    }
}

/// Brings quiet microphones up and hot ones down, only from speech. Following
/// everything would raise the room in each pause.
struct Level {
    speech: Option<f32>,
    gain: f32,
}

impl Level {
    fn new() -> Self {
        Self {
            speech: None,
            gain: FIRST_GAIN,
        }
    }

    fn run(&mut self, pcm: &mut Pcm, level: f32, speech: bool) {
        let from = self.gain;
        if speech && level > 0.0005 {
            let known = self.speech.unwrap_or(level);
            // Loud parts count at once and quiet parts slowly, so the level
            // follows the vowels.
            let pull = if level > known { 0.2 } else { 0.01 };
            let known = known + (level - known) * pull;
            self.speech = Some(known);
            let want = (LEVEL / known).clamp(GAIN.0, GAIN.1);
            // Up 8 dB in a second, down 40.
            self.gain = want.clamp(self.gain * 0.955, self.gain * 1.0093);
        }
        ramp(pcm, from, self.gain);
    }
}

/// Change the level over the length of the frame. A step would click.
fn ramp(pcm: &mut Pcm, from: f32, to: f32) {
    for (n, sample) in pcm.iter_mut().enumerate() {
        *sample *= from + (to - from) * (n as f32 / FRAME as f32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magnum_opus::Decoder;
    use ryme_proto::decode_voice;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn base_how() -> How {
        How {
            open: true,
            held: true,
            clean: true,
            denoise_mode: DenoiseMode::Balanced,
            keep: 1.0,
        }
    }

    fn decode_all(packets: &[Vec<u8>]) -> (Vec<f32>, Vec<usize>) {
        let mut decoder = Decoder::new(RATE, Channels::Mono).unwrap();
        let mut out = Vec::new();
        let mut sizes = Vec::new();
        let mut buf = [0.0f32; PACKET];
        for raw in packets {
            let pkt = decode_voice(raw).unwrap();
            let n = decoder.decode_float(&pkt.payload, &mut buf, false).unwrap();
            sizes.push(n);
            out.extend_from_slice(&buf[..n]);
        }
        (out, sizes)
    }

    struct MockAec {
        feeds: Arc<AtomicUsize>,
        caps: Arc<AtomicUsize>,
        resets: Arc<AtomicUsize>,
        dt: Arc<AtomicBool>,
        saw_finite_render: Arc<AtomicBool>,
        gain: f32,
    }

    impl EchoCanceller for MockAec {
        fn feed_render(&mut self, render: &[f32; FRAME]) {
            self.feeds.fetch_add(1, Ordering::Relaxed);
            if render.iter().all(|s| s.is_finite()) {
                self.saw_finite_render.store(true, Ordering::Relaxed);
            }
        }

        fn process_capture(&mut self, capture: &mut [f32; FRAME]) {
            self.caps.fetch_add(1, Ordering::Relaxed);
            for s in capture.iter_mut() {
                *s *= self.gain;
            }
        }

        fn reset(&mut self) {
            self.resets.fetch_add(1, Ordering::Relaxed);
        }

        fn double_talk(&self) -> bool {
            self.dt.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn room_denoise_modes_never_bypass_during_speech() {
        let loud_voice = [0.15f32; FRAME];

        let mut off = Room::new();
        for _ in 0..30 {
            assert_eq!(off.hear(&loud_voice, 0.95, DenoiseMode::Off), 0.0);
        }

        let mut balanced = Room::new();
        let mut bal_wet = 0.0;
        for _ in 0..30 {
            bal_wet = balanced.hear(&loud_voice, 0.95, DenoiseMode::Balanced);
        }
        assert!(
            (0.77..=0.80).contains(&bal_wet),
            "balanced speech wet was {bal_wet}"
        );
        // Pause ramps Balanced up to full suppression.
        let silent = [0.0005f32; FRAME];
        for _ in 0..30 {
            bal_wet = balanced.hear(&silent, 0.05, DenoiseMode::Balanced);
        }
        assert_eq!(bal_wet, 1.0);

        let mut strong = Room::new();
        let mut str_wet = 0.0;
        for _ in 0..30 {
            str_wet = strong.hear(&loud_voice, 0.95, DenoiseMode::Strong);
        }
        assert_eq!(str_wet, 1.0);
    }

    #[test]
    fn balanced_and_strong_suppress_transients_during_speech() {
        let mut seed = 12345u64;
        let mut click_frames = vec![[0.0f32; FRAME]; 80];
        for (idx, frame) in click_frames.iter_mut().enumerate() {
            for (n, s) in frame.iter_mut().enumerate() {
                let t = (idx * FRAME + n) as f32 / RATE as f32;
                // Modulated voiced tone so RNNoise treats it as active speech.
                let env = 0.5 + 0.5 * (t * 6.0 * std::f32::consts::TAU).sin();
                *s = 0.10
                    * env
                    * ((t * 160.0 * std::f32::consts::TAU).sin()
                        + 0.5 * (t * 320.0 * std::f32::consts::TAU).sin());
                // Periodic sharp broadband click (keyboard transient).
                if idx >= 40 && n == 20 {
                    *s += 0.6;
                } else if idx >= 40 && (21..32).contains(&n) {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let w = ((seed >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0;
                    *s += w * 0.45;
                }
            }
        }

        let run_mode = |clean: bool, mode: DenoiseMode| {
            let mut mic = Mic::new().unwrap();
            mic.set_aec(None);
            let mut pkts = Vec::new();
            let how = How {
                clean,
                denoise_mode: mode,
                ..base_how()
            };
            for frame in &click_frames {
                mic.frame(frame, how, |p| pkts.push(p));
            }
            let (pcm, _) = decode_all(&pkts);
            // Measure high-frequency transient energy via first difference so the
            // metric is invariant to RNNoise and Opus coding delay.
            let start = (42 * FRAME).min(pcm.len());
            let end = (75 * FRAME).min(pcm.len());
            let slice = &pcm[start..end];
            let sum_sq: f64 = slice
                .windows(2)
                .map(|w| {
                    let d = f64::from(w[1] - w[0]);
                    d * d
                })
                .sum();
            (sum_sq / slice.len().max(1) as f64).sqrt() as f32
        };

        let off = run_mode(false, DenoiseMode::Strong);
        let balanced = run_mode(true, DenoiseMode::Balanced);
        let strong = run_mode(true, DenoiseMode::Strong);
        assert!(
            balanced < off,
            "balanced {balanced} did not reduce vs off {off}"
        );
        assert!(
            strong <= balanced * 1.05,
            "strong {strong} should suppress at least as much as balanced {balanced}"
        );
    }

    #[test]
    fn clean_false_overrides_denoise_mode() {
        let mut mic_off = Mic::new().unwrap();
        let mut mic_override = Mic::new().unwrap();
        mic_off.set_aec(None);
        mic_override.set_aec(None);
        let frame: Pcm = std::array::from_fn(|n| {
            0.08 * (n as f32 * 220.0 * std::f32::consts::TAU / RATE as f32).sin()
        });
        let mut a = Vec::new();
        let mut b = Vec::new();
        for _ in 0..20 {
            mic_off.frame(
                &frame,
                How {
                    clean: false,
                    denoise_mode: DenoiseMode::Off,
                    ..base_how()
                },
                |p| a.push(p),
            );
            mic_override.frame(
                &frame,
                How {
                    clean: false,
                    denoise_mode: DenoiseMode::Strong,
                    ..base_how()
                },
                |p| b.push(p),
            );
        }
        assert_eq!(a, b);
    }

    #[test]
    fn emits_20ms_packets_and_timestamps() {
        let mut mic = Mic::new().unwrap();
        let mut packets = Vec::new();
        let tone: Pcm = std::array::from_fn(|n| {
            0.12 * (n as f32 * 300.0 * std::f32::consts::TAU / RATE as f32).sin()
        });
        for _ in 0..10 {
            mic.frame(&tone, base_how(), |p| packets.push(p));
        }
        mic.frame(
            &tone,
            How {
                held: false,
                open: false,
                ..base_how()
            },
            |p| packets.push(p),
        );

        let voices: Vec<_> = packets.iter().map(|p| decode_voice(p).unwrap()).collect();
        assert!(voices.len() >= 5, "got {} packets", voices.len());
        for pair in voices.windows(2) {
            assert_eq!(pair[1].seq, pair[0].seq + 1);
            assert_eq!(pair[1].timestamp - pair[0].timestamp, PACKET as u32);
        }
        assert_ne!(voices.last().unwrap().flags & VOICE_LAST, 0);

        let (_, sizes) = decode_all(&packets);
        assert!(
            sizes.iter().all(|&n| n == PACKET),
            "unexpected sizes: {sizes:?}"
        );
    }

    #[test]
    fn aec3_plus_rnnoise_pipeline_balanced_and_strong() {
        let total = RATE as usize * 5;
        let gen_speech = |pitch: f32, phase_off: f32| -> Vec<f32> {
            (0..total)
                .map(|n| {
                    let t = n as f32 / RATE as f32;
                    let cycle = (t + phase_off).rem_euclid(1.8);
                    let env = if cycle < 1.2 {
                        0.45 + 0.55 * (t * 5.0 * std::f32::consts::TAU).sin().abs()
                    } else {
                        0.0
                    };
                    env * 0.12
                        * ((t * pitch * std::f32::consts::TAU).sin()
                            + 0.45 * (t * pitch * 2.0 * std::f32::consts::TAU).sin()
                            + 0.25 * (t * pitch * 3.0 * std::f32::consts::TAU).sin())
                })
                .collect()
        };
        let far = gen_speech(130.0, 0.0);
        let near = gen_speech(240.0, 0.6);

        for mode in [DenoiseMode::Balanced, DenoiseMode::Strong] {
            let mut mic = Mic::new().unwrap();
            assert!(mic.aec_enabled());
            let how = How {
                open: true,
                held: true,
                clean: true,
                denoise_mode: mode,
                keep: 1.0,
            };
            let mut pkts = Vec::new();
            for start in (0..total).step_by(FRAME) {
                let f: &Pcm = far[start..start + FRAME].try_into().unwrap();
                let c: &Pcm = near[start..start + FRAME].try_into().unwrap();
                mic.feed_render(f);
                let meter = mic.frame(c, how, |p| pkts.push(p));
                assert!(meter.is_finite(), "non-finite meter for {mode:?}");
            }
            let (out, sizes) = decode_all(&pkts);
            assert!(sizes.iter().all(|&n| n == PACKET));
            assert!(out.iter().all(|s| s.is_finite()));
            assert!(
                peak(&out) <= 0.96,
                "clipped output for {mode:?}: {}",
                peak(&out)
            );

            // Frame-RMS envelope correlation ensures speech passes without pumping/dropouts.
            let n = total.min(out.len());
            let near_env: Vec<f32> = near[RATE as usize * 2..n].chunks(FRAME).map(rms).collect();
            let out_env: Vec<f32> = out[RATE as usize * 2..n].chunks(FRAME).map(rms).collect();
            let best_corr = (0..=12)
                .map(|lag| {
                    let len = near_env.len().min(out_env.len()).saturating_sub(lag);
                    let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
                    for i in 0..len {
                        let a = f64::from(near_env[i]);
                        let b = f64::from(out_env[i + lag]);
                        ab += a * b;
                        aa += a * a;
                        bb += b * b;
                    }
                    ab / (aa * bb).sqrt().max(1e-12)
                })
                .fold(0.0f64, f64::max);
            assert!(
                best_corr > 0.85,
                "AEC3 + RNNoise ({mode:?}) envelope corr too low: {best_corr:.3}"
            );
            let out_rms = rms(&out[RATE as usize * 2..n]);
            assert!(
                out_rms > 0.05 && out_rms < 0.30,
                "AEC3 + RNNoise ({mode:?}) unexpected rms: {out_rms:.4}"
            );
        }
    }

    #[test]
    fn aec_hook_wiring_and_double_talk_forwarding() {
        let feeds = Arc::new(AtomicUsize::new(0));
        let caps = Arc::new(AtomicUsize::new(0));
        let resets = Arc::new(AtomicUsize::new(0));
        let dt = Arc::new(AtomicBool::new(false));
        let saw_finite = Arc::new(AtomicBool::new(false));

        let mut mic = Mic::new().unwrap();
        assert!(mic.aec_enabled());
        mic.set_aec(Some(Box::new(MockAec {
            feeds: Arc::clone(&feeds),
            caps: Arc::clone(&caps),
            resets: Arc::clone(&resets),
            dt: Arc::clone(&dt),
            saw_finite_render: Arc::clone(&saw_finite),
            gain: 0.5,
        })));
        assert!(mic.aec_enabled());
        assert!(!mic.aec_double_talk());

        let mut bad_render = [0.1f32; FRAME];
        bad_render[3] = f32::NAN;
        mic.feed_render(&bad_render);
        assert!(saw_finite.load(Ordering::Relaxed));

        dt.store(true, Ordering::Relaxed);
        assert!(mic.aec_double_talk());

        let frame = [0.2f32; FRAME];
        mic.frame(&frame, base_how(), |_| {});
        mic.reset_aec();
        assert_eq!(feeds.load(Ordering::Relaxed), 1);
        assert_eq!(caps.load(Ordering::Relaxed), 1);
        assert_eq!(resets.load(Ordering::Relaxed), 1);

        mic.set_aec(None);
        assert!(!mic.aec_enabled());
        assert!(!mic.aec_double_talk());
    }

    #[test]
    fn mic_sanitizes_nan_inf_and_denormals() {
        let mut mic = Mic::new().unwrap();
        let mut bad = [0.0f32; FRAME];
        bad[0] = f32::NAN;
        bad[1] = f32::INFINITY;
        bad[2] = f32::NEG_INFINITY;
        bad[3] = 1e-40;
        let shown = mic.frame(&bad, base_how(), |_| {});
        assert!(shown.is_finite());
    }

    #[test]
    fn mic_mute_flushes_recent_and_sends_nothing() {
        let mut mic = Mic::new().unwrap();
        let loud = [0.1f32; FRAME];
        let mut packets = Vec::new();
        for _ in 0..10 {
            mic.frame(
                &loud,
                How {
                    open: false,
                    ..base_how()
                },
                |p| packets.push(p),
            );
        }
        assert!(packets.is_empty());
        assert!(!mic.talking());
        // Opening now must not emit pre-mute buffered frames.
        mic.frame(&loud, base_how(), |p| packets.push(p));
        mic.frame(&loud, base_how(), |p| packets.push(p));
        let first = decode_voice(&packets[0]).unwrap();
        assert!(first.timestamp >= 10 * FRAME as u32);
    }

    #[test]
    fn mic_begin_sends_at_most_before_frames_with_early_flag() {
        let mut mic = Mic::new().unwrap();
        let quiet = [0.0f32; FRAME];
        let mut packets = Vec::new();
        // Fill `recent` with 4 frames while closed to `talking` (not held, quiet).
        for _ in 0..8 {
            mic.frame(
                &quiet,
                How {
                    held: false,
                    ..base_how()
                },
                |p| packets.push(p),
            );
        }
        assert!(packets.is_empty());
        // Trigger talking with held=true: 4 x 10 ms pre-roll frames pack into 2 x 20 ms packets.
        mic.frame(&quiet, base_how(), |p| packets.push(p));
        assert_eq!(packets.len(), BEFORE / 2);
        let first = decode_voice(&packets[0]).unwrap();
        let second = decode_voice(&packets[1]).unwrap();
        assert_ne!(first.flags & VOICE_EARLY, 0);
        assert_eq!(second.flags & VOICE_EARLY, 0);
    }
}
