//! "Open in Editor": a window on one audio clip. The top lane is the clip, where it can be cut into
//! parts and parts deleted; the bottom lane is the result with the effect chain applied. The result
//! can be auditioned, and printed to an FX track (the clip stays) or over the clip, in place.

use crate::theme::{Tokens, mono};
use crate::{SoundApp, icons};
use egui::{Color32, Key, Modifiers, PointerButton, Pos2, Rect, Sense, Stroke, Ui, pos2, vec2};
use serde_json::json;
use soundcraft_audio_io::{AudioBuffer, FileFormat};
use soundcraft_dsp::offline::{EditorOp, OpKind};
use soundcraft_engine::Engine;
use soundcraft_model::{ChannelFormat, Clip, ClipId, Session, SourceId, TrackKind};
use soundcraft_playback::Player;
use soundcraft_time::Samples;
use std::sync::Arc;

/// Samples per entry of the waveform overview.
const BLOCK: usize = 256;

/// A stretch of the clip between two cuts, as offsets from the clip's start.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Part {
    from: Samples,
    to: Samples,
    deleted: bool,
}

pub struct ClipEditor {
    clip: ClipId,
    /// The audio and session the window opened on: when either changes (undo, another session or
    /// tab), the window closes rather than edit something else.
    source: Option<SourceId>,
    path: String,
    ops: Vec<EditorOp>,
    parts: Vec<Part>,
    history: Vec<Vec<Part>>,
    selected: Option<usize>,
    new_track: bool,
    /// Work on what comes out of the track (inserts, sends, busses), not the raw clip.
    through_mix: bool,
    overwrite: bool,
    /// Visible span in offsets from the clip's start; `None` = everything.
    view: Option<(f64, f64)>,
    /// Where Play starts, as an offset from the clip's start.
    cursor: Option<Samples>,
    /// The window was the last thing clicked, so Space, Delete and Ctrl+Z are its own.
    focused: bool,
    /// The audition player, only while it plays (a second player blocks device changes).
    player: Option<Player>,
    /// What `preview` was rendered from.
    key: String,
    preview: Option<Result<Preview, String>>,
}

struct Wave {
    audio: Vec<Vec<f32>>,
    /// (min, max) of every `BLOCK` samples, per channel.
    overview: Vec<Vec<(f32, f32)>>,
}

impl Wave {
    fn new(audio: Vec<Vec<f32>>) -> Self {
        let overview = audio.iter().map(|ch| ch.chunks(BLOCK).map(span).collect()).collect();
        Wave { audio, overview }
    }

    fn frames(&self) -> usize {
        self.audio.first().map_or(0, Vec::len)
    }

    fn min_max(&self, ch: usize, a: usize, b: usize) -> (f32, f32) {
        if b - a >= BLOCK * 2 {
            let blocks = self.overview.get(ch).and_then(|o| o.get(a / BLOCK..(b / BLOCK).min(o.len())));
            return blocks.unwrap_or(&[]).iter().fold((0.0, 0.0), |(lo, hi), &(x, y)| (lo.min(x), hi.max(y)));
        }
        self.audio.get(ch).and_then(|x| x.get(a..b.min(x.len()))).map_or((0.0, 0.0), span)
    }
}

fn span(x: &[f32]) -> (f32, f32) {
    x.iter().fold((0.0, 0.0), |(lo, hi), &v| (lo.min(v), hi.max(v)))
}

struct Preview {
    /// The whole clip as it sounds, without effects.
    dry: Wave,
    result: Wave,
    /// Offset of the result's first sample from the clip's start (negative for a lead-in).
    at: Samples,
    cut: bool,
}

fn session_path(e: &Engine) -> String {
    format!("{:?}", e.path)
}

impl ClipEditor {
    pub fn open(e: &Engine, clip: ClipId) -> Option<Self> {
        let (_, c) = e.session().find_clip(clip)?;
        Some(ClipEditor {
            clip,
            source: c.source(),
            path: session_path(e),
            ops: Vec::new(),
            parts: vec![Part { from: 0, to: c.length, deleted: false }],
            history: Vec::new(),
            selected: None,
            new_track: true,
            through_mix: true,
            overwrite: false,
            view: None,
            cursor: None,
            focused: true,
            player: None,
            key: String::new(),
            preview: None,
        })
    }

    /// The parts to render; empty when nothing is deleted (cuts alone change nothing).
    fn keep(&self) -> Vec<(Samples, Samples)> {
        if self.parts.iter().all(|p| !p.deleted) {
            return Vec::new();
        }
        self.parts.iter().filter(|p| !p.deleted).map(|p| (p.from, p.to)).collect()
    }

    fn part_at(&self, x: Samples) -> Option<usize> {
        self.parts.iter().position(|p| x >= p.from && x < p.to)
    }

    fn cut(&mut self, x: Samples) {
        let Some(i) = self.part_at(x) else { return };
        let Some(p) = self.parts.get(i).copied() else { return };
        if x == p.from {
            return;
        }
        self.history.push(self.parts.clone());
        self.parts.splice(i..=i, [Part { to: x, ..p }, Part { from: x, ..p }]);
        self.selected = None;
    }

    fn set_deleted(&mut self, only: usize, deleted: bool) {
        if self.parts.get(only).is_some_and(|p| p.deleted != deleted) {
            self.history.push(self.parts.clone());
            if let Some(p) = self.parts.get_mut(only) {
                p.deleted = deleted;
            }
        }
    }

    fn keep_only(&mut self, only: usize) {
        self.history.push(self.parts.clone());
        for (i, p) in self.parts.iter_mut().enumerate() {
            p.deleted = i != only;
        }
    }

    /// Printing over the clip is always from the raw clip: the track processes it again.
    fn mixed(&self) -> bool {
        self.new_track && self.through_mix
    }

    fn refresh(&mut self, e: &Engine) {
        let s = e.session();
        let Some((_, c)) = s.find_clip(self.clip) else { return };
        let fx: Vec<_> = s.edit.values.iter().filter(|(k, _)| k.starts_with(&format!("clip_fx.{}.", self.clip.0))).collect();
        let room = if self.new_track || self.overwrite { (0, Samples::MAX) } else { soundcraft_engine::io::editor_room(s, self.clip) };
        let keep = self.keep();
        let mixed = self.mixed();
        let mixer = mixed.then(|| s.find_clip(self.clip).and_then(|(t, _)| s.track(t)).map(|t| &t.mixer));
        let key = format!("{c:?}{fx:?}{:?}{keep:?}{room:?}{mixer:?}", self.ops);
        if key == self.key {
            return;
        }
        let render = |ops: &[EditorOp], keep: &[(Samples, Samples)], room, mixed| {
            soundcraft_engine::io::editor_render(s, "clip.editor_render", self.clip, ops, keep, room, mixed).map_err(|e| e.to_string())
        };
        let preview = render(&[], &[], (0, Samples::MAX), false).and_then(|dry| {
            let out = render(&self.ops, &keep, room, mixed)?;
            Ok(Preview { dry: Wave::new(dry.audio), at: out.start - c.start, cut: out.cut, result: Wave::new(out.audio) })
        });
        self.key = key;
        self.preview = Some(preview);
        self.player = None;
    }

    /// Everything there is to see: the clip, and any lead-in or tail.
    fn extent(&self) -> (f64, f64) {
        let Some(Ok(p)) = &self.preview else { return (0.0, 1.0) };
        let from = p.at.min(0);
        let to = (p.at + p.result.frames() as Samples).max(p.dry.frames() as Samples);
        (from as f64, to.max(from + 1) as f64)
    }

    /// Zoom by `factor` keeping the sample at `anchor` still, then move by `shift` samples.
    fn set_view(&mut self, factor: f64, anchor: f64, shift: f64) {
        let (lo, hi) = self.extent();
        let (a, b) = self.view.unwrap_or((lo, hi));
        let len = ((b - a) / factor).clamp(64.0_f64.min(hi - lo), hi - lo);
        let k = ((anchor - a) / (b - a)).clamp(0.0, 1.0);
        let a = (anchor - k * len + shift).clamp(lo, (hi - len).max(lo));
        self.view = (len < hi - lo).then_some((a, a + len));
    }

    fn toggle_play(&mut self, app: &mut SoundApp) {
        if self.player.take().is_some() {
            return;
        }
        self.refresh(&app.engine);
        let Some(Ok(p)) = &self.preview else { return };
        let Some(main) = &app.player else {
            app.ui.status = "No audio engine to play through".into();
            return;
        };
        let len = p.result.frames() as Samples;
        let from = self.cursor.map_or(0, |c| c - p.at);
        let from = if from < len { from.max(0) } else { 0 };
        let mut s = Session { sample_rate: app.engine.session().sample_rate, ..Session::default() };
        let format = ChannelFormat::for_channels(p.result.audio.len().clamp(1, 2));
        let t = s.add_track(TrackKind::Audio, format, Some("Preview"));
        let buf = AudioBuffer { sample_rate: s.sample_rate.hz(), channels: p.result.audio.clone() };
        let src = soundcraft_engine::io::add_source(&mut s, "preview", buf, None, FileFormat::Wav);
        let id = s.new_clip_id();
        soundcraft_engine::edit::place_clip(&mut s, t, Clip::audio(id, "preview", src, 0, 0, len));
        let player = main.sibling(Arc::new(s));
        player.play(from, Some(len), None);
        if app.is_playing() {
            let _ = app.run("transport.stop", json!({}));
        }
        self.player = Some(player);
    }
}

/// Space, Delete and Ctrl+Z while the editor is in front. Runs before the app's own shortcuts.
pub fn keys(app: &mut SoundApp, ctx: &egui::Context) {
    let Some(mut ed) = app.clip_editor.take() else { return };
    if ed.focused && !ctx.egui_wants_keyboard_input() && app.dialogs.open.is_none() {
        let pressed = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
        if pressed(Modifiers::NONE, Key::Space) {
            ed.toggle_play(app);
        }
        // Delete and Backspace never fall through: they would delete the clip in the session.
        if (pressed(Modifiers::NONE, Key::Delete) | pressed(Modifiers::NONE, Key::Backspace))
            && let Some(i) = ed.selected
        {
            ed.set_deleted(i, true);
        }
        if !ed.history.is_empty()
            && pressed(Modifiers::COMMAND, Key::Z)
            && let Some(parts) = ed.history.pop()
        {
            ed.parts = parts;
            ed.selected = None;
        }
    }
    app.clip_editor = Some(ed);
}

pub fn show(app: &mut SoundApp, ctx: &egui::Context) {
    let Some(mut ed) = app.clip_editor.take() else { return };
    let found = app.engine.session().find_clip(ed.clip).map(|(_, c)| (c.name.clone(), c.source()));
    let Some((name, source)) = found else { return };
    if source != ed.source || session_path(&app.engine) != ed.path {
        return;
    }
    // Not while a slider is being dragged: reverb on a long clip takes a moment.
    if ed.preview.is_none() || !ctx.input(|i| i.pointer.any_down()) {
        ed.refresh(&app.engine);
    }
    if app.is_playing() || ed.player.as_ref().is_some_and(|p| !p.is_playing()) {
        ed.player = None;
    }
    let mut open = true;
    let mut commit = false;
    let shown = egui::Window::new("Clip Editor").open(&mut open).default_size(vec2(760.0, 480.0)).show(ctx, |ui| {
        top_bar(app, ui, &mut ed, &name, &mut commit);
        ui.separator();
        rows(ui, &mut ed);
        ui.separator();
        lanes(ui, &mut ed);
    });
    if let Some(w) = shown
        && let Some(at) = ctx.input(|i| i.pointer.any_pressed().then(|| i.pointer.interact_pos()).flatten())
    {
        let layer = ctx.layer_id_at(at);
        // Its own menus (add effect, a part's right-click) float above it in the foreground.
        ed.focused = layer == Some(w.response.layer_id) || layer.is_some_and(|l| l.order == egui::Order::Foreground && ed.focused);
    }
    if ed.player.is_some() {
        ctx.request_repaint();
    }
    if commit {
        let ops: Vec<_> = ed.ops.iter().map(|o| json!({"kind": o.kind.wire(), "mix": o.mix, "a": o.a, "b": o.b})).collect();
        let keep: Vec<_> = ed.keep().iter().map(|&(a, b)| json!([a, b])).collect();
        let params =
            json!({"clips": [ed.clip.0], "ops": ops, "keep": keep, "new_track": ed.new_track, "through_mix": ed.mixed(), "overwrite": ed.overwrite});
        match app.run("clip.editor_render", params) {
            Ok(v) => {
                let cut = if v["cut"] == true { " (tail cut short)" } else { "" };
                app.ui.status = format!("Rendered to {}{cut}", if ed.new_track { "the FX track" } else { "the clip" });
                // Printing to the FX track leaves the clip as it was: stay open for the next part.
                if !ed.new_track {
                    return;
                }
            }
            Err(e) => app.ui.status = e,
        }
    }
    if open {
        app.clip_editor = Some(ed);
    }
}

fn top_bar(app: &mut SoundApp, ui: &mut Ui, ed: &mut ClipEditor, name: &str, commit: &mut bool) {
    ui.horizontal(|ui| {
        let play = if ed.player.is_some() { "■ Stop" } else { "▶ Play" };
        if ui.button(play).on_hover_text("Hear the result (Space)").clicked() {
            ed.toggle_play(app);
        }
        ui.strong(name);
        let s = app.engine.session();
        if let Some((t, c)) = s.find_clip(ed.clip) {
            let channels = s.track(t).map_or(1, |x| x.channels());
            let info = format!("{:.2} s · {} ch · {} Hz", c.length as f64 / s.sample_rate.as_f64(), channels, s.sample_rate.hz());
            ui.label(egui::RichText::new(info).font(mono(11.0)));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let changed = ed.new_track || !ed.ops.is_empty() || !ed.keep().is_empty();
            let ready = changed && matches!(ed.preview, Some(Ok(_)));
            let (r, resp) = ui.allocate_exact_size(vec2(28.0, 24.0), if ready { Sense::click() } else { Sense::hover() });
            let t = Tokens::current();
            let visuals = ui.visuals();
            let color = if !ready {
                visuals.weak_text_color()
            } else if resp.hovered() {
                t.accent
            } else {
                visuals.text_color()
            };
            icons::draw(ui.painter(), r, "to_playlist", color);
            let tip = if ed.new_track { "Render to the FX track, lined up with the clip" } else { "Render over the clip" };
            *commit = resp.on_hover_text(tip).clicked();
            egui::ComboBox::from_id_salt("clip_editor_target").selected_text(if ed.new_track { "To FX track" } else { "Replace clip" }).show_ui(
                ui,
                |ui| {
                    ui.selectable_value(&mut ed.new_track, true, "To FX track");
                    ui.selectable_value(&mut ed.new_track, false, "Replace clip");
                },
            );
        });
    });
}

fn rows(ui: &mut Ui, ed: &mut ClipEditor) {
    let mut remove = None;
    let mut up = None;
    egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
        for (i, op) in ed.ops.iter_mut().enumerate() {
            ui.push_id(i, |ui| {
                ui.horizontal(|ui| {
                    if ui.small_button("×").on_hover_text("Remove").clicked() {
                        remove = Some(i);
                    }
                    if ui.add_enabled(i > 0, egui::Button::new("⬆").small()).on_hover_text("Run earlier").clicked() {
                        up = Some(i);
                    }
                    ui.add_sized(vec2(100.0, 18.0), egui::Label::new(op.kind.label()));
                    match op.kind {
                        OpKind::Gain => {
                            ui.add(egui::Slider::new(&mut op.a, -36.0..=24.0).suffix(" dB"));
                            return;
                        }
                        OpKind::Delay => {
                            ui.add(egui::Slider::new(&mut op.a, 1.0..=2000.0).suffix(" ms").logarithmic(true));
                            ui.add(egui::Slider::new(&mut op.b, 0.0..=95.0).suffix(" % fb"));
                        }
                        OpKind::ReverbRoom | OpKind::ReverbPlate | OpKind::ReverseReverb => {
                            ui.add(egui::Slider::new(&mut op.a, 0.0..=100.0).suffix(" % size"));
                        }
                        OpKind::Reverse | OpKind::OctaveDown | OpKind::OctaveUp => {}
                    }
                    let mut pct = op.mix * 100.0;
                    if ui.add(egui::Slider::new(&mut pct, 0.0..=100.0).suffix(" % mix").fixed_decimals(0)).changed() {
                        op.mix = pct / 100.0;
                    }
                });
            });
        }
    });
    if let Some(i) = remove {
        ed.ops.remove(i);
    }
    if let Some(i) = up {
        ed.ops.swap(i - 1, i);
    }
    ui.horizontal(|ui| {
        ui.menu_button("+ Add effect", |ui| {
            for kind in OpKind::ALL {
                if ui.button(kind.label()).clicked() {
                    let mut op = EditorOp::fresh(kind);
                    // On its own track the dry sound is already there: effect only.
                    if ed.new_track && kind.plugin_id().is_some() {
                        op.mix = 1.0;
                    }
                    ed.ops.push(op);
                    ui.close();
                }
            }
        });
        if ed.new_track {
            ui.checkbox(&mut ed.through_mix, "Through mix")
                .on_hover_text("On: made from the clip after the track's plugins, sends and busses. Off: from the raw clip.");
        } else {
            ui.checkbox(&mut ed.overwrite, "Tails may overwrite neighbouring clips");
        }
    });
}

/// The two waveforms on one time axis: the clip (cut and delete here) and the result.
fn lanes(ui: &mut Ui, ed: &mut ClipEditor) {
    match &ed.preview {
        Some(Ok(p)) => {
            let note = if p.cut { " · tail cut short" } else { "" };
            ui.label(
                egui::RichText::new(format!("Ctrl+click: cut · Del: delete part · Ctrl+wheel: zoom · Shift+wheel or drag: move{note}"))
                    .font(mono(11.0)),
            );
        }
        Some(Err(e)) => {
            ui.label(e);
        }
        None => return,
    }
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ui.available_height().max(180.0)), Sense::click_and_drag());
    let (lo, hi) = ed.extent();
    let (a, b) = ed.view.map_or((lo, hi), |(a, b)| (a.max(lo), b.min(hi)));
    let per_px = (b - a).max(1.0) / f64::from(r.width().max(1.0));
    let sample_at = |x: f32| a + f64::from(x - r.left()) * per_px;
    let x_of = |s: f64| r.left() + ((s - a) / per_px) as f32;

    if let Some(p) = resp.hover_pos() {
        let (zoom, scroll) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta));
        if zoom != 1.0 || scroll != egui::Vec2::ZERO {
            ed.set_view(f64::from(zoom), sample_at(p.x), -f64::from(scroll.x + scroll.y) * per_px);
        }
    }
    if resp.dragged_by(PointerButton::Primary) || resp.dragged_by(PointerButton::Middle) {
        ed.set_view(1.0, a, -f64::from(resp.drag_delta().x) * per_px);
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    }
    let pointed = |p: Pos2| sample_at(p.x).round() as Samples;
    if let Some(p) = resp.interact_pointer_pos() {
        if resp.clicked() {
            if ui.input(|i| i.modifiers.command) {
                ed.cut(pointed(p));
            } else {
                ed.selected = ed.part_at(pointed(p));
                ed.cursor = Some(pointed(p));
                ed.player = None;
            }
        }
        if resp.secondary_clicked() {
            ed.selected = ed.part_at(pointed(p));
        }
    }
    resp.context_menu(|ui| {
        let Some((i, p)) = ed.selected.and_then(|i| ed.parts.get(i).map(|p| (i, *p))) else {
            ui.close();
            return;
        };
        if p.deleted {
            if ui.button("Restore").clicked() {
                ed.set_deleted(i, false);
                ui.close();
            }
        } else if ui.button("Delete").clicked() {
            ed.set_deleted(i, true);
            ui.close();
        }
        if ed.parts.len() > 1 && ui.button("Keep only this part").clicked() {
            ed.keep_only(i);
            ui.close();
        }
    });

    let Some(Ok(preview)) = &ed.preview else { return };
    let t = Tokens::current();
    let painter = ui.painter_at(r);
    painter.rect_filled(r, 3.0, ui.visuals().extreme_bg_color);
    let (top, bottom) = r.split_top_bottom_at_fraction(0.5);
    let ink = ui.visuals().text_color();
    let faint = ui.visuals().weak_text_color();

    if let Some(p) = ed.selected.and_then(|i| ed.parts.get(i)) {
        let sel = Rect::from_x_y_ranges(x_of(p.from as f64)..=x_of(p.to as f64), top.y_range());
        painter.rect_filled(sel, 0.0, t.accent.gamma_multiply(0.22));
    }
    let deleted = |s: f64| ed.parts.iter().any(|p| p.deleted && s >= p.from as f64 && s < p.to as f64);
    draw(&painter, top, &preview.dry, 0.0, (a, per_px), |s| if deleted(s) { faint.gamma_multiply(0.35) } else { ink.gamma_multiply(0.8) });
    draw(&painter, bottom, &preview.result, preview.at as f64, (a, per_px), |_| t.accent);
    painter.hline(r.x_range(), top.bottom(), Stroke::new(1.0, faint));

    // Cuts, then the clip's own edges across both lanes.
    for p in ed.parts.iter().skip(1) {
        painter.vline(x_of(p.from as f64), top.y_range(), Stroke::new(1.0, Color32::from_rgb(240, 190, 60)));
    }
    for edge in [0, preview.dry.frames() as Samples] {
        painter.vline(x_of(edge as f64), r.y_range(), Stroke::new(1.0, faint));
    }
    let head = match &ed.player {
        Some(p) => Some(preview.at + p.position()),
        None => ed.cursor,
    };
    if let Some(x) = head {
        painter.vline(x_of(x as f64), r.y_range(), Stroke::new(1.0, ink));
    }
}

/// `wave` starting at offset `at`, in the view `(left edge, samples per point)`.
fn draw(painter: &egui::Painter, r: Rect, wave: &Wave, at: f64, (left, per_px): (f64, f64), color: impl Fn(f64) -> Color32) {
    let channels = wave.audio.len().max(1);
    let band = r.height() / channels as f32;
    let frames = wave.frames() as f64;
    for px in 0..r.width() as usize {
        let s = left + px as f64 * per_px;
        let (from, to) = (s - at, s - at + per_px);
        if to <= 0.0 || from >= frames {
            continue;
        }
        let i = from.max(0.0) as usize;
        let j = (to.min(frames) as usize).max(i + 1);
        let x = r.left() + px as f32 + 0.5;
        for ch in 0..wave.audio.len() {
            let (lo, hi) = wave.min_max(ch, i, j);
            let mid = r.top() + band * (ch as f32 + 0.5);
            let y = |v: f32| mid - v.clamp(-1.0, 1.0) * band * 0.48;
            painter.line_segment([pos2(x, y(hi)), pos2(x, y(lo) + 0.5)], Stroke::new(1.0, color(s)));
        }
    }
}
