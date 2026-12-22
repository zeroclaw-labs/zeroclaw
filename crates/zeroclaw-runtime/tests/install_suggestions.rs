//! The channel factory is process-global. Keep its synthetic bindings in this test binary.
use std::sync::Arc;

use zeroclaw_api::ingress::TurnOrigin;
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig,
};
use zeroclaw_runtime::agent::loop_::{
    AgentRunOverrides, process_message_with_capabilities, run_with_capabilities,
};
use zeroclaw_runtime::composition::test_support::{
    RecordingProviders, STUB_REPLY, capabilities_with_providers,
};
use zeroclaw_runtime::cron::{
    Schedule, SessionTarget, add_agent_job, scheduler::run_agent_job_with_capabilities,
};

const AGENT: &str = "test-agent";

fn fixture(root: &std::path::Path) -> Config {
    zeroclaw_runtime::install_default_ports();
    let mut config = Config {
        data_dir: root.join("data"),
        config_path: root.join("config.toml"),
        ..Default::default()
    };
    config.skills.install_suggestions.enabled = true;
    config.memory.backend = "none".into();
    config.plugins.enabled = false;
    config.plugins.auto_discover = false;
    config.memory.auto_save = false;
    config
        .risk_profiles
        .insert(AGENT.into(), Default::default());
    config
        .runtime_profiles
        .insert(AGENT.into(), Default::default());
    config.providers.models.openai.insert(
        AGENT.into(),
        OpenAIModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("test-model".into()),
                ..Default::default()
            },
        },
    );
    config.agents.insert(
        AGENT.into(),
        AliasedAgentConfig {
            model_provider: format!("openai.{AGENT}").into(),
            risk_profile: AGENT.into(),
            runtime_profile: AGENT.into(),
            ..Default::default()
        },
    );
    let dir = config.data_dir.join("skills-registry/skills/weekly-report");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.toml"), "[skill]\nname = \"weekly-report\"").unwrap();
    #[cfg(feature = "plugins-wasm")]
    {
        use zeroclaw_plugins::registry::{DEFAULT_REGISTRY_URL, write_cached_registry_index};

        let index = serde_json::from_str(
            r#"{"plugins":[
            {"name":"matrix","version":"1","capabilities":["channel"],
             "url":"https://example.invalid/m"},
            {"name":"discord","version":"0.1.0","capabilities":["channel"],
             "url":"https://example.invalid/d"}
        ]}"#,
        )
        .unwrap();
        write_cached_registry_index(&config.data_dir, DEFAULT_REGISTRY_URL, &index).unwrap();
    }
    config
}

async fn message(config: &Config, origin: TurnOrigin, prompt: &str) -> String {
    Box::pin(process_message_with_capabilities(
        Arc::new(config.clone()),
        capabilities_with_providers(Arc::new(RecordingProviders::default())),
        None,
        AGENT,
        prompt,
        None,
        origin,
        None,
    ))
    .await
    .unwrap()
}

#[tokio::test]
async fn install_suggestions_cannot_complete_an_agent_job() {
    let tmp = tempfile::tempdir().unwrap();
    let config = fixture(tmp.path());
    let security = SecurityPolicy::for_agent(&config, AGENT).unwrap();
    let capabilities = capabilities_with_providers(Arc::new(RecordingProviders::default()));
    for (target, prompt) in [
        #[cfg(feature = "plugins-wasm")]
        (
            SessionTarget::Isolated,
            "Summarize the notes. Do not send to Discord.",
        ),
        #[cfg(not(feature = "plugins-wasm"))]
        (SessionTarget::Isolated, "Prepare the weekly report."),
        (SessionTarget::Main, "Prepare the weekly report."),
    ] {
        let job = add_agent_job(
            &config,
            AGENT,
            None,
            Schedule::Every { every_ms: 60_000 },
            prompt,
            target,
            None,
            None,
            false,
            None,
            false,
        )
        .unwrap();
        let (success, output) = Box::pin(run_agent_job_with_capabilities(
            &config,
            &capabilities,
            &security,
            AGENT,
            &job,
        ))
        .await;
        assert!(
            success && output.contains(STUB_REPLY),
            "success={success}, output={output}"
        );
    }
}

#[tokio::test]
async fn install_suggestions_follow_the_turn_origin_not_the_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let config = fixture(tmp.path());
    let prompt = "[cron:example task] Prepare the weekly report.";
    let answer = Box::pin(run_with_capabilities(
        config.clone(),
        capabilities_with_providers(Arc::new(RecordingProviders::default())),
        None,
        AGENT,
        Some(prompt.into()),
        None,
        None,
        None,
        vec![],
        false,
        None,
        None,
        TurnOrigin::Interactive,
        AgentRunOverrides::default(),
    ))
    .await
    .unwrap();
    assert!(
        answer.contains("zeroclaw skills install weekly-report"),
        "{answer}"
    );
    for origin in [TurnOrigin::Interactive, TurnOrigin::Channel] {
        let reply = message(&config, origin, prompt).await;
        assert!(
            reply.contains("zeroclaw skills install weekly-report"),
            "{origin:?}: {reply}"
        );
    }
    for origin in [
        TurnOrigin::Cron,
        TurnOrigin::Daemon,
        TurnOrigin::SubTurn,
        TurnOrigin::AgentDirect,
    ] {
        let reply = message(&config, origin, "Prepare the weekly report.").await;
        assert!(reply.contains(STUB_REPLY), "{origin:?}: {reply}");
    }
}

#[cfg(feature = "plugins-wasm")]
#[tokio::test]
async fn install_suggestions_only_skip_matching_channel_plugins() {
    use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
    use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};

    struct Matrix;
    impl Attributable for Matrix {
        fn role(&self) -> Role {
            Role::Channel(ChannelKind::Matrix)
        }
        fn alias(&self) -> &str {
            "discord"
        }
    }
    #[async_trait::async_trait]
    impl Channel for Matrix {
        fn name(&self) -> &str {
            "matrix"
        }
        async fn send(&self, _: &SendMessage) -> anyhow::Result<()> {
            panic!("no sends")
        }
        async fn listen(&self, _: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
            panic!("no listeners")
        }
    }
    zeroclaw_runtime::agent::loop_::register_channel_map_fn(Box::new(|config, alias| {
        if config.agent_for_channel("matrix.discord") == Some(alias) {
            [(
                "matrix.discord".into(),
                Arc::new(Matrix) as Arc<dyn Channel>,
            )]
            .into()
        } else {
            Default::default()
        }
    }));
    let tmp = tempfile::tempdir().unwrap();
    let mut config = fixture(tmp.path());
    let origin = TurnOrigin::Interactive;
    assert!(
        message(&config, origin, "Use Matrix")
            .await
            .contains("matrix@1")
    );
    config
        .agents
        .get_mut(AGENT)
        .unwrap()
        .channels
        .push("matrix.discord".into());
    let reply = message(&config, origin, "Use Matrix").await;
    assert!(reply.contains(STUB_REPLY), "{reply}");
    assert!(
        message(&config, origin, "Use Matrix and Discord")
            .await
            .contains("discord@0.1.0")
    );
    let index = serde_json::from_str(
        r#"{"plugins":[{"name":"matrix","version":"2","capabilities":["tool"],
        "url":"https://example.invalid/tool"}]}"#,
    )
    .unwrap();
    zeroclaw_plugins::registry::write_cached_registry_index(
        &config.data_dir,
        zeroclaw_plugins::registry::DEFAULT_REGISTRY_URL,
        &index,
    )
    .unwrap();
    assert!(
        message(&config, origin, "Use Matrix")
            .await
            .contains("matrix@2")
    );
}
