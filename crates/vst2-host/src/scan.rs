//! Finding VST2 plugins on disk (safe, pure `std::fs`): the standard Windows folders, a
//! recursive `.dll` walk, and a check of a DLL's export table (no code runs) so helper DLLs and
//! 32-bit plugins are skipped without being loaded.

use soundcraft_dsp::Category;
use std::path::{Path, PathBuf};

/// Directory recursion limit while scanning.
const MAX_DEPTH: usize = 8;
/// Upper bound on files collected by one scan.
const MAX_FILES: usize = 4096;
/// Upper bound on directory entries visited by one scan.
const MAX_ENTRIES: usize = 100_000;

/// The standard VST2 folders (existing or not), then every entry of `VST_PATH` / `VST2_PATH`.
pub fn default_search_paths() -> Vec<PathBuf> {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let mut v = search_paths(env("PROGRAMFILES"), env("COMMONPROGRAMFILES"));
    for var in ["VST_PATH", "VST2_PATH"] {
        if let Some(cp) = std::env::var_os(var) {
            v.extend(std::env::split_paths(&cp).filter(|p| !p.as_os_str().is_empty()));
        }
    }
    v
}

/// The standard folders, given `%ProgramFiles%` and `%CommonProgramFiles%`.
pub fn search_paths(program_files: Option<PathBuf>, common_program_files: Option<PathBuf>) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(p) = program_files {
        v.push(p.join("VSTPlugins"));
        v.push(p.join("Steinberg").join("VSTPlugins"));
        v.push(p.join("VstPlugins"));
    }
    if let Some(c) = common_program_files {
        v.push(c.join("VST2"));
        v.push(c.join("Steinberg").join("VST2"));
        v.push(c.join("VST"));
    }
    v
}

/// True when the path names a candidate plugin file (`*.dll`, case-insensitive).
pub fn is_vst2_path(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("dll"))
}

/// Recursively collects `.dll` files under `dirs` that export a VST2 entry point (missing
/// directories are skipped; a `.dll` path is checked itself). Sorted, case-insensitively
/// deduplicated (the file system ignores case).
pub fn find_bundles(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut budget = MAX_ENTRIES;
    for d in dirs {
        if is_vst2_path(d) && d.is_file() {
            if has_vst_entry(d) {
                out.push(d.clone());
            }
        } else {
            walk(d, 0, &mut out, &mut budget);
        }
    }
    // FL Studio's own wrapper DLLs start FL's engine when loaded and crash it (an FL Studio error
    // dialog) when FL is not running: never worth probing.
    out.retain(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_ascii_lowercase();
        !name.starts_with("fl studio vsti") && !name.starts_with("fl studio fx")
    });
    out.sort();
    out.dedup_by(|a, b| a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()));
    out.truncate(MAX_FILES);
    out
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>, budget: &mut usize) {
    if depth > MAX_DEPTH || out.len() >= MAX_FILES {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        if *budget == 0 || out.len() >= MAX_FILES {
            return;
        }
        *budget -= 1;
        let p = entry.path();
        let Ok(md) = std::fs::metadata(&p) else { continue };
        if md.is_dir() {
            walk(&p, depth + 1, out, budget);
        } else if is_vst2_path(&p) && has_vst_entry(&p) {
            out.push(p);
        }
    }
}

/// The export names VST2 plugins use for their entry point.
const ENTRY_NAMES: [&str; 3] = ["VSTPluginMain", "main", "MAIN"];

/// Whether the file is a PE DLL of this machine's architecture that exports a VST2 entry point.
/// Reads the export table only; nothing is loaded. A file that cannot be read or parsed is not one.
pub fn has_vst_entry(path: &Path) -> bool {
    use std::io::Read;
    let Ok(f) = std::fs::File::open(path) else { return false };
    // Export tables sit in the first few MiB at most; bound the read against hostile files.
    let mut data = Vec::new();
    if f.take(64 << 20).read_to_end(&mut data).is_err() {
        return false;
    }
    export_names(&data).is_some_and(|names| names.iter().any(|n| ENTRY_NAMES.contains(&n.as_str())))
}

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(o..o.checked_add(2)?)?.try_into().ok()?))
}

fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(o..o.checked_add(4)?)?.try_into().ok()?))
}

/// The names a PE image of this machine's architecture exports, `None` when it is not one.
pub fn export_names(d: &[u8]) -> Option<Vec<String>> {
    if d.get(..2)? != b"MZ" {
        return None;
    }
    let pe = u32_at(d, 0x3c)? as usize;
    if d.get(pe..pe.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    let machine = u16_at(d, pe + 4)?;
    let want = if cfg!(target_arch = "aarch64") {
        0xAA64
    } else if cfg!(target_arch = "x86") {
        0x014c
    } else {
        0x8664
    };
    if machine != want {
        return None;
    }
    let nsec = usize::from(u16_at(d, pe + 6)?);
    let opt_size = usize::from(u16_at(d, pe + 20)?);
    let opt = pe + 24;
    let dir = match u16_at(d, opt)? {
        0x20b => opt + 112,
        0x10b => opt + 96,
        _ => return None,
    };
    let export_rva = u32_at(d, dir)? as usize;
    if export_rva == 0 {
        return Some(Vec::new());
    }
    let sections = opt + opt_size;
    // RVA → file offset through the section table.
    let rva_to_off = |rva: usize| -> Option<usize> {
        for i in 0..nsec.min(96) {
            let s = sections + i * 40;
            let vsize = u32_at(d, s + 8)? as usize;
            let va = u32_at(d, s + 12)? as usize;
            let raw_size = u32_at(d, s + 16)? as usize;
            let raw = u32_at(d, s + 20)? as usize;
            if rva >= va && rva < va + vsize.max(raw_size) {
                return raw.checked_add(rva - va);
            }
        }
        None
    };
    let exp = rva_to_off(export_rva)?;
    let n_names = (u32_at(d, exp + 24)? as usize).min(65_536);
    let names_off = rva_to_off(u32_at(d, exp + 32)? as usize)?;
    let mut out = Vec::new();
    for i in 0..n_names {
        let Some(name_rva) = u32_at(d, names_off + i * 4) else { break };
        let Some(o) = rva_to_off(name_rva as usize) else { continue };
        let Some(tail) = d.get(o..) else { continue };
        let len = tail.iter().take(256).position(|&b| b == 0).unwrap_or(0);
        if let Some(name) = tail.get(..len).and_then(|b| std::str::from_utf8(b).ok()) {
            out.push(name.to_string());
        }
    }
    Some(out)
}

/// Maps the VST2 plug-in category (`effGetPlugCategory`) and the synth flag to a SoundCraft category.
pub fn category_from(plug_category: i32, is_synth: bool) -> Category {
    if is_synth || plug_category == 2 {
        return Category::Instrument;
    }
    match plug_category {
        4 => Category::Dynamics,
        6 => Category::Reverb,
        _ => Category::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("soundcraft-vst2-scan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn garbage_is_not_a_plugin() {
        let d = tmp("garbage");
        std::fs::write(d.join("a.dll"), b"MZ not really").unwrap();
        std::fs::write(d.join("b.dll"), b"").unwrap();
        std::fs::write(d.join("c.txt"), b"x").unwrap();
        assert!(find_bundles(std::slice::from_ref(&d)).is_empty());
        assert!(!has_vst_entry(&d.join("a.dll")));
        assert!(!has_vst_entry(&d.join("missing.dll")));
        assert_eq!(export_names(b""), None);
        assert_eq!(export_names(b"MZ"), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn standard_paths() {
        let v = search_paths(Some("C:/PF".into()), Some("C:/CPF".into()));
        assert!(v.contains(&PathBuf::from("C:/PF").join("VSTPlugins")));
        assert!(v.contains(&PathBuf::from("C:/CPF").join("VST2")));
        assert!(search_paths(None, None).is_empty());
    }

    #[test]
    fn categories() {
        assert_eq!(category_from(2, false), Category::Instrument);
        assert_eq!(category_from(1, true), Category::Instrument);
        assert_eq!(category_from(6, false), Category::Reverb);
        assert_eq!(category_from(4, false), Category::Dynamics);
        assert_eq!(category_from(1, false), Category::Other);
    }

    // The export reader against a real 64-bit system DLL: it exports, but no VST entry point.
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn reads_a_real_dll() {
        let k32 = Path::new(r"C:\Windows\System32\kernel32.dll");
        if !k32.is_file() {
            return;
        }
        let data = std::fs::read(k32).unwrap();
        let names = export_names(&data).unwrap();
        assert!(names.iter().any(|n| n == "LoadLibraryW"));
        assert!(!has_vst_entry(k32));
    }
}
