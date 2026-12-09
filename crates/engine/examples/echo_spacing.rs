//! Dev tool: an impulse through a plugin loaded with a state file, host playing at given tempos;
//! prints where the echoes land (ms and in quarter notes).
//! `cargo run -p soundcraft-engine --example echo_spacing -- "<name>" <state file> <bpm>...`
use soundcraft_engine::plugin_scan::{CACHE_FILE, PluginCache};
use soundcraft_engine::ptx;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("SoundCraft");
    PluginCache::load(&dir.join(CACHE_FILE)).expect("no plugin cache").apply_to_hosts();
    let id = ptx::installed_plugins().into_iter().find(|(_, n)| *n == args[0]).map(|(i, _)| i).expect("not installed");
    // `-`: no state (the plugin's own defaults).
    let state = (args[1] != "-").then(|| std::fs::read(&args[1]).expect("read"));
    let sr = 48_000.0f64;
    for bpm in args[2..].iter().map(|b| b.parse::<f64>().unwrap()) {
        let mut n = soundcraft_mix::create_instance(&id, state.as_deref(), sr as f32, 512, 2).expect("cannot create");
        if let Ok(ids) = std::env::var("TEXTS") {
            if let Some(mut ed) = n.plugin.editor() {
                for pid in ids.split(',') {
                    let t: Vec<String> = [0.0f32, 0.01, 0.05, 0.1, 0.4286, 0.5476, 0.9, 1.0]
                        .iter()
                        .map(|v| format!("{v}={}", ed.value_text(pid, *v).unwrap_or_default()))
                        .collect();
                    println!("  {pid}: {}", t.join(" | "));
                }
            }
        }
        if bpm == 145.0 {
            let ids: Vec<(String, String)> = n.plugin.info().params.iter().map(|p| (p.id.to_string(), p.name.to_string())).collect();
            if let Some(mut ed) = n.plugin.editor() {
                for (pid, name) in ids {
                    let v = n.plugin.param(&pid).unwrap_or(0.0);
                    println!("  {name:<14} {v:.4} = {}", ed.value_text(&pid, v).unwrap_or_default());
                }
            }
        }
        // `WAIT=<s>`: let the plugin settle first, with window messages dispatched.
        if let Some(w) = std::env::var("WAIT").ok().and_then(|v| v.parse::<u64>().ok()) {
            for _ in 0..w * 20 {
                soundcraft_vst3_host::pump_messages();
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        // Wet only, so the echoes stand out.
        n.plugin.set_param("3", 1.0);
        // `SET=<id>=<v>,...`: extra parameters.
        for kv in std::env::var("SET").unwrap_or_default().split(',').filter(|s| !s.is_empty()) {
            let (k, v) = kv.split_once('=').unwrap();
            n.plugin.set_param(k, v.parse().unwrap());
        }
        let block = 512usize;
        let total = (sr * 7.0) as usize;
        let mut out = Vec::with_capacity(total);
        let mut pos = 0usize;
        while pos < total {
            let quarters = pos as f64 / sr * bpm / 60.0;
            let t = soundcraft_dsp::Transport {
                // `STOP_FIRST=1`: stopped for the first quarter second, as when play is pressed.
                playing: std::env::var_os("STOP_FIRST").is_none() || pos as f64 > sr * 0.25,
                recording: false,
                // `FROM=<bpm>`: that tempo for the first second, then `bpm`.
                tempo: match std::env::var("FROM").ok().and_then(|v| v.parse::<f64>().ok()) {
                    Some(f) if (pos as f64) < sr => f,
                    _ => bpm,
                },
                numerator: 4,
                denominator: 4,
                samples: pos as i64,
                seconds: pos as f64 / sr,
                quarters,
                bar_start: (quarters / 4.0).floor() * 4.0,
                bar: (quarters / 4.0).floor() as i64,
            };
            n.plugin.set_transport(&t);
            let mut io = vec![vec![0f32; block]; 2];
            // Impulse half a second in (after any warm-up).
            let at = (sr * std::env::var("AT").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.5)) as usize;
            // A 10 ms 1 kHz burst.
            for k in 0..block {
                let i = pos + k;
                if i >= at && i < at + 480 {
                    let v = (0.5 * (2.0 * std::f64::consts::PI * 1000.0 * (i - at) as f64 / sr).sin()) as f32;
                    io[0][k] = v;
                    io[1][k] = v;
                }
            }
            soundcraft_vst3_host::pump_messages();
            if std::env::var_os("REALTIME").is_some() {
                std::thread::sleep(std::time::Duration::from_secs_f64(block as f64 / sr));
            }
            n.plugin.process(&mut io, block);
            if std::env::var_os("IDLE").is_some() {
                n.plugin.idle();
            }
            out.extend(io[0].iter().zip(&io[1]).map(|(l, r)| l.abs().max(r.abs())));
            pos += block;
        }
        let at = (sr * std::env::var("AT").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.5)) as usize;
        let lat = n.plugin.latency();
        // RMS over 5 ms; echoes: envelope peaks above 30% of the loudest past the dry burst.
        let w = 240usize;
        let env: Vec<f32> =
            (0..out.len().saturating_sub(w)).step_by(48).map(|i| (out[i..i + w].iter().map(|v| v * v).sum::<f32>() / w as f32).sqrt()).collect();
        let start = (at + 960 + 480) / 48;
        let max = env[start..].iter().cloned().fold(0f32, f32::max);
        let mut peaks = Vec::new();
        let mut i = start;
        while i < env.len() {
            if env[i] > max * 0.3 {
                let end = (i + 60).min(env.len());
                let (j, v) = env[i..end].iter().enumerate().fold((0, 0f32), |a, (k, &v)| if v > a.1 { (k, v) } else { a });
                // Envelope index -> burst start: window centre minus half the burst.
                peaks.push(((i + j) * 48 + w / 2 - 240, v));
                i += 600;
            } else {
                i += 1;
            }
        }
        let gmax = out.iter().cloned().fold(0f32, f32::max);
        let dry = out[at..at + 1500].iter().cloned().fold(0f32, f32::max);
        println!("bpm {bpm} latency {lat} out max {gmax:.4} around burst {dry:.4} echo env max {max:.5}");
        for (p, v) in peaks.iter().take(6) {
            let ms = (*p as f64 - at as f64 - lat as f64) / sr * 1000.0;
            println!("  {ms:8.1} ms  {:6.3} quarters  level {v:.3}", ms / 1000.0 * bpm / 60.0);
        }
    }
}
