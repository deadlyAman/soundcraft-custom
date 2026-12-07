//! Dev tool: incremental plugin scan (as Setup > Plugin Scanner), probing in child processes of
//! `<soundcraft.exe>`, saved to the app's `plugin-cache.json`.
//! `cargo run -p soundcraft-engine --example plugin_rescan -- <soundcraft.exe>`
use soundcraft_engine::plugin_scan::*;
use std::sync::{Arc, atomic::AtomicBool};

fn main() {
    let exe = std::env::args().nth(1).expect("usage: <soundcraft.exe>");
    let dir = std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("SoundCraft");
    let old = PluginCache::load(&dir.join(CACHE_FILE)).unwrap_or_default();
    let settings = ScanSettings::load(&dir.join("plugin-scan.json"));
    let list: ListFn = Arc::new(|d: &[(Format, std::path::PathBuf)]| list_candidates(d));
    let probe = child_probe(exe.into(), std::time::Duration::from_secs(60));
    let (cache, sum) = run_scan(&old, &search_dirs(&settings.extra_dirs), false, &list, &probe, &AtomicBool::new(false), |i, n, p| {
        eprintln!("{i}/{n} {}", p.display())
    });
    println!("{sum:?}");
    cache.save(&dir.join(CACHE_FILE)).expect("save");
}
