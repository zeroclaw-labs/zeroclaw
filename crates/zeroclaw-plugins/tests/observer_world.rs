use std::path::Path;
use wit_parser::{Resolve, Type, TypeDefKind, WorldItem};

// Only the completion payload crosses from host to guest. A string or list
// anywhere inside its records or options would allow arbitrary-length data.
fn is_bounded_metadata(resolve: &Resolve, ty: Type) -> bool {
    match ty {
        Type::U64 => true,
        Type::Id(id) => match &resolve.types[id].kind {
            TypeDefKind::Enum(_) => true,
            TypeDefKind::Record(record) => record
                .fields
                .iter()
                .all(|field| is_bounded_metadata(resolve, field.ty)),
            TypeDefKind::Option(inner) | TypeDefKind::Type(inner) => {
                is_bounded_metadata(resolve, *inner)
            }
            _ => false,
        },
        _ => false,
    }
}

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
            let callback = &interface.functions["on-turn-complete"];
            assert_eq!(callback.params.len(), 1);
            let payload = Type::Id(interface.types["turn-completion"]);
            assert_eq!(callback.params[0].ty, payload);
            assert!(is_bounded_metadata(&resolve, payload));
            let Some(Type::Id(result)) = callback.result else {
                panic!("completion callback must return an acknowledgement")
            };
            let TypeDefKind::Result(ack) = &resolve.types[result].kind else {
                panic!("expected result")
            };
            assert!(ack.ok.is_none() && ack.err.is_none());
        }
        exports.push(name);
    }
    exports.sort_unstable();
    assert_eq!(exports, ["observer", "plugin-info"]);
}
