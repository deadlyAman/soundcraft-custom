//! The process-wide VST2 registry: scan cache, leaked `PluginInfo`s, instantiation.

use crate::ffi::{self, Shared};
use crate::plugin::Vst2Plugin;
use crate::scan as paths;
use crate::{Vst2Descriptor, Vst2Error, parse_id};
use soundcraft_dsp::{ParamInfo, Plugin, PluginInfo, Taper, Unit};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

#[derive(Default)]
struct Registry {
    scanned: Option<Vec<Vst2Descriptor>>,
    extra_dirs: Vec<PathBuf>,
    infos: HashMap<String, &'static PluginInfo>,
    failed: HashSet<String>,
}

fn registry() -> &'static Mutex<Registry> {
    static R: OnceLock<Mutex<Registry>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Registry::default()))
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn hex(id: i32) -> String {
    format!("{:08X}", id as u32)
}

/// Descriptors of every plugin in one `.dll`.
pub fn load_bundle(path: &Path) -> Result<Vec<Vst2Descriptor>, Vst2Error> {
    let raw = ffi::probe(path)?;
    Ok(raw
        .into_iter()
        .map(|r| {
            let unique_id = hex(r.unique_id);
            Vst2Descriptor {
                id: format!("{}{unique_id}", crate::ID_PREFIX),
                category: paths::category_from(r.category, r.is_synth),
                is_instrument: r.is_synth || r.category == 2,
                unique_id,
                name: if r.name.is_empty() { "VST2 plugin".to_string() } else { r.name },
                vendor: r.vendor,
                version: if r.version > 0 { r.version.to_string() } else { String::new() },
                path: path.to_path_buf(),
            }
        })
        .collect())
}

pub fn scan_paths(dirs: &[PathBuf]) -> Vec<Vst2Descriptor> {
    let mut out: Vec<Vst2Descriptor> = Vec::new();
    for path in paths::find_bundles(dirs) {
        match load_bundle(&path) {
            Ok(ds) => {
                for d in ds {
                    if !out.iter().any(|o| o.id == d.id) {
                        out.push(d);
                    }
                }
            }
            Err(e) => log::warn!("{e}"),
        }
    }
    out.sort_by_key(|d| d.name.to_lowercase());
    out
}

fn ensure_scanned(r: &mut Registry) -> &Vec<Vst2Descriptor> {
    if r.scanned.is_none() {
        let mut dirs = paths::default_search_paths();
        dirs.extend(r.extra_dirs.iter().cloned());
        r.scanned = Some(scan_paths(&dirs));
    }
    r.scanned.get_or_insert_with(Vec::new)
}

pub fn scan() -> Vec<Vst2Descriptor> {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    ensure_scanned(&mut r).clone()
}

pub fn cached() -> Option<Vec<Vst2Descriptor>> {
    registry().lock().unwrap_or_else(PoisonError::into_inner).scanned.clone()
}

pub fn set_scanned(list: Vec<Vst2Descriptor>) {
    registry().lock().unwrap_or_else(PoisonError::into_inner).scanned = Some(list);
}

pub fn forget_scanned() {
    registry().lock().unwrap_or_else(PoisonError::into_inner).scanned = None;
}

pub fn rescan() -> Vec<Vst2Descriptor> {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    r.scanned = None;
    r.failed.clear();
    ensure_scanned(&mut r).clone()
}

pub fn add_search_dir(dir: &Path) -> usize {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    if !r.extra_dirs.iter().any(|d| d == dir) {
        r.extra_dirs.push(dir.to_path_buf());
    }
    let found = scan_paths(&[dir.to_path_buf()]);
    let n = found.len();
    let list = r.scanned.get_or_insert_with(Vec::new);
    for d in found {
        if !list.iter().any(|o| o.id == d.id) {
            list.push(d);
        }
    }
    n
}

fn build_info(d: &Vst2Descriptor, shared: &Shared) -> &'static PluginInfo {
    let params: Vec<ParamInfo> = shared
        .with(|e| {
            (0..shared.facts.num_params)
                .map(|i| {
                    let name = e.param_name(i);
                    ParamInfo {
                        id: leak(i.to_string()),
                        name: leak(if name.is_empty() { format!("Param {}", i + 1) } else { name }),
                        min: 0.0,
                        max: 1.0,
                        default: e.get_parameter(i),
                        unit: Unit::None,
                        taper: Taper::Linear,
                        choices: &[],
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let short: String = d.name.chars().take(8).collect();
    Box::leak(Box::new(PluginInfo {
        id: leak(d.id.clone()),
        name: leak(d.name.clone()),
        short_name: leak(short),
        category: d.category,
        params: Box::leak(params.into_boxed_slice()),
        is_instrument: d.is_instrument,
        audiosuite: false,
    }))
}

fn instantiate_raw(id: &str) -> Result<(Arc<Shared>, ffi::EffectPtr, &'static PluginInfo), Vst2Error> {
    let uid = parse_id(id).ok_or_else(|| Vst2Error::NotFound(id.to_string()))?;
    let desc = {
        let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
        if r.failed.contains(id) {
            return Err(Vst2Error::Instantiate(id.to_string(), "failed before".into()));
        }
        ensure_scanned(&mut r).iter().find(|d| d.id == id).cloned().ok_or_else(|| Vst2Error::NotFound(id.to_string()))?
    };
    // A shell plugin's sub-plugin is selected by the id (answered to `audioMasterCurrentId`).
    let made = Shared::create(&desc.path, uid);
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    match made {
        Ok((shared, ptr)) => {
            let info = match r.infos.get(id) {
                Some(i) => *i,
                None => {
                    let i = build_info(&desc, &shared);
                    r.infos.insert(id.to_string(), i);
                    i
                }
            };
            Ok((shared, ptr, info))
        }
        Err(e) => {
            r.failed.insert(id.to_string());
            Err(e)
        }
    }
}

pub fn instantiate(id: &str) -> Result<Box<dyn Plugin>, Vst2Error> {
    let (shared, ptr, info) = instantiate_raw(id)?;
    let mut p = Vst2Plugin::new(shared, ptr, info);
    p.prepare(48_000.0, 1024, 2);
    Ok(Box::new(p))
}

pub fn plugin_info(id: &str) -> Option<&'static PluginInfo> {
    parse_id(id)?;
    {
        let r = registry().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = r.infos.get(id) {
            return Some(*i);
        }
        if r.failed.contains(id) {
            return None;
        }
    }
    // Instantiate once to learn the parameters; the instance is closed again.
    let (shared, _, info) = instantiate_raw(id).ok()?;
    shared.close();
    Some(info)
}
