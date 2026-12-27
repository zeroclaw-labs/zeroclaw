//! Property helpers used by the `Configurable` derive macro and the `zeroclaw config` CLI.

use crate::traits::{ConfigTab, CredentialSurfaceClass, PropFieldInfo, PropKind};

pub fn route_hashmap_path<'a, 'k, I>(
    name: &'a str,
    my_prefix: &str,
    field_name: &str,
    inner_prefix: &str,
    keys: I,
) -> Option<(&'a str, String)>
where
    I: IntoIterator<Item = &'k str>,
{
    let key_prefix = if my_prefix.is_empty() {
        field_name.to_string()
    } else {
        format!("{my_prefix}.{field_name}")
    };
    let rest = name.strip_prefix(&key_prefix)?.strip_prefix('.')?;
    let mut best: Option<(usize, &'a str)> = None;
    for k in keys {
        if let Some(_suffix) = rest.strip_prefix(k).and_then(|s| s.strip_prefix('.'))
            && best.is_none_or(|(len, _)| k.len() > len)
        {
            // Slice the original `rest` so we can keep the lifetime tied
            // to `name` rather than to a transient `&str` from the keys
            // iterator.
            let hm_key = &rest[..k.len()];
            best = Some((k.len(), hm_key));
        }
    }
    let (key_len, hm_key) = best?;
    let inner_suffix = &rest[key_len + 1..];
    let inner_name = if inner_prefix.is_empty() {
        inner_suffix.to_string()
    } else {
        format!("{inner_prefix}.{inner_suffix}")
    };
    Some((hm_key, inner_name))
}

pub fn route_double_hashmap_path<'a>(
    name: &'a str,
    my_prefix: &str,
    field_name: &str,
    inner_prefix: &str,
) -> Option<(&'a str, &'a str, String)> {
    let key_prefix = if my_prefix.is_empty() {
        field_name.to_string()
    } else {
        format!("{my_prefix}.{field_name}")
    };
    let rest = name.strip_prefix(&key_prefix)?.strip_prefix('.')?;
    let (outer_key, rest2) = rest.split_once('.')?;
    let (inner_key, inner_suffix) = rest2.split_once('.')?;
    let inner_name = if inner_prefix.is_empty() {
        inner_suffix.to_string()
    } else {
        format!("{inner_prefix}.{inner_suffix}")
    };
    Some((outer_key, inner_key, inner_name))
}

/// True when `e` is exactly the "Unknown property" marker produced by the
/// `Configurable` derive's `set_prop`/`get_prop` fallback (and by
/// `prop_name_to_serde_field` in this module) for the specific property
/// `name` the caller just tried. Namespace-sharing nested delegation sites
/// (serde-flatten, `Option<T>`, dotted-key candidate loops) use it to tell
/// "not one of mine — keep trying siblings" apart from a real value error
/// on a confirmed path.
///
/// Both constructors build the error as exactly `Unknown property
/// '{name}'` via `anyhow::Error::msg(String)`, so the downcast is the
/// typed identity check and still works through `anyhow` context layers.
/// Display text alone is not sufficient: a different error type can render
/// the same message but must not be mistaken for this fall-through marker and
/// silently swallowed as a retry.
pub fn is_unknown_property_error(e: &anyhow::Error, name: &str) -> bool {
    let expected = format!("Unknown property '{name}'");
    e.downcast_ref::<String>()
        .is_some_and(|msg| *msg == expected)
}

pub fn route_vec_path<'a, 'k, I>(
    name: &'a str,
    my_prefix: &str,
    field_name: &str,
    inner_prefix: &str,
    natural_keys: I,
) -> VecRoute<'a>
where
    I: IntoIterator<Item = (usize, &'k str)>,
{
    let key_prefix = if my_prefix.is_empty() {
        field_name.to_string()
    } else {
        format!("{my_prefix}.{field_name}")
    };
    let Some(rest) = name
        .strip_prefix(&key_prefix)
        .and_then(|s| s.strip_prefix('.'))
    else {
        return VecRoute::Miss;
    };

    // Longest-match against live natural keys, collecting every index that
    // hits the same maximal key so duplicates surface as Ambiguous.
    let mut best_len: Option<usize> = None;
    let mut best_hits: Vec<usize> = Vec::new();
    for (idx, key) in natural_keys {
        if key.is_empty() {
            // Empty natural-key slots can't be addressed by name; skip so
            // they don't soak up every otherwise-unmatched path via the
            // empty prefix.
            continue;
        }
        if rest
            .strip_prefix(key)
            .and_then(|s| s.strip_prefix('.'))
            .is_some()
            || rest == key
        {
            match best_len {
                Some(len) if key.len() < len => continue,
                Some(len) if key.len() == len => best_hits.push(idx),
                _ => {
                    best_len = Some(key.len());
                    best_hits.clear();
                    best_hits.push(idx);
                }
            }
        }
    }
    let Some(key_len) = best_len else {
        return VecRoute::Miss;
    };
    let key_slice = &rest[..key_len];
    if best_hits.len() > 1 {
        return VecRoute::Ambiguous {
            key: key_slice,
            count: best_hits.len(),
        };
    }
    let idx = best_hits[0];
    // `rest == key` means the inner suffix is empty (i.e. the path
    // addresses the element itself, not a property on it). Treat as a
    // miss for routing-into-properties; callers asking about the whole
    // element use map_keys / map_key_create instead.
    if rest.len() == key_len {
        return VecRoute::Miss;
    }
    let inner_suffix = &rest[key_len + 1..];
    let inner_name = if inner_prefix.is_empty() {
        inner_suffix.to_string()
    } else {
        format!("{inner_prefix}.{inner_suffix}")
    };
    VecRoute::Hit {
        index: idx,
        inner_name,
    }
}

/// Outcome of routing a `<prefix>.<field>.<natural_key>.<suffix>` path
/// into a `#[nested] Vec<T>` field. See [`route_vec_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VecRoute<'a> {
    /// Path is not addressed at this field at all (wrong prefix, or
    /// addresses the element itself rather than a sub-property). Caller
    /// should fall through to the next nested field.
    Miss,
    /// Path resolved to a unique element. `index` is the element's
    /// position in the underlying `Vec`; `inner_name` is the property
    /// path to pass to `T::get_prop` / `T::set_prop`.
    Hit {
        index: usize,
        inner_name: String,
    },
    Ambiguous {
        key: &'a str,
        count: usize,
    },
}

/// Return a comma-separated string of valid enum variant names for display in error messages.
#[cfg(feature = "schema-export")]
pub fn enum_variants<T: schemars::JsonSchema>() -> String {
    #[cfg(feature = "schema-export")]
    let schema = schemars::schema_for!(T);
    let json = match serde_json::to_value(&schema) {
        Ok(v) => v,
        Err(_) => return "(unknown variants)".to_string(),
    };

    if let Some(variants) = json.get("enum").and_then(|v| v.as_array()) {
        let names: Vec<&str> = variants.iter().filter_map(|v| v.as_str()).collect();
        if !names.is_empty() {
            return names.join(", ");
        }
    }

    if let Some(one_of) = json.get("oneOf").and_then(|v| v.as_array()) {
        let names: Vec<&str> = one_of
            .iter()
            .filter_map(|s| {
                s.get("const").and_then(|v| v.as_str()).or_else(|| {
                    s.get("enum")
                        .and_then(|v| v.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|v| v.as_str())
                })
            })
            .collect();
        if !names.is_empty() {
            return names.join(", ");
        }
    }

    "(unknown variants)".to_string()
}

// ── Text shown in place of a secret ─────────────────────────────────────
//
// No read returns a secret. Each shows one of the texts below in its place,
// and every writer refuses a value that is one of them, so a client that
// sends back what it read cannot store the placeholder as the secret.
// Produce these texts only from here and recognise them only with
// `is_secret_placeholder`.

/// Shown for a set secret in a property row (`prop_fields`, which `config
/// list` prints), for each entry of a secret map, and for a secret inside an
/// object display.
pub const SECRET_MASK: &str = "****";

/// Shown for any secret by a single-property read (`get_prop`, which RPC
/// `config/get` returns for a `prop`).
pub const SECRET_READBACK: &str = "**** (encrypted)";

/// The property-row text for a list of `len` secrets.
pub fn secret_list_mask(len: usize) -> String {
    format!("[{}]", vec![SECRET_MASK; len].join(", "))
}

/// Whether `value` is a text a read shows in place of a secret: one of the
/// texts above, the whole-config mask [`crate::traits::MASKED_SECRET`], or a
/// non-empty list of them (the property-row list, or a JSON array built
/// from a masked snapshot). A value is a placeholder only as a whole: a
/// secret that contains asterisks among other characters is not one.
pub fn is_secret_placeholder(value: &str) -> bool {
    let is_single = |text: &str| {
        text == SECRET_MASK || text == SECRET_READBACK || crate::traits::is_masked_secret(text)
    };
    if is_single(value) {
        return true;
    }
    let Some(items) = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return false;
    };
    let mut items = items
        .split(',')
        .map(|item| {
            let item = item.trim();
            item.strip_prefix('"')
                .and_then(|unquoted| unquoted.strip_suffix('"'))
                .unwrap_or(item)
        })
        .peekable();
    items.peek().is_some() && items.all(is_single)
}

/// The message every writer gives when it refuses a placeholder for the
/// secret `path`. It names the path, never the value.
pub fn secret_placeholder_refusal(path: &str) -> String {
    format!(
        "Refusing to set secret `{path}`: the value sent is the placeholder a read shows \
         in place of the secret, not a secret. Send the real value, or leave `{path}` out \
         of the write to keep the stored one"
    )
}

/// Why the config API and RPC refuse to set the secret `path` to `value`,
/// or `None` when they accept it. Besides a placeholder they refuse an
/// empty value: a secret is cleared by deleting the property.
pub fn secret_api_write_refusal(path: &str, value: &str) -> Option<String> {
    if value.is_empty() {
        Some(format!(
            "Refusing to overwrite secret `{path}` with an empty value; delete the property to clear it"
        ))
    } else if is_secret_placeholder(value) {
        Some(secret_placeholder_refusal(path))
    } else {
        None
    }
}

/// Refuse to write a placeholder (see [`is_secret_placeholder`]) to the
/// secret `path`.
pub fn refuse_secret_placeholder(path: &str, value: &str) -> anyhow::Result<()> {
    if is_secret_placeholder(value) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"path": path, "got_len": value.len()})),
            "refused a secret placeholder as a secret value"
        );
        anyhow::bail!(secret_placeholder_refusal(path));
    }
    Ok(())
}

/// Build a `PropFieldInfo` by reading the display value from a serialized TOML table.
#[expect(
    clippy::too_many_arguments,
    reason = "the Configurable derive passes field metadata as separate arguments"
)]
pub fn make_prop_field(
    table: Option<&toml::Table>,
    name: &str,
    serde_name: &str,
    category: &'static str,
    type_hint: &'static str,
    kind: PropKind,
    is_secret: bool,
    enum_variants: Option<fn() -> Vec<String>>,
    description: &'static str,
    derived_from_secret: bool,
    credential_class: Option<CredentialSurfaceClass>,
    tab: ConfigTab,
    display_secret_terminals: &[&str],
    alias_source: Option<crate::traits::AliasSource>,
    multiline: bool,
) -> PropFieldInfo {
    let display_value = if is_secret || derived_from_secret {
        match table.and_then(|t| t.get(serde_name)) {
            Some(toml::Value::String(s)) if !s.is_empty() => SECRET_MASK.to_string(),
            Some(toml::Value::Array(arr)) if !arr.is_empty() => secret_list_mask(arr.len()),
            _ => crate::traits::UNSET_DISPLAY.to_string(),
        }
    } else {
        toml_value_to_display_for_kind(
            table.and_then(|t| t.get(serde_name)),
            kind,
            display_secret_terminals,
        )
    };
    PropFieldInfo {
        name: name.to_string(),
        category,
        display_value,
        type_hint,
        kind,
        is_secret,
        enum_variants,
        description,
        derived_from_secret,
        credential_class,
        application: crate::traits::ApplicationCapability::default(),
        tab,
        alias_source,
        multiline,
        setup: None,
    }
}

/// Get a property value via serde serialization.
pub fn serde_get_prop<T: serde::Serialize>(
    target: &T,
    prefix: &str,
    name: &str,
    is_secret: bool,
    kind: PropKind,
    display_secret_terminals: &[&str],
) -> anyhow::Result<String> {
    if is_secret {
        return Ok(SECRET_READBACK.to_string());
    }
    let serde_name = prop_name_to_serde_field(prefix, name)?;
    let table = toml::Value::try_from(target)?;
    Ok(toml_value_to_display_for_kind(
        table.as_table().and_then(|t| t.get(&serde_name)),
        kind,
        display_secret_terminals,
    ))
}

/// Set a property value via serde roundtrip.
///
/// `empty_is_value` is set for `Option<String>` fields (via the
/// `#[empty_is_value]` attribute) where an empty string is a meaningful
/// stored value rather than the "clear the override" signal: such a field
/// keeps `Some("")` distinct from the unset (`None`) that inherits a
/// parent value. The explicit `UNSET_DISPLAY` and `"****"` sentinels still
/// clear the field for every option field, including these.
pub fn serde_set_prop<T: serde::Serialize + serde::de::DeserializeOwned>(
    target: &mut T,
    prefix: &str,
    name: &str,
    value_str: &str,
    kind: PropKind,
    is_option: bool,
    empty_is_value: bool,
) -> anyhow::Result<()> {
    let serde_name = prop_name_to_serde_field(prefix, name)?;
    let mut table: toml::Table = toml::from_str(&toml::to_string(target)?)?;
    let clears_option = is_option
        && (value_str == crate::traits::UNSET_DISPLAY
            || value_str == SECRET_MASK
            || (value_str.is_empty() && !empty_is_value));
    if clears_option {
        table.remove(&serde_name);
    } else {
        let parsed = if kind == PropKind::ObjectArray && name.ends_with("read_memory_from") {
            parse_memory_grant_array(value_str)?
        } else {
            parse_prop_value(value_str, kind)?
        };
        table.insert(serde_name.clone(), parsed);
    }
    let candidate: T = toml::from_str(&toml::to_string(&table)?)?;
    // A finite `f64` can still overflow a narrower field (`f32`) when it is
    // deserialized, which stores infinity. Refuse it as `parse_prop_value`
    // refuses non-finite text, and keep the value already set.
    if kind == PropKind::Float {
        let stored: toml::Table = toml::from_str(&toml::to_string(&candidate)?)?;
        if let Some(toml::Value::Float(v)) = stored.get(&serde_name)
            && !v.is_finite()
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"kind": "float", "got_len": value_str.len()})),
                "serde_set_prop rejected a value the field cannot hold as a finite number"
            );
            // "invalid value" classifies as `value_type_mismatch`, the code
            // the config API gives any other text that is not a usable number.
            anyhow::bail!(
                "Invalid float value '{value_str}' (invalid value: too large for this field)"
            );
        }
    }
    *target = candidate;
    Ok(())
}

fn toml_value_to_display(value: Option<&toml::Value>) -> String {
    match value {
        None => crate::traits::UNSET_DISPLAY.to_string(),
        Some(toml::Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

fn toml_value_to_display_for_kind(
    value: Option<&toml::Value>,
    kind: PropKind,
    display_secret_terminals: &[&str],
) -> String {
    match kind {
        PropKind::Object | PropKind::ObjectArray => match value {
            None => crate::traits::UNSET_DISPLAY.to_string(),
            Some(toml::Value::String(s)) => s.clone(),
            Some(v) => {
                let mut redacted = v.clone();
                redact_toml_display_secrets(&mut redacted, display_secret_terminals);
                redacted.to_string()
            }
        },
        _ => toml_value_to_display(value),
    }
}

pub fn object_array_json_display_value(
    value: &impl serde::Serialize,
    display_secret_terminals: &[&str],
) -> String {
    match serde_json::to_value(value) {
        Ok(mut value) => {
            redact_json_display_secrets(&mut value, display_secret_terminals);
            serde_json::to_string(&value).unwrap_or_else(|_| "[]".to_string())
        }
        Err(_) => "[]".to_string(),
    }
}

fn redact_json_display_secrets(value: &mut serde_json::Value, display_secret_terminals: &[&str]) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_display_secrets(item, display_secret_terminals);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, nested) in map.iter_mut() {
                if display_key_is_secret_terminal(key, display_secret_terminals) {
                    mask_json_value(nested);
                } else {
                    redact_json_display_secrets(nested, display_secret_terminals);
                }
            }
        }
        _ => {}
    }
}

fn redact_toml_display_secrets(value: &mut toml::Value, display_secret_terminals: &[&str]) {
    match value {
        toml::Value::Array(items) => {
            for item in items {
                redact_toml_display_secrets(item, display_secret_terminals);
            }
        }
        toml::Value::Table(table) => {
            for (key, nested) in table.iter_mut() {
                if display_key_is_secret_terminal(key, display_secret_terminals) {
                    mask_toml_value(nested);
                } else {
                    redact_toml_display_secrets(nested, display_secret_terminals);
                }
            }
        }
        _ => {}
    }
}

fn mask_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                mask_json_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            for nested in map.values_mut() {
                mask_json_value(nested);
            }
        }
        serde_json::Value::Null => {}
        _ => *value = serde_json::Value::String(SECRET_MASK.to_string()),
    }
}

fn mask_toml_value(value: &mut toml::Value) {
    match value {
        toml::Value::Array(items) => {
            for item in items {
                mask_toml_value(item);
            }
        }
        toml::Value::Table(table) => {
            for (_, nested) in table.iter_mut() {
                mask_toml_value(nested);
            }
        }
        _ => *value = toml::Value::String(SECRET_MASK.to_string()),
    }
}

fn display_key_is_secret_terminal(key: &str, display_secret_terminals: &[&str]) -> bool {
    let normalized = normalize_display_key(key);
    display_secret_terminals
        .iter()
        .any(|terminal| normalize_display_key(terminal) == normalized)
}

fn normalize_display_key(key: &str) -> String {
    key.replace('-', "_").to_ascii_lowercase()
}

fn prop_name_to_serde_field(prefix: &str, name: &str) -> anyhow::Result<String> {
    let suffix = if prefix.is_empty() {
        name
    } else {
        name.strip_prefix(prefix)
            .and_then(|s| s.strip_prefix('.'))
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"prefix": prefix, "name": name})),
                    "prop_name_to_serde_field: property name does not share the configured prefix"
                );
                anyhow::Error::msg(format!("Unknown property '{name}'"))
            })?
    };
    let field_part = suffix.split('.').next().unwrap_or(suffix);
    Ok(field_part.replace('-', "_"))
}

fn parse_prop_value(value_str: &str, kind: PropKind) -> anyhow::Result<toml::Value> {
    let reject = |reason: &'static str, attrs: serde_json::Value| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(attrs),
            "parse_prop_value rejected input"
        );
        let _ = reason;
    };
    match kind {
        PropKind::Bool => Ok(toml::Value::Boolean(value_str.parse().map_err(|_| {
            reject(
                "bool",
                ::serde_json::json!({"kind": "bool", "got_len": value_str.len()}),
            );
            anyhow::Error::msg(format!(
                "Invalid bool value '{value_str}', expected 'true' or 'false'"
            ))
        })?)),
        PropKind::Integer => Ok(toml::Value::Integer(value_str.parse().map_err(|_| {
            reject(
                "integer",
                ::serde_json::json!({"kind": "integer", "got_len": value_str.len()}),
            );
            anyhow::Error::msg(format!("Invalid integer value '{value_str}'"))
        })?)),
        // `str::parse` also reads `inf`, `NaN` and out-of-range text such as
        // `1e999` (as infinity); none is a value a float setting holds.
        PropKind::Float => Ok(toml::Value::Float(
            value_str
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    reject(
                        "float",
                        ::serde_json::json!({"kind": "float", "got_len": value_str.len()}),
                    );
                    anyhow::Error::msg(format!("Invalid float value '{value_str}'"))
                })?,
        )),
        PropKind::String | PropKind::Enum | PropKind::AliasRef => {
            Ok(toml::Value::String(value_str.to_string()))
        }
        PropKind::StringArray => {
            let trimmed = value_str.trim();
            // Accept JSON/TOML array syntax: ["a", "b", "c"]
            if trimmed.starts_with('[')
                && let Ok(arr) = serde_json::from_str::<Vec<String>>(trimmed)
            {
                return Ok(toml::Value::Array(
                    arr.into_iter()
                        .filter(|s| !s.is_empty() && s != crate::traits::UNSET_DISPLAY)
                        .map(toml::Value::String)
                        .collect(),
                ));
            }
            // Fall back to comma-separated input.
            let items = value_str
                .split(',')
                .map(|s| toml::Value::String(s.trim().to_string()))
                .filter(|v| {
                    v.as_str()
                        .is_some_and(|s| !s.is_empty() && s != crate::traits::UNSET_DISPLAY)
                })
                .collect();
            Ok(toml::Value::Array(items))
        }
        // `Vec<T>` of structs: round-trip a JSON array of objects to a
        // TOML array. JSON `null` (used by serde for `Option::None`) is
        // dropped because TOML has no null - the absent key conveys the
        // same meaning when the field deserializes back into `Option<T>`.
        PropKind::ObjectArray => {
            let v: serde_json::Value = serde_json::from_str(value_str).map_err(|e| {
                reject(
                    "object_array",
                    ::serde_json::json!({"kind": "object_array", "error": format!("{}", e)}),
                );
                anyhow::Error::msg(format!("invalid JSON array of objects: {e}"))
            })?;
            json_to_toml(v).ok_or_else(|| {
                reject(
                    "object_array_nulls",
                    ::serde_json::json!({"kind": "object_array", "reason": "all-null"}),
                );
                anyhow::Error::msg("JSON value contained only nulls, nothing to write")
            })
        }
        // Struct-shaped scalar: parse the JSON object into a TOML table so
        // the parent serde round-trip deserializes into the typed struct
        // (e.g. `Option<ModelPricing>`). Inserting a raw String here would
        // fail serde because the field is typed, not free-form text.
        PropKind::Object => {
            let v: serde_json::Value = serde_json::from_str(value_str).map_err(|e| {
                reject(
                    "object",
                    ::serde_json::json!({"kind": "object", "error": format!("{}", e)}),
                );
                anyhow::Error::msg(format!("invalid JSON object: {e}"))
            })?;
            if !matches!(v, serde_json::Value::Object(_)) {
                reject(
                    "object_shape",
                    ::serde_json::json!({"kind": "object", "got_shape": "non-object"}),
                );
                anyhow::bail!("Object field requires a JSON object; got {v}");
            }
            json_to_toml(v).ok_or_else(|| {
                reject(
                    "object_nulls",
                    ::serde_json::json!({"kind": "object", "reason": "all-null"}),
                );
                anyhow::Error::msg("JSON object contained only nulls, nothing to write")
            })
        }
        // Secret-map container rows are intercepted by the Configurable
        // derive (entries are set per `<path>.<KEY>`); reaching the generic
        // parser means a caller bypassed that routing.
        PropKind::SecretMap => {
            reject(
                "secret_map",
                ::serde_json::json!({"kind": "secret_map", "reason": "container-not-settable"}),
            );
            anyhow::bail!("key/value map fields are set per entry as `<path>.<KEY>`")
        }
    }
}

/// Preserve the legacy `config set` and environment-override grammar for the
/// untagged `MemoryGrant` array while still accepting its structured JSON form.
fn parse_memory_grant_array(value_str: &str) -> anyhow::Result<toml::Value> {
    let trimmed = value_str.trim();
    if trimmed.is_empty() || trimmed == crate::traits::UNSET_DISPLAY {
        return Ok(toml::Value::Array(Vec::new()));
    }

    if trimmed.starts_with('[') {
        let value: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| anyhow::Error::msg(format!("invalid JSON memory grant array: {e}")))?;
        return json_to_toml(value)
            .ok_or_else(|| anyhow::Error::msg("JSON memory grant array contained only nulls"));
    }

    Ok(toml::Value::Array(
        trimmed
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty() && *item != crate::traits::UNSET_DISPLAY)
            .map(|item| toml::Value::String(item.to_string()))
            .collect(),
    ))
}

/// Walk a `serde_json::Value` into a `toml::Value`, dropping any `null`s
/// (TOML has no null; absence of a key conveys `Option::None`).
fn json_to_toml(v: serde_json::Value) -> Option<toml::Value> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(toml::Value::Boolean(b)),
        serde_json::Value::String(s) => Some(toml::Value::String(s)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(toml::Value::Integer(i))
            } else if let Some(u) = n.as_u64() {
                // TOML integers are i64; clamp pathological u64 values.
                Some(toml::Value::Integer(i64::try_from(u).unwrap_or(i64::MAX)))
            } else {
                n.as_f64().map(toml::Value::Float)
            }
        }
        serde_json::Value::Array(items) => Some(toml::Value::Array(
            items.into_iter().filter_map(json_to_toml).collect(),
        )),
        serde_json::Value::Object(map) => {
            let mut table = toml::map::Map::new();
            for (k, val) in map {
                if let Some(tv) = json_to_toml(val) {
                    table.insert(k, tv);
                }
            }
            Some(toml::Value::Table(table))
        }
    }
}

pub fn validate_alias_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("alias must not be empty".to_string());
    }
    if key.len() > 63 {
        return Err(format!(
            "alias '{}' is too long ({} chars); maximum is 63",
            key,
            key.len()
        ));
    }
    let first = key
        .chars()
        .next()
        .ok_or_else(|| "alias must not be empty".to_string())?;
    let last = key
        .chars()
        .next_back()
        .ok_or_else(|| "alias must not be empty".to_string())?;
    if !matches!(first, 'a'..='z' | '0'..='9') {
        return Err(format!(
            "alias '{key}' must start with a lowercase letter or digit"
        ));
    }
    if !matches!(last, 'a'..='z' | '0'..='9') {
        return Err(format!(
            "alias '{key}' must end with a lowercase letter or digit"
        ));
    }
    if key.contains("__") {
        return Err(format!(
            "alias '{key}' must not contain `__`; it is reserved as the env-var grammar's path separator"
        ));
    }
    for ch in key.chars() {
        if !matches!(ch, 'a'..='z' | '0'..='9' | '_') {
            return Err(format!(
                "alias '{}' contains invalid character {:?}; \
                 only lowercase letters, digits, and single underscores are allowed (no hyphen, no uppercase)",
                key, ch
            ));
        }
    }
    Ok(())
}

#[must_use]
pub fn resolve_field_path(known_paths: &[String], raw: &str) -> String {
    let raw_segs: Vec<&str> = raw.split('.').collect();
    for known in known_paths {
        let known_segs: Vec<&str> = known.split('.').collect();
        if known_segs.len() != raw_segs.len() {
            continue;
        }
        let final_index = known_segs.len().saturating_sub(1);
        let all_match = known_segs
            .iter()
            .zip(raw_segs.iter())
            .enumerate()
            .all(|(idx, (k, r))| {
                k == r
                    || (k.contains('-') && k.replace('-', "_") == **r)
                    || (idx == final_index && k.contains('_') && k.replace('_', "-") == **r)
            });
        if all_match {
            return known.clone();
        }
    }
    raw.to_string()
}

pub fn kebab_to_snake(key: &str) -> String {
    key.replace('-', "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every text a read produces in place of a secret is recognised, from
    /// the same definitions that produce it.
    #[test]
    fn is_secret_placeholder_recognises_every_read_placeholder() {
        let masked_snapshot_list =
            serde_json::to_string(&[crate::traits::MASKED_SECRET, crate::traits::MASKED_SECRET])
                .unwrap();
        for placeholder in [
            SECRET_MASK.to_string(),
            SECRET_READBACK.to_string(),
            crate::traits::MASKED_SECRET.to_string(),
            secret_list_mask(1),
            secret_list_mask(3),
            masked_snapshot_list,
        ] {
            assert!(
                is_secret_placeholder(&placeholder),
                "`{placeholder}` is a read placeholder"
            );
        }
    }

    /// Only a whole placeholder counts: a value with asterisks among other
    /// characters, or a list with one real item, is a value.
    #[test]
    fn is_secret_placeholder_rejects_values_that_only_contain_asterisks() {
        for value in [
            "",
            "*",
            "***",
            "*****",
            "****x",
            "x****",
            " ****",
            "**** (encrypted) ",
            "***MASKED***x",
            "[]",
            "[****, x]",
            "[\"***MASKED***\", \"real\"]",
            "****, ****",
        ] {
            assert!(
                !is_secret_placeholder(value),
                "a {}-byte value is not a placeholder",
                value.len()
            );
        }
    }

    #[test]
    fn secret_placeholder_refusal_says_it_is_a_placeholder_and_names_only_the_path() {
        let error = refuse_secret_placeholder("channels.x.alias.token", SECRET_READBACK)
            .expect_err("a placeholder is refused");
        let message = error.to_string();
        assert!(message.contains("channels.x.alias.token"));
        assert!(message.contains("placeholder"));
        assert!(refuse_secret_placeholder("channels.x.alias.token", "real-value").is_ok());
    }

    #[test]
    fn route_hashmap_path_handles_deep_inner_paths() {
        // Regression: AliasedAgentConfig has nested fields like
        // `agent.thinking.<...>` (3+ segments under the alias key). The
        // earlier rsplit-once parser would mis-route, yielding hm_key =
        // "fake123.agent.thinking" instead of "fake123".
        let keys = ["fake123"];
        let got = route_hashmap_path(
            "agents.fake123.agent.thinking.default-level",
            "",
            "agents",
            "",
            keys.iter().copied(),
        );
        assert_eq!(
            got,
            Some(("fake123", "agent.thinking.default-level".to_string()))
        );
    }

    #[test]
    fn route_hashmap_path_picks_longest_dotted_key() {
        // Custom-URL keys may contain dots; the longest matching key
        // wins so `custom:https://example/v1` is preferred over `custom`.
        let keys = ["custom", "custom:https://example/v1"];
        let got = route_hashmap_path(
            "providers.models.custom:https://example/v1.api-key",
            "",
            "providers.models",
            "",
            keys.iter().copied(),
        );
        assert_eq!(
            got,
            Some(("custom:https://example/v1", "api-key".to_string()))
        );
    }

    // ── route_vec_path ────────────────────────────────────────────────────

    #[test]
    fn route_vec_path_hits_single_element_with_inner_suffix() {
        let keys = [(0usize, "fs"), (1, "github")];
        let got = route_vec_path(
            "mcp.servers.fs.url",
            "mcp",
            "servers",
            "mcp.servers",
            keys.iter().copied(),
        );
        assert_eq!(
            got,
            VecRoute::Hit {
                index: 0,
                inner_name: "mcp.servers.url".to_string(),
            }
        );
    }

    #[test]
    fn route_vec_path_routes_deep_inner_path() {
        // McpServerConfig has `headers` which is a HashMap; full path is
        // `mcp.servers.<name>.headers.<header-key>`. The router must
        // forward `headers.<header-key>` as the inner name.
        let keys = [(0usize, "primary")];
        let got = route_vec_path(
            "mcp.servers.primary.headers.authorization",
            "mcp",
            "servers",
            "mcp.servers",
            keys.iter().copied(),
        );
        assert_eq!(
            got,
            VecRoute::Hit {
                index: 0,
                inner_name: "mcp.servers.headers.authorization".to_string(),
            }
        );
    }

    #[test]
    fn route_vec_path_misses_on_wrong_prefix() {
        let keys = [(0usize, "fs")];
        let got = route_vec_path(
            "providers.models.anthropic.default.api-key",
            "mcp",
            "servers",
            "mcp.servers",
            keys.iter().copied(),
        );
        assert_eq!(got, VecRoute::Miss);
    }

    #[test]
    fn route_vec_path_misses_on_unknown_natural_key() {
        let keys = [(0usize, "fs"), (1, "github")];
        let got = route_vec_path(
            "mcp.servers.unknown.url",
            "mcp",
            "servers",
            "mcp.servers",
            keys.iter().copied(),
        );
        assert_eq!(got, VecRoute::Miss);
    }

    #[test]
    fn route_vec_path_picks_longest_dotted_natural_key() {
        // An operator may name an MCP server `acme.tools` (TOML allows
        // any string for `name`). The router must prefer the longer
        // key when one is a prefix of another.
        let keys = [(0usize, "acme"), (1, "acme.tools")];
        let got = route_vec_path(
            "mcp.servers.acme.tools.url",
            "mcp",
            "servers",
            "mcp.servers",
            keys.iter().copied(),
        );
        assert_eq!(
            got,
            VecRoute::Hit {
                index: 1,
                inner_name: "mcp.servers.url".to_string(),
            }
        );
    }

    #[test]
    fn route_vec_path_reports_ambiguous_duplicates() {
        // Two entries share the same `name`. validate_mcp_config catches
        // this at save time, but until the user repairs the config the
        // router must refuse to silently edit one of them.
        let keys = [(0usize, "fs"), (1, "fs")];
        let got = route_vec_path(
            "mcp.servers.fs.url",
            "mcp",
            "servers",
            "mcp.servers",
            keys.iter().copied(),
        );
        assert_eq!(
            got,
            VecRoute::Ambiguous {
                key: "fs",
                count: 2,
            }
        );
    }

    #[test]
    fn route_vec_path_skips_empty_natural_keys() {
        // A newly-inserted entry that hasn't had `name` set yet must
        // not match every otherwise-unmatched path via the empty key.
        let keys = [(0usize, ""), (1, "fs")];
        let got = route_vec_path(
            "mcp.servers.fs.url",
            "mcp",
            "servers",
            "mcp.servers",
            keys.iter().copied(),
        );
        assert_eq!(
            got,
            VecRoute::Hit {
                index: 1,
                inner_name: "mcp.servers.url".to_string(),
            }
        );
    }

    #[test]
    fn route_vec_path_treats_bare_element_path_as_miss() {
        // `mcp.servers.fs` with no trailing field addresses the element
        // itself, not a property; routing into properties must miss so
        // callers fall through to map_keys-shaped APIs.
        let keys = [(0usize, "fs")];
        let got = route_vec_path(
            "mcp.servers.fs",
            "mcp",
            "servers",
            "mcp.servers",
            keys.iter().copied(),
        );
        assert_eq!(got, VecRoute::Miss);
    }

    #[test]
    fn route_vec_path_honours_my_prefix() {
        // Same field name nested under a non-empty outer prefix
        // (the way the derive will actually call it for the top-level
        // Mcp section: my_prefix="mcp", field_name="servers").
        let keys = [(0usize, "fs")];
        let got = route_vec_path(
            "mcp.servers.fs.transport",
            "mcp",
            "servers",
            "mcp.servers",
            keys.iter().copied(),
        );
        assert_eq!(
            got,
            VecRoute::Hit {
                index: 0,
                inner_name: "mcp.servers.transport".to_string(),
            }
        );
    }

    /// Every text path that sets a float property (`config set`, RPC
    /// `config/set`, the gateway's PATCH after coercion, env overrides,
    /// Quickstart's field writes) reaches this parse. Text that `str::parse`
    /// reads as infinity or NaN is refused like text that is not a number.
    #[test]
    fn parse_float_refuses_non_finite_text() {
        for text in [
            "inf", "+inf", "-inf", "Infinity", "infinity", "NaN", "nan", "1e999", "-1e999",
        ] {
            let err = parse_prop_value(text, PropKind::Float).expect_err(text);
            assert_eq!(err.to_string(), format!("Invalid float value '{text}'"));
        }
        let err = parse_prop_value("abc", PropKind::Float).expect_err("abc");
        assert_eq!(err.to_string(), "Invalid float value 'abc'");
    }

    #[test]
    fn parse_float_keeps_finite_edge_values() {
        for (text, want) in [
            ("-0.0", -0.0_f64),
            ("5e-324", 5e-324),
            ("1.7976931348623157e308", f64::MAX),
            ("-1.7976931348623157e308", f64::MIN),
            ("5", 5.0),
            ("0", 0.0),
        ] {
            let got = parse_prop_value(text, PropKind::Float)
                .unwrap()
                .as_float()
                .unwrap();
            assert_eq!(got.to_bits(), want.to_bits(), "{text}");
        }
    }

    /// Text that is finite as an `f64` but too large for an `f32` field
    /// would deserialize to infinity. It is refused like non-finite text,
    /// and the value already set is kept. The largest finite `f32` stores.
    #[test]
    fn serde_set_prop_refuses_a_value_that_overflows_an_f32_field() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Narrow {
            threshold: f32,
        }
        let mut narrow = Narrow { threshold: 0.01 };
        for text in ["1e39", "-1e39", "3.5e38"] {
            let err = serde_set_prop(
                &mut narrow,
                "narrow",
                "narrow.threshold",
                text,
                PropKind::Float,
                false,
                false,
            )
            .expect_err(text);
            assert_eq!(
                err.to_string(),
                format!("Invalid float value '{text}' (invalid value: too large for this field)")
            );
            assert_eq!(
                crate::api_error::classify_validation_message(&err.to_string()),
                crate::api_error::ConfigApiCode::ValueTypeMismatch,
                "{text}"
            );
            assert_eq!(narrow.threshold.to_bits(), 0.01_f32.to_bits(), "{text}");
        }
        serde_set_prop(
            &mut narrow,
            "narrow",
            "narrow.threshold",
            "3.4028235e38",
            PropKind::Float,
            false,
            false,
        )
        .unwrap();
        assert_eq!(narrow.threshold, f32::MAX);
    }

    #[test]
    fn parse_string_array_splits_on_comma() {
        let result = parse_prop_value("alice, bob, charlie", PropKind::StringArray).unwrap();
        let arr = result.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0].as_str(), Some("alice"));
        assert_eq!(arr[1].as_str(), Some("bob"));
        assert_eq!(arr[2].as_str(), Some("charlie"));
    }

    #[test]
    fn parse_string_array_empty_input_gives_empty_array() {
        let result = parse_prop_value("", PropKind::StringArray).unwrap();
        assert_eq!(result.as_array().unwrap().len(), 0);
    }

    #[test]
    fn parse_string_array_single_value() {
        let result = parse_prop_value("alice", PropKind::StringArray).unwrap();
        let arr = result.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].as_str(), Some("alice"));
    }

    #[test]
    fn parse_string_array_drops_unset_sentinel() {
        let bare = parse_prop_value(crate::traits::UNSET_DISPLAY, PropKind::StringArray).unwrap();
        assert_eq!(bare.as_array().unwrap().len(), 0);
        let json = parse_prop_value(r#"["<unset>", "/real"]"#, PropKind::StringArray).unwrap();
        let arr = json.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].as_str(), Some("/real"));
    }

    #[test]
    fn parse_string_array_quote_in_value_is_literal() {
        let result = parse_prop_value(r#"tok1, p@ss"word"#, PropKind::StringArray).unwrap();
        let arr = result.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0].as_str(), Some("tok1"));
        assert_eq!(arr[1].as_str(), Some(r#"p@ss"word"#));
    }

    #[test]
    fn parse_memory_grant_array_accepts_legacy_and_structured_forms() {
        let legacy = parse_memory_grant_array("beta, gamma").unwrap();
        assert_eq!(legacy.as_array().unwrap().len(), 2);
        assert_eq!(legacy.as_array().unwrap()[0].as_str(), Some("beta"));

        let mixed =
            parse_memory_grant_array(r#"["beta", {"agent":"gamma", "categories":["facts"]}]"#)
                .unwrap();
        assert_eq!(mixed.as_array().unwrap().len(), 2);
        assert_eq!(
            mixed.as_array().unwrap()[1]["agent"],
            toml::Value::String("gamma".into())
        );
    }

    // ── validate_alias_key ────────────────────────────────────────────────

    #[test]
    fn validate_alias_key_accepts_lowercase_alphanumeric_with_underscore() {
        assert!(validate_alias_key("default").is_ok());
        assert!(validate_alias_key("work").is_ok());
        assert!(validate_alias_key("alias123").is_ok());
        assert!(validate_alias_key("a").is_ok());
        assert!(validate_alias_key("prod2024").is_ok());
        // V0.8.0: env-var grammar uses `__` as separator, so single `_`
        // inside an alias is unambiguous.
        assert!(validate_alias_key("prod_v2").is_ok());
        assert!(validate_alias_key("staging_api").is_ok());
    }

    #[test]
    fn validate_alias_key_rejects_empty() {
        assert!(validate_alias_key("").is_err());
    }

    #[test]
    fn validate_alias_key_rejects_uppercase() {
        // Leading uppercase trips the start-char rule.
        let err = validate_alias_key("MyAlias").unwrap_err();
        assert!(err.contains("must start with"), "{err}");
        let err = validate_alias_key("A").unwrap_err();
        assert!(err.contains("must start with"), "{err}");
        // Embedded uppercase trips the per-char rule.
        let err = validate_alias_key("myAlias").unwrap_err();
        assert!(err.contains("invalid character"), "{err}");
    }

    #[test]
    fn validate_alias_key_rejects_leading_underscore() {
        let err = validate_alias_key("_bad").unwrap_err();
        assert!(err.contains("must start with"), "{err}");
    }

    #[test]
    fn validate_alias_key_rejects_trailing_underscore() {
        let err = validate_alias_key("bad_").unwrap_err();
        assert!(err.contains("must end with"), "{err}");
    }

    #[test]
    fn validate_alias_key_rejects_double_underscore() {
        let err = validate_alias_key("foo__bar").unwrap_err();
        assert!(err.contains("must not contain `__`"), "{err}");
    }

    #[test]
    fn validate_alias_key_rejects_hyphen() {
        // V0.8.0: hyphens are illegal in env-var identifiers.
        let err = validate_alias_key("my-alias").unwrap_err();
        assert!(err.contains("invalid character"), "{err}");
    }

    #[test]
    fn validate_alias_key_rejects_dot() {
        let err = validate_alias_key("my.alias").unwrap_err();
        assert!(err.contains("invalid character"), "{err}");
    }

    #[test]
    fn validate_alias_key_rejects_slash() {
        let err = validate_alias_key("my/alias").unwrap_err();
        assert!(err.contains("invalid character"), "{err}");
    }

    #[test]
    fn validate_alias_key_rejects_space() {
        let err = validate_alias_key("my alias").unwrap_err();
        assert!(err.contains("invalid character"), "{err}");
    }

    #[test]
    fn validate_alias_key_rejects_over_63_chars() {
        let long = "a".repeat(64);
        let err = validate_alias_key(&long).unwrap_err();
        assert!(err.contains("too long"), "{err}");
    }

    #[test]
    fn validate_alias_key_accepts_exactly_63_chars() {
        let at_limit = "a".repeat(63);
        assert!(validate_alias_key(&at_limit).is_ok());
    }

    #[test]
    fn validate_alias_key_rejects_windows_reserved_chars() {
        for ch in [':', '*', '?', '"', '<', '>', '|', '\\'] {
            let key = format!("alias{ch}name");
            assert!(
                validate_alias_key(&key).is_err(),
                "expected rejection of char {ch:?} in alias key"
            );
        }
    }

    #[test]
    fn resolve_field_path_canonicalizes_snake_field_segments() {
        let known = vec![
            "providers.models.anthropic.my_bot.api-key".to_string(),
            "providers.models.anthropic.my_bot.model".to_string(),
        ];
        // User typed snake `api_key`; alias `my_bot` stays untouched
        // because the canonical segment has no `-`.
        assert_eq!(
            resolve_field_path(&known, "providers.models.anthropic.my_bot.api_key"),
            "providers.models.anthropic.my_bot.api-key",
        );
    }

    #[test]
    fn resolve_field_path_passes_through_canonical_input() {
        let known = vec!["providers.models.anthropic.my_bot.api-key".to_string()];
        assert_eq!(
            resolve_field_path(&known, "providers.models.anthropic.my_bot.api-key"),
            "providers.models.anthropic.my_bot.api-key",
        );
    }

    #[test]
    fn resolve_field_path_canonicalizes_kebab_final_field_segments() {
        let known = vec!["providers.models.deepseek.default.api_key".to_string()];
        assert_eq!(
            resolve_field_path(&known, "providers.models.deepseek.default.api-key"),
            "providers.models.deepseek.default.api_key",
        );
    }

    #[test]
    fn resolve_field_path_returns_raw_when_no_match() {
        let known: Vec<String> = vec![];
        assert_eq!(resolve_field_path(&known, "no.such.path"), "no.such.path");
    }

    #[test]
    fn resolve_field_path_does_not_corrupt_snake_alias() {
        // `my_bot` is an alias; user typed it correctly; we must not
        // turn it into `my-bot` while resolving an api_key snake input.
        let known = vec!["providers.models.anthropic.my_bot.api-key".to_string()];
        let resolved = resolve_field_path(&known, "providers.models.anthropic.my_bot.api_key");
        assert!(resolved.contains("my_bot"));
        assert!(!resolved.contains("my-bot"));
    }

    #[test]
    fn kebab_to_snake_converts_hyphens() {
        assert_eq!(kebab_to_snake("api-key"), "api_key");
        assert_eq!(kebab_to_snake("bot-token"), "bot_token");
        assert_eq!(kebab_to_snake("allowed-users"), "allowed_users");
        assert_eq!(kebab_to_snake("external-peers"), "external_peers");
    }

    #[test]
    fn kebab_to_snake_noop_for_plain_keys() {
        assert_eq!(kebab_to_snake("uri"), "uri");
        assert_eq!(kebab_to_snake("model"), "model");
        assert_eq!(kebab_to_snake(""), "");
    }

    // ── is_unknown_property_error ───────────────────────────────────────

    #[test]
    fn is_unknown_property_error_matches_the_exact_generated_sentinel() {
        // Same construction the two real fallbacks use.
        let marker = anyhow::Error::msg(format!("Unknown property '{}'", "gateway.port"));
        assert!(is_unknown_property_error(&marker, "gateway.port"));
    }

    #[test]
    fn is_unknown_property_error_matches_a_context_wrapped_typed_sentinel() {
        let marker = anyhow::Error::msg(format!("Unknown property '{}'", "gateway.port"))
            .context("while routing a nested property");
        assert!(is_unknown_property_error(&marker, "gateway.port"));
    }

    #[test]
    fn is_unknown_property_error_rejects_an_exact_text_non_string_error() {
        let lookalike =
            anyhow::Error::new(std::io::Error::other("Unknown property 'gateway.port'"));
        assert_eq!(lookalike.to_string(), "Unknown property 'gateway.port'");
        assert!(!is_unknown_property_error(&lookalike, "gateway.port"));
    }

    #[test]
    fn is_unknown_property_error_rejects_a_value_error_that_merely_shares_the_prefix() {
        // A genuine value error (e.g. a future or custom nested
        // validator/deserializer failure) can happen to start with the same
        // "Unknown property" text as the generated fall-through marker
        // without being that marker. Built the same way the real
        // constructors build their errors (`anyhow::Error::msg(String)`),
        // so this exercises the exact downcast path the classifier prefers.
        let value_error = anyhow::Error::msg(
            "Unknown property value rejected by a custom field validator".to_string(),
        );
        assert!(
            !is_unknown_property_error(&value_error, "gateway.port"),
            "a value error sharing the marker's prefix must not be classified as \
             'not mine' just because it starts with the same text — doing so would \
             have it silently retried/masked instead of propagated"
        );
    }

    #[test]
    fn is_unknown_property_error_rejects_sentinel_for_a_different_name() {
        // The sentinel for one property must not be mistaken for the
        // sentinel of another — exact-name matching, not just exact-text
        // matching against some fixed literal.
        let marker = anyhow::Error::msg(format!("Unknown property '{}'", "gateway.port"));
        assert!(!is_unknown_property_error(&marker, "gateway.host"));
    }
}

#[cfg(test)]
mod registry_reflection_tests {
    use crate::traits::MaskSecrets;
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use zeroclaw_macros::Configurable;

    #[derive(Debug, Default, Serialize, Deserialize, Configurable)]
    #[prefix = "profiles"]
    struct Model {
        id: String,
    }

    #[derive(Debug, Default, Serialize, Deserialize, Configurable)]
    #[prefix = "profiles"]
    struct Profile {
        #[nested]
        #[resource_key]
        models: HashMap<String, Model>,
    }

    #[derive(Debug, Default, Serialize, Deserialize, Configurable)]
    #[prefix = "profiles.openai"]
    struct Family {
        #[nested]
        #[serde(flatten)]
        base: Profile,
    }

    #[derive(Debug, Default, Serialize, Deserialize, Configurable)]
    #[prefix = "root"]
    struct Catalog {
        #[nested]
        profiles: HashMap<String, Family>,
    }

    #[test]
    fn nested_map_crud_rebases_flattened_prefix_and_preserves_dotted_keys() {
        let mut family = Family::default();
        let sections = Family::map_key_sections();
        let section = &sections
            .iter()
            .find(|section| section.path.ends_with(".models"))
            .unwrap()
            .path;
        assert_eq!(section, "profiles.openai.models");
        assert!(family.create_map_key(section, "chat.fast").unwrap());
        assert_eq!(family.get_map_keys(section).unwrap(), vec!["chat.fast"]);
        assert!(
            family
                .rename_map_key(section, "chat.fast", "chat.backup")
                .unwrap()
        );
        assert!(family.delete_map_key(section, "chat.backup").unwrap());

        let mut catalog = Catalog::default();
        catalog
            .profiles
            .insert("gateway.prod".into(), Family::default());
        let section = "root.profiles.gateway.prod.models";
        assert!(catalog.create_map_key(section, "chat.fast").unwrap());
        assert_eq!(catalog.get_map_keys(section).unwrap(), vec!["chat.fast"]);
        assert!(
            catalog.profiles["gateway.prod"]
                .base
                .models
                .contains_key("chat.fast")
        );
        assert!(
            catalog
                .rename_map_key(section, "chat.fast", "chat.backup")
                .unwrap()
        );
        assert!(catalog.delete_map_key(section, "chat.backup").unwrap());
        assert!(catalog.get_map_keys(section).unwrap().is_empty());
    }

    #[derive(Debug, Default, Serialize, Deserialize, Configurable)]
    #[prefix = "sample"]
    #[secret_hook = "extension_secrets"]
    struct SecretSample {
        #[secret]
        token: String,
        #[serde(skip)]
        extra: String,
    }

    mod extension_secrets {
        use super::SecretSample;
        use crate::secrets::SecretStore;
        use crate::traits::{MASKED_SECRET, SecretField, SecretFieldInfo};

        pub fn secret_fields(value: &SecretSample, fields: &mut Vec<SecretFieldInfo>) {
            fields.push(SecretFieldInfo {
                name: "sample.extra",
                category: "sample",
                is_set: !value.extra.is_empty(),
            });
        }

        pub fn encrypt_secrets(
            value: &mut SecretSample,
            store: &SecretStore,
        ) -> anyhow::Result<()> {
            value.extra.encrypt_in_place(store, "sample.extra")
        }

        pub fn decrypt_secrets(
            value: &mut SecretSample,
            store: &SecretStore,
        ) -> anyhow::Result<()> {
            value.extra.decrypt_in_place(store, "sample.extra")
        }

        pub fn mask_secrets(value: &mut SecretSample) -> anyhow::Result<()> {
            anyhow::ensure!(value.extra != "fixture-error", "extension mask failed");
            if !value.extra.is_empty() {
                value.extra = MASKED_SECRET.to_owned();
            }
            Ok(())
        }

        pub fn restore_secrets_from(
            value: &mut SecretSample,
            current: &SecretSample,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(current.extra != "fixture-error", "extension restore failed");
            if value.extra == MASKED_SECRET {
                value.extra.clone_from(&current.extra);
            }
            Ok(())
        }
    }

    #[test]
    fn extension_secret_hooks_join_the_existing_secret_lifecycle() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::secrets::SecretStore::new(directory.path(), true);
        let mut value = SecretSample {
            token: "fixture-static".into(),
            extra: "fixture-extension".into(),
        };
        assert_eq!(value.secret_fields().len(), 2);
        value.encrypt_secrets(&store).unwrap();
        assert_ne!(value.token, "fixture-static");
        assert_ne!(value.extra, "fixture-extension");
        value.decrypt_secrets(&store).unwrap();
        assert_eq!(value.token, "fixture-static");
        assert_eq!(value.extra, "fixture-extension");
        let mut masked = SecretSample {
            token: value.token.clone(),
            extra: value.extra.clone(),
        };
        masked.mask_secrets().unwrap();
        assert_eq!(masked.token, crate::traits::MASKED_SECRET);
        assert_eq!(masked.extra, crate::traits::MASKED_SECRET);
        masked.restore_secrets_from(&value).unwrap();
        assert_eq!(masked.token, value.token);
        assert_eq!(masked.extra, value.extra);
    }

    #[test]
    fn extension_secret_hook_errors_reach_the_caller() {
        let mut value = SecretSample {
            token: String::new(),
            extra: "fixture-error".into(),
        };
        assert!(
            value
                .mask_secrets()
                .unwrap_err()
                .to_string()
                .contains("extension mask failed")
        );
        let mut masked = SecretSample::default();
        assert!(
            masked
                .restore_secrets_from(&value)
                .unwrap_err()
                .to_string()
                .contains("extension restore failed")
        );
    }

    #[zeroclaw_macros::normalize_config_input(normalize)]
    #[derive(Debug, Serialize)]
    struct Admission {
        #[serde(default)]
        name: String,
        #[cfg(any())]
        excluded: String,
    }

    fn normalize(input: &mut Admission) -> anyhow::Result<()> {
        anyhow::ensure!(input.name != "invalid", "invalid admission fixture");
        input.name = input.name.trim().to_owned();
        Ok(())
    }

    #[test]
    fn input_normalization_runs_before_publication_and_propagates_errors() {
        let input: Admission = toml::from_str("name = '  chat.fast  '").unwrap();
        assert_eq!(input.name, "chat.fast");
        assert!(toml::from_str::<Admission>("name = 'invalid'").is_err());
        assert_eq!(toml::from_str::<Admission>("").unwrap().name, "");
    }
}
