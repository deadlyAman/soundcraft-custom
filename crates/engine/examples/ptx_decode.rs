//! Dev tool: writes a .ptx's de-obfuscated bytes. `ptx_decode <in.ptx> <out.bin>`
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    std::fs::write(&a[1], soundcraft_engine::ptx::decode(&std::fs::read(&a[0]).unwrap())).unwrap();
}
