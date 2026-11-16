# vendor/

## egui-wgpu 0.36.2 (MIT OR Apache-2.0)

A copy of upstream egui-wgpu, used through `[patch.crates-io]` in the root `Cargo.toml`, with Liquid Glass
behind menus. Excluded from the workspace, so `cargo xtask ci` and clippy do not lint it. When eframe is
upgraded, take the new egui-wgpu and re-apply these changes:

- `src/glass.rs` (new): `GlassMarker`, `marker()`, `available()`, and `GlassState`, which draws the frame in
  segments split at the markers and lets `liquid-rust` (0.2.6, pinned) draw the glass between them, with
  one liquid-rust renderer per marker (a renderer's uniforms go through the queue, so one renderer used
  twice in an encoder draws every glass with the last shape).
- `src/lib.rs`: `pub mod glass;`
- `src/renderer.rs`: `render_from(.., skip_meshes)` (`render` calls it with 0); `update_buffers` ignores markers.
- `src/winit.rs`: a `glass` field on `Painter`; surface usage adds `COPY_DST` when supported; the render pass is
  replaced by `GlassState::paint` when the paint list has markers (and no MSAA / depth buffer).
  A frame without markers takes the unchanged render pass; after 120 such frames in a row
  (`GLASS_IDLE_FRAMES`, field `glass_idle`) the painter drops `glass` (offscreen textures and the
  liquid-rust renderers) and recreates it when markers return.
- `src/capture.rs`: the capture texture adds `COPY_DST`.
- `Cargo.toml`: the `liquid-rust` dependency.

The UI side is `crates/ui-egui/src/glass.rs`: while glass is on, the floating layer's style is
see-through and, at the end of each frame, every window, menu, popup or tooltip whose frame was drawn
with that style gets a marker. Preferences > Appearance > Liquid Glass turns it off (opaque surfaces,
no markers).
