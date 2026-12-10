//! Dev tool: a plugin's fresh state (or a state file loaded and saved back) written to a file.
//! `cargo run -p soundcraft-engine --example state_dump -- "<name>" <out file> [state file]`
use soundcraft_engine::plugin_scan::{CACHE_FILE, PluginCache};
use soundcraft_engine::ptx;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("SoundCraft");
    PluginCache::load(&dir.join(CACHE_FILE)).expect("no plugin cache").apply_to_hosts();
    let id = ptx::installed_plugins().into_iter().find(|(_, n)| *n == args[0]).map(|(i, _)| i).expect("not installed");
    let state = args.get(2).map(|f| std::fs::read(f).expect("read"));
    let mut n = soundcraft_mix::create_instance(&id, state.as_deref(), 48_000.0, 512, 2).expect("cannot create");
    println!("refused {}", n.refused_state);
    std::fs::write(&args[1], n.plugin.save_state().expect("no state")).expect("write");
}
