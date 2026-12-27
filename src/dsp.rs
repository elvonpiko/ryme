//! Small signal tools used by both directions.

use std::f64::consts::PI;

pub const RATE: u32 = 48_000;
/// 10 ms at 48 kHz.
pub const FRAME: usize = 480;

pub fn rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    (frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32).sqrt()
}

pub fn peak(frame: &[f32]) -> f32 {
    frame
        .iter()
        .fold(0.0f32, |peak, sample| peak.max(sample.abs()))
}

/// Input samples on each side of the point being computed.
const SIDE: usize = 24;
const PHASES: usize = 256;

/// Converts between device rates with a windowed sinc. Straight lines between
/// samples are cheaper, but they fold the top of a voice back into it as hiss.
pub struct Rate {
    step: f64,
    pos: f64,
    side: usize,
    held: Vec<f32>,
    table: Vec<f32>,
}

impl Rate {
    pub fn new(from: u32, to: u32) -> Self {
        let (from, to) = (from.max(1), to.max(1));
        let step = f64::from(from) / f64::from(to);
        if from == to {
            return Self {
                step,
                pos: 0.0,
                side: 0,
                held: Vec::new(),
                table: Vec::new(),
            };
        }
        // Going down, the filter also has to remove what the new rate cannot hold.
        let narrow = step.max(1.0);
        let side = (SIDE as f64 * narrow).ceil() as usize;
        let cutoff = 0.94 / narrow;
        let mut table = Vec::with_capacity((PHASES + 1) * side * 2);
        for phase in 0..=PHASES {
            let start = table.len();
            for tap in 0..side * 2 {
                let t = tap as f64 - (side as f64 - 1.0) - phase as f64 / PHASES as f64;
                let x = PI * cutoff * t;
                let sinc = if x.abs() < 1e-9 { 1.0 } else { x.sin() / x };
                let w = PI * (t / side as f64).clamp(-1.0, 1.0);
                let window = 0.42 + 0.5 * w.cos() + 0.08 * (2.0 * w).cos();
                table.push((sinc * window) as f32);
            }
            let sum: f32 = table[start..].iter().sum();
            for tap in &mut table[start..] {
                *tap /= sum;
            }
        }
        Self {
            step,
            pos: (side - 1) as f64,
            side,
            held: vec![0.0; side - 1],
            table,
        }
    }

    pub fn convert(&mut self, input: &[f32], output: &mut Vec<f32>) {
        if self.side == 0 {
            output.extend_from_slice(input);
            return;
        }
        self.held.extend_from_slice(input);
        let taps = self.side * 2;
        while self.pos as usize + self.side < self.held.len() {
            let index = self.pos as usize;
            let phase = (self.pos - index as f64) * PHASES as f64;
            let row = phase as usize;
            let blend = (phase - row as f64) as f32;
            let low = &self.table[row * taps..][..taps];
            let high = &self.table[(row + 1) * taps..][..taps];
            let around = &self.held[index + 1 - self.side..][..taps];
            let mut sum = 0.0f32;
            for tap in 0..taps {
                sum += around[tap] * (low[tap] + (high[tap] - low[tap]) * blend);
            }
            output.push(sum);
            self.pos += self.step;
        }
        let drop = (self.pos as usize + 1 - self.side).min(self.held.len());
        self.held.drain(..drop);
        self.pos -= drop as f64;
    }
}

/// Removes desk thumps, fan rumble and mains hum below the voice.
pub struct HighPass {
    b: [f32; 3],
    a: [f32; 2],
    x: [f32; 2],
    y: [f32; 2],
}

impl HighPass {
    pub fn new(hz: f64) -> Self {
        let w = 2.0 * PI * hz / f64::from(RATE);
        let alpha = w.sin() / std::f64::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        let side = ((1.0 + w.cos()) / 2.0 / a0) as f32;
        Self {
            b: [side, -2.0 * side, side],
            a: [(-2.0 * w.cos() / a0) as f32, ((1.0 - alpha) / a0) as f32],
            x: [0.0; 2],
            y: [0.0; 2],
        }
    }

    pub fn run(&mut self, frame: &mut [f32]) {
        for sample in frame {
            let x = *sample;
            let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
                - self.a[0] * self.y[0]
                - self.a[1] * self.y[1];
            self.x = [x, self.x[0]];
            self.y = [y, self.y[0]];
            *sample = y;
        }
    }
}

const CEILING: f32 = 0.9;
/// One millisecond.
const STEP: usize = 48;

/// Turns the level down around a peak. Bending the peak itself is what makes a
/// loud voice sound broken.
pub struct Limiter {
    gain: f32,
}

impl Limiter {
    pub fn new() -> Self {
        Self { gain: 1.0 }
    }

    /// `frame` is a whole number of milliseconds.
    pub fn run(&mut self, frame: &mut [f32]) {
        let need: Vec<f32> = frame
            .chunks(STEP)
            .map(|part| CEILING / peak(part).max(CEILING))
            .collect();
        // The peak was not known a millisecond ago, so the first step is direct.
        let mut from = self.gain.min(need[0]);
        for (index, part) in frame.chunks_mut(STEP).enumerate() {
            let ahead = need.get(index + 1).copied().unwrap_or(1.0);
            // Back to full level over about 100 ms.
            let to = (from + (1.0 - from) * 0.02).min(need[index]).min(ahead);
            if from < 1.0 || to < 1.0 {
                let len = part.len() as f32;
                for (at, sample) in part.iter_mut().enumerate() {
                    *sample *= from + (to - from) * (at as f32 / len);
                }
            }
            from = to;
        }
        self.gain = from;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f64, rate: u32, amp: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|n| ((2.0 * PI * hz * n as f64 / f64::from(rate)).sin()) as f32 * amp)
            .collect()
    }

    /// How much of the signal is not the tone, as a share of it.
    pub fn unlike_tone(signal: &[f32], hz: f64, rate: u32) -> f64 {
        let (mut s, mut c) = (0.0f64, 0.0f64);
        let w = 2.0 * PI * hz / f64::from(rate);
        for (n, x) in signal.iter().enumerate() {
            s += f64::from(*x) * (w * n as f64).sin();
            c += f64::from(*x) * (w * n as f64).cos();
        }
        let scale = 2.0 / signal.len() as f64;
        let (s, c) = (s * scale, c * scale);
        let (mut rest, mut all) = (0.0f64, 0.0f64);
        for (n, x) in signal.iter().enumerate() {
            let fit = s * (w * n as f64).sin() + c * (w * n as f64).cos();
            rest += (f64::from(*x) - fit).powi(2);
            all += fit * fit;
        }
        (rest / all).sqrt()
    }

    #[test]
    fn a_device_at_another_rate_keeps_the_voice_clean() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (96_000, 48_000),
            (16_000, 48_000),
        ] {
            for hz in [200.0, 1_000.0, 6_000.0] {
                let input = tone(hz, from, 0.5, from as usize);
                let mut rate = Rate::new(from, to);
                let mut out = Vec::new();
                for part in input.chunks(441) {
                    rate.convert(part, &mut out);
                }
                assert!(
                    (out.len() as i64 - i64::from(to)).abs() < 100,
                    "{}",
                    out.len()
                );
                let wrong = unlike_tone(&out[2_000..out.len() - 2_000], hz, to);
                assert!(
                    wrong < 0.002,
                    "{from} to {to} at {hz} Hz: {:.2}%",
                    wrong * 100.0
                );
            }
        }
    }

    #[test]
    fn a_rate_the_device_cannot_hold_is_removed_instead_of_folded() {
        let mut out = Vec::new();
        Rate::new(48_000, 16_000).convert(&tone(12_000.0, 48_000, 0.5, 48_000), &mut out);
        assert!(rms(&out[500..]) < 0.001, "{}", rms(&out[500..]));
    }

    #[test]
    fn the_high_pass_removes_rumble_and_leaves_a_low_voice() {
        let level = |hz: f64| {
            let mut frame = tone(hz, RATE, 0.5, 48_000);
            HighPass::new(70.0).run(&mut frame);
            rms(&frame[24_000..]) / 0.3536
        };
        assert!(level(20.0) < 0.1, "{}", level(20.0));
        assert!(level(110.0) > 0.9, "{}", level(110.0));
        assert!(level(1_000.0) > 0.99);
    }

    #[test]
    fn a_loud_voice_is_turned_down_and_not_bent() {
        let mut limiter = Limiter::new();
        let mut signal = tone(200.0, RATE, 2.0, 48_000);
        for frame in signal.chunks_mut(FRAME) {
            limiter.run(frame);
        }
        assert!(peak(&signal) <= CEILING + 1e-4, "{}", peak(&signal));
        let wrong = unlike_tone(&signal[4_800..], 200.0, RATE);
        assert!(wrong < 0.02, "{:.1}% distortion", wrong * 100.0);
    }

    #[test]
    fn an_ordinary_level_passes_untouched() {
        let mut limiter = Limiter::new();
        let mut signal = tone(300.0, RATE, 0.5, FRAME);
        let before = signal.clone();
        limiter.run(&mut signal);
        assert_eq!(signal, before);
    }
}
