//! Tool plugin execution: bridges the `tool-plugin` world to the runtime's
//! `ToolMetadata`/`ToolResult` surface. Fresh store per call, stateless.

use crate::component::bindings::tool::ToolPlugin;
use crate::component::bindings::tool::exports::zeroclaw::plugin::tool::ToolResult as WitToolResult;
use crate::component::{
    PluginState, PluginStoreSpec, WarmPluginState, call_plugin, call_store, call_tool_execute,
    engine, load_component, wt, wt_instantiate,
};
use crate::host::AdmittedComponent;
use crate::instance::PluginInstanceScope;
use crate::services::PluginHostServices;
use crate::{PluginCapability, PluginPermission};
use anyhow::{Context, Result};
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::Mutex;
use wasmtime::Store;
use wasmtime::component::Linker;
use zeroclaw_api::tool::ToolResult;

/// Tool metadata read from a plugin's exported `tool` interface.
#[derive(Debug)]
pub struct ToolMetadata {
    pub name: String,
    pub description: String,
    pub parameters_schema: serde_json::Value,
}

/// A warm tool plugin: store and bindings created once, reused per call.
pub struct Plugin {
    state: Arc<Mutex<WarmPluginState<ToolPlugin>>>,
}

fn base_linker(imports: crate::component::OptionalImports) -> Result<Linker<PluginState>> {
    let mut linker = Linker::new(engine());
    crate::component::add_wasi(&mut linker)?;
    if imports.http {
        crate::component::add_wasi_http(&mut linker)?;
    }
    let mut options = crate::component::bindings::tool::LinkOptions::default();
    options.plugins_wit_v0(true);
    options.plugins_wit_v0_sockets(imports.sockets);
    options.plugins_wit_v0_websocket(imports.websocket);
    options.plugins_wit_v0_dispatch(imports.dispatch);
    wt(
        ToolPlugin::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            &options,
            |s| s,
        ),
        "failed to add tool plugin imports to linker",
    )?;
    Ok(linker)
}

/// The tool linker for one combination of granted optional imports, built on
/// first use and shared after that. The combinations are the grant flags in
/// [`crate::component::OptionalImports`], so the cache is bounded by them.
fn tool_linker(imports: crate::component::OptionalImports) -> Result<Arc<Linker<PluginState>>> {
    type Linkers = std::sync::Mutex<
        std::collections::HashMap<crate::component::OptionalImports, Arc<Linker<PluginState>>>,
    >;
    static LINKERS: OnceLock<Linkers> = OnceLock::new();
    let mut linkers = LINKERS
        .get_or_init(Linkers::default)
        .lock()
        // The map holds finished linkers only; a panic elsewhere cannot leave
        // one half-built, so a poisoned lock is still sound to read.
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(linker) = linkers.get(&imports) {
        return Ok(Arc::clone(linker));
    }
    let linker = Arc::new(base_linker(imports)?);
    linkers.insert(imports, Arc::clone(&linker));
    Ok(linker)
}

/// Compile and instantiate a tool plugin under one host-issued scope.
///
/// The scope decides whether the store carries an outbound-HTTP context and
/// whether the linker exposes `wasi:http`; deriving both from the same scope
/// prevents authority from drifting between instantiation and execution. The
/// required service bundle resolves canonical live config for that same scope.
pub async fn create_plugin(
    component: &AdmittedComponent,
    scope: &PluginInstanceScope,
    services: &PluginHostServices,
    limits: crate::component::PluginLimits,
) -> Result<Plugin> {
    create_plugin_with_egress(component, scope, services, limits, None).await
}

/// [`create_plugin`], plus the host-owned egress authority for this instance.
///
/// `egress: None` is deny-by-default: the store still links `wasi:http` when the
/// scope grants `HttpClient`, but every outbound request is refused. The service
/// resolves policy per request rather than snapshotting it, so an operator's
/// edit applies to the next dial.
pub async fn create_plugin_with_egress(
    component: &AdmittedComponent,
    scope: &PluginInstanceScope,
    services: &PluginHostServices,
    limits: crate::component::PluginLimits,
    egress: Option<crate::egress::EgressHostService>,
) -> Result<Plugin> {
    create_plugin_with_egress_and_caller(component, scope, services, limits, egress, None).await
}

/// [`create_plugin_with_egress`], plus the host-owned caller alias for this
/// store.
///
/// The alias is the identity the tool's `dispatch` import reports as the agent
/// whose turn is running it. It is threaded from the host rather than read from
/// the guest's arguments, because a plugin that could name its own caller could
/// attribute a wake to an agent that never asked for it.
///
/// `caller_alias: None` is the case of a host path with no agent turn behind
/// it: the metadata probe at registration, and any load-time verification.
/// Those stores dispatch no wake, so the absence is a fact, not a gap.
pub async fn create_plugin_with_egress_and_caller(
    component: &AdmittedComponent,
    scope: &PluginInstanceScope,
    services: &PluginHostServices,
    limits: crate::component::PluginLimits,
    egress: Option<crate::egress::EgressHostService>,
    caller_alias: Option<String>,
) -> Result<Plugin> {
    scope.require_capability(PluginCapability::Tool)?;
    let component = load_component(component)?;
    let mut store = crate::component::new_store(
        PluginStoreSpec::new(scope.clone(), services.clone(), limits)
            .with_granted_http()
            .with_egress_policy(egress)
            .with_caller_alias(caller_alias),
    );
    let imports = crate::component::OptionalImports::for_store(store.data());
    let linker = tool_linker(imports)?;
    crate::component::ensure_imports_coherent(&store, imports)?;
    let bindings = call_store!(store, async move |store: &mut Store<PluginState>| {
        wt_instantiate(
            ToolPlugin::instantiate_async(store, &component, &linker).await,
            "failed to instantiate tool plugin",
        )
    })?;
    Ok(Plugin {
        state: Arc::new(Mutex::new(Some((store, bindings)))),
    })
}

/// Read the exported tool's metadata.
pub async fn call_tool_metadata(plugin: &mut Plugin) -> Result<ToolMetadata> {
    let name = call_plugin!(
        plugin,
        "tool.name failed",
        async move |store: &mut Store<PluginState>, bindings: &mut ToolPlugin| {
            bindings.zeroclaw_plugin_tool().call_name(store).await
        }
    )?;
    let description = call_plugin!(
        plugin,
        "tool.description failed",
        async move |store: &mut Store<PluginState>, bindings: &mut ToolPlugin| {
            bindings
                .zeroclaw_plugin_tool()
                .call_description(store)
                .await
        }
    )?;
    let schema_json = call_plugin!(
        plugin,
        "tool.parameters-schema failed",
        async move |store: &mut Store<PluginState>, bindings: &mut ToolPlugin| {
            bindings
                .zeroclaw_plugin_tool()
                .call_parameters_schema(store)
                .await
        }
    )?;
    let parameters_schema =
        serde_json::from_str(&schema_json).context("tool parameters-schema is not valid JSON")?;
    Ok(ToolMetadata {
        name,
        description,
        parameters_schema,
    })
}

/// Invoke the exported tool's `execute` with host-reserved arguments.
pub async fn call_execute(plugin: &mut Plugin, args_json: &[u8]) -> Result<ToolResult> {
    call_tool_execute!(
        plugin,
        "tool.execute trapped",
        async move |store: &mut Store<PluginState>, bindings: &mut ToolPlugin| {
            // Config resolves inside the call's frame. A failure there is the
            // host's, not Wasmtime's, so it rides inside `Ok` with its own text.
            let input = match store
                .data_mut()
                .public_config()
                .map_err(anyhow::Error::from)
                .and_then(|config| {
                    let state = store.data();
                    let caller_alias = if state.permission_enabled(PluginPermission::CallerIdentity)
                    {
                        state.caller_alias()
                    } else {
                        None
                    };
                    inject_host_args(args_json, &config, caller_alias)
                }) {
                Ok(input) => input,
                Err(error) => return Ok(Err(error)),
            };
            bindings
                .zeroclaw_plugin_tool()
                .call_execute(store, &input)
                .await
                .map(|result| {
                    result.map_err(|e| {
                        anyhow::Error::msg(format!("plugin execute returned error: {e}"))
                    })
                })
        }
    )?
    .map(into_tool_result)
}

fn into_tool_result(result: WitToolResult) -> ToolResult {
    ToolResult {
        success: result.success,
        output: result.output.into(),
        error: result.error,
    }
}

/// Remove reserved fields even when the host has no value to inject.
fn inject_host_args(
    args_json: &[u8],
    config: &serde_json::Value,
    caller_alias: Option<&str>,
) -> Result<String> {
    let mut args: serde_json::Value =
        serde_json::from_slice(args_json).context("plugin args are not valid JSON")?;
    let obj = args
        .as_object_mut()
        .context("plugin args must be a JSON object")?;
    obj.remove("__config");
    if config.as_object().is_some_and(|config| !config.is_empty()) {
        obj.insert("__config".to_string(), config.clone());
    }
    obj.remove("__agent");
    if let Some(alias) = caller_alias {
        obj.insert(
            "__agent".to_string(),
            serde_json::Value::String(alias.to_owned()),
        );
    }
    serde_json::to_string(&args).context("failed to serialize plugin input")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_host_args_adds_public_config_key() {
        let config = serde_json::json!({"region": "west"});
        let out = inject_host_args(br#"{"prompt":"a sunset"}"#, &config, None).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["prompt"], "a sunset");
        assert_eq!(v["__config"]["region"], "west");
    }

    #[test]
    fn inject_host_args_empty_leaves_args_untouched() {
        let out = inject_host_args(br#"{"prompt":"x"}"#, &serde_json::json!({}), None).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v.get("__config").is_none());
    }

    #[test]
    fn inject_host_args_rejects_non_object_args() {
        let config = serde_json::json!({"k": "v"});
        assert!(inject_host_args(br#"[1,2,3]"#, &config, None).is_err());
    }

    #[test]
    fn inject_host_args_strips_caller_supplied_config_when_section_empty() {
        let out = inject_host_args(
            br#"{"prompt":"x","__config":{"region":"forged"}}"#,
            &serde_json::json!({}),
            None,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v.get("__config").is_none());
        assert_eq!(v["prompt"], "x");
    }

    #[test]
    fn inject_host_args_overrides_caller_supplied_config_when_section_present() {
        let config = serde_json::json!({"region": "real"});
        let out = inject_host_args(
            br#"{"prompt":"x","__config":{"region":"forged"}}"#,
            &config,
            None,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["__config"]["region"], "real");
    }

    #[test]
    fn inject_host_args_preserves_typed_values() {
        let config = serde_json::json!({
            "enabled": true,
            "limit": 5,
            "labels": ["one", "two"],
            "nested": {"ratio": 1.5}
        });
        let out = inject_host_args(br#"{"prompt":"x"}"#, &config, None).unwrap();
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();

        assert_eq!(value["__config"], config);
    }

    #[tokio::test]
    async fn create_plugin_rejects_a_scope_for_another_capability() {
        let scope = crate::instance::test_scope(PluginCapability::Channel, "main", []);
        let component = AdmittedComponent::test_component(b"not-a-component");
        let result = create_plugin(
            &component,
            &scope,
            &crate::services::test_host_services(),
            crate::component::test_limits(0),
        )
        .await;

        let error = result.err().expect("capability mismatch must fail");
        assert!(format!("{error:#}").contains("capability"));
    }
}
