//! Dev tool: imports a Pro Tools session as the app does and prints the clips that land on the
//! tracks whose name contains a text (start, end, source offset, muted), in order.
//! `cargo run --release -p soundcraft-engine --example ptx_import_dump -- <file.ptx> <track text>`

use soundcraft_engine::plugin_scan::{CACHE_FILE, PluginCache};
use soundcraft_engine::{Engine, ptx};

/// `RUST_LOG` set: info records go to standard error, with the time since start.
struct Stderr(std::time::Instant);
impl log::Log for Stderr {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("[{:>7} ms] {}", self.0.elapsed().as_millis(), r.args());
        }
    }
    fn flush(&self) {}
}

fn main() {
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = log::set_logger(Box::leak(Box::new(Stderr(std::time::Instant::now()))));
        log::set_max_level(log::LevelFilter::Info);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(file), Some(want)) = (args.first(), args.get(1)) else { return eprintln!("usage: <file.ptx> <track text>") };
    // `SOUNDCRAFT_CONFIG_DIR` (as the app) points at another settings directory.
    let dir = std::env::var_os("SOUNDCRAFT_CONFIG_DIR")
        .map_or_else(|| std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("SoundCraft"), std::path::PathBuf::from);
    // `SC_PROBE_EXE=<soundcraft.exe>`: plugin settings checks in child processes, as the app does (cached in the app's plugin-defaults.json).
    if let Some(exe) = std::env::var_os("SC_PROBE_EXE") {
        soundcraft_engine::ptx_settings::set_probe_exe(exe.into());
        soundcraft_engine::ptx_settings::set_probe_cache(dir.join("plugin-defaults.json"));
    }
    if let Some(c) = PluginCache::load(&dir.join(CACHE_FILE)) {
        c.apply_to_hosts();
    }
    let mut e = Engine::new(Default::default());
    let began = std::time::Instant::now();
    let missing = ptx::open_ptx(&mut e, file).expect("import");
    log::info!("open_ptx {} ms", began.elapsed().as_millis());
    println!("missing files: {}", missing.len());
    for m in e.messages.iter().filter(|m| m.contains("Pro Tools")) {
        println!("{m} rate {}", e.session().sample_rate.hz());
    }
    let s = e.session();
    // `--mix`: each track's pan and inserts, then the plugins that were missing.
    if want == "--mix" {
        for t in &s.tracks {
            let ins: Vec<String> = t.mixer.inserts.iter().flatten().map(|i| i.plugin.clone()).collect();
            println!("{:<28} pan {:?} inserts {ins:?}", t.name, t.mixer.pan);
        }
        for m in &e.missing_plugins {
            let on: Vec<String> =
                m.targets.iter().filter_map(|(id, slot)| s.tracks.iter().find(|t| t.id == *id).map(|t| format!("{}@{slot:?}", t.name))).collect();
            println!("missing plugin {} x{} {on:?}", m.name, m.targets.len());
        }
        return;
    }
    // `--auto`: each track's automation lanes, then the automation kept for missing plugins.
    if want == "--auto" {
        // `SC_SUB=<installed plugin name>`: puts it in place of every missing plugin that has automation.
        if let Ok(sub) = std::env::var("SC_SUB") {
            let id = ptx::installed_plugins().into_iter().find(|(_, n)| *n == sub).expect("no such plugin").0;
            let info = soundcraft_engine::cmd::plugin_info(&id).expect("info");
            println!("{sub} params: {:?}", info.params.iter().map(|p| (p.id, p.name, p.min, p.max)).collect::<Vec<_>>());
            for m in e.missing_plugins.clone() {
                for (track, slot, lanes) in &m.lanes {
                    ptx::insert_plugin_with_lanes(&mut e, *track, *slot, &id, lanes);
                }
            }
        }
        let p = ptx::parse(&ptx::decode(&std::fs::read(file).unwrap()));
        for (i, n) in p.active.iter().enumerate().filter(|(_, n)| n.contains("dup6.04") || n.contains("lil bruh")) {
            println!("route {n} kind {:?} {:?}", p.kinds.get(i), p.routes.get(i));
        }
        let s = e.session();
        for t in &s.tracks {
            for (i, ins) in t.mixer.inserts.iter().enumerate() {
                if let Some(ins) = ins.as_ref().filter(|x| x.plugin.contains("4149526D")) {
                    println!("air {} slot {i} {} {:?}", t.name, ins.plugin, ins.params);
                }
            }
        }
        for t in s.tracks.iter().filter(|t| t.name.contains("dup2.01")) {
            println!("track {} kind {:?} input {:?} output {:?}", t.name, t.kind, t.mixer.input, t.mixer.output);
        }
        for t in &s.tracks {
            for l in &t.automation {
                let pts: Vec<String> = l.points.iter().map(|p| format!("{}:{:.3}", p.at, p.value)).collect();
                println!("{:<28} {} {}", t.name, l.param.id(), pts.join(" "));
            }
        }
        for m in &e.missing_plugins {
            for (_, slot, lanes) in &m.lanes {
                for l in lanes {
                    println!("missing {} @{slot:?} {} {:?}", m.name, l.name, l.points);
                }
            }
        }
        return;
    }
    // `--tails`: unmuted clips that play their source to its very end (a whole take's tail).
    if want == "--tails" {
        for t in &s.tracks {
            let Some(pl) = t.playlist() else { continue };
            for c in pl.clips.iter().filter(|c| !c.muted) {
                let frames = c.source().and_then(|id| s.source(id)).map_or(0, |x| x.frames);
                let end = c.source_offset() + c.length;
                if frames > 0 && end as u64 >= frames {
                    println!(
                        "{:<28} {:>9}..{:>9} plays {:>7} of {:>7} from {:>7} {}",
                        t.name,
                        c.start,
                        c.start + c.length,
                        c.length,
                        frames,
                        c.source_offset(),
                        c.name
                    );
                }
            }
        }
        return;
    }
    for t in s.tracks.iter().filter(|t| t.name.to_lowercase().contains(&want.to_lowercase())) {
        println!("== {}", t.name);
        let Some(pl) = t.playlist() else { continue };
        for c in &pl.clips {
            println!(
                "  {:>9}..{:>9} len {:>8} src-off {:>8} {}{}",
                c.start,
                c.start + c.length,
                c.length,
                c.source_offset(),
                c.name,
                if c.muted { " (muted)" } else { "" }
            );
        }
    }
}
