//! The offer to recover unsaved work an earlier run left in the autosave folder.

use crate::SoundApp;
use crate::theme::{Tokens, bold};
use egui::{Align2, vec2};

/// Offer the newest leftover autosave, one at a time.
pub fn show(app: &mut SoundApp, ctx: &egui::Context) {
    let Some(left) = app.leftovers.first().cloned() else { return };
    let mut open = true;
    let mut recover = None;
    egui::Window::new(egui::RichText::new("Recover Unsaved Work").font(bold(13.0)))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, vec2(0.0, -80.0))
        .show(ctx, |ui| {
            let age = left.saved.elapsed().map_or_else(|_| "recently".into(), |d| ago(d.as_secs()));
            let what = if left.recording { "unsaved changes and an unfinished recording" } else { "unsaved changes" };
            let from = if left.zip_home.is_some() { "This zipped session, " } else { "" };
            ui.label(format!("{from}“{}” has {what} from an earlier run, autosaved {age}.", left.name));
            ui.separator();
            ui.horizontal(|ui| {
                let (no, yes) = if left.zip_home.is_some() { ("Delete from Temp", "Load Autosave") } else { ("Discard", "Recover") };
                if ui.button(no).clicked() {
                    recover = Some(false);
                }
                let recover_button = egui::Button::new(egui::RichText::new(yes).strong()).fill(Tokens::current().accent_dark);
                if ui.add_enabled(!app.engine.transport.recording, recover_button).on_disabled_hover_text("Stop recording first").clicked() {
                    recover = Some(true);
                }
            });
        });
    if !open || recover.is_some() {
        app.leftovers.retain(|l| *l != left);
    }
    match recover {
        Some(true) => app.recover(&left),
        Some(false) => {
            soundcraft_engine::autosave::discard(&left);
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(dir) = &left.zip_home
                && let Err(e) = crate::zip_session::delete_unpacked(dir)
            {
                app.ui.status = e;
            }
        }
        None => {}
    }
}

fn ago(secs: u64) -> String {
    let (n, unit) = match secs {
        0..60 => return "less than a minute ago".into(),
        60..3_600 => (secs / 60, "minute"),
        3_600..86_400 => (secs / 3_600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}
