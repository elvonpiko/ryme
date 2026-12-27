//! Voice packets in, steady sound out.
//!
//! Every packet says when it was captured. The time between capture and arrival
//! is never known exactly, but how much it *varies* is, and that is all a
//! cushion has to cover. Each speaker is played as close behind the quickest
//! recent packet as their own network allows.
//!
//! A packet that is late is waited for: the gap is filled and speech continues
//! from where it stopped. The delay that adds is taken back a few milliseconds
//! at a time by removing whole pitch periods, which is not heard.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use magnum_opus::{Channels, Decoder};
use ryme_proto::{decode_voice, VoicePacket, VOICE_EARLY, VOICE_LAST};

use crate::dsp::{rms, Limiter, FRAME, RATE};

/// Samples in one packet, 20 ms.
pub const PACKET: usize = FRAME * 2;
/// Packets remembered when measuring a speaker's network. Ten seconds of talk.
const HISTORY: usize = 500;
/// What an old measurement is worth nothing after. Clocks drift.
const STALE_MS: f64 = 30_000.0;
/// Cushion before anything has been measured.
const FIRST_TARGET_MS: f64 = 40.0;
const TARGET_MS: (f64, f64) = (15.0, 400.0);
/// Filled-in sound before a gap becomes silence, 60 ms.
const CONCEAL: usize = FRAME * 6;
/// Further behind than this is skipped instead of caught up with.
const SKIP_MS: f64 = 300.0;
/// Packets waiting for one speaker, two seconds.
const QUEUE: usize = 100;
/// A speaker who said nothing for this long is forgotten.
const FORGET: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub struct Mix {
    pub gain: f32,
    pub quiet: bool,
}

/// How much later than the quickest packet the slow ones arrive.
struct Cushion {
    seen: VecDeque<(f64, f64)>,
    quickest: Option<f64>,
    target: f64,
    last: (f64, f64),
    /// Share of recent packets that never came, 0.0 to 1.0.
    lost: f64,
}

impl Cushion {
    fn new() -> Self {
        Self {
            seen: VecDeque::new(),
            quickest: None,
            target: FIRST_TARGET_MS,
            last: (f64::MIN, 0.0),
            lost: 0.0,
        }
    }

    /// `missing` is how many packets were skipped to get to this one, or -1 for
    /// one that was counted missing and came after all.
    ///
    /// `trip` is arrival minus capture. The two clocks are unrelated, so only
    /// differences between trips mean anything.
    fn note(&mut self, at: f64, trip: f64, missing: i64) {
        self.lost += (missing.min(5) as f64 - self.lost) / HISTORY as f64;
        let (before, slower) = std::mem::replace(&mut self.last, (at, trip));
        // One stall delivers everything it held at once. That is one late
        // arrival, however many packets were behind it.
        if at - before < 5.0 && trip < slower {
            return;
        }
        self.seen.push_back((at, trip));
        // A path that just got faster should not keep the old slow trips.
        if let Some(prev) = self.quickest {
            if trip + 40.0 < prev {
                self.seen.retain(|&(_, old)| old <= trip + 30.0);
            }
        }
        while self.seen.len() > HISTORY
            || self
                .seen
                .front()
                .is_some_and(|(then, _)| at - then > STALE_MS)
        {
            self.seen.pop_front();
        }
        let mut trips: Vec<f64> = self.seen.iter().map(|(_, trip)| *trip).collect();
        let slow = (trips.len() * 985 / 1000).min(trips.len() - 1);
        let (_, slow, _) = trips.select_nth_unstable_by(slow, f64::total_cmp);
        let slow = *slow;
        let quickest = trips.iter().copied().fold(f64::MAX, f64::min);
        self.quickest = Some(quickest);
        // A lost packet is rebuilt from the next one, which has to be here by
        // then. That is worth waiting for only where packets are lost.
        let copy = if self.lost > 0.005 { 20.0 } else { 0.0 };
        let measured = (slow - quickest + 5.0 + copy).clamp(TARGET_MS.0, TARGET_MS.1);
        // One second of packets is enough to trust. Until then only grow.
        self.target = if self.seen.len() < 50 {
            measured.max(self.target)
        } else {
            measured
        };
    }
}

struct Waiting {
    /// Capture time in samples, not wrapped.
    at: i64,
    arrived: f64,
    last: bool,
    payload: Vec<u8>,
}

enum Say {
    /// Nothing to play, or the cushion is filling.
    Quiet,
    Talking,
    /// The last packet is decoded. What is left in `pcm` finishes it.
    Ending,
}

/// One speaker.
pub struct Playout {
    decoder: Decoder,
    epoch: Instant,
    cushion: Cushion,
    waiting: BTreeMap<i64, Waiting>,
    /// The newest sequence and timestamp seen, as sent and unwrapped.
    newest: Option<((u32, u32), (i64, i64))>,
    /// Sequence that plays next.
    next: i64,
    /// Capture time just after the end of `pcm`.
    end: i64,
    pcm: VecDeque<f32>,
    say: Say,
    fresh: bool,
    /// Samples filled in since the last real packet.
    filled: usize,
    /// How far behind the quickest packet recent pulls were, in ms.
    behind: VecDeque<f64>,
    since_shift: u32,
    heard: Instant,
    pub concealed: u64,
    pub late: u64,
}

impl Playout {
    pub fn new(now: Instant) -> Option<Self> {
        Some(Self {
            decoder: Decoder::new(RATE, Channels::Mono).ok()?,
            epoch: now,
            cushion: Cushion::new(),
            waiting: BTreeMap::new(),
            newest: None,
            next: i64::MIN,
            end: 0,
            pcm: VecDeque::new(),
            say: Say::Quiet,
            fresh: false,
            filled: 0,
            behind: VecDeque::new(),
            since_shift: 0,
            heard: now,
            concealed: 0,
            late: 0,
        })
    }

    fn ms(&self, at: Instant) -> f64 {
        at.saturating_duration_since(self.epoch).as_secs_f64() * 1000.0
    }

    pub fn push(&mut self, arrived: Instant, packet: VoicePacket) {
        self.heard = arrived;
        let arrived = self.ms(arrived);
        let (seq, at) = match self.newest {
            Some(((seq, at), (long_seq, long_at))) => {
                let step = i64::from(packet.seq.wrapping_sub(seq) as i32);
                let time = i64::from(packet.timestamp.wrapping_sub(at) as i32);
                (long_seq + step, long_at + time)
            }
            None => (0, 0),
        };
        let newest = self.newest.map_or(seq - 1, |(_, (newest, _))| newest);
        if seq > newest {
            self.newest = Some(((packet.seq, packet.timestamp), (seq, at)));
        }
        // Speech from just before the talker was noticed is sent late on
        // purpose. It says nothing about the network.
        if packet.flags & VOICE_EARLY == 0 {
            self.cushion.note(
                arrived,
                arrived - at as f64 / 48.0,
                if seq > newest { seq - newest - 1 } else { -1 },
            );
        }
        if seq < self.next {
            self.late += 1;
            return;
        }
        self.waiting.insert(
            seq,
            Waiting {
                at,
                arrived,
                last: packet.flags & VOICE_LAST != 0,
                payload: packet.payload,
            },
        );
        while self.waiting.len() > QUEUE {
            // The speakers stopped asking, as when a device is switched. What
            // is dropped is gone, so playback carries on from what is left.
            if let Some((seq, gone)) = self.waiting.pop_first() {
                if seq >= self.next {
                    self.next = seq + 1;
                    self.end = gone.at + PACKET as i64;
                    self.filled = 0;
                }
            }
        }
    }

    /// The next 10 ms. False when this speaker is silent.
    pub fn pull(&mut self, now: Instant, out: &mut [f32]) -> bool {
        let now = self.ms(now);
        if matches!(self.say, Say::Quiet) && !self.start(now) {
            return false;
        }
        self.measure(now);
        while self.pcm.len() < out.len() && matches!(self.say, Say::Talking) {
            self.decode();
        }
        let have = self.pcm.len().min(out.len());
        for (slot, sample) in out.iter_mut().zip(self.pcm.drain(..have)) {
            *slot = sample;
        }
        out[have..].fill(0.0);
        if self.pcm.is_empty() && matches!(self.say, Say::Ending) {
            self.say = Say::Quiet;
        }
        true
    }

    /// Begin a run of speech when its first packet is due.
    fn start(&mut self, now: f64) -> bool {
        let Some((seq, first)) = self.waiting.first_key_value() else {
            return false;
        };
        let due = match self.cushion.quickest {
            Some(trip) => first.at as f64 / 48.0 + trip,
            None => first.arrived,
        } + self.cushion.target;
        if now < due {
            return false;
        }
        self.next = *seq;
        self.end = first.at;
        self.say = Say::Talking;
        self.fresh = true;
        self.filled = 0;
        self.behind.clear();
        let _ = self.decoder.reset_state();
        true
    }

    fn measure(&mut self, now: f64) {
        let Some(trip) = self.cushion.quickest else {
            return;
        };
        let playing = (self.end - self.pcm.len() as i64) as f64 / 48.0;
        self.behind.push_back(now - playing - trip);
        // A device that takes several frames at once asks for the last of them
        // early. The smallest value over a quarter second is the honest one.
        if self.behind.len() > 25 {
            self.behind.pop_front();
        }
    }

    /// Delay beyond what this network needs. Negative when it is too little.
    fn excess(&self) -> f64 {
        if self.behind.len() < 5 {
            return 0.0;
        }
        self.behind.iter().copied().fold(f64::MAX, f64::min) - self.cushion.target
    }

    fn shifted(&mut self, samples: f64) {
        for value in &mut self.behind {
            *value -= samples / 48.0;
        }
        self.since_shift = 0;
    }

    fn decode(&mut self) {
        let Some((&seq, ahead)) = self.waiting.first_key_value() else {
            self.wait_for_late();
            return;
        };
        let missing = seq - self.next;
        // More time passed than the missing packets can hold: the talker
        // paused, and the packet that said so was lost.
        if ahead.at - self.end >= (missing + 1) * PACKET as i64 {
            self.stop();
            return;
        }
        if missing > 0 {
            // Some of the hole may already be filled.
            let owed = PACKET - self.filled.min(PACKET);
            if missing == 1 && owed == PACKET {
                // The packet after a lost one carries a copy of it.
                let mut pcm = vec![0.0; PACKET];
                let copy = &ahead.payload;
                if self.decoder.decode_float(copy, &mut pcm, true).is_ok() {
                    self.pcm.extend(pcm);
                    self.next += 1;
                    self.end += PACKET as i64;
                    return;
                }
            }
            self.filled = self.filled.saturating_sub(PACKET);
            self.next += 1;
            self.end += PACKET as i64;
            if owed > 0 {
                self.conceal(owed);
            }
            return;
        }
        let from = (self.excess() > SKIP_MS).then(|| self.skip()).flatten();
        let Some((seq, packet)) = self.waiting.pop_first() else {
            return;
        };
        self.next = seq + 1;
        self.end = packet.at + PACKET as i64;
        self.filled = 0;
        let mut pcm = self.open(&packet.payload);
        match from {
            Some(from) => cross(&from[..OVERLAP], &mut pcm),
            None => self.adjust(&mut pcm),
        }
        if std::mem::take(&mut self.fresh) {
            fade(&mut pcm[..FRAME / 4], true);
        }
        if packet.last {
            let from = pcm.len() - FRAME / 2;
            fade(&mut pcm[from..], false);
            self.say = Say::Ending;
        }
        self.pcm.extend(pcm);
    }

    fn open(&mut self, payload: &[u8]) -> Vec<f32> {
        let mut pcm = vec![0.0; PACKET];
        if self.decoder.decode_float(payload, &mut pcm, false).is_err() {
            pcm.fill(0.0);
        }
        pcm
    }

    /// Nothing has arrived. It is probably late, not lost, so its place is kept.
    fn wait_for_late(&mut self) {
        if self.filled + FRAME >= CONCEAL {
            self.stop();
            return;
        }
        self.filled += FRAME;
        self.conceal(FRAME);
    }

    fn conceal(&mut self, samples: usize) {
        self.concealed += 1;
        let mut pcm = vec![0.0; samples];
        if self.decoder.decode_float(&[], &mut pcm, false).is_err() {
            pcm.fill(0.0);
        }
        self.pcm.extend(pcm);
    }

    fn stop(&mut self) {
        let mut pcm = vec![0.0; FRAME];
        if self.decoder.decode_float(&[], &mut pcm, false).is_err() {
            pcm.fill(0.0);
        }
        fade(&mut pcm, false);
        self.pcm.extend(pcm);
        self.say = Say::Ending;
    }

    /// After a long stall the past is not worth hearing. Go to the present, and
    /// return the sound that would have come next so the two can be blended.
    fn skip(&mut self) -> Option<Vec<f32>> {
        let packets = (self.excess() / 20.0) as usize;
        let packets = packets.min(self.waiting.len().saturating_sub(1));
        let mut from = None;
        for _ in 0..packets {
            // The decoder has to hear them to sound right on the one after.
            if let Some((_, packet)) = self.waiting.pop_first() {
                let pcm = self.open(&packet.payload);
                from.get_or_insert(pcm);
            }
        }
        self.late += packets as u64;
        self.shifted((packets * PACKET) as f64);
        from
    }

    /// Take back delay that is not needed, or add some before it runs out.
    fn adjust(&mut self, pcm: &mut Vec<f32>) {
        self.since_shift += 1;
        let excess = self.excess();
        let silent = rms(pcm) < 0.004;
        let every = if excess > 60.0 || silent { 1 } else { 3 };
        if excess.abs() < 10.0 || self.since_shift < every {
            return;
        }
        let Some(lag) = pitch(pcm, silent || excess > 60.0) else {
            return;
        };
        if excess > 0.0 {
            shorten(pcm, lag);
            self.shifted(lag as f64);
        } else {
            lengthen(pcm, lag);
            self.shifted(-(lag as f64));
        }
    }
}

const OVERLAP: usize = 240;
const LAG: (usize, usize) = (120, 640);

/// The distance at which the start of `pcm` repeats itself best. None when it
/// does not repeat, unless `any` will do.
fn pitch(pcm: &[f32], any: bool) -> Option<usize> {
    let head = &pcm[..OVERLAP];
    let power: f32 = head.iter().map(|x| x * x).sum();
    let mut best = (0.0f32, LAG.1);
    for lag in (LAG.0..=LAG.1).step_by(2) {
        let tail = &pcm[lag..lag + OVERLAP];
        let mut cross = 0.0f32;
        let mut other = 0.0f32;
        for (a, b) in head.iter().zip(tail) {
            cross += a * b;
            other += b * b;
        }
        let alike = cross / (power * other).sqrt().max(1e-9);
        if alike > best.0 {
            best = (alike, lag);
        }
    }
    (any || best.0 > 0.6).then_some(best.1)
}

/// Blend from one sound into the start of another.
fn cross(from: &[f32], to: &mut [f32]) {
    let len = from.len() as f32;
    for (n, (from, to)) in from.iter().zip(to).enumerate() {
        let mix = n as f32 / len;
        *to = from * (1.0 - mix) + *to * mix;
    }
}

fn shorten(pcm: &mut Vec<f32>, lag: usize) {
    let head = pcm[..OVERLAP].to_vec();
    pcm.drain(..lag);
    cross(&head, pcm);
}

fn lengthen(pcm: &mut Vec<f32>, lag: usize) {
    let head = pcm[..lag].to_vec();
    let next = pcm[lag..lag + OVERLAP].to_vec();
    cross(&next, pcm);
    pcm.splice(..0, head);
}

fn fade(pcm: &mut [f32], rise: bool) {
    let len = pcm.len() as f32;
    for (n, sample) in pcm.iter_mut().enumerate() {
        let part = n as f32 / len;
        *sample *= if rise { part } else { 1.0 - part };
    }
}

/// Everyone who can be heard.
pub struct Speakers {
    all: HashMap<u32, Playout>,
    limiter: Limiter,
}

impl Speakers {
    pub fn new() -> Self {
        Self {
            all: HashMap::new(),
            limiter: Limiter::new(),
        }
    }

    pub fn clear(&mut self) {
        self.all.clear();
    }

    pub fn push(&mut self, arrived: Instant, packet: &[u8]) {
        let Ok(voice) = decode_voice(packet) else {
            return;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = self.all.entry(voice.speaker) {
            let Some(fresh) = Playout::new(arrived) else {
                return;
            };
            slot.insert(fresh);
        }
        if let Some(playout) = self.all.get_mut(&voice.speaker) {
            playout.push(arrived, voice);
        }
    }

    /// Mix the next 10 ms. `talking` hears about each speaker every time.
    pub fn mix(
        &mut self,
        now: Instant,
        levels: &HashMap<u32, Mix>,
        out: &mut [f32; FRAME],
        mut talking: impl FnMut(u32, bool),
    ) {
        out.fill(0.0);
        let mut pcm = [0.0f32; FRAME];
        self.all.retain(|id, playout| {
            let on = playout.pull(now, &mut pcm);
            talking(*id, on);
            let level = levels.get(id).copied().unwrap_or(Mix {
                gain: 1.0,
                quiet: false,
            });
            if on && !level.quiet {
                for (slot, sample) in out.iter_mut().zip(&pcm) {
                    *slot += sample * level.gain;
                }
            }
            on || now.saturating_duration_since(playout.heard) < FORGET
        });
        self.limiter.run(out);
    }

    /// Gaps filled in, and packets that came too late to play.
    pub fn health(&self) -> (u64, u64) {
        self.all.values().fold((0, 0), |sum, playout| {
            (sum.0 + playout.concealed, sum.1 + playout.late)
        })
    }
}
