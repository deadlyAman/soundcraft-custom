//! Third-party VST2 plugins: discovery (`engine.vst2_plugins`). Hosting itself lives in
//! `soundcraft-vst2-host`; id lookup for the mixer commands is shared in `cmd::clap::plugin_info`.

use super::*;
use crate::cmd;
use serde_json::json;

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        query "engine.vst2_plugins",
        "List VST2 Plugins",
        [],
        None,
        "{rescan?: bool} -> [{id: \"vst2:<unique id hex>\", unique_id, name, vendor, version, category, is_instrument, path}]",
        always,
        |_, p| {
            let list = if p.get("rescan").and_then(Value::as_bool).unwrap_or(false) {
                soundcraft_vst2_host::rescan()
            } else {
                soundcraft_vst2_host::scan()
            };
            Ok(json!(list))
        }
    )]
}

#[cfg(test)]
mod tests {
    use crate::Engine;
    use serde_json::json;

    #[test]
    fn vst2_plugins_query_returns_a_list() {
        soundcraft_vst2_host::set_scanned(Vec::new());
        let mut e = Engine::default();
        let v = e.execute("engine.vst2_plugins", &json!({})).unwrap();
        assert!(v.is_array());
    }

    #[test]
    fn unknown_vst2_insert_is_an_error() {
        soundcraft_vst2_host::set_scanned(Vec::new());
        let mut e = Engine::default();
        e.execute("track.new", &json!({})).unwrap();
        let t = e.session().tracks[0].id.0;
        assert!(e.execute("mix.insert", &json!({"track": t, "plugin": "vst2:00000000"})).is_err());
        assert!(e.execute("mix.insert", &json!({"track": t, "plugin": "vst2:nothex!!"})).is_err());
    }
}
