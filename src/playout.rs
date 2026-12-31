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

/// Samples in one default packet, 20 ms.
pub const PACKET: usize = FRAME * 2;
/// Maximum Opus packet duration at 48 kHz, 60 ms.
const MAX_PACKET: usize = FRAME * 6;
/// Packets remembered when measuring a speaker's network at 20 ms cadence. Ten seconds of talk.
const HISTORY: usize = 500;
/// Maximum packets remembered (10 s at 10 ms packets).
const MAX_HISTORY: usize = 1000;
/// Target active-talk duration covered by `Cushion::seen` and loss averaging.
const HISTORY_MS: f64 = 10_000.0;
/// What an old measurement is worth nothing after. Clocks drift.
const STALE_MS: f64 = 30_000.0;
/// Cushion before anything has been measured.
const FIRST_TARGET_MS: f64 = 20.0;
const TARGET_MS: (f64, f64) = (10.0, 400.0);
/// Filled-in sound before a gap becomes silence, 60 ms.
const CONCEAL: usize = FRAME * 6;
/// Further behind than this is skipped instead of caught up with.
const SKIP_MS: f64 = 300.0;
/// Buffered audio kept for one speaker before dropping oldest, two seconds.
const QUEUE_SAMPLES: usize = RATE as usize * 2;
/// A speaker who said nothing for this long is forgotten.
const FORGET: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub struct Mix {
    pub gain: f32,
    pub quiet: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlayoutStats {
    pub concealed: u64,
    pub late: u64,
    pub jitter_ms: f32,
    pub target_ms: f32,
    pub loss_pct: f32,
}

/// How much later than the quickest packet the slow ones arrive.
struct Cushion {
    seen: VecDeque<(f64, f64)>,
    scratch: Vec<f64>,
    quickest: Option<f64>,
    target: f64,
    jitter_ms: f64,
    last: (f64, f64),
    /// Share of recent packets that never came, 0.0 to 1.0.
    lost: f64,
    /// Active packet duration in ms, used to scale history, FEC margin, and convergence.
    packet_ms: f64,
}

impl Cushion {
    fn new() -> Self {
        Self {
            seen: VecDeque::new(),
            scratch: Vec::with_capacity(MAX_HISTORY),
            quickest: None,
            target: FIRST_TARGET_MS,
            jitter_ms: 0.0,
            last: (f64::MIN, 0.0),
            lost: 0.0,
            packet_ms: 20.0,
        }
    }

    #[cfg(test)]
    fn note(&mut self, at: f64, trip: f64, missing: i64) {
        self.note_with(at, trip, missing, self.packet_ms);
    }

    /// `missing` is how many packets were skipped to get to this one, or -1 for
    /// one that was counted missing and came after all.
    ///
    /// `trip` is arrival minus the packet's end capture time. The two clocks are
    /// unrelated, so only differences between trips mean anything; measuring to
    /// packet end keeps 10 ms <-> 20 ms switches from looking like jitter.
    fn note_with(&mut self, at: f64, trip: f64, missing: i64, packet_ms: f64) {
        let packet_ms = packet_ms.clamp(FRAME as f64 / 48.0, MAX_PACKET as f64 / 48.0);
        self.packet_ms = packet_ms;
        let window = (HISTORY_MS / packet_ms).clamp(HISTORY as f64, MAX_HISTORY as f64);
        self.lost += (missing.min(5) as f64 - self.lost) / window;
        let (before, slower) = std::mem::replace(&mut self.last, (at, trip));
        let burst_ms = (packet_ms * 0.25).clamp(2.5, 5.0);
        // One stall delivers everything it held at once. That is one late
        // arrival, however many packets were behind it.
        if at - before < burst_ms && trip < slower {
            return;
        }
        self.seen.push_back((at, trip));
        // A path that just got faster should not keep the old slow trips.
        if let Some(prev) = self.quickest {
            if trip + 40.0 < prev {
                self.seen.retain(|&(_, old)| old <= trip + 30.0);
            }
        }
        let max_seen = window as usize;
        while self.seen.len() > max_seen
            || self
                .seen
                .front()
                .is_some_and(|(then, _)| at - then > STALE_MS)
        {
            self.seen.pop_front();
        }
        self.scratch.clear();
        self.scratch.extend(self.seen.iter().map(|(_, trip)| *trip));
        let slow = (self.scratch.len() * 985 / 1000).min(self.scratch.len() - 1);
        let (_, slow, _) = self.scratch.select_nth_unstable_by(slow, f64::total_cmp);
        let slow = *slow;
        let quickest = self.scratch.iter().copied().fold(f64::MAX, f64::min);
        self.quickest = Some(quickest);
        self.jitter_ms = (slow - quickest).max(0.0);
        // A lost packet is rebuilt from the next one, which arrives one packet
        // duration later. That margin is worth waiting for only under loss.
        let copy = if self.lost > 0.005 { packet_ms } else { 0.0 };
        let measured = (slow - quickest + 5.0 + copy).clamp(TARGET_MS.0, TARGET_MS.1);
        // Converge quickly on clean networks (~400 ms); otherwise wait ~1 s before shrinking.
        let ready = if self.lost < 0.005 {
            (400.0 / packet_ms).round().max(1.0) as usize
        } else {
            (1000.0 / packet_ms).round().max(1.0) as usize
        };
        self.target = if self.seen.len() < ready {
            measured.max(self.target)
        } else {
            measured
        };
    }
}

struct Waiting {
    /// Capture time in samples, not wrapped.
    at: i64,
    /// Packet duration in 48 kHz samples.
    dur: usize,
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
    decode_buf: Vec<f32>,
    work_buf: Vec<f32>,
    last_packet_samples: usize,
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
    since_shift_samples: usize,
    heard: Instant,
    pub concealed: u64,
    pub late: u64,
}

impl Playout {
    pub fn new(now: Instant) -> Option<Self> {
        Some(Self {
            decoder: Decoder::new(RATE, Channels::Mono).ok()?,
            decode_buf: vec![0.0; MAX_PACKET],
            work_buf: Vec::with_capacity(MAX_PACKET),
            last_packet_samples: PACKET,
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
            since_shift_samples: 0,
            heard: now,
            concealed: 0,
            late: 0,
        })
    }

    pub fn target_ms(&self) -> f64 {
        self.cushion.target
    }

    pub fn jitter_ms(&self) -> f64 {
        self.cushion.jitter_ms
    }

    pub fn loss_rate(&self) -> f64 {
        self.cushion.lost.clamp(0.0, 1.0)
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
        let dur = opus_packet_samples(&packet.payload)
            .unwrap_or(self.last_packet_samples)
            .clamp(FRAME, MAX_PACKET);
        // Speech from just before the talker was noticed is sent late on
        // purpose, and a phrase-end tail packet may be padded early. Neither
        // reflects the network.
        if packet.flags & (VOICE_EARLY | VOICE_LAST) == 0 {
            self.cushion.note_with(
                arrived,
                arrived - (at + dur as i64) as f64 / 48.0,
                if seq > newest { seq - newest - 1 } else { -1 },
                dur as f64 / 48.0,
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
                dur,
                arrived,
                last: packet.flags & VOICE_LAST != 0,
                payload: packet.payload,
            },
        );
        while self.waiting.len() > 33
            && self.waiting.values().map(|w| w.dur).sum::<usize>() > QUEUE_SAMPLES
        {
            // The speakers stopped asking, as when a device is switched. What
            // is dropped is gone, so playback carries on from what is left.
            if let Some((seq, gone)) = self.waiting.pop_first() {
                if seq >= self.next {
                    self.next = seq + 1;
                    self.end = gone.at + gone.dur.clamp(FRAME, MAX_PACKET) as i64;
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
        let first_dur = first.dur.clamp(FRAME, MAX_PACKET);
        let due = match self.cushion.quickest {
            Some(trip) => (first.at + first_dur as i64) as f64 / 48.0 + trip,
            None => first.arrived,
        } + self.cushion.target;
        if now < due {
            return false;
        }
        self.next = *seq;
        self.end = first.at;
        self.last_packet_samples = first_dur;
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
        let step_ms = self.last_packet_samples.clamp(FRAME, MAX_PACKET) as f64 / 48.0;
        self.behind.push_back(now - (playing + step_ms) - trip);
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
        self.since_shift_samples = 0;
    }

    fn decode(&mut self) {
        let Some((&seq, ahead)) = self.waiting.first_key_value() else {
            self.wait_for_late();
            return;
        };
        let missing = seq - self.next;
        let ahead_dur = ahead.dur.clamp(FRAME, MAX_PACKET);
        let base_step = self.last_packet_samples.clamp(FRAME, MAX_PACKET);
        let step = if missing > 0 && ahead.at - self.end == missing * ahead_dur as i64 {
            ahead_dur
        } else {
            base_step
        };
        let pause_step = step.max(ahead_dur);
        // More time passed than the missing packets can hold: the talker
        // paused, and the packet that said so was lost.
        if ahead.at - self.end >= (missing + 1) * pause_step as i64 {
            self.stop();
            return;
        }
        if missing > 0 {
            // Some of the hole may already be filled.
            let owed = step - self.filled.min(step);
            if missing == 1 && owed == step {
                // The packet after a lost one carries a copy of it.
                let copy = &ahead.payload;
                let buf = &mut self.decode_buf[..step];
                if let Ok(n) = self.decoder.decode_float(copy, buf, true) {
                    if n > 0 {
                        self.pcm.extend(buf[..n].iter().copied());
                        self.next += 1;
                        self.end += n as i64;
                        return;
                    }
                }
            }
            self.filled = self.filled.saturating_sub(step);
            self.next += 1;
            self.end += step as i64;
            if owed > 0 {
                self.conceal(owed);
            }
            return;
        }
        let from = (self.excess() > SKIP_MS).then(|| self.skip()).flatten();
        let Some((seq, packet)) = self.waiting.pop_first() else {
            return;
        };
        let n = self.decode_payload(&packet.payload);
        self.next = seq + 1;
        self.end = packet.at + n as i64;
        self.filled = 0;
        let mut last = packet.last;
        let mut pcm = std::mem::take(&mut self.work_buf);
        pcm.clear();
        pcm.extend_from_slice(&self.decode_buf[..n]);
        match from {
            Some(from) => cross(&from[..OVERLAP.min(from.len())], &mut pcm),
            None => self.adjust(&mut pcm, &mut last),
        }
        if std::mem::take(&mut self.fresh) {
            let rise = (FRAME / 4).min(pcm.len());
            fade(&mut pcm[..rise], true);
        }
        if last {
            let fall = (FRAME / 2).min(pcm.len());
            let start = pcm.len() - fall;
            fade(&mut pcm[start..], false);
            self.say = Say::Ending;
        }
        self.pcm.extend(pcm.iter().copied());
        self.work_buf = pcm;
    }

    /// Decodes `payload` into `self.decode_buf`, returning the exact decoded sample count.
    fn decode_payload(&mut self, payload: &[u8]) -> usize {
        match self
            .decoder
            .decode_float(payload, &mut self.decode_buf, false)
        {
            Ok(n) if n > 0 && n <= MAX_PACKET => {
                self.last_packet_samples = n;
                n
            }
            _ => {
                let fallback = self.last_packet_samples.clamp(FRAME, MAX_PACKET);
                self.decode_buf[..fallback].fill(0.0);
                fallback
            }
        }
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

    fn conceal(&mut self, mut samples: usize) {
        self.concealed += 1;
        while samples > 0 {
            // libopus PLC requires valid frame durations (10, 20, 40, or 60 ms).
            let chunk = if samples >= MAX_PACKET {
                MAX_PACKET
            } else if samples >= FRAME * 4 {
                FRAME * 4
            } else if samples >= PACKET {
                PACKET
            } else if samples >= FRAME {
                FRAME
            } else {
                samples
            };
            let buf = &mut self.decode_buf[..chunk];
            if self.decoder.decode_float(&[], buf, false).is_err() {
                buf.fill(0.0);
            }
            self.pcm.extend(buf.iter().copied());
            samples -= chunk;
        }
    }

    fn stop(&mut self) {
        let buf = &mut self.decode_buf[..FRAME];
        if self.decoder.decode_float(&[], buf, false).is_err() {
            buf.fill(0.0);
        }
        fade(buf, false);
        self.pcm.extend(buf.iter().copied());
        self.say = Say::Ending;
    }

    /// After a long stall the past is not worth hearing. Go to the present, and
    /// return the sound that would have come next so the two can be blended.
    fn skip(&mut self) -> Option<Vec<f32>> {
        let step = self.last_packet_samples.clamp(FRAME, MAX_PACKET);
        let step_ms = step as f64 / 48.0;
        let packets = (self.excess() / step_ms) as usize;
        let packets = packets.min(self.waiting.len().saturating_sub(1));
        let mut from = None;
        let mut skipped_samples = 0usize;
        for _ in 0..packets {
            // The decoder has to hear them to sound right on the one after.
            if let Some((_, packet)) = self.waiting.pop_first() {
                let n = self.decode_payload(&packet.payload);
                skipped_samples += n;
                if from.is_none() {
                    from = Some(self.decode_buf[..n].to_vec());
                }
            }
        }
        self.late += packets as u64;
        self.shifted(skipped_samples as f64);
        from
    }

    /// Take back delay that is not needed, or add some before it runs out.
    fn adjust(&mut self, pcm: &mut Vec<f32>, last: &mut bool) {
        self.since_shift_samples = self.since_shift_samples.saturating_add(pcm.len());
        let excess = self.excess();
        let silent = rms(pcm) < 0.004;
        let every = if excess > 60.0 || silent {
            PACKET
        } else {
            PACKET * 3
        };
        let shorten_min = if silent { 4.0 } else { 6.0 };
        let want_shorten = excess >= shorten_min;
        let want_lengthen = excess <= -10.0;
        if (!want_shorten && !want_lengthen) || self.since_shift_samples < every {
            return;
        }
        // 10 ms packets are shorter than LAG.1 + OVERLAP; coalesce one contiguous
        // queued packet only when a shift is due so low-pitch voices can be trimmed
        // or lengthened cleanly with zero steady-state lookahead.
        if pcm.len() < LAG.1 + OVERLAP
            && !*last
            && self
                .waiting
                .first_key_value()
                .is_some_and(|(&seq, next)| seq == self.next && next.at == self.end)
        {
            if let Some((seq, next)) = self.waiting.pop_first() {
                let n = self.decode_payload(&next.payload);
                self.next = seq + 1;
                self.end = next.at + n as i64;
                self.filled = 0;
                self.since_shift_samples = self.since_shift_samples.saturating_add(n);
                pcm.extend_from_slice(&self.decode_buf[..n]);
                *last = next.last;
            }
        }
        if pcm.len() < LAG.1 + OVERLAP {
            return;
        }
        let silent = rms(pcm) < 0.004;
        let Some(mut lag) = pitch(pcm, silent || excess > 60.0) else {
            return;
        };
        if want_shorten {
            // Never cut below `target`, avoiding self-inflicted stalls on tight LAN links.
            let max_cut = (excess * 48.0).floor().max(0.0) as usize;
            let has_next = !*last
                && self
                    .waiting
                    .first_key_value()
                    .is_some_and(|(&seq, next)| seq == self.next && next.at == self.end);
            let keep_floor = if has_next {
                OVERLAP
            } else {
                FRAME.saturating_sub(self.pcm.len()).max(OVERLAP)
            };
            let buf_cap = pcm.len().saturating_sub(keep_floor);
            if silent {
                lag = lag.min(max_cut).min(buf_cap);
                if lag == 0 {
                    return;
                }
            } else if lag > max_cut || lag > buf_cap {
                return;
            }
            shorten(pcm, lag);
            self.shifted(lag as f64);
        } else {
            lag = lag.min(pcm.len().saturating_sub(OVERLAP));
            if lag == 0 {
                return;
            }
            lengthen(pcm, lag);
            self.shifted(-(lag as f64));
        }
    }
}

/// Duration of an Opus packet in 48 kHz samples from its RFC 6716 TOC byte.
fn opus_packet_samples(payload: &[u8]) -> Option<usize> {
    let &toc = payload.first()?;
    let config = toc >> 3;
    let frame_samples = match config {
        // SILK-only: 10, 20, 40, 60 ms.
        0..=11 => match config & 3 {
            0 => FRAME,
            1 => PACKET,
            2 => FRAME * 4,
            _ => MAX_PACKET,
        },
        // Hybrid: 10 or 20 ms.
        12..=15 => {
            if config & 1 == 0 {
                FRAME
            } else {
                PACKET
            }
        }
        // CELT-only: 2.5, 5, 10, 20 ms.
        _ => match config & 3 {
            0 => FRAME / 4,
            1 => FRAME / 2,
            2 => FRAME,
            _ => PACKET,
        },
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => usize::from(*payload.get(1)? & 0x3F),
    };
    if count == 0 {
        return None;
    }
    let total = frame_samples.checked_mul(count)?;
    (total <= MAX_PACKET).then_some(total)
}

const OVERLAP: usize = 240;
const LAG: (usize, usize) = (120, 640);

/// The distance at which the start of `pcm` repeats itself best. None when it
/// does not repeat, unless `any` will do.
fn pitch(pcm: &[f32], any: bool) -> Option<usize> {
    if pcm.len() < LAG.1 + OVERLAP {
        return None;
    }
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
    let len = from.len().min(to.len());
    if len == 0 {
        return;
    }
    let denom = len as f32;
    for (n, (from, to)) in from.iter().zip(to.iter_mut()).enumerate() {
        let mix = n as f32 / denom;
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
    if pcm.is_empty() {
        return;
    }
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
    #[cfg(test)]
    pub fn health(&self) -> (u64, u64) {
        self.all.values().fold((0, 0), |sum, playout| {
            (sum.0 + playout.concealed, sum.1 + playout.late)
        })
    }

    /// Aggregated playout health and worst-case jitter/target/loss across speakers.
    pub fn stats(&self) -> PlayoutStats {
        let mut out = PlayoutStats::default();
        for playout in self.all.values() {
            out.concealed += playout.concealed;
            out.late += playout.late;
            out.jitter_ms = out.jitter_ms.max(playout.jitter_ms() as f32);
            out.target_ms = out.target_ms.max(playout.target_ms() as f32);
            out.loss_pct = out.loss_pct.max((playout.loss_rate() * 100.0) as f32);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magnum_opus::{Application, Bitrate, Encoder};
    use ryme_proto::encode_voice;

    fn make_encoder() -> Encoder {
        let mut enc = Encoder::new(RATE, Channels::Mono, Application::Voip).unwrap();
        enc.set_bitrate(Bitrate::Bits(64_000)).unwrap();
        enc.set_inband_fec(true).unwrap();
        enc.set_packet_loss_perc(10).unwrap();
        enc
    }

    fn encode_packet(
        enc: &mut Encoder,
        speaker: u32,
        seq: u32,
        ts: u32,
        flags: u8,
        samples: usize,
    ) -> VoicePacket {
        let pcm: Vec<f32> = (0..samples)
            .map(|n| {
                0.25 * ((ts as f32 + n as f32) * 240.0 * std::f32::consts::TAU / RATE as f32).sin()
            })
            .collect();
        let mut opus = [0u8; 1000];
        let size = enc.encode_float(&pcm, &mut opus).unwrap();
        VoicePacket {
            speaker,
            seq,
            timestamp: ts,
            flags,
            payload: opus[..size].to_vec(),
        }
    }

    #[test]
    fn cushion_tight_floors_and_fast_zero_loss_convergence() {
        let mut c = Cushion::new();
        assert_eq!(c.target, FIRST_TARGET_MS);
        for i in 0..25u32 {
            c.note(i as f64 * 20.0, 30.0, 0);
        }
        assert!(
            c.target <= TARGET_MS.0 + 0.5,
            "expected tight floor <= 10.5 ms, got {}",
            c.target
        );
        assert_eq!(c.jitter_ms, 0.0);

        // With packet loss above threshold, FEC margin (+20 ms) applies and shrinking waits 50 packets.
        let mut lossy = Cushion::new();
        for i in 0..30u32 {
            lossy.note(i as f64 * 20.0, 30.0, 1);
        }
        assert!(
            lossy.target >= 25.0,
            "expected FEC margin, got {}",
            lossy.target
        );
    }

    #[test]
    fn cushion_reuses_scratch_buffer_across_updates() {
        let mut c = Cushion::new();
        let initial_cap = c.scratch.capacity();
        assert!(initial_cap >= HISTORY);
        for i in 0..1_000u32 {
            c.note(i as f64 * 20.0, 20.0 + (i % 7) as f64, 0);
        }
        assert_eq!(c.scratch.capacity(), initial_cap);
        assert!(c.jitter_ms > 0.0);
    }

    #[test]
    fn playout_decodes_10ms_20ms_and_mixed_streams() {
        for schedule in [
            vec![FRAME; 40],
            vec![PACKET; 25],
            [vec![PACKET; 10], vec![FRAME; 20], vec![PACKET; 10]].concat(),
        ] {
            let mut enc = make_encoder();
            let begin = Instant::now();
            let mut playout = Playout::new(begin).unwrap();
            let mut ts = 0u32;
            let mut events = Vec::new();
            for (seq, &dur) in schedule.iter().enumerate() {
                let flags = if seq + 1 == schedule.len() {
                    VOICE_LAST
                } else {
                    0
                };
                let pkt = encode_packet(&mut enc, 0, seq as u32, ts, flags, dur);
                let send_ms = ts as f64 / 48.0 + dur as f64 / 48.0;
                events.push((send_ms + 15.0, pkt));
                ts += dur as u32;
            }
            let total_ms = (ts as f64 / 48.0) as u64 + 120;
            let mut idx = 0usize;
            let mut energy = 0.0f32;
            for ms in (0..total_ms).step_by(10) {
                let now = begin + Duration::from_millis(ms);
                while idx < events.len() && events[idx].0 <= ms as f64 {
                    playout.push(now, events[idx].1.clone());
                    idx += 1;
                }
                let mut out = [0.0f32; FRAME];
                if playout.pull(now, &mut out) {
                    energy = energy.max(rms(&out));
                }
            }
            assert!(energy > 0.08, "stream {schedule:?} was silent: {energy}");
            assert_eq!(playout.concealed, 0, "unexpected conceal on {schedule:?}");
        }
    }

    #[test]
    fn playout_recovers_single_loss_with_fec_for_10ms_and_20ms() {
        for dur in [FRAME, PACKET] {
            let mut enc = make_encoder();
            let begin = Instant::now();
            let mut playout = Playout::new(begin).unwrap();
            let drop_seq = 12usize;
            let count = 30usize;
            let mut events = Vec::new();
            for seq in 0..count {
                let flags = if seq + 1 == count { VOICE_LAST } else { 0 };
                let pkt = encode_packet(&mut enc, 0, seq as u32, (seq * dur) as u32, flags, dur);
                if seq != drop_seq {
                    let arrive_ms = ((seq + 1) * dur) as f64 / 48.0 + 15.0;
                    events.push((arrive_ms, pkt));
                }
            }
            let total_ms = ((count * dur) as f64 / 48.0) as u64 + 120;
            let mut idx = 0usize;
            let mut pulled = Vec::new();
            for ms in (0..total_ms).step_by(10) {
                let now = begin + Duration::from_millis(ms);
                while idx < events.len() && events[idx].0 <= ms as f64 {
                    playout.push(now, events[idx].1.clone());
                    idx += 1;
                }
                let mut out = [0.0f32; FRAME];
                if playout.pull(now, &mut out) {
                    pulled.extend_from_slice(&out);
                }
            }
            assert_eq!(
                playout.concealed, 0,
                "single loss at duration {dur} should be recovered by FEC"
            );
            assert!(
                rms(&pulled) > 0.08,
                "recovered stream too quiet for dur {dur}"
            );
        }
    }

    #[test]
    fn playout_short_packet_adjust_and_fade_never_panic() {
        let begin = Instant::now();
        let mut playout = Playout::new(begin).unwrap();
        for _ in 0..10 {
            playout.behind.push_back(80.0);
        }
        for len in [0usize, 120, 480, 600] {
            let mut pcm = vec![0.1f32; len];
            let mut last = false;
            playout.adjust(&mut pcm, &mut last);
            assert_eq!(pcm.len(), len);
            assert_eq!(pitch(&pcm, true), None);
            fade(&mut pcm, true);
            fade(&mut pcm, false);
        }
        let mut dst = [0.5f32; 10];
        cross(&[], &mut dst);
        assert_eq!(dst, [0.5f32; 10]);
    }

    #[test]
    fn playout_stats_aggregates_speakers_and_keeps_health() {
        let mut speakers = Speakers::new();
        assert_eq!(speakers.stats(), PlayoutStats::default());
        assert_eq!(speakers.health(), (0, 0));

        let mut enc1 = make_encoder();
        let mut enc2 = make_encoder();
        let begin = Instant::now();
        for seq in 0..10u32 {
            let p1 = encode_packet(&mut enc1, 1, seq, seq * PACKET as u32, 0, PACKET);
            let p2 = encode_packet(&mut enc2, 2, seq, seq * PACKET as u32, 0, PACKET);
            let t1 = begin + Duration::from_millis(seq as u64 * 20 + 20);
            let t2 = begin
                + Duration::from_millis(seq as u64 * 20 + 20 + if seq % 2 == 0 { 15 } else { 0 });
            speakers.push(t1, &encode_voice(&p1).unwrap());
            speakers.push(t2, &encode_voice(&p2).unwrap());
        }
        let stats = speakers.stats();
        assert_eq!(speakers.health(), (stats.concealed, stats.late));
        assert!(
            stats.jitter_ms >= 10.0,
            "expected jitter from speaker 2: {stats:?}"
        );
        assert!(stats.target_ms >= 20.0, "expected target_ms: {stats:?}");
    }

    #[test]
    fn speakers_forgets_stale_silent_speaker() {
        let mut speakers = Speakers::new();
        let mut enc = make_encoder();
        let begin = Instant::now();
        let pkt = encode_packet(&mut enc, 7, 0, 0, VOICE_LAST, PACKET);
        speakers.push(begin, &encode_voice(&pkt).unwrap());
        assert_eq!(speakers.all.len(), 1);

        let mut out = [0.0f32; FRAME];
        let after = begin + FORGET + Duration::from_secs(1);
        speakers.mix(after, &HashMap::new(), &mut out, |_, _| {});
        // First pull starts playing the pending packet; finish it so speaker becomes inactive.
        let mut more = after;
        for _ in 0..10 {
            more += Duration::from_millis(10);
            speakers.mix(more, &HashMap::new(), &mut out, |_, _| {});
        }
        assert!(speakers.all.is_empty(), "stale speaker should be forgotten");
    }

    #[test]
    fn opus_packet_samples_parses_10ms_20ms_and_edge_cases() {
        let mut enc = make_encoder();
        let p10 = encode_packet(&mut enc, 0, 0, 0, 0, FRAME);
        let p20 = encode_packet(&mut enc, 0, 1, FRAME as u32, 0, PACKET);
        assert_eq!(opus_packet_samples(&p10.payload), Some(FRAME));
        assert_eq!(opus_packet_samples(&p20.payload), Some(PACKET));
        // SILK 40 ms (config 10), 60 ms (config 11), two 10 ms frames (config 8, code 1).
        assert_eq!(opus_packet_samples(&[0x50]), Some(FRAME * 4));
        assert_eq!(opus_packet_samples(&[0x58]), Some(MAX_PACKET));
        assert_eq!(opus_packet_samples(&[0x41]), Some(PACKET));
        // Truncated/invalid code-3 packets, empty payload, and > 60 ms totals.
        assert_eq!(opus_packet_samples(&[]), None);
        assert_eq!(opus_packet_samples(&[0x03]), None);
        assert_eq!(opus_packet_samples(&[0x03, 0x00]), None);
        assert_eq!(opus_packet_samples(&[0x5B, 0x02]), None);
    }

    #[test]
    fn cushion_scales_margin_convergence_and_burst_filter_for_10ms_and_20ms() {
        // Clean convergence is ~400 ms (40 packets at 10 ms, 20 packets at 20 ms).
        let mut clean10 = Cushion::new();
        for i in 0..25u32 {
            clean10.note_with(i as f64 * 10.0, 15.0, 0, 10.0);
        }
        assert_eq!(clean10.target, FIRST_TARGET_MS);
        for i in 25..45u32 {
            clean10.note_with(i as f64 * 10.0, 15.0, 0, 10.0);
        }
        assert!(
            (clean10.target - TARGET_MS.0).abs() < 0.01,
            "10 ms clean target should converge to floor, got {}",
            clean10.target
        );

        // Lossy convergence is ~1 s (100 packets at 10 ms, 50 at 20 ms) and FEC margin scales.
        let mut lossy10 = Cushion::new();
        for i in 0..60u32 {
            lossy10.note_with(i as f64 * 10.0, 30.0, 1, 10.0);
        }
        assert!(
            lossy10.target >= FIRST_TARGET_MS,
            "10 ms lossy should wait 1 s before shrinking, got {}",
            lossy10.target
        );
        for i in 60..110u32 {
            lossy10.note_with(i as f64 * 10.0, 30.0, 1, 10.0);
        }
        let mut lossy20 = Cushion::new();
        for i in 0..60u32 {
            lossy20.note_with(i as f64 * 20.0, 30.0, 1, 20.0);
        }
        assert!(
            (lossy10.target - 15.0).abs() < 0.01,
            "expected 10 ms FEC target 15.0 ms, got {}",
            lossy10.target
        );
        assert!(
            (lossy20.target - 25.0).abs() < 0.01,
            "expected 20 ms FEC target 25.0 ms, got {}",
            lossy20.target
        );
        assert!(lossy10.target < lossy20.target);

        // Burst filter scales with packet duration (2.5 ms at 10 ms vs 5.0 ms at 20 ms).
        let mut burst10 = Cushion::new();
        burst10.note_with(0.0, 20.0, 0, 10.0);
        burst10.note_with(3.0, 10.0, 0, 10.0);
        assert_eq!(burst10.seen.len(), 2);
        assert_eq!(burst10.quickest, Some(10.0));

        let mut burst20 = Cushion::new();
        burst20.note_with(0.0, 20.0, 0, 20.0);
        burst20.note_with(3.0, 10.0, 0, 20.0);
        assert_eq!(burst20.seen.len(), 1);
        assert_eq!(burst20.quickest, Some(20.0));

        // History window holds 10 s of talk at both cadences (1000 @ 10 ms, 500 @ 20 ms).
        let mut hist10 = Cushion::new();
        let mut hist20 = Cushion::new();
        for i in 0..1_200u32 {
            hist10.note_with(i as f64 * 10.0, 10.0, 0, 10.0);
            hist20.note_with(i as f64 * 20.0, 10.0, 0, 20.0);
        }
        assert_eq!(hist10.seen.len(), MAX_HISTORY);
        assert_eq!(hist20.seen.len(), HISTORY);
    }

    #[test]
    fn playout_10ms_adjust_trims_excess_latency() {
        let mut enc = make_encoder();
        let begin = Instant::now();
        let mut playout = Playout::new(begin).unwrap();
        let count = 120usize;
        let mut events = Vec::with_capacity(count);
        for seq in 0..count {
            let flags = if seq + 1 == count { VOICE_LAST } else { 0 };
            let pkt = encode_packet(&mut enc, 0, seq as u32, (seq * FRAME) as u32, flags, FRAME);
            let arrive_ms = (seq + 1) as f64 * 10.0 + 1.0;
            events.push((arrive_ms, pkt));
        }

        let mut idx = 0usize;
        let mut initial_behind = None;
        let mut settled_behind = None;
        for ms in (0..=1_350u64).step_by(10) {
            let now = begin + Duration::from_millis(ms);
            while idx < events.len() && events[idx].0 <= ms as f64 {
                let arrived = begin + Duration::from_secs_f64(events[idx].0 / 1000.0);
                playout.push(arrived, events[idx].1.clone());
                idx += 1;
            }
            // Hold off initial pulls until 60 ms so ~49 ms of excess accumulates.
            if ms < 60 {
                continue;
            }
            let mut out = [0.0f32; FRAME];
            if playout.pull(now, &mut out) && matches!(playout.say, Say::Talking) {
                if let Some(&b) = playout.behind.back() {
                    if initial_behind.is_none() {
                        initial_behind = Some(b);
                    }
                    if ms == 1_100 {
                        settled_behind = Some(b);
                    }
                }
            }
        }
        let initial = initial_behind.expect("missing initial behind sample");
        let settled = settled_behind.expect("missing settled behind sample");
        assert!(
            initial > 45.0,
            "expected initial excess > 45 ms, got {initial}"
        );
        assert!(
            settled < 18.0,
            "10 ms adjust() failed to trim excess: {initial:.1} ms -> {settled:.1} ms"
        );
        assert_eq!(playout.concealed, 0);
        assert_eq!(playout.late, 0);
    }

    #[test]
    fn multi_phrase_clean_lan_zero_concealed_and_10ms_beats_20ms() {
        let run_lan = |dur: usize| -> (f64, u64, u64) {
            let mut enc = make_encoder();
            let begin = Instant::now();
            let mut playout = Playout::new(begin).unwrap();
            let mut events = Vec::new();
            let mut seq = 0u32;
            let pre_packets = (FRAME * 4) / dur;
            for phrase in 0..5u64 {
                let base_ms = 400 + phrase * 2_200;
                // Four 10 ms pre-roll frames sent together at phrase onset.
                for p in 0..pre_packets {
                    let ts_ms = base_ms + (p * dur / 48) as u64;
                    let flags = if p + 1 < pre_packets { VOICE_EARLY } else { 0 };
                    let pkt = encode_packet(&mut enc, 0, seq, (ts_ms * 48) as u32, flags, dur);
                    events.push((base_ms as f64 + 40.0 + 1.0, pkt));
                    seq += 1;
                }
                let dur_ms = (dur / 48) as u64;
                let mut offset = 40u64;
                while offset < 1_600 {
                    let ts_ms = base_ms + offset;
                    let pkt = encode_packet(&mut enc, 0, seq, (ts_ms * 48) as u32, 0, dur);
                    events.push((ts_ms as f64 + dur_ms as f64 + 1.0, pkt));
                    seq += 1;
                    offset += dur_ms;
                }
                let end_ms = base_ms + 1_600;
                let last = encode_packet(&mut enc, 0, seq, (end_ms * 48) as u32, VOICE_LAST, dur);
                events.push((end_ms as f64 + dur_ms as f64 + 1.0, last));
                seq += 1;
            }
            events.sort_by(|a, b| a.0.total_cmp(&b.0));

            let mut idx = 0usize;
            let mut lags = Vec::new();
            for ms in (0..=11_500u64).step_by(10) {
                let now = begin + Duration::from_millis(ms);
                while idx < events.len() && events[idx].0 <= ms as f64 {
                    let arrived = begin + Duration::from_secs_f64(events[idx].0 / 1000.0);
                    playout.push(arrived, events[idx].1.clone());
                    idx += 1;
                }
                let mut out = [0.0f32; FRAME];
                if playout.pull(now, &mut out) && matches!(playout.say, Say::Talking) {
                    let played_ms =
                        (playout.end - playout.pcm.len() as i64 - FRAME as i64) as f64 / 48.0;
                    lags.push(ms as f64 - played_ms);
                }
            }
            lags.sort_by(f64::total_cmp);
            assert!(!lags.is_empty());
            (lags[lags.len() / 2], playout.concealed, playout.late)
        };

        let (p50_10, concealed_10, late_10) = run_lan(FRAME);
        let (p50_20, concealed_20, late_20) = run_lan(PACKET);
        assert_eq!(concealed_10, 0, "10 ms clean LAN should have 0 concealed");
        assert_eq!(concealed_20, 0, "20 ms clean LAN should have 0 concealed");
        assert_eq!(late_10, 0);
        assert_eq!(late_20, 0);
        assert!(
            p50_10 < p50_20,
            "10 ms p50 ({p50_10:.1} ms) must be lower than 20 ms p50 ({p50_20:.1} ms)"
        );
    }

    #[test]
    fn interop_ms20_ms10_switch_keeps_zero_fake_jitter() {
        let mut enc = make_encoder();
        let begin = Instant::now();
        let mut playout = Playout::new(begin).unwrap();
        let mut seq = 0u32;
        let mut ts = 0u32;
        for (dur, count) in [(PACKET, 30), (FRAME, 60), (PACKET, 30)] {
            for _ in 0..count {
                let pkt = encode_packet(&mut enc, 0, seq, ts, 0, dur);
                let arrived = begin + Duration::from_millis((ts as u64 + dur as u64) / 48 + 1);
                playout.push(arrived, pkt);
                seq += 1;
                ts += dur as u32;
            }
        }
        assert!(
            playout.jitter_ms() < 0.01,
            "expected zero fake jitter across Ms20<->Ms10 switch, got {}",
            playout.jitter_ms()
        );
        assert!(
            (playout.target_ms() - TARGET_MS.0).abs() < 0.01,
            "expected target floor 10.0 ms, got {}",
            playout.target_ms()
        );
    }
}
