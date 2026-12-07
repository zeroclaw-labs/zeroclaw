use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::task_local;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::tool::Tool;
use zeroclaw_config::schema::{MultimodalConfig, PacingConfig, SkillImprovementConfig};
use zeroclaw_providers::{ChatMessage, ModelProvider};

use crate::observability::Observer;
use crate::tools::skill_manage::{SkillManageTool, SkillViewTool, SkillsListTool};

const REVIEW_PROMPT: &str = include_str!("review_prompt.md");

task_local! {
    /// Set inside the review fork so a *nested* `maybe_run_skill_review` call
    /// returns immediately. Without this, a review fork that itself triggers
    /// the post-turn hook would recurse and burn LLM tokens until it timed out.
    static SKILL_REVIEW_ACTIVE: ();
}

#[allow(clippy::too_many_arguments)]
pub async fn maybe_run_skill_review(
    // Full config, for resolving the configured `vision_model_provider`'s
    // alias-specific options on the review fork's vision route. `None` on
    // configless (test) paths; the production caller (`run`) threads `Some`.
    full_config: Option<&zeroclaw_config::schema::Config>,
    workspace_dir: PathBuf,
    config: SkillImprovementConfig,
    allow_scripts: bool,
    history: Vec<ChatMessage>,
    failed_slugs: Vec<String>,
    provider: &dyn ModelProvider,
    provider_name: &str,
    model_name: &str,
    // Sampling temperature for the review fork. Callers pass the same value
    // the parent turn used (the agent's provider temperature, thinking-adjusted),
    // so `None` keeps the field off the wire for models that reject it.
    temperature: Option<f64>,
    observer: &dyn Observer,
    multimodal: &MultimodalConfig,
    pacing: &PacingConfig,
    max_tool_result_chars: usize,
    context_token_budget: usize,
    cancellation_token: Option<&CancellationToken>,
    agent_alias: Option<&str>,
    // The capabilities and principal of the turn under review. The review
    // loop reuses that turn's provider and history, so a provider change it
    // makes itself (the vision route for an image in the history) must ask
    // the same source.
    capability_binding: Option<&crate::composition::BoundCapabilities>,
) -> anyhow::Result<String> {
    if !config.enabled {
        return Ok(String::new());
    }
    if SKILL_REVIEW_ACTIVE.try_with(|()| ()).is_ok() {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "Skill review: recursion guard tripped, skipping nested review"
        );
        return Ok(String::new());
    }
    if !should_trigger(&history, config.nudge_interval_iterations) {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({
                    "iters": count_tool_iterations(&history),
                    "threshold": config.nudge_interval_iterations,
                })
            ),
            "Skill review: iteration budget not reached, skipping"
        );
        return Ok(String::new());
    }

    let review_tools = build_review_tools(workspace_dir.clone(), config.clone(), allow_scripts);
    // Seal the fixed 3-tool review harness through the one assembly seam so the
    // engine receives a `ScopedToolRegistry` like every other turn path. The
    // policy is `SecurityPolicy::default()` (no allow/deny lists), which makes
    // `assemble`'s built-in filter a provable identity over the harness tools -
    // the review sub-turn still sees exactly those 3 tools (`skills_list`,
    // `skill_view`, `skill_manage`), reproducing today's unfiltered behavior. A
    // real agent policy (`for_agent`) is deliberately NOT used: it could drop a
    // skill tool and would only be probably-neutral. Every assembly divergence
    // is off (no peripherals, no MCP, no skills, no memory strip), so `config` /
    // `agent_alias` are never read beyond satisfying the signature.
    let review_default_config = zeroclaw_config::schema::Config::default();
    let review_config_ref = full_config.unwrap_or(&review_default_config);
    let review_alias = agent_alias.unwrap_or("default");
    let review_security = Arc::new(zeroclaw_config::policy::SecurityPolicy::default());
    let assembled_review =
        crate::tools::scoped::ScopedToolRegistry::assemble(crate::tools::scoped::ScopedAssembly {
            config: review_config_ref,
            agent_alias: review_alias,
            security: &review_security,
            built: crate::tools::AllToolsResult::from_prebuilt_tools(review_tools),
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;
    let tools = assembled_review.registry;
    let review_input = build_review_input(&failed_slugs);

    let mut review_history = history;
    review_history.push(ChatMessage::user(&review_input));

    let receipts: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let turn_id = zeroclaw_api::session_events::capture::current_engine_turn_id()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    // The review fork owns a fresh transcript: no prior trim ran, so no
    // crumb exists and none can outlive this scoped loop.
    let mut fork_crumb_present = false;

    // The tool loop can compact/trim `review_history` in place (hard-cap and
    // reported-budget trimming both shrink the history vec during the loop).
    // A slice taken from a pre-loop length would then be out of range, so we
    // capture the fork's appended messages into a separate, append-only vec
    // instead of slicing `review_history` after the fact.
    let mut fork_messages: Vec<ChatMessage> = Vec::new();

    let result = SKILL_REVIEW_ACTIVE
        .scope((), async {
            crate::agent::loop_::run_tool_call_loop(crate::agent::loop_::ToolLoop {
                served_route_sink: None,
                sop_reassembly: None,
                capability_binding,
                exec: crate::agent::loop_::ResolvedAgentExecution::resolve(
                    crate::agent::loop_::ResolvedModelAccess {
                        model_provider: provider,
                        provider_name,
                        model: model_name,
                        dispatch_model: model_name,
                        temperature,
                    },
                    crate::agent::loop_::ResolvedIo {
                        tools_registry: &tools,
                        observer,
                        // low so the fork doesn't ramble
                        silent: true,
                        approval: None,
                        multimodal_config: multimodal,
                        config: full_config,
                        hooks: None,
                        activated_tools: None,
                        model_switch_callback: None,
                        receipt_generator: None,
                        // `None` on purpose: the review loop's latest user
                        // message is the runtime-synthesized review prompt,
                        // never a user-authored marker, so the gate takes no
                        // branch here and any marker-shaped tool-result echo
                        // fails closed to the placeholder degrade instead of
                        // probing the filesystem.
                        security: None,
                    },
                    crate::agent::loop_::ResolvedRuntimeKnobs {
                        max_tool_iterations: config.max_review_iterations as usize,
                        excluded_tools: &[],
                        dedup_exempt_tools: &[],
                        pacing,
                        strict_tool_parsing: false,
                        // lenient for the restricted fork
                        parallel_tools: false,
                        // sequential for the mutation-capable fork
                        max_tool_result_chars,
                        // The fork reviews the parent's tool usage, so the
                        // parent's tool rows must reach the reviewing model.
                        keep_tool_context_turns: usize::MAX,
                        context_limits: full_config.zip(agent_alias).map_or_else(
                            || {
                                zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(
                                    context_token_budget,
                                )
                            },
                            |(config, alias)| {
                                config.resolved_context_limits_for_route(
                                    alias,
                                    provider_name,
                                    model_name,
                                )
                            },
                        ),
                        context_limits_resolver: None,
                        knobs: &crate::agent::loop_::LoopKnobs::default(),
                    },
                ),
                history: &mut review_history,
                // The review fork owns a fresh transcript: no prior trim ran,
                // so no crumb exists and none can outlive this scoped loop.
                history_has_trim_breadcrumb: &mut fork_crumb_present,
                injected_memory_preamble: &mut None,
                // no human in the loop here
                channel_name: "skill_review",
                channel_reply_target: None,
                cancellation_token: cancellation_token.cloned(),
                on_delta: None,
                shared_budget: None,
                channel: None,
                collected_receipts: Some(&receipts),
                event_tx: None,
                steering: None,
                new_messages_out: Some(&mut fork_messages),
                image_cache: None,
                // Phase 1: stamp Internal/Trusted. Per-transport
                // stamping lands in a later phase.
                memory: None,
                ingress: zeroclaw_api::ingress::IngressContext::sub_turn(),
                agent_alias,
                parent_agent_alias: None,
                turn_id: &turn_id,
            })
            .await
        })
        .await;

    if let Some(capture) = zeroclaw_api::session_events::capture::current_provider_admission() {
        use zeroclaw_api::session_events::capture::{ContextSnapshot, ContextTransformIntent};
        let transform = capture
            .begin_context_transform(ContextTransformIntent {
                reason_key: "skill_review_context".into(),
                algorithm_version: "skill-review/v1".into(),
                budget: 0,
            })
            .await?
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail),
                    "native_skill_review_context_capture_missing"
                );
                anyhow::Error::msg("native skill review context capture missing")
            })?;
        transform
            .complete_snapshot(ContextSnapshot {
                messages: review_history
                    .into_iter()
                    .map(zeroclaw_api::model_provider::ConversationMessage::Chat)
                    .collect(),
                history_has_trim_breadcrumb: Some(fork_crumb_present),
            })
            .await?;
    }

    match result {
        Ok(final_text) => {
            let summary = summarize_actions(&receipts, &fork_messages, &final_text);
            if !summary.is_empty() {
                println!(
                    "{}",
                    crate::i18n::get_required_cli_string_with_args(
                        "cli-skills-review-summary",
                        &[("summary", &summary)],
                    )
                );
            }
            Ok(final_text)
        }
        Err(e) => {
            if zeroclaw_api::session_events::capture::current_provider_admission().is_some() {
                return Err(e);
            }
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{e}")})),
                "Skill review fork failed"
            );
            Ok(String::new())
        }
    }
}

fn build_review_tools(
    workspace_dir: PathBuf,
    config: SkillImprovementConfig,
    allow_scripts: bool,
) -> Vec<Box<dyn Tool>> {
    let wd = Arc::new(workspace_dir);
    vec![
        Box::new(SkillsListTool::new((*wd).clone())),
        Box::new(SkillViewTool::new((*wd).clone())),
        Box::new(SkillManageTool::new((*wd).clone(), config, allow_scripts)),
    ]
}

fn build_review_input(failed_slugs: &[String]) -> String {
    let hint = if failed_slugs.is_empty() {
        "Hint: no skill executions failed this session.".to_string()
    } else {
        format!(
            "Hint: these skills FAILED this session — investigate before patching: {}",
            failed_slugs.join(", ")
        )
    };
    format!("{REVIEW_PROMPT}\n\n---\n\n{hint}\n")
}

/// `nudge_interval_iterations == 0` disables iteration-based triggering.
/// Otherwise, count completed tool rounds in history and fire once the
/// threshold is crossed.
pub(crate) fn should_trigger(history: &[ChatMessage], threshold: u32) -> bool {
    if threshold == 0 {
        return false;
    }
    count_tool_iterations(history) >= threshold as usize
}

/// Native tool delivery stores one `role == "tool"` message per completed
/// call. Prompt-mode providers (XML `<tool_call>` text instead of native tool calls)
/// have no tool role: a whole round comes back as one `user` message that
/// starts with the `[Tool results]` carrier prefix. Count those too, or the
/// review never fires for providers without native tool calling.
fn count_tool_iterations(history: &[ChatMessage]) -> usize {
    history
        .iter()
        .filter(|m| {
            m.role == "tool"
                || (m.role == "user"
                    && zeroclaw_api::tool_carrier::is_prompt_tool_carrier(&m.content))
        })
        .count()
}

fn summarize_actions(
    receipts: &Mutex<Vec<String>>,
    fork_history: &[ChatMessage],
    final_text: &str,
) -> String {
    let receipts = receipts.lock().ok();
    let actions: Vec<String> = receipts
        .as_ref()
        .map(|v| v.iter().filter_map(|r| extract_action_summary(r)).collect())
        .unwrap_or_default();

    if !actions.is_empty() {
        return actions.join(" · ");
    }

    // The fork passes `collected_receipts` but `run_tool_call_loop` does not
    // populate it without a receipt generator. Fall back to the tool-result
    // messages produced by the review fork itself (not the parent turn).
    let from_history: Vec<String> = fork_history
        .iter()
        .filter(|m| m.role == "tool")
        .filter_map(|m| extract_action_summary(&m.content))
        .collect();
    if !from_history.is_empty() {
        return from_history.join(" · ");
    }

    let trimmed = final_text.trim();
    if trimmed.eq_ignore_ascii_case("nothing to save.") || trimmed.is_empty() {
        return String::new();
    }
    let first_line = trimmed.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        String::new()
    } else {
        // Use floor_char_boundary to avoid panicking on multi-byte chars.
        let max = 80.min(first_line.len());
        let end = first_line.floor_char_boundary(max);
        first_line[..end].to_string()
    }
}

fn extract_action_summary(receipt: &str) -> Option<String> {
    let lower = receipt.to_lowercase();
    let verb = if lower.contains("patched skill") {
        "patched"
    } else if lower.contains("wrote") && lower.contains("for skill") {
        "wrote file for"
    } else if lower.contains("archived skill") {
        "archived"
    } else {
        return None;
    };
    let slug = extract_quoted_slug(receipt)?;
    Some(format!("{verb} {slug}"))
}

fn extract_quoted_slug(s: &str) -> Option<String> {
    let start = s.find('\'')?;
    let rest = &s[start + 1..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            timestamp: None,
            tool_calls: Vec::new(),
            tool_result: None,
            reasoning_content: None,
            role: role.into(),
            ..ChatMessage::user(content)
        }
    }

    #[test]
    fn count_tool_iterations_counts_only_tool_role() {
        let history = vec![
            msg("system", "..."),
            msg("user", "go"),
            msg("assistant", "..."),
            msg("tool", "ok"),
            msg("assistant", "..."),
            msg("tool", "ok"),
        ];
        assert_eq!(count_tool_iterations(&history), 2);
    }

    #[test]
    fn count_tool_iterations_counts_prompt_mode_tool_result_carriers() {
        let history = vec![
            msg("system", "..."),
            msg("user", "go"),
            msg("assistant", "<tool_call>{}</tool_call>"),
            msg(
                "user",
                "[Tool results]\n[Tool attachments: 0]\n<tool_result>a</tool_result>",
            ),
            msg("assistant", "<tool_call>{}</tool_call>"),
            msg(
                "user",
                "[Tool results]\n[Tool attachments: 0]\n<tool_result>b</tool_result>",
            ),
            msg("user", "a plain follow-up question"),
        ];
        assert_eq!(count_tool_iterations(&history), 2);
        assert!(should_trigger(&history, 2));
        assert!(!should_trigger(&history, 3));
    }

    #[test]
    fn count_ignores_assistant_messages_that_start_with_carrier_prefix() {
        let history = vec![
            msg("assistant", "[Tool results]\nquoted by the model"),
            msg("user", "[Tool results]\nreal round"),
        ];
        assert_eq!(count_tool_iterations(&history), 1);
    }

    #[test]
    fn count_mixes_native_and_prompt_mode_rounds() {
        let history = vec![
            msg("tool", "native result"),
            msg("assistant", "<tool_call>{}</tool_call>"),
            msg("user", "[Tool results]\nprompt round"),
            msg("tool", "native result"),
            msg("user", "plain user text"),
        ];
        assert_eq!(count_tool_iterations(&history), 3);
        assert!(should_trigger(&history, 3));
        assert!(!should_trigger(&history, 4));
    }

    #[test]
    fn should_trigger_zero_threshold_disables() {
        let history = vec![msg("tool", "ok"); 10];
        assert!(!should_trigger(&history, 0));
    }

    #[test]
    fn should_trigger_fires_at_threshold() {
        let history = vec![msg("tool", "ok"); 10];
        assert!(should_trigger(&history, 10));
    }

    #[test]
    fn should_trigger_holds_below_threshold() {
        let history = vec![msg("tool", "ok"); 9];
        assert!(!should_trigger(&history, 10));
    }

    #[test]
    fn build_review_input_includes_failure_hint_when_present() {
        let input = build_review_input(&["deploy".to_string(), "test-runner".to_string()]);
        assert!(input.contains("FAILED"));
        assert!(input.contains("deploy"));
        assert!(input.contains("test-runner"));
    }

    #[test]
    fn build_review_input_says_no_failures_when_empty() {
        let input = build_review_input(&[]);
        assert!(input.to_lowercase().contains("no skill executions failed"));
    }

    #[test]
    fn build_review_input_references_skill_md() {
        let input = build_review_input(&[]);
        assert!(input.contains("SKILL.md"));
        assert!(!input.contains("SKILL.toml"));
    }

    #[test]
    fn summarize_actions_picks_up_patch_receipts() {
        let receipts = Mutex::new(vec![
            "Patched skill 'deploy'.".to_string(),
            "Wrote references/staging.md for skill 'deploy'.".to_string(),
        ]);
        let summary = summarize_actions(&receipts, &[], "");
        assert!(summary.contains("patched deploy"));
        assert!(summary.contains("wrote file for deploy"));
    }

    #[test]
    fn summarize_actions_empty_for_nothing_to_save() {
        let receipts = Mutex::new(Vec::new());
        let summary = summarize_actions(&receipts, &[], "Nothing to save.");
        assert_eq!(summary, "");
    }

    #[test]
    fn summarize_actions_empty_when_no_receipts_and_no_text() {
        let receipts = Mutex::new(Vec::new());
        let summary = summarize_actions(&receipts, &[], "");
        assert_eq!(summary, "");
    }

    #[test]
    fn summarize_actions_falls_back_to_first_line() {
        let receipts = Mutex::new(Vec::new());
        let summary = summarize_actions(
            &receipts,
            &[],
            "Noted that deploy needs DEPLOY_TOKEN.\nMore details below.",
        );
        assert!(summary.starts_with("Noted that deploy"));
    }

    #[test]
    fn summarize_actions_handles_non_ascii_without_panic() {
        let receipts = Mutex::new(Vec::new());
        // 80+ chars of multi-byte content — must not panic on slicing.
        let text = "あ".repeat(50);
        let summary = summarize_actions(&receipts, &[], &text);
        assert!(!summary.is_empty());
        // Verify it's valid UTF-8 (would have panicked if not).
        let _ = summary.chars().count();
    }

    #[test]
    fn summarize_actions_reads_skill_manage_results_from_history() {
        let receipts = Mutex::new(Vec::new());
        let fork_history = vec![msg(
            "tool",
            "Patched skill 'file-lister' to provide a flat bullet list by default.",
        )];
        let summary = summarize_actions(&receipts, &fork_history, "ignored prose fallback");
        assert_eq!(summary, "patched file-lister");
    }

    #[test]
    fn summarize_actions_ignores_parent_turn_tool_messages() {
        // A parent-turn tool message matching the action parser must not
        // produce a false summary when the review fork itself did nothing.
        let receipts = Mutex::new(Vec::new());
        let fork_history: Vec<ChatMessage> = vec![]; // fork produced no tool messages
        let summary = summarize_actions(&receipts, &fork_history, "Nothing to save.");
        assert_eq!(
            summary, "",
            "parent-turn tool messages must not leak into the summary"
        );
    }

    #[test]
    fn extract_action_summary_handles_archive() {
        let receipt = "Archived skill 'old-thing' to /tmp/...";
        assert_eq!(
            extract_action_summary(receipt),
            Some("archived old-thing".to_string())
        );
    }

    struct RecordingTemperatureProvider {
        temperatures: Mutex<Vec<Option<f64>>>,
    }

    #[async_trait::async_trait]
    impl ModelProvider for RecordingTemperatureProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.temperatures.lock().unwrap().push(temperature);
            Ok("Nothing to save.".into())
        }

        async fn chat(
            &self,
            _request: zeroclaw_providers::ChatRequest<'_>,
            _model: &str,
            temperature: Option<f64>,
        ) -> anyhow::Result<zeroclaw_providers::ChatResponse> {
            self.temperatures.lock().unwrap().push(temperature);
            Ok(zeroclaw_providers::ChatResponse {
                text: Some("Nothing to save.".into()),
                tool_calls: Vec::new(),
                output_blocks: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl zeroclaw_api::attribution::Attributable for RecordingTemperatureProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "RecordingTemperatureProvider"
        }
    }

    async fn review_fork_temperatures(temperature: Option<f64>) -> Vec<Option<f64>> {
        let provider = RecordingTemperatureProvider {
            temperatures: Mutex::new(Vec::new()),
        };
        let workspace = tempfile::TempDir::new().unwrap();
        let review_config = SkillImprovementConfig {
            enabled: true,
            cooldown_secs: 0,
            nudge_interval_iterations: 1,
            max_review_iterations: 2,
        };
        // One completed tool call so should_trigger at threshold 1 fires.
        let history = vec![
            msg("system", "test"),
            msg("user", "hello"),
            msg("assistant", "..."),
            msg("tool", "ok"),
        ];
        maybe_run_skill_review(
            None,
            workspace.path().to_path_buf(),
            review_config,
            false,
            history,
            Vec::new(),
            &provider,
            "mock-provider",
            "mock-model",
            temperature,
            &crate::observability::noop::NoopObserver,
            &MultimodalConfig::default(),
            &PacingConfig::default(),
            0,
            0,
            None,
            None,
            None,
        )
        .await
        .expect("skill review fixture should complete");
        provider.temperatures.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn skill_review_fork_omits_temperature_when_the_parent_turn_did() {
        let seen = review_fork_temperatures(None).await;
        assert!(!seen.is_empty(), "the review fork should call the provider");
        assert!(
            seen.iter().all(|t| t.is_none()),
            "unset parent temperature must stay off the review fork wire, got {seen:?}"
        );
    }

    #[tokio::test]
    async fn skill_review_fork_uses_the_parent_turns_temperature() {
        let seen = review_fork_temperatures(Some(0.7)).await;
        assert!(!seen.is_empty(), "the review fork should call the provider");
        assert!(
            seen.iter().all(|t| *t == Some(0.7)),
            "the review fork must reuse the parent turn temperature, got {seen:?}"
        );
    }
}
