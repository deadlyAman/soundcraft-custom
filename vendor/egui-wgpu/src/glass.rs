//! SoundCraft patch: Liquid Glass behind menus and popups, drawn with the `liquid-rust` crate.
//!
//! egui draws the whole frame into the window in one pass, with nothing for glass to refract.
//! The UI puts a [`GlassMarker`] in the paint list right before a popup's items. The painter
//! (see `winit.rs`) then draws everything before the marker into an offscreen texture, lets
//! liquid-rust draw the glass over it, and draws the popup's items on top. With no markers the
//! frame is drawn exactly as before.

// The painter that uses most of this is behind the `winit` feature.
#![cfg_attr(not(feature = "winit"), allow(dead_code))]

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use epaint::{ClippedPrimitive, Primitive, emath::Rect};

use crate::renderer::{Renderer as EguiRenderer, ScreenDescriptor};

/// Glass wanted under the popup whose items follow this marker in the paint list.
#[derive(Clone, Copy, Debug)]
pub struct GlassMarker {
    /// The popup's outer rectangle, in points.
    pub rect: Rect,
    /// Corner radius in points.
    pub radius: f32,
    /// Dark colour scheme.
    pub dark: bool,
    /// Reduce Transparency: frostier, more opaque glass.
    pub reduce_transparency: bool,
}

/// A paint callback that carries a [`GlassMarker`]. Add it as a shape at the start of a popup.
pub fn marker(m: GlassMarker) -> epaint::PaintCallback {
    epaint::PaintCallback {
        rect: m.rect,
        callback: Arc::new(m),
    }
}

static AVAILABLE: AtomicBool = AtomicBool::new(false);

/// Whether the painter can draw glass. The UI keeps its opaque popups when this is false.
pub fn available() -> bool {
    AVAILABLE.load(Ordering::Relaxed)
}

pub(crate) fn set_available(on: bool) {
    AVAILABLE.store(on, Ordering::Relaxed);
}

static COPY_DST_OK: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_copy_dst_ok(on: bool) {
    COPY_DST_OK.store(on, Ordering::Relaxed);
}

pub(crate) fn copy_dst_ok() -> bool {
    COPY_DST_OK.load(Ordering::Relaxed)
}

/// `(index in the paint list, marker)` for every marker in the list.
pub(crate) fn markers(prims: &[ClippedPrimitive]) -> Vec<(usize, GlassMarker)> {
    prims
        .iter()
        .enumerate()
        .filter_map(|(i, p)| match &p.primitive {
            Primitive::Callback(cb) => cb.callback.downcast_ref::<GlassMarker>().map(|m| (i, *m)),
            Primitive::Mesh(_) => None,
        })
        .collect()
}

struct Offscreen {
    texture: wgpu::Texture,
    /// Same format as the window: what egui draws into.
    draw: wgpu::TextureView,
    /// The sRGB view of the same texture: what liquid-rust reads and writes.
    srgb: wgpu::TextureView,
}

pub(crate) struct GlassState {
    /// One liquid-rust renderer per marker of a frame, made as needed: a renderer's uniforms are
    /// written through the queue, so reusing one for a second glass in the same command encoder
    /// would draw both with the last glass's shape.
    renderers: Vec<liquid_rust::Renderer>,
    format: wgpu::TextureFormat,
    srgb_format: wgpu::TextureFormat,
    size: (u32, u32),
    tex: Vec<Offscreen>,
}

impl GlassState {
    pub(crate) fn new(format: wgpu::TextureFormat) -> Self {
        let srgb_format = format.add_srgb_suffix();
        Self {
            renderers: Vec::new(),
            format,
            srgb_format,
            size: (0, 0),
            tex: Vec::new(),
        }
    }

    fn ensure(&mut self, device: &wgpu::Device, size: (u32, u32)) {
        if self.size == size && self.tex.len() == 2 {
            return;
        }
        self.size = size;
        self.tex = (0..2)
            .map(|_| {
                let texture = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("egui_glass_offscreen"),
                    size: wgpu::Extent3d {
                        width: size.0,
                        height: size.1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[self.srgb_format],
                });
                let draw = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let srgb = texture.create_view(&wgpu::TextureViewDescriptor {
                    format: Some(self.srgb_format),
                    ..Default::default()
                });
                Offscreen {
                    texture,
                    draw,
                    srgb,
                }
            })
            .collect();
    }

    /// Draws the frame in segments split at the markers, with glass between them, and copies the
    /// result into `target` (which needs `COPY_DST`).
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn paint(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        egui: &EguiRenderer,
        prims: &[ClippedPrimitive],
        marks: &[(usize, GlassMarker)],
        screen: &ScreenDescriptor,
        clear: [f32; 4],
        target: &wgpu::Texture,
    ) {
        let size = (screen.size_in_pixels[0], screen.size_in_pixels[1]);
        self.ensure(device, size);

        // Segment k runs from `starts[k]` up to the next marker (or the end).
        let mut bounds = vec![0usize];
        for (i, _) in marks {
            bounds.push(i + 1);
        }
        let mesh_count = |upto: usize| {
            prims[..upto]
                .iter()
                .filter(|p| matches!(p.primitive, Primitive::Mesh(_)))
                .count()
        };

        let mut cur = 0usize;
        for k in 0..=marks.len() {
            let start = bounds[k];
            let end = marks.get(k).map_or(prims.len(), |(i, _)| *i);
            let load = if k == 0 {
                wgpu::LoadOp::Clear(wgpu::Color {
                    r: f64::from(clear[0]),
                    g: f64::from(clear[1]),
                    b: f64::from(clear[2]),
                    a: f64::from(clear[3]),
                })
            } else {
                wgpu::LoadOp::Load
            };
            {
                let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("egui_glass_segment"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &self.tex[cur].draw,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load,
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                egui.render_from(
                    &mut pass.forget_lifetime(),
                    &prims[start..end],
                    screen,
                    mesh_count(start),
                );
            }
            let Some((_, m)) = marks.get(k) else { break };

            let mut scene = liquid_rust::Scene::new();
            scene.physics = false;
            scene.appearance.dark = m.dark;
            scene.appearance.reduce_transparency = m.reduce_transparency;
            // 0 = ultra clear, 0.5 = Apple default: a little clearer than the default.
            scene.appearance.transparency = 0.3;
            scene.add(
                liquid_rust::Glass::new(liquid_rust::Rect::new(
                    m.rect.min.x,
                    m.rect.min.y,
                    m.rect.width(),
                    m.rect.height(),
                ))
                .shape(liquid_rust::Shape::Rounded(m.radius))
                .material(liquid_rust::Material::regular()),
            );
            scene.update(1.0 / 60.0);
            let next = 1 - cur;
            while self.renderers.len() <= k {
                self.renderers.push(liquid_rust::Renderer::new(device, self.srgb_format));
            }
            let Some(renderer) = self.renderers.get_mut(k) else { break };
            renderer.render(
                device,
                queue,
                encoder,
                &liquid_rust::Frame {
                    content: &self.tex[cur].srgb,
                    target: &self.tex[next].srgb,
                    size,
                    scale: screen.pixels_per_point,
                    content_changed: true,
                },
                &scene,
            );
            cur = next;
        }

        encoder.copy_texture_to_texture(
            self.tex[cur].texture.as_image_copy(),
            target.as_image_copy(),
            wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
        );
    }
}
