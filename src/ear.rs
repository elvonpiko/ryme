//! Microphone in, speakers out.
//!
//! The sound callback only moves samples through a lock-free ring. Everything
//! else sits on a normal thread, one 10 ms frame at a time: `mic` turns samples
//! into packets and `playout` turns packets into samples. A device that runs at
//! another rate than 48 kHz is resampled on that thread.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rtrb::{Consumer, Producer, RingBuffer};
use ryme_server::VoicePipe;
use tokio::sync::mpsc::UnboundedSender;

use crate::dsp::{default_aec, peak, rms, Rate, FRAME, RATE};
use crate::mic::{DenoiseMode, How, Mic};
pub use crate::playout::Mix;
use crate::playout::{PlayoutStats, Speakers};

const RING: usize = 16_384;
/// Played frames kept for the echo canceller while the microphone is late.
const REFERENCE: usize = 64;

type Wake = Arc<(Mutex<bool>, Condvar)>;

fn new_wake() -> Wake {
    Arc::new((Mutex::new(false), Condvar::new()))
}

fn signal_wake(wake: &Wake) {
    let mut flag = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    *flag = true;
    wake.1.notify_all();
}

fn wait_wake(wake: &Wake, dur: Duration) {
    let guard = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    if *guard {
        return;
    }
    let _ = wake.1.wait_timeout_while(guard, dur, |stopped| !*stopped);
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioTelemetry {
    pub jitter_ms: f32,
    pub loss_pct: f32,
    pub concealed: u64,
    pub late: u64,
    pub target_ms: f32,
}

#[derive(Default)]
struct TelemetryAtomics {
    jitter_bits: AtomicU32,
    loss_bits: AtomicU32,
    target_bits: AtomicU32,
    concealed: AtomicU64,
    late: AtomicU64,
}

impl TelemetryAtomics {
    fn store(&self, stats: PlayoutStats) {
        self.jitter_bits
            .store(stats.jitter_ms.to_bits(), Ordering::Relaxed);
        self.loss_bits
            .store(stats.loss_pct.to_bits(), Ordering::Relaxed);
        self.target_bits
            .store(stats.target_ms.to_bits(), Ordering::Relaxed);
        self.concealed.store(stats.concealed, Ordering::Relaxed);
        self.late.store(stats.late, Ordering::Relaxed);
    }

    fn load(&self) -> AudioTelemetry {
        AudioTelemetry {
            jitter_ms: f32::from_bits(self.jitter_bits.load(Ordering::Relaxed)),
            loss_pct: f32::from_bits(self.loss_bits.load(Ordering::Relaxed)),
            concealed: self.concealed.load(Ordering::Relaxed),
            late: self.late.load(Ordering::Relaxed),
            target_ms: f32::from_bits(self.target_bits.load(Ordering::Relaxed)),
        }
    }
}

fn denoise_mode_from_u8(value: u8) -> DenoiseMode {
    match value {
        0 => DenoiseMode::Off,
        2 => DenoiseMode::Strong,
        _ => DenoiseMode::Balanced,
    }
}

fn denoise_mode_to_u8(mode: DenoiseMode) -> u8 {
    match mode {
        DenoiseMode::Off => 0,
        DenoiseMode::Balanced => 1,
        DenoiseMode::Strong => 2,
    }
}

pub struct Ear {
    stop: Arc<AtomicBool>,
    wake: Wake,
    muted: Arc<AtomicBool>,
    deaf: Arc<AtomicBool>,
    live: Arc<AtomicBool>,
    ptt: Arc<AtomicBool>,
    denoise: Arc<AtomicBool>,
    denoise_mode: Arc<AtomicU8>,
    aec: Arc<AtomicBool>,
    tcp: Arc<AtomicBool>,
    speakerphone: Arc<AtomicBool>,
    vkey: Arc<AtomicBool>,
    levels: Arc<Mutex<HashMap<u32, Mix>>>,
    input: Arc<Mutex<String>>,
    output: Arc<Mutex<String>>,
    reset_in: Arc<AtomicBool>,
    reset_out: Arc<AtomicBool>,
    applied_in: Arc<Mutex<String>>,
    applied_out: Arc<Mutex<String>>,
    fail_in: Arc<AtomicBool>,
    fail_out: Arc<AtomicBool>,
    peak: Arc<AtomicU32>,
    tone_left: Arc<AtomicU32>,
    telemetry: Arc<TelemetryAtomics>,
    me: Arc<AtomicU32>,
    pub mic: bool,
    pub speakers: bool,
    thread: Option<JoinHandle<()>>,
}

/// Local microphone and speakers, with no server. The welcome card uses this
/// so a person can see the meter and hear a tone before they invite anyone.
pub struct Preview {
    stop: Arc<AtomicBool>,
    wake: Wake,
    input: Arc<Mutex<String>>,
    output: Arc<Mutex<String>>,
    reset_in: Arc<AtomicBool>,
    reset_out: Arc<AtomicBool>,
    applied_in: Arc<Mutex<String>>,
    applied_out: Arc<Mutex<String>>,
    fail_in: Arc<AtomicBool>,
    fail_out: Arc<AtomicBool>,
    peak: Arc<AtomicU32>,
    tone_left: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

impl Ear {
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_deaf(&self, deaf: bool) {
        self.deaf.store(deaf, Ordering::Relaxed);
    }

    pub fn set_live(&self, live: bool) {
        self.live.store(live, Ordering::Relaxed);
    }

    /// Push-to-talk holds the microphone until V is down. Off means open mic.
    pub fn set_ptt(&self, ptt: bool) {
        self.ptt.store(ptt, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn set_denoise(&self, on: bool) {
        self.denoise.store(on, Ordering::Relaxed);
        if on {
            if self.denoise_mode.load(Ordering::Relaxed) == 0 {
                self.denoise_mode.store(1, Ordering::Relaxed);
            }
        } else {
            self.denoise_mode.store(0, Ordering::Relaxed);
        }
    }

    pub fn set_denoise_mode(&self, mode: DenoiseMode) {
        self.denoise_mode
            .store(denoise_mode_to_u8(mode), Ordering::Relaxed);
        self.denoise
            .store(mode != DenoiseMode::Off, Ordering::Relaxed);
    }

    pub fn set_aec(&self, on: bool) {
        self.aec.store(on, Ordering::Relaxed);
    }

    pub fn set_tcp(&self, tcp: bool) {
        self.tcp.store(tcp, Ordering::Relaxed);
    }

    pub fn telemetry(&self) -> AudioTelemetry {
        self.telemetry.load()
    }

    /// Speakerphone ducks the mic while local playback is loud. A headset leaves this off.
    pub fn set_speakerphone(&self, on: bool) {
        self.speakerphone.store(on, Ordering::Relaxed);
    }

    /// The configured letter, as seen by the window. The audio thread also reads
    /// the keyboard where the platform allows it.
    pub fn set_vkey(&self, down: bool) {
        self.vkey.store(down, Ordering::Relaxed);
        WINDOW_KEY.store(down, Ordering::Relaxed);
    }

    /// The seat changed when the call moved from TCP onto QUIC.
    pub fn set_me(&self, me: u32) {
        self.me.store(me, Ordering::Relaxed);
    }

    pub fn set_levels(&self, levels: HashMap<u32, Mix>) {
        *self.levels.lock().unwrap() = levels;
    }

    /// 0 to 100, from the microphone. Stays available while muted, so a test
    /// does not transmit.
    pub fn level(&self) -> u32 {
        self.peak.load(Ordering::Relaxed)
    }

    pub fn play_tone(&self) {
        self.tone_left.store(40, Ordering::Relaxed);
    }

    pub fn set_input(&self, name: &str) {
        *self.input.lock().unwrap() = device_label(name);
        self.reset_in.store(true, Ordering::Relaxed);
    }

    pub fn set_output(&self, name: &str) {
        *self.output.lock().unwrap() = device_label(name);
        self.reset_out.store(true, Ordering::Relaxed);
    }

    /// The device that is actually open. A failed switch leaves this in place.
    pub fn applied_input(&self) -> String {
        self.applied_in.lock().unwrap().clone()
    }

    pub fn applied_output(&self) -> String {
        self.applied_out.lock().unwrap().clone()
    }

    /// True once, after a requested microphone could not be opened.
    pub fn take_input_fault(&self) -> bool {
        self.fail_in.swap(false, Ordering::Relaxed)
    }

    /// True once, after requested speakers could not be opened.
    pub fn take_output_fault(&self) -> bool {
        self.fail_out.swap(false, Ordering::Relaxed)
    }
}

impl Preview {
    pub fn start(input: &str, output: &str) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let wake = new_wake();
        let input = Arc::new(Mutex::new(device_label(input)));
        let output = Arc::new(Mutex::new(device_label(output)));
        let reset_in = Arc::new(AtomicBool::new(false));
        let reset_out = Arc::new(AtomicBool::new(false));
        let applied_in = Arc::new(Mutex::new(input.lock().unwrap().clone()));
        let applied_out = Arc::new(Mutex::new(output.lock().unwrap().clone()));
        let fail_in = Arc::new(AtomicBool::new(false));
        let fail_out = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU32::new(0));
        let tone_left = Arc::new(AtomicU32::new(0));
        let thread = thread::spawn({
            let stop = stop.clone();
            let wake = wake.clone();
            let input = input.clone();
            let output = output.clone();
            let reset_in = reset_in.clone();
            let reset_out = reset_out.clone();
            let applied_in = applied_in.clone();
            let applied_out = applied_out.clone();
            let fail_in = fail_in.clone();
            let fail_out = fail_out.clone();
            let peak = peak.clone();
            let tone_left = tone_left.clone();
            move || {
                preview_loop(
                    stop,
                    wake,
                    input,
                    output,
                    reset_in,
                    reset_out,
                    applied_in,
                    applied_out,
                    fail_in,
                    fail_out,
                    peak,
                    tone_left,
                )
            }
        });
        Self {
            stop,
            wake,
            input,
            output,
            reset_in,
            reset_out,
            applied_in,
            applied_out,
            fail_in,
            fail_out,
            peak,
            tone_left,
            thread: Some(thread),
        }
    }

    pub fn level(&self) -> u32 {
        self.peak.load(Ordering::Relaxed)
    }

    pub fn play_tone(&self) {
        self.tone_left.store(40, Ordering::Relaxed);
    }

    pub fn set_input(&self, name: &str) {
        *self.input.lock().unwrap() = device_label(name);
        self.reset_in.store(true, Ordering::Relaxed);
    }

    pub fn set_output(&self, name: &str) {
        *self.output.lock().unwrap() = device_label(name);
        self.reset_out.store(true, Ordering::Relaxed);
    }

    pub fn applied_input(&self) -> String {
        self.applied_in.lock().unwrap().clone()
    }

    pub fn applied_output(&self) -> String {
        self.applied_out.lock().unwrap().clone()
    }

    pub fn take_input_fault(&self) -> bool {
        self.fail_in.swap(false, Ordering::Relaxed)
    }

    pub fn take_output_fault(&self) -> bool {
        self.fail_out.swap(false, Ordering::Relaxed)
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        signal_wake(&self.wake);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Ear {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        signal_wake(&self.wake);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Microphone state the audio thread starts with. Transmission stays off
/// (`live` is false) until the caller has the intended room.
pub struct Gate {
    pub muted: bool,
    pub deaf: bool,
    pub ptt: bool,
    pub denoise: bool,
    pub speakerphone: bool,
}

/// True only when this client is in the intended room, the mic is open, and
/// push-to-talk is either off or held.
pub fn may_send(live: bool, muted: bool, keyed: bool) -> bool {
    live && !muted && keyed
}

pub fn open(
    pipe: VoicePipe,
    me: u32,
    speaking: UnboundedSender<(u32, bool)>,
    gate: Gate,
    input: &str,
    output: &str,
    is_tcp: bool,
) -> Ear {
    let stop = Arc::new(AtomicBool::new(false));
    let wake = new_wake();
    let muted = Arc::new(AtomicBool::new(gate.muted));
    let deaf = Arc::new(AtomicBool::new(gate.deaf));
    let live = Arc::new(AtomicBool::new(false));
    let ptt = Arc::new(AtomicBool::new(gate.ptt));
    let denoise = Arc::new(AtomicBool::new(gate.denoise));
    let denoise_mode = Arc::new(AtomicU8::new(if gate.denoise { 1 } else { 0 }));
    let aec = Arc::new(AtomicBool::new(true));
    let tcp = Arc::new(AtomicBool::new(is_tcp));
    let speakerphone = Arc::new(AtomicBool::new(gate.speakerphone));
    let vkey = Arc::new(AtomicBool::new(false));
    let levels = Arc::new(Mutex::new(HashMap::new()));
    let input = Arc::new(Mutex::new(device_label(input)));
    let output = Arc::new(Mutex::new(device_label(output)));
    let reset_in = Arc::new(AtomicBool::new(false));
    let reset_out = Arc::new(AtomicBool::new(false));
    let applied_in = Arc::new(Mutex::new(input.lock().unwrap().clone()));
    let applied_out = Arc::new(Mutex::new(output.lock().unwrap().clone()));
    let fail_in = Arc::new(AtomicBool::new(false));
    let fail_out = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU32::new(0));
    let tone_left = Arc::new(AtomicU32::new(0));
    let telemetry = Arc::new(TelemetryAtomics::default());
    let me_id = Arc::new(AtomicU32::new(me));
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let thread = thread::spawn({
        let stop = stop.clone();
        let wake = wake.clone();
        let muted = muted.clone();
        let deaf = deaf.clone();
        let live = live.clone();
        let ptt = ptt.clone();
        let denoise = denoise.clone();
        let denoise_mode = denoise_mode.clone();
        let aec = aec.clone();
        let tcp = tcp.clone();
        let speakerphone = speakerphone.clone();
        let vkey = vkey.clone();
        let levels = levels.clone();
        let input = input.clone();
        let output = output.clone();
        let reset_in = reset_in.clone();
        let reset_out = reset_out.clone();
        let applied_in = applied_in.clone();
        let applied_out = applied_out.clone();
        let fail_in = fail_in.clone();
        let fail_out = fail_out.clone();
        let peak = peak.clone();
        let tone_left = tone_left.clone();
        let telemetry = telemetry.clone();
        let me_id = me_id.clone();
        move || {
            run(
                pipe,
                me_id,
                speaking,
                stop,
                wake,
                muted,
                deaf,
                live,
                ptt,
                denoise,
                denoise_mode,
                aec,
                tcp,
                speakerphone,
                vkey,
                levels,
                input,
                output,
                reset_in,
                reset_out,
                applied_in,
                applied_out,
                fail_in,
                fail_out,
                peak,
                tone_left,
                telemetry,
                ready_tx,
            )
        }
    });
    let opened = ready_rx
        .recv_timeout(Duration::from_secs(3))
        .unwrap_or(Opened {
            mic: false,
            speakers: false,
        });
    Ear {
        stop,
        wake,
        muted,
        deaf,
        live,
        ptt,
        denoise,
        denoise_mode,
        aec,
        tcp,
        speakerphone,
        vkey,
        levels,
        input,
        output,
        reset_in,
        reset_out,
        applied_in,
        applied_out,
        fail_in,
        fail_out,
        peak,
        tone_left,
        telemetry,
        me: me_id,
        mic: opened.mic,
        speakers: opened.speakers,
        thread: Some(thread),
    }
}

struct Opened {
    mic: bool,
    speakers: bool,
}

#[cfg(windows)]
struct TimerPeriodGuard;

#[cfg(windows)]
impl TimerPeriodGuard {
    fn new() -> Self {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(period: u32) -> u32;
        }
        unsafe {
            timeBeginPeriod(1);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for TimerPeriodGuard {
    fn drop(&mut self) {
        #[link(name = "winmm")]
        extern "system" {
            fn timeEndPeriod(period: u32) -> u32;
        }
        unsafe {
            timeEndPeriod(1);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    pipe: VoicePipe,
    me: Arc<AtomicU32>,
    speaking: UnboundedSender<(u32, bool)>,
    stop: Arc<AtomicBool>,
    wake: Wake,
    muted: Arc<AtomicBool>,
    deaf: Arc<AtomicBool>,
    live: Arc<AtomicBool>,
    ptt: Arc<AtomicBool>,
    denoise: Arc<AtomicBool>,
    denoise_mode: Arc<AtomicU8>,
    aec: Arc<AtomicBool>,
    tcp: Arc<AtomicBool>,
    speakerphone: Arc<AtomicBool>,
    vkey: Arc<AtomicBool>,
    levels: Arc<Mutex<HashMap<u32, Mix>>>,
    input: Arc<Mutex<String>>,
    output: Arc<Mutex<String>>,
    reset_in: Arc<AtomicBool>,
    reset_out: Arc<AtomicBool>,
    applied_in: Arc<Mutex<String>>,
    applied_out: Arc<Mutex<String>>,
    fail_in: Arc<AtomicBool>,
    fail_out: Arc<AtomicBool>,
    peak_out: Arc<AtomicU32>,
    tone_left: Arc<AtomicU32>,
    telemetry: Arc<TelemetryAtomics>,
    ready: std::sync::mpsc::SyncSender<Opened>,
) {
    #[cfg(windows)]
    let _timer_period = TimerPeriodGuard::new();
    let cap_rates = Arc::new(AtomicU32::new(0));
    let play_rates = Arc::new(AtomicU32::new(0));
    let cap_opens = Arc::new(AtomicU32::new(0));
    let play_opens = Arc::new(AtomicU32::new(0));
    let play_need = Arc::new(AtomicU32::new(0));
    raise_priority();
    let deadline = Instant::now() + Duration::from_secs(2);
    let capture = spawn_capture(
        stop.clone(),
        wake.clone(),
        input,
        reset_in,
        applied_in,
        fail_in,
        cap_rates.clone(),
        cap_opens.clone(),
    );
    let playback = spawn_playback(
        stop.clone(),
        wake.clone(),
        output,
        reset_out,
        applied_out,
        fail_out,
        play_rates.clone(),
        play_opens.clone(),
        play_need.clone(),
    );
    let (cap_rate, cap_rx, mic, cap_thread) = wait_device(capture, deadline);
    let (play_rate, play_tx, speakers_on, play_thread) = wait_device(playback, deadline);
    let mut cap_rx = Some(cap_rx);
    let mut play_tx = Some(play_tx);
    let _ = ready.send(Opened {
        mic,
        speakers: speakers_on,
    });

    let mut sender = Mic::new();
    let mut aec_active = aec.load(Ordering::Relaxed);
    if let Some(s) = sender.as_mut() {
        s.set_aec(if aec_active {
            Some(default_aec())
        } else {
            None
        });
    }
    let mut reference = Reference::default();
    let mut speakers = Speakers::new();
    speakers.set_tcp(tcp.load(Ordering::Relaxed));
    let mut shown: HashMap<u32, bool> = HashMap::new();
    let mut cap_pace = Rate::new(cap_rate, RATE);
    let mut play_pace = Rate::new(RATE, play_rate);
    let mut cap_48 = Vec::<f32>::new();
    let mut pending_play = Vec::<f32>::new();
    let mut seen_cap = cap_rate;
    let mut seen_play = play_rate;
    let mut seen_cap_open = cap_opens.load(Ordering::Relaxed);
    let mut seen_play_open = play_opens.load(Ordering::Relaxed);
    let mut tone_phase = 0.0f32;
    let mut duck = Duck::default();
    let mut margin = Margin::new(&SHORT);
    let mut was_deaf = false;
    let mut captured = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        // Only another device is another room. Forgetting the echo for less than
        // that lets it through until it has been learned again.
        let mut new_device = false;
        if follow_open(&cap_opens, &mut seen_cap_open, &cap_rates, &mut seen_cap)
            || follow_rate(&cap_rates, &mut seen_cap)
        {
            cap_pace = Rate::new(seen_cap, RATE);
            cap_48.clear();
            if let Some(rx) = cap_rx.as_mut() {
                discard_consumer(rx);
            }
            new_device = true;
        }
        if follow_open(
            &play_opens,
            &mut seen_play_open,
            &play_rates,
            &mut seen_play,
        ) || follow_rate(&play_rates, &mut seen_play)
        {
            play_pace = Rate::new(RATE, seen_play);
            pending_play.clear();
            reference.clear();
            new_device = true;
        }
        let deaf_now = deaf.load(Ordering::Relaxed);
        if deaf_now && !was_deaf {
            speakers.clear();
            for (id, _) in shown.clone() {
                tell(&speaking, &mut shown, id, false);
            }
        }
        was_deaf = deaf_now;
        speakers.set_tcp(tcp.load(Ordering::Relaxed));
        while let Some((arrived, packet)) = pipe.try_recv() {
            if !deaf_now {
                speakers.push(arrived, &packet);
            }
        }
        // Mix playback first so freshly rendered frames are available to AEC3
        // before processing capture, never injecting synthetic silence.
        if let Some(tx) = play_tx.as_mut() {
            let target =
                margin.staged(Instant::now(), seen_play, play_need.load(Ordering::Relaxed));
            let mut ready = RING - tx.slots() + pending_play.len();
            while ready < target {
                let mut mix = [0f32; FRAME];
                let levels = levels.lock().unwrap().clone();
                speakers.mix(Instant::now(), &levels, &mut mix, |id, on| {
                    tell(&speaking, &mut shown, id, on)
                });
                if tone_left.load(Ordering::Relaxed) > 0 {
                    tone_left.fetch_sub(1, Ordering::Relaxed);
                    add_tone(&mut mix, &mut tone_phase);
                }
                reference.played(&mix);
                duck.played(rms(&mix));
                let before = pending_play.len();
                play_pace.convert(&mix, &mut pending_play);
                ready += pending_play.len() - before;
            }
            let (done, _) = tx.push_partial_slice(&pending_play);
            let written = done.len();
            pending_play.drain(..written);
        }
        let who = me.load(Ordering::Relaxed);
        let push = ptt.load(Ordering::Relaxed);
        let keyed = !push || vkey.load(Ordering::Relaxed) || key_held();
        let open = may_send(
            live.load(Ordering::Relaxed),
            muted.load(Ordering::Relaxed),
            keyed,
        );
        if let Some(sender) = sender.as_mut() {
            let want_aec = aec.load(Ordering::Relaxed);
            if want_aec != aec_active {
                aec_active = want_aec;
                sender.set_aec(if aec_active {
                    Some(default_aec())
                } else {
                    None
                });
                new_device = false;
            }
            let skipped = pull_capture(&mut cap_rx, &mut cap_pace, &mut cap_48, seen_cap);
            // Samples the ring could not take are still time that passed.
            let lost = at_48k(skipped + take_capture_dropped() as usize, seen_cap);
            sender.skip(lost);
            reference.missed(lost);
            // The microphone was away, so no samples arrived and the clock
            // stood still. Listeners would hear everything after it as late.
            let away = captured.elapsed();
            if away > Duration::from_millis(100) {
                let behind = (away.as_secs_f64() * f64::from(RATE)) as u32;
                let lost = behind.saturating_sub(cap_48.len() as u32);
                sender.skip(lost);
                reference.missed(lost);
                captured = Instant::now();
            } else if !cap_48.is_empty() || skipped > 0 {
                captured = Instant::now();
            }
            if new_device && aec_active {
                sender.reset_aec();
            }
            let (frames, rest) = cap_48.as_chunks::<FRAME>();
            let mode = denoise_mode_from_u8(denoise_mode.load(Ordering::Relaxed));
            let clean = denoise.load(Ordering::Relaxed) && mode != DenoiseMode::Off;
            let use_duck = speakerphone.load(Ordering::Relaxed) && !aec_active;
            for frame in frames {
                let frame: &[f32; FRAME] = frame;
                // Everything played since the last captured frame. When capture
                // runs ahead there is nothing, and nothing is made up.
                while let Some(render) = reference.next() {
                    if aec_active {
                        sender.feed_render(&render);
                    }
                }
                let how = How {
                    open,
                    held: push,
                    clean,
                    denoise_mode: mode,
                    keep: duck.keep(use_duck, rms(frame)),
                };
                let shown = sender.frame(frame, how, |packet| pipe.send(packet));
                remember_peak(&peak_out, shown);
            }
            let rest = rest.len();
            cap_48.drain(..cap_48.len() - rest);
            tell(&speaking, &mut shown, who, open && sender.talking());
        } else {
            reference.clear();
        }
        let stats = speakers.stats();
        CONCEALED.store(stats.concealed, Ordering::Relaxed);
        LATE.store(stats.late, Ordering::Relaxed);
        telemetry.store(stats);
        wait_wake(&wake, Duration::from_millis(2));
    }
    let _ = cap_thread.join();
    let _ = play_thread.join();
}

/// A game that takes every core must not starve the call. Linux does not allow
/// this without extra rights, and its sound server already keeps a longer queue.
fn raise_priority() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> isize;
            fn SetThreadPriority(thread: isize, priority: i32) -> i32;
        }
        const THREAD_PRIORITY_HIGHEST: i32 = 2;
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
        }
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
    }
}

/// How much sound to keep ready for the device: what it takes at once, and a
/// margin for this thread waking up late. The margin starts small, grows on a
/// machine that ran short, and is given back when that was only a moment.
struct Margin<'a> {
    short: &'a AtomicU32,
    seen: u32,
    ms: u32,
    /// When it last changed.
    since: Instant,
    /// How long without running short before less is tried.
    patience: Duration,
    /// Less is being tried.
    trying: bool,
}

const MARGIN_MS: (u32, u32) = (8, 40);
const PATIENCE: (Duration, Duration) = (Duration::from_secs(60), Duration::from_secs(1_800));

impl<'a> Margin<'a> {
    fn new(short: &'a AtomicU32) -> Self {
        Self {
            seen: short.load(Ordering::Relaxed),
            short,
            ms: MARGIN_MS.0,
            since: Instant::now(),
            patience: PATIENCE.0,
            trying: false,
        }
    }

    fn staged(&mut self, now: Instant, rate: u32, need: u32) -> usize {
        let short = self.short.load(Ordering::Relaxed);
        if short != self.seen {
            self.seen = short;
            self.ms = (self.ms + 4).min(MARGIN_MS.1);
            self.since = now;
            if std::mem::take(&mut self.trying) {
                // It was needed after all. Each try may cost a gap.
                self.patience = (self.patience * 2).min(PATIENCE.1);
            }
        } else if self.ms > MARGIN_MS.0 && now.saturating_duration_since(self.since) > self.patience
        {
            self.ms -= 4;
            self.since = now;
            self.trying = true;
        }
        let need = if need == 0 { rate / 100 } else { need };
        (need + rate * self.ms / 1000) as usize
    }
}

/// Speakerphone. The microphone hears the speakers, so it is turned down while
/// they are loud. A headset does not use it.
#[derive(Default)]
struct Duck {
    playing: f32,
}

impl Duck {
    fn played(&mut self, level: f32) {
        // Sound leaves the device, crosses the room and comes back a little
        // later than it was mixed.
        self.playing = level.max(self.playing * 0.93);
    }

    fn keep(&self, speakerphone: bool, mic: f32) -> f32 {
        if !speakerphone || self.playing < 0.01 {
            return 1.0;
        }
        // Talking over somebody has to win against them.
        let over = mic / self.playing;
        ((over - 0.25) / 0.5).clamp(0.05, 1.0)
    }
}

static CONCEALED: AtomicU64 = AtomicU64::new(0);
static LATE: AtomicU64 = AtomicU64::new(0);
/// Times the speakers wanted sound that was not ready.
static SHORT: AtomicU32 = AtomicU32::new(0);

/// What the speakers were given, for the echo canceller to find in what the
/// microphone hears. It is given a frame for each captured one. When capture
/// loses sound, as much is forgotten here, so the two stay in step and the
/// canceller keeps what it has learned.
#[derive(Default)]
pub struct Reference {
    frames: VecDeque<[f32; FRAME]>,
    /// Captured samples lost, less than a frame of them.
    missed: usize,
}

impl Reference {
    pub fn played(&mut self, mix: &[f32; FRAME]) {
        if self.frames.len() == REFERENCE {
            self.frames.pop_front();
        }
        self.frames.push_back(*mix);
    }

    pub fn missed(&mut self, samples: u32) {
        self.missed += samples as usize;
        let gone = (self.missed / FRAME).min(self.frames.len());
        self.missed %= FRAME;
        self.frames.drain(..gone);
    }

    pub fn next(&mut self) -> Option<[f32; FRAME]> {
        self.frames.pop_front()
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.missed = 0;
    }
}

#[cfg(test)]
pub fn shorts() -> u32 {
    SHORT.load(Ordering::Relaxed)
}

/// Gaps filled in, packets too late to play, and microphone blocks the capture
/// ring could not take.
pub fn health_line() -> String {
    format!(
        "{} concealed · {} late · {} mic drops",
        CONCEALED.load(Ordering::Relaxed),
        LATE.load(Ordering::Relaxed),
        capture_overrun_total()
    )
}

fn tell(
    speaking: &UnboundedSender<(u32, bool)>,
    shown: &mut HashMap<u32, bool>,
    id: u32,
    on: bool,
) {
    if shown.get(&id).copied() == Some(on) {
        return;
    }
    shown.insert(id, on);
    let _ = speaking.send((id, on));
}

fn device_label(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() || name.contains(['\n', '\r']) {
        "default".to_string()
    } else {
        name.to_string()
    }
}

fn remember_peak(peak: &AtomicU32, loud: f32) {
    peak.store((loud * 100.0).clamp(0.0, 100.0) as u32, Ordering::Relaxed);
}

fn add_tone(mix: &mut [f32], phase: &mut f32) {
    let step = std::f32::consts::TAU * 440.0 / RATE as f32;
    for sample in mix.iter_mut() {
        *sample = (*sample + phase.sin() * 0.2).clamp(-1.0, 1.0);
        *phase += step;
    }
}

#[allow(clippy::too_many_arguments)]
fn preview_loop(
    stop: Arc<AtomicBool>,
    wake: Wake,
    input: Arc<Mutex<String>>,
    output: Arc<Mutex<String>>,
    reset_in: Arc<AtomicBool>,
    reset_out: Arc<AtomicBool>,
    applied_in: Arc<Mutex<String>>,
    applied_out: Arc<Mutex<String>>,
    fail_in: Arc<AtomicBool>,
    fail_out: Arc<AtomicBool>,
    peak_out: Arc<AtomicU32>,
    tone_left: Arc<AtomicU32>,
) {
    let cap_rates = Arc::new(AtomicU32::new(0));
    let play_rates = Arc::new(AtomicU32::new(0));
    let cap_opens = Arc::new(AtomicU32::new(0));
    let play_opens = Arc::new(AtomicU32::new(0));
    let deadline = Instant::now() + Duration::from_secs(2);
    let capture = spawn_capture(
        stop.clone(),
        wake.clone(),
        input,
        reset_in,
        applied_in,
        fail_in,
        cap_rates.clone(),
        cap_opens.clone(),
    );
    let playback = spawn_playback(
        stop.clone(),
        wake.clone(),
        output,
        reset_out,
        applied_out,
        fail_out,
        play_rates.clone(),
        play_opens.clone(),
        Arc::new(AtomicU32::new(0)),
    );
    let (cap_rate, cap_rx, _, cap_thread) = wait_device(capture, deadline);
    let (play_rate, play_tx, _, play_thread) = wait_device(playback, deadline);
    let mut cap_rx = Some(cap_rx);
    let mut play_tx = Some(play_tx);
    let mut cap_pace = Rate::new(cap_rate, RATE);
    let mut play_pace = Rate::new(RATE, play_rate);
    let mut seen_cap = cap_rate;
    let mut seen_play = play_rate;
    let mut seen_cap_open = cap_opens.load(Ordering::Relaxed);
    let mut seen_play_open = play_opens.load(Ordering::Relaxed);
    let mut cap_48 = Vec::<f32>::new();
    let mut pending = Vec::<f32>::new();
    let mut phase = 0.0f32;
    while !stop.load(Ordering::Relaxed) {
        if follow_open(&cap_opens, &mut seen_cap_open, &cap_rates, &mut seen_cap)
            || follow_rate(&cap_rates, &mut seen_cap)
        {
            cap_pace = Rate::new(seen_cap, RATE);
            cap_48.clear();
            if let Some(rx) = cap_rx.as_mut() {
                discard_consumer(rx);
            }
        }
        if follow_open(
            &play_opens,
            &mut seen_play_open,
            &play_rates,
            &mut seen_play,
        ) || follow_rate(&play_rates, &mut seen_play)
        {
            play_pace = Rate::new(RATE, seen_play);
            pending.clear();
        }
        pull_capture(&mut cap_rx, &mut cap_pace, &mut cap_48, seen_cap);
        while cap_48.len() >= FRAME {
            let mut frame = [0f32; FRAME];
            frame.copy_from_slice(&cap_48[..FRAME]);
            cap_48.drain(..FRAME);
            remember_peak(&peak_out, peak(&frame));
        }
        if play_tx.is_some() && tone_left.load(Ordering::Relaxed) > 0 {
            let _ = tone_left.fetch_sub(1, Ordering::Relaxed);
            let mut mix = [0f32; FRAME];
            add_tone(&mut mix, &mut phase);
            play_pace.convert(&mix, &mut pending);
            if let Some(tx) = play_tx.as_mut() {
                let written = {
                    let (done, _) = tx.push_partial_slice(&pending);
                    done.len()
                };
                pending.drain(..written);
            }
        }
        wait_wake(&wake, Duration::from_millis(2));
    }
    let _ = cap_thread.join();
    let _ = play_thread.join();
}

struct DeviceStart<T> {
    end: T,
    ready: std::sync::mpsc::Receiver<(bool, u32)>,
    thread: JoinHandle<()>,
}

fn wait_device<T>(started: DeviceStart<T>, deadline: Instant) -> (u32, T, bool, JoinHandle<()>) {
    let left = deadline.saturating_duration_since(Instant::now());
    match started.ready.recv_timeout(left) {
        Ok((true, rate)) => (rate, started.end, true, started.thread),
        _ => (RATE, started.end, false, started.thread),
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_capture(
    stop: Arc<AtomicBool>,
    wake: Wake,
    name: Arc<Mutex<String>>,
    reset: Arc<AtomicBool>,
    applied: Arc<Mutex<String>>,
    failed: Arc<AtomicBool>,
    rate_out: Arc<AtomicU32>,
    opens: Arc<AtomicU32>,
) -> DeviceStart<Consumer<f32>> {
    let (producer, consumer) = RingBuffer::<f32>::new(RING);
    let (ready_tx, ready) = std::sync::mpsc::sync_channel(1);
    let thread = thread::spawn(move || {
        capture_thread(
            stop, wake, producer, ready_tx, name, reset, applied, failed, rate_out, opens,
        )
    });
    DeviceStart {
        end: consumer,
        ready,
        thread,
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_playback(
    stop: Arc<AtomicBool>,
    wake: Wake,
    name: Arc<Mutex<String>>,
    reset: Arc<AtomicBool>,
    applied: Arc<Mutex<String>>,
    failed: Arc<AtomicBool>,
    rate_out: Arc<AtomicU32>,
    opens: Arc<AtomicU32>,
    play_need: Arc<AtomicU32>,
) -> DeviceStart<Producer<f32>> {
    let (producer, consumer) = RingBuffer::<f32>::new(RING);
    let (ready_tx, ready) = std::sync::mpsc::sync_channel(1);
    let thread = thread::spawn(move || {
        playback_thread(
            stop, wake, consumer, ready_tx, name, reset, applied, failed, rate_out, opens,
            play_need,
        )
    });
    DeviceStart {
        end: producer,
        ready,
        thread,
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn capture_thread(
    stop: Arc<AtomicBool>,
    wake: Wake,
    mut producer: Producer<f32>,
    ready: std::sync::mpsc::SyncSender<(bool, u32)>,
    name: Arc<Mutex<String>>,
    reset: Arc<AtomicBool>,
    applied: Arc<Mutex<String>>,
    failed: Arc<AtomicBool>,
    rate_out: Arc<AtomicU32>,
    opens: Arc<AtomicU32>,
) {
    let mut pcm: Option<alsa::Pcm> = None;
    let mut opened_name = String::new();
    let mut announced = false;
    let mut channels = 1usize;
    let mut buf = vec![0i16; FRAME];
    while !stop.load(Ordering::Relaxed) {
        let switching = reset.swap(false, Ordering::Relaxed);
        let chosen = name.lock().unwrap().clone();
        if pcm.is_none() || (switching && chosen != opened_name) {
            let opened = alsa::open(true, &chosen)
                .map(|fresh| (fresh, chosen.clone()))
                .or_else(|| {
                    (chosen != "default")
                        .then(|| alsa::open(true, "default"))
                        .flatten()
                        .map(|fresh| (fresh, "default".to_string()))
                });
            match opened {
                Some((fresh, used)) => {
                    if let Some(old) = pcm.take() {
                        unsafe { alsa::snd_pcm_close(old.pcm) };
                    }
                    channels = fresh.channels as usize;
                    buf.resize(FRAME * channels, 0);
                    let rate = fresh.rate;
                    pcm = Some(fresh);
                    opened_name = used.clone();
                    *applied.lock().unwrap() = used;
                    rate_out.store(rate, Ordering::Relaxed);
                    note_open(&opens);
                    if !announced {
                        let _ = ready.send((true, rate));
                        announced = true;
                    }
                }
                None => {
                    if pcm.is_none() {
                        if !announced {
                            let _ = ready.send((false, RATE));
                            announced = true;
                        }
                        wait_wake(&wake, Duration::from_millis(400));
                        continue;
                    }
                    keep_opened(&name, &chosen, &opened_name);
                    failed.store(true, Ordering::Relaxed);
                }
            }
        }
        let Some(handle) = pcm.as_ref().map(|opened| opened.pcm) else {
            continue;
        };
        let read = unsafe {
            alsa::snd_pcm_readi(handle, buf.as_mut_ptr().cast(), FRAME as std::ffi::c_ulong)
        };
        if read <= 0 {
            if !alsa::again(read) && unsafe { alsa::snd_pcm_recover(handle, read as i32, 1) } < 0 {
                if let Some(old) = pcm.take() {
                    unsafe { alsa::snd_pcm_close(old.pcm) };
                }
            }
            wait_wake(&wake, Duration::from_millis(2));
            continue;
        }
        let frames = (read as usize).min(FRAME);
        push_i16(&mut producer, &buf[..frames * channels], channels);
    }
    if let Some(old) = pcm {
        unsafe { alsa::snd_pcm_close(old.pcm) };
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn playback_thread(
    stop: Arc<AtomicBool>,
    wake: Wake,
    mut consumer: Consumer<f32>,
    ready: std::sync::mpsc::SyncSender<(bool, u32)>,
    name: Arc<Mutex<String>>,
    reset: Arc<AtomicBool>,
    applied: Arc<Mutex<String>>,
    failed: Arc<AtomicBool>,
    rate_out: Arc<AtomicU32>,
    opens: Arc<AtomicU32>,
    play_need: Arc<AtomicU32>,
) {
    let mut pcm: Option<alsa::Pcm> = None;
    let mut opened_name = String::new();
    let mut announced = false;
    let mut channels = 1usize;
    let mut pending: Option<PcmBlock> = None;
    let mut edge = Edge::default();
    let mut fed = false;
    while !stop.load(Ordering::Relaxed) {
        let switching = reset.swap(false, Ordering::Relaxed);
        let chosen = name.lock().unwrap().clone();
        if pcm.is_none() || (switching && chosen != opened_name) {
            pending = None;
            let opened = alsa::open(false, &chosen)
                .map(|fresh| (fresh, chosen.clone()))
                .or_else(|| {
                    (chosen != "default")
                        .then(|| alsa::open(false, "default"))
                        .flatten()
                        .map(|fresh| (fresh, "default".to_string()))
                });
            match opened {
                Some((fresh, used)) => {
                    if let Some(old) = pcm.take() {
                        unsafe { alsa::snd_pcm_close(old.pcm) };
                    }
                    channels = fresh.channels as usize;
                    let rate = fresh.rate;
                    play_need.store(fresh.period, Ordering::Relaxed);
                    discard_consumer(&mut consumer);
                    pcm = Some(fresh);
                    opened_name = used.clone();
                    *applied.lock().unwrap() = used;
                    rate_out.store(rate, Ordering::Relaxed);
                    note_open(&opens);
                    if !announced {
                        let _ = ready.send((true, rate));
                        announced = true;
                    }
                }
                None => {
                    if pcm.is_none() {
                        if !announced {
                            let _ = ready.send((false, RATE));
                            announced = true;
                        }
                        wait_wake(&wake, Duration::from_millis(400));
                        continue;
                    }
                    keep_opened(&name, &chosen, &opened_name);
                    failed.store(true, Ordering::Relaxed);
                }
            }
        }
        let Some(handle) = pcm.as_ref().map(|opened| opened.pcm) else {
            continue;
        };
        if pending.is_none() {
            // The device still has sound to play, so there is time to wait for
            // the rest of this block. Filling it with silence now is a click.
            if consumer.slots() < FRAME && alsa::queued(handle) > (FRAME / 2) as i64 {
                wait_wake(&wake, Duration::from_millis(1));
                continue;
            }
            let enough = consumer.slots() >= FRAME;
            if fed && !enough {
                SHORT.fetch_add(1, Ordering::Relaxed);
            }
            fed = enough;
            pending = Some(take_playback(&mut consumer, &mut edge, channels));
        }
        let wrote = {
            let Some(block) = pending.as_mut() else {
                continue;
            };
            let wrote = unsafe {
                alsa::snd_pcm_writei(
                    handle,
                    block.rest().as_ptr().cast(),
                    (block.frames - block.sent) as std::ffi::c_ulong,
                )
            };
            (wrote, note_write(block, classify_pcm(wrote)))
        };
        match wrote.1 {
            PcmStep::Done => pending = None,
            PcmStep::Pending => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let wait = unsafe { alsa::snd_pcm_wait(handle, 20) };
                if wait < 0 {
                    match classify_pcm(wait as i64) {
                        PcmWrite::Underrun => {
                            if unsafe { alsa::snd_pcm_recover(handle, wait, 1) } < 0 {
                                if let Some(old) = pcm.take() {
                                    unsafe { alsa::snd_pcm_close(old.pcm) };
                                }
                                pending = None;
                            }
                        }
                        PcmWrite::Removed => {
                            if let Some(old) = pcm.take() {
                                unsafe { alsa::snd_pcm_close(old.pcm) };
                            }
                            pending = None;
                        }
                        _ => {}
                    }
                }
            }
            PcmStep::Recover => {
                if unsafe { alsa::snd_pcm_recover(handle, wrote.0 as i32, 1) } < 0 {
                    if let Some(old) = pcm.take() {
                        unsafe { alsa::snd_pcm_close(old.pcm) };
                    }
                    pending = None;
                }
            }
            PcmStep::Close => {
                if let Some(old) = pcm.take() {
                    unsafe { alsa::snd_pcm_close(old.pcm) };
                }
                pending = None;
            }
        }
    }
    if let Some(old) = pcm {
        unsafe { alsa::snd_pcm_close(old.pcm) };
    }
}

#[cfg(target_os = "linux")]
mod alsa {
    use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CString};

    #[link(name = "libasound.so.2", kind = "dylib", modifiers = "+verbatim")]
    unsafe extern "C" {
        pub fn snd_pcm_open(
            pcm: *mut *mut c_void,
            name: *const c_char,
            stream: c_int,
            mode: c_int,
        ) -> c_int;
        pub fn snd_pcm_close(pcm: *mut c_void) -> c_int;
        pub fn snd_pcm_prepare(pcm: *mut c_void) -> c_int;
        pub fn snd_pcm_nonblock(pcm: *mut c_void, nonblock: c_int) -> c_int;
        pub fn snd_pcm_recover(pcm: *mut c_void, err: c_int, silent: c_int) -> c_int;
        pub fn snd_pcm_readi(pcm: *mut c_void, buffer: *mut c_void, size: c_ulong) -> c_long;
        pub fn snd_pcm_writei(pcm: *mut c_void, buffer: *const c_void, size: c_ulong) -> c_long;
        fn snd_pcm_delay(pcm: *mut c_void, frames: *mut c_long) -> c_int;
        pub fn snd_pcm_wait(pcm: *mut c_void, timeout: c_int) -> c_int;
        fn snd_pcm_hw_params_malloc(ptr: *mut *mut c_void) -> c_int;
        fn snd_pcm_hw_params_free(ptr: *mut c_void);
        fn snd_pcm_hw_params_any(pcm: *mut c_void, params: *mut c_void) -> c_int;
        fn snd_pcm_hw_params_set_access(
            pcm: *mut c_void,
            params: *mut c_void,
            access: c_int,
        ) -> c_int;
        fn snd_pcm_hw_params_set_format(
            pcm: *mut c_void,
            params: *mut c_void,
            format: c_int,
        ) -> c_int;
        fn snd_pcm_hw_params_set_channels(
            pcm: *mut c_void,
            params: *mut c_void,
            channels: u32,
        ) -> c_int;
        fn snd_pcm_hw_params_set_rate_near(
            pcm: *mut c_void,
            params: *mut c_void,
            rate: *mut u32,
            dir: *mut c_int,
        ) -> c_int;
        fn snd_pcm_hw_params_set_period_size_near(
            pcm: *mut c_void,
            params: *mut c_void,
            val: *mut c_ulong,
            dir: *mut c_int,
        ) -> c_int;
        fn snd_pcm_hw_params_set_buffer_size_near(
            pcm: *mut c_void,
            params: *mut c_void,
            val: *mut c_ulong,
        ) -> c_int;
        fn snd_pcm_hw_params(pcm: *mut c_void, params: *mut c_void) -> c_int;
        fn snd_pcm_hw_params_get_rate(
            params: *const c_void,
            rate: *mut u32,
            dir: *mut c_int,
        ) -> c_int;
        fn snd_pcm_hw_params_get_period_size(
            params: *const c_void,
            val: *mut c_ulong,
            dir: *mut c_int,
        ) -> c_int;
    }

    pub struct Pcm {
        pub pcm: *mut c_void,
        pub rate: u32,
        pub channels: u32,
        pub period: u32,
    }

    pub fn open(capture: bool, device: &str) -> Option<Pcm> {
        let label = if device.is_empty() { "default" } else { device };
        let name = CString::new(label).ok()?;
        let mut pcm = std::ptr::null_mut();
        let stream = if capture { 1 } else { 0 };
        if unsafe { snd_pcm_open(&mut pcm, name.as_ptr(), stream, 0) } < 0 || pcm.is_null() {
            return None;
        }
        let mut params = std::ptr::null_mut();
        if unsafe { snd_pcm_hw_params_malloc(&mut params) } < 0 {
            unsafe { snd_pcm_close(pcm) };
            return None;
        }
        let mut rate = 48_000u32;
        let mut dir = 0;
        let mut period = super::FRAME as c_ulong;
        let mut buffer = period * 4;
        let mut channels = 1u32;
        let ok = unsafe {
            snd_pcm_hw_params_any(pcm, params) >= 0
                && snd_pcm_hw_params_set_access(pcm, params, 3) >= 0
                && snd_pcm_hw_params_set_format(pcm, params, 2) >= 0
                && snd_pcm_hw_params_set_rate_near(pcm, params, &mut rate, &mut dir) >= 0
                && {
                    if snd_pcm_hw_params_set_channels(pcm, params, 1) >= 0 {
                        channels = 1;
                        true
                    } else {
                        channels = 2;
                        snd_pcm_hw_params_set_channels(pcm, params, 2) >= 0
                    }
                }
                && {
                    let _ =
                        snd_pcm_hw_params_set_period_size_near(pcm, params, &mut period, &mut dir);
                    let _ = snd_pcm_hw_params_set_buffer_size_near(pcm, params, &mut buffer);
                    true
                }
                && snd_pcm_hw_params(pcm, params) >= 0
                && snd_pcm_prepare(pcm) >= 0
                && snd_pcm_nonblock(pcm, 1) >= 0
        };
        let _ = unsafe { snd_pcm_hw_params_get_rate(params, &mut rate, &mut dir) };
        let mut period_got = period;
        let _ = unsafe { snd_pcm_hw_params_get_period_size(params, &mut period_got, &mut dir) };
        unsafe { snd_pcm_hw_params_free(params) };
        if !ok {
            unsafe { snd_pcm_close(pcm) };
            return None;
        }
        Some(Pcm {
            pcm,
            rate,
            channels,
            period: period_got.max(1) as u32,
        })
    }

    /// Samples the device has not played yet.
    pub fn queued(pcm: *mut c_void) -> i64 {
        let mut frames: c_long = 0;
        if unsafe { snd_pcm_delay(pcm, &mut frames) } < 0 {
            return 0;
        }
        frames as i64
    }

    /// EAGAIN and EINTR mean the device has nothing ready. Closing the call
    /// checks the stop flag on that pause instead of waiting out a blocking read.
    pub fn again(result: c_long) -> bool {
        matches!(result as i32, 0 | -4 | -11)
    }
}

#[cfg(not(target_os = "linux"))]
struct HeldInput {
    _stream: cpal::Stream,
    incoming: Consumer<f32>,
    broken: Arc<AtomicBool>,
    name: String,
}

#[cfg(not(target_os = "linux"))]
static CAPTURE_OVERRUNS: AtomicU32 = AtomicU32::new(0);
#[cfg(not(target_os = "linux"))]
static CAPTURE_OVERRUN_TOTAL: AtomicU32 = AtomicU32::new(0);
#[cfg(not(target_os = "linux"))]
static CAPTURE_DROPPED: AtomicU32 = AtomicU32::new(0);

#[cfg(not(target_os = "linux"))]
fn note_capture_drop(frames: usize) {
    CAPTURE_DROPPED.fetch_add(frames as u32, Ordering::Relaxed);
}

#[cfg(not(target_os = "linux"))]
fn take_capture_dropped() -> u32 {
    CAPTURE_DROPPED.swap(0, Ordering::Relaxed)
}

#[cfg(target_os = "linux")]
fn take_capture_dropped() -> u32 {
    0
}

/// Microphone blocks the capture ring could not take. The counter is cleared.
#[cfg(not(target_os = "linux"))]
pub fn take_capture_overruns() -> u32 {
    CAPTURE_OVERRUNS.swap(0, Ordering::Relaxed)
}

#[cfg(not(target_os = "linux"))]
fn capture_overrun_total() -> u32 {
    CAPTURE_OVERRUN_TOTAL.load(Ordering::Relaxed)
}

#[cfg(target_os = "linux")]
pub fn take_capture_overruns() -> u32 {
    0
}

#[cfg(target_os = "linux")]
fn capture_overrun_total() -> u32 {
    0
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn capture_thread(
    stop: Arc<AtomicBool>,
    wake: Wake,
    mut producer: Producer<f32>,
    ready: std::sync::mpsc::SyncSender<(bool, u32)>,
    name: Arc<Mutex<String>>,
    reset: Arc<AtomicBool>,
    applied: Arc<Mutex<String>>,
    failed: Arc<AtomicBool>,
    rate_out: Arc<AtomicU32>,
    opens: Arc<AtomicU32>,
) {
    let mut announced = false;
    let mut current: Option<HeldInput> = None;
    while !stop.load(Ordering::Relaxed) {
        let switching = reset.swap(false, Ordering::Relaxed);
        let chosen = name.lock().unwrap().clone();
        let rebuild = current.is_none()
            || (switching && current.as_ref().is_some_and(|held| held.name != chosen));
        if rebuild {
            let broken = Arc::new(AtomicBool::new(false));
            // A microphone that was unplugged is not there to open. The default
            // one is used until it comes back.
            let opened = build_input(&chosen, broken.clone())
                .map(|built| (built, chosen.clone()))
                .or_else(|| {
                    (chosen != "default")
                        .then(|| build_input("default", broken.clone()))
                        .flatten()
                        .map(|built| (built, "default".to_string()))
                });
            match opened {
                Some(((stream, rate, incoming), used)) => {
                    current = Some(HeldInput {
                        _stream: stream,
                        incoming,
                        broken,
                        name: used.clone(),
                    });
                    *applied.lock().unwrap() = used;
                    rate_out.store(rate, Ordering::Relaxed);
                    note_open(&opens);
                    if !announced {
                        let _ = ready.send((true, rate));
                        announced = true;
                    }
                }
                None => {
                    if current.is_none() {
                        if !announced {
                            let _ = ready.send((false, RATE));
                            announced = true;
                        }
                        wait_wake(&wake, Duration::from_millis(400));
                        continue;
                    }
                    let opened = current
                        .as_ref()
                        .map(|held| held.name.clone())
                        .unwrap_or_default();
                    keep_opened(&name, &chosen, &opened);
                    failed.store(true, Ordering::Relaxed);
                }
            }
        }
        let Some(held) = current.as_mut() else {
            continue;
        };
        if held.broken.load(Ordering::Relaxed) {
            current = None;
            wait_wake(&wake, Duration::from_millis(200));
            continue;
        }
        while let Ok(sample) = held.incoming.pop() {
            if producer.push(sample).is_err() {
                break;
            }
        }
        wait_wake(&wake, Duration::from_millis(2));
    }
}

#[cfg(not(target_os = "linux"))]
struct HeldOutput {
    _stream: cpal::Stream,
    broken: Arc<AtomicBool>,
    name: String,
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn playback_thread(
    stop: Arc<AtomicBool>,
    wake: Wake,
    consumer: Consumer<f32>,
    ready: std::sync::mpsc::SyncSender<(bool, u32)>,
    name: Arc<Mutex<String>>,
    reset: Arc<AtomicBool>,
    applied: Arc<Mutex<String>>,
    failed: Arc<AtomicBool>,
    rate_out: Arc<AtomicU32>,
    opens: Arc<AtomicU32>,
    play_need: Arc<AtomicU32>,
) {
    let shared = Arc::new(Mutex::new(Some(consumer)));
    let mut announced = false;
    let mut current: Option<HeldOutput> = None;
    while !stop.load(Ordering::Relaxed) {
        let switching = reset.swap(false, Ordering::Relaxed);
        let chosen = name.lock().unwrap().clone();
        let rebuild = current.is_none()
            || (switching && current.as_ref().is_some_and(|held| held.name != chosen));
        if rebuild {
            let previous = current.as_ref().map(|held| held.name.clone());
            current = None;
            if let Some(rx) = shared.lock().unwrap().as_mut() {
                discard_consumer(rx);
            }
            let broken = Arc::new(AtomicBool::new(false));
            // Speakers that were unplugged are not there to open. The default
            // ones are used until they come back.
            let opened = build_output(&chosen, shared.clone(), broken.clone(), play_need.clone())
                .map(|built| (built, chosen.clone()))
                .or_else(|| {
                    (chosen != "default")
                        .then(|| {
                            build_output(
                                "default",
                                shared.clone(),
                                broken.clone(),
                                play_need.clone(),
                            )
                        })
                        .flatten()
                        .map(|built| (built, "default".to_string()))
                });
            match opened {
                Some(((stream, rate), used)) => {
                    current = Some(HeldOutput {
                        _stream: stream,
                        broken,
                        name: used.clone(),
                    });
                    *applied.lock().unwrap() = used;
                    rate_out.store(rate, Ordering::Relaxed);
                    note_open(&opens);
                    if !announced {
                        let _ = ready.send((true, rate));
                        announced = true;
                    }
                }
                None => {
                    failed.store(true, Ordering::Relaxed);
                    let fallback = previous.filter(|opened| opened != &chosen);
                    if let Some(opened) = fallback {
                        let broken = Arc::new(AtomicBool::new(false));
                        if let Some((stream, rate)) =
                            build_output(&opened, shared.clone(), broken.clone(), play_need.clone())
                        {
                            current = Some(HeldOutput {
                                _stream: stream,
                                broken,
                                name: opened.clone(),
                            });
                            *applied.lock().unwrap() = opened.clone();
                            *name.lock().unwrap() = opened;
                            rate_out.store(rate, Ordering::Relaxed);
                            note_open(&opens);
                            continue;
                        }
                    }
                    if !announced {
                        let _ = ready.send((false, RATE));
                        announced = true;
                    }
                    wait_wake(&wake, Duration::from_millis(400));
                    continue;
                }
            }
        }
        let Some(held) = current.as_ref() else {
            continue;
        };
        if held.broken.load(Ordering::Relaxed) {
            current = None;
            wait_wake(&wake, Duration::from_millis(200));
            continue;
        }
        wait_wake(&wake, Duration::from_millis(20));
    }
}

#[cfg(not(target_os = "linux"))]
fn build_input(name: &str, broken: Arc<AtomicBool>) -> Option<(cpal::Stream, u32, Consumer<f32>)> {
    use cpal::traits::{DeviceTrait, StreamTrait};
    let device = pick_device(name, true)?;
    let supported = device.default_input_config().ok()?;
    let chosen = prefer_f32(&device, supported, true);
    let channels = chosen.channels() as usize;
    let rate = chosen.sample_rate();
    let (mut producer, consumer) = RingBuffer::<f32>::new(RING);
    let stream = device
        .build_input_stream_raw(
            stream_config(&chosen),
            chosen.sample_format(),
            move |data, _| {
                if producer.slots() == 0 {
                    CAPTURE_OVERRUNS.fetch_add(1, Ordering::Relaxed);
                    CAPTURE_OVERRUN_TOTAL.fetch_add(1, Ordering::Relaxed);
                    note_capture_drop(data.len() / channels.max(1));
                    return;
                }
                push_captured(&mut producer, data, channels);
            },
            move |err| {
                // A glitch is reported while the stream keeps running.
                if !matches!(
                    err.kind(),
                    cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied
                ) {
                    broken.store(true, Ordering::Relaxed);
                }
            },
            None,
        )
        .ok()?;
    stream.play().ok()?;
    Some((stream, rate, consumer))
}

#[cfg(not(target_os = "linux"))]
struct GiveBack {
    consumer: Option<Consumer<f32>>,
    slot: Arc<Mutex<Option<Consumer<f32>>>>,
}

#[cfg(not(target_os = "linux"))]
impl Drop for GiveBack {
    fn drop(&mut self) {
        if let Some(consumer) = self.consumer.take() {
            *self.slot.lock().unwrap() = Some(consumer);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn build_output(
    name: &str,
    shared: Arc<Mutex<Option<Consumer<f32>>>>,
    broken: Arc<AtomicBool>,
    play_need: Arc<AtomicU32>,
) -> Option<(cpal::Stream, u32)> {
    use cpal::traits::{DeviceTrait, StreamTrait};
    let device = pick_device(name, false)?;
    let supported = device.default_output_config().ok()?;
    let chosen = prefer_output(&device, supported)?;
    let channels = chosen.channels() as usize;
    let rate = chosen.sample_rate();
    let format = chosen.sample_format();
    let short = stream_config(&chosen);
    let stream = open_output(
        &device,
        short,
        format,
        channels,
        shared.clone(),
        broken.clone(),
        play_need.clone(),
    )
    .or_else(|| {
        open_output(
            &device,
            cpal::StreamConfig {
                channels: chosen.channels(),
                sample_rate: chosen.sample_rate(),
                buffer_size: cpal::BufferSize::Default,
            },
            format,
            channels,
            shared,
            broken,
            play_need,
        )
    })?;
    stream.play().ok()?;
    Some((stream, rate))
}

#[cfg(not(target_os = "linux"))]
fn open_output(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: cpal::SampleFormat,
    channels: usize,
    shared: Arc<Mutex<Option<Consumer<f32>>>>,
    broken: Arc<AtomicBool>,
    play_need: Arc<AtomicU32>,
) -> Option<cpal::Stream> {
    use cpal::traits::DeviceTrait;
    let consumer = shared.lock().unwrap().take()?;
    let mut held = GiveBack {
        consumer: Some(consumer),
        slot: shared,
    };
    let mut fed = false;
    let mut edge = Edge::default();
    device
        .build_output_stream_raw(
            config,
            format,
            move |data, _| {
                let frames = data.len() / channels.max(1);
                if frames > 0 {
                    play_need.store(frames as u32, Ordering::Relaxed);
                }
                if let Some(consumer) = held.consumer.as_mut() {
                    let enough = consumer.slots() >= frames;
                    if fed && !enough {
                        SHORT.fetch_add(1, Ordering::Relaxed);
                    }
                    fed = enough;
                    fill_captured(data, channels, consumer, &mut edge);
                }
            },
            move |err| {
                if !matches!(
                    err.kind(),
                    cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied
                ) {
                    broken.store(true, Ordering::Relaxed);
                }
            },
            None,
        )
        .ok()
}

#[cfg(not(target_os = "linux"))]
fn cpal_name(device: &cpal::Device) -> Option<String> {
    use cpal::traits::DeviceTrait;
    let name = device.description().ok()?.name().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

#[cfg(not(target_os = "linux"))]
fn pick_device(name: &str, input: bool) -> Option<cpal::Device> {
    use cpal::traits::HostTrait;
    let host = cpal::default_host();
    if name.is_empty() || name == "default" {
        return if input {
            host.default_input_device()
        } else {
            host.default_output_device()
        };
    }
    let mut devices = if input {
        host.input_devices().ok()?
    } else {
        host.output_devices().ok()?
    };
    if let Ok(id) = name.parse::<cpal::DeviceId>() {
        if let Some(device) = host.device_by_id(&id) {
            return Some(device);
        }
    }
    // An older build stored the friendly name.
    devices.find(|device| cpal_name(device).as_deref() == Some(name))
}

#[cfg(not(target_os = "linux"))]
fn stream_config(supported: &cpal::SupportedStreamConfig) -> cpal::StreamConfig {
    let buffer_size = match supported.buffer_size() {
        cpal::SupportedBufferSize::Range { min, max } => {
            let want = (supported.sample_rate() / 100).clamp(*min, *max);
            cpal::BufferSize::Fixed(want)
        }
        cpal::SupportedBufferSize::Unknown => cpal::BufferSize::Default,
    };
    cpal::StreamConfig {
        channels: supported.channels(),
        sample_rate: supported.sample_rate(),
        buffer_size,
    }
}

/// Shared-mode Windows and macOS devices are often 24-bit. Asking for float
/// lets the host convert; the callback still accepts the formats it might get.
#[cfg(not(target_os = "linux"))]
fn prefer_f32(
    device: &cpal::Device,
    fallback: cpal::SupportedStreamConfig,
    input: bool,
) -> cpal::SupportedStreamConfig {
    use cpal::traits::DeviceTrait;
    if input {
        device
            .supported_input_configs()
            .ok()
            .map(|ranges| choose_f32(ranges, fallback.clone()))
            .unwrap_or(fallback)
    } else {
        device
            .supported_output_configs()
            .ok()
            .map(|ranges| choose_f32(ranges, fallback.clone()))
            .unwrap_or(fallback)
    }
}

#[cfg(not(target_os = "linux"))]
fn choose_f32(
    mut ranges: impl Iterator<Item = cpal::SupportedStreamConfigRange>,
    fallback: cpal::SupportedStreamConfig,
) -> cpal::SupportedStreamConfig {
    let rate = fallback.sample_rate();
    let channels = fallback.channels();
    ranges
        .find(|range| {
            range.channels() == channels
                && range.sample_format() == cpal::SampleFormat::F32
                && range.min_sample_rate() <= rate
                && range.max_sample_rate() >= rate
        })
        .map(|range| range.with_sample_rate(rate))
        .unwrap_or(fallback)
}

#[cfg(not(target_os = "linux"))]
fn host_format(format: cpal::SampleFormat) -> PcmFormat {
    use cpal::SampleFormat::*;
    match format {
        F32 => PcmFormat::F32,
        F64 => PcmFormat::F64,
        I16 => PcmFormat::I16,
        I24 => PcmFormat::I24,
        I32 => PcmFormat::I32,
        U8 => PcmFormat::U8,
        U16 => PcmFormat::U16,
        _ => PcmFormat::Other,
    }
}

#[cfg(not(target_os = "linux"))]
fn prefer_output(
    device: &cpal::Device,
    fallback: cpal::SupportedStreamConfig,
) -> Option<cpal::SupportedStreamConfig> {
    use cpal::traits::DeviceTrait;
    if let Ok(mut ranges) = device.supported_output_configs() {
        let rate = fallback.sample_rate();
        let channels = fallback.channels();
        if playback_converts(host_format(fallback.sample_format())) {
            return Some(fallback);
        }
        return ranges
            .find(|range| {
                playback_converts(host_format(range.sample_format()))
                    && range.channels() == channels
                    && range.min_sample_rate() <= rate
                    && range.max_sample_rate() >= rate
            })
            .map(|range| range.with_sample_rate(rate));
    }
    playback_converts(host_format(fallback.sample_format())).then_some(fallback)
}

#[cfg(not(target_os = "linux"))]
fn push_captured(producer: &mut Producer<f32>, data: &cpal::Data, channels: usize) {
    use cpal::SampleFormat::*;
    match data.sample_format() {
        F32 => {
            if let Some(samples) = data.as_slice::<f32>() {
                push_f32(producer, samples, channels);
            }
        }
        F64 => {
            if let Some(samples) = data.as_slice::<f64>() {
                push_mapped(producer, samples, channels, |sample| sample as f32);
            }
        }
        I8 => {
            if let Some(samples) = data.as_slice::<i8>() {
                push_mapped(producer, samples, channels, |sample| {
                    sample as f32 / i8::MAX as f32
                });
            }
        }
        I16 => {
            if let Some(samples) = data.as_slice::<i16>() {
                push_i16(producer, samples, channels);
            }
        }
        I24 => {
            if let Some(samples) = data.as_slice::<cpal::I24>() {
                push_mapped(producer, samples, channels, |sample| {
                    sample.inner() as f32 / 8_388_608.0
                });
            }
        }
        I32 => {
            if let Some(samples) = data.as_slice::<i32>() {
                push_mapped(producer, samples, channels, |sample| {
                    sample as f32 / i32::MAX as f32
                });
            }
        }
        U8 => {
            if let Some(samples) = data.as_slice::<u8>() {
                push_mapped(producer, samples, channels, |sample| {
                    (sample as f32 - 128.0) / 128.0
                });
            }
        }
        U16 => {
            if let Some(samples) = data.as_slice::<u16>() {
                push_mapped(producer, samples, channels, |sample| {
                    (sample as f32 - 32_768.0) / 32_768.0
                });
            }
        }
        _ => {}
    }
}

#[cfg(not(target_os = "linux"))]
fn fill_captured(
    data: &mut cpal::Data,
    channels: usize,
    consumer: &mut Consumer<f32>,
    edge: &mut Edge,
) {
    use cpal::SampleFormat::*;
    match data.sample_format() {
        F32 => {
            if let Some(samples) = data.as_slice_mut::<f32>() {
                fill_f32(samples, channels, consumer, edge);
            }
        }
        F64 => {
            if let Some(samples) = data.as_slice_mut::<f64>() {
                fill_mapped(samples, channels, consumer, edge, |sample| sample as f64);
            }
        }
        I16 => {
            if let Some(samples) = data.as_slice_mut::<i16>() {
                fill_i16(samples, channels, consumer, edge);
            }
        }
        I24 => {
            if let Some(samples) = data.as_slice_mut::<cpal::I24>() {
                fill_mapped(samples, channels, consumer, edge, |sample| {
                    cpal::I24::new_unchecked((sample.clamp(-1.0, 1.0) * 8_388_607.0) as i32)
                });
            }
        }
        I32 => {
            if let Some(samples) = data.as_slice_mut::<i32>() {
                fill_mapped(samples, channels, consumer, edge, |sample| {
                    (sample.clamp(-1.0, 1.0) * i32::MAX as f32) as i32
                });
            }
        }
        U8 => {
            if let Some(samples) = data.as_slice_mut::<u8>() {
                fill_mapped(samples, channels, consumer, edge, |sample| {
                    (sample.clamp(-1.0, 1.0) * 127.0 + 128.0) as u8
                });
            }
        }
        U16 => {
            if let Some(samples) = data.as_slice_mut::<u16>() {
                fill_mapped(samples, channels, consumer, edge, |sample| {
                    (sample.clamp(-1.0, 1.0) * 32767.0 + 32768.0) as u16
                });
            }
        }
        _ => {}
    }
}

#[cfg(not(target_os = "linux"))]
fn push_mapped<T: Copy>(
    producer: &mut Producer<f32>,
    samples: &[T],
    channels: usize,
    map: impl Fn(T) -> f32,
) {
    if channels <= 1 {
        for sample in samples {
            if producer.push(map(*sample)).is_err() {
                break;
            }
        }
        return;
    }
    for frame in samples.chunks(channels) {
        let sample = frame.iter().map(|sample| map(*sample)).sum::<f32>() / channels as f32;
        if producer.push(sample).is_err() {
            break;
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn fill_mapped<T: Copy>(
    samples: &mut [T],
    channels: usize,
    consumer: &mut Consumer<f32>,
    edge: &mut Edge,
    map: impl Fn(f32) -> T,
) {
    for frame in samples.chunks_mut(channels.max(1)) {
        let mapped = map(edge.next(consumer.pop().ok()));
        for channel in frame {
            *channel = mapped;
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn push_f32(producer: &mut Producer<f32>, samples: &[f32], channels: usize) {
    if channels <= 1 {
        let _ = producer.push_partial_slice(samples);
        return;
    }
    for frame in samples.chunks(channels) {
        let sample = frame.iter().copied().sum::<f32>() / channels as f32;
        if producer.push(sample).is_err() {
            break;
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn fill_f32(samples: &mut [f32], channels: usize, consumer: &mut Consumer<f32>, edge: &mut Edge) {
    for frame in samples.chunks_mut(channels.max(1)) {
        let sample = edge.next(consumer.pop().ok());
        for channel in frame {
            *channel = sample;
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn fill_i16(samples: &mut [i16], channels: usize, consumer: &mut Consumer<f32>, edge: &mut Edge) {
    for frame in samples.chunks_mut(channels.max(1)) {
        let sample = edge.next(consumer.pop().ok());
        let sample = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
        for channel in frame {
            *channel = sample;
        }
    }
}

/// Running out of sound in the middle of a wave is a click, and so is starting
/// again there. Two milliseconds of fading is neither.
#[derive(Default)]
struct Edge {
    last: f32,
    gain: f32,
}

impl Edge {
    fn next(&mut self, sample: Option<f32>) -> f32 {
        const STEP: f32 = 1.0 / 96.0;
        match sample {
            Some(sample) => {
                self.gain = (self.gain + STEP).min(1.0);
                self.last = sample;
            }
            None => self.gain = (self.gain - STEP).max(0.0),
        }
        self.last * self.gain
    }
}

struct PcmBlock {
    samples: Vec<i16>,
    channels: usize,
    frames: usize,
    sent: usize,
}

impl PcmBlock {
    fn new(samples: Vec<i16>, channels: usize, frames: usize) -> Self {
        Self {
            samples,
            channels: channels.max(1),
            frames,
            sent: 0,
        }
    }

    fn done(&self) -> bool {
        self.sent >= self.frames
    }

    fn rest(&self) -> &[i16] {
        let start = self.sent.saturating_mul(self.channels);
        &self.samples[start.min(self.samples.len())..]
    }
}

#[derive(Clone, Copy)]
enum PcmWrite {
    Wrote(usize),
    Again,
    Underrun,
    Removed,
}

enum PcmStep {
    Pending,
    Done,
    Recover,
    Close,
}

/// Advance the unsent offset. A short write or EAGAIN keeps the rest of the block.
fn note_write(block: &mut PcmBlock, result: PcmWrite) -> PcmStep {
    match result {
        PcmWrite::Wrote(0) | PcmWrite::Again => PcmStep::Pending,
        PcmWrite::Wrote(n) => {
            block.sent = (block.sent + n).min(block.frames);
            if block.done() {
                PcmStep::Done
            } else {
                PcmStep::Pending
            }
        }
        PcmWrite::Underrun => PcmStep::Recover,
        PcmWrite::Removed => PcmStep::Close,
    }
}

fn classify_pcm(wrote: i64) -> PcmWrite {
    if wrote > 0 {
        PcmWrite::Wrote(wrote as usize)
    } else if matches!(wrote, 0 | -4 | -11) {
        PcmWrite::Again
    } else if wrote == -32 {
        PcmWrite::Underrun
    } else {
        PcmWrite::Removed
    }
}

/// Device samples to discard so capture keeps the newest 200 ms. After a shorter
/// hiccup everything is sent, and listeners catch up without losing a word.
fn capture_skip(available: usize, rate: u32) -> usize {
    let keep = (rate as usize / 5).max(FRAME);
    available.saturating_sub(keep)
}

fn at_48k(samples: usize, rate: u32) -> u32 {
    (samples as u64 * u64::from(RATE) / u64::from(rate.max(1))) as u32
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum PcmFormat {
    F32,
    F64,
    I16,
    I24,
    I32,
    U8,
    U16,
    Other,
}

#[cfg(any(test, not(target_os = "linux")))]
fn playback_converts(format: PcmFormat) -> bool {
    !matches!(format, PcmFormat::Other)
}

fn follow_rate(slot: &AtomicU32, seen: &mut u32) -> bool {
    let rate = slot.load(Ordering::Relaxed);
    if rate == 0 || rate == *seen {
        return false;
    }
    *seen = rate;
    true
}

/// A device opened again, including one that kept the same sample rate.
/// Leftover samples from the previous device are then dropped.
fn follow_open(
    opens: &AtomicU32,
    seen_open: &mut u32,
    rates: &AtomicU32,
    seen_rate: &mut u32,
) -> bool {
    let open = opens.load(Ordering::Relaxed);
    if open == *seen_open {
        return false;
    }
    *seen_open = open;
    let rate = rates.load(Ordering::Relaxed);
    if rate != 0 {
        *seen_rate = rate;
    }
    true
}

fn note_open(opens: &AtomicU32) {
    opens.fetch_add(1, Ordering::Relaxed);
}

fn discard_consumer(rx: &mut Consumer<f32>) {
    let mut scratch = [0f32; 1024];
    loop {
        let n = rx.pop_partial_slice(&mut scratch).0.len();
        if n == 0 {
            break;
        }
    }
}

fn take_playback(consumer: &mut Consumer<f32>, edge: &mut Edge, channels: usize) -> PcmBlock {
    let channels = channels.max(1);
    let mut samples = Vec::with_capacity(FRAME * channels);
    for _ in 0..FRAME {
        let sample = edge.next(consumer.pop().ok());
        let sample = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
        for _ in 0..channels {
            samples.push(sample);
        }
    }
    PcmBlock::new(samples, channels, FRAME)
}

/// A failed switch puts the requested name back, so the open device and the
/// name the thread will use next stay the same.
fn keep_opened(name: &Mutex<String>, failed: &str, opened: &str) {
    let mut slot = name.lock().unwrap();
    if *slot == failed {
        *slot = opened.to_string();
    }
}

fn pull_capture(
    rx: &mut Option<Consumer<f32>>,
    pace: &mut Rate,
    into: &mut Vec<f32>,
    rate: u32,
) -> usize {
    let Some(rx) = rx else {
        return 0;
    };
    let skip = capture_skip(rx.slots(), rate);
    let mut skipped = 0usize;
    let mut scratch = [0f32; 1024];
    while skipped < skip {
        let n = {
            let (got, _) = rx.pop_partial_slice(&mut scratch);
            got.len()
        };
        if n == 0 {
            break;
        }
        let take = n.min(skip - skipped);
        skipped += take;
        if take < n {
            pace.convert(&scratch[take..n], into);
        }
    }
    loop {
        let n = {
            let (got, _) = rx.pop_partial_slice(&mut scratch);
            got.len()
        };
        if n == 0 {
            break;
        }
        pace.convert(&scratch[..n], into);
    }
    skipped
}

fn push_i16(producer: &mut Producer<f32>, samples: &[i16], channels: usize) {
    if channels <= 1 {
        for sample in samples {
            let sample = *sample as f32 / 32768.0;
            if producer.push(sample).is_err() {
                break;
            }
        }
        return;
    }
    for frame in samples.chunks(channels) {
        let sample =
            frame.iter().map(|sample| *sample as f32).sum::<f32>() / (channels as f32 * 32768.0);
        if producer.push(sample).is_err() {
            break;
        }
    }
}

static TALK: AtomicU8 = AtomicU8::new(b'V');
static WINDOW_KEY: AtomicBool = AtomicBool::new(false);
static TALK_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Drop every latched talk key. Hide, blur, and a lost keyboard call this so
/// push-to-talk cannot stay down without a fresh press.
pub fn release_talk() {
    WINDOW_KEY.store(false, Ordering::Relaxed);
    TALK_EPOCH.fetch_add(1, Ordering::Relaxed);
}

/// The talk key is one letter. Windows can see it in other applications.
/// macOS and a focused Linux window see it while Ryme is the focused app.
/// Linux also reads the keyboard device when the session allows it. A desktop
/// that reports nothing stays closed, so push-to-talk does not become open mic.
pub fn set_talk_key(letter: char) {
    let letter = letter.to_ascii_uppercase();
    if letter.is_ascii_uppercase() {
        TALK.store(letter as u8, Ordering::Relaxed);
    }
}

pub fn talk_key() -> char {
    TALK.load(Ordering::Relaxed) as char
}

pub fn key_is_down() -> bool {
    WINDOW_KEY.load(Ordering::Relaxed) || key_held()
}

/// Names the settings card can offer. `default` is always first. On Linux the
/// rest are capture or playback PCMs. Elsewhere they are stable host ids.
pub fn input_names() -> Vec<String> {
    device_ids(true)
}

pub fn output_names() -> Vec<String> {
    device_ids(false)
}

/// The label settings shows for a stored device id.
pub fn device_caption(id: &str, input: bool) -> String {
    if id.is_empty() || id == "default" {
        return "Default".to_string();
    }
    device_pairs(input)
        .into_iter()
        .find(|(stored, _)| stored == id)
        .map(|(_, label)| label)
        .unwrap_or_else(|| id.to_string())
}

fn device_ids(input: bool) -> Vec<String> {
    device_pairs(input).into_iter().map(|(id, _)| id).collect()
}

fn device_pairs(input: bool) -> Vec<(String, String)> {
    #[cfg(target_os = "linux")]
    {
        let mut pairs = vec![("default".to_string(), "Default".to_string())];
        for pcm in linux_pcms() {
            let usable = if input { pcm.capture } else { pcm.playback };
            if usable && pairs.iter().all(|(id, _)| id != &pcm.id) {
                pairs.push((pcm.id, pcm.label));
            }
        }
        pairs
    }
    #[cfg(not(target_os = "linux"))]
    {
        cpal_pairs(input)
    }
}

struct PcmLine {
    id: String,
    label: String,
    capture: bool,
    playback: bool,
}

fn parse_pcm_list(text: &str) -> Vec<PcmLine> {
    let mut found = Vec::new();
    let mut labels = Vec::new();
    for line in text.lines() {
        let Some(mut pcm) = parse_pcm_line(line) else {
            continue;
        };
        pcm.label = unique_label(std::mem::take(&mut pcm.label), &mut labels);
        found.push(pcm);
    }
    found
}

fn parse_pcm_line(line: &str) -> Option<PcmLine> {
    let (addr, rest) = line.split_once(':')?;
    let mut parts = addr.trim().split('-');
    let card: u32 = parts.next()?.parse().ok()?;
    let device: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let fields: Vec<&str> = rest
        .split(':')
        .map(str::trim)
        .filter(|field| !field.is_empty())
        .collect();
    let label = (*fields.get(1).or(fields.first())?).to_string();
    if label.is_empty() {
        return None;
    }
    let mut playback = false;
    let mut capture = false;
    for field in fields.iter().skip(2) {
        let mut words = field.split_whitespace();
        let Some(kind) = words.next() else {
            continue;
        };
        let count: u32 = words.next().unwrap_or("0").parse().unwrap_or(0);
        if kind == "playback" && count > 0 {
            playback = true;
        }
        if kind == "capture" && count > 0 {
            capture = true;
        }
    }
    if !playback && !capture {
        return None;
    }
    Some(PcmLine {
        id: format!("plughw:{card},{device}"),
        label,
        capture,
        playback,
    })
}

fn unique_label(label: String, used: &mut Vec<String>) -> String {
    if !used.iter().any(|existing| existing == &label) {
        used.push(label.clone());
        return label;
    }
    let mut n = 2u32;
    loop {
        let next = format!("{label} {n}");
        if !used.iter().any(|existing| existing == &next) {
            used.push(next.clone());
            return next;
        }
        n += 1;
    }
}

#[cfg(target_os = "linux")]
fn linux_pcms() -> Vec<PcmLine> {
    let Ok(text) = std::fs::read_to_string("/proc/asound/pcm") else {
        return Vec::new();
    };
    parse_pcm_list(&text)
}

#[cfg(not(target_os = "linux"))]
fn cpal_pairs(input: bool) -> Vec<(String, String)> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let mut pairs = vec![("default".to_string(), "Default".to_string())];
    let mut labels = vec!["Default".to_string()];
    let host = cpal::default_host();
    let devices = if input {
        host.input_devices()
    } else {
        host.output_devices()
    };
    let Ok(devices) = devices else {
        return pairs;
    };
    for device in devices {
        let Ok(id) = device.id() else {
            continue;
        };
        let Some(name) = cpal_name(&device) else {
            continue;
        };
        let id = id.to_string();
        if pairs.iter().any(|(existing, _)| existing == &id) {
            continue;
        }
        pairs.push((id, unique_label(name, &mut labels)));
    }
    pairs
}

fn key_held() -> bool {
    #[cfg(windows)]
    {
        return win_key_held();
    }
    #[cfg(target_os = "linux")]
    {
        linux_key_held().unwrap_or(false) || evdev_key_held()
    }
    #[cfg(target_os = "macos")]
    {
        return mac_key_held();
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        true
    }
}

#[cfg(windows)]
fn win_key_held() -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn GetAsyncKeyState(key: i32) -> i16;
    }
    // The high bit is set while the letter is down. VK_A is 0x41.
    unsafe { GetAsyncKeyState(talk_key() as i32) < 0 }
}

#[cfg(target_os = "macos")]
fn mac_key_held() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    }
    unsafe { CGEventSourceKeyState(1, mac_hid(talk_key())) }
}

#[cfg(target_os = "linux")]
fn evdev_key_held() -> bool {
    use std::cell::RefCell;
    thread_local! {
        static BOARD: RefCell<Option<Evdev>> = const { RefCell::new(None) };
    }
    BOARD.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(Evdev::open());
        }
        slot.as_mut().map(|board| board.down()).unwrap_or(false)
    })
}

#[cfg(target_os = "linux")]
struct Evdev {
    files: Vec<std::fs::File>,
    holds: Vec<i32>,
    code: u16,
    epoch: u64,
}

#[cfg(target_os = "linux")]
impl Evdev {
    fn open() -> Self {
        use std::fs::OpenOptions;
        use std::os::unix::fs::OpenOptionsExt;
        let mut files = Vec::new();
        for index in 0..32 {
            let path = format!("/dev/input/event{index}");
            let Ok(file) = OpenOptions::new()
                .read(true)
                .custom_flags(0x800)
                .open(&path)
            else {
                continue;
            };
            files.push(file);
        }
        let holds = vec![0; files.len()];
        Self {
            files,
            holds,
            code: evdev_code(talk_key()),
            epoch: TALK_EPOCH.load(Ordering::Relaxed),
        }
    }

    fn down(&mut self) -> bool {
        use std::io::Read;
        let code_now = evdev_code(talk_key());
        let epoch = TALK_EPOCH.load(Ordering::Relaxed);
        if code_now != self.code || epoch != self.epoch {
            self.code = code_now;
            self.epoch = epoch;
            self.holds.fill(0);
        }
        let mut dead = Vec::new();
        for (index, file) in self.files.iter_mut().enumerate() {
            let mut buf = [0u8; 24];
            loop {
                match file.read(&mut buf) {
                    Ok(24) => {
                        let kind = u16::from_ne_bytes([buf[16], buf[17]]);
                        let code = u16::from_ne_bytes([buf[18], buf[19]]);
                        let value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);
                        // EV_KEY. Repeat (2) does not change the hold.
                        if kind == 1 && code == self.code {
                            if value == 1 {
                                self.holds[index] = self.holds[index].saturating_add(1);
                            } else if value == 0 {
                                self.holds[index] = self.holds[index].saturating_sub(1);
                            }
                        }
                    }
                    Ok(0) => {
                        dead.push(index);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        dead.push(index);
                        break;
                    }
                    Ok(_) => break,
                }
            }
        }
        for index in dead.into_iter().rev() {
            self.files.swap_remove(index);
            self.holds.swap_remove(index);
        }
        self.holds.iter().any(|hold| *hold > 0)
    }
}

#[cfg(target_os = "linux")]
fn linux_key_held() -> Option<bool> {
    use std::cell::{Cell, RefCell};
    thread_local! {
        static KEYS: RefCell<Option<XKeys>> = const { RefCell::new(None) };
        static FAILED: Cell<bool> = const { Cell::new(false) };
    }
    if FAILED.with(|failed| failed.get()) {
        return None;
    }
    KEYS.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            match XKeys::open() {
                Some(keys) => *slot = Some(keys),
                None => {
                    FAILED.with(|failed| failed.set(true));
                    return None;
                }
            }
        }
        slot.as_mut().and_then(|keys| keys.down())
    })
}

#[cfg(target_os = "linux")]
struct XKeys {
    conn: x11rb::rust_connection::RustConnection,
    first: u8,
    per: usize,
    keysyms: Vec<u32>,
    letter: char,
    codes: Vec<u8>,
    at: std::time::Instant,
    down: bool,
}

#[cfg(target_os = "linux")]
impl XKeys {
    fn open() -> Option<Self> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;
        let (conn, _) = x11rb::connect(None).ok()?;
        let (first, count) = {
            let setup = conn.setup();
            (
                setup.min_keycode,
                setup
                    .max_keycode
                    .saturating_sub(setup.min_keycode)
                    .saturating_add(1),
            )
        };
        let reply = conn.get_keyboard_mapping(first, count).ok()?.reply().ok()?;
        let per = reply.keysyms_per_keycode as usize;
        if per == 0 {
            return None;
        }
        let keysyms = reply.keysyms;
        let letter = talk_key();
        let codes = codes_for(first, per, &keysyms, letter);
        if codes.is_empty() {
            return None;
        }
        Some(Self {
            conn,
            first,
            per,
            keysyms,
            letter,
            codes,
            at: std::time::Instant::now() - Duration::from_secs(1),
            down: false,
        })
    }

    fn down(&mut self) -> Option<bool> {
        use x11rb::protocol::xproto::ConnectionExt;
        let letter = talk_key();
        if letter != self.letter {
            self.letter = letter;
            self.codes = codes_for(self.first, self.per, &self.keysyms, letter);
            self.down = false;
        }
        if self.at.elapsed() < Duration::from_millis(20) {
            return Some(self.down);
        }
        let reply = self.conn.query_keymap().ok()?.reply().ok()?;
        self.at = std::time::Instant::now();
        self.down = self.codes.iter().any(|code| {
            let code = *code as usize;
            reply
                .keys
                .get(code / 8)
                .map(|byte| byte & (1 << (code % 8)) != 0)
                .unwrap_or(false)
        });
        Some(self.down)
    }
}

#[cfg(target_os = "linux")]
fn codes_for(first: u8, per: usize, keysyms: &[u32], letter: char) -> Vec<u8> {
    if per == 0 {
        return Vec::new();
    }
    let lower = letter.to_ascii_lowercase() as u32;
    let upper = letter.to_ascii_uppercase() as u32;
    let mut codes = Vec::new();
    for (index, group) in keysyms.chunks(per).enumerate() {
        if group.iter().any(|sym| *sym == lower || *sym == upper) {
            codes.push(first.saturating_add(index as u8));
        }
    }
    codes
}

fn evdev_code(letter: char) -> u16 {
    // Linux evdev KEY_A through KEY_Z. V is 47.
    const KEYS: [u16; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    let index = (letter.to_ascii_uppercase() as u8).saturating_sub(b'A') as usize;
    KEYS.get(index).copied().unwrap_or(47)
}

#[cfg(any(target_os = "macos", test))]
fn mac_hid(letter: char) -> u16 {
    match letter.to_ascii_uppercase() {
        'A' => 0x00,
        'S' => 0x01,
        'D' => 0x02,
        'F' => 0x03,
        'H' => 0x04,
        'G' => 0x05,
        'Z' => 0x06,
        'X' => 0x07,
        'C' => 0x08,
        'V' => 0x09,
        'B' => 0x0B,
        'Q' => 0x0C,
        'W' => 0x0D,
        'E' => 0x0E,
        'R' => 0x0F,
        'Y' => 0x10,
        'T' => 0x11,
        'O' => 0x1F,
        'U' => 0x20,
        'I' => 0x22,
        'P' => 0x23,
        'L' => 0x25,
        'J' => 0x26,
        'K' => 0x28,
        'N' => 0x2D,
        'M' => 0x2E,
        _ => 0x09,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_margin_grows_only_on_a_machine_that_runs_short() {
        let short = AtomicU32::new(0);
        let mut margin = Margin::new(&short);
        let begin = margin.since;
        let at = |secs: u64| begin + Duration::from_secs(secs);
        assert_eq!(margin.staged(at(0), 48_000, 0), 480 + 384);
        assert_eq!(margin.staged(at(0), 48_000, 2_048), 2_048 + 384);
        for _ in 0..50 {
            short.fetch_add(1, Ordering::Relaxed);
            margin.staged(at(1), 48_000, 480);
        }
        assert_eq!(margin.staged(at(1), 48_000, 480), 480 + 1_920);
    }

    #[test]
    fn a_busy_moment_does_not_make_the_whole_call_late() {
        let short = AtomicU32::new(0);
        let mut margin = Margin::new(&short);
        let begin = margin.since;
        let at = |secs: u64| begin + Duration::from_secs(secs);
        for _ in 0..3 {
            short.fetch_add(1, Ordering::Relaxed);
            margin.staged(at(0), 48_000, 480);
        }
        assert_eq!(margin.ms, 20);
        for secs in 0..=60 {
            margin.staged(at(secs), 48_000, 480);
        }
        assert_eq!(margin.ms, 20, "too soon");
        margin.staged(at(61), 48_000, 480);
        assert_eq!(margin.ms, 16);
        // Less was not enough, so the next try is further away.
        short.fetch_add(1, Ordering::Relaxed);
        margin.staged(at(70), 48_000, 480);
        assert_eq!(margin.ms, 20);
        margin.staged(at(180), 48_000, 480);
        assert_eq!(margin.ms, 20);
        margin.staged(at(191), 48_000, 480);
        assert_eq!(margin.ms, 16);
        for secs in 191..2_000 {
            margin.staged(at(secs), 48_000, 480);
        }
        assert_eq!(margin.ms, 8);
    }

    #[test]
    fn running_short_fades_instead_of_clicking() {
        let wave = |n: usize| (n as f32 * 300.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.8;
        let steepest = |pcm: &[f32]| {
            pcm.windows(2)
                .fold(0.0f32, |most, pair| most.max((pair[1] - pair[0]).abs()))
        };
        let mut edge = Edge::default();
        let mut out = Vec::new();
        for n in 0..4_800 {
            // Cut near the top of the wave, and back in near the bottom.
            let missing = (1_960..2_520).contains(&n);
            out.push(edge.next((!missing).then(|| wave(n))));
        }
        let plain: Vec<f32> = (0..4_800).map(wave).collect();
        assert!(
            steepest(&out) < steepest(&plain) * 1.3,
            "{}",
            steepest(&out)
        );
        assert!(out[2_100..2_500].iter().all(|sample| *sample == 0.0));
        assert_eq!(
            out[3_000..],
            plain[3_000..],
            "changed when nothing is wrong"
        );
    }

    #[test]
    fn a_short_hiccup_loses_no_captured_sound() {
        assert_eq!(capture_skip(9_600, 48_000), 0);
        assert_eq!(capture_skip(16_384, 48_000), 16_384 - 9_600);
        assert_eq!(at_48k(4_410, 44_100), 4_800);
    }

    #[test]
    fn the_echo_reference_keeps_step_with_what_was_captured() {
        let mut reference = Reference::default();
        let play = |reference: &mut Reference, from: usize, to: usize| {
            for n in from..to {
                reference.played(&[n as f32; FRAME]);
            }
        };
        // A late microphone is not a reason to lose any of it.
        play(&mut reference, 0, 20);
        assert_eq!(reference.next().unwrap()[0], 0.0);
        // Three and a half frames were never captured, then half of one.
        reference.missed(FRAME as u32 * 7 / 2);
        assert_eq!(reference.next().unwrap()[0], 4.0);
        reference.missed(FRAME as u32 / 2);
        assert_eq!(reference.next().unwrap()[0], 6.0);
        // A microphone that stays away does not pile it up.
        play(&mut reference, 20, 500);
        assert_eq!(reference.frames.len(), REFERENCE);
        assert_eq!(reference.next().unwrap()[0], (500 - REFERENCE) as f32);
        reference.missed(u32::MAX);
        assert!(reference.next().is_none());
    }

    #[test]
    fn a_device_opened_again_at_the_same_rate_drops_the_old_sound() {
        let opens = AtomicU32::new(1);
        let rates = AtomicU32::new(48_000);
        let mut seen_open = 1;
        let mut seen_rate = 48_000;
        assert!(!follow_open(&opens, &mut seen_open, &rates, &mut seen_rate));
        note_open(&opens);
        assert!(follow_open(&opens, &mut seen_open, &rates, &mut seen_rate));
        assert_eq!(seen_rate, 48_000);
        assert!(!follow_rate(&rates, &mut seen_rate));
    }

    #[test]
    fn a_headset_ignores_the_speakers_and_a_speakerphone_ducks_them() {
        let mut duck = Duck::default();
        assert_eq!(duck.keep(true, 0.01), 1.0);
        duck.played(0.1);
        assert_eq!(duck.keep(false, 0.01), 1.0);
        assert!(duck.keep(true, 0.02) < 0.1, "their voice coming back");
        assert_eq!(duck.keep(true, 0.1), 1.0, "talking over them");
        // The echo is still in the room for a moment after the speakers stop.
        duck.played(0.0);
        assert!(duck.keep(true, 0.02) < 0.1);
        for _ in 0..60 {
            duck.played(0.0);
        }
        assert_eq!(duck.keep(true, 0.02), 1.0);
    }

    #[test]
    fn a_partial_write_and_two_eagains_still_deliver_the_block() {
        let frames: Vec<i16> = (0..480).map(|n| n as i16).collect();
        let mut block = PcmBlock::new(frames.clone(), 1, 480);
        let script = [
            PcmWrite::Wrote(120),
            PcmWrite::Again,
            PcmWrite::Again,
            PcmWrite::Wrote(360),
        ];
        let mut delivered = Vec::new();
        for step in script {
            if let PcmWrite::Wrote(n) = step {
                let n = n.min(block.frames - block.sent);
                delivered.extend_from_slice(&block.rest()[..n]);
            }
            if matches!(note_write(&mut block, step), PcmStep::Done) {
                break;
            }
        }
        assert!(block.done());
        assert_eq!(delivered, frames);
    }

    #[test]
    fn an_unsupported_playback_format_is_not_treated_as_open() {
        assert!(playback_converts(PcmFormat::U16));
        assert!(!playback_converts(PcmFormat::Other));
    }

    #[test]
    fn pcm_lines_split_microphones_from_speakers() {
        let text = "\
00-00: ALC897 Analog : ALC897 Analog : playback 1 : capture 1
00-01: ALC897 Digital : ALC897 Digital : playback 1
01-03: HDMI 0 : HDMI 0 : playback 1
02-00: USB Audio : USB Audio : capture 1
01-07: HDMI 0 : HDMI 0 : playback 1
";
        let all = parse_pcm_list(text);
        let inputs: Vec<_> = all
            .iter()
            .filter(|pcm| pcm.capture)
            .map(|pcm| pcm.id.as_str())
            .collect();
        let outputs: Vec<_> = all
            .iter()
            .filter(|pcm| pcm.playback)
            .map(|pcm| pcm.id.as_str())
            .collect();
        assert_eq!(inputs, ["plughw:0,0", "plughw:2,0"]);
        assert_eq!(
            outputs,
            ["plughw:0,0", "plughw:0,1", "plughw:1,3", "plughw:1,7"]
        );
        let labels: Vec<_> = all
            .iter()
            .filter(|pcm| pcm.playback)
            .map(|pcm| pcm.label.as_str())
            .collect();
        assert_eq!(
            labels,
            ["ALC897 Analog", "ALC897 Digital", "HDMI 0", "HDMI 0 2"]
        );
        assert_eq!(device_caption("default", true), "Default");
    }

    #[test]
    fn the_talk_key_maps_v_and_offers_a_default_device() {
        assert_eq!(evdev_code('V'), 47);
        assert_eq!(evdev_code('a'), 30);
        assert_eq!(mac_hid('V'), 0x09);
        assert_eq!(input_names().first().map(String::as_str), Some("default"));
    }

    #[test]
    fn a_muted_or_unkeyed_mic_sends_nothing() {
        assert!(!may_send(false, false, true), "not in the room yet");
        assert!(!may_send(false, true, false), "startup before the room");
        assert!(!may_send(true, true, true), "muted");
        assert!(!may_send(true, false, false), "push-to-talk is up");
        assert!(may_send(true, false, true));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_default_sound_device_can_be_opened() {
        // A runner without a sound card is not a failed client. Set RYME_SOUND=1
        // on a machine that has one.
        if std::env::var("RYME_SOUND").is_err() {
            return;
        }
        let mic = super::alsa::open(true, "default");
        let speakers = super::alsa::open(false, "default");
        let mic_ok = mic.is_some();
        let speakers_ok = speakers.is_some();
        if let Some(pcm) = mic {
            unsafe { super::alsa::snd_pcm_close(pcm.pcm) };
        }
        if let Some(pcm) = speakers {
            unsafe { super::alsa::snd_pcm_close(pcm.pcm) };
        }
        assert!(
            mic_ok && speakers_ok,
            "microphone {mic_ok}, speakers {speakers_ok}"
        );
    }
}
