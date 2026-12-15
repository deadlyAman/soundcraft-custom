//! FL Studio presets (`.fst`, see [`crate::fst`]): load a plugin preset into an insert slot or a
//! mixer preset onto a track's insert chain, and save either.

use super::*;
use crate::cmd;
use crate::fst::{self, Described, Fst};
use serde_json::json;
use soundcraft_model::{INSERT_SLOTS, Insert, Session};

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "mix.import_fst",
            "Load FL Studio Preset",
            [],
            None,
            "{path, track?, slot?} — an FL Studio plugin preset into `slot` (else the slot holding that plugin, else the first free one); a mixer preset replaces the track's insert chain. → {slots, missing}",
            has_selection,
            import_fst
        ),
        cmd!(noundo
            "mix.export_fst",
            "Save FL Studio Preset",
            [],
            None,
            "{path, track?, slot?} — with `slot`, that VST3/VST2 plugin as an FL Studio plugin preset; without, the track's inserts as an FL Studio mixer preset. → {path, plugins, skipped}",
            has_selection,
            export_fst
        ),
    ]
}

/// `slot`: 0-9 or a letter `a`-`j`.
fn slot_param(cmd: &str, p: &Value) -> Result<Option<usize>> {
    let Some(v) = p.get("slot").filter(|v| !v.is_null()) else { return Ok(None) };
    let n = match (v.as_u64(), v.as_str().map(|s| s.trim().to_ascii_lowercase())) {
        (Some(n), _) => usize::try_from(n).ok(),
        (_, Some(s)) => match s.as_bytes() {
            [c @ b'a'..=b'z'] => Some(usize::from(c - b'a')),
            _ => s.parse().ok(),
        },
        _ => None,
    };
    n.filter(|&n| n < INSERT_SLOTS).map(Some).ok_or_else(|| bad(cmd, "`slot` must be 0-9 or a-j"))
}

fn one_track(e: &Engine, cmd: &str, p: &Value) -> Result<TrackId> {
    tracks_required(e, cmd, p)?.first().copied().ok_or_else(|| bad(cmd, "no track"))
}

/// The installed plugin for a preset's plugin: by id (state kept), else by name (defaults).
fn resolve(p: &fst::FstPlugin, installed: &[(String, String)]) -> Option<(String, Option<Vec<u8>>)> {
    if let Some(id) = p.id.as_ref().filter(|id| installed.iter().any(|(i, _)| i == *id)) {
        return Some((id.clone(), p.state.clone()));
    }
    crate::ptx::installed_match(&p.name, installed, true).map(|id| (id, None))
}

fn placed(p: &fst::FstPlugin, installed: &[(String, String)], preset: &str) -> (Insert, bool) {
    match resolve(p, installed) {
        Some((id, state)) => {
            let mut ins = Insert::new(id);
            if let Some(s) = state {
                ins.set_state_bytes(&s);
            }
            ins.preset = preset.to_string();
            (ins, true)
        }
        None => (Insert::missing(&p.name), false),
    }
}

/// Applies `f` to `track`; returns (slots set, plugins not installed).
fn apply(
    s: &mut Session,
    track: TrackId,
    f: &Fst,
    slot: Option<usize>,
    preset: &str,
    installed: &[(String, String)],
) -> Result<(Vec<usize>, Vec<String>)> {
    const CMD: &str = "mix.import_fst";
    let tr = s.track_mut(track).ok_or_else(|| bad(CMD, "no track"))?;
    let mut missing = Vec::new();
    if f.mixer {
        // Like FL Studio: the preset is the whole chain.
        let mut chain: Vec<Option<Insert>> = vec![None; INSERT_SLOTS];
        for p in &f.plugins {
            let (ins, ok) = placed(p, installed, preset);
            if !ok {
                missing.push(p.name.clone());
            }
            let at = p.slot.filter(|&i| i < INSERT_SLOTS && chain[i].is_none()).or_else(|| chain.iter().position(Option::is_none));
            if let Some(i) = at {
                chain[i] = Some(ins);
            }
        }
        let slots = chain.iter().enumerate().filter(|(_, c)| c.is_some()).map(|(i, _)| i).collect();
        for (cell, ins) in tr.mixer.inserts.iter_mut().zip(chain) {
            *cell = ins;
        }
        return Ok((slots, missing));
    }
    let p = f.plugins.first().ok_or_else(|| bad(CMD, "the preset holds no plugin"))?;
    let (ins, ok) = placed(p, installed, preset);
    if !ok {
        return Err(bad(CMD, format!("{} is not installed", p.name)));
    }
    let inserts = &mut tr.mixer.inserts;
    let at = slot
        .or_else(|| inserts.iter().position(|c| c.as_ref().is_some_and(|c| c.plugin == ins.plugin)))
        .or_else(|| inserts.iter().position(Option::is_none))
        .ok_or_else(|| bad(CMD, "no free insert slot"))?;
    let cell = inserts.get_mut(at).ok_or_else(|| bad(CMD, "slot out of range"))?;
    // Same plugin: keep the slot's other settings (bypass, sidechain).
    match cell.as_mut().filter(|c| c.plugin == ins.plugin) {
        Some(c) => {
            c.state = ins.state;
            c.preset = ins.preset;
        }
        None => *cell = Some(ins),
    }
    Ok((vec![at], missing))
}

fn import_fst(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "mix.import_fst";
    let path = str_param(p, "path").filter(|x| !x.trim().is_empty()).ok_or_else(|| bad(CMD, "`path` required"))?.to_string();
    let track = one_track(e, CMD, p)?;
    let slot = slot_param(CMD, p)?;
    let f = fst::parse(&crate::io::read_file(&path)?).map_err(|err| EngineError::Io(format!("{path}: {err}")))?;
    let preset = std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let installed = crate::ptx::installed_plugins();
    let (slots, missing) = apply(e.session_mut(), track, &f, slot, &preset, &installed)?;
    Ok(json!({"track": track.0, "mixer": f.mixer, "slots": slots, "missing": missing}))
}

fn export_fst(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "mix.export_fst";
    let path = str_param(p, "path").filter(|x| !x.trim().is_empty()).ok_or_else(|| bad(CMD, "`path` required"))?.to_string();
    let track = one_track(e, CMD, p)?;
    let slot = slot_param(CMD, p)?;
    let tr = e.session().track(track).ok_or_else(|| bad(CMD, "no track"))?;
    let name_of = |ins: &Insert| ins.missing_name().map_or_else(|| ins.plugin.clone(), str::to_string);
    let (bytes, written, skipped) = if let Some(i) = slot {
        let ins = tr.mixer.inserts.get(i).and_then(Option::as_ref).ok_or_else(|| bad(CMD, "empty slot"))?;
        let d = fst::describe(&ins.plugin).ok_or_else(|| bad(CMD, format!("{} is not a VST3 or VST2 plugin", name_of(ins))))?;
        (fst::write_plugin(&d, ins.state_bytes().as_deref()).map_err(|err| bad(CMD, err))?, 1, Vec::new())
    } else {
        let mut chain: Vec<(usize, Described, Option<Vec<u8>>)> = Vec::new();
        let mut skipped = Vec::new();
        for (i, ins) in tr.mixer.inserts.iter().enumerate() {
            let Some(ins) = ins else { continue };
            match fst::describe(&ins.plugin).filter(|d| !d.id.starts_with("clap:")) {
                Some(d) => chain.push((i, d, ins.state_bytes())),
                None => skipped.push(name_of(ins)),
            }
        }
        if chain.is_empty() {
            return Err(bad(CMD, "the track has no VST3 or VST2 inserts"));
        }
        let n = chain.len();
        (fst::write_mixer(&tr.name, &chain).map_err(|err| bad(CMD, err))?, n, skipped)
    };
    crate::io::write_file(&path, &bytes)?;
    Ok(json!({"path": path, "plugins": written, "skipped": skipped}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fst::FstPlugin;

    fn session_with_track() -> (Engine, TrackId) {
        let mut e = Engine::default();
        e.execute("track.new", &json!({})).unwrap();
        let t = e.session().tracks[0].id;
        (e, t)
    }

    fn installed() -> Vec<(String, String)> {
        vec![("vst3:AA".into(), "Pro-Q 4".into()), ("vst3:BB".into(), "Xpitch".into())]
    }

    #[test]
    fn a_mixer_preset_replaces_the_chain() {
        let (mut e, t) = session_with_track();
        e.execute("mix.insert", &json!({"track": t.0, "plugin": "gain", "slot": 4})).unwrap();
        let f = Fst {
            mixer: true,
            name: String::new(),
            plugins: vec![
                FstPlugin { slot: Some(1), name: "Xpitch".into(), id: Some("vst3:BB".into()), state: Some(b"xp".to_vec()) },
                FstPlugin { slot: Some(9), name: "FabFilter Pro-Q 4".into(), id: Some("vst3:CC".into()), state: Some(b"old".to_vec()) },
                FstPlugin { slot: Some(2), name: "Fruity Limiter".into(), id: None, state: None },
            ],
        };
        let (slots, missing) = apply(e.session_mut(), t, &f, None, "Vox", &installed()).unwrap();
        assert_eq!(slots, vec![1, 2, 9]);
        assert_eq!(missing, vec!["Fruity Limiter".to_string()]);
        let ins = &e.session().tracks[0].mixer.inserts;
        assert!(ins[4].is_none(), "the old chain is gone");
        assert_eq!(ins[1].as_ref().unwrap().state_bytes().unwrap(), b"xp");
        // Matched by name (Pro-Q 4 VST3 under another id): defaults.
        assert_eq!(ins[9].as_ref().unwrap().plugin, "vst3:AA");
        assert_eq!(ins[9].as_ref().unwrap().state, None);
        assert_eq!(ins[2].as_ref().unwrap().missing_name(), Some("Fruity Limiter"));
    }

    #[test]
    fn a_plugin_preset_goes_to_its_slot_or_the_same_plugin() {
        let (mut e, t) = session_with_track();
        let f = Fst {
            mixer: false,
            name: String::new(),
            plugins: vec![FstPlugin { slot: None, name: "Xpitch".into(), id: Some("vst3:BB".into()), state: Some(b"1".to_vec()) }],
        };
        assert_eq!(apply(e.session_mut(), t, &f, Some(3), "A", &installed()).unwrap().0, vec![3]);
        e.session_mut().track_mut(t).unwrap().mixer.inserts[3].as_mut().unwrap().bypass = true;
        let f2 = Fst { plugins: vec![FstPlugin { state: Some(b"2".to_vec()), ..f.plugins[0].clone() }], ..f.clone() };
        assert_eq!(apply(e.session_mut(), t, &f2, None, "B", &installed()).unwrap().0, vec![3]);
        let ins = e.session().tracks[0].mixer.inserts[3].clone().unwrap();
        assert_eq!((ins.state_bytes().unwrap(), ins.preset.as_str(), ins.bypass), (b"2".to_vec(), "B", true));
        let none = Fst { plugins: vec![FstPlugin { id: None, name: "Sytrus".into(), ..FstPlugin::default() }], ..f };
        assert!(apply(e.session_mut(), t, &none, None, "C", &installed()).is_err());
    }

    #[test]
    fn hostile_params_are_errors() {
        let (mut e, t) = session_with_track();
        for p in [json!({"track": t.0}), json!({"track": t.0, "path": "x.fst", "slot": 10}), json!({"track": t.0, "path": "x.fst", "slot": "z"})] {
            assert!(e.execute("mix.import_fst", &p).is_err(), "{p}");
            assert!(e.execute("mix.export_fst", &p).is_err(), "{p}");
        }
        // Built-in plugins have no FL Studio form.
        e.execute("mix.insert", &json!({"track": t.0, "plugin": "gain", "slot": 0})).unwrap();
        assert!(e.execute("mix.export_fst", &json!({"track": t.0, "path": "x.fst", "slot": 0})).is_err());
        assert!(e.execute("mix.export_fst", &json!({"track": t.0, "path": "x.fst"})).is_err());
    }
}
