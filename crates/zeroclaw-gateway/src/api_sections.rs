//! Curated config-section endpoints. Used by the `/config` page in the
//! web dashboard to navigate the schema by curated section rather than
//! raw prop paths. OpenAPI is authoritative for the exact route set.

use axum::{
    Json,
    extract::{Query, State},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use zeroclaw_api::grants::Verb;
use zeroclaw_config::api_error::{ConfigApiCode, ConfigApiError};
use zeroclaw_config::schema::Config;
use zeroclaw_runtime::quickstart::{self, FieldDescriptor, FieldSection};
use zeroclaw_runtime::rpc::types::{
    CatalogModelProvider, CatalogModelsResult, CatalogResponse, ConfigSectionEntry,
    ConfigSectionsResult, ConfigStatusResult, PickerItem, PickerResponse, SelectItemResponse,
};

use super::AppState;
use super::api_config::{config_commit_admission_error, persist_and_swap, try_compute_drift};
use super::principal_gate::{RequestPrincipal, authorize_whole_config_write};

/// `GET /api/config/catalog` — list every model provider the CLI wizard knows
/// about. The dashboard shows these in the "+ Add model provider" picker so
/// CLI / web stay in sync.
pub async fn handle_catalog(State(state): State<AppState>) -> Response {
    let _ = state;

    let model_providers: Vec<CatalogModelProvider> = zeroclaw_providers::list_model_providers()
        .into_iter()
        .map(|p| CatalogModelProvider {
            name: p.name.to_string(),
            display_name: p.display_name.to_string(),
            local: p.local,
        })
        .collect();

    axum::Json(CatalogResponse { model_providers }).into_response()
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ModelsQuery {
    /// ModelProvider name (canonical, from CatalogModelProvider.name).
    /// `provider` alias matches the query-string name the web dashboard uses.
    #[serde(alias = "provider")]
    pub model_provider: String,
    /// Optional typed-provider alias selected by the configuration form.
    pub alias: Option<String>,
}

impl ModelsQuery {
    /// The dotted `<family>.<alias>` reference is the canonical source for
    /// catalog resolution (endpoint, credential, headers) for every provider
    /// family, not just `hailo_ollama` — `model_catalog_with_config_result`
    /// resolves any configured alias generically via `find_by_name`. Reducing
    /// non-Hailo families to the bare family name here silently prevented
    /// their configured alias (custom endpoints, header-only auth, etc.) from
    /// ever reaching that exact-profile catalog path through the dashboard.
    fn catalog_provider_ref(&self) -> String {
        match self.alias.as_deref() {
            Some(alias) if !alias.trim().is_empty() => {
                format!("{}.{}", self.model_provider, alias.trim())
            }
            _ => self.model_provider.clone(),
        }
    }
}

pub async fn handle_catalog_models(
    State(state): State<AppState>,
    Query(q): Query<ModelsQuery>,
) -> Response {
    let config = state.config.read().clone();
    catalog_models(&config, q, None).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DraftModelsRequest {
    model_provider: String,
    alias: Option<String>,
    uri: String,
}

pub(crate) fn supports_draft_catalog_uri(provider: &str, fields: &[FieldDescriptor]) -> bool {
    // Draft discovery is an outbound operation. Limit it to the documented
    // custom and OpenAI-compatible local-server slots with a URI field.
    matches!(
        provider,
        "custom" | "lmstudio" | "llamacpp" | "sglang" | "vllm" | "osaurus" | "litellm"
    ) && fields.iter().any(|field| field.key == "uri")
}

/// Preview the operator's unsaved URI under the same authority as Quickstart
/// apply. The existing read endpoint only takes a provider reference.
pub(crate) async fn handle_draft_catalog_models(
    State(state): State<AppState>,
    principal: RequestPrincipal,
    Json(request): Json<DraftModelsRequest>,
) -> Response {
    let config = {
        let commit = match state.begin_config_commit().await {
            Ok(commit) => commit,
            Err(error) => return error_response(config_commit_admission_error(error)),
        };
        if let Err(denied) =
            authorize_whole_config_write(&principal, &[Verb::Create, Verb::Update], &commit)
        {
            return denied.into_response();
        }
        commit.current_config()
    };
    let query = ModelsQuery {
        model_provider: request.model_provider,
        alias: request.alias,
    };
    catalog_models(&config, query, Some(&request.uri)).await
}

async fn catalog_models(config: &Config, query: ModelsQuery, draft_uri: Option<&str>) -> Response {
    let catalog_provider_ref = query.catalog_provider_ref();
    let result = if let Some(uri) = draft_uri
        && !config.is_configured_model_ref(&catalog_provider_ref)
    {
        let fields = quickstart::field_shape(FieldSection::ModelProvider, &query.model_provider);
        if !supports_draft_catalog_uri(&query.model_provider, &fields) {
            return error_response(ConfigApiError::new(
                ConfigApiCode::ValidationFailed,
                "This provider does not support model discovery from an unsaved URI",
            ));
        }
        quickstart::model_catalog_for_draft_uri(&query.model_provider, uri).await
    } else {
        quickstart::model_catalog_with_config_result(Some(config), &catalog_provider_ref).await
    };
    let (models, pricing, live) = match result {
        Ok(catalog) => catalog,
        Err(error) => {
            return error_response(ConfigApiError::new(
                ConfigApiCode::ValidationFailed,
                error.to_string(),
            ));
        }
    };
    axum::Json(CatalogModelsResult {
        local: quickstart::model_reference_is_local(config, &catalog_provider_ref),
        model_provider: query.model_provider,
        models,
        pricing,
        live,
    })
    .into_response()
}

fn error_response(err: ConfigApiError) -> Response {
    let status = axum::http::StatusCode::from_u16(err.code.http_status())
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    (status, axum::Json(err)).into_response()
}

// ── Section + picker (mirrors the TUI flow) ──────────────────────────

#[must_use]
pub fn derive_section_status(cfg: &zeroclaw_config::schema::Config) -> ConfigStatusResult {
    #[cfg(test)]
    let admitted_cfg;
    #[cfg(test)]
    let cfg = {
        admitted_cfg = zeroclaw_config::migration::admit_test_input(cfg);
        &admitted_cfg
    };
    let missing = quickstart_missing_requirements(cfg);
    let ready = missing.is_empty();
    let has_partial_state = !cfg.onboard_state.completed_sections.is_empty()
        || cfg
            .provider_registry()
            .is_ok_and(|registry| !registry.models.is_empty())
        || !cfg.providers.connections.is_empty()
        || !cfg.providers.model_presets.is_empty()
        || !cfg.risk_profiles.is_empty()
        || !cfg.runtime_profiles.is_empty()
        || !cfg.agents.is_empty();
    let reason = if ready {
        "has_dispatchable_agent"
    } else if has_partial_state {
        "incomplete_agent"
    } else {
        "fresh_install"
    };
    ConfigStatusResult {
        application: None,
        needs_quickstart: !ready,
        reason: reason.to_string(),
        has_partial_state,
        missing,
    }
}

fn quickstart_missing_requirements(cfg: &zeroclaw_config::schema::Config) -> Vec<String> {
    let mut missing = Vec::new();
    if !cfg.provider_registry().is_ok_and(|registry| {
        registry
            .models
            .values()
            .any(|model| model.capability() == zeroclaw_api::capability::Capability::Chat)
    }) {
        missing.push("Add a model provider.".to_string());
    }
    if cfg.agents.is_empty() {
        missing.push("Create an agent.".to_string());
        return missing;
    }

    let mut agent_aliases: Vec<&String> = cfg.agents.keys().collect();
    agent_aliases.sort();
    let mut has_dispatchable_agent = false;
    for alias in agent_aliases {
        let agent_missing = quickstart_agent_missing_requirements(cfg, alias, &cfg.agents[alias]);
        if agent_missing.is_empty() {
            has_dispatchable_agent = true;
            break;
        }
        missing.extend(agent_missing);
    }
    if has_dispatchable_agent {
        missing.clear();
    }
    missing
}

fn quickstart_agent_missing_requirements(
    cfg: &zeroclaw_config::schema::Config,
    alias: &str,
    agent: &zeroclaw_config::schema::AliasedAgentConfig,
) -> Vec<String> {
    let mut missing = Vec::new();
    if !agent.enabled {
        missing.push(format!("Enable agent `{alias}`."));
    }

    let model_ref = agent.model_provider.trim();
    if model_ref.is_empty() {
        missing.push(format!("Set a model provider for agent `{alias}`."));
    } else if cfg.is_canonical_model_ref(model_ref) {
        if cfg.resolve_model_id(model_ref).is_none() {
            missing.push(format!("Choose a model for model provider `{model_ref}`."));
        } else if !zeroclaw_providers::model::selection_auth_ready(cfg, model_ref).unwrap_or(false)
        {
            missing.push(format!(
                "Set credential/auth for model provider `{model_ref}`."
            ));
        }
    } else {
        missing.push(format!(
            "Fix agent `{alias}` model provider `{model_ref}`; it does not resolve to a configured provider."
        ));
    }

    let risk_ref = agent.risk_profile.trim();
    if risk_ref.is_empty() {
        missing.push(format!("Set a risk profile for agent `{alias}`."));
    } else if !cfg.risk_profiles.contains_key(risk_ref) {
        missing.push(format!(
            "Fix agent `{alias}` risk profile `{risk_ref}`; it does not resolve to a configured profile."
        ));
    }

    let runtime_ref = agent.runtime_profile.trim();
    if runtime_ref.is_empty() {
        missing.push(format!("Set a runtime profile for agent `{alias}`."));
    } else if !cfg.runtime_profiles.contains_key(runtime_ref) {
        missing.push(format!(
            "Fix agent `{alias}` runtime profile `{runtime_ref}`; it does not resolve to a configured profile."
        ));
    }

    missing
}

pub async fn handle_section_status(State(state): State<AppState>) -> Response {
    let cfg = state.config.read().clone();
    axum::Json(derive_section_status(&cfg)).into_response()
}

/// All alias-reference choices an agent form needs, in one round-trip.
/// Channels and model model_providers are returned in dotted form
/// (`telegram.default`, `anthropic.work`); the bundle/profile/namespace
/// lists are bare HashMap keys.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct AgentOptionsResponse {
    pub channels: Vec<String>,
    /// Distinct channel types with at least one configured alias —
    /// `["discord", "telegram"]`. Source for peer-group channel picker.
    pub channel_types: Vec<String>,
    pub model_providers: Vec<String>,
    pub risk_profiles: Vec<String>,
    pub runtime_profiles: Vec<String>,
    pub skill_bundles: Vec<String>,
    pub knowledge_bundles: Vec<String>,
    pub mcp_bundles: Vec<String>,
    pub agents: Vec<String>,
}

pub fn build_agent_options(cfg: &zeroclaw_config::schema::Config) -> AgentOptionsResponse {
    use zeroclaw_config::traits::AliasSource;

    let channels = cfg.resolve_alias_source(AliasSource::Channels);
    let mut channel_types: Vec<String> = channels
        .iter()
        .filter_map(|d| d.split_once('.').map(|(t, _)| t.to_string()))
        .collect();
    channel_types.sort();
    channel_types.dedup();

    AgentOptionsResponse {
        channels,
        channel_types,
        model_providers: cfg.resolve_alias_source(AliasSource::ModelProviders),
        risk_profiles: cfg.resolve_alias_source(AliasSource::RiskProfiles),
        runtime_profiles: cfg.resolve_alias_source(AliasSource::RuntimeProfiles),
        skill_bundles: cfg.resolve_alias_source(AliasSource::SkillBundles),
        knowledge_bundles: cfg.resolve_alias_source(AliasSource::KnowledgeBundles),
        mcp_bundles: cfg.resolve_alias_source(AliasSource::McpBundles),
        agents: cfg.resolve_alias_source(AliasSource::Agents),
    }
}

/// `GET /api/config/agent-options` — every alias-reference list the
/// agent form needs, derived from the live config. Mirrors the lists the
/// TUI computes locally for its alias pickers.
pub async fn handle_agent_options(State(state): State<AppState>) -> Response {
    let cfg = state.config.read().clone();
    axum::Json(build_agent_options(&cfg)).into_response()
}

pub async fn handle_sections(State(state): State<AppState>) -> Response {
    let cfg = state.config.read().clone();
    let completed: std::collections::HashSet<String> = cfg
        .onboard_state
        .completed_sections
        .iter()
        .cloned()
        .collect();

    // First segment of every reachable prop path. BTreeSet for stable
    // alphabetical order and dedup.
    let mut roots: std::collections::BTreeSet<String> = cfg
        .prop_fields()
        .iter()
        .filter_map(|f| f.name.split('.').next().map(str::to_string))
        .collect();

    // System / housekeeping fields the user never edits via the dashboard.
    for hidden in HIDDEN_TOP_LEVEL {
        roots.remove(*hidden);
    }

    // Ensure map-keyed sections surface as sidebar entries even when their
    // HashMap is empty (prop_fields() only yields paths for populated
    // entries). First segments only — the prefix-dedup pass below drops
    // bare parent segments when a multi-segment child is present.
    for map in zeroclaw_config::schema::Config::map_key_sections() {
        if let Some(root) = map.path.split('.').next() {
            roots.insert(root.to_string());
        }
    }

    // Synthetic curated sections — keys that aren't fields on Config
    // but are part of the wizard flow (personality lives as markdown
    // files, not TOML). Inject so the canonical-order sort places them
    // correctly and frontends don't need to know which ones to splice.
    for s in zeroclaw_config::sections::QUICKSTART_SECTIONS {
        roots.insert(s.as_str().to_string());
    }
    zeroclaw_runtime::rpc::types::project_provider_editor_sections(&mut roots);

    // Drop bare parent-segment entries when a dotted child is present
    // — `providers` is phantom once `providers.models` etc. are listed.
    let prefixes_with_children: std::collections::HashSet<String> = roots
        .iter()
        .filter_map(|k| k.split_once('.').map(|(parent, _)| parent.to_string()))
        .collect();
    roots.retain(|k| k.contains('.') || !prefixes_with_children.contains(k));

    roots.retain(|k| !k.starts_with("cost.rates"));

    let mut ordered: Vec<String> = roots.into_iter().collect();
    ordered.sort_by(|a, b| {
        match (
            zeroclaw_runtime::rpc::types::config_editor_section_index(a),
            zeroclaw_runtime::rpc::types::config_editor_section_index(b),
        ) {
            (Some(ai), Some(bi)) => ai.cmp(&bi),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b),
        }
    });

    let sections: Vec<ConfigSectionEntry> = ordered
        .into_iter()
        .map(|key| {
            if key == "providers.registry" {
                return zeroclaw_runtime::rpc::types::provider_registry_section(&cfg);
            }
            if let Some(category) =
                zeroclaw_config::schema::cost_category_for_provider_section(&key)
            {
                return zeroclaw_runtime::rpc::types::provider_cost_section(&key, category);
            }
            let wizard = zeroclaw_config::sections::Section::from_key(&key);
            let group = zeroclaw_config::sections::section_group_for_key(&key);
            ConfigSectionEntry {
                completed: completed.contains(&key),
                ready: section_ready(&cfg, &key, completed.contains(&key)),
                label: zeroclaw_config::sections::humanize_section_key(&key),
                help: section_help(&key).to_string(),
                has_picker: wizard.is_some_and(zeroclaw_config::sections::Section::has_picker),
                group: group.label().to_string(),
                group_key: group.key().to_string(),
                is_quickstart: wizard.is_some(),
                shape: wizard.map(zeroclaw_config::sections::Section::shape),
                cost_category: zeroclaw_config::schema::cost_category_for_provider_section(&key)
                    .unwrap_or_default()
                    .to_string(),
                key,
            }
        })
        .collect();

    axum::Json(ConfigSectionsResult { sections }).into_response()
}

fn section_ready(cfg: &zeroclaw_config::schema::Config, key: &str, completed_marker: bool) -> bool {
    use zeroclaw_config::sections::Section;
    match Section::from_key(key) {
        Some(Section::ModelProviders) => any_usable_model_provider(cfg),
        Some(Section::RiskProfiles) => !cfg.risk_profiles.is_empty(),
        Some(Section::RuntimeProfiles) => !cfg.runtime_profiles.is_empty(),
        Some(Section::Storage) => cfg
            .prop_fields()
            .iter()
            .any(|field| field.name.starts_with("storage.")),
        Some(Section::Memory) => completed_marker,
        Some(Section::Agents) => cfg.agents.iter().any(|(alias, agent)| {
            quickstart_agent_missing_requirements(cfg, alias, agent).is_empty()
        }),
        _ => completed_marker,
    }
}

/// Top-level fields that exist on `Config` but are never user-editable
/// from the dashboard (schema bookkeeping, resolved at runtime).
const HIDDEN_TOP_LEVEL: &[&str] = &[
    "schema_version",
    "onboard_state",
    "onboard-state",
    "config_path",
    "workspace_dir",
    "env_overridden_paths",
    "pre_override_snapshots",
];

/// Help text for a section. Delegates to `zeroclaw_config::sections::section_help`
/// so gateway, CLI, and TUI all read from one source — wizard variants
/// pull from `Section::help`, everything else from the matching
/// `#[nested]` field's `///` docstring on the `Config` struct.
fn section_help(key: &str) -> &'static str {
    zeroclaw_config::sections::section_help(key)
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct SectionPath {
    pub section: String,
}

pub async fn handle_section_picker(
    State(state): State<AppState>,
    axum::extract::Path(SectionPath { section }): axum::extract::Path<SectionPath>,
) -> Response {
    let cfg = state.config.read().clone();

    use zeroclaw_config::sections::Section;
    let Some(section_enum) = Section::from_key(&section) else {
        return error_response(
            ConfigApiError::new(
                ConfigApiCode::PathNotFound,
                format!(
                    "section `{section}` has no picker; render its fields \
                     via GET /api/config/list?prefix={section}"
                ),
            )
            .with_path(section.as_str()),
        );
    };
    let help = section_help(section_enum.as_str()).to_string();
    let items = match picker_items_for(section_enum, &cfg) {
        PickerDispatch::Items(items) => items,
        PickerDispatch::DirectForm => {
            return error_response(
                ConfigApiError::new(
                    ConfigApiCode::PathNotFound,
                    format!(
                        "section `{section_enum}` is a direct-form section with no picker; \
                         render fields via GET /api/config/list?prefix={section_enum}"
                    ),
                )
                .with_path(section_enum.as_str()),
            );
        }
    };

    axum::Json(PickerResponse {
        section,
        items,
        help,
    })
    .into_response()
}

enum PickerDispatch {
    Items(Vec<PickerItem>),
    DirectForm,
}

/// Per-section picker dispatch. Exhaustive over [`Section`] so adding a
/// variant fails to compile until it gets a routing arm. The DRY
/// version of what the dashboard's per-section view boils down to.
fn picker_items_for(
    section: zeroclaw_config::sections::Section,
    cfg: &zeroclaw_config::schema::Config,
) -> PickerDispatch {
    use zeroclaw_config::sections::Section;
    match section {
        Section::ModelProviders => PickerDispatch::Items(providers_picker(cfg)),
        Section::TtsProviders | Section::TranscriptionProviders | Section::DecisionModels => {
            let capability = if matches!(section, Section::TtsProviders) {
                zeroclaw_api::capability::Capability::Tts
            } else if matches!(section, Section::DecisionModels) {
                zeroclaw_api::capability::Capability::Decision
            } else {
                zeroclaw_api::capability::Capability::Asr
            };
            let items = rate_provider_picker(cfg, capability);
            PickerDispatch::Items(items)
        }
        Section::Memory => PickerDispatch::Items(memory_picker(cfg)),
        Section::Channels => PickerDispatch::Items(schema_walk_picker(cfg, "channels")),
        Section::Tunnel => PickerDispatch::Items(tunnel_provider_picker(cfg)),
        Section::Agents => PickerDispatch::Items(agents_picker(cfg)),
        // Storage is two-tier (`storage.<kind>.<alias>`) — same shape
        // and walker as channels and the typed-provider families.
        Section::Storage => PickerDispatch::Items(storage_picker(cfg)),
        // OneTierAliasMap explorer sections: pick a key from the live
        // HashMap. Generic walker covers every section whose schema is
        // `<section>.<alias>` (operator-named keys, no closed kind set).
        Section::PeerGroups
        | Section::Cron
        | Section::McpServers
        | Section::McpBundles
        | Section::KnowledgeBundles
        | Section::SkillBundles
        | Section::RiskProfiles
        | Section::RuntimeProfiles
        | Section::ModelRoutes
        | Section::EmbeddingRoutes => {
            PickerDispatch::Items(one_tier_alias_map_picker(cfg, section.as_str()))
        }
        Section::Hardware
        | Section::Mcp
        | Section::Skills
        | Section::SessionPromptApproval
        | Section::QuickstartState => PickerDispatch::DirectForm,
    }
}

/// Rate sheets are keyed by provider family, while canonical voice/model
/// entries are keyed by opaque model references. Keep the category picker on
/// the family side so `providers.tts/<family>` and
/// `providers.transcription/<family>` resolve the right cost map.
fn rate_provider_picker(
    cfg: &zeroclaw_config::schema::Config,
    capability: zeroclaw_api::capability::Capability,
) -> Vec<PickerItem> {
    let mut families = std::collections::BTreeSet::new();
    if let Ok(registry) = cfg.provider_registry() {
        for model in registry.models.values() {
            if model.capability() != capability {
                continue;
            }
            if let Some(connection) = registry.connections.get(model.provider()) {
                // OpenAI-compatible transports share the custom rate family;
                // the wire protocol does not change pricing semantics.
                let family = connection.kind();
                families.insert(rate_provider_family(family));
            }
        }
    }
    families
        .into_iter()
        .map(|family| PickerItem {
            key: family.clone(),
            label: family,
            description: Some("Configured provider family".to_owned()),
            badge: Some("configured".to_owned()),
        })
        .collect()
}

fn providers_picker(cfg: &zeroclaw_config::schema::Config) -> Vec<PickerItem> {
    zeroclaw_providers::list_model_providers()
        .into_iter()
        .map(|p| PickerItem {
            key: rate_provider_family(p.name),
            label: p.display_name.to_string(),
            description: if p.local {
                Some("Local — no API key required".to_string())
            } else {
                None
            },
            badge: provider_type_badge(cfg, p.name, p.local),
        })
        .collect()
}

fn rate_provider_family(kind: &str) -> String {
    zeroclaw_config::providers::rate_provider_family(kind).to_owned()
}

fn any_usable_model_provider(cfg: &zeroclaw_config::schema::Config) -> bool {
    cfg.provider_registry().is_ok_and(|registry| {
        registry
            .models
            .values()
            .any(|model| canonical_chat_model_usable(model, &registry))
    })
}

fn canonical_chat_model_usable(
    model: &zeroclaw_config::provider_registry::ModelDefinition,
    registry: &zeroclaw_config::provider_registry::ProviderRegistry,
) -> bool {
    use zeroclaw_api::capability::Capability;
    model.capability() == Capability::Chat
        && model
            .upstream_model()
            .is_some_and(|value| !value.trim().is_empty())
        && registry
            .connections
            .get(model.provider())
            .is_some_and(|connection| {
                connection.supports(Capability::Chat)
                    && (connection.has_secrets()
                        || connection.uses_openai_codex_auth()
                        || zeroclaw_runtime::quickstart::model_provider_is_local(connection.kind()))
            })
}

fn provider_type_badge(
    cfg: &zeroclaw_config::schema::Config,
    family: &str,
    local: bool,
) -> Option<String> {
    let _ = local;
    let registry = cfg.provider_registry().ok()?;
    let models: Vec<_> = registry
        .models
        .values()
        .filter(|model| {
            model.capability() == zeroclaw_api::capability::Capability::Chat
                && registry
                    .connections
                    .get(model.provider())
                    .is_some_and(|connection| connection.kind() == family)
        })
        .collect();
    if models
        .iter()
        .any(|model| canonical_chat_model_usable(model, &registry))
    {
        Some("configured".to_owned())
    } else if models.is_empty() {
        None
    } else {
        Some("needs setup".to_owned())
    }
}

fn storage_picker(cfg: &zeroclaw_config::schema::Config) -> Vec<PickerItem> {
    let mut items = schema_walk_picker(cfg, "storage");
    for item in &mut items {
        item.description = storage_description(&item.key).map(str::to_string);
        if item.badge.as_deref() == Some("configured") {
            item.badge = Some("created".to_string());
        }
    }
    items.sort_by_key(|item| storage_rank(&item.key));
    items
}

fn storage_rank(key: &str) -> usize {
    match key {
        "sqlite" => 0,
        "postgres" => 1,
        "mariadb" => 2,
        "qdrant" => 3,
        "markdown" => 4,
        _ => 99,
    }
}

fn storage_description(key: &str) -> Option<&'static str> {
    match key {
        "sqlite" => Some(
            "Safe default for single-node installs: file-based, zero-config, no external service.",
        ),
        "postgres" => {
            Some("Shared or multi-instance deployments that need durable server-backed storage.")
        }
        "mariadb" => Some(
            "MariaDB/MySQL deployments: durable server-backed storage with keyword recall \
             (no vector search).",
        ),
        "qdrant" => {
            Some("Vector database backend for semantic search when you already run Qdrant.")
        }
        "markdown" => {
            Some("Human-readable files with simple local storage and no database service.")
        }
        _ => None,
    }
}

fn memory_picker(cfg: &zeroclaw_config::schema::Config) -> Vec<PickerItem> {
    let current = cfg.memory.backend.clone();
    let memory_completed = cfg
        .onboard_state
        .completed_sections
        .iter()
        .any(|section| section == "memory");
    zeroclaw_memory::selectable_memory_backends()
        .iter()
        .map(|b| PickerItem {
            key: b.key.to_string(),
            label: b.label.to_string(),
            description: None,
            badge: if b.key == current && memory_completed {
                Some("active".to_string())
            } else {
                None
            },
        })
        .collect()
}

fn schema_walk_picker(cfg: &zeroclaw_config::schema::Config, section: &str) -> Vec<PickerItem> {
    let prefix_with_dot = format!("{section}.");

    // Configured: any alias present on this type (has at least one entry in its HashMap).
    let configured: std::collections::BTreeSet<String> = cfg
        .prop_fields()
        .iter()
        .filter_map(|f| f.name.strip_prefix(&prefix_with_dot))
        .filter_map(|suffix| suffix.split_once('.').map(|(head, _)| head.to_string()))
        .collect();

    // All known channel/section types from schema metadata — statically known,
    // no HashMap entries needed.
    let all: std::collections::BTreeSet<String> =
        zeroclaw_config::schema::Config::map_key_sections()
            .into_iter()
            .filter_map(|s| {
                s.path
                    .strip_prefix(&prefix_with_dot)
                    .filter(|rest| !rest.contains('.'))
                    .map(String::from)
            })
            .collect();

    all.into_iter()
        .map(|name| {
            // Channel configs no longer carry an `enabled` field; a channel is
            // active when an enabled agent references it. Badge = "configured" when
            // at least one alias exists, absent otherwise.
            let badge = if configured.contains(&name) {
                Some("configured".to_string())
            } else {
                None
            };
            PickerItem {
                key: name.clone(),
                label: name.clone(),
                description: None,
                badge,
            }
        })
        .collect()
}

fn one_tier_alias_map_picker(
    cfg: &zeroclaw_config::schema::Config,
    section: &str,
) -> Vec<PickerItem> {
    let prefix_with_dot = format!("{section}.");
    let mut keys: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for field in cfg.prop_fields() {
        let Some(suffix) = field.name.strip_prefix(&prefix_with_dot) else {
            continue;
        };
        let head = suffix.split_once('.').map_or(suffix, |(h, _)| h);
        if head.is_empty() {
            continue;
        }
        keys.insert(head.to_string());
    }
    keys.into_iter()
        .map(|key| PickerItem {
            key: key.clone(),
            label: key,
            description: None,
            badge: Some("configured".to_string()),
        })
        .collect()
}

/// Agents picker: walks `cfg.agents` and returns each alias with an activity badge.
/// `active` = agent exists and `enabled = true`; `configured` = exists but disabled.
fn agents_picker(cfg: &zeroclaw_config::schema::Config) -> Vec<PickerItem> {
    let mut items: Vec<PickerItem> = cfg
        .agents
        .iter()
        .map(|(alias, agent)| PickerItem {
            key: alias.clone(),
            label: alias.clone(),
            description: None,
            badge: if agent.enabled {
                Some("active".to_string())
            } else {
                Some("configured".to_string())
            },
        })
        .collect();
    items.sort_by(|a, b| a.key.cmp(&b.key));
    items
}

fn apply_first_run_agent_defaults(cfg: &mut zeroclaw_config::schema::Config, alias: &str) {
    #[cfg(test)]
    zeroclaw_config::migration::normalize_test_input(cfg);
    let model_provider = cfg.provider_registry().ok().and_then(|registry| {
        registry
            .models
            .iter()
            .find(|(_, model)| model.capability() == zeroclaw_api::capability::Capability::Chat)
            .map(|(reference, _)| reference.to_string())
    });
    let risk_profile = first_alias(cfg.risk_profiles.keys());
    let runtime_profile = first_alias(cfg.runtime_profiles.keys());

    let Some(agent) = cfg.agents.get_mut(alias) else {
        return;
    };
    if agent.model_provider.trim().is_empty()
        && let Some(model_provider) = model_provider
    {
        agent.model_provider = model_provider.into();
    }
    if agent.risk_profile.trim().is_empty()
        && let Some(risk_profile) = risk_profile
    {
        agent.risk_profile = risk_profile.into();
    }
    if agent.runtime_profile.trim().is_empty()
        && let Some(runtime_profile) = runtime_profile
    {
        agent.runtime_profile = runtime_profile.into();
    }
}

fn mark_section_completed(cfg: &mut zeroclaw_config::schema::Config, section: &str) -> bool {
    if cfg
        .onboard_state
        .completed_sections
        .iter()
        .any(|completed| completed == section)
    {
        return false;
    }
    cfg.onboard_state
        .completed_sections
        .push(section.to_string());
    cfg.mark_dirty("onboard_state.completed_sections");
    true
}

fn first_alias<'a>(aliases: impl Iterator<Item = &'a String>) -> Option<String> {
    let mut aliases: Vec<&String> = aliases.collect();
    aliases.sort();
    aliases.first().map(|alias| (*alias).clone())
}

fn tunnel_provider_picker(cfg: &zeroclaw_config::schema::Config) -> Vec<PickerItem> {
    // The canonical prop name uses an underscore (`tunnel_provider`); the
    // hyphenated form is unknown to get_prop and silently yields "" (no active
    // provider ever badged).
    let active = cfg.get_prop("tunnel.tunnel_provider").unwrap_or_default();
    let mut items = vec![PickerItem {
        key: "none".to_string(),
        label: "none".to_string(),
        description: Some("Localhost only — no public tunnel.".to_string()),
        badge: if active == "none" || active.is_empty() {
            Some("active".to_string())
        } else {
            None
        },
    }];
    for entry in cfg.tunnel.nested_option_entries() {
        let badge = if entry.field == active {
            Some("active".to_string())
        } else if entry.present {
            Some("configured".to_string())
        } else {
            None
        };
        items.push(PickerItem {
            key: entry.field.to_string(),
            label: entry.display_name.to_string(),
            description: if entry.description.is_empty() {
                None
            } else {
                Some(entry.description.to_string())
            },
            badge,
        });
    }
    items
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct SectionItemPath {
    pub section: String,
    pub key: String,
}

#[derive(Debug, Default, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct SectionSelectBody {
    pub alias: Option<String>,
}

pub async fn handle_section_select(
    State(state): State<AppState>,
    principal: crate::principal_gate::RequestPrincipal,
    axum::extract::Path(SectionItemPath { section, key }): axum::extract::Path<SectionItemPath>,
    body: Option<axum::extract::Json<SectionSelectBody>>,
) -> Response {
    let alias = body
        .and_then(|b| b.0.alias)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string());

    use zeroclaw_config::sections::Section;
    if matches!(Section::from_key(&section), Some(Section::Agents)) {
        let reservation = match state.agent_lifecycle.reserve_config_mutation(&key) {
            Ok(reservation) => reservation,
            Err(error) => {
                return error_response(
                    ConfigApiError::new(ConfigApiCode::ValidationFailed, error.to_string())
                        .with_path(format!("agents.{key}")),
                );
            }
        };
        // persist_and_swap retains its save. Retain admission until that save
        // and publication finish, even if the requesting handler is cancelled.
        let task = zeroclaw_runtime::live_config_authority::spawn_agent_lifecycle_job(Box::pin(
            async move {
                let _reservation = reservation;
                select_section(state, principal, section, key, alias).await
            },
        ));
        return match task.await {
            Ok(response) => response,
            Err(error) => error_response(ConfigApiError::new(
                ConfigApiCode::ValidationFailed,
                format!("Agent creation completion failed: {error}"),
            )),
        };
    }
    select_section(state, principal, section, key, alias).await
}

async fn select_section(
    state: AppState,
    principal: crate::principal_gate::RequestPrincipal,
    section: String,
    key: String,
    alias: String,
) -> Response {
    // Held through the swap at the end of this handler so a concurrent
    // config writer can't land between this read and the save below.
    let _cfg_guard = match state.begin_config_commit().await {
        Ok(commit) => commit,
        Err(e) => {
            return error_response(ConfigApiError::new(
                ConfigApiCode::ReloadFailed,
                format!("config commit refused without any change: {e}"),
            ));
        }
    };
    let mut working = _cfg_guard.current_config();

    use zeroclaw_config::sections::Section;
    let Some(section_enum) = Section::from_key(&section) else {
        return error_response(
            ConfigApiError::new(
                ConfigApiCode::PathNotFound,
                format!("no picker semantics defined for section `{section}`"),
            )
            .with_path(section.as_str()),
        );
    };

    let (fields_prefix, created) = match section_enum {
        Section::DecisionModels => {
            return error_response(
                ConfigApiError::new(
                    ConfigApiCode::ValidationFailed,
                    "configure decision models in the provider registry",
                )
                .with_path("providers.registry"),
            );
        }
        Section::ModelProviders | Section::TtsProviders | Section::TranscriptionProviders => {
            let family = section_enum.as_str();
            let canonical_exists = matches!(section_enum, Section::ModelProviders)
                && working
                    .providers
                    .models
                    .canonical_model(&format!("{key}.{alias}").as_str().into())
                    .is_some();
            let created = if canonical_exists {
                Ok(false)
            } else {
                working.create_map_key(&format!("{family}.{key}"), &alias)
            }
            .map_err(|msg| {
                error_response(
                    ConfigApiError::new(
                        ConfigApiCode::PathNotFound,
                        format!("could not select {family} `{key}` alias `{alias}`: {msg}"),
                    )
                    .with_path(format!("{family}.{key}")),
                )
            });
            let created = match created {
                Ok(c) => c,
                Err(resp) => return resp,
            };
            // Per-family typed configs derive their own default endpoint
            // URI via family traits at runtime construction time.
            (format!("{family}.{key}.{alias}"), created)
        }
        Section::Channels => {
            let created = working
                .create_map_key(&format!("channels.{key}"), &alias)
                .map_err(|msg| {
                    error_response(
                        ConfigApiError::new(
                            ConfigApiCode::PathNotFound,
                            format!("could not select channel `{key}` alias `{alias}`: {msg}"),
                        )
                        .with_path(format!("channels.{key}")),
                    )
                });
            let created = match created {
                Ok(c) => c,
                Err(resp) => return resp,
            };
            if created {
                let enabled_path = format!("channels.{key}.{alias}.enabled");
                if let Err(e) = working.set_prop_persistent(&enabled_path, "true") {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(
                                ::serde_json::json!({"path": enabled_path, "error": format!("{}", e)})
                            ),
                        "failed to default-enable newly created channel; operator must toggle manually"
                    );
                }
            }
            (format!("channels.{key}.{alias}"), created)
        }
        Section::Agents
        | Section::PeerGroups
        | Section::Cron
        | Section::McpServers
        | Section::McpBundles
        | Section::KnowledgeBundles
        | Section::SkillBundles
        | Section::RiskProfiles
        | Section::RuntimeProfiles
        | Section::ModelRoutes
        | Section::EmbeddingRoutes => {
            let section_key = section_enum.as_str();
            let created = match zeroclaw_config::alias_refs::create_map_key_checked(
                &mut working,
                section_key,
                &key,
            ) {
                Ok(c) => c,
                Err(zeroclaw_config::alias_refs::CreateError::Reserved(a)) => {
                    return error_response(
                        ConfigApiError::new(
                            ConfigApiCode::ValidationFailed,
                            format!("alias `{a}` is reserved and cannot be created"),
                        )
                        .with_path(format!("{section_key}.{key}")),
                    );
                }
                Err(zeroclaw_config::alias_refs::CreateError::Invalid(msg)) => {
                    return error_response(
                        ConfigApiError::new(
                            ConfigApiCode::PathNotFound,
                            format!("could not select {section_key} alias `{key}`: {msg}"),
                        )
                        .with_path(section_key),
                    );
                }
            };
            // Agents need a per-alias workspace dir on disk so the
            // PersonalityEditor and the runtime have somewhere to read
            // and write IDENTITY.md / SOUL.md / USER.md / etc.
            if created && matches!(section_enum, Section::Agents) {
                apply_first_run_agent_defaults(&mut working, &key);
                let workspace_dir = working.agent_workspace_dir(&key);
                if let Err(err) = tokio::fs::create_dir_all(&workspace_dir).await {
                    return error_response(
                        ConfigApiError::new(
                            ConfigApiCode::ValidationFailed,
                            format!(
                                "created agent `{key}` but failed to scaffold workspace at {}: {err}",
                                workspace_dir.display()
                            ),
                        )
                        .with_path(section_key),
                    );
                }
                if let Err(err) = zeroclaw_runtime::agent::personality::seed_default_personality(
                    &working,
                    &key,
                    &workspace_dir,
                )
                .await
                {
                    ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"agent": key, "workspace": workspace_dir.display().to_string(), "err": err.to_string()})), "agent workspace scaffolded but personality seed failed (continuing)");
                }
            }
            (format!("{section_key}.{key}"), created)
        }
        Section::Storage => {
            let created = working
                .create_map_key(&format!("storage.{key}"), &alias)
                .map_err(|msg| {
                    error_response(
                        ConfigApiError::new(
                            ConfigApiCode::PathNotFound,
                            format!("could not select storage `{key}` alias `{alias}`: {msg}"),
                        )
                        .with_path(format!("storage.{key}")),
                    )
                });
            let created = match created {
                Ok(c) => c,
                Err(resp) => return resp,
            };
            mark_section_completed(&mut working, "storage");
            (format!("storage.{key}.{alias}"), created)
        }
        Section::Memory => {
            // Set memory.backend to the picked key. Fields_prefix points at
            // `memory` so the form renders the whole memory section
            // (the active backend's specific fields show up there).
            let selection_changed = working.memory.backend != key;
            if selection_changed && let Err(e) = working.set_prop_persistent("memory.backend", &key)
            {
                return error_response(
                    ConfigApiError::new(
                        ConfigApiCode::ValidationFailed,
                        format!("could not set memory.backend = `{key}`: {e}"),
                    )
                    .with_path("memory.backend"),
                );
            }
            let completion_changed = mark_section_completed(&mut working, "memory");
            (
                "memory".to_string(),
                selection_changed || completion_changed,
            )
        }
        Section::Tunnel => {
            let selection_changed = working.tunnel.tunnel_provider != key;
            if selection_changed
                && let Err(e) = working.set_prop_persistent("tunnel.tunnel_provider", &key)
            {
                return error_response(
                    ConfigApiError::new(
                        ConfigApiCode::ValidationFailed,
                        format!("could not set tunnel.tunnel_provider = `{key}`: {e}"),
                    )
                    .with_path("tunnel.tunnel_provider"),
                );
            }
            let (prefix, defaults_changed) = if key == "none" {
                ("tunnel".to_string(), false)
            } else {
                let p = format!("tunnel.{key}");
                let initialized = working.init_defaults(Some(&p));
                (p, !initialized.is_empty())
            };
            (prefix, selection_changed || defaults_changed)
        }
        Section::Hardware
        | Section::Mcp
        | Section::Skills
        | Section::SessionPromptApproval
        | Section::QuickstartState => {
            return error_response(
                ConfigApiError::new(
                    ConfigApiCode::PathNotFound,
                    format!(
                        "section `{}` is a direct-form section with no picker; \
                         render fields via GET /api/config/list?prefix={}",
                        section_enum, section_enum
                    ),
                )
                .with_path(section_enum.as_str()),
            );
        }
    };

    if created {
        working.mark_dirty(&fields_prefix);
    }

    if working.dirty_paths.is_empty() {
        let drifted = match section_enum {
            Section::Memory | Section::Tunnel => match try_compute_drift(&working).await {
                Ok(drifted) => drifted,
                Err(error) => return error_response(error),
            },
            _ => Vec::new(),
        };
        let tunnel_prefix =
            (section_enum == Section::Tunnel && key != "none").then(|| format!("tunnel.{key}."));
        let conflict_paths: Vec<String> = drifted
            .into_iter()
            .filter(|drift| match section_enum {
                Section::Memory => drift.path == "memory.backend",
                Section::Tunnel => {
                    drift.path == "tunnel.tunnel_provider"
                        || tunnel_prefix
                            .as_deref()
                            .is_some_and(|prefix| drift.path.starts_with(prefix))
                }
                _ => false,
            })
            .map(|drift| drift.path)
            .collect();
        if !conflict_paths.is_empty() {
            return error_response(ConfigApiError::new(
                ConfigApiCode::ConfigChangedExternally,
                format!(
                    "on-disk config has drifted from in-memory state on {} path(s) required by this selection: {}. Reload the config or GET /api/config/drift to inspect first.",
                    conflict_paths.len(),
                    conflict_paths.join(", "),
                ),
            ));
        }
        return axum::Json(SelectItemResponse {
            fields_prefix,
            created,
        })
        .into_response();
    }

    // Selecting an existing item writes nothing; creating one writes the
    // new item's fields. Authorized before the save either way.
    let before = state.config.read().clone();
    let mut writes = crate::principal_gate::ConfigWriteSet::by_effect(
        &before,
        &working,
        working.dirty_paths.iter().map(String::as_str),
    );
    if created {
        writes = writes.with(fields_prefix.clone(), zeroclaw_api::grants::Verb::Create);
    }
    let authorization =
        match crate::principal_gate::authorize_config_write(&principal, writes, &_cfg_guard) {
            Ok(authorization) => authorization,
            Err(denied) => return denied.into_response(),
        };
    if let Err(e) = persist_and_swap(&state, authorization, working, _cfg_guard).await {
        return e;
    }

    axum::Json(SelectItemResponse {
        fields_prefix,
        created,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEV_CONFIG_TEMPLATE: &str = include_str!("../../../dev/config.template.toml");
    const DEV_HARNESS_TEMPLATE: &str = include_str!("../../../dev/config.harness-test.toml");

    #[test]
    fn models_query_uses_hailo_alias_for_catalog_resolution() {
        let query = ModelsQuery {
            model_provider: "hailo_ollama".to_string(),
            alias: Some("edge".to_string()),
        };
        assert_eq!(query.catalog_provider_ref(), "hailo_ollama.edge");
    }

    #[test]
    fn models_query_uses_configured_alias_for_every_provider_family() {
        // Every provider family's configured alias must reach the exact-profile
        // catalog path, not just hailo_ollama: `model_catalog_with_config_result`
        // resolves any `<family>.<alias>` dotted reference generically.
        let query = ModelsQuery {
            model_provider: "openai".to_string(),
            alias: Some("edge".to_string()),
        };
        assert_eq!(query.catalog_provider_ref(), "openai.edge");
    }

    #[test]
    fn models_query_falls_back_to_bare_family_without_an_alias() {
        let query = ModelsQuery {
            model_provider: "openai".to_string(),
            alias: None,
        };
        assert_eq!(query.catalog_provider_ref(), "openai");
    }

    fn parse_dev_template(raw: &str, name: &str) -> zeroclaw_config::schema::Config {
        toml::from_str(raw).unwrap_or_else(|err| panic!("{name} must parse as schema V3: {err}"))
    }

    fn assert_common_dev_template_contract(cfg: &zeroclaw_config::schema::Config) {
        assert_eq!(
            cfg.schema_version,
            zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
        );

        let registry = cfg.provider_registry().expect("canonical registry");
        let model = registry
            .resolve_chat(&"ollama.default".into())
            .expect("Ollama default model must exist");
        assert_eq!(model.upstream_model(), Some("llama3.2"));
        assert_eq!(
            model.selection.connection.uri(),
            Some("http://host.docker.internal:11434")
        );
        assert_eq!(model.selection.connection.api_key(), None);
        assert_eq!(
            model.options.temperature,
            Some(zeroclaw_config::provider_registry::Override::Set(0.7))
        );

        let agent = cfg.agents.get("default").expect("default agent must exist");
        assert!(agent.enabled);
        assert_eq!(agent.model_provider.as_str(), "ollama.default");
        assert_eq!(agent.risk_profile.as_str(), "default");
        assert_eq!(agent.runtime_profile.as_str(), "default");
        assert_eq!(
            cfg.agent_workspace_dir("default"),
            std::path::PathBuf::from("/zeroclaw-data/workspace")
        );

        let risk = cfg
            .risk_profiles
            .get("default")
            .expect("default risk profile must exist");
        assert_eq!(
            risk.level,
            zeroclaw_config::autonomy::AutonomyLevel::Supervised
        );
        assert!(cfg.runtime_profile_for_agent("default").is_some());

        let status = derive_section_status(cfg);
        assert!(!status.needs_quickstart, "missing: {:?}", status.missing);
        assert_eq!(status.reason, "has_dispatchable_agent");

        assert_eq!(cfg.gateway.port, 42617);
        assert_eq!(cfg.gateway.host, "[::]");
        assert!(cfg.gateway.allow_public_bind);
    }

    #[test]
    fn dev_config_template_preserves_dispatch_contract() {
        let cfg = parse_dev_template(DEV_CONFIG_TEMPLATE, "dev/config.template.toml");
        assert_common_dev_template_contract(&cfg);
        assert!(
            cfg.gateway.require_pairing,
            "dev/config.template.toml is shipped in production Alpine images and must require pairing by default"
        );

        assert_eq!(
            cfg.gateway.web_dist_dir.as_deref(),
            Some("/usr/share/zeroclawlabs/web/dist")
        );
        assert!(!cfg.cost.enabled);
        assert_eq!(cfg.cost.daily_limit_usd, 10.0);
        assert_eq!(cfg.cost.monthly_limit_usd, 100.0);
        assert_eq!(cfg.cost.warn_at_percent, 80);
        assert!(!cfg.cost.allow_override);
    }

    #[test]
    fn dev_harness_template_preserves_runtime_contract() {
        let cfg = parse_dev_template(DEV_HARNESS_TEMPLATE, "dev/config.harness-test.toml");
        assert_common_dev_template_contract(&cfg);
        assert!(!cfg.gateway.require_pairing);

        let runtime = cfg
            .runtime_profile_for_agent("default")
            .expect("harness agent must resolve its runtime profile");
        assert_eq!(runtime.max_tool_iterations, 50);
        assert_eq!(runtime.max_tool_result_chars, Some(50_000));
        assert_eq!(runtime.max_context_tokens, Some(32_000));
        assert!(!runtime.context_compression.enabled);
        assert_eq!(runtime.context_compression.tool_result_retrim_chars, 2_000);
        assert_eq!(
            cfg.risk_profiles["default"].auto_approve,
            [
                "file_read",
                "file_write",
                "file_edit",
                "memory_recall",
                "memory_store",
                "web_search_tool",
                "web_fetch",
                "calculator",
                "glob_search",
                "content_search",
                "image_info",
                "read_image",
                "git_operations",
            ]
        );

        assert_eq!(cfg.memory.backend, "sqlite");
        assert!(cfg.memory.auto_save);
        assert!(cfg.memory.hygiene_enabled);
        assert_eq!(cfg.memory.archive_after_days, 7);
        assert_eq!(cfg.memory.purge_after_days, 30);
        assert_eq!(cfg.memory.embedding_provider, "none");
    }

    #[test]
    fn build_agent_options_returns_every_configured_alias() {
        let mut cfg = zeroclaw_config::schema::Config {
            providers: serde_json::from_value(serde_json::json!({
                "connections": {"gateway.prod": {"kind": "custom"}},
                "models": {"chat.fast.us": {"capability": "chat", "provider": "gateway.prod", "model": "upstream"}},
            })).unwrap(),
            ..Default::default()
        };
        cfg.create_map_key("risk_profiles", "alpha_risk").unwrap();
        cfg.create_map_key("runtime_profiles", "alpha_runtime")
            .unwrap();
        cfg.create_map_key("skill_bundles", "alpha_skills").unwrap();
        cfg.create_map_key("knowledge_bundles", "alpha_knowledge")
            .unwrap();
        cfg.create_map_key("mcp_bundles", "alpha_mcp").unwrap();
        cfg.create_map_key("agents", "alpha_agent").unwrap();

        let resp = build_agent_options(&cfg);

        assert_eq!(resp.model_providers, vec!["chat.fast.us".to_string()]);
        assert_eq!(resp.risk_profiles, vec!["alpha_risk".to_string()]);
        assert_eq!(resp.runtime_profiles, vec!["alpha_runtime".to_string()]);
        assert_eq!(resp.skill_bundles, vec!["alpha_skills".to_string()]);
        assert_eq!(resp.knowledge_bundles, vec!["alpha_knowledge".to_string()],);
        assert_eq!(resp.mcp_bundles, vec!["alpha_mcp".to_string()]);
        assert_eq!(resp.agents, vec!["alpha_agent".to_string()]);
    }

    #[test]
    fn typed_provider_catalog_keys_create_snake_config_sections() {
        let mut cfg = zeroclaw_config::schema::Config::default();
        let cases = [
            ("providers.models", "atomic_chat"),
            ("providers.models", "grok_cli"),
            ("providers.transcription", "local_whisper"),
        ];

        for (family, key) in cases {
            let path = format!("{family}.{key}");
            cfg.create_map_key(&path, "default")
                .unwrap_or_else(|e| panic!("{key} should map to `{path}`: {e}"));
        }

        assert!(
            cfg.providers.models.atomic_chat.contains_key("default"),
            "created Atomic Chat alias should land in the atomic_chat provider map",
        );
        assert!(
            cfg.providers.models.grok_cli.contains_key("default"),
            "created Grok CLI alias should land in the grok_cli provider map",
        );
        assert!(
            cfg.providers
                .transcription
                .local_whisper
                .contains_key("default"),
            "created Local Whisper alias should land in the local_whisper provider map",
        );
    }

    #[test]
    fn derive_section_status_requires_dispatchable_agent() {
        let mut cfg = zeroclaw_config::schema::Config::default();
        let resp = derive_section_status(&cfg);
        assert!(resp.needs_quickstart);
        assert_eq!(resp.reason, "fresh_install");

        cfg.providers = toml::from_str(
            r#"
[connections.gateway]
kind = "anthropic"
[models."anthropic.default"]
capability = "chat"
provider = "gateway"
"#,
        )
        .unwrap();
        let resp = derive_section_status(&cfg);
        assert!(
            resp.needs_quickstart,
            "provider configured without a bound agent must not flip needs_quickstart"
        );
        assert_eq!(resp.reason, "incomplete_agent");
        assert!(resp.has_partial_state);

        cfg.create_map_key("risk_profiles", "default").unwrap();
        cfg.create_map_key("runtime_profiles", "default").unwrap();
        cfg.create_map_key("agents", "default").unwrap();
        let resp = derive_section_status(&cfg);
        assert!(
            resp.needs_quickstart,
            "agent without provider/profile bindings must still need onboarding"
        );
        assert_eq!(resp.reason, "incomplete_agent");
        assert!(
            resp.missing
                .iter()
                .any(|m| m == "Set a model provider for agent `default`.")
        );

        let agent = cfg.agents.get_mut("default").unwrap();
        agent.model_provider = "anthropic.default".into();
        agent.risk_profile = "default".into();
        agent.runtime_profile = "default".into();
        let resp = derive_section_status(&cfg);
        assert!(
            resp.needs_quickstart,
            "provider alias without a selected model must still need onboarding"
        );
        assert!(
            resp.missing
                .iter()
                .any(|m| m == "Choose a model for model provider `anthropic.default`.")
        );

        let zeroclaw_config::provider_registry::ModelDefinition::Chat(model) = cfg
            .providers
            .models
            .canonical_model_mut(&"anthropic.default".into())
            .unwrap()
        else {
            panic!("fixture must contain a chat model");
        };
        model.model = Some("claude-sonnet".into());
        let resp = derive_section_status(&cfg);
        assert!(
            resp.needs_quickstart,
            "hosted provider alias without credential/auth must still need onboarding"
        );
        assert!(
            resp.missing
                .iter()
                .any(|m| m == "Set credential/auth for model provider `anthropic.default`.")
        );

        cfg.providers.connections.insert(
            "gateway".into(),
            serde_json::from_value(serde_json::json!({
                "kind": "anthropic", "auth": {"mode": "api_key", "api_key": "sk-test"}
            }))
            .unwrap(),
        );
        let resp = derive_section_status(&cfg);
        assert!(!resp.needs_quickstart);
        assert_eq!(resp.reason, "has_dispatchable_agent");
        assert!(!resp.has_partial_state || resp.missing.is_empty());
    }

    #[test]
    fn derive_section_status_completed_sections_without_dispatchable_agent_stays_pending() {
        let mut cfg = zeroclaw_config::schema::Config::default();
        cfg.onboard_state
            .completed_sections
            .push("providers.models".into());
        let resp = derive_section_status(&cfg);
        assert!(
            resp.needs_quickstart,
            "completed_sections marker without a dispatchable agent must NOT flip the redirect"
        );
        assert_eq!(resp.reason, "incomplete_agent");
    }

    #[test]
    fn apply_first_run_agent_defaults_binds_existing_provider_and_profiles() {
        let mut cfg = zeroclaw_config::schema::Config::default();
        cfg.create_map_key("providers.models.anthropic", "work")
            .unwrap();
        cfg.create_map_key("risk_profiles", "default").unwrap();
        cfg.create_map_key("runtime_profiles", "deep_work").unwrap();
        cfg.create_map_key("agents", "default").unwrap();

        apply_first_run_agent_defaults(&mut cfg, "default");

        let agent = cfg.agents.get("default").unwrap();
        assert_eq!(agent.model_provider.as_str(), "anthropic.work");
        assert_eq!(agent.risk_profile, "default");
        assert_eq!(agent.runtime_profile, "deep_work");
    }

    #[test]
    fn memory_section_ready_tracks_onboarding_progress_not_default_backend() {
        let cfg = zeroclaw_config::schema::Config::default();
        assert!(
            !section_ready(&cfg, "memory", false),
            "fresh onboarding should not show Memory checked merely because a default backend exists"
        );
        assert!(
            section_ready(&cfg, "memory", true),
            "Memory should show checked after the user has advanced through that section"
        );
    }

    fn empty_cfg() -> zeroclaw_config::schema::Config {
        zeroclaw_config::schema::Config::default()
    }

    #[tokio::test]
    async fn agent_section_creation_reserves_url_key_through_cleanup() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config.save().await.unwrap();
        let disk_before = std::fs::read(&config.config_path).unwrap();
        let workspace = config.agent_workspace_dir("recreated");
        let state = section_test_state(config);
        let mut cleanup = state.agent_lifecycle.begin_delete("recreated").unwrap();
        cleanup.commit_destructive_mutation();
        let path = || {
            axum::extract::Path(SectionItemPath {
                section: "agents".into(),
                key: "recreated".into(),
            })
        };
        let body = || {
            Some(axum::Json(SectionSelectBody {
                alias: Some("other".into()),
            }))
        };
        let response = handle_section_select(State(state.clone()), None, path(), body()).await;
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(!state.config.read().agents.contains_key("recreated"));
        assert_eq!(
            std::fs::read(&state.config.read().config_path).unwrap(),
            disk_before
        );
        assert!(!workspace.exists());
        drop(cleanup);
        let response = handle_section_select(State(state.clone()), None, path(), body()).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(state.config.read().agents.contains_key("recreated"));
        assert!(!state.config.read().agents.contains_key("other"));
        assert!(workspace.exists());
    }

    fn section_test_state(config: zeroclaw_config::schema::Config) -> AppState {
        let memory: std::sync::Arc<dyn zeroclaw_api::memory_traits::Memory> =
            std::sync::Arc::new(zeroclaw_memory::NoneMemory::new("none"));
        let state_authority = zeroclaw_runtime::LiveConfigAuthority::new(config);
        AppState {
            config: state_authority.live_handle(),
            config_authority: state_authority.clone(),
            agent_lifecycle: state_authority.agent_lifecycle(),
            model_provider: std::sync::Arc::new(crate::UnconfiguredModelProvider),
            model: "test-model".to_string(),
            temperature: None,
            mem: memory.clone(),
            memory_strategy: std::sync::Arc::new(
                zeroclaw_runtime::agent::memory_strategy::DefaultMemoryStrategy::with_config(
                    memory,
                    zeroclaw_config::schema::MemoryConfig::default(),
                    std::path::PathBuf::new(),
                ),
            ),
            auto_save: false,
            pairing: std::sync::Arc::new(zeroclaw_runtime::security::pairing::PairingGuard::new(
                false,
                &[],
                zeroclaw_config::pairing::PairingCodePolicy::default(),
            )),
            trust_forwarded_headers: false,
            rate_limiter: std::sync::Arc::new(crate::GatewayRateLimiter::new(100, 100, 100)),
            auth_limiter: std::sync::Arc::new(crate::auth_rate_limit::AuthRateLimiter::new()),
            idempotency_store: std::sync::Arc::new(crate::IdempotencyStore::new(
                std::time::Duration::from_secs(300),
                1000,
            )),
            #[cfg(feature = "channel-whatsapp-cloud")]
            whatsapp: std::collections::HashMap::new(),
            #[cfg(feature = "channel-whatsapp-cloud")]
            whatsapp_app_secret: std::collections::HashMap::new(),
            #[cfg(feature = "channel-linq")]
            linq: std::collections::HashMap::new(),
            #[cfg(feature = "channel-linq")]
            linq_signing_secrets: std::collections::HashMap::new(),
            #[cfg(feature = "channel-sendblue")]
            sendblue: std::collections::HashMap::new(),
            #[cfg(feature = "channel-sendblue")]
            sendblue_signing_secrets: std::collections::HashMap::new(),
            #[cfg(feature = "channel-nextcloud")]
            nextcloud_talk: std::collections::HashMap::new(),
            #[cfg(feature = "channel-nextcloud")]
            nextcloud_talk_webhook_secret: std::collections::HashMap::new(),
            #[cfg(feature = "channel-email")]
            gmail_push: None,
            observer: std::sync::Arc::new(zeroclaw_runtime::observability::NoopObserver),
            tools_registry: std::sync::Arc::new(Vec::new()),
            tools_registry_by_agent: std::sync::Arc::new(std::collections::HashMap::new()),
            cost_tracker: None,
            event_tx: tokio::sync::broadcast::channel(16).0,
            event_buffer: std::sync::Arc::new(crate::sse::EventBuffer::new(16)),
            shutdown_tx: tokio::sync::watch::channel(false).0,
            reload_tx: None,
            node_registry: std::sync::Arc::new(crate::nodes::NodeRegistry::new(16)),
            mdns_peer_registry: crate::nodes::mdns::MdnsPeerRegistry::default(),
            path_prefix: String::new(),
            web_dist_dir: None,
            session_backend: None,
            session_queue: std::sync::Arc::new(crate::session_queue::SessionActorQueue::new(
                8, 30, 600,
            )),
            device_registry: None,
            canvas_store: zeroclaw_runtime::tools::CanvasStore::new(),
            #[cfg(feature = "webauthn")]
            webauthn: None,
            cancel_tokens: std::sync::Arc::new(std::sync::Mutex::new(
                crate::GatewayCancellationRegistry::default(),
            )),
            pending_reload: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tui_registry: None,
            sop_engine: None,
            sop_audit: None,
            sop_driver_handles: None,
        }
    }

    #[test]
    fn provider_registry_chat_readiness_does_not_require_legacy_profiles() {
        let mut cfg = empty_cfg();
        cfg.providers = toml::from_str(
            r#"
[connections."gateway.prod"]
kind = "custom"
auth = { mode = "api_key", api_key = "test-key" }
[models."chat.fast.us"]
capability = "chat"
provider = "gateway.prod"
model = "upstream-model"
"#,
        )
        .unwrap();
        assert!(any_usable_model_provider(&cfg));
        assert_eq!(
            provider_type_badge(&cfg, "custom", false).as_deref(),
            Some("configured"),
            "the provider picker derives readiness from canonical models"
        );
        assert!(
            !quickstart_missing_requirements(&cfg)
                .iter()
                .any(|message| message == "Add a model provider.")
        );
        assert!(zeroclaw_config::sections::section_has_signal(
            &cfg,
            zeroclaw_config::sections::Section::ModelProviders
        ));
        cfg.providers.models = Default::default();
        assert!(
            derive_section_status(&cfg).has_partial_state,
            "a saved connection is still partial setup state"
        );
    }

    #[test]
    fn handle_sections_derives_every_top_level_field_from_schema() {
        // Regression: the section list must be schema-driven, not the old
        // hardcoded 6. Adding a new top-level field to `Config` should make
        // it appear here automatically.
        let cfg = empty_cfg();
        let mut roots: std::collections::BTreeSet<String> = cfg
            .prop_fields()
            .iter()
            .filter_map(|f| f.name.split('.').next().map(str::to_string))
            .collect();
        // Mirror handle_sections: map-keyed sections surface even when
        // their HashMap is empty (prop_fields only emits paths for
        // populated entries).
        for s in zeroclaw_config::schema::Config::map_key_sections() {
            if let Some(first) = s.path.split('.').next() {
                roots.insert(first.to_string());
            }
        }
        for hidden in HIDDEN_TOP_LEVEL {
            roots.remove(*hidden);
        }
        // The 5 onboarding sections must still be in the derived set.
        for required in ["providers", "channels", "memory", "hardware", "tunnel"] {
            assert!(
                roots.contains(required),
                "derived sections must include onboarding section `{required}`; got {roots:?}",
            );
        }
        // Plus a sample of the runtime sections that used to be invisible.
        for runtime in ["gateway", "observability", "scheduler", "security"] {
            assert!(
                roots.contains(runtime),
                "derived sections must include runtime section `{runtime}`; got {roots:?}",
            );
        }
        // System / housekeeping fields must NOT surface.
        for hidden in HIDDEN_TOP_LEVEL {
            assert!(
                !roots.contains(*hidden),
                "hidden top-level `{hidden}` must not appear",
            );
        }
        for hidden in ["onboard_state", "onboard-state"] {
            assert!(
                !roots.contains(hidden),
                "onboarding bookkeeping root `{hidden}` must not appear",
            );
        }
    }

    #[tokio::test]
    async fn plugins_section_lists_fields_instead_of_advertising_a_picker() {
        use crate::principal_gate::{ConfigRouteAuth, GatewayInboundAuth};
        use axum::{body::Body, http::Request};
        use http_body_util::BodyExt;
        use std::sync::Arc;
        use tower::ServiceExt;

        let tmp = tempfile::tempdir().unwrap();
        let state = crate::tests::admin_paircode_state(&tmp, false, false);
        let auth = Arc::new(
            GatewayInboundAuth::from_config(&state.config.read(), state.pairing.clone()).unwrap(),
        );
        let app = crate::config_admin_router(ConfigRouteAuth::new(&auth, &state.config))
            .with_state(state);
        let get = async |path: &str| {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK, "{path}");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };

        let response = get("/api/config/sections").await;
        let sections: ConfigSectionsResult = serde_json::from_value(response).unwrap();
        let section = |key: &str| sections.sections.iter().find(|s| s.key == key).unwrap();
        assert!(!section("plugins").has_picker);
        assert!(section("channels").has_picker);

        let fields = get("/api/config/list?prefix=plugins").await;
        assert!(
            fields["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["path"] == "plugins.enabled")
        );
    }

    #[tokio::test]
    async fn handle_sections_emits_stable_group_key_with_english_fallback() {
        use http_body_util::BodyExt;

        let response = handle_sections(State(section_test_state(empty_cfg()))).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: ConfigSectionsResult = serde_json::from_slice(&body).unwrap();
        assert_eq!(result.sections[0].key, "providers.registry");
        for (key, category) in [
            ("providers.models", "models"),
            ("providers.tts", "tts"),
            ("providers.transcription", "transcription"),
        ] {
            let section = result
                .sections
                .iter()
                .find(|section| section.key == key)
                .expect("rate-sheet navigation section should be present");
            assert_eq!(
                section.shape,
                Some(zeroclaw_config::sections::SectionShape::CostRates)
            );
            assert!(section.has_picker);
            assert_eq!(section.cost_category, category);
        }
        assert!(
            !result
                .sections
                .iter()
                .any(|section| section.key == "decision_models")
        );
        let cron = result
            .sections
            .iter()
            .find(|section| section.key == "cron")
            .expect("schema-derived response should include cron");
        assert_eq!(cron.group, "Agent");
        assert_eq!(cron.group_key, "agent");
    }

    #[test]
    fn channels_select_initializes_subsection_so_set_prop_works() {
        let mut cfg = empty_cfg();
        assert!(cfg.channels.matrix.is_empty(), "fresh config: matrix unset");

        cfg.create_map_key("channels.matrix", "mymatrixalias")
            .expect("create_map_key must succeed for channels.matrix");
        assert!(
            cfg.channels.matrix.contains_key("mymatrixalias"),
            "channels.matrix must have alias after create_map_key",
        );

        // The form would issue a PATCH whose set_prop call hits this path.
        cfg.set_prop(
            "channels.matrix.mymatrixalias.allowed_rooms",
            r#"["alice","bob"]"#,
        )
        .expect("set_prop on initialized matrix subsection must succeed");
        assert_eq!(
            cfg.channels
                .matrix
                .get("mymatrixalias")
                .unwrap()
                .allowed_rooms,
            vec!["alice".to_string(), "bob".to_string()],
        );
    }

    #[test]
    fn providers_picker_sources_from_list_providers() {
        // Single source of truth: zeroclaw_providers::list_model_providers().
        // Anthropic / OpenAI / OpenRouter must surface in the picker.
        let cfg = empty_cfg();
        let items = providers_picker(&zeroclaw_config::migration::admit_test_input(&cfg));
        let names: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert!(
            names.contains(&"anthropic"),
            "expected anthropic in picker, got: {names:?}"
        );
        assert!(names.contains(&"openai"), "expected openai in picker");
        assert!(
            names.contains(&"openrouter"),
            "expected openrouter in picker"
        );

        // Display name is human-readable, not the canonical key.
        let anthropic = items.iter().find(|i| i.key == "anthropic").unwrap();
        assert_eq!(anthropic.label, "Anthropic");

        // Local-only model_providers carry a description hint.
        let local = items.iter().find(|i| i.description.is_some());
        assert!(
            local.is_some(),
            "at least one model_provider should be marked local"
        );

        // Empty config has no model_provider aliases — no badges yet.
        assert!(
            items.iter().all(|i| i.badge.is_none()),
            "fresh config shouldn't mark any model_provider as present"
        );
    }

    #[test]
    fn providers_picker_marks_alias_readiness() {
        // Typed-family layout: each canonical family is a map-keyed
        // sub-section at `model_providers.<family>` whose entries are
        // operator-named aliases. Creating the alias alone is not enough
        // for chat dispatch; it still needs model + credential/auth.
        let mut cfg = empty_cfg();
        cfg.create_map_key("providers.models.anthropic", "default")
            .expect("create_map_key");
        let items = providers_picker(&zeroclaw_config::migration::admit_test_input(&cfg));
        let anthropic = items.iter().find(|i| i.key == "anthropic").unwrap();
        assert_eq!(
            anthropic.badge.as_deref(),
            Some("needs setup"),
            "anthropic should need setup after adding an empty alias"
        );

        cfg.set_prop(
            "providers.models.anthropic.default.model",
            "claude-sonnet-4-5",
        )
        .expect("set model");
        cfg.set_prop("providers.models.anthropic.default.api_key", "sk-test")
            .expect("set api key");
        let items = providers_picker(&zeroclaw_config::migration::admit_test_input(&cfg));
        let anthropic = items.iter().find(|i| i.key == "anthropic").unwrap();
        assert_eq!(
            anthropic.badge.as_deref(),
            Some("configured"),
            "anthropic should be marked configured once required chat fields are present"
        );
    }

    #[test]
    fn memory_picker_sources_from_selectable_backends() {
        let cfg = empty_cfg();
        let items = memory_picker(&cfg);
        // Mirrors zeroclaw_memory::selectable_memory_backends() exactly.
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert!(keys.contains(&"sqlite"));
        assert!(
            !keys.contains(&"mariadb"),
            "MariaDB is config-driven and must stay out of the fresh memory picker: {keys:?}"
        );
        assert!(keys.contains(&"none"));
        // Fresh onboarding should not imply the user selected the default.
        let active = items.iter().find(|i| i.badge.as_deref() == Some("active"));
        assert!(
            active.is_none(),
            "fresh onboarding should not mark a memory backend active before the user confirms the step"
        );
    }

    #[test]
    fn channels_picker_walks_schema_via_init_defaults() {
        // Pure schema discovery — same trick the TUI uses. Whatever channels
        // the build has compiled in (matrix / discord / slack / etc.) appears
        // in the picker without any hand-maintained list. Test asserts a
        // representative sample compiled into the default `ci-all` build.
        let cfg = empty_cfg();
        let items = schema_walk_picker(&cfg, "channels");
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert!(!keys.is_empty(), "channel picker must not be empty");
        // Channels that are unconditionally compiled (no feature gate)
        // should always appear:
        for expected in ["telegram", "slack", "discord"] {
            assert!(
                keys.contains(&expected),
                "expected `{expected}` in channels picker, got: {keys:?}"
            );
        }
        // Fresh config — nothing configured yet.
        assert!(
            items.iter().all(|i| i.badge.is_none()),
            "fresh config shouldn't mark any channel as configured"
        );
    }

    #[test]
    fn channels_picker_marks_configured_after_create_map_key() {
        let mut cfg = empty_cfg();
        cfg.create_map_key("channels.matrix", "mymatrixalias")
            .expect("create_map_key must succeed for channels.matrix");
        let items = schema_walk_picker(&cfg, "channels");
        let matrix = items.iter().find(|i| i.key == "matrix").unwrap();
        assert_eq!(
            matrix.badge.as_deref(),
            Some("configured"),
            "matrix should be marked configured after create_map_key"
        );
    }

    #[test]
    fn tunnel_picker_includes_synthetic_none() {
        let cfg = empty_cfg();
        let items = tunnel_provider_picker(&cfg);
        assert_eq!(
            items[0].key, "none",
            "`none` must be the first entry in the tunnel picker"
        );
        // `none` is the active default for a fresh config.
        assert_eq!(items[0].badge.as_deref(), Some("active"));
    }

    #[test]
    fn tunnel_picker_surfaces_all_option_backed_providers_on_fresh_config() {
        let cfg = empty_cfg();
        let items = tunnel_provider_picker(&cfg);
        let keys: std::collections::BTreeSet<&str> = items.iter().map(|i| i.key.as_str()).collect();
        for required in [
            "none",
            "cloudflare",
            "tailscale",
            "ngrok",
            "openvpn",
            "pinggy",
            "custom",
        ] {
            assert!(
                keys.contains(required),
                "tunnel picker on a fresh config must include `{required}`; got: {:?}",
                keys.into_iter().collect::<Vec<_>>(),
            );
        }
    }

    #[test]
    fn tunnel_picker_marks_active_provider_from_configured_section() {
        let mut cfg = empty_cfg();
        cfg.tunnel.tunnel_provider = "tailscale".to_string();
        let items = tunnel_provider_picker(&cfg);
        let active: Vec<&str> = items
            .iter()
            .filter(|i| i.badge.as_deref() == Some("active"))
            .map(|i| i.key.as_str())
            .collect();
        assert_eq!(
            active,
            vec!["tailscale"],
            "exactly one entry should be active after setting `tunnel.tunnel_provider = tailscale`"
        );
        assert_eq!(
            items[0].key, "none",
            "`none` is still the first picker entry even when another provider is active"
        );
    }

    #[test]
    fn tunnel_picker_badges_present_option_fields_as_configured() {
        let mut cfg = empty_cfg();
        cfg.tunnel.tunnel_provider = "cloudflare".to_string();
        // Materialize the cloudflare nested Option directly so the picker sees
        // it as present, without writing the developer's real config.
        cfg.tunnel.cloudflare = Some(zeroclaw_config::schema::CloudflareTunnelConfig::default());
        let items = tunnel_provider_picker(&cfg);
        let cloudflare = items
            .iter()
            .find(|i| i.key == "cloudflare")
            .expect("cloudflare should appear in the picker");
        assert_eq!(
            cloudflare.badge.as_deref(),
            Some("active"),
            "cloudflare is the active provider"
        );
        // `tailscale` is statically known but the user hasn't configured
        // it — its Option is still None, so no badge.
        let tailscale = items
            .iter()
            .find(|i| i.key == "tailscale")
            .expect("tailscale should appear in the picker");
        assert!(
            tailscale.badge.is_none(),
            "tailscale's Option is None, so no badge; got: {:?}",
            tailscale.badge
        );
    }

    #[tokio::test]
    async fn tunnel_select_updates_canonical_provider_and_active_picker_badge() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = zeroclaw_config::schema::Config {
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        let state = section_test_state(cfg);

        let response = handle_section_select(
            State(state.clone()),
            None,
            axum::extract::Path(SectionItemPath {
                section: "tunnel".to_string(),
                key: "cloudflare".to_string(),
            }),
            None,
        )
        .await;

        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let cfg = state.config.read().clone();
        assert_eq!(cfg.tunnel.tunnel_provider, "cloudflare");
        assert!(
            state
                .pending_reload
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        let raw = tokio::fs::read_to_string(&cfg.config_path).await.unwrap();
        let disk_value: toml::Value = toml::from_str(&raw).unwrap();
        assert_eq!(
            disk_value
                .get("tunnel")
                .and_then(|value| value.get("tunnel_provider"))
                .and_then(toml::Value::as_str),
            Some(cfg.tunnel.tunnel_provider.as_str()),
            "section selection must persist and publish the selected provider"
        );
        let items = tunnel_provider_picker(&cfg);
        let cloudflare = items
            .iter()
            .find(|item| item.key == "cloudflare")
            .expect("cloudflare should appear in the picker");
        assert_eq!(cloudflare.badge.as_deref(), Some("active"));
    }

    #[tokio::test]
    async fn existing_section_selection_without_changes_skips_reload() {
        use http_body_util::BodyExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let config_path = tmp.path().join("config.toml");
        let mut cfg = zeroclaw_config::schema::Config {
            config_path: config_path.clone(),
            ..Default::default()
        };
        cfg.create_map_key("providers.models.anthropic", "default")
            .expect("seed model provider alias");
        cfg.save().await.expect("seed disk config");
        let disk_before = tokio::fs::read(&config_path)
            .await
            .expect("read seed config");
        let state = section_test_state(cfg);
        let live_before = state.config.read().clone();

        let response = handle_section_select(
            State(state.clone()),
            None,
            axum::extract::Path(SectionItemPath {
                section: "providers.models".to_string(),
                key: "anthropic".to_string(),
            }),
            None,
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("response body")
            .to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json response");
        assert_eq!(json["fields_prefix"], "providers.models.anthropic.default");
        assert_eq!(json["created"], false);

        assert_eq!(tokio::fs::read(&config_path).await.unwrap(), disk_before);
        let live_after = state.config.read().clone();
        let live_before_value = toml::Value::try_from(&live_before).unwrap();
        let live_after_value = toml::Value::try_from(&live_after).unwrap();
        assert_eq!(
            live_after_value, live_before_value,
            "an existing selection must not replace the live snapshot"
        );
        assert!(
            !state
                .pending_reload
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[tokio::test]
    async fn unchanged_memory_and_tunnel_selections_skip_reload() {
        use http_body_util::BodyExt;

        let memory_tmp = tempfile::tempdir().expect("memory tempdir");
        let memory_path = memory_tmp.path().join("config.toml");
        let mut memory_cfg = zeroclaw_config::schema::Config {
            config_path: memory_path.clone(),
            ..Default::default()
        };
        memory_cfg.memory.backend = "sqlite".to_string();
        memory_cfg
            .onboard_state
            .completed_sections
            .push("memory".to_string());
        memory_cfg.save().await.expect("seed memory config");
        let memory_disk_before = tokio::fs::read(&memory_path)
            .await
            .expect("read seed memory config");
        let memory_state = section_test_state(memory_cfg);
        let memory_live_before = memory_state.config.read().clone();

        let memory_response = handle_section_select(
            State(memory_state.clone()),
            None,
            axum::extract::Path(SectionItemPath {
                section: "memory".to_string(),
                key: "sqlite".to_string(),
            }),
            None,
        )
        .await;
        assert_eq!(memory_response.status(), axum::http::StatusCode::OK);
        let memory_body = memory_response
            .into_body()
            .collect()
            .await
            .expect("memory response body")
            .to_bytes();
        let memory_json: serde_json::Value =
            serde_json::from_slice(&memory_body).expect("memory json response");
        assert_eq!(memory_json["fields_prefix"], "memory");
        assert_eq!(memory_json["created"], false);
        assert_eq!(
            tokio::fs::read(&memory_path).await.unwrap(),
            memory_disk_before
        );
        assert_eq!(
            toml::Value::try_from(&*memory_state.config.read()).unwrap(),
            toml::Value::try_from(&memory_live_before).unwrap(),
            "an unchanged memory selection must not replace the live snapshot"
        );
        assert!(
            !memory_state
                .pending_reload
                .load(std::sync::atomic::Ordering::Relaxed)
        );

        let tunnel_tmp = tempfile::tempdir().expect("tunnel tempdir");
        let tunnel_path = tunnel_tmp.path().join("config.toml");
        let mut tunnel_cfg = zeroclaw_config::schema::Config {
            config_path: tunnel_path.clone(),
            ..Default::default()
        };
        tunnel_cfg.tunnel.tunnel_provider = "cloudflare".to_string();
        tunnel_cfg.tunnel.cloudflare = Some(Default::default());
        tunnel_cfg.save().await.expect("seed tunnel config");
        let tunnel_disk_before = tokio::fs::read(&tunnel_path)
            .await
            .expect("read seed tunnel config");
        let tunnel_state = section_test_state(tunnel_cfg);
        let tunnel_live_before = tunnel_state.config.read().clone();

        let tunnel_response = handle_section_select(
            State(tunnel_state.clone()),
            None,
            axum::extract::Path(SectionItemPath {
                section: "tunnel".to_string(),
                key: "cloudflare".to_string(),
            }),
            None,
        )
        .await;
        assert_eq!(tunnel_response.status(), axum::http::StatusCode::OK);
        let tunnel_body = tunnel_response
            .into_body()
            .collect()
            .await
            .expect("tunnel response body")
            .to_bytes();
        let tunnel_json: serde_json::Value =
            serde_json::from_slice(&tunnel_body).expect("tunnel json response");
        assert_eq!(tunnel_json["fields_prefix"], "tunnel.cloudflare");
        assert_eq!(tunnel_json["created"], false);
        assert_eq!(
            tokio::fs::read(&tunnel_path).await.unwrap(),
            tunnel_disk_before
        );
        assert_eq!(
            toml::Value::try_from(&*tunnel_state.config.read()).unwrap(),
            toml::Value::try_from(&tunnel_live_before).unwrap(),
            "an unchanged tunnel selection must not replace the live snapshot"
        );
        assert!(
            !tunnel_state
                .pending_reload
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[tokio::test]
    async fn unchanged_memory_selection_rejects_disk_drift() {
        use http_body_util::BodyExt;

        let tmp = tempfile::tempdir().expect("memory tempdir");
        let config_path = tmp.path().join("config.toml");
        let mut live_cfg = zeroclaw_config::schema::Config {
            config_path: config_path.clone(),
            ..Default::default()
        };
        live_cfg.memory.backend = "sqlite".to_string();
        live_cfg
            .onboard_state
            .completed_sections
            .push("memory".to_string());
        live_cfg.save().await.expect("seed live memory config");
        let state = section_test_state(live_cfg);

        let mut disk_cfg = state.config.read().clone();
        disk_cfg.memory.backend = "postgres".to_string();
        disk_cfg
            .force_save()
            .await
            .expect("write intentional external memory drift");
        let disk_before = tokio::fs::read(&config_path)
            .await
            .expect("read drifted memory config");
        let live_before = state.config.read().clone();

        let response = handle_section_select(
            State(state.clone()),
            None,
            axum::extract::Path(SectionItemPath {
                section: "memory".to_string(),
                key: "sqlite".to_string(),
            }),
            None,
        )
        .await;

        assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("memory response body")
            .to_bytes();
        let error: ConfigApiError = serde_json::from_slice(&body).expect("memory error response");
        assert_eq!(error.code, ConfigApiCode::ConfigChangedExternally);
        assert_eq!(tokio::fs::read(&config_path).await.unwrap(), disk_before);
        assert_eq!(
            toml::Value::try_from(&*state.config.read()).unwrap(),
            toml::Value::try_from(&live_before).unwrap(),
            "a rejected memory selection must preserve the live snapshot"
        );
        assert!(
            !state
                .pending_reload
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[tokio::test]
    async fn unchanged_tunnel_selection_rejects_default_disk_drift() {
        use http_body_util::BodyExt;

        let tmp = tempfile::tempdir().expect("tunnel tempdir");
        let config_path = tmp.path().join("config.toml");
        let mut live_cfg = zeroclaw_config::schema::Config {
            config_path: config_path.clone(),
            ..Default::default()
        };
        live_cfg.tunnel.tunnel_provider = "tailscale".to_string();
        live_cfg.tunnel.tailscale = Some(Default::default());
        live_cfg.save().await.expect("seed live tunnel config");
        let state = section_test_state(live_cfg);

        let mut disk_cfg = state.config.read().clone();
        disk_cfg
            .tunnel
            .tailscale
            .as_mut()
            .expect("tailscale defaults")
            .funnel = true;
        disk_cfg
            .force_save()
            .await
            .expect("write intentional external tunnel drift");
        let disk_before = tokio::fs::read(&config_path)
            .await
            .expect("read drifted tunnel config");
        let live_before = state.config.read().clone();

        let response = handle_section_select(
            State(state.clone()),
            None,
            axum::extract::Path(SectionItemPath {
                section: "tunnel".to_string(),
                key: "tailscale".to_string(),
            }),
            None,
        )
        .await;

        assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("tunnel response body")
            .to_bytes();
        let error: ConfigApiError = serde_json::from_slice(&body).expect("tunnel error response");
        assert_eq!(error.code, ConfigApiCode::ConfigChangedExternally);
        assert_eq!(tokio::fs::read(&config_path).await.unwrap(), disk_before);
        assert_eq!(
            toml::Value::try_from(&*state.config.read()).unwrap(),
            toml::Value::try_from(&live_before).unwrap(),
            "a rejected tunnel selection must preserve the live snapshot"
        );
        assert!(
            !state
                .pending_reload
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[tokio::test]
    async fn unchanged_memory_and_tunnel_selections_reject_uninspectable_config() {
        use http_body_util::BodyExt;

        for (section, key) in [("memory", "sqlite"), ("tunnel", "cloudflare")] {
            for malformed in [false, true] {
                let tmp = tempfile::tempdir().expect("section tempdir");
                let config_path = tmp.path().join("config.toml");
                let mut live_cfg = zeroclaw_config::schema::Config {
                    config_path: config_path.clone(),
                    ..Default::default()
                };
                if section == "memory" {
                    live_cfg.memory.backend = key.to_string();
                    live_cfg
                        .onboard_state
                        .completed_sections
                        .push(section.to_string());
                } else {
                    live_cfg.tunnel.tunnel_provider = key.to_string();
                    live_cfg.tunnel.cloudflare = Some(Default::default());
                }

                let malformed_contents = b"[memory\nbackend = \"sqlite\"";
                if malformed {
                    tokio::fs::write(&config_path, malformed_contents)
                        .await
                        .expect("write malformed config");
                } else {
                    std::fs::create_dir(&config_path).expect("create unreadable config path");
                }

                let state = section_test_state(live_cfg);
                let live_before = state.config.read().clone();
                let response = handle_section_select(
                    State(state.clone()),
                    None,
                    axum::extract::Path(SectionItemPath {
                        section: section.to_string(),
                        key: key.to_string(),
                    }),
                    None,
                )
                .await;

                assert_eq!(
                    response.status(),
                    axum::http::StatusCode::CONFLICT,
                    "{section} must reject an {} canonical config",
                    if malformed { "malformed" } else { "unreadable" }
                );
                let body = response
                    .into_body()
                    .collect()
                    .await
                    .expect("section response body")
                    .to_bytes();
                let error: ConfigApiError =
                    serde_json::from_slice(&body).expect("section error response");
                assert_eq!(error.code, ConfigApiCode::ConfigChangedExternally);
                if malformed {
                    assert_eq!(
                        tokio::fs::read(&config_path).await.unwrap(),
                        malformed_contents
                    );
                } else {
                    assert!(config_path.is_dir());
                }
                assert_eq!(
                    toml::Value::try_from(&*state.config.read()).unwrap(),
                    toml::Value::try_from(&live_before).unwrap(),
                    "a rejected {section} selection must preserve the live snapshot"
                );
                assert!(
                    !state
                        .pending_reload
                        .load(std::sync::atomic::Ordering::Relaxed)
                );
            }
        }
    }

    #[tokio::test]
    async fn section_select_snapshot_read_failure_stops_before_save() {
        use http_body_util::BodyExt;

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::create_dir_all(&config_path).unwrap();
        let state = section_test_state(zeroclaw_config::schema::Config {
            config_path: config_path.clone(),
            ..Default::default()
        });
        let live_before = state.config.read().clone();

        let response = handle_section_select(
            State(state.clone()),
            None,
            axum::extract::Path(SectionItemPath {
                section: "tunnel".to_string(),
                key: "cloudflare".to_string(),
            }),
            None,
        )
        .await;

        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let body = response
            .into_body()
            .collect()
            .await
            .expect("snapshot failure response body")
            .to_bytes();
        let error: ConfigApiError =
            serde_json::from_slice(&body).expect("snapshot failure response");
        assert_eq!(error.code, ConfigApiCode::ReloadFailed);
        assert!(
            error
                .message
                .contains("failed to snapshot existing config before save"),
            "the handler must reject the unreadable snapshot before attempting a save: {}",
            error.message
        );
        assert!(
            config_path.is_dir(),
            "snapshot admission failure must retain the prior disk state"
        );
        assert_eq!(
            toml::Value::try_from(&*state.config.read()).unwrap(),
            toml::Value::try_from(&live_before).unwrap(),
            "snapshot admission failure must not publish the working snapshot"
        );
        assert!(
            !state
                .pending_reload
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[test]
    fn one_tier_alias_map_picker_is_empty_for_unconfigured_section() {
        let cfg = empty_cfg();
        for section in [
            "peer_groups",
            "cron",
            "mcp_bundles",
            "knowledge_bundles",
            "skill_bundles",
            "risk_profiles",
            "runtime_profiles",
        ] {
            let items = one_tier_alias_map_picker(&cfg, section);
            assert!(
                items.is_empty(),
                "`{section}` picker must be empty on a fresh config, got: {:?}",
                items.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(),
            );
        }
    }

    #[test]
    fn one_tier_alias_map_picker_surfaces_created_aliases() {
        let cases: &[(&str, &str)] = &[
            ("peer_groups", "team_chat"),
            ("cron", "daily_brief"),
            ("mcp_bundles", "core_tools"),
            ("knowledge_bundles", "house_docs"),
            ("skill_bundles", "ops_skills"),
            ("risk_profiles", "tight"),
            ("runtime_profiles", "fast_model"),
        ];
        for (section, alias) in cases {
            let mut cfg = empty_cfg();
            cfg.create_map_key(section, alias)
                .unwrap_or_else(|e| panic!("create_map_key({section}, {alias}) failed: {e}"));
            let items = one_tier_alias_map_picker(&cfg, section);
            assert!(
                items.iter().any(|i| i.key == *alias),
                "`{section}` picker should surface `{alias}` after create_map_key; got: {:?}",
                items.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(),
            );
            let entry = items.iter().find(|i| i.key == *alias).unwrap();
            assert_eq!(
                entry.badge.as_deref(),
                Some("configured"),
                "`{section}.{alias}` should be badged `configured`",
            );
        }
    }

    #[test]
    fn picker_dispatch_matches_each_curated_shape() {
        let cfg = empty_cfg();
        for &section in zeroclaw_config::sections::QUICKSTART_SECTIONS {
            assert_eq!(
                section.has_picker(),
                matches!(picker_items_for(section, &cfg), PickerDispatch::Items(_)),
                "{section}"
            );
        }
    }

    #[test]
    fn storage_picker_lists_all_kinds_and_marks_created() {
        let cfg = empty_cfg();
        let items = storage_picker(&cfg);
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        for expected in ["sqlite", "postgres", "mariadb", "qdrant", "markdown"] {
            assert!(
                keys.contains(&expected),
                "storage picker must list `{expected}`, got: {keys:?}",
            );
        }
        assert!(
            !keys.contains(&"lucid"),
            "the removed Lucid backend must not be offered, got: {keys:?}",
        );
        // Fresh config — no kind should be badged.
        assert!(
            items.iter().all(|i| i.badge.is_none()),
            "fresh config: no storage kind should be marked configured",
        );

        // Create a sqlite instance; the sqlite row should flip to configured.
        let mut cfg2 = empty_cfg();
        cfg2.create_map_key("storage.sqlite", "primary")
            .expect("create_map_key(storage.sqlite, primary) must succeed");
        let items = storage_picker(&cfg2);
        let sqlite = items.iter().find(|i| i.key == "sqlite").unwrap();
        assert_eq!(
            sqlite.badge.as_deref(),
            Some("created"),
            "storage.sqlite should be marked created after adding an alias",
        );
        assert!(
            sqlite.description.is_some(),
            "storage picker should explain each backend tradeoff",
        );
    }
}
