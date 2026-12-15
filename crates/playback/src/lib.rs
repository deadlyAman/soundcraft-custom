//! Realtime playback through the system audio device (cpal: CoreAudio, WASAPI, ALSA/Pulse/
//! PipeWire via ALSA, JACK, WebAudio).
//!
//! The UI thread owns a [`Player`]; the audio callback owns the [`MixEngine`] and a snapshot of
//! the session (`Arc<Session>`) that the UI swaps whenever the document changes. Commands go to
//! the callback through a channel; position and meters come back through atomics and a
//! `try_lock`ed snapshot, so the callback never blocks. When no device is available the player
//! falls back to a silent clock thread so the transport, meters and automation still run.
//!
//! Surround: the device is opened with as many output channels as it offers, up to the width of
//! the session's main format. Main channels (SMPTE/WAV order) go to device channels in order; when
//! the device has fewer channels than the main mix, surround is folded down to stereo (ITU-R
//! BS.775). A mono device receives the average of the stereo channels, before output clipping.
//!
//! Plugins and threads: hosted third-party plugins (CLAP/VST3) are created, given their stored
//! state and prepared on the thread that calls [`Player::update_session`] (the UI thread), and
//! travel to the audio thread together with the session snapshot that needs them; the mix
//! engine adopts them (see `soundcraft_mix`'s crate docs). Instances the engine retires, and the
//! session snapshots the callback replaces, come back on return channels and are dropped on the UI
//! thread ([`Player::idle`]). Plugin editors are driven, and plugin states for saving read
//! ([`Player::capture_states`]), on the UI thread
//! through handles taken from each instance before it leaves ([`Player::open_editor`]).
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod devices;
pub mod record;

pub use devices::{AudioConfig, asio_available, asio_control_panel};

use soundcraft_dsp::{EditorHeaderAction, EditorHeaderState, EditorScale, Plugin, PluginEditor, PluginStateReader};
use soundcraft_mix::{MAX_CHANNELS, MixEngine, PreparedInstance, StripMeter, itu_stereo_fold, main_channels};
use soundcraft_model::{Session, TrackId};
use soundcraft_time::{Range, Samples};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};

const BLOCK: usize = 512;

/// Room for replaced snapshots on their way back; `update_session` empties it before each send.
const OLD_SESSIONS: usize = 16;

/// The realtime audio thread marker lives in the mix engine, which carries it into the strips it
/// renders on worker threads; the cpal callbacks here set it.
pub use soundcraft_mix::{mark_audio_thread, on_audio_thread};

/// Meter values for the UI.
#[derive(Debug, Clone, Default)]
pub struct MeterSnapshot {
    pub tracks: HashMap<TrackId, StripMeter>,
    pub main: StripMeter,
}

/// Plugin states read from the live instances: `(track, slot or INSTRUMENT_SLOT, state)`.
pub type PluginStates = Vec<(TrackId, usize, Vec<u8>)>;

/// A parameter edit made in a plugin's own editor: `(track, slot, param id, value)`.
pub type EditorEdit = (TrackId, usize, String, f32);

enum Cmd {
    /// A new snapshot plus the third-party instances it needs (created on the UI thread).
    Session(Arc<Session>, Vec<PreparedInstance>),
    /// More third-party instances for the current session, created in later UI frames
    /// ([`Player::continue_loading`]).
    Adopt(Vec<PreparedInstance>),
    /// Where the callback sends the snapshots it replaces (freeing one takes thousands of frees).
    OldSessions(SyncSender<Arc<Session>>),
    Input(Arc<record::InputRing>),
    /// The device runs at another rate than the one the engine was built for (ASIO's rate).
    #[cfg(all(windows, feature = "asio"))]
    DeviceRate(f64),
    Recording(bool),
    Play {
        from: Samples,
        end: Option<Samples>,
        looped: Option<Range>,
    },
    Stop,
    Locate(Samples),
    /// Hand every third-party instance back, with its slot (the device is being replaced).
    TakeInstances(Sender<Vec<PreparedInstance>>),
}

/// The live third-party plugins of a player and their UI-side handles, moved to the player that
/// replaces it (see [`Player::take_plugins`]): reopening the device then recreates nothing, and
/// the plugins keep settings changed since the session was last saved.
pub struct LivePlugins {
    instances: Vec<PreparedInstance>,
    shadow: HashMap<(TrackId, usize), (String, usize, bool)>,
    rate: f32,
    editors: HashMap<(TrackId, usize), Box<dyn PluginEditor>>,
    states: BTreeMap<(TrackId, usize), Box<dyn PluginStateReader>>,
    refused: HashSet<(TrackId, usize)>,
    latency: HashMap<(TrackId, usize), usize>,
    parked: HashMap<(TrackId, usize), Parked>,
}

/// The settings of a plugin released because its track or insert went inactive: plugin id, the
/// live state read as it was released, and the session's stored state at that moment (a stored
/// state changed since, by an undo or a pasted preset, wins over the parked one).
type Parked = (String, Vec<u8>, Option<Arc<str>>);

struct Shared {
    position: AtomicI64,
    playing: AtomicBool,
    /// Speed × 1000.
    speed: AtomicU32,
    meters: Mutex<MeterSnapshot>,
    /// A dropout report from the audio thread, logged by the UI thread (see [`Player::idle`]).
    report: Mutex<Option<String>>,
}

/// What stopped the audio output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputTrouble {
    /// A block panicked; the output stays silent.
    Bug,
    /// The device went away.
    Gone,
    /// The device stopped asking for audio while playing.
    Stalled,
    /// The driver asked to be reopened (a buffer size or sample-rate change, or a driver reset).
    /// The owner should open the device again with the same settings.
    Reset,
}

/// How the audio output is doing, for the UI.
#[derive(Default)]
struct Fault {
    /// A block panicked: output stays silent from then on.
    failed: AtomicBool,
    gone: AtomicBool,
    /// Blocks so far, to tell a device that stopped asking for audio.
    beats: std::sync::atomic::AtomicU64,
    /// The ASIO driver stopped calling back and the output was reopened for it.
    asio_stalled: AtomicBool,
    /// The UI has been told.
    reported: AtomicBool,
}

impl Fault {
    /// What stopped the output, once.
    fn trouble(&self, stalled: bool) -> Option<OutputTrouble> {
        let trouble = if self.failed.load(Ordering::Relaxed) {
            OutputTrouble::Bug
        } else if self.gone.load(Ordering::Relaxed) {
            OutputTrouble::Gone
        } else if stalled {
            OutputTrouble::Stalled
        } else {
            return None;
        };
        (!self.reported.swap(true, Ordering::Relaxed)).then_some(trouble)
    }
}

/// How long a playing output may go without a block before it counts as stalled.
#[cfg(not(target_arch = "wasm32"))]
const STALL: std::time::Duration = std::time::Duration::from_secs(2);

/// How long an open ASIO stream may go without a block, playing or not. Its driver calls back
/// continuously, so a silence this long means the driver stopped.
#[cfg(not(target_arch = "wasm32"))]
const ASIO_STALL: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether the output counts as stalled: the block count has been unchanged for `elapsed` (or
/// changed, which is never a stall). An ASIO stream is watched whether or not the transport plays;
/// any other output only while it plays.
#[cfg(not(target_arch = "wasm32"))]
fn stall_due(asio: bool, playing: bool, elapsed: std::time::Duration, beats_changed: bool) -> bool {
    if beats_changed {
        false
    } else if asio {
        elapsed >= ASIO_STALL
    } else {
        playing && elapsed >= STALL
    }
}

/// True once the block count `beats` has stood still long enough (see [`stall_due`]); `seen` is
/// the count last seen and since when.
#[cfg(not(target_arch = "wasm32"))]
fn stalled(seen: &mut Option<(u64, std::time::Instant)>, beats: u64, playing: bool, asio: bool) -> bool {
    // Not watched (a cpal output that is not playing) restarts the clock, so playing again is not
    // judged on the time spent stopped.
    let (since, beats_changed) = match *seen {
        Some((b, since)) if b == beats && (asio || playing) => (since, false),
        _ => (std::time::Instant::now(), true),
    };
    *seen = Some((beats, since));
    stall_due(asio, playing, since.elapsed(), beats_changed)
}

/// Fill one block with `fill`. If it panics, the block and every later one are silent and the
/// transport stops, rather than the panic taking the app down.
fn guarded_block(fault: &Fault, shared: &Shared, out: &mut [f32], fill: impl FnOnce(&mut [f32])) {
    fault.beats.fetch_add(1, Ordering::Relaxed);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fill(out)));
    if fault.failed.load(Ordering::Relaxed) || result.is_err() {
        // A panic in the mix callback used to die silently: the block went quiet, the watchdog
        // stopped the transport, and nothing in the log said why. Say what happened.
        if let Err(p) = result {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic".to_string());
            log::error!("audio callback panicked: {msg}");
        }
        fault.failed.store(true, Ordering::Relaxed);
        shared.playing.store(false, Ordering::Relaxed);
        out.fill(0.0);
    }
}

/// State owned by the audio callback.
struct AudioState {
    rx: Receiver<Cmd>,
    shared: Arc<Shared>,
    session: Arc<Session>,
    mix: MixEngine,
    pos: Samples,
    playing: bool,
    end: Option<Samples>,
    looped: Option<Range>,
    /// Rendered frames waiting to be consumed (planar, main channels) and the fractional read index.
    pending: Vec<Vec<f32>>,
    /// Stereo fold-down gains per main channel (used when the device has fewer channels).
    fold: [(f32, f32); MAX_CHANNELS],
    pending_len: usize,
    /// Frames of silence rendered while stopped (reset by playback, recording, sound or any session
    /// change): after a few seconds a stopped engine with nothing live stops rendering plugins.
    idle_frames: usize,
    read: f64,
    /// The last frame of the block before `pending`, per main channel. Resampling reads one
    /// frame behind: position `read` blends frame `read` and `read + 1` of `last` followed by
    /// `pending`, so a block's last frame blends into the next block's first, never into
    /// whatever is left in `pending` past the rendered frames (a step at every block: crackle
    /// when the session and device rates differ).
    last: [f32; MAX_CHANNELS],
    device_rate: f64,
    input: Option<Arc<record::InputRing>>,
    recording: bool,
    /// Retired plugin instances go back to the UI thread to be dropped there.
    garbage: Sender<Vec<Box<dyn Plugin>>>,
    old_sessions: Option<SyncSender<Arc<Session>>>,
    /// Something was rendered since the engine was last reset, so the next Play/Stop/Locate has
    /// plugin state to clear. Stop already resets, so a Play after it skips a second reset of
    /// every plugin in the first, tightest block.
    dirty: bool,
    /// Device frames of the fade-in at Play still to apply, and its length (0 = none).
    declick: usize,
    declick_len: usize,
    /// Callback timing since Play: blocks, blocks that took longer than the buffer lasts (each
    /// one is an audible dropout), the longest block in milliseconds.
    timing: (u32, u32, f32),
    /// Device frames since the timing window began, and when (s) and how long (ms) the first
    /// late blocks took, and when (s) plugins were handed over: to tell load spikes from
    /// steady-state ones in the dropout report.
    timed_frames: u64,
    late_at: [(f32, f32); 24],
    adopted_at: [f32; 8],
    adopted: usize,
}

/// The fade-in at Play, in ms: starting mid-waveform is a step from silence, a click. A locate
/// does not fade.
const DECLICK_MS: f64 = 2.0;

fn declick_frames(device_rate: f64) -> usize {
    (device_rate.max(0.0) * DECLICK_MS / 1000.0) as usize
}

fn new_engine(sr: f32) -> MixEngine {
    let mut m = MixEngine::new(sr, BLOCK);
    m.set_external_instances(true);
    m.set_external_param_sync(true);
    m.metronome = true;
    m
}

impl AudioState {
    fn new(rx: Receiver<Cmd>, shared: Arc<Shared>, session: Arc<Session>, device_rate: f64, garbage: Sender<Vec<Box<dyn Plugin>>>) -> Self {
        let sr = session.sample_rate.as_f64() as f32;
        let nch = main_channels(&session);
        AudioState {
            garbage,
            old_sessions: None,
            fold: fold_gains(&session),
            rx,
            shared,
            mix: new_engine(sr),
            session,
            pos: 0,
            playing: false,
            end: None,
            looped: None,
            pending: vec![vec![0.0; BLOCK]; nch],
            pending_len: 0,
            idle_frames: 0,
            read: 0.0,
            last: [0.0; MAX_CHANNELS],
            device_rate,
            input: None,
            recording: false,
            dirty: false,
            declick: 0,
            declick_len: declick_frames(device_rate),
            timing: (0, 0, 0.0),
            timed_frames: 0,
            late_at: [(0.0, 0.0); 24],
            adopted_at: [0.0; 8],
            adopted: 0,
        }
    }

    /// Clears plugin state, unless nothing was rendered since the last reset.
    fn reset_mix(&mut self) {
        if self.dirty {
            self.mix.reset();
            self.dirty = false;
        }
    }

    fn drain(&mut self) {
        let mut changed = false;
        while let Ok(c) = self.rx.try_recv() {
            match c {
                Cmd::Input(r) => self.input = Some(r),
                #[cfg(all(windows, feature = "asio"))]
                Cmd::DeviceRate(rate) => {
                    self.device_rate = rate;
                    self.declick_len = declick_frames(rate);
                }
                Cmd::Recording(r) => self.recording = r,
                Cmd::Session(s, instances) => {
                    changed = true;
                    self.idle_frames = 0;
                    if (s.sample_rate.as_f64() - self.session.sample_rate.as_f64()).abs() > 0.5 {
                        let mut old = std::mem::replace(&mut self.mix, new_engine(s.sample_rate.as_f64() as f32));
                        let _ = self.garbage.send(old.drain_plugins());
                    }
                    self.mix.adopt(instances);
                    self.mix.mark_params_changed();
                    self.note_adopted();
                    // The main format changed (a document edit, not steady state): resize.
                    let nch = main_channels(&s);
                    if self.pending.len() != nch {
                        self.pending = vec![vec![0.0; BLOCK]; nch];
                        self.pending_len = 0;
                        self.read = 0.0;
                    }
                    self.fold = fold_gains(&s);
                    let old = std::mem::replace(&mut self.session, s);
                    if let Some(tx) = &self.old_sessions {
                        let _ = tx.try_send(old);
                    }
                }
                Cmd::Adopt(instances) => {
                    self.idle_frames = 0;
                    changed = true;
                    self.mix.adopt(instances);
                    self.mix.mark_params_changed();
                    self.note_adopted();
                }
                Cmd::OldSessions(tx) => self.old_sessions = Some(tx),
                Cmd::Play { from, end, looped } => {
                    self.pos = from;
                    self.end = end;
                    self.looped = looped.filter(|r| r.len() > 64);
                    self.playing = true;
                    self.pending_len = 0;
                    self.read = 0.0;
                    self.last = [0.0; MAX_CHANNELS];
                    self.declick = self.declick_len;
                    self.reset_mix();
                }
                Cmd::Stop => {
                    let (blocks, late, worst) = std::mem::take(&mut self.timing);
                    let late_at = std::mem::take(&mut self.late_at);
                    let adopted_at = std::mem::take(&mut self.adopted_at);
                    let adopted = std::mem::take(&mut self.adopted);
                    let span = std::mem::take(&mut self.timed_frames) as f32 / self.device_rate.max(1.0) as f32;
                    let mut slow = self.mix.take_plugin_timing();
                    let phases = self.mix.take_phase_timing();
                    let strips = self.mix.take_strip_timing();
                    if late > 0 {
                        let total: f64 = slow.iter().map(|t| t.avg_us).sum();
                        let mut msg = format!(
                            "audio dropouts: {late} of {blocks} blocks took longer than the buffer (longest {worst:.1} ms); plugins {total:.0} us/block summed over {}; render phases avg/max us: tracks {:.0}/{:.0} (slowest track strip {:.0}/{:.0}), auxes {:.0}/{:.0}, master {:.0}/{:.0}",
                            slow.len(),
                            phases[0].0,
                            phases[0].1,
                            phases[3].0,
                            phases[3].1,
                            phases[1].0,
                            phases[1].1,
                            phases[2].0,
                            phases[2].1
                        );
                        msg.push_str(&format!("{}strips avg/max us:", char::from(10)));
                        for (t, avg, max) in strips.iter().take(16) {
                            let name = self.session.track(*t).map_or("?", |tr| tr.name.as_str());
                            msg.push_str(&format!(" {name} {avg:.0}/{max:.0},"));
                        }
                        let line = |msg: &mut String, t: &soundcraft_mix::PluginTiming, s: &Session| {
                            let name = s.track(t.track).map_or("?", |tr| tr.name.as_str());
                            msg.push_str(&format!("\n  {name} slot {}: {} avg {:.0} us, max {:.0} us", t.slot, t.plugin, t.avg_us, t.max_us));
                        };
                        msg.push_str(&format!("\n over {span:.1} s; late blocks (s: ms):"));
                        for (at, ms) in late_at.iter().take((late as usize).min(late_at.len())) {
                            msg.push_str(&format!(" {at:.2}: {ms:.1}"));
                        }
                        msg.push_str(&format!("\n plugins handed over {adopted} times, first at (s):"));
                        for at in adopted_at.iter().take(adopted.min(adopted_at.len())) {
                            msg.push_str(&format!(" {at:.2}"));
                        }
                        msg.push_str("\n longest calls:");
                        for t in slow.iter().take(6) {
                            line(&mut msg, t, &self.session);
                        }
                        slow.sort_by(|a, b| b.avg_us.total_cmp(&a.avg_us));
                        msg.push_str("\n most time on average:");
                        for t in slow.iter().take(20) {
                            line(&mut msg, t, &self.session);
                        }
                        if let Ok(mut r) = self.shared.report.try_lock() {
                            *r = Some(msg);
                        }
                    }
                    self.playing = false;
                    self.end = None;
                    self.looped = None;
                    self.reset_mix();
                }
                Cmd::Locate(at) => {
                    self.pos = at;
                    self.pending_len = 0;
                    self.read = 0.0;
                    self.reset_mix();
                }
                Cmd::TakeInstances(tx) => {
                    self.playing = false;
                    let _ = tx.send(self.mix.take_instances());
                }
            }
        }
        if changed {
            // Place adopted instances now (not only once playback starts), so editors see them;
            // `sync` creates no third-party plugins here.
            self.mix.ensure_synced(&self.session);
        }
        self.send_garbage();
        self.shared.playing.store(self.playing, Ordering::Relaxed);
    }

    fn send_garbage(&mut self) {
        let g = self.mix.take_retired();
        if !g.is_empty() {
            let _ = self.garbage.send(g);
        }
    }

    /// Render the next block at the session rate into `pending`.
    fn render_next(&mut self, quantum: usize) {
        let mut n = quantum.clamp(1, BLOCK);
        if let Some(l) = self.looped
            && self.pos >= l.end
        {
            self.pos = l.start;
        }
        if let Some(l) = self.looped {
            n = n.min(usize::try_from((l.end - self.pos).max(1)).unwrap_or(BLOCK));
        } else if let Some(e) = self.end {
            if self.pos >= e {
                self.playing = false;
                self.end = None;
                self.shared.playing.store(false, Ordering::Relaxed);
                n = 0;
            } else {
                n = n.min(usize::try_from(e - self.pos).unwrap_or(BLOCK));
            }
        }
        if n == 0 {
            for c in &mut self.pending {
                c.iter_mut().for_each(|x| *x = 0.0);
            }
            self.pending_len = BLOCK;
            return;
        }
        if let Some(ring) = &self.input {
            let ch = ring.channels.load(Ordering::Relaxed).max(1);
            if self.mix.input.len() != ch {
                self.mix.input = vec![vec![0.0; BLOCK]; ch];
            }
            ring.pop_into(&mut self.mix.input, n, self.session.sample_rate.hz());
        }
        if self.playing || self.recording {
            self.idle_frames = 0;
        } else if self.idle_frames >= self.session.sample_rate.hz() as usize * IDLE_TAIL_SECS
            && self.input.is_none()
            && !self.session.tracks.iter().any(|t| t.mixer.input_monitor || t.mixer.record_arm)
        {
            // Stopped and silent for seconds, nothing live: a big session's hundreds of plugins
            // would otherwise process silence every block (a busy audio thread, a stalled machine).
            // Hiss and self-oscillation are not silence, so they keep rendering.
            for c in &mut self.pending {
                c.iter_mut().for_each(|x| *x = 0.0);
            }
            self.pending_len = n;
            return;
        }
        self.mix.monitor_only = !self.playing;
        self.mix.recording = self.recording;
        self.mix.render(&self.session, self.pos, n, &mut self.pending);
        if !self.playing && !self.recording {
            let loud = self.pending.iter().any(|c| c.iter().take(n).any(|x| x.abs() > SILENCE));
            self.idle_frames = if loud { 0 } else { self.idle_frames.saturating_add(n) };
        }
        self.dirty = true;
        self.send_garbage();
        self.pending_len = n;
        if let Ok(mut m) = self.shared.meters.try_lock() {
            m.main.copy_from(&self.mix.main_meter);
            for (k, v) in &self.mix.meters {
                match m.tracks.get_mut(k) {
                    Some(d) => d.copy_from(v),
                    None => {
                        m.tracks.insert(*k, v.clone());
                    }
                }
            }
        }
        if self.playing {
            self.pos += n as i64;
            self.shared.position.store(self.pos, Ordering::Relaxed);
        }
    }

    /// Fill an interleaved device buffer.
    fn fill(&mut self, out: &mut [f32], channels: usize) {
        let started = std::time::Instant::now();
        self.drain();
        let channels = channels.max(1);
        // Stopped, an active insert keeps rendering: tape hiss, delay/reverb tails and
        // self-oscillating effects sound without playback.
        let live_fx = self.session.tracks.iter().any(|t| !t.inactive && t.mixer.inserts.iter().flatten().any(|i| i.active));
        let monitoring = live_fx || (self.input.is_some() && self.session.tracks.iter().any(|t| t.mixer.input_monitor || t.mixer.record_arm));
        if !self.playing && !monitoring {
            self.mix.flush_params(&self.session, self.pos);
            out.iter_mut().for_each(|x| *x = 0.0);
            if let Ok(mut m) = self.shared.meters.try_lock() {
                m.main = StripMeter::default();
                m.tracks.clear();
            }
            return;
        }
        let speed = f64::from(self.shared.speed.load(Ordering::Relaxed)) / 1000.0;
        let step = self.session.sample_rate.as_f64() / self.device_rate.max(1.0) * speed.clamp(0.1, 4.0);
        let callback_frames = out.len() / channels;
        let quantum = ((callback_frames as f64 * step).ceil() as usize).clamp(1, BLOCK);
        // Same rate, normal speed: each device frame is one rendered frame, nothing to blend.
        let resampling = step != 1.0;
        for frame in out.chunks_mut(channels) {
            while self.read >= self.pending_len as f64 {
                self.read -= self.pending_len as f64;
                if let Some(end) = self.pending_len.checked_sub(1) {
                    for (l, ch) in self.last.iter_mut().zip(&self.pending) {
                        *l = ch.get(end).copied().unwrap_or(0.0);
                    }
                }
                if !self.playing && !monitoring {
                    break;
                }
                self.render_next(quantum);
                if self.pending_len == 0 {
                    break;
                }
            }
            let i0 = self.read.floor() as usize;
            let fr = (self.read - i0 as f64) as f32;
            let sounding = self.playing || monitoring;
            let nch = self.pending.len();
            let sample = |c: usize| {
                let ch = self.pending.get(c);
                if !resampling {
                    return ch.and_then(|v| v.get(i0)).copied().unwrap_or(0.0);
                }
                let a = match i0.checked_sub(1) {
                    None => self.last.get(c).copied().unwrap_or(0.0),
                    Some(i) => ch.and_then(|v| v.get(i)).copied().unwrap_or(0.0),
                };
                let b = ch.and_then(|v| v.get(i0)).copied().unwrap_or(a);
                a + (b - a) * fr
            };
            if channels < nch {
                // Fold surround to stereo first; a mono device averages the two sides.
                let (mut l, mut r) = (0.0f32, 0.0f32);
                if sounding {
                    if nch == 2 {
                        (l, r) = (sample(0), sample(1));
                    } else {
                        for (c, (gl, gr)) in self.fold.iter().enumerate().take(nch) {
                            let v = sample(c);
                            l += v * gl;
                            r += v * gr;
                        }
                    }
                }
                for (c, o) in frame.iter_mut().enumerate() {
                    *o = match c {
                        0 if channels == 1 => {
                            let mono = (0.5 * l + 0.5 * r).clamp(-1.0, 1.0);
                            if mono.is_finite() { mono } else { 0.0 }
                        }
                        0 => l.clamp(-1.0, 1.0),
                        1 => r.clamp(-1.0, 1.0),
                        _ => 0.0,
                    };
                }
            } else {
                for (c, o) in frame.iter_mut().enumerate() {
                    *o = if c < nch.max(1) && sounding { sample(c).clamp(-1.0, 1.0) } else { 0.0 };
                }
            }
            if self.declick > 0 {
                // Linear from 0: the first frame after Play is silent, then full level.
                let g = (1.0 - self.declick as f32 / self.declick_len.max(1) as f32).max(0.0);
                frame.iter_mut().for_each(|o| *o *= g);
                self.declick -= 1;
            }
            self.read += step;
        }
        let took = started.elapsed().as_secs_f32() * 1000.0;
        let budget = callback_frames as f32 / self.device_rate.max(1.0) as f32 * 1000.0;
        if took > budget
            && let Some(slot) = self.late_at.get_mut(self.timing.1 as usize)
        {
            *slot = (self.timed_frames as f32 / self.device_rate.max(1.0) as f32, took);
        }
        self.timing.0 += 1;
        self.timing.1 += u32::from(took > budget);
        self.timing.2 = self.timing.2.max(took);
        self.timed_frames = self.timed_frames.saturating_add(callback_frames as u64);
    }

    /// Notes when plugins were handed over, for the dropout report.
    fn note_adopted(&mut self) {
        if let Some(t) = self.adopted_at.get_mut(self.adopted) {
            *t = self.timed_frames as f32 / self.device_rate.max(1.0) as f32;
        }
        self.adopted = self.adopted.saturating_add(1);
    }
}

/// Most sessions one device renders at once (room is reserved up front so adding never allocates
/// on the audio thread).
const MAX_SLOTS: usize = 16;

/// Frames of the largest block the device callback renders at once (the scratch buffers are sized
/// for it; longer device buffers are rendered in pieces).
const HUB_SCRATCH: usize = 8192;

/// One session's renderer inside the device callback.
struct Slot {
    id: u64,
    state: AudioState,
}

/// Slot changes for the device callback.
enum HubCmd {
    Add(Box<Slot>),
    Remove(u64),
}

/// What the device callback owns: every session slot, rendered one after another and summed.
/// Slots that are stopped and have no live effects render silence at almost no cost (see
/// [`AudioState::fill`]). With one slot the block goes straight into the device buffer.
struct Hub {
    slots: Vec<Slot>,
    ctl: Receiver<HubCmd>,
    /// Removed slots go back to the UI thread to be dropped there (they own plugins).
    retired: Sender<Box<Slot>>,
    scratch: Vec<f32>,
    fault: Arc<Fault>,
    /// Held by the [`Core`]; the silent clock thread ends when it is the only holder.
    token: Arc<()>,
}

/// The UI side of a [`Hub`].
struct HubLink {
    ctl: Sender<HubCmd>,
    retired: Receiver<Box<Slot>>,
    _token: Arc<()>,
}

impl Hub {
    /// A hub with `first` as its only slot; `scratch` is the largest block (in samples) a slot
    /// beyond the first renders at once.
    fn new(first: AudioState, fault: Arc<Fault>, scratch: usize) -> (Hub, HubLink) {
        let (ctl_tx, ctl) = channel();
        let (retired, retired_rx) = channel();
        let token = Arc::new(());
        let mut slots = Vec::with_capacity(MAX_SLOTS);
        slots.push(Slot { id: 0, state: first });
        let hub = Hub { slots, ctl, retired, scratch: vec![0.0; scratch.max(2)], fault, token: Arc::clone(&token) };
        (hub, HubLink { ctl: ctl_tx, retired: retired_rx, _token: token })
    }

    fn drain(&mut self) {
        while let Ok(c) = self.ctl.try_recv() {
            match c {
                HubCmd::Add(slot) => {
                    if self.slots.len() < MAX_SLOTS {
                        self.slots.push(*slot);
                    } else {
                        let _ = self.retired.send(slot);
                    }
                }
                HubCmd::Remove(id) => {
                    if let Some(i) = self.slots.iter().position(|s| s.id == id) {
                        let _ = self.retired.send(Box::new(self.slots.swap_remove(i)));
                    }
                }
            }
        }
    }

    /// Fill an interleaved device buffer with the sum of every slot.
    fn fill(&mut self, out: &mut [f32], channels: usize) {
        self.drain();
        if let [only] = self.slots.as_mut_slice() {
            guarded_block(&self.fault, &only.state.shared.clone(), out, |d| only.state.fill(d, channels));
            return;
        }
        let step = (self.scratch.len() / channels.max(1) * channels.max(1)).max(1);
        for chunk in out.chunks_mut(step) {
            let mut first = true;
            for slot in &mut self.slots {
                if first {
                    guarded_block(&self.fault, &slot.state.shared.clone(), chunk, |d| slot.state.fill(d, channels));
                    first = false;
                    continue;
                }
                let Some(tmp) = self.scratch.get_mut(..chunk.len()) else { continue };
                guarded_block(&self.fault, &slot.state.shared.clone(), tmp, |d| slot.state.fill(d, channels));
                for (o, x) in chunk.iter_mut().zip(tmp.iter()) {
                    *o = (*o + *x).clamp(-1.0, 1.0);
                }
            }
            if first {
                chunk.fill(0.0);
            }
        }
    }
}

/// The audio device, shared by every [`Player`] (one per open session) that plays through it. The
/// device closes when the last one is dropped.
struct Core {
    link: HubLink,
    next_id: std::sync::atomic::AtomicU64,
    #[cfg(not(target_arch = "wasm32"))]
    _stream: Option<cpal::Stream>,
    #[cfg(target_arch = "wasm32")]
    _stream: Option<cpal::Stream>,
    /// The native ASIO stream, when the output is an ASIO driver.
    #[cfg(all(windows, feature = "asio"))]
    asio: Option<soundcraft_asio::AsioStream>,
}

impl Core {
    fn drop_retired(&self) {
        self.link.retired.try_iter().for_each(drop);
    }
}

/// UI-thread bookkeeping of the third-party instances the audio thread holds.
struct Side {
    /// What was last created for each slot: (plugin id, channels, created ok).
    shadow: HashMap<(TrackId, usize), (String, usize, bool)>,
    /// A slot to create before the others on the next [`Side::prepare_within`].
    first: Option<(TrackId, usize)>,
    /// Session sample rate the instances were prepared for.
    rate: f32,
    /// Editor handles of the live instances.
    editors: HashMap<(TrackId, usize), Box<dyn PluginEditor>>,
    /// State readers of the live instances.
    states: BTreeMap<(TrackId, usize), Box<dyn PluginStateReader>>,
    /// Instances that refused their stored state: saves keep that state until the plugin's editor
    /// is opened.
    refused: HashSet<(TrackId, usize)>,
    /// Latency each live instance reported when it was created, in samples.
    latency: HashMap<(TrackId, usize), usize>,
    /// Settings of plugins released while their track or insert is inactive (see [`Parked`]).
    parked: HashMap<(TrackId, usize), Parked>,
    garbage: Receiver<Vec<Box<dyn Plugin>>>,
    old_sessions: Option<Receiver<Arc<Session>>>,
    /// The session whose plugins are still being created in batches, if not all exist yet.
    pending: Option<Arc<Session>>,
    /// Plugins of the session that exist / that it needs, and the one created last.
    loading: (usize, usize, String),
    /// The last session sent, for creating slots on demand once its batches are done.
    last: Option<Arc<Session>>,
}

/// Seconds of silence after which a stopped engine stops rendering plugins.
const IDLE_TAIL_SECS: usize = 5;
/// Peak below which rendered output counts as silence (about -100 dBFS).
const SILENCE: f32 = 1e-5;

/// How long one UI frame may spend creating plugins while a session loads.
pub const LOAD_BUDGET: std::time::Duration = std::time::Duration::from_millis(30);

/// Plugin loading progress for the UI: how many of the session's third-party plugins exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLoading {
    pub done: usize,
    pub total: usize,
    /// The plugin created last.
    pub last: String,
}

/// Drops a retired plugin instance, logging its name and how long that took.
fn release_logged(p: Box<dyn Plugin>) {
    let name = p.info().name.to_string();
    let at = std::time::Instant::now();
    drop(p);
    log::info!("plugin release {name} {} ms", at.elapsed().as_millis());
}

impl Side {
    fn new(rate: f32, garbage: Receiver<Vec<Box<dyn Plugin>>>) -> Side {
        Side {
            shadow: HashMap::new(),
            first: None,
            rate,
            editors: HashMap::new(),
            states: BTreeMap::new(),
            refused: HashSet::new(),
            latency: HashMap::new(),
            parked: HashMap::new(),
            garbage,
            old_sessions: None,
            pending: None,
            loading: (0, 0, String::new()),
            last: None,
        }
    }

    /// Drops retired instances (closing their editors first, inside the plugin's drop) and
    /// replaced session snapshots.
    fn collect_garbage(&mut self) {
        while let Ok(g) = self.garbage.try_recv() {
            for p in g {
                release_logged(p);
            }
        }
        if let Some(rx) = &self.old_sessions {
            rx.try_iter().for_each(drop);
        }
    }

    /// Forgets every slot, sends the audio thread an empty session and waits (up to 2 s) until it
    /// has handed every instance back, dropping them here. Returns (handed back, were live).
    fn release_all(&mut self, tx: &Sender<Cmd>) -> (usize, usize) {
        let started = std::time::Instant::now();
        self.pending = None;
        self.loading = (0, 0, String::new());
        self.parked.clear();
        let live = self.shadow.values().filter(|(_, _, made)| *made).count();
        let keys: Vec<(TrackId, usize)> = self.shadow.keys().copied().collect();
        for k in keys {
            self.forget(k);
        }
        let _ = tx.send(Cmd::Session(Arc::new(Session::default()), Vec::new()));
        // The audio thread retires the old instances on its next callback and sends them back:
        // wait for all of them, so none outlives this call.
        let mut gone = 0;
        let deadline = started + std::time::Duration::from_secs(2);
        while gone < live {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let Ok(g) = self.garbage.recv_timeout(left) else { break };
            gone += g.len();
            g.into_iter().for_each(release_logged);
        }
        self.collect_garbage();
        if live > 0 {
            log::info!("unloaded {gone} of {live} plugins in {} ms", started.elapsed().as_millis());
        }
        (gone, live)
    }

    fn return_old_sessions(&mut self, tx: &Sender<Cmd>) {
        let (otx, orx) = sync_channel(OLD_SESSIONS);
        self.old_sessions = Some(orx);
        let _ = tx.send(Cmd::OldSessions(otx));
    }

    fn forget(&mut self, key: (TrackId, usize)) {
        self.shadow.remove(&key);
        self.states.remove(&key);
        self.refused.remove(&key);
        self.latency.remove(&key);
        if let Some(mut e) = self.editors.remove(&key) {
            e.close();
        }
    }
}

/// The transport of one session, playing through the (shared) audio device.
pub struct Player {
    shared: Arc<Shared>,
    fault: Arc<Fault>,
    /// The block count last seen while playing, and since when.
    #[cfg(not(target_arch = "wasm32"))]
    watch: Mutex<Option<(u64, std::time::Instant)>>,
    tx: Sender<Cmd>,
    side: Mutex<Side>,
    /// The device, shared with the players of the other open sessions, and this player's slot in it.
    core: std::rc::Rc<Core>,
    slot: u64,
    /// The ASIO input that recorders attach to (`None` for cpal devices).
    input_tap: Option<Arc<record::InputTap>>,
    /// Frames a take is placed earlier by (see [`Player::record_offset`]).
    offset: u32,
    /// Input channels the ASIO stream passes to its recorders (0 otherwise).
    input_channels: usize,
    /// The driver's reset request has been reported.
    reset_reported: AtomicBool,
    pub device_name: String,
    pub device_rate: u32,
    /// Output channels the device was opened with (0 for the silent clock).
    pub device_channels: u16,
    /// The device buffer in frames when one was chosen (`None`: the device default).
    pub device_buffer: Option<u32>,
    /// Input and output latency in frames at the device rate, as the driver reports them (`None`
    /// for cpal devices and the silent clock).
    pub device_latency: Option<(u32, u32)>,
    /// True when no audio device could be opened (silent clock).
    pub silent: bool,
    /// Why the output is not the ASIO driver the user chose, when it fell back (shown in the status line).
    pub fallback_note: Option<String>,
}

/// Frames of device latency (input plus output, at the device's rate) at the session rate: how far
/// a take is placed earlier, so that an overdub lines up with what was already played.
pub fn record_offset_frames(input: u32, output: u32, device_rate: u32, session_rate: u32) -> u32 {
    if device_rate == 0 {
        return 0;
    }
    let frames = u64::from(input) + u64::from(output);
    let scaled = (frames * u64::from(session_rate) + u64::from(device_rate) / 2) / u64::from(device_rate);
    u32::try_from(scaled).unwrap_or(u32::MAX)
}

/// Where a take recorded from `start` goes once it is compensated by `offset` frames: earlier, but
/// never before the start of the session.
pub fn compensated_take_start(start: Samples, offset: u32) -> Samples {
    start.saturating_sub(i64::from(offset)).max(0)
}

impl Player {
    /// Open the default output device. Never fails: without a device it runs a silent clock.
    pub fn new(session: Arc<Session>) -> Player {
        Player::with_config(session, &AudioConfig::default())
    }

    /// Open the output device `cfg` chooses (system, device, rate, buffer size), falling back to the
    /// defaults for whatever is unavailable. Never fails: without a device it runs a silent clock.
    pub fn with_config(session: Arc<Session>, cfg: &AudioConfig) -> Player {
        Player::with_plugins(session, cfg, None)
    }

    /// [`Player::with_config`], taking over `plugins` from the player it replaces (when it is
    /// for the same session rate): only plugins it doesn't hold are created.
    pub fn with_plugins(session: Arc<Session>, cfg: &AudioConfig, plugins: Option<LivePlugins>) -> Player {
        // Start the mix's worker threads here, not in the first block of the first playback, as
        // realtime audio threads: the callback waits on them every block.
        #[cfg(all(windows, feature = "asio"))]
        soundcraft_mix::set_worker_start(soundcraft_asio::realtime_thread);
        soundcraft_mix::warm_up_workers();
        let mut note = None;
        let mut p = Player::open(Arc::clone(&session), cfg, &mut note);
        p.fallback_note = note;
        p.start_session(session, plugins);
        p
    }

    fn start_session(&self, session: Arc<Session>, plugins: Option<LivePlugins>) {
        self.side().return_old_sessions(&self.tx);
        let sr = session.sample_rate.as_f64() as f32;
        if let Some(plugins) = plugins.filter(|l| (l.rate - sr).abs() <= 0.5) {
            let instances = self.side().install(plugins);
            let _ = self.tx.send(Cmd::Session(Arc::clone(&session), instances));
        }
        // Hand the session's (remaining) third-party plugins over.
        self.update_session(session);
    }

    /// A player for another session on the same audio device: both play at once and are summed
    /// into the output. The device closes when the last player is dropped.
    pub fn sibling(&self, session: Arc<Session>) -> Player {
        self.sibling_with_plugins(session, None)
    }

    /// [`Player::sibling`], taking over `plugins` taken from a player of the same session.
    pub fn sibling_with_plugins(&self, session: Arc<Session>, plugins: Option<LivePlugins>) -> Player {
        self.core.drop_retired();
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let (gtx, grx) = channel();
        let id = self.core.next_id.fetch_add(1, Ordering::Relaxed);
        let state = AudioState::new(rx, Arc::clone(&shared), Arc::clone(&session), f64::from(self.device_rate), gtx);
        let _ = self.core.link.ctl.send(HubCmd::Add(Box::new(Slot { id, state })));
        let p = Player {
            shared,
            fault: Arc::clone(&self.fault),
            #[cfg(not(target_arch = "wasm32"))]
            watch: Mutex::new(None),
            tx,
            side: Mutex::new(Side::new(session.sample_rate.as_f64() as f32, grx)),
            core: std::rc::Rc::clone(&self.core),
            slot: id,
            input_tap: self.input_tap.clone(),
            offset: self.offset,
            input_channels: self.input_channels,
            reset_reported: AtomicBool::new(false),
            device_name: self.device_name.clone(),
            device_rate: self.device_rate,
            device_channels: self.device_channels,
            device_buffer: self.device_buffer,
            device_latency: self.device_latency,
            silent: self.silent,
            fallback_note: None,
        };
        p.start_session(session, plugins);
        p
    }

    /// Players sharing this player's device (this one included).
    pub fn device_sessions(&self) -> usize {
        std::rc::Rc::strong_count(&self.core)
    }

    /// Takes the live third-party plugins out of this player, for the one that replaces it
    /// ([`Player::with_plugins`]); this player then plays without them. `None` when the audio
    /// thread doesn't answer (a stalled device): the next player creates them anew. Close the
    /// editors first ([`Player::close_editors`]). UI thread.
    pub fn take_plugins(&self) -> Option<LivePlugins> {
        let (tx, rx) = channel();
        self.tx.send(Cmd::TakeInstances(tx)).ok()?;
        let instances = rx.recv_timeout(std::time::Duration::from_secs(2)).ok()?;
        let back: HashSet<(TrackId, usize)> = instances.iter().map(|i| (i.track, i.slot)).collect();
        let mut side = self.side();
        let mut p = LivePlugins {
            instances,
            shadow: std::mem::take(&mut side.shadow),
            rate: side.rate,
            editors: std::mem::take(&mut side.editors),
            states: std::mem::take(&mut side.states),
            refused: std::mem::take(&mut side.refused),
            latency: std::mem::take(&mut side.latency),
            parked: std::mem::take(&mut side.parked),
        };
        // A slot whose instance didn't come back is created anew by the next player; its handles
        // go with the old one.
        p.shadow.retain(|k, (_, _, made)| !*made || back.contains(k));
        p.editors.retain(|k, _| back.contains(k));
        p.states.retain(|k, _| back.contains(k));
        p.refused.retain(|k| back.contains(k));
        p.latency.retain(|k, _| back.contains(k));
        Some(p)
    }

    /// What stopped the audio output, once: a bug in the engine, or the device went away or
    /// stopped asking for audio while playing.
    pub fn trouble(&self) -> Option<OutputTrouble> {
        #[cfg(all(windows, feature = "asio"))]
        let reset = self.core.asio.as_ref().is_some_and(|s| s.reset_requested());
        #[cfg(not(all(windows, feature = "asio")))]
        let reset = false;
        #[cfg(all(windows, feature = "asio"))]
        if self.core.asio.as_ref().is_some_and(|s| s.failed()) {
            // A panic escaped the driver callback: the stream plays silence from now on.
            self.fault.failed.store(true, Ordering::Relaxed);
            self.shared.playing.store(false, Ordering::Relaxed);
        }
        if reset && !self.reset_reported.swap(true, Ordering::Relaxed) {
            return Some(OutputTrouble::Reset);
        }
        #[cfg(all(windows, feature = "asio"))]
        let asio = self.core.asio.is_some();
        #[cfg(not(all(windows, feature = "asio")))]
        let asio = false;
        #[cfg(not(target_arch = "wasm32"))]
        let stalled = {
            let playing = self.shared.playing.load(Ordering::Relaxed) && !self.silent;
            stalled(&mut self.watch.lock().unwrap_or_else(PoisonError::into_inner), self.fault.beats.load(Ordering::Relaxed), playing, asio)
        };
        #[cfg(target_arch = "wasm32")]
        let stalled = false;
        match self.fault.trouble(stalled) {
            // An ASIO driver that stopped calling back is reopened, like a driver that asked for it.
            Some(OutputTrouble::Stalled) if asio => {
                self.fault.asio_stalled.store(true, Ordering::Relaxed);
                Some(OutputTrouble::Reset)
            }
            other => other,
        }
    }

    /// True when the output was reset because its ASIO driver stopped calling back (see
    /// [`Player::trouble`]), so the UI can say so.
    pub fn driver_stopped(&self) -> bool {
        self.fault.asio_stalled.load(Ordering::Relaxed)
    }

    fn side(&self) -> std::sync::MutexGuard<'_, Side> {
        self.side.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn open(session: Arc<Session>, cfg: &AudioConfig, note: &mut Option<String>) -> Player {
        soundcraft_mix::set_serial_strips(cfg.serial_mixing);
        soundcraft_mix::set_smart_disable(!cfg.smart_disable_off);
        #[cfg(not(all(windows, feature = "asio")))]
        let _ = note;
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let want = session.sample_rate.hz();
        let want_ch = u16::try_from(main_channels(&session)).unwrap_or(2);
        let side_rate = session.sample_rate.as_f64() as f32;
        let new_side = |garbage: Receiver<Vec<Box<dyn Plugin>>>| Mutex::new(Side::new(side_rate, garbage));
        // An ASIO driver first; when it does not open, the audio system's own device (below).
        #[cfg(all(windows, feature = "asio"))]
        let fallback: AudioConfig;
        #[cfg(all(windows, feature = "asio"))]
        let cfg = match devices::asio_driver(cfg) {
            Some(driver) => match Player::open_asio(&driver, &session, cfg, &shared) {
                Ok(player) => return player,
                Err(e) => {
                    log::warn!("ASIO driver \"{driver}\" did not open ({e}); using the default audio system");
                    *note = Some(format!("ASIO driver “{driver}” did not open ({e}); using the default audio system instead."));
                    fallback = AudioConfig { system: Some(cpal::default_host().id().name().into()), ..cfg.clone() };
                    &fallback
                }
            },
            None => cfg,
        };
        match open_device(want, want_ch, cfg) {
            Ok((device, config, format, name)) => {
                // The chosen buffer size first; if the device refuses it, its default.
                let mut attempts = vec![config.clone()];
                if config.buffer_size != cpal::BufferSize::Default {
                    attempts.push(cpal::StreamConfig { buffer_size: cpal::BufferSize::Default, ..config });
                }
                let opened = first_started(
                    attempts,
                    |config: &cpal::StreamConfig| -> Result<Opened, cpal::BuildStreamError> {
                        let rate = config.sample_rate.0;
                        let channels = usize::from(config.channels);
                        let (tx, rx) = channel();
                        let (gtx, grx) = channel();
                        let state = AudioState::new(rx, Arc::clone(&shared), Arc::clone(&session), f64::from(rate), gtx);
                        let fault = Arc::new(Fault::default());
                        let (hub, link) = Hub::new(state, Arc::clone(&fault), HUB_SCRATCH * channels.max(1));
                        let stream = match format {
                            cpal::SampleFormat::I32 => build_output::<i32>(&device, config, hub, channels),
                            cpal::SampleFormat::I16 => build_output::<i16>(&device, config, hub, channels),
                            _ => build_output::<f32>(&device, config, hub, channels),
                        }?;
                        Ok(Opened { stream, tx, grx, fault, link })
                    },
                    |opened| start_stream(&opened.stream),
                );
                match opened {
                    Some((config, Opened { stream, tx, grx, fault, link })) => {
                        let rate = config.sample_rate.0;
                        let channels = usize::from(config.channels);
                        let buffer = match config.buffer_size {
                            cpal::BufferSize::Fixed(n) => Some(n),
                            cpal::BufferSize::Default => None,
                        };
                        log::info!(
                            "audio device: {name} @ {rate} Hz, {channels} ch, {format}, buffer {}",
                            buffer.map_or("default".to_string(), |n| n.to_string())
                        );
                        Player {
                            shared,
                            fault,
                            #[cfg(not(target_arch = "wasm32"))]
                            watch: Mutex::new(None),
                            tx,
                            side: new_side(grx),
                            core: std::rc::Rc::new(Core {
                                link,
                                next_id: 1.into(),
                                _stream: Some(stream),
                                #[cfg(all(windows, feature = "asio"))]
                                asio: None,
                            }),
                            slot: 0,
                            input_tap: None,
                            offset: 0,
                            input_channels: 0,
                            reset_reported: AtomicBool::new(false),
                            device_name: name,
                            device_rate: rate,
                            device_channels: config.channels,
                            device_buffer: buffer,
                            device_latency: None,
                            silent: false,
                            fallback_note: None,
                        }
                    }
                    None => {
                        log::warn!("no usable audio stream; using a silent clock");
                        let (tx, rx) = channel();
                        let (gtx, grx) = channel();
                        Player::silent_clock(shared, tx, rx, want, new_side(grx), gtx)
                    }
                }
            }
            Err(e) => {
                log::warn!("no audio output: {e}; using a silent clock");
                let (tx, rx) = channel();
                let (gtx, grx) = channel();
                Player::silent_clock_with(shared, tx, rx, Arc::clone(&session), new_side(grx), gtx)
            }
        }
    }

    fn silent_clock(
        shared: Arc<Shared>,
        tx: Sender<Cmd>,
        rx: Receiver<Cmd>,
        rate: u32,
        side: Mutex<Side>,
        gtx: Sender<Vec<Box<dyn Plugin>>>,
    ) -> Player {
        let s = Arc::new(Session::new("Untitled", soundcraft_time::SampleRate::new(rate).unwrap_or_default()));
        Player::silent_clock_with(shared, tx, rx, s, side, gtx)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn silent_clock_with(
        shared: Arc<Shared>,
        tx: Sender<Cmd>,
        rx: Receiver<Cmd>,
        session: Arc<Session>,
        side: Mutex<Side>,
        gtx: Sender<Vec<Box<dyn Plugin>>>,
    ) -> Player {
        let rate = session.sample_rate.hz();
        let state = AudioState::new(rx, Arc::clone(&shared), session, f64::from(rate), gtx);
        let fault = Arc::new(Fault::default());
        let (mut hub, link) = Hub::new(state, Arc::clone(&fault), 4096);
        let spawn = std::thread::Builder::new().name("soundcraft-clock".into()).spawn(move || {
            let mut buf = vec![0.0f32; 4096];
            let mut last = std::time::Instant::now();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(10));
                let now = std::time::Instant::now();
                let frames = ((now - last).as_secs_f64() * f64::from(rate)) as usize;
                last = now;
                let n = (frames * 2).min(buf.len());
                if let Some(b) = buf.get_mut(..n) {
                    hub.fill(b, 2);
                }
                if Arc::strong_count(&hub.token) <= 1 {
                    break;
                }
            }
        });
        if let Err(e) = spawn {
            log::warn!("clock thread failed: {e}");
        }
        Player {
            shared,
            fault,
            watch: Mutex::new(None),
            tx,
            side,
            core: std::rc::Rc::new(Core {
                link,
                next_id: 1.into(),
                _stream: None,
                #[cfg(all(windows, feature = "asio"))]
                asio: None,
            }),
            slot: 0,
            input_tap: None,
            offset: 0,
            input_channels: 0,
            reset_reported: AtomicBool::new(false),
            device_name: "No audio device (silent)".into(),
            device_rate: rate,
            device_channels: 0,
            device_buffer: None,
            device_latency: None,
            silent: true,
            fallback_note: None,
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn silent_clock_with(
        shared: Arc<Shared>,
        tx: Sender<Cmd>,
        _rx: Receiver<Cmd>,
        session: Arc<Session>,
        side: Mutex<Side>,
        _gtx: Sender<Vec<Box<dyn Plugin>>>,
    ) -> Player {
        Player {
            shared: Arc::clone(&shared),
            fault: Arc::default(),
            tx,
            side,
            core: std::rc::Rc::new(Core {
                link: Hub::new(AudioState::new(_rx, Arc::clone(&shared), Arc::clone(&session), 48_000.0, _gtx), Arc::new(Fault::default()), 2).1,
                next_id: 1.into(),
                _stream: None,
            }),
            slot: 0,
            input_tap: None,
            offset: 0,
            input_channels: 0,
            reset_reported: AtomicBool::new(false),
            device_name: "No audio device".into(),
            device_rate: session.sample_rate.hz(),
            device_channels: 0,
            device_buffer: None,
            device_latency: None,
            silent: true,
            fallback_note: None,
        }
    }

    /// Opens the ASIO driver `driver`. Its callback renders the mix on the driver's thread and feeds
    /// the driver's input to the [`record::InputTap`] that recorders attach to.
    #[cfg(all(windows, feature = "asio"))]
    fn open_asio(driver: &str, session: &Arc<Session>, cfg: &AudioConfig, shared: &Arc<Shared>) -> Result<Player, String> {
        let session_rate = session.sample_rate.hz();
        let asked_rate = cfg.sample_rate.unwrap_or(session_rate);
        let stream_cfg = soundcraft_asio::StreamConfig {
            driver: driver.to_owned(),
            sample_rate: Some(asked_rate),
            buffer_frames: cfg.buffer_size,
            max_outputs: main_channels(session).max(2),
            max_inputs: 64,
        };
        let (tx, rx) = channel();
        let (gtx, grx) = channel();
        let fault = Arc::new(Fault::default());
        let tap = Arc::new(record::InputTap::default());
        let state = AudioState::new(rx, Arc::clone(shared), Arc::clone(session), f64::from(asked_rate), gtx);
        let (hub, link) = Hub::new(state, Arc::clone(&fault), HUB_SCRATCH * 64);
        let callback = AsioCallback { hub, tap: Arc::clone(&tap) };
        let stream = soundcraft_asio::AsioStream::open(&stream_cfg, Box::new(callback)).map_err(|e| e.to_string())?;
        let rate = stream.sample_rate();
        if rate != asked_rate {
            log::info!("ASIO driver \"{driver}\" runs at {rate} Hz, not {asked_rate} Hz; the mix is resampled");
            let _ = tx.send(Cmd::DeviceRate(f64::from(rate)));
        }
        let buffer = stream.buffer_frames();
        let (input, output) = stream.latency();
        let offset = record_offset_frames(input, output, rate, session_rate);
        let (inputs, outputs) = (stream.input_channels(), stream.output_channels());
        tap.set_buffer_frames(buffer);
        log::info!(
            "audio device: {driver} (ASIO) @ {rate} Hz, {inputs} in / {outputs} out, buffer {buffer}, latency {input}/{output}; record offset {offset} samples"
        );
        Ok(Player {
            shared: Arc::clone(shared),
            fault,
            watch: Mutex::new(None),
            tx,
            side: Mutex::new(Side::new(session.sample_rate.as_f64() as f32, grx)),
            core: std::rc::Rc::new(Core { link, next_id: 1.into(), _stream: None, asio: Some(stream) }),
            slot: 0,
            input_tap: Some(tap),
            offset,
            input_channels: inputs,
            reset_reported: AtomicBool::new(false),
            device_name: driver.to_owned(),
            device_rate: rate,
            device_channels: u16::try_from(outputs).unwrap_or(u16::MAX),
            device_buffer: Some(buffer),
            device_latency: Some((input, output)),
            silent: false,
            fallback_note: None,
        })
    }

    /// The input the recorder attaches to, when the output is an ASIO driver: the tap, the driver's
    /// name, its input rate and its input channel count.
    pub fn input_tap(&self) -> Option<(Arc<record::InputTap>, String, u32, usize)> {
        let tap = self.input_tap.as_ref()?;
        if self.input_channels == 0 {
            return None;
        }
        Some((Arc::clone(tap), self.device_name.clone(), self.device_rate, self.input_channels))
    }

    /// The ASIO driver's input channel names for the opened inputs, in channel order (empty for
    /// cpal devices).
    pub fn input_names(&self) -> Vec<String> {
        #[cfg(all(windows, feature = "asio"))]
        {
            if let Some(s) = &self.core.asio {
                return s.caps().inputs.iter().take(s.input_channels()).cloned().collect();
            }
        }
        Vec::new()
    }

    /// How many frames (at the session rate) a take recorded now must be placed earlier by: the
    /// device's reported input plus output latency. Zero for cpal devices.
    pub fn record_offset(&self) -> u32 {
        self.offset
    }

    /// Opens the driver's own control panel (routing, buffer size, clock), for an ASIO device.
    pub fn control_panel(&self) -> Result<(), String> {
        #[cfg(all(windows, feature = "asio"))]
        {
            if let Some(s) = &self.core.asio {
                return s.control_panel().map_err(|e| e.to_string());
            }
        }
        Err("not an ASIO device".into())
    }

    /// Drops the live plugin instance of `(track, slot)`, so the next [`Player::update_session`]
    /// creates it again from the session (used when two inserts swap plugins).
    pub fn forget_instance(&self, track: TrackId, slot: usize) {
        self.side().forget((track, slot));
    }

    /// Releases every third-party plugin instance before a different session takes over, so
    /// the next session's plugins are created only once the old ones are gone: some plugin
    /// shells (Waves') crash when instances of two sessions are alive together. Waits briefly
    /// for the audio thread to hand them back. Call on the UI thread.
    pub fn release_all(&self) {
        self.side().release_all(&self.tx);
    }

    /// Sends a new session snapshot to the audio thread, with freshly created (state-restored,
    /// prepared) instances of any third-party plugin it newly needs. Call on the UI thread.
    ///
    /// Creating plugins is slow, so about [`LOAD_BUDGET`] worth is created per call; the rest
    /// follows from [`Player::continue_loading`], called each frame while
    /// [`Player::plugins_loading`] says so.
    pub fn update_session(&self, s: Arc<Session>) {
        self.update_session_for(s, LOAD_BUDGET);
    }

    /// [`Player::update_session`] with about `budget` of plugin creation now (at least one plugin).
    pub fn update_session_for(&self, s: Arc<Session>, budget: std::time::Duration) {
        let mut side = self.side();
        let (instances, more) = side.prepare_within(&s, Some(budget), &mut soundcraft_mix::create_instance);
        side.pending = more.then(|| Arc::clone(&s));
        side.last = Some(Arc::clone(&s));
        drop(side);
        let _ = self.tx.send(Cmd::Session(s, instances));
    }

    /// Creates the next batch of the session's plugins and hands it to the audio thread. UI thread.
    pub fn continue_loading(&self) {
        self.continue_loading_for(LOAD_BUDGET);
    }

    /// [`Player::continue_loading`] with about `budget` of plugin creation (at least one plugin):
    /// a longer one while a session is opening behind its progress window, where every frame's
    /// own work would otherwise outweigh the few plugins made per frame.
    pub fn continue_loading_for(&self, budget: std::time::Duration) {
        let mut side = self.side();
        let Some(s) = side.pending.take() else { return };
        let (instances, more) = side.prepare_within(&s, Some(budget), &mut soundcraft_mix::create_instance);
        side.pending = more.then_some(s);
        drop(side);
        if !instances.is_empty() {
            let _ = self.tx.send(Cmd::Adopt(instances));
        }
    }

    /// Creates the plugin of `(track, slot)` now if the last session still lacks it (its editor is
    /// about to open while the rest are still loading). UI thread.
    pub fn load_slot_now(&self, track: TrackId, slot: usize) {
        let s = {
            let mut side = self.side();
            if side.shadow.contains_key(&(track, slot)) {
                return;
            }
            let Some(s) = side.pending.clone().or_else(|| side.last.clone()) else { return };
            side.first = Some((track, slot));
            s
        };
        let mut side = self.side();
        let (instances, more) = side.prepare_within(&s, Some(std::time::Duration::ZERO), &mut soundcraft_mix::create_instance);
        side.pending = (more || side.pending.is_some()).then_some(s);
        drop(side);
        if !instances.is_empty() {
            let _ = self.tx.send(Cmd::Adopt(instances));
        }
    }

    /// Creates every plugin the last session still lacks, now (before playing or opening an editor).
    pub fn finish_loading(&self) {
        while self.side().pending.is_some() {
            self.continue_loading();
        }
    }

    /// How far the last session's plugins are created, while some are still missing.
    pub fn plugins_loading(&self) -> Option<PluginLoading> {
        let side = self.side();
        side.pending.as_ref()?;
        let (done, total, last) = side.loading.clone();
        Some(PluginLoading { done, total, last })
    }

    /// Reads the state of every live third-party plugin, for saving the session.
    pub fn capture_states(&self) -> PluginStates {
        self.side().capture_states()
    }

    /// Per-UI-frame housekeeping: drops retired instances and services plugin editors. Returns
    /// the parameter edits made in open editors since the last call.
    pub fn idle(&self) -> Vec<EditorEdit> {
        self.core.drop_retired();
        if let Ok(mut r) = self.shared.report.try_lock()
            && let Some(msg) = r.take()
        {
            log::warn!("{msg}");
        }
        let mut side = self.side();
        side.collect_garbage();
        let mut out = Vec::new();
        for (&(t, slot), e) in side.editors.iter_mut() {
            for (id, v) in e.idle() {
                out.push((t, slot, id, v));
            }
        }
        out
    }

    /// True when the plugin in this slot has its own editor.
    pub fn has_editor(&self, track: TrackId, slot: usize) -> bool {
        self.side().editors.contains_key(&(track, slot))
    }

    /// The latency the hosted plugin in this slot reported when it was created, in samples. None
    /// for a slot without a live hosted plugin. Main thread only.
    pub fn insert_latency(&self, track: TrackId, slot: usize) -> Option<usize> {
        self.side().latency.get(&(track, slot)).copied()
    }

    /// Opens the plugin's own editor window. Main thread only.
    pub fn open_editor(&self, track: TrackId, slot: usize) -> Result<(), String> {
        // A plugin still waiting its turn while the session loads is made now.
        self.load_slot_now(track, slot);
        self.side().open_editor((track, slot))
    }

    /// True when the plugin in this slot can draw its editor at another size. Main thread only.
    pub fn editor_native_scaling(&self, track: TrackId, slot: usize) -> bool {
        self.side().editors.get_mut(&(track, slot)).is_some_and(|e| e.native_scaling())
    }

    /// True when the plugin in this slot has a sidechain input. Main thread only.
    pub fn editor_has_sidechain(&self, track: TrackId, slot: usize) -> bool {
        self.side().editors.get_mut(&(track, slot)).is_some_and(|e| e.has_sidechain())
    }

    /// Sets the scale of the plugin's editor (applies live when it is open). Main thread only.
    /// An error says why the scale can't be used for this plugin.
    pub fn set_editor_scale(&self, track: TrackId, slot: usize, scale: EditorScale) -> Result<(), String> {
        match self.side().editors.get_mut(&(track, slot)) {
            Some(e) => e.set_scale(scale),
            None => Err("this plugin has no editor (or it is not loaded)".to_string()),
        }
    }

    pub fn close_editor(&self, track: TrackId, slot: usize) {
        if let Some(e) = self.side().editors.get_mut(&(track, slot)) {
            e.close();
        }
    }

    /// Closes every plugin editor window (main thread). Call before replacing the player: its
    /// instances may be dropped on the audio thread, where editor windows cannot be closed.
    pub fn close_editors(&self) {
        for e in self.side().editors.values_mut() {
            e.close();
        }
    }

    pub fn editor_open(&self, track: TrackId, slot: usize) -> bool {
        self.side().editors.get(&(track, slot)).is_some_and(|e| e.is_open())
    }

    pub fn any_editor_open(&self) -> bool {
        self.side().editors.values().any(|e| e.is_open())
    }

    /// Shows the host's header state (bypass, delta, scale) in the plugin's editor. Main thread only.
    pub fn set_editor_header(&self, track: TrackId, slot: usize, state: EditorHeaderState) {
        if let Some(e) = self.side().editors.get_mut(&(track, slot)) {
            e.set_header(state);
        }
    }

    /// Header actions (bypass, delta, scale) the user made in open editors since the last call.
    /// Main thread only.
    pub fn take_header_actions(&self) -> Vec<(TrackId, usize, EditorHeaderAction)> {
        let mut out = Vec::new();
        for (&(t, slot), e) in self.side().editors.iter_mut() {
            out.extend(e.take_header_actions().into_iter().map(|a| (t, slot, a)));
        }
        out
    }

    /// A player with no audio device (a silent clock), for tests.
    #[doc(hidden)]
    pub fn silent(session: Arc<Session>) -> Player {
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let side_rate = session.sample_rate.as_f64() as f32;
        let (tx, rx) = channel();
        let (gtx, grx) = channel();
        let p = Player::silent_clock_with(shared, tx, rx, session, Mutex::new(Side::new(side_rate, grx)), gtx);
        p.side().return_old_sessions(&p.tx);
        p
    }

    /// Hosts a fake editor in a slot, for tests.
    #[doc(hidden)]
    pub fn insert_test_editor(&self, track: TrackId, slot: usize, editor: Box<dyn PluginEditor>) {
        self.side().editors.insert((track, slot), editor);
    }

    /// Shows a parameter change made elsewhere in the plugin's open editor.
    pub fn editor_set_param(&self, track: TrackId, slot: usize, id: &str, value: f32) {
        if let Some(e) = self.side().editors.get_mut(&(track, slot)) {
            e.set_param(id, value);
        }
    }

    /// The plugin's own text for a parameter value when SoundCraft's format would be wrong for it
    /// (see `PluginEditor::value_text`). Main thread only.
    pub fn editor_value_text(&self, track: TrackId, slot: usize, id: &str, value: f32) -> Option<String> {
        self.side().editors.get_mut(&(track, slot))?.value_text(id, value)
    }

    /// Start playback at `from`, stopping at `end`, or looping `looped`.
    pub fn play(&self, from: Samples, end: Option<Samples>, looped: Option<Range>) {
        self.shared.position.store(from, Ordering::Relaxed);
        self.shared.playing.store(true, Ordering::Relaxed);
        let _ = self.tx.send(Cmd::Play { from, end, looped });
    }

    /// Feed live input (from a `record::Recorder`) into the mix for input monitoring.
    pub fn set_input(&self, ring: Arc<record::InputRing>) {
        let _ = self.tx.send(Cmd::Input(ring));
    }

    pub fn set_recording(&self, on: bool) {
        let _ = self.tx.send(Cmd::Recording(on));
    }

    pub fn stop(&self) {
        self.shared.playing.store(false, Ordering::Relaxed);
        let _ = self.tx.send(Cmd::Stop);
    }

    pub fn locate(&self, at: Samples) {
        self.shared.position.store(at, Ordering::Relaxed);
        let _ = self.tx.send(Cmd::Locate(at));
    }

    pub fn set_speed(&self, speed: f32) {
        let v = if speed.is_finite() { (speed.clamp(0.1, 4.0) * 1000.0) as u32 } else { 1000 };
        self.shared.speed.store(v, Ordering::Relaxed);
    }

    /// Playback rate last requested, 1.0 at full speed.
    pub fn speed(&self) -> f32 {
        self.shared.speed.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn position(&self) -> Samples {
        self.shared.position.load(Ordering::Relaxed)
    }

    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Relaxed)
    }

    pub fn meters(&self) -> MeterSnapshot {
        self.shared.meters.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Copy meters into reusable UI storage. Once track/channel counts are stable this performs
    /// no allocation, unlike cloning a new snapshot every video frame.
    pub fn copy_meters(&self, out: &mut MeterSnapshot) {
        let source = self.shared.meters.lock().unwrap_or_else(PoisonError::into_inner);
        copy_meter_snapshot(&source, out);
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // A dropout report of the last playback, not yet logged by `idle` (quitting).
        if let Ok(mut r) = self.shared.report.lock()
            && let Some(msg) = r.take()
        {
            log::warn!("{msg}");
        }
        let _ = self.core.link.ctl.send(HubCmd::Remove(self.slot));
        self.core.drop_retired();
    }
}

fn copy_meter_snapshot(source: &MeterSnapshot, out: &mut MeterSnapshot) {
    out.tracks.retain(|id, _| source.tracks.contains_key(id));
    for (id, meter) in &source.tracks {
        out.tracks.entry(*id).or_default().copy_from(meter);
    }
    out.main.copy_from(&source.main);
}

impl Side {
    /// Takes over another player's live plugins; returns the instances for the audio thread.
    fn install(&mut self, p: LivePlugins) -> Vec<PreparedInstance> {
        self.shadow = p.shadow;
        self.editors = p.editors;
        self.states = p.states;
        self.refused = p.refused;
        self.latency = p.latency;
        self.parked = p.parked;
        p.instances
    }

    /// Live states of every instance, plus the parked states of released (inactive) ones, so a
    /// save keeps settings changed before a track was made inactive.
    fn capture_states(&mut self) -> PluginStates {
        let mut out: PluginStates = self
            .states
            .iter_mut()
            .filter(|(k, _)| !self.refused.contains(*k))
            .filter_map(|(&(t, slot), r)| Some((t, slot, r.save_state()?)))
            .collect();
        out.extend(self.parked.iter().map(|(&(t, slot), (_, data, _))| (t, slot, data.clone())));
        out
    }

    fn open_editor(&mut self, key: (TrackId, usize)) -> Result<(), String> {
        let e = self.editors.get_mut(&key).ok_or_else(|| "this plugin has no editor (or it is not loaded)".to_string())?;
        e.open()?;
        self.refused.remove(&key);
        Ok(())
    }

    /// Creates the third-party instances `s` needs that the audio thread does not have yet.
    #[cfg(test)]
    fn prepare(&mut self, s: &Session) -> Vec<PreparedInstance> {
        self.prepare_within(s, None, &mut soundcraft_mix::create_instance).0
    }

    /// [`Side::prepare`], stopping once `budget` is spent (after at least one instance). The flag
    /// says that instances are still missing: call again for the next batch.
    fn prepare_within(
        &mut self,
        s: &Session,
        budget: Option<std::time::Duration>,
        create: &mut impl FnMut(&str, Option<&[u8]>, f32, usize, usize) -> Option<soundcraft_mix::NewInstance>,
    ) -> (Vec<PreparedInstance>, bool) {
        self.collect_garbage();
        let started = std::time::Instant::now();
        let sr = s.sample_rate.as_f64() as f32;
        if (sr - self.rate).abs() > 0.5 {
            // The audio thread rebuilds its engine: everything is created anew.
            let keys: Vec<(TrackId, usize)> = self.shadow.keys().copied().collect();
            for k in keys {
                self.forget(k);
            }
            self.rate = sr;
        }
        // States are decoded only for the instances made now: this runs every frame while a big
        // session's plugins load.
        let mut specs = soundcraft_mix::instance_slots(s);
        // Rare plugins are made before common ones: some (UAD) take longer with each live JUCE
        // plugin (Auto-Tune Pro) around, so 24 of them made after 200 cost 23 s instead of 0.3.
        let mut uses: HashMap<String, usize> = HashMap::new();
        for x in &specs {
            *uses.entry(x.id.clone()).or_default() += 1;
        }
        specs.sort_by_key(|x| uses[&x.id]);
        // A slot asked for now (its editor is opening) goes first.
        if let Some(i) = self.first.take().and_then(|k| specs.iter().position(|x| (x.track, x.slot) == k)) {
            let spec = specs.remove(i);
            specs.insert(0, spec);
        }
        let stale: Vec<(TrackId, usize)> = self.shadow.keys().filter(|k| !specs.iter().any(|x| (x.track, x.slot) == **k)).copied().collect();
        for k in stale {
            // Still in the session (inactive, not removed): keep its live settings for when it
            // comes back, since the instance and its memory go now.
            if let Some(ins) = slot_insert(s, k)
                && self.shadow.get(&k).is_some_and(|(id, _, made)| *made && *id == ins.plugin)
                && !self.refused.contains(&k)
                && let Some(data) = self.states.get_mut(&k).and_then(|r| r.save_state())
            {
                self.parked.insert(k, (ins.plugin.clone(), data, ins.state.clone()));
            }
            self.forget(k);
        }
        self.parked.retain(|k, (id, _, _)| slot_insert(s, *k).is_some_and(|ins| ins.plugin == *id));
        let total = specs.len();
        let mut out = Vec::new();
        let mut more = false;
        let mut last = String::new();
        for spec in specs {
            let key = (spec.track, spec.slot);
            if self.shadow.get(&key).is_some_and(|(id, ch, _)| *id == spec.id && *ch == spec.ch) {
                continue;
            }
            if !out.is_empty() && budget.is_some_and(|b| started.elapsed() >= b) {
                more = true;
                break;
            }
            self.forget(key);
            let began = std::time::Instant::now();
            let stored = slot_insert(s, key).and_then(|ins| ins.state.clone());
            let state = match self.parked.remove(&key) {
                Some((id, data, then)) if id == spec.id && then == stored => Some(data),
                _ => soundcraft_mix::slot_state(s, spec.track, spec.slot),
            };
            let made = create(&spec.id, state.as_deref(), sr, BLOCK, spec.ch);
            let track = s.tracks.iter().find(|t| t.id == spec.track).map_or("?", |t| t.name.as_str());
            let name = made.as_ref().map_or_else(|| spec.id.clone(), |m| m.plugin.info().name.to_string());
            log::info!(
                "plugin create {name} on {track} slot {} {} ms{}",
                spec.slot,
                began.elapsed().as_millis(),
                if made.is_some() { "" } else { " (failed)" }
            );
            last = name;
            self.shadow.insert(key, (spec.id.clone(), spec.ch, made.is_some()));
            if let Some(soundcraft_mix::NewInstance { mut plugin, refused_state }) = made {
                self.latency.insert(key, plugin.latency());
                if let Some(e) = plugin.editor() {
                    self.editors.insert(key, e);
                }
                if let Some(r) = plugin.state_reader() {
                    self.states.insert(key, r);
                }
                if refused_state {
                    self.refused.insert(key);
                }
                out.push(PreparedInstance { track: spec.track, slot: spec.slot, id: spec.id, ch: spec.ch, plugin });
            }
        }
        // Every spec has an entry once all are created (created or failed); until then count them.
        let done = if more { self.shadow.len().min(total) } else { total };
        if last.is_empty() {
            last = std::mem::take(&mut self.loading.2);
        }
        self.loading = (done, total, last);
        (out, more)
    }
}

/// The insert (or instrument) in a slot of a session.
fn slot_insert(s: &Session, (track, slot): (TrackId, usize)) -> Option<&soundcraft_model::Insert> {
    let t = s.track(track)?;
    if slot == soundcraft_mix::INSTRUMENT_SLOT { t.instrument.as_ref() } else { t.mixer.inserts.get(slot)?.as_ref() }
}

/// ITU stereo fold-down gains for each main channel of a session.
fn fold_gains(s: &Session) -> [(f32, f32); MAX_CHANNELS] {
    let mut g = [(0.0, 0.0); MAX_CHANNELS];
    let f = s.main_format();
    let sp = f.speakers();
    if sp.len() == f.channels() {
        for (o, x) in g.iter_mut().zip(sp.iter()) {
            *o = itu_stereo_fold(*x);
        }
    } else {
        // Ambisonics: W only, at -3 dB per side.
        g[0] = (std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2);
    }
    g
}

/// Start a freshly built output stream. `false` when the device refuses to start it, so the caller
/// treats it like a stream that failed to build and tries the next configuration.
fn start_stream(stream: &impl cpal::traits::StreamTrait) -> bool {
    match stream.play() {
        Ok(()) => true,
        Err(e) => {
            log::warn!("audio stream failed to start: {e}");
            false
        }
    }
}

/// A built output stream and the channels and fault flag its callback shares with the player.
struct Opened {
    stream: cpal::Stream,
    tx: Sender<Cmd>,
    grx: Receiver<Vec<Box<dyn Plugin>>>,
    fault: Arc<Fault>,
    link: HubLink,
}

/// Build and start the attempts in order; the first that builds and starts wins. A build error or
/// a stream that will not start is logged, and the next attempt is tried. `None` when none works.
fn first_started<A: std::fmt::Debug, S, E: std::fmt::Display>(
    attempts: impl IntoIterator<Item = A>,
    mut build: impl FnMut(&A) -> Result<S, E>,
    start: impl Fn(&S) -> bool,
) -> Option<(A, S)> {
    for attempt in attempts {
        match build(&attempt) {
            Ok(built) if start(&built) => return Some((attempt, built)),
            // `start` has already logged why the stream would not start.
            Ok(_) => {}
            Err(e) => log::warn!("cannot open audio stream ({attempt:?}): {e}"),
        }
    }
    None
}

/// The output stream: the mix renders f32 into a scratch buffer allocated here (so the callback
/// never allocates), converted to the device's sample type.
fn build_output<T>(device: &cpal::Device, config: &cpal::StreamConfig, mut hub: Hub, channels: usize) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    use cpal::traits::DeviceTrait;
    let frame = channels.max(1);
    let mut scratch = vec![0.0f32; HUB_SCRATCH * frame];
    let chunk = scratch.len();
    let gone = Arc::clone(&hub.fault);
    device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            mark_audio_thread();
            for out in data.chunks_mut(chunk) {
                let Some(s) = scratch.get_mut(..out.len()) else { return };
                hub.fill(s, channels);
                for (o, x) in out.iter_mut().zip(s.iter()) {
                    *o = T::from_sample(*x);
                }
            }
        },
        // cpal may call this on the audio thread (on ALSA in a loop while the device stays
        // broken): marked, so the logger hands the record off instead of writing it.
        move |e: cpal::StreamError| {
            mark_audio_thread();
            if matches!(e, cpal::StreamError::DeviceNotAvailable) {
                gone.gone.store(true, Ordering::Relaxed);
            }
            log::warn!("audio stream error: {e}");
        },
        None,
    )
}

/// Open the output device `cfg` chooses (else the default) at the chosen rate (else the session
/// rate) if possible, in the best sample format it offers (f32, else 32- or 16-bit integers),
/// with as many channels as it offers up to `want_ch` (at least stereo when available), and the
/// chosen buffer size when the device allows it.
fn open_device(want_rate: u32, want_ch: u16, cfg: &AudioConfig) -> Result<(cpal::Device, cpal::StreamConfig, cpal::SampleFormat, String), String> {
    use cpal::traits::DeviceTrait;
    let host = devices::host(cfg);
    let device = devices::device(&host, cfg.output.as_deref(), true).ok_or_else(|| "no output device".to_string())?;
    #[allow(deprecated)]
    let name = device.name().unwrap_or_else(|_| "Audio device".into());
    // Prefer a config at the chosen (else session) rate; else the device default (we resample).
    let want_ch = want_ch.max(2);
    let rates: Vec<u32> = cfg.sample_rate.into_iter().chain(Some(want_rate)).collect();
    let mut chosen: Option<(cpal::StreamConfig, cpal::SupportedBufferSize, cpal::SampleFormat)> = None;
    // Better: a preferred format first, then more channels.
    let better = |c: &cpal::SupportedStreamConfigRange, x: &(cpal::StreamConfig, cpal::SupportedBufferSize, cpal::SampleFormat)| {
        let (rc, rx) = (devices::format_rank(c.sample_format()).unwrap_or(usize::MAX), devices::format_rank(x.2).unwrap_or(usize::MAX));
        rc < rx || (rc == rx && c.channels() > x.0.channels)
    };
    if let Ok(configs) = device.supported_output_configs() {
        let configs: Vec<cpal::SupportedStreamConfigRange> = configs.collect();
        for rate in rates {
            for c in &configs {
                if devices::format_rank(c.sample_format()).is_some()
                    && c.min_sample_rate().0 <= rate
                    && c.max_sample_rate().0 >= rate
                    && c.channels() >= 2
                    && c.channels() <= want_ch
                    && chosen.as_ref().is_none_or(|x| better(c, x))
                {
                    chosen = Some((c.with_sample_rate(cpal::SampleRate(rate)).config(), *c.buffer_size(), c.sample_format()));
                }
            }
            if chosen.is_some() {
                break;
            }
        }
    }
    let (config, format) = match chosen {
        Some((mut c, buffers, format)) => {
            c.buffer_size = devices::buffer_size(cfg.buffer_size, &buffers);
            (c, format)
        }
        None => {
            let d = device.default_output_config().map_err(|e| e.to_string())?;
            if devices::format_rank(d.sample_format()).is_none() {
                return Err(format!("unsupported device sample format {:?}", d.sample_format()));
            }
            let buffers = *d.buffer_size();
            let format = d.sample_format();
            let mut c = d.config();
            c.buffer_size = devices::buffer_size(cfg.buffer_size, &buffers);
            (c, format)
        }
    };
    Ok((device, config, format, name))
}

/// The ASIO duplex callback: the driver's input goes to the recorder tap, and the mix renders into
/// its output. It runs on the driver's thread, so it only `try_lock`s and never allocates.
#[cfg(all(windows, feature = "asio"))]
struct AsioCallback {
    hub: Hub,
    tap: Arc<record::InputTap>,
}

#[cfg(all(windows, feature = "asio"))]
impl soundcraft_asio::Callback for AsioCallback {
    fn process(&mut self, input: &[f32], output: &mut [f32], frames: usize) {
        mark_audio_thread();
        self.tap.feed(input);
        // The driver hands over `frames` frames of `channels` interleaved samples each.
        let channels = output.len().checked_div(frames).unwrap_or(1).max(1);
        self.hub.fill(output, channels);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream that builds; `starts` says whether the device lets it play (it can refuse after a
    /// reconnect).
    struct Fake {
        starts: bool,
    }

    impl cpal::traits::StreamTrait for Fake {
        fn play(&self) -> Result<(), cpal::PlayStreamError> {
            if self.starts { Ok(()) } else { Err(cpal::PlayStreamError::DeviceNotAvailable) }
        }
        fn pause(&self) -> Result<(), cpal::PauseStreamError> {
            Ok(())
        }
    }

    #[test]
    fn a_stream_that_will_not_start_is_reported_as_failed() {
        assert!(!start_stream(&Fake { starts: false }));
        assert!(start_stream(&Fake { starts: true }));
    }

    #[test]
    fn the_first_config_that_starts_wins_and_later_ones_are_not_tried() {
        let mut tried = Vec::new();
        let won = first_started(
            [1u32, 2, 3],
            |&n| {
                tried.push(n);
                Ok::<_, String>(Fake { starts: n != 1 })
            },
            start_stream,
        );
        assert_eq!(won.map(|(n, _)| n), Some(2));
        assert_eq!(tried, vec![1, 2]);
    }

    #[test]
    fn a_config_that_fails_to_build_falls_through_to_the_next() {
        let won =
            first_started([1u32, 2], |&n| if n == 1 { Err("no such buffer size".to_string()) } else { Ok(Fake { starts: true }) }, start_stream);
        assert_eq!(won.map(|(n, _)| n), Some(2));
    }

    #[test]
    fn no_config_that_starts_yields_none_so_the_caller_falls_back_to_a_silent_clock() {
        let mut tried = 0;
        let won = first_started(
            [1u32, 2],
            |_| {
                tried += 1;
                Ok::<_, String>(Fake { starts: false })
            },
            start_stream,
        );
        assert!(won.is_none());
        assert_eq!(tried, 2);
    }

    #[test]
    fn reusable_meter_snapshot_updates_and_drops_stale_tracks() {
        let keep = TrackId(1);
        let stale = TrackId(2);
        let mut source = MeterSnapshot::default();
        source.tracks.insert(keep, StripMeter { peak: [0.5, 0.25], peaks: vec![0.5, 0.25], gain_reduction_db: 3.0, ..StripMeter::default() });
        source.main.peaks = vec![0.75, 0.5];
        let mut out = MeterSnapshot::default();
        out.tracks.insert(stale, StripMeter::default());
        copy_meter_snapshot(&source, &mut out);
        assert_eq!(out.tracks.len(), 1);
        assert_eq!(out.tracks[&keep], source.tracks[&keep]);
        assert_eq!(out.main, source.main);
    }

    #[test]
    fn a_block_that_panics_goes_silent_and_is_reported_once() {
        let shared = Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(true),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        };
        let fault = Fault::default();
        let mut out = [0.5f32; 8];
        guarded_block(&fault, &shared, &mut out, |o| o.fill(0.25));
        assert_eq!((out, fault.trouble(false)), ([0.25; 8], None));
        guarded_block(&fault, &shared, &mut out, |_| std::panic::panic_any("a bug in the mix"));
        guarded_block(&fault, &shared, &mut out, |o| o.fill(0.25));
        assert_eq!(out, [0.0; 8]);
        assert!(!shared.playing.load(Ordering::Relaxed));
        assert_eq!((fault.trouble(false), fault.trouble(false)), (Some(OutputTrouble::Bug), None));
        assert_eq!(fault.beats.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn an_asio_stream_is_stalled_after_a_second_without_blocks_even_when_not_playing() {
        use std::time::{Duration, Instant};
        let (millis, secs) = (Duration::from_millis, Duration::from_secs);
        // ASIO: one second without a block is a stall, playing or stopped.
        assert!(stall_due(true, false, secs(1), false));
        assert!(stall_due(true, true, secs(1), false));
        assert!(!stall_due(true, false, millis(999), false), "not yet a second");
        assert!(!stall_due(true, true, secs(5), true), "blocks changed");
        // cpal: two seconds without a block, and only while playing.
        assert!(stall_due(false, true, secs(2), false));
        assert!(!stall_due(false, true, millis(1500), false));
        assert!(!stall_due(false, false, secs(5), false), "stopped, so nothing to ask for");
        assert!(!stall_due(false, true, secs(5), true), "blocks changed");
        // The watch: an ASIO output unchanged for 5 s is stalled even when stopped.
        let aged = |t: Duration| Some((3, Instant::now().checked_sub(t).unwrap_or_else(Instant::now)));
        assert!(stalled(&mut aged(secs(5)), 3, false, true));
        // A stopped cpal output is not judged, and its clock restarts (so playing again is fresh).
        let mut seen = aged(secs(5));
        assert!(!stalled(&mut seen, 3, false, false));
        assert!(seen.is_some_and(|(_, since)| since.elapsed() < secs(1)), "the clock restarted");
    }

    #[test]
    fn a_lost_or_stalled_device_is_reported_once() {
        let ago = |seen: &mut Option<(u64, std::time::Instant)>| {
            if let Some(s) = seen {
                s.1 = std::time::Instant::now().checked_sub(STALL).unwrap();
            }
        };
        let mut seen = None;
        assert!(!stalled(&mut seen, 5, true, false));
        ago(&mut seen);
        assert!(stalled(&mut seen, 5, true, false));
        assert!(!stalled(&mut seen, 6, true, false), "it asked again");
        ago(&mut seen);
        assert!(!stalled(&mut seen, 6, false, false), "stopped, so nothing to ask for");
        assert_eq!(Fault::default().trouble(true), Some(OutputTrouble::Stalled));
        let fault = Fault::default();
        fault.gone.store(true, Ordering::Relaxed);
        assert_eq!((fault.trouble(false), fault.trouble(true)), (Some(OutputTrouble::Gone), None));
    }

    #[test]
    fn audio_state_plays_and_stops_at_end() {
        let s = Arc::new(soundcraft_model::Session::default());
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let mut st = AudioState::new(rx, Arc::clone(&shared), s, 48_000.0, channel().0);
        tx.send(Cmd::Play { from: 0, end: Some(1000), looped: None }).unwrap();
        let mut out = vec![0.0f32; 4096];
        st.fill(&mut out, 2);
        assert!(shared.position.load(Ordering::Relaxed) >= 1000);
        assert!(!shared.playing.load(Ordering::Relaxed));
    }

    #[test]
    fn short_device_callbacks_render_short_mix_blocks() {
        let s = Arc::new(soundcraft_model::Session::default());
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let mut st = AudioState::new(rx, Arc::clone(&shared), s, 48_000.0, channel().0);
        tx.send(Cmd::Play { from: 0, end: None, looped: None }).unwrap();
        let mut out = vec![0.0f32; 2 * 64];
        st.fill(&mut out, 2);
        assert_eq!(shared.position.load(Ordering::Relaxed), 64);
    }

    fn audio_output_state(format: soundcraft_model::ChannelFormat, channels: Vec<Vec<f32>>) -> AudioState {
        use soundcraft_model::{Clip, SourceAudio, SourceId, TrackKind};
        let mut s = Session::default();
        s.edit.click = false;
        s.outputs[0].format = format;
        let t = s.add_track(TrackKind::Audio, format, None);
        let frames = channels[0].len();
        s.pool.insert(SourceId(5), Arc::new(SourceAudio::new(soundcraft_audio_io::AudioBuffer { sample_rate: 48_000, channels })));
        let id = s.new_clip_id();
        s.track_mut(t).unwrap().playlist_mut().unwrap().clips.push(Clip::audio(id, "output", SourceId(5), 0, 0, frames as i64));
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let mut st = AudioState::new(rx, shared, Arc::new(s), 48_000.0, channel().0);
        // These tests compare exact levels from the first frame: no start fade.
        st.declick_len = 0;
        tx.send(Cmd::Play { from: 0, end: None, looped: None }).unwrap();
        st
    }

    #[test]
    fn a_hub_sums_its_slots_and_drops_removed_ones_on_the_ui_side() {
        use soundcraft_model::ChannelFormat;
        let level = 0.3 * soundcraft_dsp::db_to_gain(-3.0);
        let mut a = audio_output_state(ChannelFormat::Mono, vec![vec![0.3; 48_000]]);
        a.declick_len = 0;
        let b_state = audio_output_state(ChannelFormat::Mono, vec![vec![0.3; 48_000]]);
        let (mut hub, link) = Hub::new(a, Arc::new(Fault::default()), 256);
        let mut out = [0.0f32; 64];
        hub.fill(&mut out, 1);
        assert!(out.iter().all(|x| (x - level).abs() < 1e-5), "one slot passes straight through");
        let mut b = b_state;
        b.declick_len = 0;
        link.ctl.send(HubCmd::Add(Box::new(Slot { id: 7, state: b }))).unwrap();
        // Longer than the scratch: rendered in pieces.
        let mut out = [0.0f32; 600];
        hub.fill(&mut out, 1);
        assert_eq!(hub.slots.len(), 2);
        assert!(out.iter().all(|x| (x - 2.0 * level).abs() < 1e-5), "two slots add: {:?}", &out[..4]);
        link.ctl.send(HubCmd::Remove(7)).unwrap();
        hub.fill(&mut out, 1);
        assert!(out.iter().all(|x| (x - level).abs() < 1e-5), "back to one");
        assert_eq!(link.retired.try_iter().count(), 1, "the removed slot comes back to be dropped here");
    }

    #[test]
    fn sibling_players_share_one_device_and_play_independently() {
        let s = Arc::new(Session::default());
        let a = Player::silent(Arc::clone(&s));
        let b = a.sibling(Arc::clone(&s));
        assert_eq!(a.device_sessions(), 2);
        a.play(0, None, None);
        assert!(a.is_playing() && !b.is_playing());
        drop(a);
        assert_eq!(b.device_sessions(), 1);
        b.play(0, None, None);
        assert!(b.is_playing());
    }

    #[test]
    fn a_44k_session_on_a_48k_device_resamples_without_steps_at_block_edges() {
        use soundcraft_model::ChannelFormat;
        // 1 kHz sine at 44.1 kHz: between two 48 kHz frames it moves at most 2*pi*1000/48000.
        let sine: Vec<f32> = (0..44_100).map(|i| (std::f32::consts::TAU * 1000.0 * i as f32 / 44_100.0).sin() * 0.5).collect();
        let mut st = audio_output_state(ChannelFormat::Mono, vec![sine]);
        let mut s = (*st.session).clone();
        s.sample_rate = soundcraft_time::SampleRate::new(44_100).unwrap();
        st.session = Arc::new(s);
        // Odd-sized callbacks, like an ASIO buffer, so blocks end at varying points.
        let mut heard = Vec::new();
        let mut out = [0.0f32; 37];
        for _ in 0..200 {
            st.fill(&mut out, 1);
            heard.extend_from_slice(&out);
        }
        let limit = 0.5 * std::f32::consts::TAU * 1000.0 / 48_000.0 * 1.05;
        // Skip the first frames (silence before the sine starts at the clip's own level).
        let worst = heard.windows(2).skip(200).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        assert!(worst > 0.0, "it plays");
        assert!(worst <= limit, "a step of {worst} (smooth sine moves at most {limit})");
    }

    #[test]
    fn playback_fades_in_over_a_few_ms_from_play_but_not_from_a_locate() {
        use soundcraft_model::ChannelFormat;
        let mut st = audio_output_state(ChannelFormat::Mono, vec![vec![0.8; 48_000]]);
        st.declick_len = declick_frames(48_000.0);
        let len = st.declick_len;
        assert_eq!(len, 96, "2 ms at 48 kHz");
        let level = 0.8 * soundcraft_dsp::db_to_gain(-3.0);
        // 48-frame callbacks, like a small ASIO buffer.
        let mut heard = Vec::new();
        let mut out = [0.0f32; 48];
        for _ in 0..4 {
            st.fill(&mut out, 1);
            heard.extend_from_slice(&out);
        }
        assert_eq!(heard[0], 0.0, "starts from silence");
        assert!(heard.windows(2).take(len).all(|w| w[1] >= w[0]), "rises monotonically");
        assert!((heard[len / 2] - level * 0.5).abs() < 1e-3, "halfway at half level: {}", heard[len / 2]);
        assert!(heard[len..].iter().all(|x| (x - level).abs() < 1e-6), "full level after the fade");
        let (tx, rx) = channel();
        st.rx = rx;
        tx.send(Cmd::Locate(1000)).unwrap();
        st.fill(&mut out, 1);
        assert!(out.iter().all(|x| (x - level).abs() < 1e-6), "a locate does not fade: {out:?}");
    }

    #[test]
    fn play_after_stop_does_not_reset_the_plugins_a_second_time() {
        let s = Arc::new(soundcraft_model::Session::default());
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let mut st = AudioState::new(rx, shared, s, 48_000.0, channel().0);
        let mut out = vec![0.0f32; 2 * 64];
        st.fill(&mut out, 2);
        assert!(!st.dirty, "nothing rendered while stopped");
        tx.send(Cmd::Play { from: 0, end: None, looped: None }).unwrap();
        st.fill(&mut out, 2);
        assert!(st.dirty, "playing renders");
        tx.send(Cmd::Stop).unwrap();
        st.fill(&mut out, 2);
        assert!(!st.dirty, "Stop reset the engine");
        tx.send(Cmd::Play { from: 0, end: None, looped: None }).unwrap();
        st.drain();
        assert!(!st.dirty, "so Play has nothing left to reset");
    }

    #[test]
    fn mono_device_averages_stereo_before_clipping() {
        use soundcraft_model::ChannelFormat;
        // Right only, left only, identical, opposite polarity, and levels that must be averaged
        // before clipping either side to the device's range.
        let left = [0.0, 0.8, 0.8, 0.8, 2.0, -2.0, 2.0];
        let right = [0.8, 0.0, 0.8, -0.8, -0.5, 0.5, 2.0];
        let expected = [0.4, 0.4, 0.8, 0.0, 0.75, -0.75, 1.0];
        for callback in [1, 37, 512] {
            let channels = [left, right].map(|pattern| (0..2048).map(|i| pattern[i % pattern.len()]).collect());
            let mut st = audio_output_state(ChannelFormat::Stereo, channels.into());
            let mut out = vec![0.0; callback];
            for block in 0..3 {
                st.fill(&mut out, 1);
                for (i, actual) in out.iter().enumerate() {
                    let at = block * callback + i;
                    assert!((actual - expected[at % expected.len()]).abs() < 1e-6, "callback {callback}, sample {at}: {actual}");
                }
            }
        }
    }

    #[test]
    fn mono_device_preserves_centered_mono_level_and_includes_surround_right_channels() {
        use soundcraft_model::ChannelFormat;
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let mut mono = audio_output_state(ChannelFormat::Mono, vec![vec![0.8; 512]]);
        let mut out = [0.0; 128];
        mono.fill(&mut out, 1);
        let centered = 0.8 * soundcraft_dsp::db_to_gain(-3.0);
        assert!(out.iter().all(|x| (*x - centered).abs() < 1e-6), "a centered mono track keeps its rendered level under the -3 dB pan law");

        // Independently exercise each SMPTE 5.1 channel: L, R, C, LFE, Ls, Rs.
        let channels = (0..6).map(|c| (0..512).map(|i| if i % 6 == c { 0.8 } else { 0.0 }).collect()).collect();
        let mut surround = audio_output_state(ChannelFormat::Surround51, channels);
        surround.fill(&mut out, 1);
        let expected = [0.4, 0.4, 0.8 * h, 0.0, 0.4 * h, 0.4 * h];
        for (i, actual) in out.iter().enumerate() {
            assert!((actual - expected[i % expected.len()]).abs() < 1e-6, "surround sample {i}: {actual}");
        }
    }

    #[test]
    fn mono_device_contains_overflow_from_opposite_surround_sides() {
        use soundcraft_model::ChannelFormat;
        let channels = [f32::MAX, -f32::MAX, 0.0, 0.0, f32::MAX, -f32::MAX].map(|v| vec![v; 128]);
        let mut st = audio_output_state(ChannelFormat::Surround51, channels.into());
        let mut out = [0.5; 128];
        st.fill(&mut out, 1);
        assert!(out.iter().all(|x| *x == 0.0), "overflow in the stereo fold-down must not send NaN to a mono device");
    }

    #[test]
    fn surround_main_maps_to_device_channels_or_folds_down() {
        use soundcraft_model::{ChannelFormat, Clip, SourceAudio, SourceId, TrackKind};
        let mut s = soundcraft_model::Session::default();
        s.outputs[0].format = ChannelFormat::Surround51;
        let t = s.add_track(TrackKind::Audio, ChannelFormat::Surround51, None);
        let chans: Vec<Vec<f32>> = (0..6).map(|c| vec![0.1 * (c + 1) as f32; 48_000]).collect();
        s.pool.insert(SourceId(5), Arc::new(SourceAudio::new(soundcraft_audio_io::AudioBuffer { sample_rate: 48_000, channels: chans })));
        let id = s.new_clip_id();
        s.track_mut(t).unwrap().playlist_mut().unwrap().clips.push(Clip::audio(id, "x", SourceId(5), 0, 0, 48_000));
        let s = Arc::new(s);
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let mut st = AudioState::new(rx, Arc::clone(&shared), Arc::clone(&s), 48_000.0, channel().0);
        tx.send(Cmd::Play { from: 0, end: None, looped: None }).unwrap();
        // An 8-channel device: channels in order, the rest silent.
        let mut out = vec![0.0f32; 8 * 256];
        st.fill(&mut out, 8);
        let f = &out[8 * 100..8 * 101];
        for c in 0..6 {
            assert!((f[c] - 0.1 * (c + 1) as f32).abs() < 1e-5, "{f:?}");
        }
        assert!(f[6] == 0.0 && f[7] == 0.0);
        // A stereo device: ITU fold-down.
        let mut out = vec![0.0f32; 2 * 256];
        st.fill(&mut out, 2);
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let l = (0.1 + h * 0.3 + h * 0.5f32).min(1.0);
        assert!((out[200] - l).abs() < 1e-4, "{} vs {l}", out[200]);
        assert_eq!(shared.meters.lock().unwrap().main.peaks.len(), 6);
    }

    #[test]
    fn instances_arrive_with_the_session_and_leave_through_the_return_channel() {
        use soundcraft_model::{ChannelFormat, Insert, TrackKind};
        let mut s = soundcraft_model::Session::default();
        let t = s.add_track(TrackKind::Audio, ChannelFormat::Stereo, None);
        s.track_mut(t).unwrap().mixer.inserts[1] = Some(Insert::new("clap:test.fake"));
        let s = Arc::new(s);
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let (gtx, grx) = channel();
        let mut st = AudioState::new(rx, Arc::clone(&shared), Arc::new(soundcraft_model::Session::default()), 48_000.0, gtx);
        let plugin = soundcraft_dsp::create("gain").unwrap();
        tx.send(Cmd::Session(Arc::clone(&s), vec![PreparedInstance { track: t, slot: 1, id: "clap:test.fake".into(), ch: 2, plugin }])).unwrap();
        let mut out = vec![0.0f32; 256];
        st.fill(&mut out, 2);
        assert!(grx.try_recv().is_err(), "nothing retired yet");
        // A session without the insert retires the instance to the return channel.
        tx.send(Cmd::Session(Arc::new(soundcraft_model::Session::default()), Vec::new())).unwrap();
        st.fill(&mut out, 2);
        assert_eq!(grx.try_recv().unwrap().len(), 1);
        // A sample-rate change rebuilds the engine without dropping plugins on this thread.
        tx.send(Cmd::Session(
            Arc::clone(&s),
            vec![PreparedInstance { track: t, slot: 1, id: "clap:test.fake".into(), ch: 2, plugin: soundcraft_dsp::create("gain").unwrap() }],
        ))
        .unwrap();
        st.fill(&mut out, 2);
        let mut s44 = (*s).clone();
        s44.sample_rate = soundcraft_time::SampleRate::new(44_100).unwrap();
        tx.send(Cmd::Session(Arc::new(s44), Vec::new())).unwrap();
        st.fill(&mut out, 2);
        assert_eq!(grx.try_recv().unwrap().len(), 1);
    }

    /// A session with `n` audio tracks, each with a (fake) CLAP plugin in insert slot 1.
    fn session_with_plugins(n: usize) -> Arc<soundcraft_model::Session> {
        use soundcraft_model::{ChannelFormat, Insert, TrackKind};
        let mut s = soundcraft_model::Session::default();
        for _ in 0..n {
            let t = s.add_track(TrackKind::Audio, ChannelFormat::Stereo, None);
            if let Some(t) = s.track_mut(t) {
                t.mixer.inserts[1] = Some(Insert::new("clap:test.fake"));
            }
        }
        Arc::new(s)
    }

    fn fake_instance(made: &mut usize) -> Option<soundcraft_mix::NewInstance> {
        *made += 1;
        Some(soundcraft_mix::NewInstance { plugin: soundcraft_dsp::create("gain")?, refused_state: false })
    }

    #[test]
    fn budgeted_prepare_delivers_every_instance_across_calls() {
        let (_gtx, grx) = channel();
        let mut side = Side::new(48_000.0, grx);
        let s = session_with_plugins(5);
        let mut made = 0;
        let mut create = |_: &str, _: Option<&[u8]>, _: f32, _: usize, _: usize| fake_instance(&mut made);
        // A zero budget still makes progress: one instance per call.
        let mut slots = Vec::new();
        let mut calls = 0;
        loop {
            let (got, more) = side.prepare_within(&s, Some(std::time::Duration::ZERO), &mut create);
            calls += 1;
            assert!(got.len() <= 1, "one instance per call under a zero budget");
            slots.extend(got.iter().map(|i| (i.track, i.slot)));
            let progress = side.loading.clone();
            if !more {
                assert_eq!((progress.0, progress.1), (5, 5));
                break;
            }
            assert_eq!(progress.1, 5);
            assert!(progress.0 < 5 && calls < 10);
        }
        assert_eq!(calls, 5);
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), 5, "every slot got exactly one instance");
        // Nothing is created twice once it exists.
        let (again, more) = side.prepare_within(&s, Some(std::time::Duration::ZERO), &mut create);
        assert!(again.is_empty() && !more);
        assert_eq!(made, 5);
    }

    #[test]
    fn unbudgeted_prepare_creates_everything_at_once() {
        let (_gtx, grx) = channel();
        let mut side = Side::new(48_000.0, grx);
        let s = session_with_plugins(4);
        let mut made = 0;
        let mut create = |_: &str, _: Option<&[u8]>, _: f32, _: usize, _: usize| fake_instance(&mut made);
        let (got, more) = side.prepare_within(&s, None, &mut create);
        assert_eq!((got.len(), more), (4, false));
    }

    #[test]
    fn old_instances_are_all_released_before_the_next_session_creates_any() {
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let (gtx, grx) = channel();
        let mut st = AudioState::new(rx, Arc::clone(&shared), Arc::new(soundcraft_model::Session::default()), 48_000.0, gtx);
        let mut side = Side::new(48_000.0, grx);
        let a = session_with_plugins(3);
        let mut made = 0;
        let mut create = |_: &str, _: Option<&[u8]>, _: f32, _: usize, _: usize| fake_instance(&mut made);
        let (first, _) = side.prepare_within(&a, None, &mut create);
        tx.send(Cmd::Session(Arc::clone(&a), first)).unwrap();
        let mut out = vec![0.0f32; 256];
        st.fill(&mut out, 2);
        // The "audio thread" keeps asking for blocks while the UI side unloads.
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let audio = std::thread::spawn(move || {
            let mut out = vec![0.0f32; 256];
            while !stop2.load(Ordering::Relaxed) {
                st.fill(&mut out, 2);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        let (gone, live) = side.release_all(&tx);
        stop.store(true, Ordering::Relaxed);
        assert!(audio.join().is_ok());
        assert_eq!((gone, live), (3, 3), "all of session A's instances were handed back and dropped before B is prepared");
        assert!(side.shadow.is_empty());
        let (second, _) = side.prepare_within(&session_with_plugins(2), None, &mut create);
        assert_eq!(second.len(), 2);
        assert_eq!(made, 5);
    }

    #[test]
    fn instances_handed_back_for_a_new_device_leave_with_their_slots() {
        use soundcraft_model::{ChannelFormat, Insert, TrackKind};
        let mut s = soundcraft_model::Session::default();
        let t = s.add_track(TrackKind::Audio, ChannelFormat::Stereo, None);
        s.track_mut(t).unwrap().mixer.inserts[1] = Some(Insert::new("clap:test.fake"));
        let s = Arc::new(s);
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let (gtx, grx) = channel();
        let mut st = AudioState::new(rx, Arc::clone(&shared), Arc::new(soundcraft_model::Session::default()), 48_000.0, gtx);
        let plugin = soundcraft_dsp::create("gain").unwrap();
        tx.send(Cmd::Session(Arc::clone(&s), vec![PreparedInstance { track: t, slot: 1, id: "clap:test.fake".into(), ch: 2, plugin }])).unwrap();
        let mut out = vec![0.0f32; 256];
        tx.send(Cmd::Play { from: 0, end: None, looped: None }).unwrap();
        st.fill(&mut out, 2);
        // Placed and playing; the handover takes it out of its slot and stops.
        let (itx, irx) = channel();
        tx.send(Cmd::TakeInstances(itx)).unwrap();
        st.fill(&mut out, 2);
        let back = irx.try_recv().unwrap();
        assert_eq!(back.iter().map(|i| (i.track, i.slot, i.id.as_str(), i.ch)).collect::<Vec<_>>(), vec![(t, 1, "clap:test.fake", 2)]);
        assert!(!st.playing);
        assert!(grx.try_recv().is_err(), "nothing retired: it was handed over, not dropped");
        // Another engine adopts it as is.
        let (tx2, rx2) = channel();
        let mut st2 = AudioState::new(rx2, shared, Arc::new(soundcraft_model::Session::default()), 44_100.0, channel().0);
        tx2.send(Cmd::Session(s, back)).unwrap();
        st2.fill(&mut out, 2);
        let (itx, irx) = channel();
        tx2.send(Cmd::TakeInstances(itx)).unwrap();
        st2.fill(&mut out, 2);
        assert_eq!(irx.try_recv().unwrap().len(), 1, "the new engine held it");
    }

    #[test]
    fn record_offset_is_the_device_latency_at_the_session_rate() {
        // Same rate: input plus output frames, as they are.
        assert_eq!(record_offset_frames(128, 128, 48_000, 48_000), 256);
        // 44.1 kHz device under a 48 kHz session: 256 frames become 278.6, rounded to 279.
        assert_eq!(record_offset_frames(128, 128, 44_100, 48_000), 279);
        // Nothing reported (cpal, or an unknown rate): no compensation.
        assert_eq!(record_offset_frames(0, 0, 48_000, 48_000), 0);
        assert_eq!(record_offset_frames(128, 128, 0, 48_000), 0);
    }

    #[test]
    fn a_compensated_take_starts_earlier_but_never_before_zero() {
        assert_eq!(compensated_take_start(10_000, 256), 9_744);
        assert_eq!(compensated_take_start(100, 256), 0, "clamped to the start of the session");
        assert_eq!(compensated_take_start(5_000, 0), 5_000, "no offset, no change");
    }

    /// Swapping two inserts that hold the same third-party plugin: both slots must be dropped, so
    /// the next update recreates both instances in their new places.
    #[test]
    fn forgetting_both_slots_of_a_swap_recreates_both_instances() {
        use soundcraft_model::{ChannelFormat, Insert, TrackKind};
        let mut side = Side::new(48_000.0, channel().1);
        let mut s = soundcraft_model::Session::default();
        let t = s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
        s.track_mut(t).unwrap().mixer.inserts[0] = Some(Insert::new("clap:does.not.exist"));
        s.track_mut(t).unwrap().mixer.inserts[1] = Some(Insert::new("clap:does.not.exist"));
        side.prepare(&s);
        assert_eq!(side.shadow.len(), 2);
        side.forget((t, 0));
        side.forget((t, 1));
        assert!(side.shadow.is_empty(), "both live instances are dropped");
        side.prepare(&s);
        assert!(side.shadow.contains_key(&(t, 0)) && side.shadow.contains_key(&(t, 1)), "and created again");
    }

    #[test]
    fn plugin_states_are_read_without_the_audio_thread() {
        let mut side = Side::new(48_000.0, channel().1);
        let (a, b) = (TrackId(1), TrackId(2));
        side.states.insert((b, 0), Box::new(|| Some(b"b0".to_vec())));
        side.states.insert((a, soundcraft_mix::INSTRUMENT_SLOT), Box::new(|| Some(b"synth".to_vec())));
        side.states.insert((a, 3), Box::new(|| Some(b"a3".to_vec())));
        side.states.insert((a, 4), Box::new(|| None));
        let want = vec![(a, 3, b"a3".to_vec()), (a, soundcraft_mix::INSTRUMENT_SLOT, b"synth".to_vec()), (b, 0, b"b0".to_vec())];
        assert_eq!(side.capture_states(), want);
        side.forget((a, 3));
        assert_eq!(side.capture_states(), want[1..]);
    }

    struct Window;

    impl PluginEditor for Window {
        fn open(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn close(&mut self) {}
        fn is_open(&self) -> bool {
            false
        }
        fn idle(&mut self) -> Vec<(String, f32)> {
            Vec::new()
        }
    }

    struct Header {
        seen: Arc<Mutex<Vec<EditorHeaderState>>>,
        queued: Vec<EditorHeaderAction>,
    }

    impl PluginEditor for Header {
        fn open(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn close(&mut self) {}
        fn is_open(&self) -> bool {
            true
        }
        fn idle(&mut self) -> Vec<(String, f32)> {
            Vec::new()
        }
        fn set_header(&mut self, state: EditorHeaderState) {
            self.seen.lock().unwrap().push(state);
        }
        fn take_header_actions(&mut self) -> Vec<EditorHeaderAction> {
            std::mem::take(&mut self.queued)
        }
    }

    #[test]
    fn header_state_and_actions_pass_through_the_player() {
        let p = Player::silent(Arc::new(Session::default()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (a, b) = (TrackId(1), TrackId(2));
        p.insert_test_editor(
            a,
            3,
            Box::new(Header { seen: Arc::clone(&seen), queued: vec![EditorHeaderAction::SetBypass(true), EditorHeaderAction::SetDelta(true)] }),
        );
        p.insert_test_editor(b, 0, Box::new(Header { seen: Arc::clone(&seen), queued: vec![EditorHeaderAction::SetScale(EditorScale::default())] }));
        let state = EditorHeaderState { bypass: true, ..EditorHeaderState::default() };
        p.set_editor_header(a, 3, state.clone());
        p.set_editor_header(a, 9, state.clone()); // no editor: ignored
        assert_eq!(*seen.lock().unwrap(), vec![state]);
        let mut got = p.take_header_actions();
        got.sort_by_key(|(t, s, _)| (t.0, *s));
        assert_eq!(
            got,
            vec![
                (a, 3, EditorHeaderAction::SetBypass(true)),
                (a, 3, EditorHeaderAction::SetDelta(true)),
                (b, 0, EditorHeaderAction::SetScale(EditorScale::default())),
            ]
        );
        assert!(p.take_header_actions().is_empty(), "drained");
    }

    #[test]
    fn a_refused_state_is_kept_until_the_editor_opens() {
        let mut side = Side::new(48_000.0, channel().1);
        let k = (TrackId(1), 0);
        side.states.insert(k, Box::new(|| Some(b"defaults".to_vec())));
        side.editors.insert(k, Box::new(Window));
        side.refused.insert(k);
        assert!(side.capture_states().is_empty());
        side.open_editor(k).unwrap();
        assert_eq!(side.capture_states(), vec![(TrackId(1), 0, b"defaults".to_vec())]);
    }

    #[test]
    fn side_creates_each_missing_instance_once() {
        use soundcraft_model::{ChannelFormat, Insert, TrackKind};
        let mut side = Side::new(48_000.0, channel().1);
        let mut s = soundcraft_model::Session::default();
        let t = s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
        s.track_mut(t).unwrap().mixer.inserts[0] = Some(Insert::new("clap:does.not.exist"));
        s.track_mut(t).unwrap().mixer.inserts[1] = Some(Insert::new("gain"));
        assert!(side.prepare(&s).is_empty(), "the plugin is not installed; built-ins stay with the engine");
        // Plugins on a mono track run in stereo.
        assert_eq!(side.shadow.get(&(t, 0)), Some(&("clap:does.not.exist".to_string(), 2, false)));
        assert!(side.prepare(&s).is_empty());
        assert_eq!(side.shadow.len(), 1, "failures are remembered, not retried every update");
        s.track_mut(t).unwrap().mixer.inserts[0] = None;
        side.prepare(&s);
        assert!(side.shadow.is_empty());
    }

    #[test]
    fn replaced_sessions_are_freed_on_the_ui_thread() {
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let (gtx, grx) = channel();
        let mut st = AudioState::new(rx, shared, Arc::new(soundcraft_model::Session::default()), 48_000.0, gtx);
        let mut side = Side::new(48_000.0, grx);
        side.return_old_sessions(&tx);
        let mut out = vec![0.0f32; 256];
        let mut watched = Vec::new();
        for _ in 0..3 * OLD_SESSIONS {
            let s = Arc::new(soundcraft_model::Session::default());
            watched.push(Arc::downgrade(&s));
            side.collect_garbage();
            tx.send(Cmd::Session(s, Vec::new())).unwrap();
            st.fill(&mut out, 2);
            let replaced = watched.len().checked_sub(2).and_then(|i| watched.get(i));
            assert!(replaced.is_none_or(|w| w.strong_count() == 1), "freed on the audio thread");
        }
        side.collect_garbage();
        assert_eq!(watched.iter().filter(|w| w.strong_count() > 0).count(), 1, "only the live snapshot is left");
    }

    #[test]
    fn looping_wraps() {
        let s = Arc::new(soundcraft_model::Session::default());
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let mut st = AudioState::new(rx, Arc::clone(&shared), s, 48_000.0, channel().0);
        tx.send(Cmd::Play { from: 0, end: None, looped: Some(Range::new(0, 1000)) }).unwrap();
        let mut out = vec![0.0f32; 20_000];
        st.fill(&mut out, 2);
        let p = shared.position.load(Ordering::Relaxed);
        assert!(p <= 1000, "position {p} should stay inside the loop");
        assert!(shared.playing.load(Ordering::Relaxed));
    }

    #[test]
    fn locate_while_playing_drops_the_old_position_audio() {
        use soundcraft_model::{ChannelFormat, Clip, Insert, SourceAudio, SourceId, TrackKind};
        for (plugin, params) in [("compressor", &[("lookahead", 5.0), ("ratio", 1.0)][..]), ("room_reverb", &[][..])] {
            let mut s = soundcraft_model::Session::default();
            s.edit.click = false;
            let t = s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
            s.pool.insert(
                SourceId(5),
                Arc::new(SourceAudio::new(soundcraft_audio_io::AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.5; 4800]] })),
            );
            let id = s.new_clip_id();
            let tr = s.track_mut(t).unwrap();
            tr.playlist_mut().unwrap().clips.push(Clip::audio(id, "x", SourceId(5), 0, 0, 4800));
            let mut ins = Insert::new(plugin);
            for (k, v) in params {
                ins.params.insert((*k).into(), *v);
            }
            tr.mixer.inserts[0] = Some(ins);
            let shared = Arc::new(Shared {
                position: AtomicI64::new(0),
                playing: AtomicBool::new(false),
                speed: AtomicU32::new(1000),
                meters: Mutex::new(MeterSnapshot::default()),
                report: Mutex::new(None),
            });
            let (tx, rx) = channel();
            let mut st = AudioState::new(rx, Arc::clone(&shared), Arc::new(s), 48_000.0, channel().0);
            tx.send(Cmd::Play { from: 0, end: None, looped: None }).unwrap();
            let mut out = vec![0.0f32; 2 * 512];
            let mut before = 0.0f32;
            for _ in 0..9 {
                st.fill(&mut out, 2);
                before = out.iter().fold(before, |m, x| m.max(x.abs()));
            }
            assert!(before > 0.1, "{plugin}: the clip plays before the locate");
            tx.send(Cmd::Locate(1_000_000)).unwrap();
            for _ in 0..8 {
                st.fill(&mut out, 2);
                assert!(out.iter().all(|x| x.abs() < 1e-6), "{plugin}: audio from before the locate");
            }
        }
    }

    #[test]
    fn armed_tracks_are_heard_and_metered_after_playback_stops() {
        use soundcraft_model::{ChannelFormat, TrackKind};
        let mut s = soundcraft_model::Session::default();
        let t = s.add_track(TrackKind::Audio, ChannelFormat::Mono, None);
        s.track_mut(t).unwrap().mixer.record_arm = true;
        let shared = Arc::new(Shared {
            position: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            speed: AtomicU32::new(1000),
            meters: Mutex::new(MeterSnapshot::default()),
            report: Mutex::new(None),
        });
        let (tx, rx) = channel();
        let mut st = AudioState::new(rx, Arc::clone(&shared), Arc::new(s), 48_000.0, channel().0);
        let ring = record::InputRing::new(1, 48_000);
        tx.send(Cmd::Input(Arc::clone(&ring))).unwrap();
        tx.send(Cmd::Play { from: 0, end: Some(1000), looped: None }).unwrap();
        let mut out = vec![0.0f32; 4096];
        st.fill(&mut out, 2);
        assert!(!shared.playing.load(Ordering::Relaxed));
        ring.push(&[0.5; 4096]);
        st.fill(&mut out, 2);
        assert!(out.iter().any(|x| x.abs() > 0.1), "the input is heard");
        assert!(shared.meters.lock().unwrap().tracks.get(&t).is_some_and(|m| m.peak[0] > 0.1), "and metered");
    }
}
