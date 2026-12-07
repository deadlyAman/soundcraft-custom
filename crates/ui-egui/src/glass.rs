//! Liquid Glass behind every floating surface: windows, dialogs, menus, context menus, combo-box
//! lists, popups and tooltips. The painter (`egui_wgpu::glass`) draws it; this module decides where.
//!
//! While glass is on, the floating layer's style (`window_fill`, rim, shadows) is see-through, with
//! [`FILL`] as the frame fill. At the end of each frame [`end_frame`] looks at every floating layer
//! and, when it starts with a frame drawn with that fill, puts a glass marker right before it.
//! Unframed overlays (drag ghosts, drop previews) and frames with their own fill get none.
//! Preferences > Appearance > Liquid Glass turns it all off: opaque surfaces, no markers.

use std::sync::atomic::{AtomicBool, Ordering};

use egui::{Color32, Frame, Order, Rect, Shape, layers::ShapeIdx};

/// The frame fill that asks for glass: black at 1/255, so it is invisible on its own.
pub const FILL: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 1);

static ENABLED: AtomicBool = AtomicBool::new(true);
/// Whether the context's style currently has the see-through floating layer.
static STYLED: AtomicBool = AtomicBool::new(false);

/// Glass is drawn: the painter can and Preferences > Appearance > Liquid Glass is on.
pub fn on() -> bool {
    egui_wgpu::glass::available() && ENABLED.load(Ordering::Relaxed)
}

/// At the start of a frame, before anything is drawn: follow the preference, restyling the floating
/// layer when glass just came on or went off.
pub fn begin_frame(ctx: &egui::Context, enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
    if on() != STYLED.load(Ordering::Relaxed) {
        crate::theme::apply_palette(ctx, crate::theme::active_palette());
    }
}

/// Called by the theme after it set the opaque floating layer: makes it see-through while glass is on.
pub(crate) fn style(v: &mut egui::Visuals) {
    let on = on();
    STYLED.store(on, Ordering::Relaxed);
    if on {
        v.window_fill = FILL;
        v.window_stroke = egui::Stroke::NONE;
        v.window_shadow = egui::Shadow::NONE;
        v.popup_shadow = egui::Shadow::NONE;
    }
}

/// Glass behind a panel of the main window: everything painted before this call (the playlist) shows
/// blurred through `rect`; what the panel paints after it sits on the glass. No-op with glass off.
pub fn panel(painter: &egui::Painter, rect: Rect) {
    if !on() || !rect.is_positive() {
        return;
    }
    let dark = painter.ctx().global_style().visuals.dark_mode;
    painter.add(Shape::Callback(egui_wgpu::glass::marker(egui_wgpu::glass::GlassMarker { rect, radius: 0.0, dark, reduce_transparency: false })));
    // A lighter veil than a floating surface gets: the panel is meant to show what is behind it.
    painter.add(Shape::rect_filled(rect, 0.0, Color32::from_black_alpha(if dark { 14 } else { 5 })));
}

/// A panel fill that lets the glass behind it show: scaled toward clear while glass is on.
pub fn tint(c: Color32) -> Color32 {
    if on() { c.gamma_multiply(0.22) } else { c }
}

/// A well behind the controls of a glass panel: nearly clear while glass is on.
pub fn well(c: Color32) -> Color32 {
    if on() { c.gamma_multiply(0.07) } else { c }
}

static IN_PANEL: AtomicBool = AtomicBool::new(false);

/// Marks that the glass panel's controls are being drawn (the edit window's track headers), so
/// shared widgets such as empty insert slots can go see-through there and stay opaque elsewhere.
pub fn set_in_panel(on: bool) {
    IN_PANEL.store(on, Ordering::Relaxed);
}

/// An empty slot's fill: see-through inside the glass panel, unchanged anywhere else.
pub fn slot_fill(c: Color32) -> Color32 {
    if IN_PANEL.load(Ordering::Relaxed) && on() { c.gamma_multiply(0.3) } else { c }
}

/// A window frame with the opaque floating look, for windows that never get glass (plugin windows).
pub fn opaque_window(style: &egui::Style) -> Frame {
    let mut v = style.visuals.clone();
    crate::theme::floating_layer(&mut v);
    Frame::window(style).fill(v.window_fill).stroke(v.window_stroke).shadow(v.window_shadow)
}

/// A popup frame with the opaque floating look (drag labels over the channel area).
pub fn opaque_popup(style: &egui::Style) -> Frame {
    let mut v = style.visuals.clone();
    crate::theme::floating_layer(&mut v);
    Frame::popup(style).fill(v.window_fill).stroke(v.window_stroke).shadow(v.popup_shadow)
}

/// At the end of a frame (of each viewport), after every window and popup is drawn: a glass marker
/// before each visible floating surface.
pub fn end_frame(ctx: &egui::Context) {
    if !on() {
        return;
    }
    let screen = ctx.content_rect();
    let dark = ctx.global_style().visuals.dark_mode;
    let layers: Vec<egui::LayerId> =
        ctx.memory(|m| m.layer_ids().filter(|l| matches!(l.order, Order::Middle | Order::Foreground | Order::Tooltip)).collect());
    ctx.graphics_mut(|g| {
        for layer in layers {
            let Some(list) = g.get_mut(layer) else { continue };
            let Some((i, rect, radius)) = list.all_entries().enumerate().find(|(_, c)| !matches!(c.shape, Shape::Noop)).and_then(|(i, c)| {
                let (rect, radius) = surface(&c.shape)?;
                visible(rect, c.clip_rect, screen).then_some((i, rect, radius))
            }) else {
                continue;
            };
            let marker = egui_wgpu::glass::marker(egui_wgpu::glass::GlassMarker { rect, radius, dark, reduce_transparency: false });
            list.mutate_shape(ShapeIdx(i), |c| {
                let frame = std::mem::replace(&mut c.shape, Shape::Noop);
                c.shape = Shape::Vec(vec![Shape::Callback(marker), shade(rect, radius, dark), frame]);
            });
        }
    });
}

/// A darkening veil over the glass, so text and controls read on any content behind it.
fn shade(rect: Rect, radius: f32, dark: bool) -> Shape {
    let alpha = if dark { 40 } else { 12 };
    Shape::rect_filled(rect, radius, Color32::from_black_alpha(alpha))
}

/// The outer rect and corner radius of a frame drawn with [`FILL`] (on its own or after its shadow).
/// A fading surface's fill is scaled toward zero, so any near-clear black counts.
fn surface(shape: &Shape) -> Option<(Rect, f32)> {
    match shape {
        Shape::Rect(r) if r.fill.a() <= FILL.a() && r.fill.r() == 0 && r.fill.g() == 0 && r.fill.b() == 0 && r.corner_radius.nw > 0 => {
            Some((r.rect, f32::from(r.corner_radius.nw)))
        }
        Shape::Vec(v) => v.last().and_then(surface),
        _ => None,
    }
}

/// Worth a marker: a real area that shows on screen.
fn visible(rect: Rect, clip: Rect, screen: Rect) -> bool {
    rect.is_positive() && rect.intersects(clip) && rect.intersects(screen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CornerRadius, Stroke, StrokeKind, epaint::RectShape, pos2};

    fn frame(fill: Color32, radius: u8) -> Shape {
        Shape::Rect(RectShape::new(
            Rect::from_min_max(pos2(10.0, 20.0), pos2(110.0, 80.0)),
            CornerRadius::same(radius),
            fill,
            Stroke::NONE,
            StrokeKind::Inside,
        ))
    }

    #[test]
    fn only_glass_frames_are_surfaces() {
        let r = Rect::from_min_max(pos2(10.0, 20.0), pos2(110.0, 80.0));
        assert_eq!(surface(&frame(FILL, 12)), Some((r, 12.0)));
        // Half faded in: the fill's alpha rounds to zero.
        assert_eq!(surface(&frame(Color32::TRANSPARENT, 10)), Some((r, 10.0)));
        // After its shadow.
        assert_eq!(surface(&Shape::Vec(vec![Shape::Noop, frame(FILL, 6)])), Some((r, 6.0)));
        // An opaque frame, or a square transparent one (an unframed overlay), is not.
        assert_eq!(surface(&frame(Color32::from_gray(40), 12)), None);
        assert_eq!(surface(&frame(Color32::TRANSPARENT, 0)), None);
        assert_eq!(surface(&Shape::Noop), None);
    }

    #[test]
    fn hidden_surfaces_get_no_marker() {
        let screen = Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0));
        let r = Rect::from_min_max(pos2(10.0, 20.0), pos2(110.0, 80.0));
        assert!(visible(r, Rect::EVERYTHING, screen));
        assert!(!visible(Rect::from_min_max(pos2(10.0, 20.0), pos2(10.0, 80.0)), Rect::EVERYTHING, screen));
        assert!(!visible(r.translate(egui::vec2(900.0, 0.0)), Rect::EVERYTHING, screen));
        assert!(!visible(r, Rect::from_min_max(pos2(300.0, 300.0), pos2(400.0, 400.0)), screen));
    }
}
