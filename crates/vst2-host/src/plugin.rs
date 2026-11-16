//! `Vst2Plugin`: a loaded VST2 instance behind the safe `soundcraft_dsp::Plugin` trait.

use crate::ffi::{Buffers, EffectPtr, Events, Shared};
use soundcraft_dsp::{EditorHeaderAction, EditorHeaderState, Plugin, PluginEditor, PluginInfo, Transport};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Largest block we set a plugin up for.
const MAX_BLOCK: usize = 1 << 16;
/// Most channels a host strip may ask for.
const MAX_CHANNELS: usize = 64;
const STATE_MAGIC: &[u8; 4] = b"SCV2";

/// A hosted VST2 plugin. Parameter ids are the VST2 parameter indexes as decimal strings; values
/// are the plugin's normalized 0..1 values.
pub struct Vst2Plugin {
    shared: Arc<Shared>,
    fx: EffectPtr,
    info: &'static PluginInfo,
    values: Vec<f32>,
    events: Events,
    held: [bool; 128],
    bufs: Buffers,
    channels: usize,
    max_block: usize,
    sample_rate: f64,
    latency: usize,
    tail: usize,
    running: bool,
}

impl Vst2Plugin {
    pub(crate) fn new(shared: Arc<Shared>, fx: EffectPtr, info: &'static PluginInfo) -> Vst2Plugin {
        let values = (0..info.params.len()).map(|i| fx.get_parameter(i as i32)).collect();
        let f = shared.facts;
        Vst2Plugin {
            bufs: Buffers::new(f.num_inputs as usize, f.num_outputs as usize, 0),
            shared,
            fx,
            info,
            values,
            events: Events::new(),
            held: [false; 128],
            channels: 2,
            max_block: 0,
            sample_rate: 48_000.0,
            latency: 0,
            tail: 0,
            running: false,
        }
    }

    fn index(&self, id: &str) -> Option<usize> {
        let i: usize = id.parse().ok()?;
        (i < self.info.params.len() && self.info.params.get(i).is_some_and(|p| p.id == id)).then_some(i)
    }

    fn refresh_values(&mut self) {
        for (i, v) in self.values.iter_mut().enumerate() {
            *v = self.fx.get_parameter(i as i32);
        }
    }
}

impl Drop for Vst2Plugin {
    fn drop(&mut self) {
        self.shared.close();
    }
}

impl Plugin for Vst2Plugin {
    fn info(&self) -> &'static PluginInfo {
        self.info
    }

    fn prepare(&mut self, sample_rate: f32, max_block: usize, channels: usize) {
        self.sample_rate = if sample_rate.is_finite() && sample_rate > 0.0 { f64::from(sample_rate) } else { 48_000.0 };
        self.max_block = max_block.clamp(1, MAX_BLOCK);
        self.channels = channels.clamp(1, MAX_CHANNELS);
        let f = self.shared.facts;
        self.bufs = Buffers::new(f.num_inputs as usize, f.num_outputs as usize, self.max_block);
        if self.running {
            self.fx.stop();
        }
        self.fx.start(self.sample_rate, self.max_block, &self.shared.host);
        self.running = true;
        self.latency = self.shared.facts.initial_delay as usize;
        self.tail = self.fx.tail();
        // Re-send every value so a re-started plugin matches the session.
        for (i, v) in self.values.iter().enumerate() {
            self.fx.set_parameter(i as i32, *v);
        }
    }

    fn reset(&mut self) {
        self.events.clear();
        self.held = [false; 128];
    }

    fn set_param(&mut self, id: &str, value: f32) -> bool {
        let Some(i) = self.index(id) else { return false };
        let v = self.info.params.get(i).map_or(value, |p| p.clamp(value));
        if let Some(slot) = self.values.get_mut(i) {
            *slot = v;
        }
        self.fx.set_parameter(i as i32, v);
        true
    }

    fn param(&self, id: &str) -> Option<f32> {
        self.values.get(self.index(id)?).copied()
    }

    fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        if !self.running || self.max_block == 0 {
            return;
        }
        let ch = self.channels.min(io.len());
        let frames = io.iter().take(ch).map(Vec::len).fold(frames.min(self.max_block), usize::min);
        if frames == 0 || ch == 0 {
            return;
        }
        if self.shared.host.io_changed.swap(false, Ordering::Relaxed) {
            self.latency = self.shared.facts.initial_delay.max(0) as usize;
        }
        let f = self.shared.facts;
        // Inputs: channel for channel; a mono input takes the average of the strip's first two.
        for (c, dst) in self.bufs.inputs.iter_mut().enumerate() {
            let Some(d) = dst.get_mut(..frames) else { continue };
            if f.num_inputs == 1 && ch >= 2 {
                for (i, o) in d.iter_mut().enumerate() {
                    let l = io.first().and_then(|b| b.get(i)).copied().unwrap_or(0.0);
                    let r = io.get(1).and_then(|b| b.get(i)).copied().unwrap_or(0.0);
                    *o = (l + r) * 0.5;
                }
            } else if let Some(src) = io.get(c).filter(|_| c < ch).and_then(|b| b.get(..frames)) {
                d.copy_from_slice(src);
            } else {
                d.fill(0.0);
            }
        }
        for dst in &mut self.bufs.outputs {
            if let Some(d) = dst.get_mut(..frames) {
                d.fill(0.0);
            }
        }
        self.events.clamp_to(u32::try_from(frames - 1).unwrap_or(u32::MAX));
        self.fx.send_events(&mut self.events);
        self.fx.process(&mut self.bufs, frames, f.can_replacing);
        let no = self.bufs.outputs.len();
        if no == 0 {
            return;
        }
        for (c, dst) in io.iter_mut().take(ch).enumerate() {
            let Some(d) = dst.get_mut(..frames) else { continue };
            if ch == 1 && no >= 2 {
                let (a, b) = (self.bufs.outputs.first(), self.bufs.outputs.get(1));
                if let (Some(a), Some(b)) = (a.and_then(|v| v.get(..frames)), b.and_then(|v| v.get(..frames))) {
                    for ((o, x), y) in d.iter_mut().zip(a).zip(b) {
                        *o = (x + y) * 0.5;
                    }
                }
            } else if let Some(src) = self.bufs.outputs.get(c.min(no - 1)).and_then(|v| v.get(..frames)) {
                d.copy_from_slice(src);
            }
        }
    }

    fn latency(&self) -> usize {
        self.latency
    }

    fn tail_samples(&self) -> usize {
        self.tail
    }

    fn set_transport(&mut self, t: &Transport) {
        self.shared.set_time(t, self.sample_rate);
    }

    fn note_on(&mut self, offset: usize, note: u8, velocity: u8) {
        let n = note & 0x7f;
        if let Some(h) = self.held.get_mut(usize::from(n)) {
            *h = true;
        }
        self.events.push(offset as u32, [0x90, n, velocity.clamp(1, 127)]);
    }

    fn note_off(&mut self, offset: usize, note: u8) {
        let n = note & 0x7f;
        if let Some(h) = self.held.get_mut(usize::from(n)) {
            *h = false;
        }
        self.events.push(offset as u32, [0x80, n, 0]);
    }

    fn midi(&mut self, offset: usize, msg: [u8; 3]) {
        self.events.push(offset as u32, msg);
    }

    fn all_notes_off(&mut self) {
        for n in 0..128u8 {
            if self.held.get(usize::from(n)).copied().unwrap_or(false) {
                self.events.push(0, [0x80, n, 0]);
            }
        }
        self.held = [false; 128];
        self.events.push(0, [0xB0, 123, 0]);
    }

    fn save_state(&mut self) -> Option<Vec<u8>> {
        save(&self.shared)
    }

    fn load_state(&mut self, data: &[u8]) -> bool {
        let ok = load(&self.shared, data);
        if ok {
            self.refresh_values();
        }
        ok
    }

    fn open_editor(&mut self) -> Result<(), String> {
        self.shared.open_editor(self.info.name)
    }

    fn close_editor(&mut self) {
        self.shared.close_editor();
    }

    fn editor(&mut self) -> Option<Box<dyn PluginEditor>> {
        self.shared.facts.has_editor.then(|| Box::new(Vst2Editor { shared: Arc::clone(&self.shared), info: self.info }) as Box<dyn PluginEditor>)
    }

    fn state_reader(&mut self) -> Option<Box<dyn soundcraft_dsp::PluginStateReader>> {
        let shared = Arc::clone(&self.shared);
        Some(Box::new(move || save(&shared)))
    }
}

fn save(shared: &Shared) -> Option<Vec<u8>> {
    shared
        .with(|e| {
            let (kind, body) = if shared.facts.chunks {
                e.get_chunk()?
            } else {
                let n = shared.facts.num_params;
                let mut b = Vec::with_capacity(n as usize * 4);
                for i in 0..n {
                    b.extend_from_slice(&e.get_parameter(i).to_le_bytes());
                }
                (0u8, b)
            };
            let mut out = Vec::with_capacity(5 + body.len());
            out.extend_from_slice(STATE_MAGIC);
            out.push(kind);
            out.extend_from_slice(&body);
            Some(out)
        })
        .flatten()
}

fn load(shared: &Shared, data: &[u8]) -> bool {
    let Some(rest) = data.strip_prefix(STATE_MAGIC.as_slice()) else { return false };
    let Some((&kind, body)) = rest.split_first() else { return false };
    shared
        .with(|e| match kind {
            1 | 2 => e.set_chunk(kind, body),
            0 => {
                for (i, c) in body.as_chunks::<4>().0.iter().take(shared.facts.num_params as usize).enumerate() {
                    let v = f32::from_le_bytes(*c);
                    if v.is_finite() {
                        e.set_parameter(i as i32, v.clamp(0.0, 1.0));
                    }
                }
                true
            }
            _ => false,
        })
        .unwrap_or(false)
}

/// The editor handle: usable on the UI thread while the instance processes on the audio thread.
struct Vst2Editor {
    shared: Arc<Shared>,
    info: &'static PluginInfo,
}

impl PluginEditor for Vst2Editor {
    fn open(&mut self) -> Result<(), String> {
        self.shared.open_editor(self.info.name)
    }

    fn close(&mut self) {
        self.shared.close_editor();
    }

    fn is_open(&self) -> bool {
        self.shared.is_editor_open()
    }

    fn idle(&mut self) -> Vec<(String, f32)> {
        self.shared.editor_idle().into_iter().filter(|(i, v)| *i >= 0 && v.is_finite()).map(|(i, v)| (i.to_string(), v.clamp(0.0, 1.0))).collect()
    }

    fn value_text(&mut self, id: &str, value: f32) -> Option<String> {
        let i: i32 = id.parse().ok()?;
        self.shared
            .with(|e| {
                let cur = e.get_parameter(i);
                if (cur - value).abs() <= 1e-4 {
                    return Some(e.param_text(i));
                }
                // The plugin only formats its current value: set, read, restore.
                e.set_parameter(i, value);
                let t = e.param_text(i);
                e.set_parameter(i, cur);
                Some(t)
            })
            .flatten()
            .filter(|t| !t.is_empty())
    }

    fn set_header(&mut self, state: EditorHeaderState) {
        self.shared.set_header(state);
    }

    fn take_header_actions(&mut self) -> Vec<EditorHeaderAction> {
        self.shared.take_header_actions()
    }
}
