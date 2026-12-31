//! Small signal tools used by both directions, including a pure-Rust
//! partitioned block frequency-domain adaptive acoustic echo canceller.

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

/// Constructs the default pure-Rust acoustic echo canceller.
pub fn default_aec() -> Box<dyn EchoCanceller> {
    Box::new(Aec::new())
}

const FFT_N: usize = 1024;
const FFT_BITS: u32 = 10;
const FFT_BINS: usize = FFT_N / 2 + 1;
/// 18 partitions × 10 ms = 180 ms direct echo tail (covers 0–180 ms delays).
const PARTITIONS: usize = 18;
/// 520 ms full-rate render ring (holds 0–400 ms bulk shifts + 18-partition tail).
const HIST_FRAMES: usize = 52;
/// 840 ms envelope history (40-frame window + 40-frame max lag with margin).
const ENV_HIST: usize = 84;
/// 48 kHz / 12 = 4 kHz decimated waveform for stationary bulk delay fallback.
const DECIM: usize = 12;
const DECIM_FRAME: usize = FRAME / DECIM;
const FAR_DECIM_LEN: usize = HIST_FRAMES * DECIM_FRAME;
const NEAR_DECIM_FRAMES: usize = 6;
const NEAR_DECIM_LEN: usize = NEAR_DECIM_FRAMES * DECIM_FRAME;
const MAX_BULK_LAG: usize = 40;
/// Clamp bulk shift to 320 ms so `[320..500 ms]` covers delays up to 400+ ms.
const MAX_BULK_SHIFT: usize = 32;
const BULK_CHECK_INTERVAL: u32 = 8;
const BULK_ACTIVE_MIN: u32 = 25;
const BULK_CONFIRM_COUNT: u32 = 3;
const POWER_ALPHA: f32 = 0.15;
const WEIGHT_LEAK: f32 = 0.9999;
const CONVERGE_FRAMES: u32 = 12;
const PATH_CHANGE_FRAMES: u32 = 15;
const DT_HANG_FRAMES: u32 = 10;
const DT_MAX_FREEZE: u32 = 40;
const RES_FLOOR: f32 = 0.03;
const RES_DT_FLOOR: f32 = 0.5;
const RES_BLEND: usize = 32;
const DEFAULT_COUPLING: f32 = 2.25;
const MAX_COUPLING: f32 = 4.5;

/// Self-contained iterative radix-2 Cooley-Tukey complex FFT (`N = 1024`).
struct Fft {
    bitrev: [u16; FFT_N],
    tw_cos: [f32; FFT_N / 2],
    tw_sin: [f32; FFT_N / 2],
}

impl Fft {
    fn new() -> Self {
        let mut bitrev = [0u16; FFT_N];
        for (i, slot) in bitrev.iter_mut().enumerate() {
            *slot = (i as u16).reverse_bits() >> (16 - FFT_BITS);
        }
        let mut tw_cos = [0.0f32; FFT_N / 2];
        let mut tw_sin = [0.0f32; FFT_N / 2];
        for (k, (c, s)) in tw_cos.iter_mut().zip(&mut tw_sin).enumerate() {
            let angle = -2.0 * PI * (k as f64) / (FFT_N as f64);
            *c = angle.cos() as f32;
            *s = angle.sin() as f32;
        }
        Self {
            bitrev,
            tw_cos,
            tw_sin,
        }
    }

    fn transform(&self, re: &mut [f32], im: &mut [f32], inverse: bool) {
        debug_assert_eq!(re.len(), FFT_N);
        debug_assert_eq!(im.len(), FFT_N);
        for (i, &rev) in self.bitrev.iter().enumerate() {
            let j = rev as usize;
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let sign = if inverse { -1.0f32 } else { 1.0f32 };
        let mut len = 2usize;
        while len <= FFT_N {
            let half = len / 2;
            let step = FFT_N / len;
            let mut start = 0usize;
            while start < FFT_N {
                for j in 0..half {
                    let tw = j * step;
                    let wr = self.tw_cos[tw];
                    let wi = sign * self.tw_sin[tw];
                    let i0 = start + j;
                    let i1 = i0 + half;
                    let tr = re[i1] * wr - im[i1] * wi;
                    let ti = re[i1] * wi + im[i1] * wr;
                    re[i1] = re[i0] - tr;
                    im[i1] = im[i0] - ti;
                    re[i0] += tr;
                    im[i0] += ti;
                }
                start += len;
            }
            len <<= 1;
        }
        if inverse {
            let scale = 1.0 / (FFT_N as f32);
            for (r, i) in re.iter_mut().zip(im.iter_mut()) {
                *r *= scale;
                *i *= scale;
            }
        }
    }
}

/// Pure-Rust Constrained Partitioned Block Frequency-Domain Adaptive Filter
/// (PBFDAF / MDF) with a 0–400 ms coarse bulk delay estimator, learned
/// echo-coupling double-talk detection, and a smooth residual echo suppressor.
/// All buffers are allocated once in `new()`.
pub struct Aec {
    fft: Box<Fft>,
    x_re: Vec<[f32; FFT_N]>,
    x_im: Vec<[f32; FFT_N]>,
    w_re: Vec<[f32; FFT_N]>,
    w_im: Vec<[f32; FFT_N]>,
    power: Vec<f32>,
    inst_power: Vec<f32>,
    e_re: Vec<f32>,
    e_im: Vec<f32>,
    y_re: Vec<f32>,
    y_im: Vec<f32>,
    tmp_re: Vec<f32>,
    tmp_im: Vec<f32>,
    render_ring: Vec<[f32; FRAME]>,
    far_env: [f32; ENV_HIST],
    near_env: [f32; ENV_HIST],
    far_decim: Vec<f32>,
    near_decim: Vec<f32>,
    prev_e: [f32; FRAME],
    far_e_ring: [f32; PARTITIONS],
    far_peak_ring: [f32; PARTITIONS],
    e_pow: Vec<f32>,
    y_pow: Vec<f32>,
    res_gain: Vec<f32>,
    head: usize,
    hist_head: usize,
    env_head: usize,
    decim_head: usize,
    near_decim_head: usize,
    hist_count: usize,
    bulk_delay_frames: usize,
    bulk_check_tick: u32,
    bulk_pending_lag: Option<usize>,
    bulk_confirm: u32,
    far_env_active_count: u32,
    has_render: bool,
    converged: bool,
    good_frames: u32,
    dt_hang: u32,
    dt_active: bool,
    dt_streak: u32,
    path_change_frames: u32,
    prev_bb_gain: f32,
    smooth_erle_db: f32,
    echo_coupling: f32,
    est_delay_ms: Option<f32>,
    bg_w_re: Vec<[f32; FFT_N]>,
    bg_w_im: Vec<[f32; FFT_N]>,
    bg_better_frames: u32,
}

impl Default for Aec {
    fn default() -> Self {
        Self::new()
    }
}

impl Aec {
    pub fn new() -> Self {
        Self {
            fft: Box::new(Fft::new()),
            x_re: vec![[0.0; FFT_N]; PARTITIONS],
            x_im: vec![[0.0; FFT_N]; PARTITIONS],
            w_re: vec![[0.0; FFT_N]; PARTITIONS],
            w_im: vec![[0.0; FFT_N]; PARTITIONS],
            bg_w_re: vec![[0.0; FFT_N]; PARTITIONS],
            bg_w_im: vec![[0.0; FFT_N]; PARTITIONS],
            bg_better_frames: 0,
            power: vec![0.0; FFT_N],
            inst_power: vec![0.0; FFT_N],
            e_re: vec![0.0; FFT_N],
            e_im: vec![0.0; FFT_N],
            y_re: vec![0.0; FFT_N],
            y_im: vec![0.0; FFT_N],
            tmp_re: vec![0.0; FFT_N],
            tmp_im: vec![0.0; FFT_N],
            render_ring: vec![[0.0; FRAME]; HIST_FRAMES],
            far_env: [0.0; ENV_HIST],
            near_env: [0.0; ENV_HIST],
            far_decim: vec![0.0; FAR_DECIM_LEN],
            near_decim: vec![0.0; NEAR_DECIM_LEN],
            prev_e: [0.0; FRAME],
            far_e_ring: [0.0; PARTITIONS],
            far_peak_ring: [0.0; PARTITIONS],
            e_pow: vec![0.0; FFT_BINS],
            y_pow: vec![0.0; FFT_BINS],
            res_gain: vec![1.0; FFT_BINS],
            head: PARTITIONS - 1,
            hist_head: HIST_FRAMES - 1,
            env_head: ENV_HIST - 1,
            decim_head: HIST_FRAMES - 1,
            near_decim_head: NEAR_DECIM_FRAMES - 1,
            hist_count: 0,
            bulk_delay_frames: 0,
            bulk_check_tick: 0,
            bulk_pending_lag: None,
            bulk_confirm: 0,
            far_env_active_count: 0,
            has_render: false,
            converged: false,
            good_frames: 0,
            dt_hang: 0,
            dt_active: false,
            dt_streak: 0,
            path_change_frames: 0,
            prev_bb_gain: 1.0,
            smooth_erle_db: 0.0,
            echo_coupling: DEFAULT_COUPLING,
            est_delay_ms: None,
        }
    }

    #[inline]
    fn part_slot(&self, partition: usize) -> usize {
        (self.head + PARTITIONS - partition) % PARTITIONS
    }

    #[inline]
    fn hist_slot(&self, lag: usize) -> usize {
        (self.hist_head + HIST_FRAMES - lag) % HIST_FRAMES
    }

    #[inline]
    fn env_slot(&self, lag: usize) -> usize {
        (self.env_head + ENV_HIST - lag) % ENV_HIST
    }

    fn push_decim(
        buf: &mut [f32],
        head: usize,
        total_frames: usize,
        frame: &[f32; FRAME],
    ) -> usize {
        let next = (head + 1) % total_frames;
        let base = next * DECIM_FRAME;
        let inv = 1.0 / DECIM as f32;
        for (slot, chunk) in buf[base..base + DECIM_FRAME]
            .iter_mut()
            .zip(frame.as_chunks::<DECIM>().0)
        {
            *slot = chunk.iter().sum::<f32>() * inv;
        }
        next
    }

    fn load_partition_from_hist(&mut self, slot: usize, lag: usize) {
        let cur_idx = self.hist_slot(lag);
        let prev_idx = self.hist_slot(lag + 1);
        let cur = &self.render_ring[cur_idx];
        let prev = &self.render_ring[prev_idx];
        let mut energy = 0.0f32;
        let mut max_abs = 0.0f32;
        for &s in cur.iter() {
            energy += s * s;
            max_abs = max_abs.max(s.abs());
        }
        let x_re = &mut self.x_re[slot];
        let x_im = &mut self.x_im[slot];
        x_re[..FRAME].copy_from_slice(prev);
        x_re[FRAME..FRAME * 2].copy_from_slice(cur);
        x_re[FRAME * 2..].fill(0.0);
        x_im.fill(0.0);
        self.fft.transform(x_re, x_im, false);
        self.far_e_ring[slot] = energy / FRAME as f32;
        self.far_peak_ring[slot] = max_abs;
    }

    fn apply_bulk_shift(&mut self, new_bulk: usize) {
        self.bulk_delay_frames = new_bulk;
        for slot in &mut self.w_re {
            slot.fill(0.0);
        }
        for slot in &mut self.w_im {
            slot.fill(0.0);
        }
        for slot in &mut self.bg_w_re {
            slot.fill(0.0);
        }
        for slot in &mut self.bg_w_im {
            slot.fill(0.0);
        }
        self.power.fill(0.0);
        self.inst_power.fill(0.0);
        self.e_pow.fill(0.0);
        self.y_pow.fill(0.0);
        self.res_gain.fill(1.0);
        self.prev_e.fill(0.0);
        self.head = PARTITIONS - 1;
        for p in (0..PARTITIONS).rev() {
            self.head = (self.head + 1) % PARTITIONS;
            let slot = self.head;
            self.load_partition_from_hist(slot, new_bulk + p);
        }
        self.converged = false;
        self.good_frames = 0;
        self.dt_hang = 0;
        self.dt_active = false;
        self.dt_streak = 0;
        self.bg_better_frames = 0;
        self.path_change_frames = 0;
        self.prev_bb_gain = 1.0;
        self.smooth_erle_db = 0.0;
        self.echo_coupling = DEFAULT_COUPLING;
        self.est_delay_ms = None;
        self.bulk_pending_lag = None;
        self.bulk_confirm = 0;
        self.bulk_check_tick = 0;
    }

    /// Lightweight 0–400 ms delay search (zero allocations). Uses mean-removed
    /// 10 ms RMS envelope NCC for speech/modulated signals and falls back to
    /// 4 kHz decimated waveform correlation for stationary signals.
    fn estimate_bulk_delay(&self) -> Option<(usize, f32, f32)> {
        let avail = self.hist_count.min(ENV_HIST);
        if avail < 50 {
            return None;
        }
        let win = (avail - MAX_BULK_LAG).min(40);
        if win < 20 {
            return None;
        }
        let inv_win = 1.0 / win as f64;
        let mut n_mean = 0.0f64;
        for i in 0..win {
            n_mean += f64::from(self.near_env[self.env_slot(i)]);
        }
        n_mean *= inv_win;
        let mut n_var = 0.0f64;
        for i in 0..win {
            let d = f64::from(self.near_env[self.env_slot(i)]) - n_mean;
            n_var += d * d;
        }
        let cur_end = (self.bulk_delay_frames + 15).min(MAX_BULK_LAG);
        if n_var > 1e-4 {
            let mut best_lag = 0usize;
            let mut best_corr = -1.0f64;
            let mut cur_best = -1.0f64;
            for lag in 0..=MAX_BULK_LAG {
                let mut f_mean = 0.0f64;
                for i in 0..win {
                    f_mean += f64::from(self.far_env[self.env_slot(lag + i)]);
                }
                f_mean *= inv_win;
                let mut dot = 0.0f64;
                let mut f_var = 0.0f64;
                for i in 0..win {
                    let nc = f64::from(self.near_env[self.env_slot(i)]) - n_mean;
                    let fc = f64::from(self.far_env[self.env_slot(lag + i)]) - f_mean;
                    dot += nc * fc;
                    f_var += fc * fc;
                }
                let c = if f_var > 1e-4 {
                    dot / (n_var * f_var).sqrt()
                } else {
                    0.0
                };
                if c > best_corr {
                    best_corr = c;
                    best_lag = lag;
                }
                if lag >= self.bulk_delay_frames && lag <= cur_end && c > cur_best {
                    cur_best = c;
                }
            }
            return Some((best_lag, best_corr as f32, cur_best.max(0.0) as f32));
        }

        // Stationary signal fallback: 4 kHz decimated waveform cross-correlation.
        if self.hist_count < HIST_FRAMES {
            return None;
        }
        let wav_win = 160usize; // 40 ms at 4 kHz
        let newest_near = (self.near_decim_head + 1) * DECIM_FRAME - 1;
        let newest_far = (self.decim_head + 1) * DECIM_FRAME - 1;
        let mut n_pow = 0.0f64;
        for i in 0..wav_win {
            let n_idx = (newest_near + NEAR_DECIM_LEN - i) % NEAR_DECIM_LEN;
            let nv = f64::from(self.near_decim[n_idx]);
            n_pow += nv * nv;
        }
        if n_pow < 1e-6 {
            return None;
        }
        let mut best_lag = 0usize;
        let mut best_corr = -1.0f64;
        let mut cur_best = -1.0f64;
        for lag in 0..=MAX_BULK_LAG {
            let mut best_in_frame = 0.0f64;
            for off in (0..DECIM_FRAME).step_by(2) {
                let sl = lag * DECIM_FRAME + off;
                let mut dot = 0.0f64;
                let mut f_pow = 0.0f64;
                for i in 0..wav_win {
                    let n_idx = (newest_near + NEAR_DECIM_LEN - i) % NEAR_DECIM_LEN;
                    let f_idx = (newest_far + FAR_DECIM_LEN - (sl + i)) % FAR_DECIM_LEN;
                    let nv = f64::from(self.near_decim[n_idx]);
                    let fv = f64::from(self.far_decim[f_idx]);
                    dot += nv * fv;
                    f_pow += fv * fv;
                }
                if f_pow >= 1e-6 {
                    let c = dot.abs() / (n_pow * f_pow).sqrt();
                    if c > best_in_frame {
                        best_in_frame = c;
                    }
                }
            }
            if best_in_frame > best_corr {
                best_corr = best_in_frame;
                best_lag = lag;
            }
            if lag >= self.bulk_delay_frames && lag <= cur_end && best_in_frame > cur_best {
                cur_best = best_in_frame;
            }
        }
        Some((best_lag, best_corr as f32, cur_best.max(0.0) as f32))
    }
}

impl EchoCanceller for Aec {
    fn feed_render(&mut self, render: &[f32; FRAME]) {
        self.hist_head = (self.hist_head + 1) % HIST_FRAMES;
        let mut energy = 0.0f32;
        {
            let dst_frame = &mut self.render_ring[self.hist_head];
            for (dst, &raw) in dst_frame.iter_mut().zip(render.iter()) {
                let s = if raw.is_finite() && raw.abs() >= 1e-20 {
                    raw
                } else {
                    0.0
                };
                *dst = s;
                energy += s * s;
            }
        }
        self.hist_count = (self.hist_count + 1).min(ENV_HIST);
        self.env_head = (self.env_head + 1) % ENV_HIST;
        self.far_env[self.env_head] = (energy / FRAME as f32).sqrt();
        self.decim_head = Self::push_decim(
            &mut self.far_decim,
            self.decim_head,
            HIST_FRAMES,
            &self.render_ring[self.hist_head],
        );

        self.head = (self.head + 1) % PARTITIONS;
        let slot = self.head;
        let bulk = self.bulk_delay_frames;
        self.load_partition_from_hist(slot, bulk);
        self.has_render = true;
    }

    fn process_capture(&mut self, capture: &mut [f32; FRAME]) {
        sanitize_frame(capture);
        if !self.has_render {
            return;
        }
        let inv_frame = 1.0 / FRAME as f32;
        let mic_e_raw = capture.iter().map(|&s| s * s).sum::<f32>() * inv_frame;
        self.near_env[self.env_head] = mic_e_raw.sqrt();
        self.near_decim_head = Self::push_decim(
            &mut self.near_decim,
            self.near_decim_head,
            NEAR_DECIM_FRAMES,
            capture,
        );

        let far_e_max = self.far_e_ring.iter().copied().fold(0.0f32, f32::max);
        let far_peak_max = self.far_peak_ring.iter().copied().fold(0.0f32, f32::max);
        let scan = self.hist_count.min(42);
        let mut far_hist_max = 0.0f32;
        for i in 0..scan {
            far_hist_max = far_hist_max.max(self.far_env[self.env_slot(i)]);
        }
        if far_hist_max > 0.02 && mic_e_raw > 1e-4 {
            self.far_env_active_count = self.far_env_active_count.saturating_add(1);
        }

        if far_e_max < 1e-8 && far_hist_max < 1e-4 {
            self.dt_hang = self.dt_hang.saturating_sub(1);
            self.dt_active = self.dt_hang > 0;
            self.prev_e = [0.0; FRAME];
            self.prev_bb_gain = 1.0;
            return;
        }

        // 0. Coarse bulk delay check (only when unconverged and ERLE < 6 dB).
        if !self.converged
            && self.smooth_erle_db < 6.0
            && self.far_env_active_count >= BULK_ACTIVE_MIN
        {
            self.bulk_check_tick = self.bulk_check_tick.saturating_add(1);
            if self.bulk_check_tick >= BULK_CHECK_INTERVAL {
                self.bulk_check_tick = 0;
                if let Some((best_lag, best_corr, cur_best)) = self.estimate_bulk_delay() {
                    let outside =
                        best_lag < self.bulk_delay_frames || best_lag > self.bulk_delay_frames + 15;
                    if outside && best_corr > 0.65 && best_corr > cur_best + 0.20 {
                        let new_bulk = best_lag.saturating_sub(2).min(MAX_BULK_SHIFT);
                        if self
                            .bulk_pending_lag
                            .is_some_and(|prev| prev.abs_diff(new_bulk) <= 2)
                        {
                            self.bulk_confirm = self.bulk_confirm.saturating_add(1);
                        } else {
                            self.bulk_pending_lag = Some(new_bulk);
                            self.bulk_confirm = 1;
                        }
                        if self.bulk_confirm >= BULK_CONFIRM_COUNT {
                            self.apply_bulk_shift(new_bulk);
                            return;
                        }
                    } else {
                        self.bulk_pending_lag = None;
                        self.bulk_confirm = 0;
                    }
                }
            }
        }

        if far_e_max < 1e-8 {
            self.dt_hang = self.dt_hang.saturating_sub(1);
            self.dt_active = self.dt_hang > 0;
            self.prev_e = [0.0; FRAME];
            self.prev_bb_gain = 1.0;
            return;
        }

        // 1. Predicted echo spectrum: Y[k] = sum_p X_p[k] * W_p[k].
        self.y_re.fill(0.0);
        self.y_im.fill(0.0);
        for p in 0..PARTITIONS {
            let slot = self.part_slot(p);
            let xr = &self.x_re[slot];
            let xi = &self.x_im[slot];
            let wr = &self.w_re[p];
            let wi = &self.w_im[p];
            for k in 0..FFT_N {
                self.y_re[k] += xr[k] * wr[k] - xi[k] * wi[k];
                self.y_im[k] += xr[k] * wi[k] + xi[k] * wr[k];
            }
        }
        self.fft.transform(&mut self.y_re, &mut self.y_im, true);

        // 2. Overlap-save linear output lives at [FRAME..FRAME * 2].
        let mut y_time = [0.0f32; FRAME];
        let mut e_time = [0.0f32; FRAME];
        let mut mic_e = 0.0f32;
        let mut echo_e = 0.0f32;
        let mut err_e = 0.0f32;
        let mut dot_ye = 0.0f32;
        for i in 0..FRAME {
            let m = capture[i];
            let raw_y = self.y_re[FRAME + i];
            let y = if raw_y.is_finite() { raw_y } else { 0.0 };
            let e = m - y;
            y_time[i] = y;
            e_time[i] = e;
            mic_e += m * m;
            echo_e += y * y;
            err_e += e * e;
            dot_ye += y * m;
        }
        mic_e *= inv_frame;
        echo_e *= inv_frame;
        err_e *= inv_frame;
        dot_ye *= inv_frame;

        // 3. Double-talk detection with learned echo coupling and coherence.
        // Symmetric soft-clipping (e.g. tanh(3x)) boosts quiet-syllable energy
        // ratios above 2.25 while preserving high correlation with the predicted
        // fundamental; independent near-end speech drops correlation sharply and
        // raises residual energy relative to echo_e.
        let corr_ym = dot_ye / (echo_e * mic_e).sqrt().max(1e-12);
        if far_e_max > 1e-5 && mic_e > 1e-5 {
            let inst_erle = (10.0 * (mic_e / err_e.max(1e-12)).log10()).clamp(-10.0, 60.0);
            self.smooth_erle_db += (inst_erle - self.smooth_erle_db) * 0.1;
        }
        if echo_e > 1e-5 && corr_ym > 0.70 && far_e_max > 1e-5 {
            let ratio = (mic_e / far_e_max).min(MAX_COUPLING);
            let alpha_c = if ratio > self.echo_coupling {
                0.08
            } else {
                0.01
            };
            self.echo_coupling += (ratio - self.echo_coupling) * alpha_c;
        }
        let coupling_bound = (self.echo_coupling * 1.45).clamp(DEFAULT_COUPLING, MAX_COUPLING);
        let loud_near = far_e_max > 1e-6
            && far_peak_max > 1e-4
            && (mic_e > MAX_COUPLING * far_e_max
                || (mic_e > coupling_bound * far_e_max && corr_ym < 0.70));
        let dt_now = if self.converged {
            loud_near
                || (echo_e > 1e-6
                    && err_e > 0.75 * echo_e
                    && err_e > 0.35 * mic_e
                    && mic_e > 1.25 * echo_e
                    && corr_ym < 0.85)
        } else {
            loud_near && mic_e > MAX_COUPLING * far_e_max
        };

        // Uncorrelated double-talk satisfies err_e = near_e <= mic_e, whereas a
        // shifted/glitched echo path causes the converged filter to add energy
        // (err_e > 1.05 * mic_e) or lose correlation (dot_ye < 0.25 * echo_e).
        if self.converged && far_e_max > 1e-5 && mic_e > 1e-4 && echo_e > 1e-5 {
            if (dot_ye < 0.25 * echo_e || err_e > 1.05 * mic_e) && mic_e <= MAX_COUPLING * far_e_max
            {
                self.path_change_frames = self.path_change_frames.saturating_add(1);
                if self.path_change_frames >= PATH_CHANGE_FRAMES {
                    // Clear stale filter weights so old-delay anti-echo cannot
                    // fight re-acquisition after an underrun or room shift.
                    for slot in &mut self.w_re {
                        slot.fill(0.0);
                    }
                    for slot in &mut self.w_im {
                        slot.fill(0.0);
                    }
                    for slot in &mut self.bg_w_re {
                        slot.fill(0.0);
                    }
                    for slot in &mut self.bg_w_im {
                        slot.fill(0.0);
                    }
                    self.bg_better_frames = 0;
                    self.e_pow.fill(0.0);
                    self.y_pow.fill(0.0);
                    self.res_gain.fill(1.0);
                    self.converged = false;
                    self.good_frames = 0;
                    self.path_change_frames = 0;
                    self.dt_hang = 0;
                    self.dt_streak = 0;
                    self.est_delay_ms = None;
                    self.smooth_erle_db = 0.0;
                    self.prev_bb_gain = 1.0;
                    self.prev_e = [0.0; FRAME];
                }
            } else {
                self.path_change_frames = 0;
            }
        } else {
            self.path_change_frames = 0;
        }

        if dt_now {
            self.dt_hang = DT_HANG_FRAMES;
            self.dt_streak = self.dt_streak.saturating_add(1);
        } else {
            self.dt_hang = self.dt_hang.saturating_sub(1);
            if self.dt_hang == 0 {
                self.dt_streak = 0;
            }
        }
        self.dt_active = self.dt_hang > 0;

        if !self.converged
            && !loud_near
            && far_e_max > 1e-6
            && mic_e > 1e-6
            && echo_e > 0.15 * mic_e
            && err_e < 0.25 * mic_e
            && dot_ye > 0.40 * echo_e
        {
            self.good_frames = self.good_frames.saturating_add(1);
            if self.good_frames >= CONVERGE_FRAMES {
                self.converged = true;
            }
        }

        // 4. Error spectrum E[k] (zero-padded outside [FRAME..FRAME * 2]).
        self.e_re[..FRAME].fill(0.0);
        self.e_re[FRAME..FRAME * 2].copy_from_slice(&e_time);
        self.e_re[FRAME * 2..].fill(0.0);
        self.e_im.fill(0.0);
        self.fft.transform(&mut self.e_re, &mut self.e_im, false);

        // 5. Shadow-filter constrained PBFDAF update:
        //    - When not in double-talk, adapt directly into foreground weights.
        //    - When a soft DT trigger persists past DT_MAX_FREEZE without a loud
        //      near-end signal, adapt the background filter and promote it only
        //      when it beats the foreground error cleanly (breaks vowel deadlock
        //      without corrupting foreground during real double-talk).
        let fg_adapt = !self.dt_active && far_e_max > 1e-6 && mic_e > 1e-8;
        let bg_probe = self.dt_active
            && !loud_near
            && self.dt_streak > DT_MAX_FREEZE
            && far_e_max > 1e-6
            && mic_e > 1e-8;
        let use_bg = bg_probe;
        if fg_adapt || bg_probe {
            self.inst_power.fill(0.0);
            for p in 0..PARTITIONS {
                let slot = self.part_slot(p);
                let xr = &self.x_re[slot];
                let xi = &self.x_im[slot];
                for k in 0..FFT_N {
                    self.inst_power[k] += xr[k] * xr[k] + xi[k] * xi[k];
                }
            }
            let mut mean_p = 0.0f32;
            for (sp, &ip) in self.power.iter_mut().zip(&self.inst_power) {
                *sp += (ip - *sp) * POWER_ALPHA;
                mean_p += (*sp).max(ip);
            }
            mean_p /= FFT_N as f32;
            let reg = mean_p * 0.001 + 1e-6;

            // Compute background error if probing during extended DT streak.
            let mut bg_err_e = err_e;
            if use_bg {
                self.tmp_re.fill(0.0);
                self.tmp_im.fill(0.0);
                for p in 0..PARTITIONS {
                    let slot = self.part_slot(p);
                    let xr = &self.x_re[slot];
                    let xi = &self.x_im[slot];
                    let wr = &self.bg_w_re[p];
                    let wi = &self.bg_w_im[p];
                    for k in 0..FFT_N {
                        self.tmp_re[k] += xr[k] * wr[k] - xi[k] * wi[k];
                        self.tmp_im[k] += xr[k] * wi[k] + xi[k] * wr[k];
                    }
                }
                self.fft.transform(&mut self.tmp_re, &mut self.tmp_im, true);
                let mut sum = 0.0f32;
                for i in 0..FRAME {
                    let y = if self.tmp_re[FRAME + i].is_finite() {
                        self.tmp_re[FRAME + i]
                    } else {
                        0.0
                    };
                    let e = capture[i] - y;
                    self.tmp_re[FRAME + i] = e;
                    sum += e * e;
                }
                bg_err_e = sum * inv_frame;
                self.tmp_re[..FRAME].fill(0.0);
                self.tmp_re[FRAME * 2..].fill(0.0);
                self.tmp_im.fill(0.0);
                self.fft
                    .transform(&mut self.tmp_re, &mut self.tmp_im, false);
                // Temporarily store background error in y_re/y_im (overwritten in step 6).
                self.y_re.copy_from_slice(&self.tmp_re);
                self.y_im.copy_from_slice(&self.tmp_im);
            }

            let err_ratio = (err_e / mic_e.max(1e-12)).clamp(0.0, 1.0);
            let alpha = if use_bg {
                0.70
            } else if self.converged {
                0.45 + 0.45 * err_ratio.sqrt()
            } else {
                0.90
            };

            let mut best_p = 0usize;
            let mut best_w_energy = 0.0f32;
            for p in 0..PARTITIONS {
                let slot = self.part_slot(p);
                let xr = &self.x_re[slot];
                let xi = &self.x_im[slot];
                let (err_re, err_im) = if use_bg {
                    (&self.y_re, &self.y_im)
                } else {
                    (&self.e_re, &self.e_im)
                };
                for k in 0..FFT_N {
                    let denom = self.inst_power[k].max(self.power[k]) + reg;
                    let step = alpha / denom;
                    let er = err_re[k];
                    let ei = err_im[k];
                    // conj(X_p[k]) * E[k]
                    self.tmp_re[k] = (xr[k] * er + xi[k] * ei) * step;
                    self.tmp_im[k] = (xr[k] * ei - xi[k] * er) * step;
                }
                // Constrain gradient to causal FIR taps [0..FRAME].
                self.fft.transform(&mut self.tmp_re, &mut self.tmp_im, true);
                self.tmp_re[FRAME..].fill(0.0);
                self.tmp_im.fill(0.0);
                self.fft
                    .transform(&mut self.tmp_re, &mut self.tmp_im, false);

                let (wr, wi) = if use_bg {
                    (&mut self.bg_w_re[p], &mut self.bg_w_im[p])
                } else {
                    (&mut self.w_re[p], &mut self.w_im[p])
                };
                let mut w_energy = 0.0f32;
                for k in 0..FFT_N {
                    let mut nr = wr[k] * WEIGHT_LEAK + self.tmp_re[k];
                    let mut ni = wi[k] * WEIGHT_LEAK + self.tmp_im[k];
                    if !nr.is_finite() || !ni.is_finite() {
                        nr = 0.0;
                        ni = 0.0;
                    }
                    wr[k] = nr;
                    wi[k] = ni;
                    w_energy += nr * nr + ni * ni;
                }
                if !use_bg {
                    self.bg_w_re[p].copy_from_slice(&self.w_re[p]);
                    self.bg_w_im[p].copy_from_slice(&self.w_im[p]);
                }
                if w_energy > best_w_energy {
                    best_w_energy = w_energy;
                    best_p = p;
                }
            }

            if use_bg {
                if bg_err_e < err_e * 0.65 {
                    self.bg_better_frames = self.bg_better_frames.saturating_add(1);
                    if self.bg_better_frames >= 3 {
                        for p in 0..PARTITIONS {
                            self.w_re[p].copy_from_slice(&self.bg_w_re[p]);
                            self.w_im[p].copy_from_slice(&self.bg_w_im[p]);
                        }
                        self.bg_better_frames = 0;
                        self.dt_hang = 0;
                        self.dt_active = false;
                        self.dt_streak = 0;
                    }
                } else {
                    self.bg_better_frames = 0;
                }
            }

            if !use_bg && self.converged && best_w_energy > 1e-6 {
                self.tmp_re.copy_from_slice(&self.w_re[best_p]);
                self.tmp_im.copy_from_slice(&self.w_im[best_p]);
                self.fft.transform(&mut self.tmp_re, &mut self.tmp_im, true);
                let mut best_tap = 0usize;
                let mut best_abs = 0.0f32;
                for (tap, &v) in self.tmp_re[..FRAME].iter().enumerate() {
                    let a = v.abs();
                    if a > best_abs {
                        best_abs = a;
                        best_tap = tap;
                    }
                }
                self.est_delay_ms = Some(
                    ((self.bulk_delay_frames * FRAME + best_p * FRAME + best_tap) as f32) * 1000.0
                        / RATE as f32,
                );
            }
        }

        // 6. Clean predicted-echo spectrum (matching E[k]'s [FRAME..FRAME * 2] window)
        // for the residual echo suppressor.
        self.y_re[..FRAME].fill(0.0);
        self.y_re[FRAME..FRAME * 2].copy_from_slice(&y_time);
        self.y_re[FRAME * 2..].fill(0.0);
        self.y_im.fill(0.0);
        self.fft.transform(&mut self.y_re, &mut self.y_im, false);

        // Track smoothed predicted echo power across bins so single-talk RES
        // also attenuates nonlinear speaker harmonics (e.g. clipping).
        let mut y_pow_sum = 0.0f32;
        for k in 0..FFT_BINS {
            let er = self.e_re[k];
            let ei = self.e_im[k];
            let yr = self.y_re[k];
            let yi = self.y_im[k];
            let ep = er * er + ei * ei;
            let yp = yr * yr + yi * yi;
            self.e_pow[k] += (ep - self.e_pow[k]) * if ep > self.e_pow[k] { 0.5 } else { 0.25 };
            self.y_pow[k] += (yp - self.y_pow[k]) * if yp > self.y_pow[k] { 0.5 } else { 0.25 };
            y_pow_sum += self.y_pow[k];
        }
        let y_mean_pow = y_pow_sum / FFT_BINS as f32;

        let mut gain_sum = 0.0f32;
        let mut needs_filter = false;
        for k in 0..FFT_BINS {
            let er = self.e_re[k];
            let ei = self.e_im[k];
            let ep = er * er + ei * ei;
            let ep_eff = if self.dt_active {
                ep.max(self.e_pow[k])
            } else {
                self.e_pow[k]
            };

            let raw_gain = if !self.dt_active && far_e_max > 1e-5 && self.converged {
                let res_echo = self.y_pow[k] * 3.5 + y_mean_pow * 0.30;
                let num = (self.e_pow[k] - res_echo).max(0.0);
                (num / (self.e_pow[k] + 1e-9)).sqrt().clamp(RES_FLOOR, 1.0)
            } else if self.dt_active {
                if ep_eff >= self.y_pow[k] * 0.5 {
                    1.0
                } else {
                    let num = (ep_eff - self.y_pow[k] * 0.25).max(0.0);
                    (num / (ep_eff + 1e-9)).sqrt().clamp(RES_DT_FLOOR, 1.0)
                }
            } else {
                1.0
            };
            let step = if raw_gain > self.res_gain[k] {
                0.85
            } else {
                0.25
            };
            let g = (self.res_gain[k] + (raw_gain - self.res_gain[k]) * step).clamp(0.0, 1.0);
            self.res_gain[k] = g;
            gain_sum += g;
            if g < 0.999 {
                needs_filter = true;
            }
        }
        let bb_gain = gain_sum / FFT_BINS as f32;

        if needs_filter {
            self.tmp_re[..FRAME].copy_from_slice(&self.prev_e);
            self.tmp_re[FRAME..FRAME * 2].copy_from_slice(&e_time);
            self.tmp_re[FRAME * 2..].fill(0.0);
            self.tmp_im.fill(0.0);
            self.fft
                .transform(&mut self.tmp_re, &mut self.tmp_im, false);
            for k in 0..FFT_BINS {
                let g = self.res_gain[k];
                self.tmp_re[k] *= g;
                self.tmp_im[k] *= g;
                if k > 0 && k < FFT_N / 2 {
                    let sym = FFT_N - k;
                    self.tmp_re[sym] *= g;
                    self.tmp_im[sym] *= g;
                }
            }
            self.fft.transform(&mut self.tmp_re, &mut self.tmp_im, true);
            capture.copy_from_slice(&self.tmp_re[FRAME..FRAME * 2]);
            if (bb_gain - self.prev_bb_gain).abs() > 0.05 {
                for (i, sample) in capture[..RES_BLEND].iter_mut().enumerate() {
                    let mix = i as f32 / RES_BLEND as f32;
                    let old = e_time[i] * self.prev_bb_gain;
                    *sample = old + (*sample - old) * mix;
                }
            }
        } else {
            capture.copy_from_slice(&e_time);
            if self.prev_bb_gain < 0.999 {
                for (i, sample) in capture[..RES_BLEND].iter_mut().enumerate() {
                    let mix = i as f32 / RES_BLEND as f32;
                    let old = e_time[i] * self.prev_bb_gain;
                    *sample = old + (*sample - old) * mix;
                }
            }
        }
        self.prev_e = e_time;
        self.prev_bb_gain = bb_gain;
        sanitize_frame(capture);
    }

    fn reset(&mut self) {
        for slot in &mut self.x_re {
            slot.fill(0.0);
        }
        for slot in &mut self.x_im {
            slot.fill(0.0);
        }
        for slot in &mut self.w_re {
            slot.fill(0.0);
        }
        for slot in &mut self.w_im {
            slot.fill(0.0);
        }
        for slot in &mut self.bg_w_re {
            slot.fill(0.0);
        }
        for slot in &mut self.bg_w_im {
            slot.fill(0.0);
        }
        self.bg_better_frames = 0;
        self.dt_streak = 0;
        self.power.fill(0.0);
        self.inst_power.fill(0.0);
        self.e_re.fill(0.0);
        self.e_im.fill(0.0);
        self.y_re.fill(0.0);
        self.y_im.fill(0.0);
        self.tmp_re.fill(0.0);
        self.tmp_im.fill(0.0);
        for frame in &mut self.render_ring {
            frame.fill(0.0);
        }
        self.far_env.fill(0.0);
        self.near_env.fill(0.0);
        self.far_decim.fill(0.0);
        self.near_decim.fill(0.0);
        self.prev_e.fill(0.0);
        self.far_e_ring.fill(0.0);
        self.far_peak_ring.fill(0.0);
        self.e_pow.fill(0.0);
        self.y_pow.fill(0.0);
        self.res_gain.fill(1.0);
        self.head = PARTITIONS - 1;
        self.hist_head = HIST_FRAMES - 1;
        self.env_head = ENV_HIST - 1;
        self.decim_head = HIST_FRAMES - 1;
        self.near_decim_head = NEAR_DECIM_FRAMES - 1;
        self.hist_count = 0;
        self.bulk_delay_frames = 0;
        self.bulk_check_tick = 0;
        self.bulk_pending_lag = None;
        self.bulk_confirm = 0;
        self.far_env_active_count = 0;
        self.has_render = false;
        self.converged = false;
        self.good_frames = 0;
        self.dt_hang = 0;
        self.dt_active = false;
        self.path_change_frames = 0;
        self.prev_bb_gain = 1.0;
        self.smooth_erle_db = 0.0;
        self.echo_coupling = DEFAULT_COUPLING;
        self.est_delay_ms = None;
    }

    fn delay_ms(&self) -> Option<f32> {
        self.est_delay_ms
    }

    fn double_talk(&self) -> bool {
        self.dt_active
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

        // 4800 samples = 100 ms = 100 chunks (> MAX_CHUNKS = 64).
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

        // Non-multiple of STEP (500 samples).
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
    fn fft_roundtrip_and_parseval_match() {
        let fft = Fft::new();
        let src = colored_signal(42, FFT_N, 0.4);
        let mut re = src.clone();
        let mut im = vec![0.0f32; FFT_N];
        let time_e: f64 = src.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
        fft.transform(&mut re, &mut im, false);
        let freq_e: f64 = re
            .iter()
            .zip(&im)
            .map(|(&r, &i)| f64::from(r) * f64::from(r) + f64::from(i) * f64::from(i))
            .sum::<f64>()
            / FFT_N as f64;
        assert!((time_e - freq_e).abs() < 1e-3, "{time_e} vs {freq_e}");
        fft.transform(&mut re, &mut im, true);
        let max_err = src
            .iter()
            .zip(&re)
            .zip(&im)
            .fold(0.0f32, |m, ((&s, &r), &i)| {
                m.max((s - r).abs()).max(i.abs())
            });
        assert!(max_err < 1e-5, "roundtrip error {max_err}");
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
    fn aec_cancels_echo_at_multiple_delays() {
        for delay_ms in [15usize, 45, 85, 120] {
            let delay_samples = delay_ms * (RATE as usize / 1000);
            let total = RATE as usize * 3; // 3 s
            let far = colored_signal(100 + delay_ms as u64, total, 0.35);
            let echo = apply_rir(&far, delay_samples, None);
            let mut aec = Aec::new();
            let mut residual = vec![0.0f32; total];
            for start in (0..total).step_by(FRAME) {
                let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
                let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
                aec.feed_render(f);
                aec.process_capture(&mut c);
                residual[start..start + FRAME].copy_from_slice(&c);
            }
            let tail = RATE as usize * 2;
            let db = erle_db(&echo[tail..], &residual[tail..]);
            assert!(db >= 20.0, "delay {delay_ms} ms ERLE only {db:.1} dB");
            let est = aec.delay_ms().expect("expected converged delay estimate");
            assert!(
                (est - delay_ms as f32).abs() < 3.0,
                "delay {delay_ms} ms estimated as {est:.2} ms"
            );
        }
    }

    #[test]
    fn aec_cancels_nonlinear_clipped_echo() {
        let total = RATE as usize * 3;
        let far = colored_signal(777, total, 0.45);
        let echo = apply_rir(&far, 45 * 48, Some(2.8));
        let mut aec = Aec::new();
        let mut residual = vec![0.0f32; total];
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
            let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
            aec.feed_render(f);
            aec.process_capture(&mut c);
            residual[start..start + FRAME].copy_from_slice(&c);
        }
        let tail = RATE as usize * 2;
        let db = erle_db(&echo[tail..], &residual[tail..]);
        assert!(db >= 18.0, "nonlinear ERLE only {db:.1} dB");
    }

    #[test]
    fn aec_preserves_near_end_during_double_talk() {
        let rate = RATE as usize;
        let total = rate * 4; // 0..2s far only, 2..3s double-talk, 3..4s far only
        let far = colored_signal(11, total, 0.35);
        let near_src = colored_signal(99, total, 0.30);
        let echo = apply_rir(&far, 45 * 48, None);
        let mut near = vec![0.0f32; total];
        near[rate * 2..rate * 3].copy_from_slice(&near_src[rate * 2..rate * 3]);

        let mut aec = Aec::new();
        let mut out = vec![0.0f32; total];
        let mut saw_dt = false;
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
            let mut c = [0.0f32; FRAME];
            for i in 0..FRAME {
                c[i] = echo[start + i] + near[start + i];
            }
            aec.feed_render(f);
            aec.process_capture(&mut c);
            if (rate * 2..rate * 3).contains(&start) && aec.double_talk() {
                saw_dt = true;
            }
            out[start..start + FRAME].copy_from_slice(&c);
        }
        assert!(saw_dt, "double-talk detector never fired");
        let dt_range = rate * 2 + FRAME * 5..rate * 3;
        let near_rms = rms(&near[dt_range.clone()]);
        let out_rms = rms(&out[dt_range.clone()]);
        assert!(
            out_rms >= near_rms * 0.75 && out_rms <= near_rms * 1.25,
            "near rms {near_rms} became {out_rms}"
        );
        let c = corr(&near[dt_range.clone()], &out[dt_range]);
        assert!(c >= 0.85, "near-end correlation during DT was {c:.3}");

        // Filter must not have diverged: ERLE stays high after double-talk ends.
        let post = rate * 3 + rate / 2..total;
        let db = erle_db(&echo[post.clone()], &out[post]);
        assert!(db >= 18.0, "post-DT ERLE dropped to {db:.1} dB");
    }

    #[test]
    fn aec_survives_nan_inf_denormals_and_resets() {
        let mut aec = Aec::new();
        let mut bad = [f32::NAN; FRAME];
        bad[0] = f32::INFINITY;
        bad[1] = f32::NEG_INFINITY;
        bad[2] = 1e-40;
        let mut cap = bad;
        aec.feed_render(&bad);
        aec.process_capture(&mut cap);
        assert!(cap.iter().all(|s| s.is_finite()));

        let total = RATE as usize * 2;
        let far = colored_signal(55, total, 0.35);
        let echo = apply_rir(&far, 45 * 48, None);
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
            let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
            aec.feed_render(f);
            aec.process_capture(&mut c);
            assert!(c.iter().all(|s| s.is_finite()));
        }
        assert!(aec.delay_ms().is_some());
        aec.reset();
        assert_eq!(aec.delay_ms(), None);
        assert!(!aec.double_talk());

        // After reset, re-converges cleanly.
        let mut residual = vec![0.0f32; total];
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
            let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
            aec.feed_render(f);
            aec.process_capture(&mut c);
            residual[start..start + FRAME].copy_from_slice(&c);
        }
        let db = erle_db(&echo[RATE as usize..], &residual[RATE as usize..]);
        assert!(db >= 18.0, "post-reset ERLE only {db:.1} dB");
    }

    fn modulated_signal(seed: u64, len: usize, amp: f32) -> Vec<f32> {
        let mut out = colored_signal(seed, len, amp);
        for (i, slot) in out.iter_mut().enumerate() {
            let t = i as f64 / f64::from(RATE);
            let place = (t - 0.2).rem_euclid(1.6);
            let on = t >= 0.2 && place < 1.1;
            let env = if on {
                (0.35 + 0.65 * (t * PI * 4.0).sin().abs()) as f32
            } else {
                0.0
            };
            *slot *= env;
        }
        out
    }

    #[test]
    fn aec_cancels_bluetooth_delays_240ms_and_320ms() {
        // Stationary colored signal exercises the 4 kHz waveform fallback.
        for delay_ms in [240usize, 320] {
            let total = RATE as usize * 4;
            let far = colored_signal(100 + delay_ms as u64, total, 0.35);
            let echo = apply_rir(&far, delay_ms * (RATE as usize / 1000), None);
            let mut aec = Aec::new();
            let mut residual = vec![0.0f32; total];
            for start in (0..total).step_by(FRAME) {
                let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
                let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
                aec.feed_render(f);
                aec.process_capture(&mut c);
                residual[start..start + FRAME].copy_from_slice(&c);
            }
            let tail = RATE as usize * 3;
            let db = erle_db(&echo[tail..], &residual[tail..]);
            assert!(
                db >= 20.0,
                "stationary delay {delay_ms} ms ERLE only {db:.1} dB"
            );
            let est = aec.delay_ms().expect("expected converged delay estimate");
            assert!(
                (est - delay_ms as f32).abs() < 3.0,
                "stationary delay {delay_ms} ms estimated as {est:.2} ms"
            );
        }

        // Modulated speech-like signal exercises the 10 ms RMS envelope NCC path.
        for delay_ms in [240usize, 320] {
            let total = RATE as usize * 5;
            let far = modulated_signal(100 + delay_ms as u64, total, 0.45);
            let echo = apply_rir(&far, delay_ms * (RATE as usize / 1000), None);
            let mut aec = Aec::new();
            let mut residual = vec![0.0f32; total];
            for start in (0..total).step_by(FRAME) {
                let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
                let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
                aec.feed_render(f);
                aec.process_capture(&mut c);
                residual[start..start + FRAME].copy_from_slice(&c);
            }
            let tail = RATE as usize * 3;
            let db = erle_db(&echo[tail..], &residual[tail..]);
            assert!(
                db >= 20.0,
                "modulated delay {delay_ms} ms ERLE only {db:.1} dB"
            );
            let est = aec.delay_ms().expect("expected converged delay estimate");
            assert!(
                (est - delay_ms as f32).abs() < 3.0,
                "modulated delay {delay_ms} ms estimated as {est:.2} ms"
            );
        }
    }

    #[test]
    fn aec_recovers_from_40ms_underrun_glitch_and_drift() {
        let rate = RATE as usize;
        let total = rate * 4;
        let glitch_at = rate * 2;
        for shift_frames in [4isize, -4] {
            let far = colored_signal(22, total, 0.35);
            let echo = apply_rir(&far, 60 * 48, None);
            let mut aec = Aec::new();
            let mut out = vec![0.0f32; total];
            for start in (0..total).step_by(FRAME) {
                let src = if start < glitch_at {
                    start as isize
                } else {
                    start as isize - shift_frames * FRAME as isize
                };
                let render = if src >= 0 && (src as usize + FRAME) <= total {
                    let s = src as usize;
                    far[s..s + FRAME].try_into().unwrap()
                } else {
                    [0.0f32; FRAME]
                };
                let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
                aec.feed_render(&render);
                aec.process_capture(&mut c);
                out[start..start + FRAME].copy_from_slice(&c);
            }
            // Must recover >= 20 dB within 1.5 s of the 40 ms glitch.
            let win = rate * 3..rate * 3 + rate / 2;
            let db = erle_db(&echo[win.clone()], &out[win]);
            assert!(
                db >= 20.0,
                "glitch shift {} ms recovered to only {db:.1} dB within 1.5 s",
                shift_frames * 10
            );
        }
    }

    #[test]
    fn aec_cancels_strong_tanh3_clipped_echo() {
        let total = RATE as usize * 3;
        let raw_far = colored_signal(777, total, 1.0);
        let drive = 3.0f32;
        let drive_norm = drive.tanh();
        let clipped: Vec<f32> = raw_far
            .iter()
            .map(|&x| (x * drive).tanh() / drive_norm)
            .collect();
        let echo = apply_rir(&clipped, 45 * 48, None);
        let mut aec = Aec::new();
        let mut residual = vec![0.0f32; total];
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = raw_far[start..start + FRAME].try_into().unwrap();
            let mut c: [f32; FRAME] = echo[start..start + FRAME].try_into().unwrap();
            aec.feed_render(f);
            aec.process_capture(&mut c);
            residual[start..start + FRAME].copy_from_slice(&c);
        }
        let tail = RATE as usize * 2;
        let db = erle_db(&echo[tail..], &residual[tail..]);
        assert!(db >= 20.0, "tanh(g=3) clipped ERLE only {db:.1} dB");
    }

    #[test]
    fn aec_no_false_bulk_shifts_during_double_talk() {
        let rate = RATE as usize;
        // 1. Converged double-talk (including loud 2.5x near-end).
        for near_amp in [0.30f32, 0.80] {
            let total = rate * 4;
            let far = colored_signal(11, total, 0.35);
            let near_src = colored_signal(99, total, near_amp);
            let echo = apply_rir(&far, 45 * 48, None);
            let mut near = vec![0.0f32; total];
            near[rate * 2..rate * 3].copy_from_slice(&near_src[rate * 2..rate * 3]);

            let mut aec = Aec::new();
            let mut out = vec![0.0f32; total];
            let mut saw_dt = false;
            for start in (0..total).step_by(FRAME) {
                let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
                let mut c = [0.0f32; FRAME];
                for i in 0..FRAME {
                    c[i] = echo[start + i] + near[start + i];
                }
                aec.feed_render(f);
                aec.process_capture(&mut c);
                assert_eq!(
                    aec.bulk_delay_frames, 0,
                    "false bulk shift during converged DT (near_amp={near_amp})"
                );
                if (rate * 2..rate * 3).contains(&start) && aec.double_talk() {
                    saw_dt = true;
                }
                out[start..start + FRAME].copy_from_slice(&c);
            }
            assert!(saw_dt);
            let dt_range = rate * 2 + FRAME * 5..rate * 3;
            let near_rms = rms(&near[dt_range.clone()]);
            let out_rms = rms(&out[dt_range.clone()]);
            assert!(out_rms >= near_rms * 0.75 && out_rms <= near_rms * 1.25);
            assert!(corr(&near[dt_range.clone()], &out[dt_range]) >= 0.85);
            let post = rate * 3 + rate / 2..total;
            assert!(erle_db(&echo[post.clone()], &out[post]) >= 20.0);
        }

        // 2. Cold-start double-talk with uncorrelated modulated voices.
        let total = rate * 2;
        let far = modulated_signal(31, total, 0.35);
        let near = modulated_signal(89, total, 0.65);
        let echo = apply_rir(&far, 45 * 48, None);
        let mut aec = Aec::new();
        for start in (0..total).step_by(FRAME) {
            let f: &[f32; FRAME] = far[start..start + FRAME].try_into().unwrap();
            let mut c = [0.0f32; FRAME];
            for i in 0..FRAME {
                c[i] = echo[start + i] + near[start + i];
            }
            aec.feed_render(f);
            aec.process_capture(&mut c);
            assert_eq!(
                aec.bulk_delay_frames, 0,
                "false bulk shift during cold-start double-talk"
            );
        }
    }
}
