//! Small signal tools used by both directions, including a pure-Rust WebRTC
//! AEC3 acoustic echo canceller backed by `sonora-aec3`.

use std::f64::consts::PI;

use sonora_aec3::block::Block;
use sonora_aec3::block_framer::BlockFramer;
use sonora_aec3::block_processor::BlockProcessor;
use sonora_aec3::common::{num_bands_for_rate, SUB_FRAME_LENGTH};
use sonora_aec3::config::{EchoCanceller3Config, TransparentModeType};
use sonora_aec3::frame_blocker::FrameBlocker;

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

/// Replaces non-finite (NaN/Inf) and subnormal values with zero so IIR and
/// adaptive filters never latch onto bad state or stall on denormals.
pub fn sanitize_frame(frame: &mut [f32]) {
    for sample in frame {
        if !sample.is_finite() || sample.abs() < 1e-20 {
            *sample = 0.0;
        }
    }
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
            output.extend(input.iter().map(|&s| {
                if s.is_finite() && s.abs() >= 1e-20 {
                    s
                } else {
                    0.0
                }
            }));
            return;
        }
        self.held.extend(input.iter().map(|&s| {
            if s.is_finite() && s.abs() >= 1e-20 {
                s
            } else {
                0.0
            }
        }));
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
            let x = if sample.is_finite() && sample.abs() >= 1e-20 {
                *sample
            } else {
                0.0
            };
            let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
                - self.a[0] * self.y[0]
                - self.a[1] * self.y[1];
            self.x = [x, self.x[0]];
            self.y = [y, self.y[0]];
            *sample = if y.is_finite() { y } else { 0.0 };
        }
    }
}

const CEILING: f32 = 0.9;
/// One millisecond.
const STEP: usize = 48;
/// Stack buffer capacity in 1 ms chunks (64 ms / 3072 samples per segment).
const MAX_CHUNKS: usize = 64;

/// Turns the level down around a peak. Bending the peak itself is what makes a
/// loud voice sound broken.
pub struct Limiter {
    gain: f32,
}

impl Limiter {
    pub fn new() -> Self {
        Self { gain: 1.0 }
    }

    /// `frame` is processed in 1 ms lookahead steps without heap allocation.
    pub fn run(&mut self, frame: &mut [f32]) {
        if frame.is_empty() {
            return;
        }
        sanitize_frame(frame);
        let seg_len = STEP * MAX_CHUNKS;
        let mut need = [1.0f32; MAX_CHUNKS];
        let mut offset = 0;
        let mut first_seg = true;
        let mut from = self.gain;
        while offset < frame.len() {
            let end = (offset + seg_len).min(frame.len());
            let next_ahead = if end < frame.len() {
                let next_end = (end + STEP).min(frame.len());
                CEILING / peak(&frame[end..next_end]).max(CEILING)
            } else {
                1.0
            };
            let seg = &mut frame[offset..end];
            let mut count = 0;
            for part in seg.chunks(STEP) {
                need[count] = CEILING / peak(part).max(CEILING);
                count += 1;
            }
            if first_seg {
                // The peak was not known a millisecond ago, so the first step is direct.
                from = from.min(need[0]);
                first_seg = false;
            }
            for (index, part) in seg.chunks_mut(STEP).enumerate() {
                let ahead = if index + 1 < count {
                    need[index + 1]
                } else {
                    next_ahead
                };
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
            offset = end;
        }
        self.gain = from;
    }
}

/// Pluggable acoustic echo cancellation stage.
pub trait EchoCanceller: Send {
    fn feed_render(&mut self, render: &[f32; FRAME]);
    fn process_capture(&mut self, capture: &mut [f32; FRAME]);
    #[allow(dead_code)]
    fn reset(&mut self);
    #[allow(dead_code)]
    fn delay_ms(&self) -> Option<f32> {
        None
    }
    #[allow(dead_code)]
    fn double_talk(&self) -> bool {
        false
    }
}

/// Pass-through echo canceller when AEC is disabled.
#[cfg(test)]
pub struct NoopAec;

#[cfg(test)]
impl EchoCanceller for NoopAec {
    fn feed_render(&mut self, _render: &[f32; FRAME]) {}
    fn process_capture(&mut self, _capture: &mut [f32; FRAME]) {}
    fn reset(&mut self) {}
}

/// Constructs the default pure-Rust WebRTC AEC3 acoustic echo canceller.
pub fn default_aec() -> Box<dyn EchoCanceller> {
    Box::new(WebRtcAec3::new())
}

// ---------------------------------------------------------------------------
// 3-band polyphase FIR filter bank (48 kHz <-> 3 × 16 kHz sub-bands)
// Ported from WebRTC `three_band_filter_bank.cc` (BSD-3-Clause).
// ---------------------------------------------------------------------------

const SQRT_3: f32 = 1.732_050_8;
const SPARSITY: usize = 4;
const STRIDE_LOG2: usize = 2;
const STRIDE: usize = 1 << STRIDE_LOG2;
const NUM_ZERO_FILTERS: usize = 2;
const FILTER_SIZE: usize = 4;
const MEMORY_SIZE: usize = FILTER_SIZE * STRIDE - 1;
const NUM_BANDS: usize = num_bands_for_rate(RATE as usize);
const SPLIT_BAND_SIZE: usize = FRAME / NUM_BANDS;
const NUM_NON_ZERO_FILTERS: usize = SPARSITY * NUM_BANDS - NUM_ZERO_FILTERS;
const ZERO_FILTER_INDEX_1: usize = 3;
const ZERO_FILTER_INDEX_2: usize = 9;
const S16_SCALE: f32 = 32_768.0;
const INV_S16_SCALE: f32 = 1.0 / S16_SCALE;
const S16_SATURATION_THRESHOLD: f32 = 32_700.0;

#[rustfmt::skip]
const FILTER_COEFFS: [[f32; FILTER_SIZE]; NUM_NON_ZERO_FILTERS] = [
    [-0.00047749, -0.00496888, 0.16547118,  0.00425496],
    [-0.00173287, -0.01585778, 0.14989004,  0.00994113],
    [-0.00304815, -0.02536082, 0.12154542,  0.01157993],
    [-0.00346946, -0.02587886, 0.04760441,  0.00607594],
    [-0.00154717, -0.01136076, 0.01387458,  0.00186353],
    [ 0.00186353,  0.01387458,-0.01136076, -0.00154717],
    [ 0.00607594,  0.04760441,-0.02587886, -0.00346946],
    [ 0.00983212,  0.08543175,-0.02982767, -0.00383509],
    [ 0.00994113,  0.14989004,-0.01585778, -0.00173287],
    [ 0.00425496,  0.16547118,-0.00496888, -0.00047749],
];

#[rustfmt::skip]
const DCT_MODULATION: [[f32; NUM_BANDS]; NUM_NON_ZERO_FILTERS] = [
    [ 2.0,     2.0,    2.0],
    [ SQRT_3,  0.0,   -SQRT_3],
    [ 1.0,    -2.0,    1.0],
    [-1.0,     2.0,   -1.0],
    [-SQRT_3,  0.0,    SQRT_3],
    [-2.0,    -2.0,   -2.0],
    [-SQRT_3,  0.0,    SQRT_3],
    [-1.0,     2.0,   -1.0],
    [ 1.0,    -2.0,    1.0],
    [ SQRT_3,  0.0,   -SQRT_3],
];

#[inline]
fn filter_core(
    filter: &[f32; FILTER_SIZE],
    input: &[f32; SPLIT_BAND_SIZE],
    in_shift: usize,
    output: &mut [f32; SPLIT_BAND_SIZE],
    state: &mut [f32; MEMORY_SIZE],
) {
    output.fill(0.0);
    let [f0, f1, f2, f3] = *filter;
    for (k, slot) in output.iter_mut().enumerate().take(in_shift) {
        let j = MEMORY_SIZE + k - in_shift;
        *slot = f0 * state[j]
            + f1 * state[j - STRIDE]
            + f2 * state[j - 2 * STRIDE]
            + f3 * state[j - 3 * STRIDE];
    }
    for (k, slot) in output
        .iter_mut()
        .enumerate()
        .take(FILTER_SIZE * STRIDE)
        .skip(in_shift)
    {
        let shift = k - in_shift;
        let loop_limit = (1 + (shift >> STRIDE_LOG2)).min(FILTER_SIZE);
        for (i, &coeff) in filter.iter().enumerate().take(loop_limit) {
            *slot += input[shift - i * STRIDE] * coeff;
        }
        let j_base = MEMORY_SIZE + shift - loop_limit * STRIDE;
        for (i, &coeff) in filter.iter().enumerate().skip(loop_limit) {
            *slot += state[j_base - (i - loop_limit) * STRIDE] * coeff;
        }
    }
    for (k, slot) in output
        .iter_mut()
        .enumerate()
        .take(SPLIT_BAND_SIZE)
        .skip(FILTER_SIZE * STRIDE)
    {
        let base = k - in_shift;
        *slot = f0 * input[base]
            + f1 * input[base - STRIDE]
            + f2 * input[base - 2 * STRIDE]
            + f3 * input[base - 3 * STRIDE];
    }
    state.copy_from_slice(&input[SPLIT_BAND_SIZE - MEMORY_SIZE..]);
}

struct ThreeBandFilterBank {
    state_analysis: [[f32; MEMORY_SIZE]; NUM_NON_ZERO_FILTERS],
    state_synthesis: [[f32; MEMORY_SIZE]; NUM_NON_ZERO_FILTERS],
}

impl ThreeBandFilterBank {
    fn new() -> Self {
        Self {
            state_analysis: [[0.0; MEMORY_SIZE]; NUM_NON_ZERO_FILTERS],
            state_synthesis: [[0.0; MEMORY_SIZE]; NUM_NON_ZERO_FILTERS],
        }
    }

    fn reset(&mut self) {
        self.state_analysis = [[0.0; MEMORY_SIZE]; NUM_NON_ZERO_FILTERS];
        self.state_synthesis = [[0.0; MEMORY_SIZE]; NUM_NON_ZERO_FILTERS];
    }

    fn analysis(&mut self, input: &[f32; FRAME], output: &mut [[f32; SPLIT_BAND_SIZE]; NUM_BANDS]) {
        for band in output.iter_mut() {
            band.fill(0.0);
        }
        let mut in_subsampled = [0.0f32; SPLIT_BAND_SIZE];
        let mut out_subsampled = [0.0f32; SPLIT_BAND_SIZE];
        for down_idx in 0..NUM_BANDS {
            for (k, slot) in in_subsampled.iter_mut().enumerate() {
                *slot = input[(NUM_BANDS - 1) - down_idx + NUM_BANDS * k];
            }
            for in_shift in 0..STRIDE {
                let index = down_idx + in_shift * NUM_BANDS;
                if index == ZERO_FILTER_INDEX_1 || index == ZERO_FILTER_INDEX_2 {
                    continue;
                }
                let filter_idx = if index < ZERO_FILTER_INDEX_1 {
                    index
                } else if index < ZERO_FILTER_INDEX_2 {
                    index - 1
                } else {
                    index - 2
                };
                filter_core(
                    &FILTER_COEFFS[filter_idx],
                    &in_subsampled,
                    in_shift,
                    &mut out_subsampled,
                    &mut self.state_analysis[filter_idx],
                );
                let dct_mod = &DCT_MODULATION[filter_idx];
                for band in 0..NUM_BANDS {
                    let mod_val = dct_mod[band];
                    for n in 0..SPLIT_BAND_SIZE {
                        output[band][n] += mod_val * out_subsampled[n];
                    }
                }
            }
        }
    }

    fn synthesis(
        &mut self,
        input: &[[f32; SPLIT_BAND_SIZE]; NUM_BANDS],
        output: &mut [f32; FRAME],
    ) {
        output.fill(0.0);
        let mut in_subsampled = [0.0f32; SPLIT_BAND_SIZE];
        let mut out_subsampled = [0.0f32; SPLIT_BAND_SIZE];
        let upsampling_scaling = NUM_BANDS as f32;
        for up_idx in 0..NUM_BANDS {
            for in_shift in 0..STRIDE {
                let index = up_idx + in_shift * NUM_BANDS;
                if index == ZERO_FILTER_INDEX_1 || index == ZERO_FILTER_INDEX_2 {
                    continue;
                }
                let filter_idx = if index < ZERO_FILTER_INDEX_1 {
                    index
                } else if index < ZERO_FILTER_INDEX_2 {
                    index - 1
                } else {
                    index - 2
                };
                in_subsampled.fill(0.0);
                let dct_mod = &DCT_MODULATION[filter_idx];
                for band in 0..NUM_BANDS {
                    let mod_val = dct_mod[band];
                    for n in 0..SPLIT_BAND_SIZE {
                        in_subsampled[n] += mod_val * input[band][n];
                    }
                }
                filter_core(
                    &FILTER_COEFFS[filter_idx],
                    &in_subsampled,
                    in_shift,
                    &mut out_subsampled,
                    &mut self.state_synthesis[filter_idx],
                );
                for (k, &sample) in out_subsampled.iter().enumerate() {
                    output[up_idx + NUM_BANDS * k] += upsampling_scaling * sample;
                }
            }
        }
    }
}

/// Pure-Rust WebRTC Echo Canceller 3 wrapper operating at 48 kHz mono in
/// 10 ms (480-sample) frames. All scratch buffers are allocated once in `new()`.
pub struct WebRtcAec3 {
    config: EchoCanceller3Config,
    block_processor: BlockProcessor,
    render_blocker: FrameBlocker,
    capture_blocker: FrameBlocker,
    output_framer: BlockFramer,
    render_fb: ThreeBandFilterBank,
    capture_fb: ThreeBandFilterBank,
    render_block: Block,
    capture_block: Block,
    render_bands: [[f32; SPLIT_BAND_SIZE]; NUM_BANDS],
    capture_bands: [[f32; SPLIT_BAND_SIZE]; NUM_BANDS],
    render_sf: Vec<Vec<Vec<f32>>>,
    capture_sf: Vec<Vec<Vec<f32>>>,
    scaled: [f32; FRAME],
    has_render: bool,
}

impl Default for WebRtcAec3 {
    fn default() -> Self {
        Self::new()
    }
}

impl WebRtcAec3 {
    pub fn new() -> Self {
        let mut config = EchoCanceller3Config::default();
        // HMM transparent mode engages faster (~2 s of active render vs 6 s)
        // when headset users have zero acoustic echo, avoiding unnecessary
        // suppression early in calls.
        config.echo_removal_control.transparent_mode = TransparentModeType::Hmm;
        config.validate();
        let block_processor = BlockProcessor::new(&config, RATE as usize, 1, 1);
        Self {
            config,
            block_processor,
            render_blocker: FrameBlocker::new(NUM_BANDS, 1),
            capture_blocker: FrameBlocker::new(NUM_BANDS, 1),
            output_framer: BlockFramer::new(NUM_BANDS, 1),
            render_fb: ThreeBandFilterBank::new(),
            capture_fb: ThreeBandFilterBank::new(),
            render_block: Block::new(NUM_BANDS, 1),
            capture_block: Block::new(NUM_BANDS, 1),
            render_bands: [[0.0; SPLIT_BAND_SIZE]; NUM_BANDS],
            capture_bands: [[0.0; SPLIT_BAND_SIZE]; NUM_BANDS],
            render_sf: vec![vec![vec![0.0; SUB_FRAME_LENGTH]]; NUM_BANDS],
            capture_sf: vec![vec![vec![0.0; SUB_FRAME_LENGTH]]; NUM_BANDS],
            scaled: [0.0; FRAME],
            has_render: false,
        }
    }

    #[inline]
    fn scale_to_s16(&mut self, frame: &[f32; FRAME]) -> bool {
        let mut saturated = false;
        for (dst, &raw) in self.scaled.iter_mut().zip(frame.iter()) {
            let s = if raw.is_finite() && raw.abs() >= 1e-20 {
                (raw * S16_SCALE).clamp(-S16_SCALE, S16_SCALE - 1.0)
            } else {
                0.0
            };
            if s.abs() >= S16_SATURATION_THRESHOLD {
                saturated = true;
            }
            *dst = s;
        }
        saturated
    }
}

impl EchoCanceller for WebRtcAec3 {
    fn feed_render(&mut self, render: &[f32; FRAME]) {
        self.scale_to_s16(render);
        self.render_fb
            .analysis(&self.scaled, &mut self.render_bands);
        for sub_idx in 0..2 {
            let offset = sub_idx * SUB_FRAME_LENGTH;
            for band in 0..NUM_BANDS {
                self.render_sf[band][0]
                    .copy_from_slice(&self.render_bands[band][offset..offset + SUB_FRAME_LENGTH]);
            }
            self.render_blocker
                .insert_owned_sub_frame_and_extract_block(&self.render_sf, &mut self.render_block);
            self.block_processor.buffer_render(&self.render_block);
        }
        if self.render_blocker.is_block_available() {
            self.render_blocker.extract_block(&mut self.render_block);
            self.block_processor.buffer_render(&self.render_block);
        }
        self.has_render = true;
    }

    fn process_capture(&mut self, capture: &mut [f32; FRAME]) {
        sanitize_frame(capture);
        if !self.has_render {
            return;
        }
        let saturated = self.scale_to_s16(capture);
        self.capture_fb
            .analysis(&self.scaled, &mut self.capture_bands);
        for sub_idx in 0..2 {
            let offset = sub_idx * SUB_FRAME_LENGTH;
            for band in 0..NUM_BANDS {
                self.capture_sf[band][0]
                    .copy_from_slice(&self.capture_bands[band][offset..offset + SUB_FRAME_LENGTH]);
            }
            self.capture_blocker
                .insert_owned_sub_frame_and_extract_block(
                    &self.capture_sf,
                    &mut self.capture_block,
                );
            self.block_processor
                .process_capture(false, saturated, None, &mut self.capture_block);
            self.output_framer
                .insert_block_and_extract_sub_frame(&self.capture_block, &mut self.capture_sf);
            for band in 0..NUM_BANDS {
                self.capture_bands[band][offset..offset + SUB_FRAME_LENGTH]
                    .copy_from_slice(&self.capture_sf[band][0]);
            }
        }
        if self.capture_blocker.is_block_available() {
            self.capture_blocker.extract_block(&mut self.capture_block);
            self.block_processor
                .process_capture(false, saturated, None, &mut self.capture_block);
            self.output_framer.insert_block(&self.capture_block);
        }
        self.capture_fb.synthesis(&self.capture_bands, capture);
        for sample in capture.iter_mut() {
            let s = *sample * INV_S16_SCALE;
            *sample = if s.is_finite() && s.abs() >= 1e-20 {
                s
            } else {
                0.0
            };
        }
    }

    fn reset(&mut self) {
        self.block_processor = BlockProcessor::new(&self.config, RATE as usize, 1, 1);
        self.render_blocker = FrameBlocker::new(NUM_BANDS, 1);
        self.capture_blocker = FrameBlocker::new(NUM_BANDS, 1);
        self.output_framer = BlockFramer::new(NUM_BANDS, 1);
        self.render_fb.reset();
        self.capture_fb.reset();
        self.render_block = Block::new(NUM_BANDS, 1);
        self.capture_block = Block::new(NUM_BANDS, 1);
        self.has_render = false;
    }

    fn delay_ms(&self) -> Option<f32> {
        if !self.has_render {
            return None;
        }
        let ms = self.block_processor.get_metrics().delay_ms;
        (ms > 0).then_some(ms as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);

    impl Lcg {
        fn next_f32(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((self.0 >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0
        }
    }

    struct SpeechDice(u64);

    impl SpeechDice {
        fn roll(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    fn synthetic_speech(seconds: f64, pitch: f64, seed: u64, phase_offset: f64) -> Vec<f32> {
        const VOWELS: [[f64; 3]; 5] = [
            [730.0, 1090.0, 2440.0],
            [270.0, 2290.0, 3010.0],
            [570.0, 840.0, 2410.0],
            [530.0, 1840.0, 2480.0],
            [300.0, 870.0, 2240.0],
        ];
        let rate = f64::from(RATE);
        let mut dice = SpeechDice(seed);
        let mut phase = 0.0f64;
        let mut state = [[0.0f64; 2]; 3];
        let mut hiss = 0.0f64;
        let mut out = Vec::with_capacity((seconds * rate) as usize);
        for n in 0..(seconds * rate) as usize {
            let t = n as f64 / rate;
            let place = (t + phase_offset - 0.3).rem_euclid(2.4);
            let on = t >= 0.3 && place < 1.7;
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
            let consonant = inside < 0.22;
            let source = if !on || consonant {
                0.0
            } else {
                pulse * 8.0 + noise * 0.02
            };
            let mut sum = 0.0;
            for (k, state) in state.iter_mut().enumerate() {
                let formant = from[k] + (to[k] - from[k]) * inside;
                let r = (-PI * (60.0 + 30.0 * k as f64) / rate).exp();
                let w = std::f64::consts::TAU * formant / rate;
                let y = source * (1.0 - r) + 2.0 * r * w.cos() * state[0] - r * r * state[1];
                *state = [y, state[0]];
                sum += y * [1.0, 0.6, 0.3][k];
            }
            let high = noise - hiss;
            hiss = noise;
            let swell = (inside * PI).sin();
            let s = if on && consonant {
                high * 0.03 * (inside * 4.0 * PI).sin()
            } else {
                0.0
            };
            out.push((sum * (0.4 + 0.6 * swell) + s) as f32);
        }
        let level = rms(&out);
        for sample in &mut out {
            *sample *= 0.10 / level.max(1e-6);
        }
        out
    }

    fn colored_signal(seed: u64, len: usize, amp: f32) -> Vec<f32> {
        let mut rng = Lcg(seed);
        let mut lp = 0.0f32;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            let w = rng.next_f32();
            lp = lp * 0.6 + w * 0.4;
            out.push(lp * amp);
        }
        out
    }

    fn apply_rir(far: &[f32], delay_samples: usize, clip_drive: Option<f32>) -> Vec<f32> {
        let taps = [(0usize, 0.55f32), (192, 0.20), (528, -0.12), (1_104, 0.06)];
        let mut out = vec![0.0f32; far.len()];
        for (i, slot) in out.iter_mut().enumerate() {
            let mut y = 0.0f32;
            for (offset, gain) in taps {
                let d = delay_samples + offset;
                if i >= d {
                    y += far[i - d] * gain;
                }
            }
            if let Some(drive) = clip_drive {
                y = (y * drive).tanh() / drive;
            }
            *slot = y;
        }
        out
    }

    fn erle_db(echo: &[f32], residual: &[f32]) -> f32 {
        let e_in: f64 = echo.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
        let e_out: f64 = residual.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
        (10.0 * (e_in / e_out.max(1e-18)).log10()) as f32
    }

    fn corr(a: &[f32], b: &[f32]) -> f32 {
        let mut ab = 0.0f64;
        let mut aa = 0.0f64;
        let mut bb = 0.0f64;
        for (&x, &y) in a.iter().zip(b) {
            ab += f64::from(x) * f64::from(y);
            aa += f64::from(x) * f64::from(x);
            bb += f64::from(y) * f64::from(y);
        }
        (ab / (aa * bb).sqrt().max(1e-18)) as f32
    }

    fn best_lag_corr(reference: &[f32], test: &[f32], max_lag: usize) -> (usize, f32) {
        let len = reference.len().min(test.len()).saturating_sub(max_lag);
        let mut best = (0usize, -1.0f32);
        for lag in 0..=max_lag {
            let c = corr(&reference[..len], &test[lag..lag + len]);
            if c > best.1 {
                best = (lag, c);
            }
        }
        best
    }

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

    fn resample_drift(input: &[f32], ppm: f64) -> Vec<f32> {
        let step = 1.0 + ppm * 1e-6;
        let mut out = Vec::with_capacity(input.len());
        let mut pos = 0.0f64;
        while (pos as usize) + 1 < input.len() {
            let i = pos as usize;
            let frac = (pos - i as f64) as f32;
            out.push(input[i] + (input[i + 1] - input[i]) * frac);
            pos += step;
        }
        out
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
    fn rate_handles_same_rate_and_empty_input() {
        let mut same = Rate::new(RATE, RATE);
        let mut out = Vec::new();
        same.convert(&[], &mut out);
        assert!(out.is_empty());
        let src = tone(440.0, RATE, 0.25, FRAME);
        same.convert(&src, &mut out);
        assert_eq!(out, src);

        let mut zero_rate = Rate::new(0, RATE);
        out.clear();
        zero_rate.convert(&[], &mut out);
        assert!(out.is_empty());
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

    #[test]
    fn limiter_handles_empty_960_and_large_multi_segment_inputs() {
        let mut limiter = Limiter::new();
        limiter.run(&mut []);

        let mut large = tone(200.0, RATE, 1.8, FRAME * 10);
        let mut reference = large.clone();
        limiter.run(&mut large);

        let need: Vec<f32> = reference
            .chunks(STEP)
            .map(|part| CEILING / peak(part).max(CEILING))
            .collect();
        let mut from = 1.0f32.min(need[0]);
        for (index, part) in reference.chunks_mut(STEP).enumerate() {
            let ahead = need.get(index + 1).copied().unwrap_or(1.0);
            let to = (from + (1.0 - from) * 0.02).min(need[index]).min(ahead);
            if from < 1.0 || to < 1.0 {
                let len = part.len() as f32;
                for (at, sample) in part.iter_mut().enumerate() {
                    *sample *= from + (to - from) * (at as f32 / len);
                }
            }
            from = to;
        }
        assert!(peak(&large) <= CEILING + 1e-4, "{}", peak(&large));
        for (&a, &b) in large.iter().zip(&reference) {
            assert!(
                (a - b).abs() < 1e-6,
                "segment boundary mismatch: {a} vs {b}"
            );
        }

        let mut odd = tone(300.0, RATE, 1.5, 500);
        let mut lim_odd = Limiter::new();
        lim_odd.run(&mut odd);
        assert!(peak(&odd) <= CEILING + 1e-4, "{}", peak(&odd));
    }

    #[test]
    fn sanitize_frame_clears_nan_inf_and_subnormals() {
        let mut buf = [
            0.25,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            1e-39,
            -1e-30,
            -0.0,
            1e-6,
            -0.5,
        ];
        sanitize_frame(&mut buf);
        assert_eq!(buf[0], 0.25);
        assert_eq!(buf[1], 0.0);
        assert_eq!(buf[2], 0.0);
        assert_eq!(buf[3], 0.0);
        assert_eq!(buf[4], 0.0);
        assert_eq!(buf[5], 0.0);
        assert_eq!(buf[6].to_bits(), 0.0f32.to_bits());
        assert_eq!(buf[7], 1e-6);
        assert_eq!(buf[8], -0.5);
    }

    #[test]
    fn three_band_filter_bank_roundtrip_preserves_speech() {
        let speech = synthetic_speech(1.0, 140.0, 77, 0.0);
        let mut fb = ThreeBandFilterBank::new();
        let mut bands = [[0.0f32; SPLIT_BAND_SIZE]; NUM_BANDS];
        let mut out = vec![0.0f32; speech.len() / FRAME * FRAME];
        for start in (0..out.len()).step_by(FRAME) {
            let input: &[f32; FRAME] = speech[start..start + FRAME].try_into().unwrap();
            fb.analysis(input, &mut bands);
            let dst: &mut [f32; FRAME] = (&mut out[start..start + FRAME]).try_into().unwrap();
            fb.synthesis(&bands, dst);
        }
        let tail = 4800..out.len() - 4800;
        let (lag, c) = best_lag_corr(&speech[tail.clone()], &out[tail.clone()], 128);
        // WebRTC's 3-band polyphase filter bank is near-perfect reconstruction
        // (~1 ms / ~49-sample group delay, ~0.3 dB passband ripple at 48 kHz).
        assert!(c > 0.99, "filter bank corr={c:.5} at lag={lag}");
        let ratio = rms(&out[tail.clone()]) / rms(&speech[tail]).max(1e-6);
        assert!(
            (0.95..=1.05).contains(&ratio),
            "filter bank ratio={ratio:.4}"
        );
    }

    #[test]
    fn noop_aec_and_unrendered_aec_are_identity() {
        let mut noop = NoopAec;
        let render = [0.2f32; FRAME];
        let mut cap = [0.1f32; FRAME];
        noop.feed_render(&render);
        noop.process_capture(&mut cap);
        noop.reset();
        assert_eq!(cap, [0.1f32; FRAME]);
        assert_eq!(noop.delay_ms(), None);
        assert!(!noop.double_talk());

        let mut aec = default_aec();
        let orig = [0.123f32; FRAME];
        let mut out = orig;
        aec.process_capture(&mut out);
        assert_eq!(out, orig);
        assert_eq!(aec.delay_ms(), None);
        assert!(!aec.double_talk());
    }

    #[test]
    fn aec3_zero_echo_headset_preserves_near_end_with_zero_leakage() {
        let rate = RATE as usize;
        let total = rate * 10;
        // Loud far-end speech + independent near-end speech (continuous phrases
        // with zero acoustic echo).
        let far = synthetic_speech(10.0, 125.0, 101, 0.0)
            .into_iter()
            .map(|s| (s * 2.5).clamp(-0.95, 0.95))
            .collect::<Vec<_>>();
        let near = synthetic_speech(10.0, 235.0, 202, 0.85);
        // Build a continuous active-speech window (zero digital pauses) to verify
        // waveform fidelity without artificial pause-to-onset gain ramp bias.
        let mut aec = WebRtcAec3::new();
        let mut out = vec![0.0f32; total];
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
            let mut c: [f32; FRAME] = near[start..start + FRAME].try_into().unwrap();
            aec.feed_render(f);
            aec.process_capture(&mut c);
            out[start..start + FRAME].copy_from_slice(&c);
        }
        assert!(out.iter().all(|s| s.is_finite()));

        // Verify steady-state active near-end speech (4.3..5.9 s, while far-end
        // is loud at 5.1..5.9 s) passes cleanly with AEC3's ~433-sample (~9 ms)
        // blocking + filter-bank group delay.
        let active_win = (4.35 * rate as f64) as usize..(5.85 * rate as f64) as usize;
        let (lag, c) = best_lag_corr(&near[active_win.clone()], &out[active_win.clone()], 480);
        let ratio = rms(&out[active_win.clone()]) / rms(&near[active_win.clone()]).max(1e-6);
        eprintln!("WebRtcAec3 zero-echo headset (active): corr={c:.5} lag={lag} ratio={ratio:.4}");
        assert!(
            c > 0.98,
            "zero-echo headset near-end corr={c:.4} at lag={lag} (need > 0.98)"
        );
        assert!(
            (0.95..=1.05).contains(&ratio),
            "zero-echo headset RMS ratio={ratio:.4} (need within [0.95, 1.05])"
        );

        // Verify zero far-end leakage during near-end silence while far-end is loud.
        let mut silent_frames = 0usize;
        let mut leak_energy = 0.0f64;
        let mut far_energy = 0.0f64;
        let mut leak_samples = 0usize;
        for start in (rate * 3..total - FRAME * 2).step_by(FRAME) {
            if rms(&near[start..start + FRAME]) < 1e-4 && rms(&far[start..start + FRAME]) > 0.05 {
                silent_frames += 1;
                let end = start + FRAME;
                for i in start..end {
                    let s = f64::from(out[i]);
                    let f = f64::from(far[i]);
                    leak_energy += s * s;
                    far_energy += f * f;
                    leak_samples += 1;
                }
            }
        }
        assert!(
            silent_frames >= 20,
            "expected >= 20 near-end pause frames with loud far-end"
        );
        let leak_rms = (leak_energy / leak_samples as f64).sqrt();
        let far_rms = (far_energy / leak_samples as f64).sqrt();
        eprintln!(
            "WebRtcAec3 zero-echo headset (leak): leak_rms={leak_rms:.6} far_rms={far_rms:.4}"
        );
        assert!(
            leak_rms < 1e-4 && leak_rms < far_rms * 1e-3,
            "far-end leaked into headset mic: leak_rms={leak_rms:.6} far_rms={far_rms:.4}"
        );
    }

    #[test]
    fn aec3_cancels_speaker_echo_across_delays() {
        let rate = RATE as usize;
        let total = rate * 6;
        for delay_ms in [20usize, 80, 180, 280] {
            let far = synthetic_speech(6.0, 130.0, 300 + delay_ms as u64, 0.0)
                .into_iter()
                .map(|s| (s * 2.5).clamp(-0.95, 0.95))
                .collect::<Vec<_>>();
            let echo = apply_rir(&far, delay_ms * (rate / 1000), None);
            let mut aec = WebRtcAec3::new();
            let mut residual = vec![0.0f32; total];
            for start in (0..total).step_by(FRAME) {
                let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
                let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
                aec.feed_render(f);
                aec.process_capture(&mut c);
                residual[start..start + FRAME].copy_from_slice(&c);
            }
            assert!(residual.iter().all(|s| s.is_finite()));
            let tail = rate * 3..total;
            let db = erle_db(&echo[tail.clone()], &residual[tail]);
            eprintln!(
                "WebRtcAec3 delay={delay_ms}ms ERLE={db:.1} dB delay_est={:?}",
                aec.delay_ms()
            );
            assert!(db >= 15.0, "delay {delay_ms} ms ERLE only {db:.1} dB");
        }
    }

    #[test]
    fn aec3_cancels_nonlinear_clipped_speaker_echo() {
        let rate = RATE as usize;
        let total = rate * 6;
        let raw_far = synthetic_speech(6.0, 145.0, 777, 0.0)
            .into_iter()
            .map(|s| (s * 3.0).clamp(-0.95, 0.95))
            .collect::<Vec<_>>();
        let drive = 3.0f32;
        let norm = drive.tanh();
        let clipped: Vec<f32> = raw_far.iter().map(|&x| (x * drive).tanh() / norm).collect();
        let echo = apply_rir(&clipped, 80 * 48, None);
        let mut aec = WebRtcAec3::new();
        let mut residual = vec![0.0f32; total];
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = raw_far[start..start + FRAME].try_into().unwrap();
            let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
            aec.feed_render(f);
            aec.process_capture(&mut c);
            residual[start..start + FRAME].copy_from_slice(&c);
        }
        let tail = rate * 3..total;
        let db = erle_db(&echo[tail.clone()], &residual[tail]);
        eprintln!("WebRtcAec3 nonlinear tanh(3) ERLE={db:.1} dB");
        assert!(db >= 15.0, "nonlinear clipped ERLE only {db:.1} dB");
    }

    #[test]
    fn aec3_preserves_near_end_during_double_talk() {
        let rate = RATE as usize;
        let total = rate * 9;
        let far = synthetic_speech(9.0, 125.0, 11, 0.0)
            .into_iter()
            .map(|s| (s * 2.5).clamp(-0.95, 0.95))
            .collect::<Vec<_>>();
        let echo = apply_rir(&far, 45 * 48, None);
        let near_seg = synthetic_speech(2.0, 240.0, 99, 0.0);
        let mut near = vec![0.0f32; total];
        let dt_start = rate * 4;
        near[dt_start..dt_start + near_seg.len()].copy_from_slice(&near_seg);

        let mut aec = WebRtcAec3::new();
        let mut out = vec![0.0f32; total];
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
            let mut c = [0.0f32; FRAME];
            for i in 0..FRAME {
                c[i] = echo[start + i] + near[start + i];
            }
            aec.feed_render(f);
            aec.process_capture(&mut c);
            out[start..start + FRAME].copy_from_slice(&c);
        }
        let dt_range = dt_start + rate / 2..dt_start + rate * 3 / 2;
        let (lag, c) = best_lag_corr(&near[dt_range.clone()], &out[dt_range.clone()], 480);
        let ratio = rms(&out[dt_range.clone()]) / rms(&near[dt_range]).max(1e-6);
        eprintln!("WebRtcAec3 DT near corr={c:.3} lag={lag} ratio={ratio:.3}");
        assert!(c >= 0.80, "near-end correlation during DT was {c:.3}");
        assert!(
            (0.75..=1.25).contains(&ratio),
            "near-end RMS ratio during DT was {ratio:.3}"
        );

        let post = rate * 7..total;
        let db = erle_db(&echo[post.clone()], &out[post]);
        eprintln!("WebRtcAec3 post-DT ERLE={db:.1} dB");
        assert!(db >= 15.0, "post-DT ERLE dropped to {db:.1} dB");
    }

    #[test]
    fn aec3_handles_clock_drift_and_bursty_callback_jitter() {
        let rate = RATE as usize;
        for ppm in [100.0f64, -100.0] {
            let src_len = rate * 8;
            let far_full = synthetic_speech(8.2, 132.0, if ppm > 0.0 { 501 } else { 502 }, 0.0)
                .into_iter()
                .map(|s| (s * 2.5).clamp(-0.95, 0.95))
                .collect::<Vec<_>>();
            let far = &far_full[..src_len];
            let echo_raw = apply_rir(far, 60 * 48, None);
            let drifted = resample_drift(&echo_raw, ppm);
            let total = far.len().min(drifted.len()) / FRAME * FRAME;

            let mut aec = WebRtcAec3::new();
            let mut out = vec![0.0f32; total];
            let mut pos = 0usize;
            let mut step_idx = 0usize;
            // Alternate bursty render feeding (0, 2, 1 frames) simulating async callbacks
            // while never feeding synthetic zero-filled render frames.
            while pos < total {
                let burst = match step_idx % 3 {
                    0 => 0,
                    1 => 2,
                    _ => 1,
                };
                for b in 0..burst {
                    let r_pos = pos + b * FRAME;
                    if step_idx % 3 == 1 && b == 0 && pos >= FRAME {
                        let prev: &[f32; FRAME] = far[pos - FRAME..pos].try_into().unwrap();
                        aec.feed_render(prev);
                    } else if r_pos < total {
                        let f: &[f32; FRAME] = far[r_pos..r_pos + FRAME].try_into().unwrap();
                        aec.feed_render(f);
                    }
                }
                let mut c: [f32; FRAME] = drifted[pos..pos + FRAME].try_into().unwrap();
                aec.process_capture(&mut c);
                out[pos..pos + FRAME].copy_from_slice(&c);
                pos += FRAME;
                step_idx += 1;
            }
            assert!(out.iter().all(|s| s.is_finite()));
            let tail = rate * 4..total;
            let db = erle_db(&drifted[tail.clone()], &out[tail]);
            eprintln!("WebRtcAec3 drift={ppm:+.0}ppm + bursty jitter ERLE={db:.1} dB");
            assert!(
                db >= 12.0,
                "drift {ppm:+.0} ppm + bursty jitter ERLE only {db:.1} dB"
            );
        }
    }

    #[test]
    fn aec3_survives_nan_inf_denormals_and_resets() {
        let mut aec = WebRtcAec3::new();
        let mut bad = [f32::NAN; FRAME];
        bad[0] = f32::INFINITY;
        bad[1] = f32::NEG_INFINITY;
        bad[2] = 1e-40;
        let mut cap = bad;
        aec.feed_render(&bad);
        aec.process_capture(&mut cap);
        assert!(cap.iter().all(|s| s.is_finite()));

        let total = RATE as usize * 4;
        let far = colored_signal(55, total, 0.35);
        let echo = apply_rir(&far, 45 * 48, None);
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
            let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
            aec.feed_render(f);
            aec.process_capture(&mut c);
            assert!(c.iter().all(|s| s.is_finite()));
        }
        aec.reset();
        assert_eq!(aec.delay_ms(), None);

        let mut residual = vec![0.0f32; total];
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
            let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
            aec.feed_render(f);
            aec.process_capture(&mut c);
            residual[start..start + FRAME].copy_from_slice(&c);
        }
        let db = erle_db(&echo[RATE as usize * 2..], &residual[RATE as usize * 2..]);
        assert!(db >= 15.0, "post-reset ERLE only {db:.1} dB");
    }
}
