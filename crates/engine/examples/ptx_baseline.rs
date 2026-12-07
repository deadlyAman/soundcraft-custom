//! Dev tool: dumps everything a ptx session import reads, as stable text, to compare two
//! builds of the importer; prints load timings.
//! `cargo run --profile fast -p soundcraft-engine --example ptx_baseline -- <list.txt> <out dir>`
//! `list.txt`: one session path per line. Sessions are only read. No installed plugins are
//! loaded, so the imported session has the built-in stand-ins and missing-plugin placeholders.

use soundcraft_engine::{Engine, ptx};
use std::fmt::Write as _;

/// FNV-1a, to compare long plugin states.
fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325, |h, &x| (h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3))
}

fn parsed(p: &ptx::Ptx) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "version {:?} profile {:?}", p.version, p.profile);
    let _ = writeln!(o, "tempo {:?}", p.tempo);
    for (i, f) in p.files.iter().enumerate() {
        let _ = writeln!(o, "file {i} {f:?}");
    }
    for (i, c) in p.clips.iter().enumerate() {
        let _ = writeln!(o, "clip {i} {c:?}");
    }
    for x in &p.fades {
        let _ = writeln!(o, "fade {x:?}");
    }
    for x in &p.placements {
        let _ = writeln!(o, "placement {x:?}");
    }
    for (i, n) in p.active.iter().enumerate() {
        let _ = writeln!(o, "track {i} {n:?} kind {:?} color {:?}", p.kinds.get(i), p.colors.get(i));
    }
    for x in &p.paths {
        let _ = writeln!(o, "path {x:?}");
    }
    for (i, r) in p.routes.iter().enumerate() {
        let _ = writeln!(o, "route {i} {r:?}");
    }
    for x in &p.inserts {
        let state = x.state.as_ref().map(|s| (s.len(), hash(s)));
        let _ = writeln!(o, "insert {:?} slot {:?} plugin {:?} state {state:?} auto {:?}", x.playlist, x.slot, x.plugin, x.automation);
    }
    o
}

/// The imported session as the engine holds it.
fn imported(path: &str) -> String {
    let mut e = Engine::new(Default::default());
    let mut o = String::new();
    match ptx::open_ptx(&mut e, path) {
        Err(err) => {
            let _ = writeln!(o, "error {err}");
        }
        Ok(missing) => {
            for m in missing {
                let _ = writeln!(o, "missing media {m}");
            }
            for m in &e.messages {
                let _ = writeln!(o, "message {m}");
            }
            let mut plugins: Vec<String> = e
                .missing_plugins
                .iter()
                .map(|m| {
                    let mut t: Vec<String> = m.targets.iter().map(|x| format!("{x:?}")).collect();
                    t.sort();
                    let mut l: Vec<String> = m.lanes.iter().map(|x| format!("{x:?}")).collect();
                    l.sort();
                    format!("missing plugin {:?} {t:?} lanes {:x}", m.name, hash(l.concat().as_bytes()))
                })
                .collect();
            plugins.sort();
            for p in plugins {
                let _ = writeln!(o, "{p}");
            }
            match serde_json::to_value(e.session()).and_then(|v| serde_json::to_string_pretty(&v)) {
                Ok(s) => o.push_str(&s),
                Err(err) => {
                    let _ = writeln!(o, "session not serialisable: {err}");
                }
            }
        }
    }
    o
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(list), Some(out)) = (args.first(), args.get(1)) else { return eprintln!("usage: <list.txt> <out dir>") };
    let list = std::fs::read_to_string(list).unwrap_or_default();
    let _ = std::fs::create_dir_all(out);
    // `PTX_ENGINE=0`: parse only.
    let engine = std::env::var("PTX_ENGINE").map_or(true, |v| v != "0");
    let mut times = String::new();
    let (mut total_decode, mut total_parse, mut total_import) = (0.0, 0.0, 0.0);
    for (i, path) in list.lines().map(str::trim).filter(|l| !l.is_empty()).enumerate() {
        let Ok(raw) = std::fs::read(path) else {
            eprintln!("{path}: not read");
            continue;
        };
        let (mut decode, mut parse) = (f64::MAX, f64::MAX);
        let mut text = String::new();
        let mut warnings = Vec::new();
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let b = ptx::decode(&raw);
            decode = decode.min(t.elapsed().as_secs_f64() * 1000.0);
            let t = std::time::Instant::now();
            let p = ptx::parse(&b);
            parse = parse.min(t.elapsed().as_secs_f64() * 1000.0);
            text = parsed(&p);
            warnings = p.warnings;
        }
        for w in &warnings {
            println!("{i:03} warning: {w}");
        }
        total_decode += decode;
        total_parse += parse;
        let _ = writeln!(times, "{i:03} bytes {} decode {decode:.2} parse {parse:.2} {path}", raw.len());
        let _ = std::fs::write(format!("{out}/{i:03}.parse.txt"), format!("{path}\n{text}"));
        if engine {
            let t = std::time::Instant::now();
            let text = imported(path);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            total_import += ms;
            let _ = writeln!(times, "{i:03} import {ms:.0} ms");
            let _ = std::fs::write(format!("{out}/{i:03}.import.txt"), format!("{path}\n{text}"));
        }
        println!("{i:03} {path}");
    }
    let _ = writeln!(times, "total decode {total_decode:.1} ms, parse {total_parse:.1} ms, full import {total_import:.0} ms");
    let _ = std::fs::write(format!("{out}/times.txt"), times);
}
