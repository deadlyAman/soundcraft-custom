//! Dev tool: a session's plugin list (name, its three 4-byte ids, the bytes after) and inserts.
//! `cargo run -p soundcraft-engine --example ptx_plugin_list -- <file.ptx>`
use soundcraft_engine::ptx_blocks::Blocks;

fn show(x: &[u8]) -> String {
    x.iter().map(|c| if c.is_ascii_graphic() { (*c as char).to_string() } else { format!("<{c:02x}>") }).collect()
}

fn main() {
    let f = std::env::args().nth(1).expect("file");
    let raw = soundcraft_engine::ptx::decode(&std::fs::read(&f).expect("read"));
    let d = Blocks::new(&raw);
    for &i in d.of(0x1017) {
        let b = d.upto(i);
        let Some((n, end)) = b.name(i + 10) else { continue };
        let blk = d.at(i).map_or(end, |x| x.end);
        let tail = b.get(end, blk.saturating_sub(end).min(40)).unwrap_or_default();
        println!("{n:<28} {}", show(tail));
    }
    println!("xpitch: {:?}", soundcraft_engine::ptx::xpitch_reason(&f));
    for i in soundcraft_engine::ptx::parse(&raw).inserts {
        println!(
            "{:<34} {:?} {:<22} stereo_out {} bypassed {} state {}",
            i.playlist,
            i.slot,
            i.plugin,
            i.stereo_out,
            i.bypassed,
            i.state.as_ref().map_or(0, Vec::len)
        );
        // `DUMP=<dir>`: each insert's settings to <dir>/<track>-<slot>.bin.
        if let (Ok(dir), Some(st)) = (std::env::var("DUMP"), &i.state) {
            let name: String = i.playlist.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
            let _ = std::fs::write(format!("{dir}/{name}-{}.bin", i.slot.unwrap_or(99)), st);
            // With the 56-byte chunk header Pro Tools puts before it.
            if let Some(at) = raw.windows(st.len().min(64)).position(|w| w == &st[..st.len().min(64)]).filter(|&a| a >= 56) {
                let _ = std::fs::write(format!("{dir}/{name}-{}.full", i.slot.unwrap_or(99)), &raw[at - 56..at + st.len()]);
            }
        }
    }
}
