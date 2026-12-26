//! Microphone samples in, voice packets out.
//!
//! One 10 ms frame at a time: remove rumble, find out whether it is speech,
//! remove the room if asked, bring the level to where a listener expects it,
//! and send it in 20 ms Opus packets while somebody is talking.

use std::collections::VecDeque;

use magnum_opus::{Application, Bitrate, Channels, Encoder};
use nnnoiseless::DenoiseState;
use ryme_proto::{encode_voice, VoicePacket, VOICE_EARLY, VOICE_LAST};

use crate::dsp::{peak, rms, HighPass, Limiter, FRAME, RATE};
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

type Pcm = [f32; FRAME];

/// What the person chose, read again for every frame.
#[derive(Clone, Copy)]
pub struct How {
    /// In the room, not muted, and push-to-talk is up to `held`.
    pub open: bool,
    /// The talk key is down. Everything is sent, as asked.
    pub held: bool,
    /// Soften noise.
    pub clean: bool,
    /// How much of the microphone to keep. Below one while speakers are loud.
    pub keep: f32,
}

pub struct Mic {
    high: HighPass,
    denoise: Box<DenoiseState<'static>>,
    level: Level,
    limiter: Limiter,
    kept: f32,
    notice: Notice,
    room: Room,
    recent: VecDeque<Pcm>,
    encoder: Encoder,
    /// First half of a packet.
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
            high: HighPass::new(70.0),
            denoise: DenoiseState::new(),
            level: Level::new(),
            limiter: Limiter::new(),
            kept: 1.0,
            notice: Notice::new(),
            room: Room::new(),
            recent: VecDeque::with_capacity(BEFORE),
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

    /// Captured sound was thrown away. The clock still has to pass over it.
    pub fn skip(&mut self, samples: u32) {
        self.clock = self.clock.wrapping_add(samples);
    }

    /// Take one frame, and hand each finished packet to `send`. Returns the
    /// peak after processing, which is what the meter shows.
    pub fn frame(&mut self, input: &Pcm, how: How, mut send: impl FnMut(Vec<u8>)) -> f32 {
        let mut pcm = *input;
        // One sample that is not a number would stay in the filter for good.
        for sample in &mut pcm {
            if !sample.is_finite() {
                *sample = 0.0;
            }
        }
        self.high.run(&mut pcm);
        // The detector is the same network that removes the room, so it runs
        // either way. It works in 16-bit units.
        let loud = pcm.map(|sample| sample * 32_768.0);
        let mut clean = [0.0; FRAME];
        let speech = self.denoise.process_frame(&mut clean, &loud);
        let cleaned = clean.map(|sample| sample / 32_768.0);
        // Denoise runs for the speech detector either way. The cleaned sound
        // is used only while the room itself is noisy, and the switch is faded
        // so a change is not a click.
        let mut wet = self.room.hear(&pcm, speech, how.clean);
        let tone = self.room.tone();
        // A word starting is often still quiet to the detector. Leave it dry
        // as soon as the level is a voice, or the pause fade rewrites the start.
        let level_now = rms(&pcm);
        if !tone
            && !self.room.steady()
            && (speech > 0.35 || level_now > (self.room.floor * 2.2).max(0.006))
        {
            wet = 0.0;
            self.room.wet = 0.0;
        }
        let wet_from = self.room.mixed;
        self.room.mixed = wet;
        if wet_from > 0.0 || wet > 0.0 {
            for (n, (sample, clean)) in pcm.iter_mut().zip(cleaned).enumerate() {
                let mix = wet_from + (wet - wet_from) * (n as f32 / FRAME as f32);
                *sample += (clean - *sample) * mix;
            }
        }
        // After a sentence the remover still takes a fan for a voice. A fan
        // that has sat still is turned down instead.
        let hush = if how.clean && tone { 0.0 } else { 1.0 };
        let was = self.room.open();
        self.room.set_open(hush);
        ramp(&mut pcm, was, hush);
        ramp(
            &mut pcm,
            std::mem::replace(&mut self.kept, how.keep),
            how.keep,
        );
        let level = rms(&pcm);
        let noticed = self.notice.tick(speech, level, tone);
        // A fan is not a quiet talker. Following it would turn the room back up.
        self.level.run(
            &mut pcm,
            level,
            speech > 0.8 && how.keep > 0.99 && !tone,
        );
        self.limiter.run(&mut pcm);
        let shown = peak(&pcm);

        if self.recent.len() == BEFORE {
            self.recent.pop_front();
        }
        self.recent.push_back(pcm);

        let on = how.open && (how.held || noticed);
        match (self.talking, on) {
            (false, true) => self.begin(&mut send),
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

    fn begin(&mut self, send: &mut impl FnMut(Vec<u8>)) {
        self.talking = true;
        self.half = None;
        let _ = self.encoder.reset_state();
        let frames: Vec<Pcm> = self.recent.drain(..).collect();
        let now = self.clock;
        for (index, pcm) in frames.iter().enumerate() {
            let ago = frames.len() - 1 - index;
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
                self.packet(&first, &pcm, start, flags, send);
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
                self.packet(&first, &pcm, start, VOICE_LAST, send);
            }
            None => {
                // The last packet ended on the boundary. Fade out from where it
                // stopped, so the end is not a click.
                let mut tail = silent;
                let from = pcm[FRAME - 1];
                for (n, sample) in tail[..FRAME / 2].iter_mut().enumerate() {
                    *sample = from * (1.0 - n as f32 / (FRAME / 2) as f32);
                }
                self.packet(&tail, &silent, self.clock, VOICE_LAST, send);
            }
        }
    }

    fn packet(
        &mut self,
        first: &Pcm,
        second: &Pcm,
        timestamp: u32,
        flags: u8,
        send: &mut impl FnMut(Vec<u8>),
    ) {
        let mut pcm = [0.0; PACKET];
        pcm[..FRAME].copy_from_slice(first);
        pcm[FRAME..].copy_from_slice(second);
        let mut opus = [0u8; 1000];
        let Ok(size) = self.encoder.encode_float(&pcm, &mut opus) else {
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

/// How much of the cleaned sound to use. A quiet room stays dry.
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
    /// This room has already been heard as noise.
    noisy: bool,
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
            noisy: false,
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
        if mean < 0.0015 || mean > 0.02 {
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
        if mean < 0.003 || mean > 0.025 {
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

    fn hear(&mut self, pcm: &Pcm, speech: f32, clean: bool) -> f32 {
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
        // A clean recording still has a little air in the pauses. That air
        // moves. A fan or a hiss does not, and only that is a noisy room.
        if self.tone() || self.steady() {
            self.noisy = true;
        } else if self.floor < 0.002 && !self.steady() {
            self.noisy = false;
        }
        // Once the room is known to be noisy, clean a pause. A quiet syllable
        // is still speech: the remover rewrites it, and the word after a pause
        // then scores worse than the dry voice.
        let near_floor = level < (self.floor * 2.2).max(0.006);
        let want = if !clean {
            0.0
        } else if self.tone() || self.steady() || (self.noisy && near_floor && speech < 0.35) {
            1.0
        } else {
            0.0
        };
        // About 40 ms into a pause. A voice coming back is left dry sooner,
        // or the fade keeps rewriting the start of the next word.
        let step = if want < self.wet && speech > 0.5 {
            0.55
        } else {
            0.25
        };
        self.wet += (want - self.wet) * step;
        if self.wet < 0.01 && want == 0.0 {
            self.wet = 0.0;
        }
        self.wet
    }
}

/// Decides when somebody is talking.
struct Notice {
    hold: u32,
    /// The quiet level of this room.
    floor: f32,
}

impl Notice {
    fn new() -> Self {
        Self {
            hold: 0,
            floor: 0.001,
        }
    }

    /// Starting takes a clear sign. Continuing takes much less, or a soft
    /// syllable in the middle of a sentence would end it.
    fn tick(&mut self, speech: f32, level: f32, tone: bool) -> bool {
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
        if sign {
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
