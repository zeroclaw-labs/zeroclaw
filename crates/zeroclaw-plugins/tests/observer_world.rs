use std::path::Path;
use wit_parser::{Resolve, WorldItem};

#[test]
fn observer_exposes_only_the_completion_callback_and_has_no_host_imports() {
    let mut resolve = Resolve::default();
    resolve.features.insert("plugins-wit-v0".to_owned());
    let (package, _) = resolve
        .push_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("wit/v0"))
        .expect("valid plugin WIT");
    let world = resolve
        .select_world(&[package], Some("observer-plugin"))
        .unwrap();
    let world = &resolve.worlds[world];
    assert!(world.imports.is_empty());
    let mut exports = Vec::new();
    for item in world.exports.values() {
        let WorldItem::Interface { id, .. } = item else {
            panic!("unexpected observer world export")
        };
        let interface = &resolve.interfaces[*id];
        let name = interface.name.as_deref().unwrap();
        if name == "observer" {
            let functions: Vec<_> = interface.functions.keys().map(String::as_str).collect();
            assert_eq!(functions, ["on-turn-complete"]);
        }
        exports.push(name);
    }
    exports.sort_unstable();
    assert_eq!(exports, ["observer", "plugin-info"]);
}
