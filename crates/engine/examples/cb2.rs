//! Temporary bench: creates instances round-robin of the comma-separated plugin `names`, `count` in all,
//! keeping them alive, and prints each creation's wall and thread-CPU time.
use soundcraft_engine::plugin_scan::{CACHE_FILE, PluginCache};
use soundcraft_engine::ptx;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let names: Vec<&str> = args.first().expect("names").split(',').collect();
    let count: usize = args.get(1).and_then(|c| c.parse().ok()).unwrap_or(100);
    let dir = std::env::var_os("SOUNDCRAFT_CONFIG_DIR").map(std::path::PathBuf::from).expect("config dir");
    PluginCache::load(&dir.join(CACHE_FILE)).expect("no plugin cache").apply_to_hosts();
    let installed = ptx::installed_plugins();
    let ids: Vec<String> =
        names.iter().map(|n| installed.iter().find(|(_, x)| x == n).map(|(i, _)| i.clone()).unwrap_or_else(|| panic!("not installed {n}"))).collect();
    let with_state = std::env::var_os("WITH_STATE").is_some();
    let states: Vec<Option<Vec<u8>>> = ids
        .iter()
        .map(|id| soundcraft_mix::create_instance(id, None, 48_000.0, 512, 2).and_then(|mut n| n.plugin.save_state()).filter(|_| with_state))
        .collect();
    let mut keep = Vec::new();
    let t00 = std::time::Instant::now();
    for i in 0..count {
        let k = i % ids.len();
        let t = std::time::Instant::now();
        let n = soundcraft_mix::create_instance(&ids[k], states[k].as_deref(), 48_000.0, 512, 2).expect("create");
        let te = std::time::Instant::now();
        let mut n = n;
        let ed = n.plugin.editor();
        let sr = n.plugin.state_reader().is_some();
        let e_us = te.elapsed().as_micros();
        keep.push((n, ed));
        if i % 5 == 0 || i + 1 == count {
            println!("{i} {} wall {} us editor+sr {} us {sr} (total {} s)", names[k], t.elapsed().as_micros() - e_us, e_us, t00.elapsed().as_secs());
        }
    }
    std::process::abort();
}
