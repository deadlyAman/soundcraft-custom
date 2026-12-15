//! FL Studio presets (`.fst`): a plugin preset (one plugin's settings) or a mixer preset (a mixer
//! strip's insert chain). Hosted (VST3, VST2, CLAP) plugins carry their state, which converts to
//! and from SoundCraft's; FL's own plugins are read by name only.
//!
//! The container is a project's (`flp`): `FLhd` (format 0x30 plugin preset, 0x40 mixer preset),
//! then `FLdt` events. A slot is `0xC9` (plugin name, "Fruity Wrapper" for a hosted plugin), `0xD4`
//! (52 bytes: the u32 at +4 is the mixer slot), `0xD5` (its state); in a mixer preset `0x62` (the
//! slot index) ends each slot; FL Studio 2026 states the strip's slot count first (`0x35`). Checked against presets FL Studio 26.1 and 26.2 saved.
//!
//! A hosted plugin's state: u32 version (12 in FL 26.1, 13 in 26.2), then chunks (u32 id, u64
//! length, data): 50 the kind (u32: 0/4 VST2 effect/instrument, 7/8 VST3, 11/12 CLAP), 51 the VST2
//! unique id, 52 the VST3 class id, 58 the CLAP id, 54 the name, 55 the path, 56 the vendor, and
//! 53 the plugin's own state:
//! - VST3: u32 1, then records (u32 id, u64 length, data): 1 (64 bytes), 3 the component state, 2
//!   the controller state, 4 the parameter ids (u32 count, then u32 each).
//! - VST2: i32 -9, a mode byte (12/13 chunk, 4/5 parameters), i32 -2, u32 length, u32 0, u32
//!   program, then the chunk; or u32 count, that many f32, u32 program count and 25-byte names.
//! - CLAP: 4 bytes, then the plugin's state.
//!
//! The VST2 and chunk layouts follow DawVert (GPL-3.0, SatyrDiamond/DawVert) `flp_dec_plugins.py`.

use crate::flp::{ascii, envelope, le_u32, text};

const PLUGIN: u8 = 201;
const PLUGIN_RECORD: u8 = 212;
const PLUGIN_STATE: u8 = 213;
const PLUGIN_TITLE: u8 = 203;
const STRIP_NAME: u8 = 204;
const STRIP: u8 = 236;
const SLOT: u8 = 98;
/// The number of mixer slots a strip has (FL Studio 2026).
const SLOT_COUNT: u8 = 53;

const FORMAT_PLUGIN: u16 = 0x30;
const FORMAT_MIXER: u16 = 0x40;
const WRAPPER: &str = "Fruity Wrapper";
/// Mixer slots a preset may list (SoundCraft's ten).
const SLOTS: usize = 10;

const VERSION: &str = "26.2.0.5858";
const BUILD: u32 = 5858;
const WRAPPER_VERSION: u32 = 13;

const SCV3: &[u8; 4] = b"SCV3";
const SCV2: &[u8; 4] = b"SCV2";
const VST2_MAGIC: [u8; 4] = (-9i32).to_le_bytes();
const VST2_MARK: [u8; 4] = (-2i32).to_le_bytes();

/// A plugin in a preset.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FstPlugin {
    /// The mixer slot (mixer presets).
    pub slot: Option<usize>,
    /// The plugin's own name (a hosted plugin's from its state).
    pub name: String,
    /// SoundCraft's id for a hosted plugin (`vst3:`, `vst2:`, `clap:`).
    pub id: Option<String>,
    /// Its state in SoundCraft's form, when it converts.
    pub state: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Fst {
    pub mixer: bool,
    /// The strip name a mixer preset stores.
    pub name: String,
    pub plugins: Vec<FstPlugin>,
}

/// A hosted plugin's identity, for writing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Described {
    pub id: String,
    pub name: String,
    pub path: String,
    pub vendor: String,
    pub instrument: bool,
}

/// The chunks of a wrapper state, from offset 4.
fn chunks(b: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    let mut at: usize = 4;
    while let Some(head) = at.checked_add(12).and_then(|end| b.get(at..end)) {
        let Some(id) = le_u32(head) else { break };
        let Some(len) = head.get(4..12).and_then(|x| x.try_into().ok()).map(u64::from_le_bytes).and_then(|n| usize::try_from(n).ok()) else { break };
        let start = at + 12;
        let Some(data) = start.checked_add(len).and_then(|end| b.get(start..end)) else { break };
        out.push((id, data));
        at = start + len;
    }
    out
}

/// A VST3 state in FL's records as SoundCraft's container.
fn vst3_from_fl(b: &[u8]) -> Option<Vec<u8>> {
    let records = chunks(b);
    let comp = records.iter().find(|(i, _)| *i == 3)?.1;
    let ctrl = records.iter().find(|(i, _)| *i == 2).map_or(&[][..], |r| r.1);
    let mut out = Vec::with_capacity(12 + comp.len() + ctrl.len());
    out.extend_from_slice(SCV3);
    out.extend_from_slice(&u32::try_from(comp.len()).ok()?.to_le_bytes());
    out.extend_from_slice(comp);
    out.extend_from_slice(&u32::try_from(ctrl.len()).ok()?.to_le_bytes());
    out.extend_from_slice(ctrl);
    Some(out)
}

/// A VST2 state in FL's layout as SoundCraft's (`SCV2`, kind, body).
fn vst2_from_fl(b: &[u8]) -> Option<Vec<u8>> {
    if b.get(..4)? != VST2_MAGIC || b.get(5..9)? != VST2_MARK {
        return None;
    }
    let body = b.get(21..)?;
    let mut out = SCV2.to_vec();
    match b.get(4)? {
        12 | 13 => {
            let len = le_u32(b.get(9..13)?)? as usize;
            out.push(1);
            out.extend_from_slice(body.get(..len.min(body.len()))?);
        }
        4 | 5 => {
            // Every program's values, one program after another: the current program's.
            let total = le_u32(body)? as usize;
            let values = body.get(4..4usize.checked_add(total.checked_mul(4)?)?)?;
            let programs = le_u32(body.get(4 + total * 4..)?)?.max(1) as usize;
            let each = total / programs;
            let program = (le_u32(b.get(17..21)?)? as usize).min(programs - 1);
            out.push(0);
            out.extend_from_slice(values.get(program * each * 4..(program + 1) * each * 4)?);
        }
        _ => return None,
    }
    Some(out)
}

/// A hosted plugin's identity and state from its wrapper state.
fn hosted(b: &[u8]) -> FstPlugin {
    let list = chunks(b);
    let get = |id: u32| list.iter().find(|(i, _)| *i == id).map(|c| c.1);
    let kind = get(50).and_then(le_u32);
    let name = crate::flp::wrapped(b).map(|(n, _)| n).or_else(|| get(54).map(ascii)).unwrap_or_default();
    let clap = get(58).map(ascii).filter(|c| !c.is_empty());
    let class = get(52).filter(|c| c.len() == 16);
    let vst2 = get(51).and_then(le_u32);
    let state = get(53);
    let (id, state) = if let Some(c) = clap {
        (Some(format!("clap:{c}")), state.and_then(|s| s.get(4..)).map(<[u8]>::to_vec))
    } else if let Some(c) = class {
        (Some(format!("vst3:{}", hex(c))), state.and_then(vst3_from_fl))
    } else if let Some(u) = vst2.filter(|_| matches!(kind, Some(0 | 4) | None)) {
        (Some(format!("vst2:{u:08X}")), state.and_then(vst2_from_fl))
    } else {
        (None, None)
    };
    FstPlugin { slot: None, name, id, state }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (s.len().is_multiple_of(2) && s.is_ascii()).then_some(())?;
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// Reads an FL Studio preset.
pub fn parse(b: &[u8]) -> Result<Fst, String> {
    let format = b.get(8..10).map(|x| u16::from_le_bytes([x[0], x[1]]));
    let (_, events) = envelope(b).map_err(|e| if e.contains("not an FL") { "not an FL Studio preset".to_string() } else { e })?;
    let mixer = format == Some(FORMAT_MIXER);
    let mut fst = Fst { mixer, ..Fst::default() };
    let mut pending: Option<FstPlugin> = None;
    for (id, data) in events {
        match id {
            STRIP_NAME => fst.name = text(data),
            PLUGIN => {
                if let Some(p) = pending.take() {
                    fst.plugins.push(p);
                }
                pending = Some(FstPlugin { name: text(data), ..FstPlugin::default() });
            }
            PLUGIN_RECORD if mixer => {
                if let Some(p) = pending.as_mut() {
                    p.slot = data.get(4..8).and_then(le_u32).map(|s| s as usize);
                }
            }
            PLUGIN_STATE => {
                if let Some(p) = pending.as_mut().filter(|p| p.name == WRAPPER) {
                    let h = hosted(data);
                    p.name = h.name;
                    p.id = h.id;
                    p.state = h.state;
                }
            }
            SLOT if mixer => {
                if let Some(mut p) = pending.take() {
                    let at = usize::from(u16::from_le_bytes([data.first().copied().unwrap_or(0), data.get(1).copied().unwrap_or(0)]));
                    p.slot = p.slot.or(Some(at));
                    fst.plugins.push(p);
                }
            }
            _ => {}
        }
    }
    if let Some(p) = pending.take() {
        fst.plugins.push(p);
    }
    fst.plugins.retain(|p| !p.name.is_empty());
    Ok(fst)
}

// ---- writing --------------------------------------------------------------------------------

fn event(out: &mut Vec<u8>, id: u8, data: &[u8]) {
    out.push(id);
    if id >= 192 {
        let mut n = data.len();
        loop {
            let b = (n & 0x7f) as u8;
            n >>= 7;
            out.push(if n > 0 { b | 0x80 } else { b });
            if n == 0 {
                break;
            }
        }
    }
    out.extend_from_slice(data);
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()
}

fn chunk(out: &mut Vec<u8>, id: u32, data: &[u8]) {
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    out.extend_from_slice(data);
}

/// The parameter ids FL lists after a VST3 state (record 4): the plugin's, when it can be read.
fn vst3_param_ids(id: &str) -> Vec<u32> {
    soundcraft_vst3_host::plugin_info(id).map(|i| i.params.iter().filter_map(|p| p.id.parse().ok()).collect()).unwrap_or_default()
}

/// SoundCraft's VST3 state (its container, or a bare component state) in FL's records.
fn vst3_to_fl(id: &str, sc: &[u8]) -> Option<Vec<u8>> {
    let (comp, ctrl) = match sc.strip_prefix(SCV3) {
        Some(rest) => {
            let n = le_u32(rest)? as usize;
            let comp = rest.get(4..4usize.checked_add(n)?)?;
            let rest = rest.get(4 + n..)?;
            let m = le_u32(rest)? as usize;
            (comp, rest.get(4..4usize.checked_add(m)?)?)
        }
        None => (sc, &[][..]),
    };
    let mut out = 1u32.to_le_bytes().to_vec();
    let mut head = [0u8; 64];
    head[0] = 1;
    chunk(&mut out, 1, &head);
    chunk(&mut out, 3, comp);
    if !ctrl.is_empty() {
        chunk(&mut out, 2, ctrl);
    }
    let ids = vst3_param_ids(id);
    let mut list = (ids.len() as u32).to_le_bytes().to_vec();
    list.extend(ids.iter().flat_map(|i| i.to_le_bytes()));
    chunk(&mut out, 4, &list);
    Some(out)
}

/// SoundCraft's VST2 state in FL's layout.
fn vst2_to_fl(sc: &[u8]) -> Option<Vec<u8>> {
    let rest = sc.strip_prefix(SCV2)?;
    let (&kind, body) = rest.split_first()?;
    let mut out = VST2_MAGIC.to_vec();
    if kind == 0 {
        out.push(5);
        out.extend_from_slice(&VST2_MARK);
        out.extend_from_slice(&[0; 12]);
        let n = body.len() / 4;
        out.extend_from_slice(&u32::try_from(n).ok()?.to_le_bytes());
        out.extend_from_slice(body.get(..n * 4)?);
        out.extend_from_slice(&1u32.to_le_bytes());
        let mut name = [0u8; 25];
        name[..7].copy_from_slice(b"Default");
        out.extend_from_slice(&name);
    } else {
        out.push(13);
        out.extend_from_slice(&VST2_MARK);
        out.extend_from_slice(&u32::try_from(body.len()).ok()?.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(body);
    }
    Some(out)
}

/// A hosted plugin's identity from the plugin scan.
pub fn describe(id: &str) -> Option<Described> {
    let name_of = |p: &std::path::Path| p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if id.starts_with("vst3:") {
        let d = soundcraft_vst3_host::cached()?.into_iter().find(|d| d.id == id)?;
        // FL names a VST3 by its file (`FabFilter Pro-Q 4`, `WaveShell1-VST3 17.1_x64`).
        let name = Some(name_of(&d.path)).filter(|n| !n.is_empty()).unwrap_or(d.name);
        return Some(Described { id: d.id, name, path: d.path.to_string_lossy().into_owned(), vendor: d.vendor, instrument: d.is_instrument });
    }
    if id.starts_with("vst2:") {
        let d = soundcraft_vst2_host::cached()?.into_iter().find(|d| d.id == id)?;
        return Some(Described {
            id: d.id,
            name: d.name,
            path: d.path.to_string_lossy().into_owned(),
            vendor: d.vendor,
            instrument: d.is_instrument,
        });
    }
    if id.starts_with("clap:") {
        let d = soundcraft_clap_host::cached()?.into_iter().find(|d| d.id == id)?;
        return Some(Described {
            id: d.id,
            name: d.name,
            path: d.path.to_string_lossy().into_owned(),
            vendor: d.vendor,
            instrument: d.is_instrument,
        });
    }
    None
}

/// The wrapper state FL loads a hosted plugin from.
fn wrapper(d: &Described, state: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut out = WRAPPER_VERSION.to_le_bytes().to_vec();
    chunk(&mut out, 1, &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x0c, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    chunk(&mut out, 2, &[0, 0xa0, 0, 0, 0, 0x19, 0, 0, 0, 0x8c, 0x7d, 0, 0xb4, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
    let (kind, fl_state) = if let Some(class) = d.id.strip_prefix("vst3:") {
        let mut kind = if d.instrument { 8u32 } else { 7 }.to_le_bytes().to_vec();
        kind.extend_from_slice(&[0; 12]);
        chunk(&mut out, 50, &kind);
        chunk(&mut out, 52, &unhex(class).filter(|c| c.len() == 16).ok_or("bad VST3 id")?);
        ("VST3", state.and_then(|s| vst3_to_fl(&d.id, s)))
    } else if let Some(u) = soundcraft_vst2_host::parse_id(&d.id) {
        let mut kind = if d.instrument { 4u32 } else { 0 }.to_le_bytes().to_vec();
        kind.extend_from_slice(&[0; 12]);
        chunk(&mut out, 50, &kind);
        chunk(&mut out, 51, &u.to_le_bytes());
        ("VST2", state.and_then(vst2_to_fl))
    } else {
        return Err(format!("{}: only VST3 and VST2 plugins can be saved for FL Studio", d.name));
    };
    chunk(&mut out, 54, d.name.as_bytes());
    chunk(&mut out, 55, d.path.as_bytes());
    chunk(&mut out, 56, d.vendor.as_bytes());
    if let Some(s) = fl_state {
        chunk(&mut out, 53, &s);
    } else if state.is_some() {
        log::warn!("{kind} state of {} did not convert; FL Studio will open it at its defaults", d.name);
    }
    Ok(out)
}

/// The record FL keeps for a plugin's window (`0xD4`), with its mixer slot.
fn plugin_record(first: u32, slot: u32) -> Vec<u8> {
    let mut r = vec![0u8; 52];
    r[0..4].copy_from_slice(&first.to_le_bytes());
    r[4..8].copy_from_slice(&slot.to_le_bytes());
    r[8] = 2;
    r[16..18].copy_from_slice(&0x140u16.to_le_bytes());
    for (i, v) in [0x56u32, 0x8e, 0x390, 0x247].into_iter().enumerate() {
        r[36 + i * 4..40 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    r
}

fn file(format: u16, channels: u16, body: &[u8]) -> Vec<u8> {
    let mut out = b"FLhd".to_vec();
    out.extend_from_slice(&6u32.to_le_bytes());
    out.extend_from_slice(&format.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&96u16.to_le_bytes());
    out.extend_from_slice(b"FLdt");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn preamble() -> Vec<u8> {
    let mut b = Vec::new();
    event(&mut b, 199, format!("{VERSION}\0").as_bytes());
    event(&mut b, 159, &BUILD.to_le_bytes());
    event(&mut b, 169, &15u32.to_le_bytes());
    event(&mut b, 28, &[1]);
    // 0xAC carries 3 bytes (see `flp::envelope`).
    event(&mut b, 172, &[1, 1, 0]);
    event(&mut b, 192, &utf16z(&format!("FL Studio {VERSION}.{BUILD}")));
    event(&mut b, 37, &[1]);
    b
}

fn plugin_events(b: &mut Vec<u8>, record: &[u8], title: Option<&str>, state: &[u8]) {
    event(b, PLUGIN, &utf16z(WRAPPER));
    event(b, PLUGIN_RECORD, record);
    if let Some(t) = title {
        event(b, PLUGIN_TITLE, &utf16z(t));
    }
    event(b, 155, &0u32.to_le_bytes());
    event(b, 128, &0u32.to_le_bytes());
    event(b, 41, &[0]);
    event(b, PLUGIN_STATE, state);
}

/// A plugin preset of one hosted plugin with SoundCraft state `state`.
pub fn write_plugin(d: &Described, state: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let w = wrapper(d, state)?;
    let mut b = preamble();
    plugin_events(&mut b, &plugin_record(1, 0), Some(&d.name), &w);
    Ok(file(FORMAT_PLUGIN, 2, &b))
}

/// A mixer preset named `name`: each (slot, plugin, state) in its slot.
pub fn write_mixer(name: &str, plugins: &[(usize, Described, Option<Vec<u8>>)]) -> Result<Vec<u8>, String> {
    let mut b = preamble();
    event(&mut b, 42, &[0]);
    if !name.is_empty() {
        event(&mut b, STRIP_NAME, &utf16z(name));
    }
    event(&mut b, STRIP, &[0, 0, 0, 0, 0x0c, 0, 0, 0, 0, 0, 0, 0]);
    // FL Studio 2026's slots are made as needed: the strip says how many it has, else it has none.
    let count = plugins.iter().map(|(s, _, _)| s + 1).max().unwrap_or(1).min(SLOTS);
    event(&mut b, SLOT_COUNT, &[count as u8]);
    for slot in 0..count {
        if let Some((_, d, state)) = plugins.iter().find(|(s, _, _)| *s == slot) {
            let w = wrapper(d, state.as_deref())?;
            plugin_events(&mut b, &plugin_record(0, slot as u32), None, &w);
        }
        event(&mut b, SLOT, &(slot as u16).to_le_bytes());
    }
    Ok(file(FORMAT_MIXER, 1, &b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pro_q() -> Described {
        Described {
            id: "vst3:72BD57ED605C7E46A64DD2F400758B6F".into(),
            name: "FabFilter Pro-Q 4".into(),
            path: "C:\\VST3\\FabFilter Pro-Q 4.vst3".into(),
            vendor: "FabFilter".into(),
            instrument: false,
        }
    }

    fn scv3(comp: &[u8], ctrl: &[u8]) -> Vec<u8> {
        let mut v = SCV3.to_vec();
        v.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        v.extend_from_slice(comp);
        v.extend_from_slice(&(ctrl.len() as u32).to_le_bytes());
        v.extend_from_slice(ctrl);
        v
    }

    #[test]
    fn a_vst3_mixer_preset_round_trips() {
        let a = scv3(b"FFBS component", b"controller");
        let b = scv3(b"only component", b"");
        let mut xp = pro_q();
        xp.id = "vst3:01EFCDAB8291EBFA4E75726F58706974".into();
        xp.name = "Xpitch".into();
        xp.path = "C:\\VST3\\Xpitch.vst3".into();
        let bytes = write_mixer("Vox", &[(1, xp, Some(b.clone())), (9, pro_q(), Some(a.clone()))]).unwrap();
        let f = parse(&bytes).unwrap();
        assert!(f.mixer);
        assert_eq!(f.name, "Vox");
        assert_eq!(f.plugins.len(), 2);
        assert_eq!(
            f.plugins[0],
            FstPlugin { slot: Some(1), name: "Xpitch".into(), id: Some("vst3:01EFCDAB8291EBFA4E75726F58706974".into()), state: Some(b) }
        );
        assert_eq!(f.plugins[1].slot, Some(9));
        assert_eq!(f.plugins[1].name, "FabFilter Pro-Q 4");
        assert_eq!(f.plugins[1].state, Some(a));
    }

    #[test]
    fn a_vst2_plugin_preset_round_trips() {
        let d = Described {
            id: "vst2:53744C61".into(),
            name: "Little AlterBoy".into(),
            path: "C:\\VST\\LittleAlterBoy.dll".into(),
            vendor: "SoundToys".into(),
            instrument: false,
        };
        let mut chunk = SCV2.to_vec();
        chunk.push(1);
        chunk.extend_from_slice(b"WIDGET = Little AlterBoy;");
        let f = parse(&write_plugin(&d, Some(&chunk)).unwrap()).unwrap();
        assert!(!f.mixer);
        assert_eq!(f.plugins, vec![FstPlugin { slot: None, name: "LittleAlterBoy".into(), id: Some(d.id.clone()), state: Some(chunk) }]);
        // Parameter states: the current program's values.
        let mut params = SCV2.to_vec();
        params.push(0);
        params.extend(0.25f32.to_le_bytes().into_iter().chain(0.5f32.to_le_bytes()));
        let f = parse(&write_plugin(&d, Some(&params)).unwrap()).unwrap();
        assert_eq!(f.plugins[0].state, Some(params));
    }

    #[test]
    fn fl_vst3_records_become_soundcraft_state() {
        // As FL Studio 26.2 wrote it: header record, component, controller, parameter ids.
        let mut s = 1u32.to_le_bytes().to_vec();
        chunk(&mut s, 1, &[0; 64]);
        chunk(&mut s, 3, b"comp");
        chunk(&mut s, 2, b"ctrl");
        chunk(&mut s, 4, &[1, 0, 0, 0, 7, 0, 0, 0]);
        assert_eq!(vst3_from_fl(&s), Some(scv3(b"comp", b"ctrl")));
        // A bare component state goes back with no controller record.
        let fl = vst3_to_fl("vst3:00", b"bare").unwrap();
        assert_eq!(vst3_from_fl(&fl), Some(scv3(b"bare", b"")));
    }

    #[test]
    fn other_files_are_refused() {
        assert!(parse(b"RIFF....WAVE").is_err());
        assert!(parse(&file(FORMAT_MIXER, 1, &[0xC9])).is_err());
    }

    #[test]
    fn clap_plugins_are_not_written() {
        let d = Described { id: "clap:com.u-he.diva".into(), name: "Diva".into(), path: String::new(), vendor: String::new(), instrument: true };
        assert!(write_plugin(&d, None).is_err());
    }
}
