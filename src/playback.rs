//! Audio playback engine.
//!
//! A background thread decodes the loaded file (through ffmpeg when it is installed, Symphonia
//! otherwise) at the output device's sample rate into a lock-free ring buffer. The cpal audio
//! callback reads that buffer, measures per-channel levels, downmixes the source channels to the
//! device's channels and applies volume and short fades. Every load or seek starts a new
//! *generation*: decoders and buffered audio of older generations are discarded, so stale audio
//! never reaches the speakers.

use std::f32::consts::{FRAC_1_SQRT_2, SQRT_2};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

/// Most source channels the engine handles (ffmpeg's own limit is 64 too).
const MAX_CHANNELS: usize = 64;
/// Decoded audio kept ahead of the device.
const BUFFER_SECS: f64 = 1.5;
/// Length of the fade on pause, resume, seek and load.
const FADE_SECS: f32 = 0.010;
/// Time constant of volume changes.
const VOLUME_SECS: f32 = 0.010;
/// Time for a level meter to fall back by a factor of e.
const LEVEL_FALL_SECS: f32 = 0.25;
/// How often the UI waker runs while something moves.
const TICK: Duration = Duration::from_millis(33);
/// How long the waker keeps running after playback stops, so meters can fall.
const SETTLE: Duration = Duration::from_millis(600);

type Waker = Arc<dyn Fn() + Send + Sync>;

/// Plays one audio file at a time on the default output device.
///
/// All methods are cheap and non-blocking: decoding happens on a background thread, and the
/// state the getters report is updated from the audio callback.
pub struct Engine {
    shared: Arc<Shared>,
    _stream: cpal::Stream,
    rate: u32,
    use_ffmpeg: bool,
    path: Option<PathBuf>,
    /// Bumped on every load (not on seeks), to tell tracks of the same file apart from others.
    load_id: u64,
    /// Where the latest load or seek starts, in seconds.
    start: f64,
}

impl Engine {
    /// Opens the default output device. Err if there is none.
    pub fn new() -> Result<Engine, String> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or("no audio output device")?;
        let supported = device.default_output_config().map_err(|e| format!("audio output: {e}"))?;
        let config = supported.config();
        let rate = config.sample_rate;
        let out_channels = config.channels as usize;
        if rate == 0 || out_channels == 0 {
            return Err("audio output reports no channels or sample rate".into());
        }

        let shared = Arc::new(Shared::new());
        let player = Player::new(shared.clone(), rate, out_channels);
        use cpal::SampleFormat as F;
        let stream = match supported.sample_format() {
            F::F32 => build::<f32>(&device, config, player),
            F::F64 => build::<f64>(&device, config, player),
            F::I8 => build::<i8>(&device, config, player),
            F::I16 => build::<i16>(&device, config, player),
            F::I24 => build::<cpal::I24>(&device, config, player),
            F::I32 => build::<i32>(&device, config, player),
            F::I64 => build::<i64>(&device, config, player),
            F::U8 => build::<u8>(&device, config, player),
            F::U16 => build::<u16>(&device, config, player),
            F::U32 => build::<u32>(&device, config, player),
            F::U64 => build::<u64>(&device, config, player),
            other => Err(format!("unsupported output sample format {other}")),
        }?;
        stream.play().map_err(|e| format!("audio output: {e}"))?;

        let weak = Arc::downgrade(&shared);
        thread::Builder::new()
            .name("playback-waker".into())
            .spawn(move || run_waker(weak))
            .map_err(|e| e.to_string())?;

        Ok(Engine { shared, _stream: stream, rate, use_ffmpeg: true, path: None, load_id: 0, start: 0.0 })
    }

    /// Starts playing `path` from `start` seconds (replaces whatever was loaded).
    pub fn load(&mut self, path: &Path, start: f64) {
        self.path = Some(path.to_path_buf());
        self.load_id += 1;
        self.restart(start, None);
        self.shared.playing.store(true, Release);
    }

    /// Resumes playback. After the track has finished, starts it again from the beginning.
    pub fn play(&mut self) {
        if self.path.is_none() {
            return;
        }
        if self.finished() {
            self.restart(0.0, self.duration());
        }
        self.shared.playing.store(true, Release);
        self.shared.dirty.store(true, Release);
    }

    /// Pauses after a short fade; the position is kept.
    pub fn pause(&mut self) {
        self.shared.playing.store(false, Release);
        self.shared.dirty.store(true, Release);
    }

    /// True while a track is loaded, not paused and not finished.
    pub fn is_playing(&self) -> bool {
        let failed = self.live_track().is_none() && self.error().is_some();
        self.path.is_some() && self.shared.playing.load(Acquire) && !self.finished() && !failed
    }

    /// Jumps to `secs` seconds into the loaded track (clamped to its length when known).
    pub fn seek(&mut self, secs: f64) {
        if self.path.is_none() {
            return;
        }
        let duration = self.duration();
        let secs = match duration {
            Some(d) => secs.min(d),
            None => secs,
        };
        self.restart(secs, duration);
    }

    /// Seconds into the loaded track (what the listener hears, not what's decoded).
    pub fn position(&self) -> f64 {
        if self.path.is_none() {
            return 0.0;
        }
        let pos = match self.live_track() {
            Some(t) => t.start + t.played.load(Relaxed) as f64 / self.rate as f64,
            None => self.start,
        };
        match self.duration() {
            Some(d) => pos.min(d),
            None => pos,
        }
    }

    /// Track length if known.
    pub fn duration(&self) -> Option<f64> {
        self.loaded_track().and_then(|t| t.duration)
    }

    /// Sets the volume, 0..=1; the change is applied smoothly.
    pub fn set_volume(&mut self, v: f32) {
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        self.shared.volume.store(v.to_bits(), Release);
    }

    /// The volume last set, 0..=1.
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.shared.volume.load(Acquire))
    }

    /// True once the track has played to its end (until the next load/seek).
    pub fn finished(&self) -> bool {
        self.live_track().is_some_and(|t| t.finished.load(Acquire))
    }

    /// The loaded file's channel count (e.g. 2, 6, 12, 21); 0 until the decoder has opened it.
    pub fn channels(&self) -> usize {
        self.loaded_track().map_or(0, |t| t.channels)
    }

    /// Recent per-source-channel level, 0..=1 (RMS-ish, smoothed), one per channel, for meters.
    pub fn levels(&self) -> Vec<f32> {
        match self.live_track() {
            Some(t) => t.levels.iter().map(|l| f32::from_bits(l.load(Relaxed))).collect(),
            None => vec![0.0; self.channels()],
        }
    }

    /// Last error (e.g. couldn't decode), if any.
    pub fn error(&self) -> Option<String> {
        lock(&self.shared.error).clone()
    }

    /// Called from the audio side when something visible changes (set to request a UI repaint).
    ///
    /// It runs on a helper thread, never on the audio thread: about 30 times a second while
    /// playing (position and meters move), and once whenever the track opens, finishes or fails.
    pub fn set_waker(&mut self, f: impl Fn() + Send + Sync + 'static) {
        *lock(&self.shared.waker) = Some(Arc::new(f));
    }

    /// Stops playback and unloads the track.
    pub fn stop(&mut self) {
        self.shared.gen.fetch_add(1, AcqRel);
        self.shared.playing.store(false, Release);
        self.path = None;
        self.start = 0.0;
        *lock(&self.shared.current) = None;
        *lock(&self.shared.pending) = None;
        *lock(&self.shared.error) = None;
        self.shared.dirty.store(true, Release);
    }

    /// Chooses the decoder for later loads and seeks: ffmpeg when installed (the default), or
    /// always Symphonia when `false`. Symphonia can't decode E-AC-3 (Dolby Atmos) and some
    /// other codecs.
    pub fn set_use_ffmpeg(&mut self, enabled: bool) {
        self.use_ffmpeg = enabled;
    }

    /// The output device's sample rate, Hz.
    pub fn sample_rate(&self) -> u32 {
        self.rate
    }

    /// Starts a new generation decoding the loaded file from `start` seconds. `duration` is
    /// passed on when already known (on seeks), to skip probing the file again.
    fn restart(&mut self, start: f64, duration: Option<f64>) {
        let Some(path) = self.path.clone() else { return };
        let start = if start.is_finite() { start.max(0.0) } else { 0.0 };
        let gen = self.shared.gen.fetch_add(1, AcqRel) + 1;
        self.start = start;
        *lock(&self.shared.error) = None;
        // Tracks the audio thread let go of are freed here, off the audio thread.
        lock(&self.shared.retired).clear();
        self.shared.dirty.store(true, Release);
        let job = Job {
            path,
            start,
            gen,
            load_id: self.load_id,
            duration,
            rate: self.rate,
            ffmpeg: if self.use_ffmpeg { ffmpeg_bin() } else { None },
            shared: self.shared.clone(),
        };
        let spawned = thread::Builder::new().name("playback-decoder".into()).spawn(move || job.run());
        if let Err(e) = spawned {
            *lock(&self.shared.error) = Some(format!("couldn't start decoder: {e}"));
        }
    }

    /// The decoded track of the latest load or seek, once it has opened.
    fn live_track(&self) -> Option<Arc<Track>> {
        let gen = self.shared.gen.load(Acquire);
        lock(&self.shared.current).clone().filter(|t| t.gen == gen)
    }

    /// The newest opened track of the loaded file (possibly of an earlier seek).
    fn loaded_track(&self) -> Option<Arc<Track>> {
        self.path.as_ref()?;
        lock(&self.shared.current).clone().filter(|t| t.load_id == self.load_id)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Makes running decoders stop (and kill their ffmpeg).
        self.shared.gen.fetch_add(1, AcqRel);
    }
}

/// Locks a mutex, ignoring poisoning (the data are plain values that stay consistent).
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// State shared by the engine, the decoder threads, the audio callback and the waker thread.
struct Shared {
    /// Generation of the latest load/seek/stop. Anything older is stale.
    gen: AtomicU64,
    playing: AtomicBool,
    /// f32 bits.
    volume: AtomicU32,
    /// Freshly opened track, waiting for the audio callback to pick it up.
    pending: Mutex<Option<Arc<Track>>>,
    /// The newest opened track, for the getters.
    current: Mutex<Option<Arc<Track>>>,
    /// Tracks the audio callback is done with, freed by the engine off the audio thread.
    retired: Mutex<Vec<Arc<Track>>>,
    error: Mutex<Option<String>>,
    /// Something visible changed; the waker thread should run the waker.
    dirty: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl Shared {
    fn new() -> Self {
        Shared {
            gen: AtomicU64::new(0),
            playing: AtomicBool::new(false),
            volume: AtomicU32::new(1.0f32.to_bits()),
            pending: Mutex::new(None),
            current: Mutex::new(None),
            retired: Mutex::new(Vec::new()),
            error: Mutex::new(None),
            dirty: AtomicBool::new(false),
            waker: Mutex::new(None),
        }
    }

    fn is_stale(&self, gen: u64) -> bool {
        self.gen.load(Acquire) != gen
    }

    /// Records an error of generation `gen` unless a newer load/seek superseded it.
    fn fail(&self, gen: u64, msg: String) {
        if !self.is_stale(gen) {
            *lock(&self.error) = Some(msg);
            self.dirty.store(true, Release);
        }
    }

    /// Hands a newly opened track to the getters and the audio callback.
    fn publish(&self, track: Arc<Track>) {
        if self.is_stale(track.gen) {
            return;
        }
        *lock(&self.current) = Some(track.clone());
        *lock(&self.pending) = Some(track);
        self.dirty.store(true, Release);
    }
}

/// Runs the waker while playing (and shortly after) and whenever `dirty` is set.
fn run_waker(shared: Weak<Shared>) {
    let mut active_until = Instant::now();
    loop {
        thread::sleep(TICK);
        let Some(s) = shared.upgrade() else { return };
        let now = Instant::now();
        let dirty = s.dirty.swap(false, AcqRel);
        if dirty || s.playing.load(Acquire) {
            active_until = now + SETTLE;
        }
        if now < active_until {
            let waker = lock(&s.waker).clone();
            if let Some(w) = waker {
                w();
            }
        }
    }
}

/// Single-producer, single-consumer queue of interleaved samples. Samples are kept as f32 bits
/// in atomics, so neither side blocks and no `unsafe` is needed. The indices only grow; the
/// producer writes whole frames, so the consumer always finds whole frames.
struct Ring {
    buf: Box<[AtomicU32]>,
    read: AtomicUsize,
    write: AtomicUsize,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        Ring { buf: (0..capacity).map(|_| AtomicU32::new(0)).collect(), read: AtomicUsize::new(0), write: AtomicUsize::new(0) }
    }

    /// Producer side: appends as many whole frames of `data` as fit; returns the samples taken.
    fn push(&self, data: &[f32], channels: usize) -> usize {
        let cap = self.buf.len();
        let w = self.write.load(Relaxed);
        let free = cap - w.wrapping_sub(self.read.load(Acquire));
        let n = free.min(data.len()) / channels * channels;
        for (i, s) in data[..n].iter().enumerate() {
            self.buf[(w + i) % cap].store(s.to_bits(), Relaxed);
        }
        self.write.store(w + n, Release);
        n
    }
}

/// One decoding run: a file from a start point, in one generation.
struct Track {
    gen: u64,
    load_id: u64,
    channels: usize,
    /// Seconds into the file where the buffered audio starts.
    start: f64,
    duration: Option<f64>,
    /// Left/right gain of each source channel for the stereo downmix.
    mix: Vec<[f32; 2]>,
    ring: Ring,
    /// The decoder has pushed its last sample.
    eof: AtomicBool,
    /// Frames delivered to the device.
    played: AtomicU64,
    finished: AtomicBool,
    /// Per-source-channel meter level, f32 bits.
    levels: Box<[AtomicU32]>,
}

/// The audio callback's state.
struct Player {
    shared: Arc<Shared>,
    track: Option<Arc<Track>>,
    rate: f32,
    out_channels: usize,
    /// Fade gain, 0..=1, moving linearly toward 1 when playing and 0 otherwise.
    fade: f32,
    fade_step: f32,
    /// Smoothed volume.
    volume: f32,
    volume_coef: f32,
    frame: [f32; MAX_CHANNELS],
    sums: [f32; MAX_CHANNELS],
}

impl Player {
    fn new(shared: Arc<Shared>, rate: u32, out_channels: usize) -> Self {
        let rate = rate as f32;
        Player {
            volume: f32::from_bits(shared.volume.load(Relaxed)),
            shared,
            track: None,
            rate,
            out_channels,
            fade: 0.0,
            fade_step: 1.0 / (FADE_SECS * rate),
            volume_coef: 1.0 - (-1.0 / (VOLUME_SECS * rate)).exp(),
            frame: [0.0; MAX_CHANNELS],
            sums: [0.0; MAX_CHANNELS],
        }
    }

    /// Swaps the stale track for the pending one of generation `gen` (or for nothing yet).
    fn adopt(&mut self, gen: u64) {
        // Never wait on the lock: try again on the next callback.
        let Ok(mut pending) = self.shared.pending.try_lock() else { return };
        let next = if pending.as_ref().is_some_and(|t| t.gen == gen) { pending.take() } else { None };
        drop(pending);
        if let Some(old) = std::mem::replace(&mut self.track, next) {
            if let Ok(mut retired) = self.shared.retired.try_lock() {
                retired.push(old);
            }
        }
    }

    /// The audio callback: fills `data` (interleaved, device channels) and never blocks.
    fn fill<T: Sample + FromSample<f32>>(&mut self, data: &mut [T]) {
        let gen = self.shared.gen.load(Acquire);
        let stale = self.track.as_ref().is_none_or(|t| t.gen != gen);
        // A stale track fades out before it is dropped, so a seek never clicks.
        if stale && self.fade == 0.0 {
            self.adopt(gen);
        }
        let Some(track) = self.track.clone() else {
            data.fill(T::EQUILIBRIUM);
            return;
        };
        let live = track.gen == gen;
        let target = if live && self.shared.playing.load(Acquire) { 1.0 } else { 0.0 };
        let volume_target = f32::from_bits(self.shared.volume.load(Relaxed));

        let ch = track.channels;
        let ring = &track.ring;
        let cap = ring.buf.len();
        let written = ring.write.load(Acquire);
        let mut read = ring.read.load(Relaxed);
        let passthrough = ch == self.out_channels;
        self.sums[..ch].fill(0.0);
        let mut consumed = 0u64;

        for out in data.chunks_mut(self.out_channels) {
            self.fade = if target > self.fade { (self.fade + self.fade_step).min(1.0) } else { (self.fade - self.fade_step).max(0.0) };
            self.volume += (volume_target - self.volume) * self.volume_coef;
            // Paused (or switching tracks) and faded out: hold the position.
            if self.fade == 0.0 && target == 0.0 {
                out.fill(T::EQUILIBRIUM);
                continue;
            }
            // Underrun or end of track.
            if written.wrapping_sub(read) < ch {
                out.fill(T::EQUILIBRIUM);
                continue;
            }
            for c in 0..ch {
                let s = f32::from_bits(ring.buf[(read + c) % cap].load(Relaxed));
                self.frame[c] = s;
                self.sums[c] += s * s;
            }
            read += ch;
            consumed += 1;

            let gain = self.fade * self.fade * self.volume;
            if passthrough {
                for (o, s) in out.iter_mut().zip(&self.frame[..ch]) {
                    *o = T::from_sample(soft_clip(s * gain));
                }
                continue;
            }
            let (mut l, mut r) = (0.0f32, 0.0f32);
            for (s, g) in self.frame[..ch].iter().zip(&track.mix) {
                l += s * g[0];
                r += s * g[1];
            }
            let (l, r) = (soft_clip(l * gain), soft_clip(r * gain));
            if let [only] = out {
                *only = T::from_sample(0.5 * (l + r));
            } else {
                out[0] = T::from_sample(l);
                out[1] = T::from_sample(r);
                out[2..].fill(T::EQUILIBRIUM);
            }
        }
        ring.read.store(read, Release);
        track.played.fetch_add(consumed, Relaxed);

        if live && track.eof.load(Acquire) && ring.write.load(Acquire) == read && !track.finished.load(Relaxed) {
            track.finished.store(true, Release);
            self.shared.playing.store(false, Release);
            self.shared.dirty.store(true, Release);
        }

        // Meters: RMS of this block (scaled so a full-scale sine reads 1), falling smoothly.
        let secs = (data.len() / self.out_channels) as f32 / self.rate;
        let fall = (-secs / LEVEL_FALL_SECS).exp();
        for (c, level) in track.levels.iter().enumerate() {
            let rms = if consumed > 0 { (self.sums[c] / consumed as f32).sqrt() * SQRT_2 } else { 0.0 };
            let old = f32::from_bits(level.load(Relaxed));
            level.store(rms.min(1.0).max(old * fall).to_bits(), Relaxed);
        }
    }
}

/// Builds the output stream for the device's sample type.
fn build<T: SizedSample + FromSample<f32>>(device: &cpal::Device, config: cpal::StreamConfig, mut player: Player) -> Result<cpal::Stream, String> {
    let shared = player.shared.clone();
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| player.fill(data),
            move |e: cpal::Error| {
                if e.kind() != cpal::ErrorKind::Xrun {
                    *lock(&shared.error) = Some(format!("audio output: {e}"));
                    shared.dirty.store(true, Release);
                }
            },
            None,
        )
        .map_err(|e| format!("audio output: {e}"))
}

/// Unity gain up to 0.8, then a smooth knee that never exceeds 1.
fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh()).copysign(x)
    }
}

/// Left/right gains for each source channel.
///
/// 5.1 (FL FR FC LFE BL BR), 7.1 (+ SL SR) and 7.1.4 (+ TFL TFR TBL TBR) use the standard
/// -3 dB centre/surround/height coefficients and drop the LFE. Any other layout keeps the first
/// two channels as left/right and spreads the rest alternately left and right at -3 dB. The sum
/// is scaled down by the square root of the busiest side's total gain; the soft limiter catches
/// the peaks that remain.
fn mix_matrix(channels: usize) -> Vec<[f32; 2]> {
    const C: f32 = FRAC_1_SQRT_2;
    const L: [f32; 2] = [C, 0.0];
    const R: [f32; 2] = [0.0, C];
    let mut m: Vec<[f32; 2]> = match channels {
        1 => vec![[1.0, 1.0]],
        6 | 8 | 12 => {
            let mut m = vec![[1.0, 0.0], [0.0, 1.0], [C, C], [0.0, 0.0], L, R];
            if channels >= 8 {
                m.extend([L, R]);
            }
            if channels == 12 {
                m.extend([L, R, L, R]);
            }
            m
        }
        n => (0..n)
            .map(|i| match i {
                0 => [1.0, 0.0],
                1 => [0.0, 1.0],
                i if i % 2 == 0 => L,
                _ => R,
            })
            .collect(),
    };
    let busiest = (0..2).map(|side| m.iter().map(|g| g[side]).sum::<f32>()).fold(1.0f32, f32::max);
    let norm = 1.0 / busiest.sqrt();
    for g in &mut m {
        g[0] *= norm;
        g[1] *= norm;
    }
    m
}

/// An ffmpeg binary, if one is installed (looked up once).
fn ffmpeg_bin() -> Option<&'static str> {
    static BIN: OnceLock<Option<&'static str>> = OnceLock::new();
    *BIN.get_or_init(|| {
        ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg", "ffmpeg"]
            .into_iter()
            .find(|b| command(b).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()))
    })
}

/// A command that opens no console window on Windows.
fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.stdin(Stdio::null());
    cmd
}

/// Kills the child process when dropped (no-op once it has exited).
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A decoding run, executed on its own thread.
struct Job {
    path: PathBuf,
    start: f64,
    gen: u64,
    load_id: u64,
    /// The file's length, when already known.
    duration: Option<f64>,
    /// Output sample rate.
    rate: u32,
    ffmpeg: Option<&'static str>,
    shared: Arc<Shared>,
}

impl Job {
    fn run(self) {
        let result = match self.ffmpeg {
            Some(bin) => self.decode_ffmpeg(bin).or_else(|fe| self.decode_symphonia().map_err(|se| format!("{fe}; {se}"))),
            None => self.decode_symphonia(),
        };
        if let Err(e) = result {
            if !self.stale() {
                self.shared.playing.store(false, Release);
            }
            self.shared.fail(self.gen, e);
        }
    }

    fn stale(&self) -> bool {
        self.shared.is_stale(self.gen)
    }

    /// Creates and publishes the track once the channel count is known.
    fn open(&self, channels: usize, duration: Option<f64>) -> Result<Arc<Track>, String> {
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(format!("unsupported channel count {channels}"));
        }
        let frames = (self.rate as f64 * BUFFER_SECS) as usize;
        let track = Arc::new(Track {
            gen: self.gen,
            load_id: self.load_id,
            channels,
            start: self.start,
            duration,
            mix: mix_matrix(channels),
            ring: Ring::new(frames * channels),
            eof: AtomicBool::new(false),
            played: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            levels: (0..channels).map(|_| AtomicU32::new(0)).collect(),
        });
        self.shared.publish(track.clone());
        Ok(track)
    }

    /// Queues interleaved samples, waiting while the buffer is full. False when superseded.
    fn write(&self, track: &Track, data: &[f32]) -> bool {
        let mut done = 0;
        loop {
            if self.stale() {
                return false;
            }
            done += track.ring.push(&data[done..], track.channels);
            if done >= data.len() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn end(&self, track: &Track) {
        track.eof.store(true, Release);
    }

    /// Decodes with ffmpeg as float WAV at the output rate and the file's own channel count.
    /// Err only when nothing could be played (so another decoder may try).
    fn decode_ffmpeg(&self, bin: &str) -> Result<(), String> {
        let duration = self.duration.or_else(|| ffprobe_duration(bin, &self.path)).or_else(|| symphonia_duration(&self.path));
        let mut cmd = command(bin);
        cmd.args(["-v", "error", "-nostdin"]);
        if self.start > 0.0 {
            cmd.args(["-ss", &format!("{:.6}", self.start)]);
        }
        cmd.arg("-i")
            .arg(&self.path)
            .args(["-vn", "-sn", "-dn", "-map", "0:a:0", "-map_metadata", "-1", "-fflags", "+bitexact"])
            .args(["-c:a", "pcm_f32le", "-ar", &self.rate.to_string(), "-f", "wav", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = ChildGuard(cmd.spawn().map_err(|e| format!("couldn't run ffmpeg: {e}"))?);
        let mut stdout = child.0.stdout.take().ok_or("ffmpeg has no output")?;
        let stderr = child.0.stderr.take().map(|mut s| {
            thread::spawn(move || {
                let mut text = String::new();
                let _ = s.read_to_string(&mut text);
                text
            })
        });
        let ffmpeg_error = |stderr: Option<thread::JoinHandle<String>>| {
            let text = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
            let line = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no audio decoded").trim().to_string();
            format!("ffmpeg: {line}")
        };

        let channels = match read_wav_header(&mut stdout) {
            Ok(ch) => ch,
            Err(_) if self.stale() => return Ok(()),
            Err(_) => {
                drop(stdout);
                let _ = child.0.wait();
                return Err(ffmpeg_error(stderr));
            }
        };
        let track = self.open(channels, duration)?;

        let mut bytes = vec![0u8; 1 << 16];
        let mut have = 0usize;
        let mut samples: Vec<f32> = Vec::with_capacity(bytes.len() / 4);
        let frame_bytes = 4 * channels;
        loop {
            if self.stale() {
                return Ok(()); // the guard kills ffmpeg
            }
            let n = match stdout.read(&mut bytes[have..]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.shared.fail(self.gen, format!("ffmpeg output: {e}"));
                    break;
                }
            };
            have += n;
            let whole = have / frame_bytes * frame_bytes;
            samples.clear();
            samples.extend(bytes[..whole].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
            bytes.copy_within(whole..have, 0);
            have -= whole;
            if !self.write(&track, &samples) {
                return Ok(());
            }
        }
        drop(stdout);
        let failed = child.0.wait().map(|s| !s.success()).unwrap_or(true);
        if failed && !self.stale() {
            self.shared.fail(self.gen, ffmpeg_error(stderr));
        }
        self.end(&track);
        Ok(())
    }

    /// Decodes with Symphonia and resamples linearly to the output rate.
    fn decode_symphonia(&self) -> Result<(), String> {
        let file = File::open(&self.path).map_err(|e| format!("open failed: {e}"))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = self.path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let mut format = symphonia::default::get_probe()
            .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
            .map_err(|e| format!("unsupported format: {e}"))?;
        let stream = format.default_track(TrackType::Audio).ok_or("no audio track")?;
        let id = stream.id;
        let time_base = stream.time_base;
        let duration = self.duration.or_else(|| track_duration(stream));
        let params = stream.codec_params.as_ref().and_then(|p| p.audio()).ok_or("no audio codec parameters")?.clone();
        let mut decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| format!("unsupported codec: {e}"))?;

        if self.start > 0.0 {
            let time = Time::try_from_secs_f64(self.start).ok_or("bad seek time")?;
            // If the format can't seek, decode from the beginning and discard up to the start.
            if format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(id) }).is_ok() {
                decoder.reset();
            }
        }

        let mut track: Option<Arc<Track>> = None;
        let mut resampler: Option<Resampler> = None;
        let mut buf: Vec<f32> = Vec::new();
        let mut out: Vec<f32> = Vec::new();
        // Seconds decoded so far; used where packets carry no usable timestamp.
        let mut clock = 0.0f64;
        loop {
            if self.stale() {
                return Ok(());
            }
            let packet = match format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(SymError::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) if track.is_none() => return Err(format!("read failed: {e}")),
                Err(e) => {
                    self.shared.fail(self.gen, format!("read failed: {e}"));
                    break;
                }
            };
            if packet.track_id != id {
                continue;
            }
            let decoded = match decoder.decode(&packet) {
                Ok(d) => d,
                Err(SymError::DecodeError(_)) | Err(SymError::IoError(_)) => continue,
                Err(e) if track.is_none() => return Err(format!("decode failed: {e}")),
                Err(e) => {
                    self.shared.fail(self.gen, format!("decode failed: {e}"));
                    break;
                }
            };
            let ch = decoded.spec().channels().count();
            let src_rate = decoded.spec().rate();
            let frames = decoded.frames();
            if ch == 0 || src_rate == 0 || frames == 0 {
                continue;
            }
            decoded.copy_to_vec_interleaved(&mut buf);
            let t0 = time_base.and_then(|tb| tb.calc_time(packet.pts)).map_or(clock, |t| t.as_nanos() as f64 / 1e9);
            clock = t0 + frames as f64 / src_rate as f64;
            let skip = (((self.start - t0) * src_rate as f64).round().max(0.0) as usize).min(frames);
            if skip == frames {
                continue;
            }
            if track.is_none() {
                track = Some(self.open(ch, duration)?);
                resampler = Some(Resampler::new(ch, src_rate, self.rate));
            }
            let (Some(t), Some(rs)) = (&track, &mut resampler) else { unreachable!() };
            if ch != t.channels {
                continue; // a mid-stream layout change; skip rather than garble
            }
            rs.process(&buf[skip * ch..frames * ch], &mut out);
            if !self.write(t, &out) {
                return Ok(());
            }
        }
        let track = match track {
            Some(t) => t,
            // Seeked past the end: an empty track that finishes at once.
            None if self.start > 0.0 => {
                let ch = params.channels.as_ref().map_or(2, |c| c.count());
                self.open(ch, duration)?
            }
            None => return Err("no audio decoded".into()),
        };
        self.end(&track);
        Ok(())
    }
}

/// Reads a WAV header up to the start of the sample data; returns the channel count.
fn read_wav_header(r: &mut impl Read) -> io::Result<usize> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
    let mut riff = [0u8; 12];
    r.read_exact(&mut riff)?;
    if !matches!(&riff[..4], b"RIFF" | b"RF64") || &riff[8..] != b"WAVE" {
        return Err(bad("not a WAV stream"));
    }
    let mut channels = None;
    loop {
        let mut head = [0u8; 8];
        r.read_exact(&mut head)?;
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as u64;
        match &head[..4] {
            b"fmt " => {
                let mut fmt = vec![0u8; size as usize];
                r.read_exact(&mut fmt)?;
                if fmt.len() < 16 || u16::from_le_bytes([fmt[14], fmt[15]]) != 32 {
                    return Err(bad("unexpected WAV sample format"));
                }
                channels = Some(u16::from_le_bytes([fmt[2], fmt[3]]) as usize);
                if size % 2 == 1 {
                    io::copy(&mut r.take(1), &mut io::sink())?;
                }
            }
            b"data" => return channels.ok_or_else(|| bad("WAV data before format")),
            _ => {
                io::copy(&mut r.take(size + size % 2), &mut io::sink())?;
            }
        }
    }
}

/// The container's duration according to ffprobe.
fn ffprobe_duration(ffmpeg: &str, path: &Path) -> Option<f64> {
    let probe = match ffmpeg.strip_suffix("ffmpeg") {
        Some(dir) => format!("{dir}ffprobe"),
        None => "ffprobe".into(),
    };
    let out = command(probe)
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(path)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let secs: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (secs.is_finite() && secs > 0.0).then_some(secs)
}

/// The default audio track's duration according to Symphonia's demuxer.
fn symphonia_duration(path: &Path) -> Option<f64> {
    let mss = MediaSourceStream::new(Box::new(File::open(path).ok()?), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let format = symphonia::default::get_probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default()).ok()?;
    track_duration(format.default_track(TrackType::Audio)?)
}

fn track_duration(track: &symphonia::core::formats::Track) -> Option<f64> {
    let frames = i64::try_from(track.num_frames?).ok()?;
    let time = track.time_base?.calc_time(symphonia::core::units::Timestamp::new(frames))?;
    Some(time.as_nanos() as f64 / 1e9).filter(|s| *s > 0.0)
}

/// Streaming linear-interpolation resampler for interleaved frames.
struct Resampler {
    channels: usize,
    /// Source frames per output frame.
    step: f64,
    /// Position of the next output frame between `last` (0) and the next input frame (1).
    t: f64,
    last: Vec<f32>,
    primed: bool,
}

impl Resampler {
    fn new(channels: usize, from: u32, to: u32) -> Self {
        Resampler { channels, step: from as f64 / to as f64, t: 0.0, last: vec![0.0; channels], primed: false }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if self.step == 1.0 {
            out.extend_from_slice(input);
            return;
        }
        for cur in input.chunks_exact(self.channels) {
            if !self.primed {
                self.last.copy_from_slice(cur);
                self.primed = true;
                continue;
            }
            while self.t < 1.0 {
                let t = self.t as f32;
                out.extend(self.last.iter().zip(cur).map(|(a, b)| a + (b - a) * t));
                self.t += self.step;
            }
            self.t -= 1.0;
            self.last.copy_from_slice(cur);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_matrices() {
        assert_eq!(mix_matrix(1), vec![[1.0, 1.0]]);
        assert_eq!(mix_matrix(2), vec![[1.0, 0.0], [0.0, 1.0]]);
        let m = mix_matrix(6);
        assert_eq!(m[3], [0.0, 0.0], "LFE is dropped");
        assert_eq!(m[2][0], m[2][1], "centre goes equally to both sides");
        assert!((m[4][0] / m[0][0] - FRAC_1_SQRT_2).abs() < 1e-6, "surround at -3 dB");
        for ch in [3, 6, 8, 12, 21] {
            let m = mix_matrix(ch);
            assert_eq!(m.len(), ch);
            for side in 0..2 {
                // Coherent full-scale input on every channel stays within ~+10 dB, which the
                // soft limiter then holds under 1.
                let sum: f32 = m.iter().map(|g| g[side]).sum();
                assert!(sum < 3.0, "{ch} ch side {side}: {sum}");
            }
        }
    }

    #[test]
    fn soft_clip_is_transparent_below_the_knee_and_bounded() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.8), -0.8);
        assert!(soft_clip(10.0) <= 1.0 && soft_clip(-10.0) >= -1.0);
        assert!(soft_clip(0.9) > 0.8 && soft_clip(0.9) < 0.9);
    }

    #[test]
    fn ring_keeps_whole_frames_and_wraps() {
        let ring = Ring::new(6);
        assert_eq!(ring.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0], 2), 6);
        ring.read.store(4, Release);
        assert_eq!(ring.push(&[9.0, 10.0, 11.0], 2), 2);
        let w = ring.write.load(Acquire);
        let got: Vec<f32> = (4..w).map(|i| f32::from_bits(ring.buf[i % 6].load(Relaxed))).collect();
        assert_eq!(got, vec![5.0, 6.0, 9.0, 10.0]);
    }

    #[test]
    fn resampler_converts_rate() {
        let mut rs = Resampler::new(1, 44_100, 48_000);
        let input: Vec<f32> = (0..44_100).map(|i| i as f32).collect();
        let mut out = Vec::new();
        rs.process(&input, &mut out);
        assert!((out.len() as i64 - 48_000).abs() <= 2, "{}", out.len());
        assert!(out.windows(2).all(|w| w[1] >= w[0]));
    }

    #[test]
    fn wav_header_gives_channel_count() {
        let mut wav = Vec::new();
        wav.extend(b"RIFF\0\0\0\0WAVE");
        wav.extend(b"LIST\x03\0\0\0abc\0");
        wav.extend(b"fmt \x10\0\0\0");
        wav.extend([3, 0, 21, 0]);
        wav.extend(48_000u32.to_le_bytes());
        wav.extend([0; 6]);
        wav.extend([32, 0]);
        wav.extend(b"data\xff\xff\xff\xff");
        assert_eq!(read_wav_header(&mut wav.as_slice()).unwrap(), 21);
    }
}
