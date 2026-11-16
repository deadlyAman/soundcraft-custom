//! SoundCraft's VST2 plugin host (Windows, 64-bit plugins).
//!
//! Scans the standard VST2 folders (plus `VST_PATH` / `VST2_PATH`) for `.dll` files that export
//! a VST2 entry point (read from the export table, nothing is loaded for that), loads them
//! in-process and exposes each plugin as a [`soundcraft_dsp::Plugin`]. Plugin ids are
//! `vst2:<unique id as 8 hex digits>`; parameter ids are the VST2 parameter indexes as decimal
//! strings with plain 0..1 values (the plugin's own text comes from the editor handle's
//! `value_text`). Shell plugins list each sub-plugin.
//!
//! Like `soundcraft-vst3-host`, an isolated `unsafe` crate: `unsafe` is denied crate-wide and
//! allowed only in the private `ffi` module. The VST2 ABI is declared by hand; no Steinberg SDK
//! files are used. A plugin that crashes takes the process down: it cannot be sandboxed.
//! `PluginInfo` is leaked once per plugin type, as in the VST3 host. On other platforms the
//! crate compiles to stubs.
//!
//! State: [`Plugin::save_state`] stores `SCV2`, a kind byte and the plugin's chunk (or, for
//! plugins without chunks, the parameter values).

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod scan;

#[cfg(windows)]
#[allow(unsafe_code)]
mod ffi;
#[cfg(windows)]
mod plugin;
#[cfg(windows)]
mod registry;

#[cfg(windows)]
pub use plugin::Vst2Plugin;

use soundcraft_dsp::{Category, Plugin, PluginInfo};
use std::path::{Path, PathBuf};

/// Prefix of every hosted-VST2 plugin id.
pub const ID_PREFIX: &str = "vst2:";

/// The unique id inside a `vst2:<8 hex digits>` SoundCraft id (`None` for other ids).
pub fn parse_id(id: &str) -> Option<i32> {
    let hex = id.strip_prefix(ID_PREFIX)?;
    if hex.len() != 8 || !hex.is_ascii() {
        return None;
    }
    u32::from_str_radix(hex, 16).ok().map(|v| v as i32)
}

/// One plugin found by a scan.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Vst2Descriptor {
    /// SoundCraft id: `vst2:<unique id>`.
    pub id: String,
    /// The plugin's four-character unique id as 8 upper-case hex digits.
    pub unique_id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub category: Category,
    pub is_instrument: bool,
    /// The `.dll` it lives in.
    pub path: PathBuf,
}

/// Why a VST2 operation failed.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Vst2Error {
    #[error("cannot load VST2 plugin {0}: {1}")]
    Load(String, String),
    #[error("no VST2 plugin `{0}`")]
    NotFound(String),
    #[error("cannot create VST2 plugin `{0}`: {1}")]
    Instantiate(String, String),
    #[error("VST2 plugins are not supported on this platform")]
    Unsupported,
}

#[cfg(windows)]
mod api {
    use super::*;

    pub fn cached() -> Option<Vec<Vst2Descriptor>> {
        registry::cached()
    }
    pub fn set_scanned(list: Vec<Vst2Descriptor>) {
        registry::set_scanned(list)
    }
    pub fn forget_scanned() {
        registry::forget_scanned()
    }
    pub fn scan() -> Vec<Vst2Descriptor> {
        registry::scan()
    }
    pub fn rescan() -> Vec<Vst2Descriptor> {
        registry::rescan()
    }
    pub fn add_search_dir(dir: &Path) -> usize {
        registry::add_search_dir(dir)
    }
    pub fn scan_paths(dirs: &[PathBuf]) -> Vec<Vst2Descriptor> {
        registry::scan_paths(dirs)
    }
    pub fn load_bundle(path: &Path) -> Result<Vec<Vst2Descriptor>, Vst2Error> {
        registry::load_bundle(path)
    }
    pub fn instantiate(id: &str) -> Result<Box<dyn Plugin>, Vst2Error> {
        registry::instantiate(id)
    }
    pub fn plugin_info(id: &str) -> Option<&'static PluginInfo> {
        registry::plugin_info(id)
    }
}

#[cfg(not(windows))]
mod api {
    use super::*;

    pub fn cached() -> Option<Vec<Vst2Descriptor>> {
        Some(Vec::new())
    }
    pub fn set_scanned(_list: Vec<Vst2Descriptor>) {}
    pub fn forget_scanned() {}
    pub fn scan() -> Vec<Vst2Descriptor> {
        Vec::new()
    }
    pub fn rescan() -> Vec<Vst2Descriptor> {
        Vec::new()
    }
    pub fn add_search_dir(_dir: &Path) -> usize {
        0
    }
    pub fn scan_paths(_dirs: &[PathBuf]) -> Vec<Vst2Descriptor> {
        Vec::new()
    }
    pub fn load_bundle(_path: &Path) -> Result<Vec<Vst2Descriptor>, Vst2Error> {
        Err(Vst2Error::Unsupported)
    }
    pub fn instantiate(_id: &str) -> Result<Box<dyn Plugin>, Vst2Error> {
        Err(Vst2Error::Unsupported)
    }
    pub fn plugin_info(_id: &str) -> Option<&'static PluginInfo> {
        None
    }
}

/// Every plugin in the standard folders, `VST_PATH` and folders added with [`add_search_dir`];
/// scanned on first call, then cached in memory.
pub fn scan() -> Vec<Vst2Descriptor> {
    api::scan()
}

/// Forgets the cached scan (and remembered failures) and scans again.
pub fn rescan() -> Vec<Vst2Descriptor> {
    api::rescan()
}

/// Adds a folder to the search path and merges its plugins into the cache. Returns how many it holds.
pub fn add_search_dir(dir: &Path) -> usize {
    api::add_search_dir(dir)
}

/// Scans the given folders without touching the cache.
pub fn scan_paths(dirs: &[PathBuf]) -> Vec<Vst2Descriptor> {
    api::scan_paths(dirs)
}

/// The plugins of the last scan, without scanning: `None` until something has scanned.
pub fn cached() -> Option<Vec<Vst2Descriptor>> {
    api::cached()
}

/// Replaces the in-memory scan with `list` (a saved scan read back at launch).
pub fn set_scanned(list: Vec<Vst2Descriptor>) {
    api::set_scanned(list)
}

/// Forgets the scan, so the next [`scan`] scans again. Plugins already loaded stay usable.
pub fn forget_scanned() {
    api::forget_scanned()
}

/// The plugins in one `.dll`.
pub fn load_bundle(path: &Path) -> Result<Vec<Vst2Descriptor>, Vst2Error> {
    api::load_bundle(path)
}

/// Creates a plugin by `vst2:<unique id>`, prepared for 48 kHz stereo with 1024-frame blocks.
pub fn instantiate(id: &str) -> Result<Box<dyn Plugin>, Vst2Error> {
    api::instantiate(id)
}

/// Creates a plugin by `vst2:<unique id>`; `None` if unknown or it fails to load.
pub fn create(id: &str) -> Option<Box<dyn Plugin>> {
    parse_id(id)?;
    match api::instantiate(id) {
        Ok(p) => Some(p),
        Err(e) => {
            log::warn!("{e}");
            None
        }
    }
}

/// The description of a `vst2:<unique id>` plugin. The first call for a type instantiates it once
/// to read its parameters; the result is cached (and leaked, see the crate docs).
pub fn plugin_info(id: &str) -> Option<&'static PluginInfo> {
    api::plugin_info(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_parse() {
        assert_eq!(parse_id("vst2:4D434F52"), Some(0x4D43_4F52));
        assert_eq!(parse_id("vst2:ffffffff"), Some(-1));
        assert_eq!(parse_id("vst2:"), None);
        assert_eq!(parse_id("vst2:123"), None);
        assert_eq!(parse_id("vst2:1234567G"), None);
        assert_eq!(parse_id("vst3:4D434F52"), None);
        assert_eq!(parse_id("eq_7band"), None);
    }

    #[test]
    fn foreign_ids_are_rejected_without_scanning() {
        assert!(create("eq_7band").is_none());
        assert!(create("vst3:00000000000000000000000000000000").is_none());
        assert!(plugin_info("reverb").is_none());
    }

    #[test]
    fn garbage_files_are_errors_not_crashes() {
        let d = std::env::temp_dir().join(format!("soundcraft-vst2-garbage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("garbage.dll"), b"MZ this is not a plugin \x00\x01").unwrap();
        std::fs::write(d.join("empty.dll"), b"").unwrap();
        for f in ["garbage.dll", "empty.dll", "missing.dll"] {
            assert!(load_bundle(&d.join(f)).is_err(), "{f}");
        }
        assert!(scan_paths(std::slice::from_ref(&d)).is_empty());
        // No scan of the machine's plugin folders in a unit test.
        set_scanned(Vec::new());
        assert!(instantiate("vst2:00000000").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
