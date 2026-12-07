//! The VST 2.4 binary interface, declared by hand (no SDK is used or copied), library loading,
//! the host callback, buffers, events and the editor window. All `unsafe` of the crate lives here.

use crate::Vst2Error;
use soundcraft_dsp::{EditorHeaderAction, EditorHeaderState};
use soundcraft_editor_scale::HostWindow;
use std::cell::{Cell, UnsafeCell};
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

const MAGIC: i32 = 0x5673_7450; // 'VstP'

// Plugin dispatcher opcodes.
const EFF_OPEN: i32 = 0;
const EFF_CLOSE: i32 = 1;
const EFF_GET_PARAM_LABEL: i32 = 6;
const EFF_GET_PARAM_DISPLAY: i32 = 7;
const EFF_GET_PARAM_NAME: i32 = 8;
const EFF_SET_SAMPLE_RATE: i32 = 10;
const EFF_SET_BLOCK_SIZE: i32 = 11;
const EFF_MAINS_CHANGED: i32 = 12;
const EFF_EDIT_GET_RECT: i32 = 13;
const EFF_EDIT_OPEN: i32 = 14;
const EFF_EDIT_CLOSE: i32 = 15;
const EFF_EDIT_IDLE: i32 = 19;
const EFF_GET_CHUNK: i32 = 23;
const EFF_SET_CHUNK: i32 = 24;
const EFF_PROCESS_EVENTS: i32 = 25;
const EFF_GET_PLUG_CATEGORY: i32 = 35;
const EFF_GET_EFFECT_NAME: i32 = 45;
const EFF_SHELL_GET_NEXT_PLUGIN: i32 = 46;
const EFF_GET_VENDOR_STRING: i32 = 47;
const EFF_GET_VENDOR_VERSION: i32 = 49;
const EFF_GET_TAIL_SIZE: i32 = 52;
const EFF_START_PROCESS: i32 = 71;
const EFF_STOP_PROCESS: i32 = 72;

const FLAG_HAS_EDITOR: i32 = 1;
const FLAG_CAN_REPLACING: i32 = 1 << 4;
const FLAG_PROGRAM_CHUNKS: i32 = 1 << 5;
const FLAG_IS_SYNTH: i32 = 1 << 8;
const CATEGORY_SHELL: i32 = 10;

/// Largest chunk accepted from a plugin or a saved session.
const MAX_CHUNK: usize = 256 << 20;
/// Most MIDI events handed to a plugin per block.
pub const EVENT_CAP: usize = 256;
/// Most parameters listed for one plugin.
pub const MAX_PARAMS: i32 = 4096;

type HostCallback = unsafe extern "C" fn(*mut AEffect, i32, i32, isize, *mut c_void, f32) -> isize;
type Dispatcher = unsafe extern "C" fn(*mut AEffect, i32, i32, isize, *mut c_void, f32) -> isize;
type ProcessFn = unsafe extern "C" fn(*mut AEffect, *mut *mut f32, *mut *mut f32, i32);
type SetParam = unsafe extern "C" fn(*mut AEffect, i32, f32);
type GetParam = unsafe extern "C" fn(*mut AEffect, i32) -> f32;
type MainFn = unsafe extern "C" fn(HostCallback) -> *mut AEffect;

#[repr(C)]
struct AEffect {
    magic: i32,
    dispatcher: Option<Dispatcher>,
    process: Option<ProcessFn>,
    set_parameter: Option<SetParam>,
    get_parameter: Option<GetParam>,
    num_programs: i32,
    num_params: i32,
    num_inputs: i32,
    num_outputs: i32,
    flags: i32,
    resvd1: isize,
    resvd2: isize,
    initial_delay: i32,
    real_qualities: i32,
    off_qualities: i32,
    io_ratio: f32,
    object: *mut c_void,
    user: *mut c_void,
    unique_id: i32,
    version: i32,
    process_replacing: Option<ProcessFn>,
    process_double: Option<ProcessFn>,
    future: [u8; 56],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VstTimeInfo {
    sample_pos: f64,
    sample_rate: f64,
    nano_seconds: f64,
    ppq_pos: f64,
    tempo: f64,
    bar_start_pos: f64,
    cycle_start_pos: f64,
    cycle_end_pos: f64,
    time_sig_numerator: i32,
    time_sig_denominator: i32,
    smpte_offset: i32,
    smpte_frame_rate: i32,
    samples_to_next_clock: i32,
    flags: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MidiEvent {
    kind: i32,
    byte_size: i32,
    delta_frames: i32,
    flags: i32,
    note_length: i32,
    note_offset: i32,
    midi: [u8; 4],
    detune: u8,
    note_off_velocity: u8,
    reserved: [u8; 2],
}

#[repr(C)]
struct EventsBuf {
    num: i32,
    reserved: isize,
    events: [*mut MidiEvent; EVENT_CAP],
}

#[repr(C)]
struct ERect {
    top: i16,
    left: i16,
    bottom: i16,
    right: i16,
}

/// What the plugin may ask of the host, shared with the host callback through `AEffect::user`.
pub struct HostState {
    sample_rate: AtomicU64,
    block: AtomicI32,
    current_id: AtomicI32,
    time: UnsafeCell<VstTimeInfo>,
    edits: Mutex<Vec<(i32, f32)>>,
    size_request: Mutex<Option<(i32, i32)>>,
    pub io_changed: AtomicBool,
}

// SAFETY: every field is atomic or behind a mutex except `time`, which only the plugin's own
// processing thread writes (`set_time`) and reads (through the pointer the plugin was given).
unsafe impl Sync for HostState {}
// SAFETY: see `Sync`; no thread-affine data.
unsafe impl Send for HostState {}

impl HostState {
    fn new(current_id: i32) -> Arc<HostState> {
        Arc::new(HostState {
            sample_rate: AtomicU64::new(48_000.0_f64.to_bits()),
            block: AtomicI32::new(1024),
            current_id: AtomicI32::new(current_id),
            time: UnsafeCell::new(VstTimeInfo::default()),
            edits: Mutex::new(Vec::new()),
            size_request: Mutex::new(None),
            io_changed: AtomicBool::new(false),
        })
    }
}

thread_local! {
    /// The host state of the plugin being created on this thread (its callbacks may come before
    /// `AEffect::user` is set).
    static LOADING: Cell<*const HostState> = const { Cell::new(std::ptr::null()) };
}

fn write_c_string(dst: *mut c_void, text: &str, cap: usize) {
    if dst.is_null() || cap == 0 {
        return;
    }
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap - 1);
    // SAFETY: the plugin passes a buffer of at least `cap` bytes (VST2 string limits); we write
    // `n + 1 <= cap` bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst.cast::<u8>(), n);
        *dst.cast::<u8>().add(n) = 0;
    }
}

unsafe extern "C" fn host_callback(effect: *mut AEffect, opcode: i32, index: i32, value: isize, ptr: *mut c_void, opt: f32) -> isize {
    let mut host = LOADING.with(Cell::get);
    // SAFETY: a non-null `effect` is the plugin's own struct; `user` is the pointer we stored
    // (or null / not yet set, which is checked).
    if host.is_null() && !effect.is_null() && unsafe { (*effect).magic } == MAGIC {
        host = unsafe { (*effect).user }.cast::<HostState>().cast_const();
    }
    // SAFETY: a non-null `host` is either the LOADING state (alive for the load call) or the
    // `Arc` we leaked into `user`, alive until `Effect::close`.
    let host = unsafe { host.as_ref() };
    match opcode {
        0 => {
            if let Some(h) = host {
                let mut e = h.edits.lock().unwrap_or_else(PoisonError::into_inner);
                if e.len() < 4096 {
                    e.push((index, opt));
                }
            }
            1
        }
        1 => 2400,
        2 => host.map_or(0, |h| h.current_id.load(Ordering::Relaxed) as isize),
        3 | 42 => 1,
        6 => 1,
        7 => host.map_or(0, |h| h.time.get() as isize),
        8 => 1,
        13 => {
            if let Some(h) = host {
                h.io_changed.store(true, Ordering::Relaxed);
            }
            1
        }
        15 => {
            if let Some(h) = host {
                *h.size_request.lock().unwrap_or_else(PoisonError::into_inner) = Some((index, value as i32));
            }
            1
        }
        16 => host.map_or(48_000, |h| f64::from_bits(h.sample_rate.load(Ordering::Relaxed)) as isize),
        17 => host.map_or(1024, |h| h.block.load(Ordering::Relaxed) as isize),
        32 | 33 => {
            write_c_string(ptr, "SoundCraft", 64);
            1
        }
        34 => 1,
        37 => {
            if ptr.is_null() {
                return 0;
            }
            // SAFETY: the plugin passes a NUL-terminated string.
            let s = unsafe { CStr::from_ptr(ptr.cast::<c_char>()) }.to_string_lossy();
            isize::from(matches!(s.as_ref(), "sendVstEvents" | "sendVstMidiEvent" | "sendVstTimeInfo" | "sizeWindow" | "reportConnectionChanges"))
        }
        38 => 1,
        43 | 44 => 1,
        _ => 0,
    }
}

/// Loaded plugin binaries stay mapped for the life of the process (plugins keep threads and
/// hooks that make unloading unsafe).
type Lib = libloading::os::windows::Library;

fn libraries() -> &'static Mutex<HashMap<String, Arc<Lib>>> {
    static L: OnceLock<Mutex<HashMap<String, Arc<Lib>>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Live instances per library (by lowercase path). A plugin that is closed while it is the last
/// instance of its library is parked instead (see [`Shared::close`]).
fn live_counts() -> &'static Mutex<HashMap<String, usize>> {
    static L: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_library(path: &Path) -> Result<Arc<Lib>, Vst2Error> {
    let key = path.to_string_lossy().to_lowercase();
    let mut map = libraries().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(l) = map.get(&key) {
        return Ok(Arc::clone(l));
    }
    let name = path.display().to_string();
    if !crate::scan::has_vst_entry(path) {
        return Err(Vst2Error::Load(name, "not a VST2 plugin for this architecture".into()));
    }
    // SAFETY: loading a DLL runs its DllMain; that is what a host does. The altered search path
    // lets the plugin find the DLLs beside it.
    let lib = unsafe { Lib::load_with_flags(path, libloading::os::windows::LOAD_WITH_ALTERED_SEARCH_PATH) }
        .map_err(|e| Vst2Error::Load(name, e.to_string()))?;
    let lib = Arc::new(lib);
    map.insert(key, Arc::clone(&lib));
    Ok(lib)
}

/// A pointer to a live plugin, usable from the audio thread. Valid until the owning
/// [`Shared`] closes the effect (the plugin object's drop, which needs `&mut` and so excludes
/// any audio-thread use).
#[derive(Clone, Copy)]
pub struct EffectPtr(*mut AEffect);

// SAFETY: VST2 plugins are driven from several threads (UI and audio) by design.
unsafe impl Send for EffectPtr {}

/// Static facts read from an open effect.
#[derive(Debug, Clone, Copy, Default)]
pub struct Facts {
    pub num_params: i32,
    pub num_inputs: i32,
    pub num_outputs: i32,
    pub initial_delay: i32,
    pub unique_id: i32,
    pub has_editor: bool,
    pub is_synth: bool,
    pub can_replacing: bool,
    pub chunks: bool,
}

impl EffectPtr {
    fn eff(&self) -> Option<&AEffect> {
        // SAFETY: non-null pointers come from a successful plugin main and stay valid (see type docs).
        unsafe { self.0.as_ref() }
    }

    pub fn dispatch(&self, op: i32, index: i32, value: isize, ptr: *mut c_void, opt: f32) -> isize {
        let Some(d) = self.eff().and_then(|e| e.dispatcher) else { return 0 };
        // SAFETY: the plugin's own dispatcher with the arguments its opcode documents.
        unsafe { d(self.0, op, index, value, ptr, opt) }
    }

    pub fn string(&self, op: i32, index: i32) -> String {
        let mut buf = [0u8; 256];
        self.dispatch(op, index, 0, buf.as_mut_ptr().cast(), 0.0);
        buf[255] = 0;
        let end = buf.iter().position(|&b| b == 0).unwrap_or(0);
        buf.get(..end).map(|b| String::from_utf8_lossy(b).trim().to_string()).unwrap_or_default()
    }

    pub fn facts(&self) -> Facts {
        let Some(e) = self.eff() else { return Facts::default() };
        Facts {
            num_params: e.num_params.clamp(0, MAX_PARAMS),
            num_inputs: e.num_inputs.clamp(0, 64),
            num_outputs: e.num_outputs.clamp(0, 64),
            initial_delay: e.initial_delay.max(0),
            unique_id: e.unique_id,
            has_editor: e.flags & FLAG_HAS_EDITOR != 0,
            is_synth: e.flags & FLAG_IS_SYNTH != 0,
            can_replacing: e.flags & FLAG_CAN_REPLACING != 0 && e.process_replacing.is_some(),
            chunks: e.flags & FLAG_PROGRAM_CHUNKS != 0,
        }
    }

    pub fn set_parameter(&self, index: i32, value: f32) {
        if let Some(f) = self.eff().and_then(|e| e.set_parameter) {
            // SAFETY: the plugin's own function; the index is within its parameter count.
            unsafe { f(self.0, index, value) }
        }
    }

    pub fn get_parameter(&self, index: i32) -> f32 {
        let Some(f) = self.eff().and_then(|e| e.get_parameter) else { return 0.0 };
        // SAFETY: as `set_parameter`.
        let v = unsafe { f(self.0, index) };
        if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
    }

    pub fn param_name(&self, index: i32) -> String {
        self.string(EFF_GET_PARAM_NAME, index)
    }

    /// The plugin's text for the parameter's current value, with its unit label.
    pub fn param_text(&self, index: i32) -> String {
        let d = self.string(EFF_GET_PARAM_DISPLAY, index);
        let l = self.string(EFF_GET_PARAM_LABEL, index);
        if l.is_empty() { d } else { format!("{d} {l}") }
    }

    pub fn tail(&self) -> usize {
        let t = self.dispatch(EFF_GET_TAIL_SIZE, 0, 0, std::ptr::null_mut(), 0.0);
        if t > 1 { t.min(1 << 24) as usize } else { 0 }
    }

    pub fn category(&self) -> i32 {
        self.dispatch(EFF_GET_PLUG_CATEGORY, 0, 0, std::ptr::null_mut(), 0.0) as i32
    }

    /// Sets rate and block size and starts processing.
    pub fn start(&self, sample_rate: f64, block: usize, host: &HostState) {
        host.sample_rate.store(sample_rate.to_bits(), Ordering::Relaxed);
        host.block.store(block as i32, Ordering::Relaxed);
        self.dispatch(EFF_MAINS_CHANGED, 0, 0, std::ptr::null_mut(), 0.0);
        self.dispatch(EFF_SET_SAMPLE_RATE, 0, 0, std::ptr::null_mut(), sample_rate as f32);
        self.dispatch(EFF_SET_BLOCK_SIZE, 0, block as isize, std::ptr::null_mut(), 0.0);
        self.dispatch(EFF_MAINS_CHANGED, 0, 1, std::ptr::null_mut(), 0.0);
        self.dispatch(EFF_START_PROCESS, 0, 0, std::ptr::null_mut(), 0.0);
    }

    pub fn stop(&self) {
        self.dispatch(EFF_STOP_PROCESS, 0, 0, std::ptr::null_mut(), 0.0);
        self.dispatch(EFF_MAINS_CHANGED, 0, 0, std::ptr::null_mut(), 0.0);
    }

    /// Runs one block. `bufs` hold at least `frames` samples per channel.
    pub fn process(&self, bufs: &mut Buffers, frames: usize, replacing: bool) {
        let Some(e) = self.eff() else { return };
        let f = if replacing { e.process_replacing } else { e.process };
        let Some(f) = f else { return };
        // SAFETY: the pointer arrays reference live channel buffers of `bufs`, each at least
        // `frames` long (`Buffers::new` sizes them; the caller clamps `frames`).
        unsafe { f(self.0, bufs.in_ptrs.as_mut_ptr(), bufs.out_ptrs.as_mut_ptr(), frames as i32) }
    }

    pub fn send_events(&self, events: &mut Events) {
        if events.list.is_empty() {
            return;
        }
        let n = events.list.len().min(EVENT_CAP);
        events.buf.num = n as i32;
        for (slot, ev) in events.buf.events.iter_mut().zip(events.list.iter_mut()) {
            *slot = ev;
        }
        let p: *mut EventsBuf = &mut *events.buf;
        self.dispatch(EFF_PROCESS_EVENTS, 0, 0, p.cast(), 0.0);
        events.list.clear();
    }

    /// The plugin's whole state (bank chunk, else program chunk).
    pub fn get_chunk(&self) -> Option<(u8, Vec<u8>)> {
        for (kind, preset) in [(1u8, 0), (2u8, 1)] {
            let mut p: *mut c_void = std::ptr::null_mut();
            let n = self.dispatch(EFF_GET_CHUNK, preset, 0, (&mut p as *mut *mut c_void).cast(), 0.0);
            if n > 0 && !p.is_null() && (n as usize) <= MAX_CHUNK {
                // SAFETY: the plugin returned a pointer to `n` bytes it owns until the next call.
                let s = unsafe { std::slice::from_raw_parts(p.cast::<u8>(), n as usize) };
                return Some((kind, s.to_vec()));
            }
        }
        None
    }

    pub fn set_chunk(&self, kind: u8, data: &[u8]) -> bool {
        if data.is_empty() || data.len() > MAX_CHUNK {
            return false;
        }
        let mut copy = data.to_vec();
        let preset = i32::from(kind == 2);
        self.dispatch(EFF_SET_CHUNK, preset, copy.len() as isize, copy.as_mut_ptr().cast(), 0.0);
        true
    }
}

/// An open plugin instance plus the state its callbacks use.
pub struct Shared {
    effect: Mutex<Option<EffectPtr>>,
    pub host: Arc<HostState>,
    host_raw: *const HostState,
    lib_key: String,
    pub facts: Facts,
    editor: Mutex<EditorState>,
}

// SAFETY: `host_raw` is only used to release the reference in `close`; the rest is Sync.
unsafe impl Send for Shared {}
// SAFETY: see `Send`.
unsafe impl Sync for Shared {}

#[derive(Default)]
struct EditorState {
    win: Option<HostWindow>,
    header: EditorHeaderState,
    pos: Option<(i32, i32)>,
    /// The size the window was last given (the plugin may report another one later).
    shown: (i32, i32),
}

fn on_main_thread() -> bool {
    std::thread::current().name() == Some("main")
}

impl Shared {
    /// Creates one instance from a loaded plugin file. `shell_id` selects a sub-plugin of a
    /// shell plugin (0 otherwise).
    pub fn create(path: &Path, shell_id: i32) -> Result<(Arc<Shared>, EffectPtr), Vst2Error> {
        let lib = load_library(path)?;
        let name = path.display().to_string();
        let host = HostState::new(shell_id);
        let _guard = LoadingGuard::set(&host);
        // SAFETY: the symbol is the VST2 entry point with the documented signature.
        let main: Option<MainFn> =
            unsafe { [&b"VSTPluginMain\0"[..], b"main\0", b"MAIN\0"].iter().find_map(|n| lib.get::<MainFn>(n).ok().map(|s| *s)) };
        let main = main.ok_or_else(|| Vst2Error::Load(name.clone(), "no VST2 entry point".into()))?;
        // SAFETY: calling the plugin's entry point with our callback.
        let raw = unsafe { main(host_callback) };
        // SAFETY: a non-null result points at the plugin's AEffect.
        match unsafe { raw.as_ref() } {
            Some(e) if e.magic == MAGIC && e.dispatcher.is_some() => {}
            _ => return Err(Vst2Error::Instantiate(name, "the plugin returned no effect".into())),
        }
        let host_raw = Arc::into_raw(Arc::clone(&host));
        // SAFETY: `raw` is valid (checked); `user` is the host's field.
        unsafe { (*raw).user = host_raw.cast_mut().cast() };
        let ptr = EffectPtr(raw);
        ptr.dispatch(EFF_OPEN, 0, 0, std::ptr::null_mut(), 0.0);
        let facts = ptr.facts();
        let lib_key = path.to_string_lossy().to_lowercase();
        *live_counts().lock().unwrap_or_else(PoisonError::into_inner).entry(lib_key.clone()).or_insert(0) += 1;
        let shared = Arc::new(Shared { effect: Mutex::new(Some(ptr)), host, host_raw, lib_key, facts, editor: Mutex::new(EditorState::default()) });
        Ok((shared, ptr))
    }

    /// Runs `f` with the live effect (`None` once closed). Holds the lock, so it never overlaps `close`.
    pub fn with<R>(&self, f: impl FnOnce(&EffectPtr) -> R) -> Option<R> {
        let g = self.effect.lock().unwrap_or_else(PoisonError::into_inner);
        g.as_ref().map(f)
    }

    /// Closes the editor and the effect. Later calls do nothing.
    pub fn close(&self) {
        self.close_editor();
        let taken = self.effect.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(p) = taken {
            p.stop();
            let last = {
                let mut c = live_counts().lock().unwrap_or_else(PoisonError::into_inner);
                let n = c.entry(self.lib_key.clone()).or_insert(1);
                *n = n.saturating_sub(1);
                *n == 0
            };
            if last {
                // Parked: some plugins (JUCE-based ones among them) crash when the first instance
                // of a library is closed and another is created later, so the last one is left
                // stopped and unclosed (with its host state), a small bounded leak per plugin file.
                return;
            }
            p.dispatch(EFF_CLOSE, 0, 0, std::ptr::null_mut(), 0.0);
            // SAFETY: releases the reference stored in `user` by `create`; the plugin is closed
            // and makes no further callbacks.
            drop(unsafe { Arc::from_raw(self.host_raw) });
        }
    }

    /// Host-side time info for the next block.
    pub fn set_time(&self, t: &soundcraft_dsp::Transport, sample_rate: f64) {
        let mut flags = 1 << 8 | 1 << 9 | 1 << 10 | 1 << 11 | 1 << 13;
        if t.playing {
            flags |= 2;
        }
        if t.recording {
            flags |= 8;
        }
        let info = VstTimeInfo {
            sample_pos: t.samples as f64,
            sample_rate,
            nano_seconds: t.seconds * 1e9,
            ppq_pos: t.quarters,
            tempo: if t.tempo > 0.0 { t.tempo } else { 120.0 },
            bar_start_pos: t.bar_start,
            time_sig_numerator: t.numerator.max(1) as i32,
            time_sig_denominator: t.denominator.max(1) as i32,
            flags,
            ..VstTimeInfo::default()
        };
        // SAFETY: only the processing thread writes this; plugins read it during `process`.
        unsafe { *self.host.time.get() = info };
    }

    /// Opens (or raises) the editor window. Main thread only.
    pub fn open_editor(&self, title: &str) -> Result<(), String> {
        if !on_main_thread() {
            return Err("plugin editors must be opened on the main thread".into());
        }
        if !self.facts.has_editor {
            return Err("this plugin has no editor".into());
        }
        let mut ed = self.editor.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(w) = &ed.win {
            if w.is_visible() {
                w.raise();
                return Ok(());
            }
            drop(ed);
            self.close_editor();
            ed = self.editor.lock().unwrap_or_else(PoisonError::into_inner);
        }
        let (w, h) = self.with(editor_size).flatten().unwrap_or((400, 300));
        let win = HostWindow::new(title, f64::from(w), f64::from(h))?;
        win.set_native(f64::from(w), f64::from(h));
        if let Some(p) = ed.pos {
            win.move_to(p);
        }
        win.set_header(ed.header.clone());
        win.raise();
        // Plugins disagree on the return value of effEditOpen: success is judged by the plugin being alive.
        if self.with(|e| e.dispatch(EFF_EDIT_OPEN, 0, 0, win.parent(), 0.0)).is_none() {
            win.close();
            return Err("the plugin is gone".into());
        }
        if let Some((w2, h2)) = self.with(editor_size).flatten()
            && (w2, h2) != (w, h)
        {
            soundcraft_editor_scale::resize(win.raw(), f64::from(w2), f64::from(h2));
            win.set_native(f64::from(w2), f64::from(h2));
        }
        // A DPI-aware editor can come out larger than the rect it reports: size the frame to what
        // the plugin actually made.
        let reported = self.with(editor_size).flatten().unwrap_or((w, h));
        let child = soundcraft_editor_scale::child_extent(win.parent());
        if let Some((cw, ch, _)) = child
            && (cw > reported.0 || ch > reported.1)
        {
            soundcraft_editor_scale::resize(win.raw(), f64::from(cw.max(reported.0)), f64::from(ch.max(reported.1)));
            win.set_native(f64::from(cw.max(reported.0)), f64::from(ch.max(reported.1)));
        }
        win.raise();
        ed.shown = reported;
        log::debug!("vst2 editor {title}: size {w}x{h} before open, {:?} after, body {:?}", ed.shown, win.body_size());
        ed.win = Some(win);
        Ok(())
    }

    pub fn close_editor(&self) {
        let mut ed = self.editor.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(win) = ed.win.take() {
            ed.pos = win.position();
            self.with(|e| e.dispatch(EFF_EDIT_CLOSE, 0, 0, std::ptr::null_mut(), 0.0));
            win.close();
        }
    }

    pub fn is_editor_open(&self) -> bool {
        self.editor.lock().unwrap_or_else(PoisonError::into_inner).win.as_ref().is_some_and(HostWindow::is_visible)
    }

    /// Services the editor (idle call, window closed by the user, resize requests) and returns
    /// the parameter edits made in it, as `(index, normalized value)`.
    pub fn editor_idle(&self) -> Vec<(i32, f32)> {
        let open = {
            let ed = self.editor.lock().unwrap_or_else(PoisonError::into_inner);
            ed.win.as_ref().map(HostWindow::is_visible)
        };
        match open {
            Some(false) => self.close_editor(),
            Some(true) => {
                self.with(|e| e.dispatch(EFF_EDIT_IDLE, 0, 0, std::ptr::null_mut(), 0.0));
                // Some editors only settle on their real size after opening.
                let mut want = self.host.size_request.lock().unwrap_or_else(PoisonError::into_inner).take();
                if want.is_none() {
                    let cur = self.with(editor_size).flatten();
                    let shown = self.editor.lock().unwrap_or_else(PoisonError::into_inner).shown;
                    want = cur.filter(|c| *c != shown);
                }
                if let Some((w, h)) = want.filter(|&(w, h)| (1..16_384).contains(&w) && (1..16_384).contains(&h)) {
                    let mut ed = self.editor.lock().unwrap_or_else(PoisonError::into_inner);
                    ed.shown = (w, h);
                    if let Some(win) = &ed.win {
                        soundcraft_editor_scale::resize(win.raw(), f64::from(w), f64::from(h));
                        win.set_native(f64::from(w), f64::from(h));
                    }
                }
            }
            None => {}
        }
        std::mem::take(&mut *self.host.edits.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn set_header(&self, state: EditorHeaderState) {
        let mut ed = self.editor.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(w) = &ed.win {
            w.set_header(state.clone());
        }
        ed.header = state;
    }

    pub fn take_header_actions(&self) -> Vec<EditorHeaderAction> {
        self.editor.lock().unwrap_or_else(PoisonError::into_inner).win.as_ref().map(HostWindow::take_actions).unwrap_or_default()
    }
}

fn editor_size(e: &EffectPtr) -> Option<(i32, i32)> {
    let mut r: *mut ERect = std::ptr::null_mut();
    e.dispatch(EFF_EDIT_GET_RECT, 0, 0, (&mut r as *mut *mut ERect).cast(), 0.0);
    // SAFETY: the plugin returns a pointer to its own rect, valid until the next call.
    let r = unsafe { r.as_ref() }?;
    let (w, h) = (i32::from(r.right) - i32::from(r.left), i32::from(r.bottom) - i32::from(r.top));
    (w > 0 && h > 0).then_some((w, h))
}

struct LoadingGuard;

impl LoadingGuard {
    fn set(host: &Arc<HostState>) -> LoadingGuard {
        LOADING.with(|c| c.set(Arc::as_ptr(host)));
        LoadingGuard
    }
}

impl Drop for LoadingGuard {
    fn drop(&mut self) {
        LOADING.with(|c| c.set(std::ptr::null()));
    }
}

/// Planar channel buffers and the pointer tables a plugin is handed.
pub struct Buffers {
    pub inputs: Vec<Vec<f32>>,
    pub outputs: Vec<Vec<f32>>,
    in_ptrs: Vec<*mut f32>,
    out_ptrs: Vec<*mut f32>,
}

// SAFETY: the pointers refer to the vectors owned by the same struct.
unsafe impl Send for Buffers {}

impl Buffers {
    pub fn new(inputs: usize, outputs: usize, frames: usize) -> Buffers {
        let mut inputs: Vec<Vec<f32>> = (0..inputs).map(|_| vec![0.0; frames]).collect();
        let mut outputs: Vec<Vec<f32>> = (0..outputs).map(|_| vec![0.0; frames]).collect();
        let in_ptrs = inputs.iter_mut().map(|v| v.as_mut_ptr()).collect();
        let out_ptrs = outputs.iter_mut().map(|v| v.as_mut_ptr()).collect();
        Buffers { inputs, outputs, in_ptrs, out_ptrs }
    }
}

/// Pending MIDI for the next block.
pub struct Events {
    list: Vec<MidiEvent>,
    buf: Box<EventsBuf>,
}

// SAFETY: the raw pointers in `buf` are rebuilt before every use.
unsafe impl Send for Events {}

impl Events {
    pub fn new() -> Events {
        Events { list: Vec::with_capacity(EVENT_CAP), buf: Box::new(EventsBuf { num: 0, reserved: 0, events: [std::ptr::null_mut(); EVENT_CAP] }) }
    }

    /// Adds an event keeping the list time-sorted; drops it when full (no allocation).
    pub fn push(&mut self, offset: u32, data: [u8; 3]) {
        if self.list.len() >= EVENT_CAP {
            return;
        }
        let ev = MidiEvent {
            kind: 1,
            byte_size: std::mem::size_of::<MidiEvent>() as i32,
            delta_frames: offset.min(i32::MAX as u32) as i32,
            flags: 0,
            note_length: 0,
            note_offset: 0,
            midi: [data[0], data[1], data[2], 0],
            detune: 0,
            note_off_velocity: 0,
            reserved: [0; 2],
        };
        let pos = self.list.iter().rposition(|q| q.delta_frames <= ev.delta_frames).map_or(0, |i| i + 1);
        self.list.insert(pos, ev);
    }

    pub fn clamp_to(&mut self, last: u32) {
        let last = last.min(i32::MAX as u32) as i32;
        for e in &mut self.list {
            e.delta_frames = e.delta_frames.min(last);
        }
    }

    pub fn clear(&mut self) {
        self.list.clear();
    }
}

/// What a probe reads from a plugin file.
#[derive(Debug, Clone)]
pub struct RawPlugin {
    pub unique_id: i32,
    pub name: String,
    pub vendor: String,
    pub version: i32,
    pub category: i32,
    pub is_synth: bool,
}

/// Loads a plugin file and reads what it holds: one plugin, or every sub-plugin of a shell.
pub fn probe(path: &Path) -> Result<Vec<RawPlugin>, Vst2Error> {
    let (shared, ptr) = Shared::create(path, 0)?;
    let read = |p: &EffectPtr, name_fallback: &str| RawPlugin {
        unique_id: p.facts().unique_id,
        name: Some(p.string(EFF_GET_EFFECT_NAME, 0)).filter(|s| !s.is_empty()).unwrap_or_else(|| name_fallback.to_string()),
        vendor: p.string(EFF_GET_VENDOR_STRING, 0),
        version: p.dispatch(EFF_GET_VENDOR_VERSION, 0, 0, std::ptr::null_mut(), 0.0) as i32,
        category: p.category(),
        is_synth: p.facts().is_synth,
    };
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let mut out = Vec::new();
    if ptr.category() == CATEGORY_SHELL {
        for _ in 0..4096 {
            let mut buf = [0u8; 256];
            let id = ptr.dispatch(EFF_SHELL_GET_NEXT_PLUGIN, 0, 0, buf.as_mut_ptr().cast(), 0.0) as i32;
            if id == 0 {
                break;
            }
            buf[255] = 0;
            let end = buf.iter().position(|&b| b == 0).unwrap_or(0);
            let name = buf.get(..end).map(|b| String::from_utf8_lossy(b).trim().to_string()).unwrap_or_default();
            out.push(RawPlugin {
                unique_id: id,
                name: if name.is_empty() { stem.clone() } else { name },
                vendor: ptr.string(EFF_GET_VENDOR_STRING, 0),
                version: 0,
                category: 1,
                is_synth: false,
            });
        }
    } else {
        out.push(read(&ptr, &stem));
    }
    shared.close();
    Ok(out)
}
