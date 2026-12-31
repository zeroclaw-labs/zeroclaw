//! Binary-side config module. Pure re-export surface — the real types and
//! helpers live in `zeroclaw-config`. Everything the binary needs (schema,
//! traits, property helpers) is pulled through here so `crate::config::*`
//! continues to resolve for callers that predate the crate split.

pub use zeroclaw_config::migration;
pub use zeroclaw_config::providers;
pub mod schema;
pub mod traits;

pub use schema::{
    AliasedAgentConfig, AssemblyAiSttConfig, AuditConfig, BackupConfig, BrowserComputerUseConfig,
    BrowserConfig, BuiltinHooksConfig, ChannelsConfig, ClassificationRule, ClaudeCodeConfig,
    ClaudeCodeRunnerConfig, CloudOpsConfig, CodexCliConfig, ComposioConfig, Config,
    ConversationalAiConfig, CostConfig, CronJobDecl, CronScheduleDecl, DEFAULT_GWS_SERVICES,
    DataRetentionConfig, DeepgramSttConfig, DelegateToolConfig, DiscordConfig, DockerRuntimeConfig,
    EmbeddingRouteConfig, EstopConfig, GatewayConfig, GeminiCliConfig, GoogleSttConfig,
    GoogleWorkspaceAllowedOperation, GoogleWorkspaceConfig, HardwareConfig, HardwareTransport,
    HeartbeatConfig, HooksConfig, HttpRequestConfig, IMessageConfig, IdentityConfig,
    ImageGenConfig, ImageProviderDalleConfig, ImageProviderFluxConfig, ImageProviderImagenConfig,
    ImageProviderStabilityConfig, JiraConfig, KnowledgeConfig, LarkConfig, LinkEnricherConfig,
    LinkedInConfig, LinkedInContentConfig, LinkedInImageConfig, LocalWhisperConfig, MatrixConfig,
    McpConfig, McpServerConfig, McpTransport, MediaPipelineConfig, MemoryConfig,
    MemoryPolicyConfig, Microsoft365Config, ModelRouteConfig, MqttConfig, MultimodalConfig,
    NextcloudTalkConfig, NodesConfig, NotionConfig, ObservabilityConfig, OpenAiSttConfig,
    OpenCodeCliConfig, OpenVpnTunnelConfig, OtpConfig, OtpMethod, PacingConfig,
    PeripheralBoardConfig, PeripheralsConfig, PipelineConfig, PluginsConfig, PostgresStorageConfig,
    ProjectIntelConfig, ProxyConfig, ProxyScope, QdrantStorageConfig, QueryClassificationConfig,
    ReliabilityConfig, RiskProfileConfig, RuntimeConfig, SandboxBackend, SandboxConfig,
    SchedulerConfig, SearchMode, SecretsConfig, SecurityConfig, SecurityOpsConfig, ShellToolConfig,
    SkillCreationConfig, SkillImprovementConfig, SkillsConfig, SkillsPromptInjectionMode,
    SlackConfig, SopConfig, SqliteStorageConfig, StorageConfig, StreamMode, TelegramConfig,
    TextBrowserConfig, ToolFilterGroup, ToolFilterGroupMode, TranscriptionConfig, TtsConfig,
    TtsProviderConfig, TunnelConfig, VerifiableIntentConfig, WebFetchConfig, WebSearchConfig,
    WebhookConfig, WhatsAppChatPolicy, WhatsAppWebMode, apply_channel_proxy_to_builder,
    apply_runtime_proxy_to_builder, build_channel_proxy_client,
    build_channel_proxy_client_with_timeouts, build_runtime_proxy_client,
    build_runtime_proxy_client_with_timeouts, runtime_proxy_config, set_runtime_proxy_config,
};

#[cfg(any(
    feature = "channel-dingtalk",
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-mattermost",
    feature = "channel-qq",
    feature = "channel-slack",
    feature = "channel-wecom-ws"
))]
pub use schema::ws_connect_with_proxy;

pub use schema::ModelProviderConfig;
// Per-family model model_provider configs (typed split — Re-exported here
// so tests + downstream binary callers can construct typed family entries
// without reaching into `zeroclaw_config::schema` directly.
pub use schema::{
    Ai21ModelProviderConfig, AihubmixModelProviderConfig, AnthropicModelProviderConfig,
    AnyscaleModelProviderConfig, AstraiModelProviderConfig, AvianModelProviderConfig,
    AzureModelProviderConfig, BaichuanModelProviderConfig, BasetenModelProviderConfig,
    BedrockModelProviderConfig, CerebrasModelProviderConfig, CloudflareModelProviderConfig,
    CohereModelProviderConfig, CopilotModelProviderConfig, CustomModelProviderConfig,
    DeepinfraModelProviderConfig, DeepmystModelProviderConfig, DeepseekModelProviderConfig,
    DoubaoModelProviderConfig, FireworksModelProviderConfig, FriendliModelProviderConfig,
    GeminiCliModelProviderConfig, GeminiModelProviderConfig, GlmModelProviderConfig,
    GroqModelProviderConfig, HuggingfaceModelProviderConfig, HunyuanModelProviderConfig,
    HyperbolicModelProviderConfig, KiloCliModelProviderConfig, LeptonModelProviderConfig,
    LitellmModelProviderConfig, LlamacppModelProviderConfig, LmstudioModelProviderConfig,
    MinimaxModelProviderConfig, MistralModelProviderConfig, MoonshotModelProviderConfig,
    NebiusModelProviderConfig, NovitaModelProviderConfig, NscaleModelProviderConfig,
    NvidiaModelProviderConfig, OllamaModelProviderConfig, OpenAIModelProviderConfig,
    OpenRouterModelProviderConfig, OpencodeModelProviderConfig, OsaurusModelProviderConfig,
    OvhModelProviderConfig, PerplexityModelProviderConfig, QianfanModelProviderConfig,
    QwenModelProviderConfig, RekaModelProviderConfig, SambanovaModelProviderConfig,
    SglangModelProviderConfig, SiliconflowModelProviderConfig, StepfunModelProviderConfig,
    SyntheticModelProviderConfig, TelnyxModelProviderConfig, TogetherModelProviderConfig,
    VeniceModelProviderConfig, VercelModelProviderConfig, VllmModelProviderConfig,
    XaiModelProviderConfig, YiModelProviderConfig, ZaiModelProviderConfig,
};
pub use traits::HasPropKind;
pub use traits::PropFieldInfo;
pub use traits::PropKind;
pub use traits::SecretFieldInfo;

// Property helpers — single source of truth in zeroclaw-config.
#[cfg(feature = "schema-export")]
pub use zeroclaw_config::helpers::enum_variants;
pub use zeroclaw_config::helpers::{
    make_prop_field, route_hashmap_path, serde_get_prop, serde_set_prop,
};
