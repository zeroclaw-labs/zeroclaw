use proc_macro::TokenStream;
use quote::{ToTokens, quote};
use syn::{
    Data, DeriveInput, Fields, GenericArgument, Lit, Meta, PathArguments, parse_macro_input,
};

/// Check if a type is a known compound container (Vec, HashMap, etc.)
/// that should be skipped from property enumeration.
fn is_compound_type(ty: &syn::Type) -> bool {
    let syn::Type::Path(type_path) = ty else {
        return false;
    };
    let Some(ident) = type_path.path.segments.last().map(|s| &s.ident) else {
        return false;
    };
    ident == "Vec" || ident == "HashMap"
}

/// Check if any `#[serde(...)]` attribute on the field contains `skip` or
/// `skip_serializing`, both of which keep the field out of property
/// enumeration.
///
/// `skip_serializing` (the bare form, not `skip_serializing_if`) marks a
/// write-only field: it may still deserialize, but it is never written back
/// out. Such a field cannot be a settable property, because a `set_prop` on
/// it is silently discarded by the next save and the value is gone after the
/// following reload. Excluding it here keeps property enumeration limited to
/// fields that actually survive a save/reload round-trip.
fn has_serde_skip(field: &syn::Field) -> bool {
    has_serde_meta(field, "skip") || has_serde_meta(field, "skip_serializing")
}

fn has_serde_flatten(field: &syn::Field) -> bool {
    has_serde_meta(field, "flatten")
}

/// Check if any `#[serde(...)]` attribute on the field contains `default`
/// (bare `default` or `default = "fn"`).
fn has_serde_default(field: &syn::Field) -> bool {
    has_serde_meta(field, "default")
}

fn has_serde_meta(field: &syn::Field, ident: &str) -> bool {
    attrs_have_serde_meta(&field.attrs, ident)
}

/// Check if any `#[serde(...)]` attribute in `attrs` contains `ident`
/// (bare `ident` or `ident = "fn"`). Shared by field-level checks
/// (`has_serde_meta`) and struct/container-level checks (e.g. a struct
/// carrying `#[serde(default)]` on itself, which makes all its fields
/// optional at deserialize time regardless of their own attributes).
fn attrs_have_serde_meta(attrs: &[syn::Attribute], ident: &str) -> bool {
    for attr in attrs {
        if attr.path().is_ident("serde")
            && let Ok(nested) = attr.parse_args_with(
                syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
            )
        {
            for meta in &nested {
                if meta.path().is_ident(ident) {
                    return true;
                }
            }
        }
    }
    false
}

/// Derive macro that generates secret and property methods for config structs.
///
/// # Attributes
///
/// - `#[secret]` on a `String`, `Option<String>`, `PathBuf`, or
///   `Option<PathBuf>` field marks it as a secret. The exported JSON Schema
///   is derived separately by schemars, so the field also needs
///   `#[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]`;
///   the `zeroclaw-config` test
///   `secret_config_fields_are_x_secret_in_the_exported_schema` fails without it.
/// - `#[nested]` on a nested struct or `Option<StructWithSecrets>` field
///   delegates secret discovery and setting to the child.
/// - `#[prefix = "channels.matrix"]` on the struct sets the dotted path prefix.
/// - `#[application = "model_provider_refresh"]` on a struct classifies all
///   emitted children, or on a scalar field classifies only that property.
///   Unannotated properties require reload.
/// - `#[alias_source(Variant)]` on `Vec<String>` or `Option<Vec<String>>`
///   declares its canonical `AliasSource` namespace. Unannotated vectors
///   retain the text editor, including order-sensitive reference lists.
/// - `#[field_metadata = "path::to::annotator"]` on a struct enriches its
///   property fields after nested paths have been resolved.
/// - `#[multiline]` on a string field hints surfaces to render a multi-line
///   text area (e.g. a PEM key body) instead of a single-line input.
///
/// # Generated methods
///
/// ## Secret methods
/// - `secret_fields(&self) -> Vec<SecretFieldInfo>`
/// - `set_secret(&mut self, name: &str, value: String) -> Result<()>`
/// - `encrypt_secrets(&mut self, store: &SecretStore) -> Result<()>`
/// - `decrypt_secrets(&mut self, store: &SecretStore) -> Result<()>`
///
/// `#[secret(defer_decryption)]` preserves ciphertext during generic loading.
/// Masking and encrypted saves still apply; the trusted consumer must resolve
/// the value at use time and handle an unreadable record independently.
///
/// ## Property methods
/// - `prop_fields(&self) -> Vec<PropFieldInfo>` — enumerate all fields
/// - `get_prop(&self, name: &str) -> Result<String>` — get current value as string
/// - `set_prop(&mut self, name: &str, value_str: &str) -> Result<()>` — parse string and set
/// - `prop_is_secret(name: &str) -> bool` — static check
/// - `init_defaults(&mut self, prefix: Option<&str>) -> Vec<&'static str>` — instantiate None nested sections
///
/// # Adding a new config struct
///
/// 1. Derive `Configurable` and `Default`, set `#[prefix]`, add `enabled` if the
///    section is opt-in:
///
/// ```ignore
/// use zeroclaw_macros::Configurable;
///
/// #[derive(Debug, Clone, Default, Serialize, Deserialize, Configurable)]
/// #[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
/// #[prefix = "channels.your-channel"]
/// pub struct YourChannelConfig {
///     #[serde(default)]
///     pub enabled: bool,
///     #[secret]
///     #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
///     pub bot_token: String,
///     #[secret]
///     #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
///     pub webhook_secret: Option<String>,
///     pub room_id: String,
/// }
/// ```
///
/// 2. If the struct nests inside a parent (e.g. `ChannelsConfig`), add `#[nested]`
///    on the parent's field so the tree traversal finds it.
///
/// 3. Field names convert from `snake_case` to `kebab-case` for CLI use.
///    `bot_token` on a struct with `#[prefix = "channels.your-channel"]`
///    becomes `channels.your-channel.bot-token`.
///
/// ## Enum fields
///
/// Enum types used as fields must implement `HasPropKind`. Derive it at the
/// enum's definition site:
///
/// ```ignore
/// #[derive(Serialize, Deserialize, zeroclaw_macros::ConfigEnum)]
/// pub enum YourEnum { /* ... */ }
/// ```
///
/// Live examples: see `ChannelsConfig` and `MemoryConfig`
/// in `crates/zeroclaw-config/src/schema.rs`.
#[proc_macro_derive(
    Configurable,
    attributes(
        secret,
        nested,
        prefix,
        serde,
        derived_from_secret,
        display_name,
        description,
        integration,
        resource_key,
        credential_class,
        application,
        natural_key,
        tab,
        group,
        multiline,
        empty_is_value,
        alias_source,
        field_metadata,
        secret_hook
    )
)]
pub fn derive_configurable(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let struct_name = &input.ident;
    if let Some(attr) = input
        .attrs
        .iter()
        .find(|attr| attr.path().is_ident("alias_source"))
    {
        return syn::Error::new_spanned(
            attr,
            "alias_source must be placed on a string-array field",
        )
        .to_compile_error()
        .into();
    }

    let prefix = extract_prefix(&input);
    let category = derive_category(&prefix);
    let struct_application = match extract_application(&input.attrs) {
        Ok(Some(application)) => quote! {
            for field in &mut fields {
                field.application = #application;
            }
        },
        Ok(None) => quote! {},
        Err(err) => return err.to_compile_error().into(),
    };
    let field_metadata_hook = match extract_field_metadata_hook(&input.attrs) {
        Ok(Some(path)) => quote! { #path(self, &mut fields); },
        Ok(None) => quote! {},
        Err(err) => return err.to_compile_error().into(),
    };
    let secret_hook = match extract_secret_hook(&input.attrs) {
        Ok(Some(path)) => Some(path),
        Ok(None) => None,
        Err(err) => return err.to_compile_error().into(),
    };
    let secret_fields_hook = secret_hook.as_ref().map(|path| {
        quote! { #path::secret_fields(self, &mut fields); }
    });
    let encrypt_secrets_hook = secret_hook.as_ref().map(|path| {
        quote! { #path::encrypt_secrets(self, store)?; }
    });
    let decrypt_secrets_hook = secret_hook.as_ref().map(|path| {
        quote! { #path::decrypt_secrets(self, store)?; }
    });
    let mask_secrets_hook = secret_hook.as_ref().map(|path| {
        quote! { #path::mask_secrets(self)?; }
    });
    let restore_secrets_hook = secret_hook.as_ref().map(|path| {
        quote! { #path::restore_secrets_from(self, current)?; }
    });
    let integration_descriptor_method = match build_integration_descriptor_method(&input.attrs) {
        Ok(method) => method,
        Err(err) => return err.to_compile_error().into(),
    };

    let fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(fields) => &fields.named,
            _ => {
                return syn::Error::new_spanned(
                    &input,
                    "Configurable only supports structs with named fields",
                )
                .to_compile_error()
                .into();
            }
        },
        _ => {
            return syn::Error::new_spanned(&input, "Configurable can only be derived for structs")
                .to_compile_error()
                .into();
        }
    };

    // ── Secret codegen accumulators (unchanged) ──
    let mut secret_field_entries = Vec::new();
    let mut set_arms = Vec::new();
    let mut encrypt_ops = Vec::new();
    let mut decrypt_ops = Vec::new();
    let mut nested_collect = Vec::new();
    let mut nested_set = Vec::new();
    let mut nested_encrypt = Vec::new();
    let mut nested_decrypt = Vec::new();

    // ── MaskSecrets codegen accumulators ──
    let mut mask_ops = Vec::new();
    let mut restore_ops = Vec::new();

    // ── Property codegen accumulators ──
    let mut prop_field_entries = Vec::new();
    let mut prop_names: Vec<String> = Vec::new();
    let mut prop_kind_tokens = Vec::new();
    let mut prop_display_secret_terminal_arms = Vec::new();
    let mut prop_is_option_flags = Vec::new();
    let mut prop_empty_is_value_flags = Vec::new();
    let mut prop_is_secret_arms = Vec::new();
    let mut nested_prop_fields = Vec::new();
    let mut nested_get_prop = Vec::new();
    let mut nested_set_prop = Vec::new();
    let mut nested_prop_is_secret = Vec::new();
    let mut dynamic_secret_map_prop_fields = Vec::new();
    let mut dynamic_secret_map_get_prop = Vec::new();
    let mut dynamic_secret_map_set_prop = Vec::new();
    let mut dynamic_secret_map_prop_is_secret = Vec::new();
    let mut init_defaults_ops = Vec::new();

    let mut map_key_section_entries: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut get_map_keys_arms: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut create_map_key_arms: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut delete_map_key_arms: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut rename_map_key_arms: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut map_key_recurse: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut get_map_keys_recurse: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut create_map_key_recurse: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut delete_map_key_recurse: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut rename_map_key_recurse: Vec<proc_macro2::TokenStream> = Vec::new();

    let mut nested_option_entry_pushes: Vec<proc_macro2::TokenStream> = Vec::new();

    let mut nested_section_help_arms: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut nested_section_group_arms: Vec<proc_macro2::TokenStream> = Vec::new();

    let mut secret_terminal_pushes: Vec<proc_macro2::TokenStream> = Vec::new();
    // The `#[nested]` child types whose secret fields belong to this type's
    // secret walk, each with whether it is `#[serde(flatten)]`.
    // `secret_field_terminals` and `secret_field_declarations` both recurse
    // through this one list.
    let mut secret_child_types: Vec<(proc_macro2::TokenStream, bool)> = Vec::new();
    let mut secret_declaration_pushes: Vec<proc_macro2::TokenStream> = Vec::new();
    let struct_name_lit = struct_name.to_string();

    for field in fields {
        let field_ident = field.ident.as_ref().expect("Named field must have ident");
        let is_secret = has_attr(field, "secret");
        let is_nested = has_attr(field, "nested");
        let is_serde_flatten = has_serde_flatten(field);
        let serde_skip = has_serde_skip(field);
        let derived_from_secret = has_attr(field, "derived_from_secret");
        let is_resource_key = has_attr(field, "resource_key");
        let is_multiline = has_attr(field, "multiline");
        let alias_source_variant = match extract_alias_source(field) {
            Ok(variant) => variant,
            Err(err) => return err.to_compile_error().into(),
        };
        let natural_key_field = extract_string_attr(&field.attrs, "natural_key");
        let application = match extract_application(&field.attrs) {
            Ok(application) => application,
            Err(err) => return err.to_compile_error().into(),
        };
        let application_ty = extract_option_inner(&field.ty).unwrap_or(&field.ty);
        if application.is_some()
            && (is_nested || is_compound_type(application_ty) || serde_skip || is_serde_flatten)
        {
            return syn::Error::new_spanned(
                field,
                "field application annotations require an emitted scalar property",
            )
            .to_compile_error()
            .into();
        }
        let field_application = application.unwrap_or_else(|| {
            quote! {
                crate::config::ApplicationCapability::ReloadRequired
            }
        });
        let credential_class_expr = match extract_credential_class(&field.attrs) {
            Ok(expr) => expr,
            Err(err) => return err.to_compile_error().into(),
        };
        let tab_token = match extract_tab_variant(&field.attrs) {
            Some(variant) => quote! { crate::config::ConfigTab::#variant },
            None => quote! { crate::config::ConfigTab::None },
        };

        if is_secret {
            let field_name_kebab = snake_to_kebab(&field_ident.to_string());
            let full_name = if prefix.is_empty() {
                field_name_kebab.clone()
            } else {
                format!("{}.{}", prefix, field_name_kebab)
            };
            let full_name_lit = &full_name;
            let category_lit = &category;

            mask_ops.push(quote! {
                crate::traits::SecretField::mask(&mut self.#field_ident);
            });
            restore_ops.push(quote! {
                crate::traits::SecretField::restore_from(
                    &mut self.#field_ident,
                    &current.#field_ident,
                );
            });
            secret_field_entries.push(quote! {
                crate::config::SecretFieldInfo {
                    name: #full_name_lit,
                    category: #category_lit,
                    is_set: crate::traits::SecretField::is_set(&self.#field_ident),
                }
            });
            // Static terminal name (snake_case, matches the raw TOML key).
            // Pushed regardless of shape so compound `#[secret]` fields
            // like `HashMap<String, String>` reach the migration encrypt
            // walker — they don't surface through `prop_fields()`.
            let terminal_name = field_ident.to_string();
            secret_terminal_pushes.push(quote! {
                out.push(#terminal_name);
            });
            secret_declaration_pushes.push(quote! {
                out.push((owner, #terminal_name));
            });
            encrypt_ops.push(quote! {
                crate::traits::SecretField::encrypt_in_place(
                    &mut self.#field_ident,
                    store,
                    #full_name_lit,
                )?;
            });
            let defer_decryption = field.attrs.iter().any(|attr| {
                attr.path().is_ident("secret")
                    && attr
                        .parse_args::<syn::Path>()
                        .is_ok_and(|path| path.is_ident("defer_decryption"))
            });
            if !defer_decryption {
                decrypt_ops.push(quote! {
                crate::traits::SecretField::decrypt_in_place(
                    &mut self.#field_ident,
                    store,
                    #full_name_lit,
                )?;
                });
            }

            let is_option = is_option_type(&field.ty);
            let shape_ty = extract_option_inner(&field.ty).unwrap_or(&field.ty);
            let is_vec_string = extract_vec_inner(shape_ty)
                .map(|inner| inner.to_token_stream().to_string() == "String")
                .unwrap_or(false);
            let is_hashmap_string_string = extract_hashmap_value_type(shape_ty)
                .map(|inner| inner.to_token_stream().to_string() == "String")
                .unwrap_or(false);
            let is_path_buf = shape_ty.to_token_stream().to_string() == "PathBuf";
            if !is_vec_string && !is_hashmap_string_string {
                let value_expr = if is_path_buf {
                    quote! { std::path::PathBuf::from(value) }
                } else {
                    quote! { value }
                };
                if is_option {
                    set_arms.push(quote! {
                        #full_name_lit => { self.#field_ident = Some(#value_expr); Ok(()) }
                    });
                } else {
                    set_arms.push(quote! {
                        #full_name_lit => { self.#field_ident = #value_expr; Ok(()) }
                    });
                }
            } else if is_hashmap_string_string {
                let description = extract_doc(&field.attrs);
                let description_lit = description.as_str();
                let map_expr = if is_option {
                    quote! { self.#field_ident.as_ref() }
                } else {
                    quote! { Some(&self.#field_ident) }
                };
                let map_mut_expr = if is_option {
                    quote! { self.#field_ident.get_or_insert_with(std::collections::HashMap::new) }
                } else {
                    quote! { &mut self.#field_ident }
                };
                let container_type_hint = shape_ty.to_token_stream().to_string().replace(' ', "");
                let container_type_hint_lit = container_type_hint.as_str();
                // Display for the container row: sorted key names only (never
                // values), or `<unset>` when the map is absent/empty. Shared by
                // `prop_fields` and `get_prop` so the two never disagree.
                let container_display = quote! {
                    match #map_expr {
                        Some(map) if !map.is_empty() => {
                            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
                            keys.sort_unstable();
                            keys.join(", ")
                        }
                        _ => crate::config::UNSET_DISPLAY.to_string(),
                    }
                };
                dynamic_secret_map_prop_fields.push(quote! {
                    // Container row: always present, so surfaces can offer
                    // "add key" on an empty map. Entries follow as
                    // `<path>.<KEY>` rows in stable (sorted) order.
                    fields.push(crate::config::PropFieldInfo {
                        name: #full_name_lit.to_string(),
                        category: #category_lit,
                        display_value: #container_display,
                        type_hint: #container_type_hint_lit,
                        kind: crate::config::PropKind::SecretMap,
                        is_secret: true,
                        enum_variants: None::<fn() -> Vec<String>>,
                        description: #description_lit,
                        derived_from_secret: false,
                        credential_class: #credential_class_expr,
                        application: crate::config::ApplicationCapability::ReloadRequired,
                        tab: #tab_token,
                        alias_source: None,
                        multiline: false,
                        setup: None,
                    });
                    if let Some(map) = #map_expr {
                        let mut entries: Vec<(&String, &String)> = map.iter().collect();
                        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                        for (key, value) in entries {
                            fields.push(crate::config::PropFieldInfo {
                                name: format!("{}.{}", #full_name_lit, key),
                                category: #category_lit,
                                display_value: if value.is_empty() {
                                    crate::config::UNSET_DISPLAY.to_string()
                                } else {
                                    crate::config::SECRET_MASK.to_string()
                                },
                                type_hint: "String",
                                kind: crate::config::PropKind::String,
                                is_secret: true,
                                enum_variants: None::<fn() -> Vec<String>>,
                                description: #description_lit,
                                derived_from_secret: false,
                                credential_class: #credential_class_expr,
                                application: crate::config::ApplicationCapability::ReloadRequired,
                                tab: #tab_token,
                                alias_source: None,
                                multiline: false,
                                setup: None,
                            });
                        }
                    }
                });
                dynamic_secret_map_get_prop.push(quote! {
                    if name == #full_name_lit {
                        return Ok(#container_display);
                    }
                    if let Some(key) = name
                        .strip_prefix(#full_name_lit)
                        .and_then(|s| s.strip_prefix('.'))
                        .filter(|key| !key.is_empty())
                    {
                        if let Some(map) = #map_expr
                            && map.contains_key(key)
                        {
                            return Ok(crate::config::SECRET_MASK.to_string());
                        }
                    }
                });
                dynamic_secret_map_set_prop.push(quote! {
                    if name == #full_name_lit {
                        // `name` is struct-local here (a natural-key or map
                        // parent strips its alias before delegating), so the
                        // message refers to "this path" rather than echoing
                        // a path the caller never typed.
                        anyhow::bail!(
                            "`{}` is a key/value map and cannot be set directly; \
                             set one entry at a time as `<this path>.<KEY>` \
                             (an empty value removes that entry)",
                            #field_name_kebab,
                        );
                    }
                    if let Some(key) = name
                        .strip_prefix(#full_name_lit)
                        .and_then(|s| s.strip_prefix('.'))
                        .filter(|key| !key.is_empty())
                    {
                        // An empty value removes the entry. Empty entries
                        // already display as `<unset>`, and `config delete`
                        // resets a property by setting it to "", so this
                        // makes delete actually drop the key instead of
                        // leaving `KEY = ""` behind (e.g. an empty env var
                        // exported to an MCP child process).
                        if value_str.is_empty() {
                            (#map_mut_expr).remove(key);
                        } else {
                            (#map_mut_expr).insert(key.to_string(), value_str.to_string());
                        }
                        return Ok(());
                    }
                });
                dynamic_secret_map_prop_is_secret.push(quote! {
                    if name == #full_name_lit {
                        return true;
                    }
                    if name
                        .strip_prefix(#full_name_lit)
                        .and_then(|s| s.strip_prefix('.'))
                        .is_some_and(|key| !key.is_empty())
                    {
                        return true;
                    }
                });
            }
        }

        if is_nested {
            // ── Nested delegation ──
            let is_option = is_option_type(&field.ty);
            let hashmap_value_ty = extract_hashmap_value_type(&field.ty);

            if let Some(value_ty) = hashmap_value_ty {
                // Check whether this is a double-nested HashMap<String, HashMap<String, T>>.
                let double_value_ty = extract_hashmap_value_type(value_ty);

                // MaskSecrets — the blanket impl handles both single and double nesting.
                mask_ops.push(quote! {
                    crate::traits::MaskSecrets::mask_secrets(&mut self.#field_ident)?;
                });
                restore_ops.push(quote! {
                    crate::traits::MaskSecrets::restore_secrets_from(&mut self.#field_ident, &current.#field_ident)?;
                });

                let field_name_lit = snake_to_kebab(&field_ident.to_string());
                let section_path = if prefix.is_empty() {
                    field_name_lit.clone()
                } else {
                    format!("{prefix}.{field_name_lit}")
                };
                let field_doc = extract_doc(&field.attrs);
                let value_ty_name = value_ty.to_token_stream().to_string();

                if !field_doc.is_empty() {
                    nested_section_help_arms.push(quote! {
                        #field_name_lit => Some(#field_doc),
                    });
                }
                if let Some(group) = extract_string_attr(&field.attrs, "group") {
                    nested_section_group_arms.push(quote! {
                        #field_name_lit => Some(#group),
                    });
                }

                if double_value_ty.is_none() {
                    nested_set.push(quote! {
                        for inner in self.#field_ident.values_mut() {
                            if let Ok(()) = inner.set_secret(name, value.clone()) {
                                return Ok(());
                            }
                        }
                    });
                    nested_encrypt.push(quote! {
                        for inner in self.#field_ident.values_mut() {
                            inner.encrypt_secrets(store)?;
                        }
                    });
                    nested_decrypt.push(quote! {
                        for inner in self.#field_ident.values_mut() {
                            inner.decrypt_secrets(store)?;
                        }
                    });
                    nested_prop_is_secret.push(quote! {
                        {
                            let key_prefix = if Self::configurable_prefix().is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #field_name_lit)
                            };
                            if let Some(rest) = name
                                .strip_prefix(&key_prefix)
                                .and_then(|s| s.strip_prefix('.'))
                            {
                                let inner_prefix = <#value_ty>::configurable_prefix();
                                let mut splits: Vec<usize> = rest
                                    .match_indices('.')
                                    .map(|(i, _)| i)
                                    .collect();
                                splits.reverse();
                                for split_at in splits {
                                    let inner_suffix = &rest[split_at + 1..];
                                    let inner_name = if inner_prefix.is_empty() {
                                        inner_suffix.to_string()
                                    } else {
                                        format!("{inner_prefix}.{inner_suffix}")
                                    };
                                    if <#value_ty>::prop_is_secret(&inner_name) {
                                        return true;
                                    }
                                }
                            }
                        }
                    });
                    nested_get_prop.push(quote! {
                        if let Some((hm_key, inner_name)) = crate::config::route_hashmap_path(
                            name,
                            Self::configurable_prefix(),
                            #field_name_lit,
                            <#value_ty>::configurable_prefix(),
                            self.#field_ident.keys().map(String::as_str),
                        ) && let Some(inner) = self.#field_ident.get(hm_key)
                            && let Ok(val) = inner.get_prop(&inner_name)
                        {
                            return Ok(val);
                        }
                    });
                    nested_set_prop.push(quote! {
                        if let Some((hm_key, inner_name)) = crate::config::route_hashmap_path(
                            name,
                            Self::configurable_prefix(),
                            #field_name_lit,
                            <#value_ty>::configurable_prefix(),
                            self.#field_ident.keys().map(String::as_str),
                        ) {
                            let hm_key = hm_key.to_string();
                            if let Some(inner) = self.#field_ident.get_mut(&hm_key) {
                                return inner.set_prop(&inner_name, value_str);
                            }
                        }
                    });
                }

                if let Some(inner_ty) = double_value_ty {
                    // ── HashMap<String, HashMap<String, T: Configurable>> ──
                    // Two-level alias map: outer key = type (e.g. "anthropic"),
                    // inner key = alias (e.g. "default").  Paths look like
                    // `<prefix>.<field>.<outer>.<inner>.<leaf>`.
                    let inner_ty_name = inner_ty.to_token_stream().to_string();

                    nested_collect.push(quote! {
                        for inner_map in self.#field_ident.values() {
                            for inner in inner_map.values() {
                                fields.extend(inner.secret_fields());
                            }
                        }
                    });
                    secret_child_types.push((quote! { #inner_ty }, false));
                    nested_set.push(quote! {
                        for inner_map in self.#field_ident.values_mut() {
                            for inner in inner_map.values_mut() {
                                if let Ok(()) = inner.set_secret(name, value.clone()) {
                                    return Ok(());
                                }
                            }
                        }
                    });
                    nested_encrypt.push(quote! {
                        for inner_map in self.#field_ident.values_mut() {
                            for inner in inner_map.values_mut() {
                                inner.encrypt_secrets(store)?;
                            }
                        }
                    });
                    nested_decrypt.push(quote! {
                        for inner_map in self.#field_ident.values_mut() {
                            for inner in inner_map.values_mut() {
                                inner.decrypt_secrets(store)?;
                            }
                        }
                    });

                    nested_prop_is_secret.push(quote! {
                        {
                            let path_prefix = if Self::configurable_prefix().is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #field_name_lit)
                            };
                            if let Some(rest) = name
                                .strip_prefix(&path_prefix)
                                .and_then(|s| s.strip_prefix('.'))
                            {
                                let dots: Vec<usize> = rest
                                    .match_indices('.')
                                    .map(|(i, _)| i)
                                    .collect();
                                for window in dots.windows(2) {
                                    let outer_end = window[0];
                                    let inner_end = window[1];
                                    let inner_key = &rest[outer_end + 1..inner_end];
                                    if crate::config::validate_alias_key(inner_key).is_err() {
                                        continue;
                                    }
                                    let inner_suffix = &rest[inner_end + 1..];
                                    let inner_prefix = <#inner_ty>::configurable_prefix();
                                    let inner_name = if inner_prefix.is_empty() {
                                        inner_suffix.to_string()
                                    } else {
                                        format!("{inner_prefix}.{inner_suffix}")
                                    };
                                    if <#inner_ty>::prop_is_secret(&inner_name) {
                                        return true;
                                    }
                                }
                            }
                        }
                    });
                    nested_get_prop.push(quote! {
                        {
                            let path_prefix = if Self::configurable_prefix().is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #field_name_lit)
                            };
                            if let Some(rest) = name
                                .strip_prefix(&path_prefix)
                                .and_then(|s| s.strip_prefix('.'))
                            {
                                let mut matches: Vec<(String, String)> = self.#field_ident
                                    .keys()
                                    .filter_map(|k| {
                                        let needle = format!("{k}.");
                                        rest.strip_prefix(&needle)
                                            .map(|after| (k.clone(), after.to_string()))
                                    })
                                    .collect();
                                matches.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
                                for (outer_key, after_outer) in matches {
                                    let Some((inner_key, inner_suffix)) =
                                        after_outer.split_once('.')
                                    else {
                                        continue;
                                    };
                                    let inner_prefix = <#inner_ty>::configurable_prefix();
                                    let inner_name = if inner_prefix.is_empty() {
                                        inner_suffix.to_string()
                                    } else {
                                        format!("{inner_prefix}.{inner_suffix}")
                                    };
                                    if let Some(inner_map) = self.#field_ident.get(&outer_key)
                                        && let Some(inner) = inner_map.get(inner_key)
                                        && let Ok(val) = inner.get_prop(&inner_name)
                                    {
                                        return Ok(val);
                                    }
                                }
                            }
                        }
                    });
                    // Dotted outer keys make candidate splits ambiguous, so an
                    // inner "Unknown property" must `continue` to the next
                    // (shorter) outer-key split — mirroring get_prop's retry
                    // loop above — while real value errors return (via
                    // `crate::config::is_unknown_property_error`).
                    let double_map_set_gate = build_set_prop_delegation_gate(
                        quote! { inner.set_prop(&inner_name, value_str) },
                        quote! { &inner_name },
                        quote! { continue; },
                    );
                    nested_set_prop.push(quote! {
                        {
                            let path_prefix = if Self::configurable_prefix().is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #field_name_lit)
                            };
                            if let Some(rest) = name
                                .strip_prefix(&path_prefix)
                                .and_then(|s| s.strip_prefix('.'))
                            {
                                let mut matches: Vec<(String, String)> = self.#field_ident
                                    .keys()
                                    .filter_map(|k| {
                                        let needle = format!("{k}.");
                                        rest.strip_prefix(&needle)
                                            .map(|after| (k.clone(), after.to_string()))
                                    })
                                    .collect();
                                matches.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
                                for (outer_key, after_outer) in matches {
                                    let Some((inner_key, inner_suffix)) =
                                        after_outer.split_once('.')
                                    else {
                                        continue;
                                    };
                                    let inner_key = inner_key.to_string();
                                    let inner_prefix = <#inner_ty>::configurable_prefix();
                                    let inner_name = if inner_prefix.is_empty() {
                                        inner_suffix.to_string()
                                    } else {
                                        format!("{inner_prefix}.{inner_suffix}")
                                    };
                                    if let Some(inner_map) = self.#field_ident.get_mut(&outer_key)
                                        && let Some(inner) = inner_map.get_mut(&inner_key)
                                    {
                                        #double_map_set_gate
                                    }
                                }
                            }
                        }
                    });

                    nested_prop_fields.push(quote! {
                        {
                            let inner_prefix = <#inner_ty>::configurable_prefix();
                            let outer_base = if Self::configurable_prefix().is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #field_name_lit)
                            };
                            for (outer_key, inner_map) in &self.#field_ident {
                                let type_base = format!("{outer_base}.{outer_key}");
                                for (inner_key, inner) in inner_map {
                                    let alias_base = format!("{type_base}.{inner_key}");
                                    for mut field in inner.prop_fields() {
                                        let leaf = field
                                            .name
                                            .strip_prefix(inner_prefix)
                                            .and_then(|s| s.strip_prefix('.'))
                                            .unwrap_or(field.name.as_str())
                                            .to_string();
                                        field.name = if leaf.is_empty() {
                                            alias_base.clone()
                                        } else {
                                            format!("{alias_base}.{leaf}")
                                        };
                                        fields.push(field);
                                    }
                                }
                            }
                        }
                    });

                    // map_key_sections: expose the outer path as a Map section.
                    // value_type names the leaf type (T), not the intermediate
                    // HashMap<String, T>, so the dashboard knows what shape it
                    // is actually creating.
                    map_key_section_entries.push(quote! {
                        out.push(crate::config::MapKeySection {
                            path: #section_path.to_string(),
                            kind: crate::config::MapKeyKind::Map,
                            value_type: #inner_ty_name,
                            description: #field_doc,
                            // HashMap arm: the alias IS the TOML key, so the
                            // incremental writer needs no natural-key hint
                            // to descend through it.
                            natural_key: None,
                            resource_key: #is_resource_key,
                        });
                    });

                    // create_map_key: two arms.
                    // Arm 1: outer key creates type bucket + pre-inserts "default" alias.
                    // Arm 2: `<outer_path>.<outer_key>` creates an alias in existing bucket.
                    create_map_key_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let outer_expected = if prefix.is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #field_name_lit)
                            };
                            if section_path == outer_expected {
                                // map_key here is the type name (e.g. "anthropic") — no alias
                                // is implied. Create an empty inner map; callers add aliases
                                // separately via a second create_map_key on the inner path.
                                let already_exists = self.#field_ident.contains_key(map_key);
                                if !already_exists {
                                    self.#field_ident.insert(
                                        map_key.to_string(),
                                        std::collections::HashMap::new(),
                                    );
                                }
                                return Ok(!already_exists);
                            }
                            let inner_expected_prefix = format!("{outer_expected}.");
                            if let Some(outer_key) = section_path.strip_prefix(&inner_expected_prefix) {
                                if let Some(inner_map) = self.#field_ident.get_mut(outer_key) {
                                    crate::config::validate_alias_key(map_key)
                                        .map_err(|e| e)?;
                                    if inner_map.contains_key(map_key) {
                                        return Ok(false);
                                    }
                                    inner_map.insert(map_key.to_string(), <#inner_ty>::default());
                                    return Ok(true);
                                }
                                return Err(format!(
                                    "outer key `{outer_key}` not found in `{outer_expected}`",
                                ));
                            }
                        }
                    });

                    // get_map_keys for double-nested HashMap.
                    get_map_keys_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let outer_expected = if prefix.is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #field_name_lit)
                            };
                            if section_path == outer_expected {
                                return Some(self.#field_ident.keys().cloned().collect());
                            }
                            let inner_expected_prefix = format!("{outer_expected}.");
                            if let Some(outer_key) = section_path.strip_prefix(&inner_expected_prefix) {
                                if let Some(inner_map) = self.#field_ident.get(outer_key) {
                                    return Some(inner_map.keys().cloned().collect());
                                }
                                return Some(vec![]);
                            }
                        }
                    });

                    // delete_map_key for double-nested HashMap.
                    // section_path == outer_expected → delete entire type bucket.
                    // section_path == outer_expected.<outer_key> → delete one alias.
                    delete_map_key_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let outer_expected = if prefix.is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #field_name_lit)
                            };
                            if section_path == outer_expected {
                                let removed = self.#field_ident.remove(map_key).is_some();
                                return Ok(removed);
                            }
                            let inner_expected_prefix = format!("{outer_expected}.");
                            if let Some(outer_key) = section_path.strip_prefix(&inner_expected_prefix) {
                                if let Some(inner_map) = self.#field_ident.get_mut(outer_key) {
                                    let removed = inner_map.remove(map_key).is_some();
                                    return Ok(removed);
                                }
                                return Err(format!(
                                    "outer key `{outer_key}` not found in `{outer_expected}`",
                                ));
                            }
                        }
                    });

                    // rename_map_key for double-nested HashMap.
                    rename_map_key_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let outer_expected = if prefix.is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #field_name_lit)
                            };
                            let inner_expected_prefix = format!("{outer_expected}.");
                            if let Some(outer_key) = section_path.strip_prefix(&inner_expected_prefix) {
                                if let Some(inner_map) = self.#field_ident.get_mut(outer_key) {
                                    crate::config::validate_alias_key(new_key)
                                        .map_err(|e| e)?;
                                    if inner_map.contains_key(new_key) {
                                        return Err(format!("alias `{new_key}` already exists"));
                                    }
                                    if let Some(val) = inner_map.remove(map_key) {
                                        inner_map.insert(new_key.to_string(), val);
                                        return Ok(true);
                                    }
                                    return Ok(false);
                                }
                                return Err(format!(
                                    "outer key `{outer_key}` not found in `{outer_expected}`",
                                ));
                            }
                        }
                    });
                } else {
                    // ── HashMap<String, T: Configurable> (single-level) ──

                    nested_collect.push(quote! {
                        for inner in self.#field_ident.values() {
                            fields.extend(inner.secret_fields());
                        }
                    });
                    secret_child_types.push((quote! { #value_ty }, false));
                    nested_set.push(quote! {
                        for inner in self.#field_ident.values_mut() {
                            if let Ok(()) = inner.set_secret(name, value.clone()) {
                                return Ok(());
                            }
                        }
                    });
                    nested_encrypt.push(quote! {
                        for inner in self.#field_ident.values_mut() {
                            inner.encrypt_secrets(store)?;
                        }
                    });
                    nested_decrypt.push(quote! {
                        for inner in self.#field_ident.values_mut() {
                            inner.decrypt_secrets(store)?;
                        }
                    });
                    nested_prop_is_secret.push(quote! {
                        {
                            let key_prefix = if Self::configurable_prefix().is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #field_name_lit)
                            };
                            if let Some(rest) = name
                                .strip_prefix(&key_prefix)
                                .and_then(|s| s.strip_prefix('.'))
                            {
                                let inner_prefix = <#value_ty>::configurable_prefix();
                                let mut splits: Vec<usize> = rest
                                    .match_indices('.')
                                    .map(|(i, _)| i)
                                    .collect();
                                splits.reverse();
                                for split_at in splits {
                                    let inner_suffix = &rest[split_at + 1..];
                                    let inner_name = if inner_prefix.is_empty() {
                                        inner_suffix.to_string()
                                    } else {
                                        format!("{inner_prefix}.{inner_suffix}")
                                    };
                                    if <#value_ty>::prop_is_secret(&inner_name) {
                                        return true;
                                    }
                                }
                            }
                        }
                    });
                    nested_get_prop.push(quote! {
                        if let Some((hm_key, inner_name)) = crate::config::route_hashmap_path(
                            name,
                            Self::configurable_prefix(),
                            #field_name_lit,
                            <#value_ty>::configurable_prefix(),
                            self.#field_ident.keys().map(String::as_str),
                        ) && let Some(inner) = self.#field_ident.get(hm_key)
                            && let Ok(val) = inner.get_prop(&inner_name)
                        {
                            return Ok(val);
                        }
                    });
                    nested_set_prop.push(quote! {
                        if let Some((hm_key, inner_name)) = crate::config::route_hashmap_path(
                            name,
                            Self::configurable_prefix(),
                            #field_name_lit,
                            <#value_ty>::configurable_prefix(),
                            self.#field_ident.keys().map(String::as_str),
                        ) {
                            let hm_key = hm_key.to_string();
                            if let Some(inner) = self.#field_ident.get_mut(&hm_key) {
                                return inner.set_prop(&inner_name, value_str);
                            }
                        }
                    });

                    nested_prop_fields.push(quote! {
                        {
                            let inner_prefix = <#value_ty>::configurable_prefix();
                            let outer_prefix = if Self::configurable_prefix().is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #field_name_lit)
                            };
                            for (hm_key, inner) in &self.#field_ident {
                                let base = format!("{outer_prefix}.{hm_key}");
                                for mut field in inner.prop_fields() {
                                    let leaf = field
                                        .name
                                        .strip_prefix(inner_prefix)
                                        .and_then(|s| s.strip_prefix('.'))
                                        .unwrap_or(field.name.as_str())
                                        .to_string();
                                    field.name = if leaf.is_empty() {
                                        base.clone()
                                    } else {
                                        format!("{base}.{leaf}")
                                    };
                                    fields.push(field);
                                }
                            }
                        }
                    });

                    // ── Map-key section emission (HashMap<String, T>) ──
                    // The dashboard / CLI consume `Self::map_key_sections()` to
                    // surface "+ Add" affordances; `create_map_key()` is the
                    // typed insertion. Both auto-derived — no hand-table.
                    map_key_section_entries.push(quote! {
                        out.push(crate::config::MapKeySection {
                            path: #section_path.to_string(),
                            kind: crate::config::MapKeyKind::Map,
                            value_type: #value_ty_name,
                            description: #field_doc,
                            // Double-HashMap arm: same story as the single
                            // HashMap arm above — the alias IS the TOML
                            // key, no natural-key hint needed.
                            natural_key: None,
                            resource_key: #is_resource_key,
                        });
                    });
                    let validate_create = if is_resource_key {
                        quote! {}
                    } else {
                        quote! { crate::config::validate_alias_key(map_key).map_err(|e| e)?; }
                    };
                    create_map_key_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let expected = if prefix.is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #field_name_lit)
                            };
                            if section_path == expected {
                                #validate_create
                                if self.#field_ident.contains_key(map_key) {
                                    return Ok(false);
                                }
                                self.#field_ident.insert(map_key.to_string(), <#value_ty>::default());
                                return Ok(true);
                            }
                            // Deeper: a map-keyed section living INSIDE one of this
                            // map's values (e.g. `providers.models.<type>.<alias>.models`).
                            // Route the `<key>` off, then delegate the remainder to the
                            // value type's own create_map_key (rebased to its prefix).
                            if let Some((hm_key, inner_section)) = crate::config::route_hashmap_path(
                                section_path,
                                prefix,
                                #field_name_lit,
                                <#value_ty>::configurable_prefix(),
                                self.#field_ident.keys().map(String::as_str),
                            ) {
                                let hm_key = hm_key.to_string();
                                if let Some(inner) = self.#field_ident.get_mut(&hm_key) {
                                    match inner.create_map_key(&inner_section, map_key) {
                                        Ok(created) => return Ok(created),
                                        Err(e) if e.starts_with("no map-keyed/list section at ") => {}
                                        Err(e) => return Err(e),
                                    }
                                }
                            }
                        }
                    });

                    // get_map_keys for single-level HashMap.
                    get_map_keys_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let expected = if prefix.is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #field_name_lit)
                            };
                            if section_path == expected {
                                return Some(self.#field_ident.keys().cloned().collect());
                            }
                            // Deeper: delegate a section inside one of the values
                            // (e.g. `providers.models.<type>.<alias>.models`).
                            if let Some((hm_key, inner_section)) = crate::config::route_hashmap_path(
                                section_path,
                                prefix,
                                #field_name_lit,
                                <#value_ty>::configurable_prefix(),
                                self.#field_ident.keys().map(String::as_str),
                            ) {
                                if let Some(inner) = self.#field_ident.get(hm_key) {
                                    if let Some(keys) = inner.get_map_keys(&inner_section) {
                                        return Some(keys);
                                    }
                                }
                            }
                        }
                    });

                    // delete_map_key for single-level HashMap.
                    delete_map_key_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let expected = if prefix.is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #field_name_lit)
                            };
                            if section_path == expected {
                                let removed = self.#field_ident.remove(map_key).is_some();
                                return Ok(removed);
                            }
                            // Deeper: delegate a section inside one of the values.
                            if let Some((hm_key, inner_section)) = crate::config::route_hashmap_path(
                                section_path,
                                prefix,
                                #field_name_lit,
                                <#value_ty>::configurable_prefix(),
                                self.#field_ident.keys().map(String::as_str),
                            ) {
                                let hm_key = hm_key.to_string();
                                if let Some(inner) = self.#field_ident.get_mut(&hm_key) {
                                    match inner.delete_map_key(&inner_section, map_key) {
                                        Ok(removed) => return Ok(removed),
                                        Err(e) if e.starts_with("no map-keyed/list section at ") => {}
                                        Err(e) => return Err(e),
                                    }
                                }
                            }
                        }
                    });

                    // rename_map_key for single-level HashMap.
                    let validate_rename = if is_resource_key {
                        quote! {}
                    } else {
                        quote! { crate::config::validate_alias_key(new_key).map_err(|e| e)?; }
                    };
                    rename_map_key_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let expected = if prefix.is_empty() {
                                #field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #field_name_lit)
                            };
                            if section_path == expected {
                                #validate_rename
                                if self.#field_ident.contains_key(new_key) {
                                    return Err(format!("alias `{new_key}` already exists"));
                                }
                                if let Some(val) = self.#field_ident.remove(map_key) {
                                    self.#field_ident.insert(new_key.to_string(), val);
                                    return Ok(true);
                                }
                                return Ok(false);
                            }
                            // Deeper: delegate a section inside one of the values.
                            if let Some((hm_key, inner_section)) = crate::config::route_hashmap_path(
                                section_path,
                                prefix,
                                #field_name_lit,
                                <#value_ty>::configurable_prefix(),
                                self.#field_ident.keys().map(String::as_str),
                            ) {
                                let hm_key = hm_key.to_string();
                                if let Some(inner) = self.#field_ident.get_mut(&hm_key) {
                                    match inner.rename_map_key(&inner_section, map_key, new_key) {
                                        Ok(renamed) => return Ok(renamed),
                                        Err(e) if e.starts_with("no map-keyed/list section at ") => {}
                                        Err(e) => return Err(e),
                                    }
                                }
                            }
                        }
                    });
                } // end single-level HashMap branch

                continue;
            } else if is_option {
                mask_ops.push(quote! {
                    if let Some(inner) = &mut self.#field_ident { inner.mask_secrets()?; }
                });
                restore_ops.push(quote! {
                    if let Some(inner) = &mut self.#field_ident {
                        if let Some(cur) = &current.#field_ident { inner.restore_secrets_from(cur)?; }
                    }
                });

                let field_name_str = field_ident.to_string();
                let opt_field_name_lit = snake_to_kebab(&field_name_str);
                let opt_field_doc = extract_doc(&field.attrs);
                if !opt_field_doc.is_empty() {
                    nested_section_help_arms.push(quote! {
                        #opt_field_name_lit => Some(#opt_field_doc),
                    });
                }
                if let Some(group) = extract_string_attr(&field.attrs, "group") {
                    nested_section_group_arms.push(quote! {
                        #opt_field_name_lit => Some(#group),
                    });
                }
                let display_name_lit = extract_string_attr(&field.attrs, "display_name")
                    .unwrap_or_else(|| snake_to_title(&field_name_str));
                let description_lit =
                    extract_string_attr(&field.attrs, "description").unwrap_or_default();
                nested_option_entry_pushes.push(quote! {
                    out.push(crate::config::NestedOptionEntry {
                        field: #field_name_str,
                        present: self.#field_ident.is_some(),
                        display_name: #display_name_lit,
                        description: #description_lit,
                    });
                });

                nested_collect.push(quote! {
                    if let Some(inner) = &self.#field_ident {
                        fields.extend(inner.secret_fields());
                    }
                });
                nested_set.push(quote! {
                    if let Some(inner) = &mut self.#field_ident {
                        if let Ok(()) = inner.set_secret(name, value.clone()) {
                            return Ok(());
                        }
                    }
                });
                nested_encrypt.push(quote! {
                    if let Some(inner) = &mut self.#field_ident {
                        inner.encrypt_secrets(store)?;
                    }
                });
                nested_decrypt.push(quote! {
                    if let Some(inner) = &mut self.#field_ident {
                        inner.decrypt_secrets(store)?;
                    }
                });

                // ── Nested property delegation (Option<T>) ──
                nested_prop_fields.push(quote! {
                    if let Some(inner) = &self.#field_ident {
                        fields.extend(inner.prop_fields());
                    }
                });
                nested_get_prop.push(quote! {
                    if let Some(inner) = &self.#field_ident {
                        if let Ok(val) = inner.get_prop(name) {
                            return Ok(val);
                        }
                    }
                });
                nested_prop_is_secret.push(quote! {
                    // Extract inner type from Option for static dispatch
                    // We need to know the inner type at compile time
                });

                // For Option<T> nested, extract inner type for Default::default
                if let Some(inner_ty) = extract_option_inner(&field.ty) {
                    let inner_ty_tokens = quote! { #inner_ty };
                    // Option<T> fields share the unstripped dotted namespace
                    // with their siblings. A missing child must therefore be
                    // probed transactionally: commit the default only when the
                    // child accepts the property, preserve None for unrelated
                    // paths or invalid values, and propagate real value errors.
                    nested_set_prop.push(quote! {
                        if let Some(inner) = &mut self.#field_ident {
                            match inner.set_prop(name, value_str) {
                                Err(e) if crate::config::is_unknown_property_error(&e, name) => {}
                                other => return other,
                            }
                        } else {
                            let mut probe = <#inner_ty_tokens as Default>::default();
                            match probe.set_prop(name, value_str) {
                                Ok(()) => {
                                    self.#field_ident = Some(probe);
                                    return Ok(());
                                }
                                Err(e) if crate::config::is_unknown_property_error(&e, name) => {}
                                Err(e) => return Err(e),
                            }
                        }
                    });
                    init_defaults_ops.push(quote! {
                        if self.#field_ident.is_none() {
                            let child_prefix = <#inner_ty_tokens>::configurable_prefix();
                            let dominated = prefix.map_or(true, |p| {
                                child_prefix.starts_with(p) || p.starts_with(child_prefix)
                            });
                            let explicitly_targeted = prefix.is_some_and(|p| p.starts_with(child_prefix));
                            if dominated
                                && (explicitly_targeted
                                    || !<#inner_ty_tokens>::init_requires_explicit_config())
                            {
                                let mut probe = <#inner_ty_tokens as Default>::default();
                                let child_results = probe.init_defaults(prefix);
                                initialized.push(child_prefix);
                                initialized.extend(child_results);
                                self.#field_ident = Some(probe);
                            }
                        } else if let Some(inner) = &mut self.#field_ident {
                            initialized.extend(inner.init_defaults(prefix));
                        }
                    });

                    // For prop_is_secret delegation on Option<T> nested, we need the inner type
                    nested_prop_is_secret.pop(); // Remove the placeholder
                    nested_prop_is_secret.push(quote! {
                        if <#inner_ty_tokens>::prop_is_secret(name) {
                            return true;
                        }
                    });

                    secret_child_types.push((quote! { #inner_ty_tokens }, false));

                    // Recurse: pull the inner type's map_key_sections + create_map_key.
                    map_key_recurse.push(quote! {
                        out.extend(<#inner_ty_tokens>::map_key_sections());
                    });
                    create_map_key_recurse.push(quote! {
                        if let Some(inner) = &mut self.#field_ident {
                            match inner.create_map_key(section_path, map_key) {
                                Ok(created) => return Ok(created),
                                Err(_) => {} // not handled by this branch; try next
                            }
                        }
                    });
                }
            } else if let Some(vec_inner_ty) = extract_vec_inner(&field.ty) {
                nested_collect.push(quote! {
                    for inner in self.#field_ident.iter() {
                        fields.extend(inner.secret_fields());
                    }
                });
                secret_child_types.push((quote! { #vec_inner_ty }, false));
                nested_set.push(quote! {
                    for inner in self.#field_ident.iter_mut() {
                        if let Ok(()) = inner.set_secret(name, value.clone()) {
                            return Ok(());
                        }
                    }
                });
                nested_encrypt.push(quote! {
                    for inner in self.#field_ident.iter_mut() {
                        inner.encrypt_secrets(store)?;
                    }
                });
                nested_decrypt.push(quote! {
                    for inner in self.#field_ident.iter_mut() {
                        inner.decrypt_secrets(store)?;
                    }
                });
                mask_ops.push(quote! {
                    crate::traits::MaskSecrets::mask_secrets(&mut self.#field_ident)?;
                });
                restore_ops.push(quote! {
                    crate::traits::MaskSecrets::restore_secrets_from(
                        &mut self.#field_ident,
                        &current.#field_ident,
                    )?;
                });

                let vec_inner_name = vec_inner_ty.to_token_stream().to_string();
                let field_doc = extract_doc(&field.attrs);
                let vec_field_name_lit = snake_to_kebab(&field_ident.to_string());
                let section_path = if prefix.is_empty() {
                    vec_field_name_lit.clone()
                } else {
                    format!("{prefix}.{vec_field_name_lit}")
                };
                let vec_natural_key_token = match &natural_key_field {
                    Some(name) => quote! { Some(#name) },
                    None => quote! { None },
                };
                if !field_doc.is_empty() {
                    nested_section_help_arms.push(quote! {
                        #vec_field_name_lit => Some(#field_doc),
                    });
                }
                if let Some(group) = extract_string_attr(&field.attrs, "group") {
                    nested_section_group_arms.push(quote! {
                        #vec_field_name_lit => Some(#group),
                    });
                }
                map_key_section_entries.push(quote! {
                    out.push(crate::config::MapKeySection {
                        path: #section_path.to_string(),
                        kind: crate::config::MapKeyKind::List,
                        value_type: #vec_inner_name,
                        description: #field_doc,
                        natural_key: #vec_natural_key_token,
                        resource_key: #is_resource_key,
                    });
                });
                let create_dup_check = if let Some(nk_field) = &natural_key_field {
                    let nk_field_lit = nk_field.clone();
                    quote! {
                        let inner_prefix = <#vec_inner_ty>::configurable_prefix();
                        let nk_path = if inner_prefix.is_empty() {
                            #nk_field_lit.to_string()
                        } else {
                            format!("{inner_prefix}.{}", #nk_field_lit)
                        };
                        let already_present = self.#field_ident.iter().any(|e| {
                            e.get_prop(&nk_path).ok().as_deref() == Some(map_key)
                        });
                        if already_present {
                            return Ok(false);
                        }
                    }
                } else {
                    quote! {}
                };
                create_map_key_arms.push(quote! {
                    {
                        let prefix = Self::configurable_prefix();
                        let expected = if prefix.is_empty() {
                            #vec_field_name_lit.to_string()
                        } else {
                            format!("{prefix}.{}", #vec_field_name_lit)
                        };
                        if section_path == expected {
                            #create_dup_check
                            let value: #vec_inner_ty = serde_json::from_value(
                                serde_json::json!({}),
                            ).map_err(|e| format!(
                                "default-construct {} failed: {e}",
                                stringify!(#vec_inner_ty)
                            ))?;
                            self.#field_ident.push(value);
                            let new_idx = self.#field_ident.len() - 1;
                            let inner_prefix = <#vec_inner_ty>::configurable_prefix();
                            let _ = self.#field_ident[new_idx].set_prop(
                                &format!("{inner_prefix}.name"), map_key,
                            );
                            let _ = self.#field_ident[new_idx].set_prop(
                                &format!("{inner_prefix}.hint"), map_key,
                            );
                            return Ok(true);
                        }
                    }
                });

                if let Some(nk_field) = &natural_key_field {
                    let nk_field_lit = nk_field.clone();
                    // get_map_keys: enumerate live natural keys. Order
                    // matches Vec insertion order so the TUI alias list
                    // is stable across reloads.
                    get_map_keys_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let expected = if prefix.is_empty() {
                                #vec_field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #vec_field_name_lit)
                            };
                            if section_path == expected {
                                let inner_prefix = <#vec_inner_ty>::configurable_prefix();
                                let nk_path = if inner_prefix.is_empty() {
                                    #nk_field_lit.to_string()
                                } else {
                                    format!("{inner_prefix}.{}", #nk_field_lit)
                                };
                                return Some(
                                    self.#field_ident
                                        .iter()
                                        .map(|e| e.get_prop(&nk_path).unwrap_or_default())
                                        .collect(),
                                );
                            }
                        }
                    });

                    delete_map_key_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let expected = if prefix.is_empty() {
                                #vec_field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #vec_field_name_lit)
                            };
                            if section_path == expected {
                                let inner_prefix = <#vec_inner_ty>::configurable_prefix();
                                let nk_path = if inner_prefix.is_empty() {
                                    #nk_field_lit.to_string()
                                } else {
                                    format!("{inner_prefix}.{}", #nk_field_lit)
                                };
                                let pos = self.#field_ident.iter().position(|e| {
                                    e.get_prop(&nk_path).ok().as_deref() == Some(map_key)
                                });
                                if let Some(idx) = pos {
                                    self.#field_ident.remove(idx);
                                    return Ok(true);
                                }
                                return Ok(false);
                            }
                        }
                    });

                    rename_map_key_arms.push(quote! {
                        {
                            let prefix = Self::configurable_prefix();
                            let expected = if prefix.is_empty() {
                                #vec_field_name_lit.to_string()
                            } else {
                                format!("{prefix}.{}", #vec_field_name_lit)
                            };
                            if section_path == expected {
                                let inner_prefix = <#vec_inner_ty>::configurable_prefix();
                                let nk_path = if inner_prefix.is_empty() {
                                    #nk_field_lit.to_string()
                                } else {
                                    format!("{inner_prefix}.{}", #nk_field_lit)
                                };
                                let mut hits: Vec<usize> = self.#field_ident
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(i, e)| {
                                        if e.get_prop(&nk_path).ok().as_deref() == Some(map_key) {
                                            Some(i)
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                                if hits.is_empty() {
                                    return Ok(false);
                                }
                                if hits.len() > 1 {
                                    return Err(format!(
                                        "natural key `{map_key}` is ambiguous in `{expected}`: \
                                         {} entries share it; fix duplicates before renaming",
                                        hits.len()
                                    ));
                                }
                                let already_taken = self.#field_ident.iter().any(|e| {
                                    e.get_prop(&nk_path).ok().as_deref() == Some(new_key)
                                });
                                if already_taken {
                                    return Err(format!(
                                        "natural key `{new_key}` already exists in `{expected}`",
                                    ));
                                }
                                let idx = hits.remove(0);
                                self.#field_ident[idx]
                                    .set_prop(&nk_path, new_key)
                                    .map_err(|e| format!(
                                        "set `{nk_path}` on `{expected}[{idx}]` failed: {e}",
                                    ))?;
                                return Ok(true);
                            }
                        }
                    });

                    nested_prop_fields.push(quote! {
                        {
                            let inner_prefix = <#vec_inner_ty>::configurable_prefix();
                            let outer_prefix = if Self::configurable_prefix().is_empty() {
                                #vec_field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #vec_field_name_lit)
                            };
                            let nk_path = if inner_prefix.is_empty() {
                                #nk_field_lit.to_string()
                            } else {
                                format!("{inner_prefix}.{}", #nk_field_lit)
                            };
                            for (idx, inner) in self.#field_ident.iter().enumerate() {
                                let nk = inner.get_prop(&nk_path).unwrap_or_default();
                                let key = if nk.is_empty() {
                                    format!("<unnamed-{idx}>")
                                } else {
                                    nk
                                };
                                let base = format!("{outer_prefix}.{key}");
                                for mut field in inner.prop_fields() {
                                    if field.name == nk_path {
                                        // Hide the natural-key field from
                                        // the per-element editor; rename
                                        // goes through rename_map_key.
                                        continue;
                                    }
                                    let leaf = field
                                        .name
                                        .strip_prefix(inner_prefix)
                                        .and_then(|s| s.strip_prefix('.'))
                                        .unwrap_or(field.name.as_str())
                                        .to_string();
                                    field.name = if leaf.is_empty() {
                                        base.clone()
                                    } else {
                                        format!("{base}.{leaf}")
                                    };
                                    fields.push(field);
                                }
                            }
                        }
                    });

                    nested_get_prop.push(quote! {
                        {
                            let inner_prefix = <#vec_inner_ty>::configurable_prefix();
                            let nk_path = if inner_prefix.is_empty() {
                                #nk_field_lit.to_string()
                            } else {
                                format!("{inner_prefix}.{}", #nk_field_lit)
                            };
                            let nk_values: Vec<String> = self.#field_ident
                                .iter()
                                .map(|e| e.get_prop(&nk_path).unwrap_or_default())
                                .collect();
                            match crate::config::route_vec_path(
                                name,
                                Self::configurable_prefix(),
                                #vec_field_name_lit,
                                <#vec_inner_ty>::configurable_prefix(),
                                nk_values.iter().enumerate().map(|(i, s)| (i, s.as_str())),
                            ) {
                                crate::config::VecRoute::Hit { index, inner_name } => {
                                    return self.#field_ident[index].get_prop(&inner_name);
                                }
                                crate::config::VecRoute::Ambiguous { key, count } => {
                                    return Err(anyhow::Error::msg(format!(
                                        "natural key `{key}` is ambiguous in `{}.{}`: \
                                         {count} entries share it; fix duplicates first",
                                        Self::configurable_prefix(),
                                        #vec_field_name_lit,
                                    )));
                                }
                                crate::config::VecRoute::Miss => {}
                            }
                        }
                    });

                    // set_prop: same routing as get_prop, with the
                    // natural-key field returned as a read-only error.
                    // The Hit branch always returns (even on inner
                    // failure) for the same reason as get_prop above.
                    nested_set_prop.push(quote! {
                        {
                            let inner_prefix = <#vec_inner_ty>::configurable_prefix();
                            let nk_path = if inner_prefix.is_empty() {
                                #nk_field_lit.to_string()
                            } else {
                                format!("{inner_prefix}.{}", #nk_field_lit)
                            };
                            let nk_values: Vec<String> = self.#field_ident
                                .iter()
                                .map(|e| e.get_prop(&nk_path).unwrap_or_default())
                                .collect();
                            match crate::config::route_vec_path(
                                name,
                                Self::configurable_prefix(),
                                #vec_field_name_lit,
                                <#vec_inner_ty>::configurable_prefix(),
                                nk_values.iter().enumerate().map(|(i, s)| (i, s.as_str())),
                            ) {
                                crate::config::VecRoute::Hit { index, inner_name } => {
                                    if inner_name == nk_path {
                                        return Err(anyhow::Error::msg(format!(
                                            "`{}` is the natural key for `{}.{}` \
                                             entries and is read-only; use \
                                             config_map_key_rename to change it",
                                            nk_path,
                                            Self::configurable_prefix(),
                                            #vec_field_name_lit,
                                        )));
                                    }
                                    return self.#field_ident[index]
                                        .set_prop(&inner_name, value_str);
                                }
                                crate::config::VecRoute::Ambiguous { key, count } => {
                                    return Err(anyhow::Error::msg(format!(
                                        "natural key `{key}` is ambiguous in `{}.{}`: \
                                         {count} entries share it; fix duplicates first",
                                        Self::configurable_prefix(),
                                        #vec_field_name_lit,
                                    )));
                                }
                                crate::config::VecRoute::Miss => {}
                            }
                        }
                    });

                    nested_prop_is_secret.push(quote! {
                        {
                            let key_prefix = if Self::configurable_prefix().is_empty() {
                                #vec_field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #vec_field_name_lit)
                            };
                            if let Some(rest) = name
                                .strip_prefix(&key_prefix)
                                .and_then(|s| s.strip_prefix('.'))
                            {
                                let inner_prefix = <#vec_inner_ty>::configurable_prefix();
                                let mut splits: Vec<usize> = rest
                                    .match_indices('.')
                                    .map(|(i, _)| i)
                                    .collect();
                                splits.reverse();
                                for split_at in splits {
                                    let inner_suffix = &rest[split_at + 1..];
                                    let inner_name = if inner_prefix.is_empty() {
                                        inner_suffix.to_string()
                                    } else {
                                        format!("{inner_prefix}.{inner_suffix}")
                                    };
                                    if <#vec_inner_ty>::prop_is_secret(&inner_name) {
                                        return true;
                                    }
                                }
                            }
                        }
                    });
                }
            } else {
                let plain_field_name_lit = snake_to_kebab(&field_ident.to_string());
                let plain_field_doc = extract_doc(&field.attrs);
                if !plain_field_doc.is_empty() {
                    nested_section_help_arms.push(quote! {
                        #plain_field_name_lit => Some(#plain_field_doc),
                    });
                }
                if let Some(group) = extract_string_attr(&field.attrs, "group") {
                    nested_section_group_arms.push(quote! {
                        #plain_field_name_lit => Some(#group),
                    });
                }
                nested_collect.push(quote! {
                    fields.extend(self.#field_ident.secret_fields());
                });
                let plain_field_ty = &field.ty;
                secret_child_types.push((quote! { #plain_field_ty }, is_serde_flatten));
                nested_set.push(quote! {
                    if let Ok(()) = self.#field_ident.set_secret(name, value.clone()) {
                        return Ok(());
                    }
                });
                nested_encrypt.push(quote! {
                    self.#field_ident.encrypt_secrets(store)?;
                });
                nested_decrypt.push(quote! {
                    self.#field_ident.decrypt_secrets(store)?;
                });

                mask_ops.push(quote! {
                    self.#field_ident.mask_secrets()?;
                });
                restore_ops.push(quote! {
                    self.#field_ident.restore_secrets_from(&current.#field_ident)?;
                });

                let field_ty = &field.ty;
                if is_serde_flatten {
                    nested_prop_fields.push(quote! {
                        {
                            let outer_prefix = Self::configurable_prefix();
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            for mut field in self.#field_ident.prop_fields() {
                                let leaf = if inner_prefix.is_empty() {
                                    field.name.as_str()
                                } else {
                                    field.name
                                        .strip_prefix(inner_prefix)
                                        .and_then(|s| s.strip_prefix('.'))
                                        .unwrap_or(field.name.as_str())
                                };
                                field.name = if outer_prefix.is_empty() {
                                    leaf.to_string()
                                } else if leaf.is_empty() {
                                    outer_prefix.to_string()
                                } else {
                                    format!("{outer_prefix}.{leaf}")
                                };
                                fields.push(field);
                            }
                        }
                    });
                    nested_get_prop.push(quote! {
                        {
                            let outer_prefix = Self::configurable_prefix();
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            let leaf = if outer_prefix.is_empty() {
                                Some(name)
                            } else {
                                name.strip_prefix(outer_prefix).and_then(|s| s.strip_prefix('.'))
                            };
                            if let Some(leaf) = leaf {
                                let inner_name = if inner_prefix.is_empty() {
                                    leaf.to_string()
                                } else {
                                    format!("{inner_prefix}.{leaf}")
                                };
                                if let Ok(val) = self.#field_ident.get_prop(&inner_name) {
                                    return Ok(val);
                                }
                            }
                        }
                    });
                    // Flattened fields share this struct's dotted namespace,
                    // so an inner "Unknown property" falls through — sibling
                    // own-fields and the generic leaf fallback must still get
                    // their chance — while real value errors propagate
                    // — see `build_set_prop_delegation_gate` /
                    // `crate::config::is_unknown_property_error`.
                    let flatten_set_gate = build_set_prop_delegation_gate(
                        quote! { self.#field_ident.set_prop(&inner_name, value_str) },
                        quote! { &inner_name },
                        quote! {},
                    );
                    nested_set_prop.push(quote! {
                        {
                            let outer_prefix = Self::configurable_prefix();
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            let leaf = if outer_prefix.is_empty() {
                                Some(name)
                            } else {
                                name.strip_prefix(outer_prefix).and_then(|s| s.strip_prefix('.'))
                            };
                            if let Some(leaf) = leaf {
                                let inner_name = if inner_prefix.is_empty() {
                                    leaf.to_string()
                                } else {
                                    format!("{inner_prefix}.{leaf}")
                                };
                                #flatten_set_gate
                            }
                        }
                    });
                    nested_prop_is_secret.push(quote! {
                        {
                            let outer_prefix = Self::configurable_prefix();
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            let leaf = if outer_prefix.is_empty() {
                                Some(name)
                            } else {
                                name.strip_prefix(outer_prefix).and_then(|s| s.strip_prefix('.'))
                            };
                            if let Some(leaf) = leaf {
                                let inner_name = if inner_prefix.is_empty() {
                                    leaf.to_string()
                                } else {
                                    format!("{inner_prefix}.{leaf}")
                                };
                                if <#field_ty>::prop_is_secret(&inner_name) {
                                    return true;
                                }
                            }
                        }
                    });
                } else {
                    // ── Nested property delegation (non-Option, non-flatten) ──
                    nested_prop_fields.push(quote! {
                        {
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            let nested_prefix = if Self::configurable_prefix().is_empty() {
                                #plain_field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #plain_field_name_lit)
                            };
                            for mut field in self.#field_ident.prop_fields() {
                                let leaf = if inner_prefix.is_empty() {
                                    field.name.as_str()
                                } else {
                                    field.name
                                        .strip_prefix(inner_prefix)
                                        .and_then(|s| s.strip_prefix('.'))
                                        .unwrap_or(field.name.as_str())
                                };
                                field.name = if leaf.is_empty() {
                                    nested_prefix.clone()
                                } else {
                                    format!("{nested_prefix}.{leaf}")
                                };
                                fields.push(field);
                            }
                        }
                    });
                    nested_get_prop.push(quote! {
                        {
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            let nested_prefix = if Self::configurable_prefix().is_empty() {
                                #plain_field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #plain_field_name_lit)
                            };
                            if let Some(leaf) = name
                                .strip_prefix(&nested_prefix)
                                .and_then(|s| s.strip_prefix('.'))
                            {
                                let inner_name = if inner_prefix.is_empty() {
                                    leaf.to_string()
                                } else {
                                    format!("{inner_prefix}.{leaf}")
                                };
                                return self.#field_ident.get_prop(&inner_name);
                            }
                        }
                    });
                    nested_set_prop.push(quote! {
                        {
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            let nested_prefix = if Self::configurable_prefix().is_empty() {
                                #plain_field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #plain_field_name_lit)
                            };
                            if let Some(leaf) = name
                                .strip_prefix(&nested_prefix)
                                .and_then(|s| s.strip_prefix('.'))
                            {
                                let inner_name = if inner_prefix.is_empty() {
                                    leaf.to_string()
                                } else {
                                    format!("{inner_prefix}.{leaf}")
                                };
                                return self.#field_ident.set_prop(&inner_name, value_str);
                            }
                        }
                    });

                    nested_prop_is_secret.push(quote! {
                        {
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            let nested_prefix = if Self::configurable_prefix().is_empty() {
                                #plain_field_name_lit.to_string()
                            } else {
                                format!("{}.{}", Self::configurable_prefix(), #plain_field_name_lit)
                            };
                            if let Some(leaf) = name
                                .strip_prefix(&nested_prefix)
                                .and_then(|s| s.strip_prefix('.'))
                            {
                                let inner_name = if inner_prefix.is_empty() {
                                    leaf.to_string()
                                } else {
                                    format!("{inner_prefix}.{leaf}")
                                };
                                if <#field_ty>::prop_is_secret(&inner_name) {
                                    return true;
                                }
                            }
                        }
                    });
                }

                // init_defaults for non-Option nested: delegate
                init_defaults_ops.push(quote! {
                    initialized.extend(self.#field_ident.init_defaults(prefix));
                });

                // Recurse into the nested type's map_key_sections AND
                // create_map_key for non-Option nested fields. This is how
                // the root Config picks up `providers.models` (declared on
                // ProvidersConfig, not on Config).
                //
                // For `#[serde(flatten)]` fields the inner type shares this
                // struct's dotted namespace but may declare a DIFFERENT
                // `#[prefix]` (e.g. outer `providers.models.openai` flattening
                // inner `providers.models`). The map-key methods key off the
                // inner type's own prefix, so the section path must be rebased
                // outer→inner before delegating — exactly as the flatten prop
                // delegation above does. Non-flatten nested fields share the
                // path space directly, so they delegate verbatim.
                let field_ty = &field.ty;
                if is_serde_flatten {
                    // Rebase helper: strip this struct's prefix off `section_path`
                    // and reprepend the inner type's prefix. Returns None when the
                    // path isn't under our prefix (then delegation is skipped).
                    let rebase = quote! {
                        {
                            let outer_prefix = Self::configurable_prefix();
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            let leaf = if outer_prefix.is_empty() {
                                Some(section_path)
                            } else {
                                section_path
                                    .strip_prefix(outer_prefix)
                                    .and_then(|s| s.strip_prefix('.'))
                            };
                            leaf.map(|leaf| {
                                if inner_prefix.is_empty() {
                                    leaf.to_string()
                                } else {
                                    format!("{inner_prefix}.{leaf}")
                                }
                            })
                        }
                    };
                    map_key_recurse.push(quote! {
                        for mut section in <#field_ty>::map_key_sections() {
                            let outer_prefix = Self::configurable_prefix();
                            let inner_prefix = <#field_ty>::configurable_prefix();
                            let rebased = if inner_prefix.is_empty() {
                                Some(section.path.as_str())
                            } else {
                                section.path
                                    .strip_prefix(inner_prefix)
                                    .and_then(|s| s.strip_prefix('.'))
                            };
                            if let Some(leaf) = rebased {
                                section.path = if outer_prefix.is_empty() {
                                    leaf.to_string()
                                } else {
                                    format!("{outer_prefix}.{leaf}")
                                };
                                out.push(section);
                            }
                        }
                    });
                    get_map_keys_recurse.push(quote! {
                        if let Some(inner_section) = #rebase {
                            if let Some(keys) = self.#field_ident.get_map_keys(&inner_section) {
                                return Some(keys);
                            }
                        }
                    });
                    create_map_key_recurse.push(quote! {
                        if let Some(inner_section) = #rebase {
                            match self.#field_ident.create_map_key(&inner_section, map_key) {
                                Ok(created) => return Ok(created),
                                Err(e) if e.starts_with("no map-keyed/list section at ") => {}
                                Err(e) => return Err(e),
                            }
                        }
                    });
                    delete_map_key_recurse.push(quote! {
                        if let Some(inner_section) = #rebase {
                            match self.#field_ident.delete_map_key(&inner_section, map_key) {
                                Ok(removed) => return Ok(removed),
                                Err(e) if e.starts_with("no map-keyed/list section at ") => {}
                                Err(e) => return Err(e),
                            }
                        }
                    });
                    rename_map_key_recurse.push(quote! {
                        if let Some(inner_section) = #rebase {
                            match self.#field_ident.rename_map_key(&inner_section, map_key, new_key) {
                                Ok(renamed) => return Ok(renamed),
                                Err(e) if e.starts_with("no map-keyed/list section at ") => {}
                                Err(e) => return Err(e),
                            }
                        }
                    });
                } else {
                    map_key_recurse.push(quote! {
                        out.extend(<#field_ty>::map_key_sections());
                    });
                    get_map_keys_recurse.push(quote! {
                        if let Some(keys) = self.#field_ident.get_map_keys(section_path) {
                            return Some(keys);
                        }
                    });
                    create_map_key_recurse.push(quote! {
                        match self.#field_ident.create_map_key(section_path, map_key) {
                            Ok(created) => return Ok(created),
                            Err(e) if e.starts_with("no map-keyed/list section at ") => {}
                            Err(e) => return Err(e),
                        }
                    });
                    delete_map_key_recurse.push(quote! {
                        match self.#field_ident.delete_map_key(section_path, map_key) {
                            Ok(removed) => return Ok(removed),
                            Err(e) if e.starts_with("no map-keyed/list section at ") => {}
                            Err(e) => return Err(e),
                        }
                    });
                    rename_map_key_recurse.push(quote! {
                        match self.#field_ident.rename_map_key(section_path, map_key, new_key) {
                            Ok(renamed) => return Ok(renamed),
                            Err(e) if e.starts_with("no map-keyed/list section at ") => {}
                            Err(e) => return Err(e),
                        }
                    });
                }

                // Vec<T> handling moved to its own `else if extract_vec_inner`
                // branch above so the per-prop method dispatch (set_prop,
                // get_prop, secret_fields, …) is skipped — Vec<T> doesn't
                // implement those methods.
            }

            continue; // nested fields handled above
        }

        // ── Property handling for non-nested, non-skip fields ──
        if serde_skip {
            continue;
        }

        // Unwrap Option<T> → T for type inspection
        let is_option = is_option_type(&field.ty);
        let inner_ty = extract_option_inner(&field.ty).unwrap_or(&field.ty);

        let vec_inner = extract_vec_inner(inner_ty);
        let is_vec = vec_inner.is_some();
        if is_compound_type(inner_ty) && !is_vec {
            continue;
        }

        let field_name_kebab = snake_to_kebab(&field_ident.to_string());
        let serde_name = field_ident.to_string();
        let full_name = if prefix.is_empty() {
            field_name_kebab.clone()
        } else {
            format!("{}.{}", prefix, field_name_kebab)
        };
        let full_name_lit = &full_name;
        let serde_name_lit = &serde_name;
        let category_lit = &category;
        let type_str = field.ty.to_token_stream().to_string().replace(' ', "");
        let type_hint_lit = &type_str;
        let description = extract_doc(&field.attrs);
        let description_lit = description.as_str();

        let kind_token = quote! { <#inner_ty as crate::config::HasPropKind>::PROP_KIND };
        // Vec<T> fields are never enums (their inner type might be, but
        // the Vec itself isn't); short-circuit the enum-variants probe
        // for Vec fields so the compile doesn't demand a HasPropKind
        // probe of the Vec wrapper through the enum branch.
        let enum_variants_expr = if is_vec {
            quote! { None::<fn() -> Vec<String>> }
        } else {
            quote! {
                {
                    #[cfg(feature = "schema-export")]
                    {
                        if <#inner_ty as crate::config::HasPropKind>::PROP_KIND == crate::config::PropKind::Enum {
                            Some(|| {
                                crate::config::enum_variants::<#inner_ty>()
                                    .split(", ")
                                    .map(str::to_string)
                                    .filter(|v| !v.is_empty() && v != "(unknown variants)")
                                    .collect()
                            })
                        } else {
                            None
                        }
                    }
                    #[cfg(not(feature = "schema-export"))]
                    {
                        None::<fn() -> Vec<String>>
                    }
                }
            }
        };

        let alias_source_expr = if let Some(variant) = alias_source_variant {
            quote! { Some(crate::config::AliasSource::#variant) }
        } else if is_vec {
            quote! { None::<crate::config::AliasSource> }
        } else {
            quote! { <#inner_ty as crate::config::HasPropKind>::ALIAS_SOURCE }
        };

        if is_secret {
            prop_is_secret_arms.push(quote! { #full_name_lit => true, });
        }

        prop_names.push(full_name.clone());
        prop_kind_tokens.push(kind_token.clone());
        let prop_idx = prop_names.len() - 1;
        prop_display_secret_terminal_arms.push(quote! {
            #prop_idx => <#inner_ty as crate::config::HasPropKind>::display_secret_terminals(),
        });
        prop_is_option_flags.push(is_option);
        // `#[empty_is_value]` opts an `Option<String>` field out of the
        // generic "empty string clears the Option" rule in `serde_set_prop`,
        // so an explicit empty override stays distinct from an unset one.
        prop_empty_is_value_flags.push(has_attr(field, "empty_is_value"));

        if is_vec {
            let inner_value_expr = if is_option {
                quote! { self.#field_ident.as_ref() }
            } else {
                quote! { Some(&self.#field_ident) }
            };
            // A secret list shows one mask per entry and never the entries:
            // the row is what `config list` and the property listings print.
            let vec_display_arm = if is_secret {
                quote! {
                    Some(v) => crate::config::secret_list_mask(v.len()),
                }
            } else {
                quote! {
                    Some(v) => match <#inner_ty as crate::config::HasPropKind>::PROP_KIND {
                        crate::config::PropKind::ObjectArray => {
                            crate::config::object_array_json_display_value(
                                v,
                                &<#inner_ty as crate::config::HasPropKind>::display_secret_terminals(),
                            )
                        }
                        _ => match toml::Value::try_from(v) {
                            Ok(tv) => tv.to_string(),
                            Err(_) => "[]".to_string(),
                        },
                    },
                }
            };
            prop_field_entries.push(quote! {
                {
                    let display_value: String = match #inner_value_expr {
                        None => crate::config::UNSET_DISPLAY.to_string(),
                        Some(v) if v.is_empty() => crate::config::UNSET_DISPLAY.to_string(),
                        #vec_display_arm
                    };
                    crate::config::PropFieldInfo {
                        name: #full_name_lit.to_string(),
                        category: #category_lit,
                        display_value,
                        type_hint: #type_hint_lit,
                        kind: #kind_token,
                        is_secret: #is_secret,
                        enum_variants: #enum_variants_expr,
                        description: #description_lit,
                        derived_from_secret: #derived_from_secret,
                        credential_class: #credential_class_expr,
                        application: crate::config::ApplicationCapability::ReloadRequired,
                        tab: #tab_token,
                        alias_source: #alias_source_expr,
                        multiline: #is_multiline,
                        setup: None,
                    }
                }
            });
        } else {
            prop_field_entries.push(quote! {
                {
                    let mut field = crate::config::make_prop_field(
                        __table.as_ref(),
                        #full_name_lit,
                        #serde_name_lit,
                        #category_lit,
                        #type_hint_lit,
                        #kind_token,
                        #is_secret,
                        #enum_variants_expr,
                        #description_lit,
                        #derived_from_secret,
                        #credential_class_expr,
                        #tab_token,
                        &<#inner_ty as crate::config::HasPropKind>::display_secret_terminals(),
                        #alias_source_expr,
                        #is_multiline,
                    );
                    field.application = #field_application;
                    field
                }
            });
        }
    }

    let prefix_lit = &prefix;

    // True when this struct has a required leaf field that would break a
    // scaffolded round-trip: a non-`#[nested]`, non-`Option<_>` field with
    // no `#[serde(skip...)]`/`#[serde(flatten)]`/`#[serde(default...)]`,
    // and the struct itself doesn't carry a container-level
    // `#[serde(default)]` (which would make every field optional at
    // deserialize time regardless of the field's own attributes).
    //
    // Used by `init_defaults` to gate whether a `#[nested] Option<T>`
    // field may be scaffolded from `T::default()` when the caller did not
    // explicitly target this section: scaffolding a struct like this
    // fills the required field with its Rust `Default` (typically `""`
    // for `String`), which `prune_empty_leaves` then strips on save,
    // leaving a partial sub-table that fails strict reload. The scaffold
    // site that consumes this flag is the `init_defaults_ops` gate above.
    let init_requires_explicit_config: bool = !attrs_have_serde_meta(&input.attrs, "default")
        && fields.iter().any(|f| {
            !has_attr(f, "nested")
                && !has_serde_skip(f)
                && !has_serde_flatten(f)
                && extract_option_inner(&f.ty).is_none()
                && !has_serde_default(f)
        });

    let secret_child_tys: Vec<&proc_macro2::TokenStream> =
        secret_child_types.iter().map(|(ty, _)| ty).collect();
    let secret_flattened_tys: Vec<&proc_macro2::TokenStream> = secret_child_types
        .iter()
        .filter(|(_, flattened)| *flattened)
        .map(|(ty, _)| ty)
        .collect();
    let secret_nested_tys: Vec<&proc_macro2::TokenStream> = secret_child_types
        .iter()
        .filter(|(_, flattened)| !*flattened)
        .map(|(ty, _)| ty)
        .collect();
    // `owner` is read only when this type has a secret field of its own or
    // flattens a child into itself.
    let owner_ident = if secret_declaration_pushes.is_empty() && secret_flattened_tys.is_empty() {
        quote! { _owner }
    } else {
        quote! { owner }
    };

    let expanded = quote! {
        impl #struct_name {
            /// Returns the `#[prefix]` value for this Configurable struct.
            pub fn configurable_prefix() -> &'static str {
                #prefix_lit
            }

            /// True when this struct has a required leaf field that a
            /// bare/ancestor-prefix `init_defaults` scaffold must not
            /// materialize (it would fill the field with its Rust
            /// `Default`, which `prune_empty_leaves` then strips on save,
            /// leaving a partial sub-table that fails strict reload).
            /// Explicitly targeting this section (or a descendant of it)
            /// still scaffolds regardless of this flag, so the section can
            /// be materialized for the operator to fill in.
            pub fn init_requires_explicit_config() -> bool {
                #init_requires_explicit_config
            }

            #integration_descriptor_method

            /// Returns metadata about all `#[secret]` fields on this struct and nested children.
            pub fn secret_fields(&self) -> Vec<crate::config::SecretFieldInfo> {
                let mut fields = vec![#(#secret_field_entries),*];
                #(#nested_collect)*
                #secret_fields_hook
                fields
            }

            pub fn secret_field_terminals() -> Vec<&'static str> {
                let mut out: Vec<&'static str> = Vec::new();
                #(#secret_terminal_pushes)*
                #(out.extend(<#secret_child_tys>::secret_field_terminals());)*
                out
            }

            /// Every `#[secret]` field of this type and of the `#[nested]`
            /// types below it, as `(type name, field name)`. Read from the
            /// declarations, not from a value: it includes fields of
            /// sections a config leaves unset and fields the exported
            /// schema does not show. A field of a `#[serde(flatten)]` child
            /// is given under the type it is flattened into, where the
            /// exported schema shows it.
            pub fn secret_field_declarations() -> Vec<(&'static str, &'static str)> {
                Self::secret_field_declarations_owned_by(#struct_name_lit)
            }

            /// [`Self::secret_field_declarations`], with this type's own
            /// secret fields, and those of the types it flattens into
            /// itself, given under `owner`.
            #[doc(hidden)]
            pub fn secret_field_declarations_owned_by(
                #owner_ident: &'static str,
            ) -> Vec<(&'static str, &'static str)> {
                let mut out: Vec<(&'static str, &'static str)> = Vec::new();
                #(#secret_declaration_pushes)*
                #(out.extend(<#secret_flattened_tys>::secret_field_declarations_owned_by(owner));)*
                #(out.extend(<#secret_nested_tys>::secret_field_declarations());)*
                out
            }

            /// Encrypt all secret fields in place using the provided store.
            pub fn encrypt_secrets(&mut self, store: &crate::security::SecretStore) -> anyhow::Result<()> {
                #(#encrypt_ops)*
                #(#nested_encrypt)*
                #encrypt_secrets_hook
                Ok(())
            }

            /// Decrypt all secret fields in place using the provided store.
            pub fn decrypt_secrets(&mut self, store: &crate::security::SecretStore) -> anyhow::Result<()> {
                #(#decrypt_ops)*
                #(#nested_decrypt)*
                #decrypt_secrets_hook
                Ok(())
            }

            /// Set a secret field by its full dotted name, dispatching to nested children.
            pub fn set_secret(&mut self, name: &str, value: String) -> anyhow::Result<()> {
                // Try direct secret fields first
                match name {
                    #(#set_arms,)*
                    _ => {
                        // Try nested children
                        #(#nested_set)*
                        anyhow::bail!("Unknown secret '{}'", name)
                    }
                }
            }

            /// Returns metadata about all property fields on this struct and nested children.
            pub fn prop_fields(&self) -> Vec<crate::config::PropFieldInfo> {
                let __table = toml::Value::try_from(self)
                    .ok()
                    .and_then(|v| match v { toml::Value::Table(t) => Some(t), _ => None });
                let mut fields = vec![#(#prop_field_entries),*];
                #(#nested_prop_fields)*
                #(#dynamic_secret_map_prop_fields)*
                #struct_application
                #field_metadata_hook
                fields
            }

            /// Get a property value by its full dotted name, returning it as a display string.
            pub fn get_prop(&self, name: &str) -> anyhow::Result<String> {
                #(#nested_get_prop)*
                #(#dynamic_secret_map_get_prop)*
                const KNOWN: &[&str] = &[#(#prop_names),*];
                const KINDS: &[crate::config::PropKind] = &[#(#prop_kind_tokens),*];
                let idx = KNOWN.iter().position(|&n| n == name)
                    .ok_or_else(|| ::anyhow::Error::msg(::std::format!("Unknown property '{}'", name)))?;
                let display_secret_terminals = match idx {
                    #(#prop_display_secret_terminal_arms)*
                    _ => Vec::new(),
                };
                crate::config::serde_get_prop(
                    self,
                    Self::configurable_prefix(),
                    name,
                    Self::prop_is_secret(name),
                    KINDS[idx],
                    &display_secret_terminals,
                )
            }

            /// Set a property value by its full dotted name, parsing from string.
            pub fn set_prop(&mut self, name: &str, value_str: &str) -> anyhow::Result<()> {
                #(#nested_set_prop)*
                #(#dynamic_secret_map_set_prop)*
                const KNOWN: &[&str] = &[#(#prop_names),*];
                const KINDS: &[crate::config::PropKind] = &[#(#prop_kind_tokens),*];
                const IS_OPTION: &[bool] = &[#(#prop_is_option_flags),*];
                const EMPTY_IS_VALUE: &[bool] = &[#(#prop_empty_is_value_flags),*];
                let idx = KNOWN.iter().position(|&n| n == name)
                    .ok_or_else(|| ::anyhow::Error::msg(::std::format!("Unknown property '{}'", name)))?;
                crate::config::serde_set_prop(self, Self::configurable_prefix(), name, value_str, KINDS[idx], IS_OPTION[idx], EMPTY_IS_VALUE[idx])
            }

            /// Check if a property name refers to a secret field (static, no instance needed).
            pub fn prop_is_secret(name: &str) -> bool {
                match name {
                    #(#prop_is_secret_arms)*
                    _ => {
                        #(#nested_prop_is_secret)*
                        #(#dynamic_secret_map_prop_is_secret)*
                        false
                    }
                }
            }

            /// Instantiate `None` nested sections whose prefix matches.
            /// Returns the prefixes that were initialized.
            pub fn init_defaults(&mut self, prefix: Option<&str>) -> Vec<&'static str> {
                let mut initialized: Vec<&'static str> = Vec::new();
                #(#init_defaults_ops)*
                initialized
            }

            /// Enumerate every map-keyed (`HashMap<String, T>`) and list-shaped
            /// (`Vec<T>`) section discoverable from this Configurable's tree.
            /// The dashboard / CLI consume this to surface "+ Add" affordances
            /// without hardcoding the section list.
            pub fn map_key_sections() -> Vec<crate::config::MapKeySection> {
                let mut out: Vec<crate::config::MapKeySection> = Vec::new();
                #(#map_key_section_entries)*
                #(#map_key_recurse)*
                out
            }

            /// Help blurb for a `#[nested]` field on this struct, sourced from
            /// the field-level `///` docstring. Returns `None` for unknown
            /// names so callers can fall through to a different lookup.
            #[must_use]
            pub fn nested_section_help(name: &str) -> Option<&'static str> {
                match name {
                    #(#nested_section_help_arms)*
                    _ => None,
                }
            }

            #[must_use]
            pub fn nested_section_group(name: &str) -> Option<&'static str> {
                match name {
                    #(#nested_section_group_arms)*
                    _ => None,
                }
            }

            /// Return the current alias keys at `section_path`, or `None` if
            /// the path doesn't resolve to a map-keyed section in this tree.
            pub fn get_map_keys(&self, section_path: &str) -> Option<Vec<String>> {
                #(#get_map_keys_arms)*
                #(#get_map_keys_recurse)*
                None
            }

            pub fn nested_option_entries(&self) -> Vec<crate::config::NestedOptionEntry> {
                let mut out: Vec<crate::config::NestedOptionEntry> = Vec::new();
                #(#nested_option_entry_pushes)*
                out
            }

            pub fn create_map_key(
                &mut self,
                section_path: &str,
                map_key: &str,
            ) -> Result<bool, String> {
                #(#create_map_key_arms)*
                #(#create_map_key_recurse)*
                Err(format!(
                    "no map-keyed/list section at `{}` in `{}`",
                    section_path,
                    Self::configurable_prefix(),
                ))
            }

            pub fn delete_map_key(
                &mut self,
                section_path: &str,
                map_key: &str,
            ) -> Result<bool, String> {
                #(#delete_map_key_arms)*
                #(#delete_map_key_recurse)*
                Err(format!(
                    "no map-keyed/list section at `{}` in `{}`",
                    section_path,
                    Self::configurable_prefix(),
                ))
            }

            pub fn rename_map_key(
                &mut self,
                section_path: &str,
                map_key: &str,
                new_key: &str,
            ) -> Result<bool, String> {
                #(#rename_map_key_arms)*
                #(#rename_map_key_recurse)*
                Err(format!(
                    "no map-keyed/list section at `{}` in `{}`",
                    section_path,
                    Self::configurable_prefix(),
                ))
            }
        }

        impl crate::traits::MaskSecrets for #struct_name {
            fn mask_secrets(&mut self) -> anyhow::Result<()> {
                #(#mask_ops)*
                #mask_secrets_hook
                Ok(())
            }
            fn restore_secrets_from(&mut self, current: &Self) -> anyhow::Result<()> {
                #(#restore_ops)*
                #restore_secrets_hook
                Ok(())
            }
        }
    };

    TokenStream::from(expanded)
}

/// Derive `field_specs(&self) -> Vec<TriggerField>` for a trigger enum, so the
/// authoring registry never hand-lists a source's fields. Field kind is
/// inferred by convention from each variant's fields:
///
/// - a field named `condition` becomes an expression field;
/// - a `Vec<T>` whose element type ends in `Kind` becomes a multi-select
///   options field populated from `T::iter()`;
/// - any other `Vec<_>` becomes a plain list field;
/// - everything else becomes a text field.
///
/// A variant marked `#[trigger(config_derived)]` yields no fields: its options
/// depend on live config and the registry supplies them separately. Add a
/// variant and its field spec is generated automatically - there is no second
/// place to edit.
#[proc_macro_derive(TriggerFields, attributes(trigger))]
pub fn derive_trigger_fields(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let name = &input.ident;
    let Data::Enum(data) = &input.data else {
        return syn::Error::new_spanned(&input, "TriggerFields can only be derived for enums")
            .to_compile_error()
            .into();
    };

    for variant in &data.variants {
        if matches!(variant.fields, Fields::Unnamed(_)) {
            return syn::Error::new_spanned(
                variant,
                "TriggerFields does not support tuple variants",
            )
            .to_compile_error()
            .into();
        }
    }

    let source_arms: Vec<proc_macro2::TokenStream> = data
        .variants
        .iter()
        .map(|variant| {
            let vident = &variant.ident;
            let config_derived = variant
                .attrs
                .iter()
                .any(|a| trigger_attr_has_flag(a, "config_derived"));
            let field_exprs: Vec<proc_macro2::TokenStream> = if config_derived {
                Vec::new()
            } else {
                match &variant.fields {
                    Fields::Named(named) => {
                        named.named.iter().filter_map(trigger_field_expr).collect()
                    }
                    _ => Vec::new(),
                }
            };
            quote! { SopTriggerSource::#vident => vec![ #(#field_exprs),* ], }
        })
        .collect();

    let display_arms: Vec<proc_macro2::TokenStream> = data
        .variants
        .iter()
        .map(|variant| {
            let vident = &variant.ident;
            let is_unit = matches!(variant.fields, Fields::Unit);
            let disp = parse_trigger_display(variant);

            let mut binds: Vec<proc_macro2::TokenStream> = Vec::new();
            for fname in disp.fields.iter().chain(disp.opt.iter()) {
                let fident = syn::Ident::new(fname, proc_macro2::Span::call_site());
                binds.push(quote! { #fident });
            }
            let pattern = if is_unit {
                quote! { Self::#vident }
            } else if binds.is_empty() {
                quote! { Self::#vident { .. } }
            } else {
                quote! { Self::#vident { #(#binds),* , .. } }
            };

            let body = if disp.fields.is_empty() {
                quote! { write!(f, "{source}") }
            } else {
                let field_idents: Vec<syn::Ident> = disp
                    .fields
                    .iter()
                    .map(|n| syn::Ident::new(n, proc_macro2::Span::call_site()))
                    .collect();
                let joined = field_idents
                    .iter()
                    .map(|id| quote! { #id })
                    .collect::<Vec<_>>();
                let base = {
                    let mut parts = Vec::new();
                    for (i, id) in joined.iter().enumerate() {
                        if i > 0 {
                            parts.push(quote! { write!(f, "/")?; });
                        }
                        parts.push(quote! { write!(f, "{}", #id)?; });
                    }
                    parts
                };
                match &disp.opt {
                    Some(opt) => {
                        let opt_ident = syn::Ident::new(opt, proc_macro2::Span::call_site());
                        quote! {
                            write!(f, "{source}:")?;
                            #(#base)*
                            if let ::core::option::Option::Some(v) = #opt_ident {
                                write!(f, "/{}", v)?;
                            }
                            Ok(())
                        }
                    }
                    None => quote! {
                        write!(f, "{source}:")?;
                        #(#base)*
                        Ok(())
                    },
                }
            };

            quote! { #pattern => { #body } }
        })
        .collect();

    let expanded = quote! {
        impl #name {
            pub(crate) fn field_specs(&self) -> ::std::vec::Vec<crate::sop::trigger_registry::TriggerField> {
                self.source().field_specs()
            }
        }

        impl ::core::fmt::Display for #name {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                let source = self.source();
                match self {
                    #(#display_arms)*
                }
            }
        }

        impl crate::sop::types::SopTriggerSource {
            /// Editable field specs for this trigger source, generated from the
            /// `SopTrigger` variant's fields. The single source of truth the
            /// authoring registry reads.
            pub(crate) fn field_specs(self) -> ::std::vec::Vec<crate::sop::trigger_registry::TriggerField> {
                use crate::sop::trigger_registry::TriggerField;
                use crate::sop::types::SopTriggerSource;
                match self {
                    #(#source_arms)*
                }
            }
        }
    };
    TokenStream::from(expanded)
}

fn trigger_attr_has_flag(attr: &syn::Attribute, flag: &str) -> bool {
    if !attr.path().is_ident("trigger") {
        return false;
    }
    let mut found = false;
    let _ = attr.parse_nested_meta(|meta| {
        if meta.path.is_ident(flag) {
            found = true;
        }
        Ok(())
    });
    found
}

/// Parsed `#[trigger(display = "...", opt = "...")]` for one variant.
struct TriggerDisplay {
    /// Field names rendered as the `:`-suffix, joined by `/`. Empty means the
    /// variant renders as the bare source with no suffix.
    fields: Vec<String>,
    /// Optional trailing field rendered as `/{field}` only when it is `Some`.
    opt: Option<String>,
}

fn parse_trigger_display(variant: &syn::Variant) -> TriggerDisplay {
    let mut display = TriggerDisplay {
        fields: Vec::new(),
        opt: None,
    };
    for attr in &variant.attrs {
        if !attr.path().is_ident("trigger") {
            continue;
        }
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("display") {
                let value = meta.value()?;
                let lit: syn::LitStr = value.parse()?;
                display.fields = lit.value().split('/').map(str::to_string).collect();
            } else if meta.path.is_ident("opt") {
                let value = meta.value()?;
                let lit: syn::LitStr = value.parse()?;
                display.opt = Some(lit.value());
            }
            Ok(())
        });
    }
    display
}

/// Build the `TriggerField` constructor call for one named field, or `None`
/// for fields that carry no authoring input (currently none are dropped, but
/// serde-skipped internal fields could be here).
fn trigger_field_expr(field: &syn::Field) -> Option<proc_macro2::TokenStream> {
    let ident = field.ident.as_ref()?;
    let name = ident.to_string();
    if name == "condition" {
        return Some(quote! { TriggerField::expression(#name) });
    }
    if let Some(inner) = extract_vec_inner(&field.ty) {
        if let syn::Type::Path(p) = inner
            && p.path
                .segments
                .last()
                .is_some_and(|s| s.ident.to_string().ends_with("Kind"))
        {
            let elem = inner;
            return Some(quote! {
                TriggerField::options(
                    #name,
                    <#elem as ::strum::IntoEnumIterator>::iter()
                        .map(|k| <&'static str>::from(k).to_string())
                        .collect(),
                )
            });
        }
        return Some(quote! { TriggerField::list(#name) });
    }
    Some(quote! { TriggerField::text(#name) })
}

#[proc_macro_derive(ConfigEnum)]
pub fn derive_config_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let name = &input.ident;
    if !matches!(input.data, Data::Enum(_)) {
        return syn::Error::new_spanned(&input, "ConfigEnum can only be derived for enums")
            .to_compile_error()
            .into();
    }
    let (impl_g, ty_g, where_g) = input.generics.split_for_impl();
    TokenStream::from(quote! {
        impl #impl_g crate::config::HasPropKind for #name #ty_g #where_g {
            const PROP_KIND: crate::config::PropKind = crate::config::PropKind::Enum;
        }
    })
}

fn derive_category(prefix: &str) -> String {
    if prefix.is_empty() {
        return "Core".to_string();
    }
    let first = prefix.split('.').next().unwrap_or("");
    match first {
        "channels" => "Channels".to_string(),
        "tts" => "TTS".to_string(),
        "transcription" => "Transcription".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
                None => "Core".to_string(),
            }
        }
    }
}

fn extract_prefix(input: &DeriveInput) -> String {
    for attr in &input.attrs {
        if !attr.path().is_ident("prefix") {
            continue;
        }
        let Meta::NameValue(nv) = &attr.meta else {
            continue;
        };
        let syn::Expr::Lit(expr_lit) = &nv.value else {
            continue;
        };
        let Lit::Str(lit_str) = &expr_lit.lit else {
            continue;
        };
        return lit_str.value();
    }
    String::new()
}

fn extract_field_metadata_hook(attrs: &[syn::Attribute]) -> syn::Result<Option<syn::Path>> {
    let mut hook = None;
    for attr in attrs {
        if !attr.path().is_ident("field_metadata") {
            continue;
        }
        if hook.is_some() {
            return Err(syn::Error::new_spanned(
                attr,
                "duplicate field_metadata hook",
            ));
        }
        let Meta::NameValue(nv) = &attr.meta else {
            return Err(syn::Error::new_spanned(
                attr,
                "expected field_metadata = \"path\"",
            ));
        };
        let syn::Expr::Lit(expr_lit) = &nv.value else {
            return Err(syn::Error::new_spanned(&nv.value, "expected a path string"));
        };
        let Lit::Str(path) = &expr_lit.lit else {
            return Err(syn::Error::new_spanned(&nv.value, "expected a path string"));
        };
        hook = Some(path.parse::<syn::Path>()?);
    }
    Ok(hook)
}

fn extract_secret_hook(attrs: &[syn::Attribute]) -> syn::Result<Option<syn::Path>> {
    let mut hook = None;
    for attr in attrs {
        if !attr.path().is_ident("secret_hook") {
            continue;
        }
        if hook.is_some() {
            return Err(syn::Error::new_spanned(attr, "duplicate secret_hook"));
        }
        let Meta::NameValue(nv) = &attr.meta else {
            return Err(syn::Error::new_spanned(
                attr,
                "expected secret_hook = \"path\"",
            ));
        };
        let syn::Expr::Lit(expr_lit) = &nv.value else {
            return Err(syn::Error::new_spanned(&nv.value, "expected a path string"));
        };
        let Lit::Str(path) = &expr_lit.lit else {
            return Err(syn::Error::new_spanned(&nv.value, "expected a path string"));
        };
        hook = Some(path.parse::<syn::Path>()?);
    }
    Ok(hook)
}

fn has_attr(field: &syn::Field, name: &str) -> bool {
    field.attrs.iter().any(|attr| attr.path().is_ident(name))
}

fn snake_to_kebab(s: &str) -> String {
    s.to_string()
}

/// Title-case a snake_case identifier for use as a default display name
/// when a field has no `#[display_name = "..."]` override (e.g.
/// `discord_history` becomes `"Discord History"`). Pure ASCII fallback —
/// brand-cased / acronym names need an explicit attribute.
fn snake_to_title(s: &str) -> String {
    s.split('_')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Read the `#[tab(Variant)]` field-level attribute and return the variant
/// ident (e.g. `Connection`), or `None` when the attribute is absent.
fn extract_tab_variant(attrs: &[syn::Attribute]) -> Option<syn::Ident> {
    for attr in attrs {
        if !attr.path().is_ident("tab") {
            continue;
        }
        // Parse #[tab(Ident)] — parenthesised single ident.
        if let Ok(ident) = attr.parse_args::<syn::Ident>() {
            return Some(ident);
        }
    }
    None
}

/// Read the `&str` value of a `#[name = "value"]` field-level attribute,
/// or `None` when the attribute is absent. Used by the new
/// `#[display_name = ...]` and `#[description = ...]` annotations on
/// `Option<XConfig>` fields.
fn extract_string_attr(attrs: &[syn::Attribute], name: &str) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident(name) {
            continue;
        }
        let Meta::NameValue(nv) = &attr.meta else {
            continue;
        };
        let syn::Expr::Lit(expr_lit) = &nv.value else {
            continue;
        };
        let Lit::Str(lit_str) = &expr_lit.lit else {
            continue;
        };
        return Some(lit_str.value());
    }
    None
}

/// Validate an explicit source before fields can be skipped or delegated.
/// Typed references carry their source on the type; annotations supply it only
/// for otherwise untyped string arrays.
fn extract_alias_source(field: &syn::Field) -> syn::Result<Option<syn::Ident>> {
    let mut attrs = field
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("alias_source"));
    let Some(attr) = attrs.next() else {
        return Ok(None);
    };
    if let Some(duplicate) = attrs.next() {
        return Err(syn::Error::new_spanned(
            duplicate,
            "duplicate alias_source attribute",
        ));
    }
    let variant = attr.parse_args::<syn::Ident>()?;
    let shape_ty = extract_option_inner(&field.ty).unwrap_or(&field.ty);
    let is_string_array = extract_vec_inner(shape_ty).is_some_and(|inner| {
        matches!(inner, syn::Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "String"))
    });
    if !is_string_array
        || has_attr(field, "nested")
        || has_attr(field, "secret")
        || has_attr(field, "derived_from_secret")
        || has_serde_flatten(field)
        || has_serde_skip(field)
    {
        return Err(syn::Error::new_spanned(
            attr,
            "alias_source requires an editable, non-secret Vec<String> or Option<Vec<String>> field",
        ));
    }
    Ok(Some(variant))
}

fn extract_credential_class(attrs: &[syn::Attribute]) -> syn::Result<proc_macro2::TokenStream> {
    let Some(class) = extract_string_attr(attrs, "credential_class") else {
        return Ok(quote! { None });
    };

    let variant = match class.as_str() {
        "encrypted_secret" => quote! { EncryptedSecret },
        "path_only_reference" => quote! { PathOnlyReference },
        "public_value" => quote! { PublicValue },
        "external_auth_store" => quote! { ExternalAuthStore },
        "legacy_env_path" => quote! { LegacyEnvPath },
        "requires_follow_up" => quote! { RequiresFollowUp },
        _ => {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                format!(
                    "unknown credential_class `{class}`; expected encrypted_secret, \
                     path_only_reference, public_value, external_auth_store, \
                     legacy_env_path, or requires_follow_up"
                ),
            ));
        }
    };

    Ok(quote! {
        Some(crate::config::CredentialSurfaceClass::#variant)
    })
}

fn extract_application(attrs: &[syn::Attribute]) -> syn::Result<Option<proc_macro2::TokenStream>> {
    let mut application = None;
    for attr in attrs
        .iter()
        .filter(|attr| attr.path().is_ident("application"))
    {
        if application.is_some() {
            return Err(syn::Error::new_spanned(
                attr,
                "duplicate application annotation",
            ));
        }
        let Meta::NameValue(nv) = &attr.meta else {
            return Err(syn::Error::new_spanned(
                attr,
                "expected #[application = \"model_provider_refresh\"]",
            ));
        };
        let syn::Expr::Lit(expr) = &nv.value else {
            return Err(syn::Error::new_spanned(
                attr,
                "application must be a string literal",
            ));
        };
        let Lit::Str(value) = &expr.lit else {
            return Err(syn::Error::new_spanned(
                attr,
                "application must be a string literal",
            ));
        };
        let variant = match value.value().as_str() {
            "reload_required" => quote! { ReloadRequired },
            "model_provider_refresh" => quote! { ModelProviderRefresh },
            _ => {
                return Err(syn::Error::new_spanned(
                    attr,
                    "unknown application; expected reload_required or model_provider_refresh",
                ));
            }
        };
        application = Some(quote! { crate::config::ApplicationCapability::#variant });
    }
    Ok(application)
}

/// Shared `set_prop` delegation gate for nested sites whose dotted namespace
/// is (or may be) shared with sibling candidates: serde-flatten fields and
/// the two-level dotted-key candidate loop.
/// `Ok` and real value errors return immediately — the path is
/// confirmed, so a failure is a value problem that must reach the caller.
/// The generated "Unknown property" marker
/// (`crate::config::is_unknown_property_error`) instead means "not one of
/// mine": the site-specific `on_unknown` tokens run so the next candidate —
/// a sibling field, the generic leaf fallback, or the next dotted-key split —
/// still gets its chance.
///
/// `attempted_name` must be the exact `&str` expression for the property
/// name passed into `call`'s nested `set_prop` — `is_unknown_property_error`
/// compares against that exact name so a value error whose message merely
/// starts with "Unknown property" isn't mistaken for the fall-through
/// marker.
fn build_set_prop_delegation_gate(
    call: proc_macro2::TokenStream,
    attempted_name: proc_macro2::TokenStream,
    on_unknown: proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
    quote! {
        match #call {
            Err(e) if crate::config::is_unknown_property_error(&e, #attempted_name) => { #on_unknown }
            other => return other,
        }
    }
}

fn build_integration_descriptor_method(
    attrs: &[syn::Attribute],
) -> syn::Result<proc_macro2::TokenStream> {
    let mut category: Option<String> = None;
    let mut display_name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut status_field: Option<syn::LitStr> = None;
    let mut status_method: Option<syn::LitStr> = None;
    let mut found = false;

    for attr in attrs {
        if !attr.path().is_ident("integration") {
            continue;
        }
        found = true;
        let parsed = attr.parse_args_with(
            syn::punctuated::Punctuated::<syn::MetaNameValue, syn::Token![,]>::parse_terminated,
        );
        let nested = match parsed {
            Ok(n) => n,
            Err(_) => continue,
        };
        for meta in nested {
            let key = match meta.path.get_ident() {
                Some(i) => i.to_string(),
                None => continue,
            };
            let value = match &meta.value {
                syn::Expr::Lit(expr_lit) => match &expr_lit.lit {
                    Lit::Str(s) => s,
                    _ => continue,
                },
                _ => continue,
            };
            match key.as_str() {
                "category" => category = Some(value.value()),
                "display_name" => display_name = Some(value.value()),
                "description" => description = Some(value.value()),
                "status_field" => status_field = Some(value.clone()),
                "status_method" => status_method = Some(value.clone()),
                _ => {}
            }
        }
    }

    if !found {
        return Ok(proc_macro2::TokenStream::new());
    }

    let category_lit = category.unwrap_or_default();
    let display_name_lit = display_name.unwrap_or_default();
    let description_lit = description.unwrap_or_default();
    // Two ways to answer "is this integration active?". `status_field` names
    // a single bool field and stays the default (`enabled`). `status_method`
    // names a zero-argument `&self -> bool` method, for integrations whose
    // activation is a predicate over several fields — e.g. a config that
    // gates two separate tools on two independent flags, where neither flag
    // alone is the operator-visible status. They are mutually exclusive:
    // accepting both would give one descriptor two disagreeing sources.
    let active_expr = match (status_field, status_method) {
        (Some(_), Some(_)) => {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                "`status_field` and `status_method` are mutually exclusive; use \
                 `status_method` when activation depends on more than one field",
            ));
        }
        (None, Some(method)) => {
            let ident = method.parse::<syn::Ident>()?;
            quote! { self.#ident() }
        }
        (Some(field), None) => {
            let ident = field.parse::<syn::Ident>()?;
            quote! { self.#ident }
        }
        (None, None) => {
            let ident = syn::Ident::new("enabled", proc_macro2::Span::call_site());
            quote! { self.#ident }
        }
    };

    Ok(quote! {
        /// Auto-generated by `#[integration(...)]`. Returns the integration
        /// descriptor for this nested toggleable config so callers (e.g. the
        /// integrations registry) consume schema-side metadata instead of
        /// carrying a hand-list.
        pub fn integration_descriptor(&self) -> crate::config::IntegrationDescriptor {
            crate::config::IntegrationDescriptor {
                display_name: #display_name_lit,
                description: #description_lit,
                category: #category_lit,
                active: #active_expr,
            }
        }
    })
}

/// Flatten a field's `///` doc comment into a single space-separated line.
/// Empty string when the field has no doc comment.
fn extract_doc(attrs: &[syn::Attribute]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        let Meta::NameValue(nv) = &attr.meta else {
            continue;
        };
        let syn::Expr::Lit(expr_lit) = &nv.value else {
            continue;
        };
        let Lit::Str(lit_str) = &expr_lit.lit else {
            continue;
        };
        let line = lit_str.value();
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }
    parts.join(" ")
}

fn is_option_type(ty: &syn::Type) -> bool {
    let syn::Type::Path(type_path) = ty else {
        return false;
    };
    type_path
        .path
        .segments
        .last()
        .is_some_and(|s| s.ident == "Option")
}

/// Extract the Nth type argument from a generic type matching `expected_ident`.
/// e.g. `extract_type_arg("Option", 0, ty)` returns `T` from `Option<T>`.
fn extract_type_arg<'a>(
    expected_ident: &str,
    index: usize,
    ty: &'a syn::Type,
) -> Option<&'a syn::Type> {
    let syn::Type::Path(type_path) = ty else {
        return None;
    };
    let segment = type_path.path.segments.last()?;
    if segment.ident != expected_ident {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    args.args
        .iter()
        .filter_map(|a| {
            if let GenericArgument::Type(t) = a {
                Some(t)
            } else {
                None
            }
        })
        .nth(index)
}

fn extract_option_inner(ty: &syn::Type) -> Option<&syn::Type> {
    extract_type_arg("Option", 0, ty)
}
fn extract_vec_inner(ty: &syn::Type) -> Option<&syn::Type> {
    extract_type_arg("Vec", 0, ty)
}
fn extract_hashmap_value_type(ty: &syn::Type) -> Option<&syn::Type> {
    extract_type_arg("HashMap", 1, ty)
}

/// Deserialize a configuration through a transient input DTO, then normalize
/// it before exposing the authoritative value. Both DTO and value use the
/// original field definitions, so schema fields cannot drift between them.
/// Only direct `serde` and `cfg` attributes are copied to the input DTO;
/// conditional serde attributes via `cfg_attr` are not supported.
#[proc_macro_attribute]
pub fn normalize_config_input(args: TokenStream, item: TokenStream) -> TokenStream {
    let normalize = parse_macro_input!(args as syn::Path);
    let schema = parse_macro_input!(item as syn::ItemStruct);
    let Fields::Named(fields) = &schema.fields else {
        return syn::Error::new_spanned(&schema, "configuration requires named fields")
            .to_compile_error()
            .into();
    };
    let name = &schema.ident;
    let input_name = quote::format_ident!("{}Input", name);
    let input_fields = fields.named.iter().map(|field| {
        let mut field = field.clone();
        field
            .attrs
            .retain(|attr| attr.path().is_ident("serde") || attr.path().is_ident("cfg"));
        field
    });
    let input_attrs = schema
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("serde"));
    let assignments = fields.named.iter().map(|field| {
        let name = &field.ident;
        let conditions = field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("cfg"));
        quote! { #(#conditions)* #name: input.#name }
    });
    quote! {
        #schema
        #[derive(::serde::Deserialize)]
        #(#input_attrs)*
        struct #input_name { #(#input_fields,)* }
        impl<'de> ::serde::Deserialize<'de> for #name {
            fn deserialize<D: ::serde::Deserializer<'de>>(
                deserializer: D,
            ) -> ::core::result::Result<Self, D::Error> {
                let input = <#input_name as ::serde::Deserialize>::deserialize(deserializer)?;
                let mut config = Self { #(#assignments,)* };
                #normalize(&mut config).map_err(::serde::de::Error::custom)?;
                Ok(config)
            }
        }
    }
    .into()
}

#[cfg(test)]
mod tests {
    #[test]
    fn config_application_annotation_accepts_only_known_literal_capabilities() {
        let attrs = vec![syn::parse_quote!(#[application = "model_provider_refresh"])];
        assert!(extract_application(&attrs).unwrap().is_some());
        let attrs = vec![syn::parse_quote!(#[application = "reload_required"])];
        assert!(extract_application(&attrs).unwrap().is_some());
        assert!(extract_application(&[]).unwrap().is_none());
        for attrs in [
            vec![syn::parse_quote!(#[application = "unknown"])],
            vec![syn::parse_quote!(#[application = 1])],
            vec![syn::parse_quote!(#[application(model_provider_refresh)])],
            vec![
                syn::parse_quote!(#[application = "model_provider_refresh"]),
                syn::parse_quote!(#[application = "reload_required"]),
            ],
        ] {
            assert!(extract_application(&attrs).is_err());
        }
    }

    use super::*;
    use syn::parse_quote;

    #[test]
    fn alias_source_accepts_plain_and_optional_string_arrays() {
        for field in [
            parse_quote! { #[alias_source(SkillBundles)] pub bundles: Vec<String> },
            parse_quote! { #[alias_source(McpServers)] pub servers: Option<Vec<String>> },
        ] {
            assert!(extract_alias_source(&field).unwrap().is_some());
        }
        let plain: syn::Field = parse_quote! { pub names: Vec<String> };
        assert!(extract_alias_source(&plain).unwrap().is_none());
    }

    #[test]
    fn alias_source_rejects_invalid_syntax_and_placement() {
        for field in [
            parse_quote! { #[alias_source] pub bundles: Vec<String> },
            parse_quote! { #[alias_source = "SkillBundles"] pub bundles: Vec<String> },
            parse_quote! { #[alias_source(SkillBundles, McpBundles)] pub bundles: Vec<String> },
            parse_quote! { #[alias_source(SkillBundles)] #[alias_source(McpBundles)] pub bundles: Vec<String> },
            parse_quote! { #[alias_source(SkillBundles)] pub bundle: String },
            parse_quote! { #[alias_source(SkillBundles)] pub bundles: Vec<AgentAlias> },
            parse_quote! { #[alias_source(SkillBundles)] #[nested] pub bundles: Vec<String> },
            parse_quote! { #[alias_source(SkillBundles)] #[secret] pub bundles: Vec<String> },
            parse_quote! { #[alias_source(SkillBundles)] #[derived_from_secret] pub bundles: Vec<String> },
            parse_quote! { #[alias_source(SkillBundles)] #[serde(flatten)] pub bundles: Vec<String> },
            parse_quote! { #[alias_source(SkillBundles)] #[serde(skip)] pub bundles: Vec<String> },
        ] {
            assert!(extract_alias_source(&field).is_err(), "{field:?}");
        }
    }

    #[test]
    fn field_metadata_hook_requires_a_valid_path() {
        let valid: DeriveInput = parse_quote! {
            #[field_metadata = "crate::setup::annotate_fields"]
            struct RenamedConfig { value: String }
        };
        let path = extract_field_metadata_hook(&valid.attrs).unwrap().unwrap();
        assert_eq!(
            path.to_token_stream().to_string(),
            "crate :: setup :: annotate_fields"
        );
        let invalid: DeriveInput = parse_quote! {
            #[field_metadata = "crate::setup::annotate_fields()"]
            struct RenamedConfig { value: String }
        };
        assert!(extract_field_metadata_hook(&invalid.attrs).is_err());
    }

    #[test]
    fn snake_to_kebab_is_identity_passthrough() {
        assert_eq!(snake_to_kebab("access_token"), "access_token");
        assert_eq!(snake_to_kebab("api_key"), "api_key");
        assert_eq!(snake_to_kebab("bot_token"), "bot_token");
        assert_eq!(snake_to_kebab("simple"), "simple");
    }

    #[test]
    fn derive_category_from_prefix() {
        assert_eq!(derive_category("channels.matrix"), "Channels");
        assert_eq!(derive_category("channels.discord"), "Channels");
        assert_eq!(derive_category("tts.openai"), "TTS");
        assert_eq!(derive_category("tts.elevenlabs"), "TTS");
        assert_eq!(derive_category("transcription"), "Transcription");
        assert_eq!(derive_category("transcription.openai"), "Transcription");
        assert_eq!(derive_category(""), "Core");
    }

    #[test]
    fn has_serde_skip_detects_skip() {
        let field: syn::Field = parse_quote! {
            #[serde(skip)]
            pub workspace_dir: String
        };
        assert!(has_serde_skip(&field));
    }

    #[test]
    fn has_serde_skip_ignores_other_serde_attrs() {
        let field: syn::Field = parse_quote! {
            #[serde(default)]
            pub enabled: bool
        };
        assert!(!has_serde_skip(&field));

        let field: syn::Field = parse_quote! {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub value: Option<String>
        };
        assert!(!has_serde_skip(&field));
    }

    #[test]
    fn has_serde_skip_detects_skip_serializing() {
        // A write-only compatibility shim: it still deserializes (and
        // discards what it read), but it is never serialized back out, so it
        // must not be enumerated as a settable property.
        let field: syn::Field = parse_quote! {
            #[serde(default, skip_serializing, deserialize_with = "f")]
            pub retired: Option<serde_json::Value>
        };
        assert!(has_serde_skip(&field));

        // Bare `skip_serializing` only: still skipped.
        let field: syn::Field = parse_quote! {
            #[serde(skip_serializing)]
            pub shim: Option<String>
        };
        assert!(has_serde_skip(&field));
    }

    #[test]
    fn has_serde_skip_no_serde_attr() {
        let field: syn::Field = parse_quote! {
            pub name: String
        };
        assert!(!has_serde_skip(&field));
    }

    #[test]
    fn has_serde_skip_with_other_attrs() {
        let field: syn::Field = parse_quote! {
            #[secret]
            #[serde(skip)]
            pub token: String
        };
        assert!(has_serde_skip(&field));
    }

    #[test]
    fn integration_status_field_rejects_invalid_identifier() {
        let attrs: Vec<syn::Attribute> = vec![parse_quote! {
            #[integration(
                category = "ToolsAutomation",
                display_name = "Browser",
                description = "Chrome control",
                status_field = "not-valid"
            )]
        }];

        assert!(build_integration_descriptor_method(&attrs).is_err());
    }

    #[test]
    fn integration_status_method_rejects_invalid_identifier() {
        let attrs: Vec<syn::Attribute> = vec![parse_quote! {
            #[integration(
                category = "ToolsAutomation",
                display_name = "Browser",
                description = "Chrome control",
                status_method = "not-valid"
            )]
        }];

        assert!(build_integration_descriptor_method(&attrs).is_err());
    }

    #[test]
    fn integration_rejects_status_field_and_status_method_together() {
        let attrs: Vec<syn::Attribute> = vec![parse_quote! {
            #[integration(
                category = "ToolsAutomation",
                display_name = "Browser",
                description = "Chrome control",
                status_field = "enabled",
                status_method = "integration_active"
            )]
        }];

        assert!(
            build_integration_descriptor_method(&attrs).is_err(),
            "two status sources for one descriptor must be rejected"
        );
    }

    #[test]
    fn integration_status_method_emits_method_call() {
        let attrs: Vec<syn::Attribute> = vec![parse_quote! {
            #[integration(
                category = "ToolsAutomation",
                display_name = "Browser",
                description = "Chrome control",
                status_method = "integration_active"
            )]
        }];

        let tokens = build_integration_descriptor_method(&attrs)
            .expect("status_method descriptor must build")
            .to_string();
        assert!(
            tokens.contains("active : self . integration_active ()"),
            "expected a method call for the active field, got: {tokens}"
        );
    }

    #[test]
    fn integration_status_field_emits_field_access() {
        let attrs: Vec<syn::Attribute> = vec![parse_quote! {
            #[integration(
                category = "ToolsAutomation",
                display_name = "Browser",
                description = "Chrome control",
                status_field = "enabled"
            )]
        }];

        let tokens = build_integration_descriptor_method(&attrs)
            .expect("status_field descriptor must build")
            .to_string();
        assert!(
            tokens.contains("active : self . enabled ,"),
            "expected a plain field read for the active field, got: {tokens}"
        );
    }
}
