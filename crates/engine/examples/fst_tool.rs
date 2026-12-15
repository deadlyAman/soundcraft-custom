//! Dev tool for FL Studio presets (`.fst`).
//! - `fst_tool dump <file.fst>...`: the plugins each preset holds, their ids and state sizes.
//! - `fst_tool export <session> <track name> <out.fst>`: opens a session (`.scraft`, `.ptx`,
//!   `.flp`) as the app does and saves the track's inserts as an FL Studio mixer preset.
//!
//! `SC_FST_SLOT=<slot>=<plugin id>` puts a plugin (at its defaults) in a slot before saving.
//! `SC_PLUGIN_CACHE=<plugin-cache.json>` is the plugin scan to match against (default: the data
//! folder's `Documents/SoundCraft/Cache`); `SC_PROBE_EXE=<soundcraft.exe>` checks Pro Tools
//! settings that need it in child processes, as the app does.

use serde_json::json;
use soundcraft_engine::plugin_scan::PluginCache;
use soundcraft_engine::{Engine, fst};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("dump") => {
            for path in &args[1..] {
                let bytes = std::fs::read(path).expect("read");
                match fst::parse(&bytes) {
                    Ok(f) => {
                        println!("{path}: {} preset {:?}", if f.mixer { "mixer" } else { "plugin" }, f.name);
                        for p in &f.plugins {
                            println!(
                                "  slot {:?} {:<28} {:<44} state {:?}",
                                p.slot,
                                p.name,
                                p.id.as_deref().unwrap_or("-"),
                                p.state.as_ref().map(Vec::len)
                            );
                        }
                    }
                    Err(e) => println!("{path}: {e}"),
                }
            }
        }
        Some("rewrite") => {
            // `rewrite <in.fst> <out.fst>`: reads a mixer preset and writes it again (current layout).
            let (Some(input), Some(out)) = (args.get(1), args.get(2)) else { return eprintln!("usage: rewrite <in.fst> <out.fst>") };
            load_cache();
            let f = fst::parse(&std::fs::read(input).expect("read")).expect("parse");
            let chain: Vec<(usize, fst::Described, Option<Vec<u8>>)> =
                f.plugins.iter().filter_map(|p| Some((p.slot?, fst::describe(p.id.as_deref()?)?, p.state.clone()))).collect();
            std::fs::write(out, fst::write_mixer(&f.name, &chain).expect("write")).expect("save");
            println!("{} plugins", chain.len());
        }
        Some("export") => {
            let (Some(session), Some(track), Some(out)) = (args.get(1), args.get(2), args.get(3)) else {
                return eprintln!("usage: export <session> <track name> <out.fst>");
            };
            load_cache();
            if let Some(exe) = std::env::var_os("SC_PROBE_EXE") {
                soundcraft_engine::ptx_settings::set_probe_exe(exe.into());
            }
            let mut e = Engine::new(Default::default());
            let missing = soundcraft_engine::io::open_session(&mut e, session).expect("open");
            eprintln!("missing files: {}", missing.len());
            let tid = e.session().track_by_name(track).unwrap_or_else(|| panic!("no track named {track}")).id;
            // `SC_FST_SLOT=<slot>=<plugin id>[,...]`: puts that plugin (at its defaults) in the slot first.
            for spec in std::env::var("SC_FST_SLOT").unwrap_or_default().split(',').filter(|s| !s.is_empty()) {
                let (slot, id) = spec.split_once('=').expect("<slot>=<plugin id>");
                let slot: usize = slot.parse().expect("slot");
                if let Some(cell) = e.session_mut().track_mut(tid).and_then(|t| t.mixer.inserts.get_mut(slot)) {
                    *cell = Some(soundcraft_model::Insert::new(id));
                }
            }
            let t = e.session().track(tid).expect("track");
            let chain: Vec<String> = t
                .mixer
                .inserts
                .iter()
                .map(|i| i.as_ref().map_or("-".into(), |i| format!("{} ({} B)", i.plugin, i.state_bytes().map_or(0, |s| s.len()))))
                .collect();
            eprintln!("{track}: {chain:#?}");
            let id = t.id.0;
            match e.execute("mix.export_fst", &json!({"track": id, "path": out})) {
                Ok(v) => println!("{v}"),
                Err(err) => eprintln!("export: {err}"),
            }
        }
        _ => eprintln!("usage: fst_tool dump <file.fst>... | export <session> <track name> <out.fst>"),
    }
}

fn load_cache() {
    let cache = std::env::var_os("SC_PLUGIN_CACHE").map_or_else(
        || std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Documents/SoundCraft/Cache/plugin-cache.json"),
        std::path::PathBuf::from,
    );
    PluginCache::load(&cache).expect("plugin cache").apply_to_hosts();
}
