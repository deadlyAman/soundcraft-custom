//! Manual smoke test against the VST2 plugins installed on this machine:
//! `cargo run -p soundcraft-vst2-host --example smoke -- [name filter]`. Scans, creates each
//! matching plugin, runs a sine through it, and round-trips its state. Plays no audio.

fn main() {
    let filter = std::env::args().nth(1).unwrap_or_default().to_lowercase();
    if filter == "scan" {
        for f in soundcraft_vst2_host::scan::find_bundles(&soundcraft_vst2_host::scan::default_search_paths()) {
            println!("probing {}", f.display());
            match soundcraft_vst2_host::load_bundle(&f) {
                Ok(v) => println!("  ok: {:?}", v.iter().map(|d| d.name.as_str()).collect::<Vec<_>>()),
                Err(e) => println!("  err: {e}"),
            }
        }
        return;
    }
    let list = if filter.ends_with(".dll") {
        let l = soundcraft_vst2_host::load_bundle(std::path::Path::new(&filter)).unwrap_or_default();
        soundcraft_vst2_host::set_scanned(l.clone());
        l
    } else {
        soundcraft_vst2_host::scan()
    };
    println!("{} VST2 plugins", list.len());
    for d in list.iter().filter(|d| filter.ends_with(".dll") || d.name.to_lowercase().contains(&filter)) {
        print!("{} ({}) {:?}: ", d.name, d.id, d.category);
        let Some(mut p) = soundcraft_vst2_host::create(&d.id) else {
            println!("create failed");
            continue;
        };
        p.prepare(48_000.0, 512, 2);
        let params = p.info().params.len();
        let mut io: Vec<Vec<f32>> = (0..2).map(|_| (0..512).map(|i| (i as f32 * 0.05).sin() * 0.5).collect()).collect();
        let before = io[0].clone();
        for _ in 0..8 {
            p.process(&mut io, 512);
        }
        let changed = io[0].iter().zip(&before).any(|(a, b)| (a - b).abs() > 1e-6);
        let finite = io.iter().flatten().all(|v| v.is_finite());
        let state = p.save_state();
        let restored = state.as_ref().is_some_and(|s| p.load_state(s));
        println!(
            "params {params}, latency {}, output changed {changed}, finite {finite}, state {} bytes, restored {restored}, editor {}",
            p.latency(),
            state.as_ref().map_or(0, Vec::len),
            p.editor().is_some()
        );
    }
}
