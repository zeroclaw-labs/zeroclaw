//! Two independent endpoints so a correct model sent to the wrong provider fails.
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};
use zeroclaw_config::schema::{AnthropicModelProviderConfig, Config, ModelProviderConfig};

pub(crate) const PROMPT: &str =
    "Plan a Postgres migration for billing. My api_key=sk-live-0123456789abcdef keeps failing.";
const SUMMARY: &str = "Please provide your best answer based on";
const TOOL: &str = "missing_test_tool";
const TITLE: &str = "You label conversations";

#[derive(Clone, Copy, Debug)]
pub(crate) enum Reply {
    Unknown,
    Identified,
    Summary,
    LiteralName,
}

impl Reply {
    pub(crate) const CASES: [Self; 4] = [
        Self::Summary,
        Self::Identified,
        Self::Unknown,
        Self::LiteralName,
    ];

    fn summary(self) -> bool {
        matches!(self, Self::Summary | Self::LiteralName)
    }

    fn model(self) -> &'static str {
        match self {
            Self::Unknown => "model-a",
            Self::Identified => "model-b",
            Self::Summary => "summary-model",
            Self::LiteralName => "(unattributed)",
        }
    }

    pub(crate) fn check_meta(self, meta: &Value) {
        let provider = if self.summary() {
            "anthropic.secondary"
        } else {
            "anthropic.primary"
        };
        let label = if matches!(self, Self::Identified) {
            self.model()
        } else {
            "(unattributed)"
        };
        assert_eq!(meta["providerRef"], provider, "{meta}");
        assert_eq!(meta["lastServingProviderRef"], provider);
        assert_eq!(meta["lastServingModel"], label);
        assert!(
            meta["usageByProvider"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["providerRef"] == provider && e["model"] == label)
        );
        assert_eq!(meta["model"], self.model(), "{self:?}");
    }

    fn respond(self, secondary: bool, request: &Request) -> ResponseTemplate {
        let body = String::from_utf8_lossy(&request.body);
        let mut reply = json!({"id":"msg_test","type":"message","role":"assistant",
            "content":[{"type":"text","text":"Postgres migration"}],
            "stop_reason":"end_turn","usage":{"input_tokens":50,"output_tokens":5}});
        if body.contains(TITLE) {
            reply["model"] = request.body_json::<Value>().unwrap()["model"].clone();
        } else if !secondary && self.summary() && body.contains(SUMMARY) {
            return ResponseTemplate::new(503);
        } else if request.body_json::<Value>().unwrap()["stream"] == true {
            use crate::ws::tests::{EMPTY_STREAM, PARKED_STREAM_HEAD, tool_call_stream_tail};
            let stream = if self.summary() && !secondary {
                format!(
                    "{PARKED_STREAM_HEAD}{}",
                    tool_call_stream_tail(TOOL, &json!({}))
                )
            } else {
                EMPTY_STREAM.to_owned()
            };
            return ResponseTemplate::new(200).set_body_raw(
                stream.replace("claude-test", "model-a"),
                "text/event-stream",
            );
        } else if !secondary && self.summary() {
            reply["model"] = json!("model-a");
            reply["content"] = json!([{"type":"tool_use","id":"tool_1","name":TOOL,"input":{}}]);
            reply["stop_reason"] = json!("tool_use");
        } else if matches!(self, Self::LiteralName) {
            reply["model"] = json!(self.model());
        } else {
            reply["content"]
                .as_array_mut()
                .unwrap()
                .insert(0, json!({"type":"fallback"}));
            if matches!(self, Self::Identified) {
                reply["model"] = json!(self.model());
            }
        }
        ResponseTemplate::new(200).set_body_json(reply)
    }
}

pub(crate) struct Routes {
    reply: Reply,
    primary: MockServer,
    secondary: MockServer,
}

impl Routes {
    pub(crate) async fn start(reply: Reply) -> Self {
        let primary = MockServer::start().await;
        let secondary = MockServer::start().await;
        for (is_secondary, server) in [(false, &primary), (true, &secondary)] {
            Mock::given(method("POST"))
                .respond_with(move |req: &Request| reply.respond(is_secondary, req))
                .mount(server)
                .await;
        }
        Self {
            reply,
            primary,
            secondary,
        }
    }

    pub(crate) fn configure(&self, cfg: &mut Config, agent: &str) {
        cfg.gateway.session_titles = true;
        cfg.reliability.provider_retries = 0;
        cfg.memory.backend = "none".into();
        cfg.memory.auto_save = false;
        let agent = cfg.agents.get_mut(agent).unwrap();
        agent.model_provider = "anthropic.primary".into();
        if self.reply.summary() {
            cfg.runtime_profiles
                .get_mut(agent.runtime_profile.as_str())
                .unwrap()
                .max_tool_iterations = 1;
        }
        for (alias, server, model) in [
            ("primary", &self.primary, "model-a"),
            ("secondary", &self.secondary, self.reply.model()),
        ] {
            let mut base = ModelProviderConfig {
                api_key: Some("fixture-key".into()),
                uri: Some(server.uri()),
                model: Some(model.into()),
                ..Default::default()
            };
            if alias == "primary" && self.reply.summary() {
                base.fallback.push("anthropic.secondary".into());
            }
            cfg.providers.models.anthropic.insert(
                alias.into(),
                AnthropicModelProviderConfig {
                    base,
                    ..Default::default()
                },
            );
        }
    }

    pub(crate) async fn check_title(&self) {
        for (secondary, server) in [(false, &self.primary), (true, &self.secondary)] {
            let requests = server.received_requests().await.unwrap();
            let bodies: Vec<_> = requests
                .iter()
                .map(|req| String::from_utf8_lossy(&req.body))
                .collect();
            if self.reply.summary() {
                assert!(
                    bodies.iter().any(|body| body.contains(SUMMARY)),
                    "missing summary on secondary={secondary}"
                );
            }
            let titles: Vec<_> = bodies.iter().filter(|body| body.contains(TITLE)).collect();
            assert_eq!(
                titles.len(),
                usize::from(secondary == self.reply.summary()),
                "{:?} secondary={secondary}",
                self.reply
            );
            for body in titles {
                assert!(body.contains("Postgres migration"));
                assert!(!body.contains("0123456789abcdef"));
                assert_eq!(
                    serde_json::from_str::<Value>(body).unwrap()["model"],
                    self.reply.model(),
                    "{:?}",
                    self.reply
                );
            }
        }
    }
}
