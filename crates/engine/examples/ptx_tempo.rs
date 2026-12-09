//! Dev tool: prints a session's tempo as the import reads it.
//! `cargo run -p soundcraft-engine --example ptx_tempo -- <file.ptx>`
fn main() {
    let f = std::env::args().nth(1).expect("file");
    let p = soundcraft_engine::ptx::parse(&soundcraft_engine::ptx::decode(&std::fs::read(f).expect("read")));
    let t = &p.tempo;
    println!("ruler {:?}\nmanual {:?} conductor {:?} start {:?} meter {:?}", t.ruler, t.manual, t.conductor, t.song_start, t.meter);
}
