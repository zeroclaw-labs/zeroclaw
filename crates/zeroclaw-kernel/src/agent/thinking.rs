//! Thinking/Reasoning Level Control

// Re-exported from zeroclaw-config.
pub use zeroclaw_config::scattered_types::{ThinkingConfig, ThinkingDisplayMode, ThinkingLevel};

/// Parameters derived from a thinking level, applied to the LLM request.
#[derive(Debug, Clone, PartialEq)]
pub struct ThinkingParams {
    /// Temperature adjustment (added to the base temperature, clamped to 0.0..=2.0).
    pub temperature_adjustment: f64,
    /// Maximum tokens adjustment (added to any existing max_tokens setting).
    pub max_tokens_adjustment: i64,
    /// Optional system prompt prefix injected before the existing system prompt.
    pub system_prompt_prefix: Option<String>,
    /// Native extended thinking parameters, populated when the config enables
    /// native thinking and the level has a `budget_tokens` value.
    pub native_thinking: Option<zeroclaw_config::scattered_types::NativeThinkingParams>,
    /// Per-turn `reasoning_effort` for OpenAI-style providers, scoped as
    /// `zeroclaw_api::REASONING_EFFORT_OVERRIDE`; see
    /// [`ThinkingConfig::reasoning_effort_for`].
    pub reasoning_effort: Option<&'static str>,
    /// Opted-in neutral level, including levels without a token budget.
    /// Provider leaves map this against the model selected for each request.
    pub native_level: Option<ThinkingLevel>,
}

pub fn parse_thinking_directive(message: &str) -> Option<(ThinkingLevel, String)> {
    let trimmed = message.trim_start();
    let after_prefix = trimmed.strip_prefix("/think:")?;

    // Extract the level token (everything between `/think:` and the next whitespace or end).
    let (level_str, rest) = after_prefix
        .split_once(char::is_whitespace)
        .unwrap_or((after_prefix, ""));

    let level = ThinkingLevel::from_str_insensitive(level_str)?;

    let remaining = rest.trim_start().to_string();
    Some((level, remaining))
}

pub fn strip_thinking_directive(message: &str) -> std::borrow::Cow<'_, str> {
    match parse_thinking_directive(message) {
        Some((_, remaining)) => std::borrow::Cow::Owned(remaining),
        None => std::borrow::Cow::Borrowed(message),
    }
}

/// Convert a `ThinkingLevel` into concrete parameters for the LLM request.
pub fn apply_thinking_level(level: ThinkingLevel) -> ThinkingParams {
    match level {
        ThinkingLevel::Off => ThinkingParams {
            temperature_adjustment: -0.2,
            max_tokens_adjustment: -1000,
            system_prompt_prefix: Some(
                "Be extremely concise. Give direct answers without explanation \
                 unless explicitly asked. No preamble."
                    .into(),
            ),
            native_thinking: None,
            reasoning_effort: None,
            native_level: None,
        },
        ThinkingLevel::Minimal => ThinkingParams {
            temperature_adjustment: -0.1,
            max_tokens_adjustment: -500,
            system_prompt_prefix: Some(
                "Be concise and fast. Keep explanations brief. \
                 Prioritize speed over thoroughness."
                    .into(),
            ),
            native_thinking: None,
            reasoning_effort: None,
            native_level: None,
        },
        ThinkingLevel::Low => ThinkingParams {
            temperature_adjustment: -0.05,
            max_tokens_adjustment: 0,
            system_prompt_prefix: Some("Keep reasoning light. Explain only when helpful.".into()),
            native_thinking: None,
            reasoning_effort: None,
            native_level: None,
        },
        ThinkingLevel::Medium => ThinkingParams {
            temperature_adjustment: 0.0,
            max_tokens_adjustment: 0,
            system_prompt_prefix: None,
            native_thinking: None,
            reasoning_effort: None,
            native_level: None,
        },
        ThinkingLevel::High => ThinkingParams {
            temperature_adjustment: 0.05,
            max_tokens_adjustment: 1000,
            system_prompt_prefix: Some(
                "Think step by step. Provide thorough analysis and \
                 consider edge cases before answering."
                    .into(),
            ),
            native_thinking: None,
            reasoning_effort: None,
            native_level: None,
        },
        ThinkingLevel::Max => ThinkingParams {
            temperature_adjustment: 0.1,
            max_tokens_adjustment: 2000,
            system_prompt_prefix: Some(
                "Think very carefully and exhaustively. Break down the problem \
                 into sub-problems, consider all angles, verify your reasoning, \
                 and provide the most thorough analysis possible."
                    .into(),
            ),
            native_thinking: None,
            reasoning_effort: None,
            native_level: None,
        },
    }
}

/// Convert a `ThinkingLevel` into parameters, resolving native extended
/// thinking from the provided config.
pub fn apply_thinking_level_with_config(
    level: ThinkingLevel,
    config: &ThinkingConfig,
) -> ThinkingParams {
    use zeroclaw_config::scattered_types::{MAX_BUDGET_TOKENS, MIN_BUDGET_TOKENS};
    let mut params = apply_thinking_level(level);
    params.reasoning_effort = config.reasoning_effort_for(level);
    params.native_level = config.native_thinking.then_some(level);
    if config.native_thinking
        && let Some(budget) = config.budget_tokens_for(level)
    {
        let clamped = budget.clamp(MIN_BUDGET_TOKENS, MAX_BUDGET_TOKENS);
        if clamped != budget {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_attrs(::serde_json::json!({
                        "requested": budget,
                        "clamped": clamped,
                        "min": MIN_BUDGET_TOKENS,
                        "max": MAX_BUDGET_TOKENS
                    })),
                "budget_tokens outside accepted range; clamping"
            );
        }
        params.native_thinking = Some(zeroclaw_config::scattered_types::NativeThinkingParams {
            budget_tokens: clamped,
            display: config.display.to_display(),
        });
    }
    params
}

impl ThinkingParams {
    /// Run `future` with these native thinking parameters and per-turn
    /// reasoning effort scoped for the providers it calls.
    pub fn scope<F: std::future::Future>(
        &self,
        future: F,
    ) -> impl std::future::Future<Output = F::Output> + use<F> {
        scope_native_thinking(self, future)
    }
}

/// Bind budget, neutral level and reasoning effort from one resolved selection to a turn.
/// Separate carriers preserve budget-provider behavior for budgetless levels.
pub fn scope_native_thinking<F: std::future::Future>(
    params: &ThinkingParams,
    future: F,
) -> impl std::future::Future<Output = F::Output> + use<F> {
    zeroclaw_api::NATIVE_THINKING_OVERRIDE.scope(
        params.native_thinking,
        zeroclaw_api::NATIVE_THINKING_LEVEL.scope(
            params.native_level,
            zeroclaw_api::REASONING_EFFORT_OVERRIDE.scope(params.reasoning_effort, future),
        ),
    )
}

pub fn resolve_thinking_level(
    inline_directive: Option<ThinkingLevel>,
    session_override: Option<ThinkingLevel>,
    config: &ThinkingConfig,
) -> ThinkingLevel {
    inline_directive
        .or(session_override)
        .unwrap_or(config.default_level)
}

pub(crate) async fn restore_session_thinking_override() -> anyhow::Result<Option<ThinkingLevel>> {
    use zeroclaw_api::session_events::capture::{
        ModelOverrideSelection, current_session_execution,
    };
    let Some(port) = current_session_execution() else {
        return Ok(None);
    };
    let level = match port.restore_model_override().await? {
        Some(ModelOverrideSelection::Set { thinking, .. })
        | Some(ModelOverrideSelection::Inherit { thinking }) => thinking,
        _ => None,
    };
    level
        .map(|level| {
            ThinkingLevel::from_str_insensitive(&level).ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail),
                    "invalid_native_thinking_selection"
                );
                anyhow::Error::msg("invalid native thinking selection")
            })
        })
        .transpose()
}

/// Clamp a temperature value to the valid range `[0.0, 2.0]`.
pub fn clamp_temperature(temp: f64) -> f64 {
    temp.clamp(0.0, 2.0)
}

/// Validate thinking config at startup. Call once during agent
/// initialization to warn about unrecognized budget_tokens keys.
pub fn validate_thinking_config(config: &ThinkingConfig) {
    config.warn_unknown_budget_keys();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_level_is_independent_of_the_existing_budget_policy() {
        let config = ThinkingConfig {
            native_thinking: true,
            ..ThinkingConfig::default()
        };
        for level in [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Max,
        ] {
            let params = apply_thinking_level_with_config(level, &config);
            assert_eq!(params.native_level, Some(level));
            assert_eq!(
                params
                    .native_thinking
                    .map(|thinking| thinking.budget_tokens),
                config.budget_tokens_for(level),
            );
            assert_eq!(
                apply_thinking_level_with_config(level, &ThinkingConfig::default()).native_level,
                None,
            );
        }
    }

    #[tokio::test]
    async fn concurrent_native_scopes_keep_budgetless_levels_isolated_and_restore_parent() {
        let config = ThinkingConfig {
            native_thinking: true,
            ..ThinkingConfig::default()
        };
        let parent = apply_thinking_level_with_config(ThinkingLevel::High, &config);
        let low = apply_thinking_level_with_config(ThinkingLevel::Low, &config);
        let off = apply_thinking_level_with_config(ThinkingLevel::Off, &config);
        scope_native_thinking(&parent, async {
            tokio::join!(
                scope_native_thinking(&low, async {
                    tokio::task::yield_now().await;
                    assert_eq!(
                        zeroclaw_api::current_native_thinking_level(),
                        Some(ThinkingLevel::Low)
                    );
                    assert_eq!(
                        zeroclaw_api::NATIVE_THINKING_OVERRIDE.with(|value| *value),
                        None
                    );
                }),
                scope_native_thinking(&off, async {
                    tokio::task::yield_now().await;
                    assert_eq!(
                        zeroclaw_api::current_native_thinking_level(),
                        Some(ThinkingLevel::Off)
                    );
                    assert_eq!(
                        zeroclaw_api::NATIVE_THINKING_OVERRIDE.with(|value| *value),
                        None
                    );
                }),
            );
            assert_eq!(
                zeroclaw_api::current_native_thinking_level(),
                Some(ThinkingLevel::High)
            );
            assert_eq!(
                zeroclaw_api::NATIVE_THINKING_OVERRIDE.with(|value| *value),
                parent.native_thinking
            );
        })
        .await;
        assert_eq!(zeroclaw_api::current_native_thinking_level(), None);
    }

    // ── ThinkingLevel parsing ────────────────────────────────────

    #[test]
    fn thinking_level_from_str_canonical_names() {
        assert_eq!(
            ThinkingLevel::from_str_insensitive("off"),
            Some(ThinkingLevel::Off)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("minimal"),
            Some(ThinkingLevel::Minimal)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("low"),
            Some(ThinkingLevel::Low)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("medium"),
            Some(ThinkingLevel::Medium)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("high"),
            Some(ThinkingLevel::High)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("max"),
            Some(ThinkingLevel::Max)
        );
    }

    #[test]
    fn thinking_level_from_str_aliases() {
        assert_eq!(
            ThinkingLevel::from_str_insensitive("none"),
            Some(ThinkingLevel::Off)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("min"),
            Some(ThinkingLevel::Minimal)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("med"),
            Some(ThinkingLevel::Medium)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("default"),
            Some(ThinkingLevel::Medium)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("maximum"),
            Some(ThinkingLevel::Max)
        );
    }

    #[test]
    fn thinking_level_from_str_case_insensitive() {
        assert_eq!(
            ThinkingLevel::from_str_insensitive("HIGH"),
            Some(ThinkingLevel::High)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("Max"),
            Some(ThinkingLevel::Max)
        );
        assert_eq!(
            ThinkingLevel::from_str_insensitive("OFF"),
            Some(ThinkingLevel::Off)
        );
    }

    #[test]
    fn thinking_level_from_str_invalid_returns_none() {
        assert_eq!(ThinkingLevel::from_str_insensitive("turbo"), None);
        assert_eq!(ThinkingLevel::from_str_insensitive(""), None);
        assert_eq!(ThinkingLevel::from_str_insensitive("super-high"), None);
    }

    // ── Directive parsing ────────────────────────────────────────

    #[test]
    fn parse_directive_extracts_level_and_remaining_message() {
        let result = parse_thinking_directive("/think:high What is Rust?");
        assert!(result.is_some());
        let (level, remaining) = result.unwrap();
        assert_eq!(level, ThinkingLevel::High);
        assert_eq!(remaining, "What is Rust?");
    }

    #[test]
    fn parse_directive_handles_directive_only() {
        let result = parse_thinking_directive("/think:off");
        assert!(result.is_some());
        let (level, remaining) = result.unwrap();
        assert_eq!(level, ThinkingLevel::Off);
        assert_eq!(remaining, "");
    }

    #[test]
    fn parse_directive_strips_leading_whitespace() {
        let result = parse_thinking_directive("  /think:low  Tell me about Rust");
        assert!(result.is_some());
        let (level, remaining) = result.unwrap();
        assert_eq!(level, ThinkingLevel::Low);
        assert_eq!(remaining, "Tell me about Rust");
    }

    #[test]
    fn parse_directive_returns_none_for_no_directive() {
        assert!(parse_thinking_directive("Hello world").is_none());
        assert!(parse_thinking_directive("").is_none());
        assert!(parse_thinking_directive("/think").is_none());
    }

    #[test]
    fn parse_directive_returns_none_for_invalid_level() {
        assert!(parse_thinking_directive("/think:turbo What?").is_none());
    }

    #[test]
    fn parse_directive_not_triggered_mid_message() {
        assert!(parse_thinking_directive("Hello /think:high world").is_none());
    }

    // ── strip_thinking_directive ──────────────────────────────────

    #[test]
    fn strip_directive_returns_remainder_when_directive_present() {
        assert_eq!(
            strip_thinking_directive("/think:high What is Rust?"),
            "What is Rust?"
        );
        assert_eq!(strip_thinking_directive("/think:off"), "");
        assert_eq!(strip_thinking_directive("  /think:low  body"), "body");
    }

    #[test]
    fn strip_directive_is_noop_when_directive_absent() {
        // Borrows the input slice (Cow::Borrowed) to avoid cloning when no
        // directive is present — callers in the per-turn tool-filter path
        // care about this because they forward the result straight to
        // `compute_excluded_mcp_tools` which only reads it.
        let input = "Hello /think:high world";
        let out = strip_thinking_directive(input);
        assert!(matches!(out, std::borrow::Cow::Borrowed(_)));
        assert_eq!(out.as_ref(), "Hello /think:high world");
    }

    #[test]
    fn strip_directive_preserves_invalid_level_input_unchanged() {
        assert_eq!(
            strip_thinking_directive("/think:turbo search"),
            "/think:turbo search"
        );
    }

    #[test]
    fn strip_directive_yields_same_tool_filter_signal_as_stripped_caller() {
        // Operator configured keyword "high" in a dynamic tool_filter_group.
        let raw = "/think:high please look up data";
        let stripped = strip_thinking_directive(raw).into_owned();

        let msg_lower_raw = raw.to_ascii_lowercase();
        let msg_lower_stripped = stripped.to_ascii_lowercase();
        let raw_matches = msg_lower_raw.contains("high");
        let stripped_matches = msg_lower_stripped.contains("high");
        assert!(
            raw_matches,
            "raw message contains the keyword (the bug case)"
        );
        assert!(
            !stripped_matches,
            "stripped message no longer contains the keyword"
        );

        // The fix: prompt-construction callers must pass the stripped
        // message so both sides agree on the keyword presence.
        let prompt_filter_view = strip_thinking_directive(raw);
        let request_filter_view = stripped.as_str();
        assert_eq!(
            prompt_filter_view.as_ref(),
            request_filter_view,
            "prompt-side and request-side filter inputs must be identical after the fix",
        );
        assert!(!prompt_filter_view.to_ascii_lowercase().contains("high"));
    }

    // ── Level application ────────────────────────────────────────

    #[test]
    fn apply_thinking_level_off_is_concise() {
        let params = apply_thinking_level(ThinkingLevel::Off);
        assert!(params.temperature_adjustment < 0.0);
        assert!(params.max_tokens_adjustment < 0);
        assert!(params.system_prompt_prefix.is_some());
        assert!(
            params
                .system_prompt_prefix
                .unwrap()
                .to_lowercase()
                .contains("concise")
        );
    }

    #[test]
    fn apply_thinking_level_medium_is_neutral() {
        let params = apply_thinking_level(ThinkingLevel::Medium);
        assert!((params.temperature_adjustment - 0.0).abs() < f64::EPSILON);
        assert_eq!(params.max_tokens_adjustment, 0);
        assert!(params.system_prompt_prefix.is_none());
    }

    #[test]
    fn apply_thinking_level_high_adds_step_by_step() {
        let params = apply_thinking_level(ThinkingLevel::High);
        assert!(params.temperature_adjustment > 0.0);
        assert!(params.max_tokens_adjustment > 0);
        let prefix = params.system_prompt_prefix.unwrap();
        assert!(prefix.to_lowercase().contains("step by step"));
    }

    #[test]
    fn apply_thinking_level_max_is_most_thorough() {
        let params = apply_thinking_level(ThinkingLevel::Max);
        assert!(params.temperature_adjustment > 0.0);
        assert!(params.max_tokens_adjustment > 0);
        let prefix = params.system_prompt_prefix.unwrap();
        assert!(prefix.to_lowercase().contains("exhaustively"));
    }

    // ── Resolution hierarchy ─────────────────────────────────────

    #[test]
    fn resolve_inline_directive_takes_priority() {
        let config = ThinkingConfig {
            default_level: ThinkingLevel::Low,
            ..ThinkingConfig::default()
        };
        let result =
            resolve_thinking_level(Some(ThinkingLevel::Max), Some(ThinkingLevel::High), &config);
        assert_eq!(result, ThinkingLevel::Max);
    }

    #[test]
    fn resolve_session_override_takes_priority_over_config() {
        let config = ThinkingConfig {
            default_level: ThinkingLevel::Low,
            ..ThinkingConfig::default()
        };
        let result = resolve_thinking_level(None, Some(ThinkingLevel::High), &config);
        assert_eq!(result, ThinkingLevel::High);
    }

    #[test]
    fn resolve_falls_back_to_config_default() {
        let config = ThinkingConfig {
            default_level: ThinkingLevel::Minimal,
            ..ThinkingConfig::default()
        };
        let result = resolve_thinking_level(None, None, &config);
        assert_eq!(result, ThinkingLevel::Minimal);
    }

    #[test]
    fn resolve_default_config_uses_medium() {
        let config = ThinkingConfig::default();
        let result = resolve_thinking_level(None, None, &config);
        assert_eq!(result, ThinkingLevel::Medium);
    }

    // ── Temperature clamping ─────────────────────────────────────

    #[test]
    fn clamp_temperature_within_range() {
        assert!((clamp_temperature(0.7) - 0.7).abs() < f64::EPSILON);
        assert!((clamp_temperature(0.0) - 0.0).abs() < f64::EPSILON);
        assert!((clamp_temperature(2.0) - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn clamp_temperature_below_minimum() {
        assert!((clamp_temperature(-0.5) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn clamp_temperature_above_maximum() {
        assert!((clamp_temperature(3.0) - 2.0).abs() < f64::EPSILON);
    }

    // ── Budget-token clamping ────────────────────────────────────

    #[test]
    fn budget_tokens_clamped_to_min_when_below() {
        use std::collections::HashMap;
        use zeroclaw_config::scattered_types::MIN_BUDGET_TOKENS;
        let mut overrides = HashMap::new();
        overrides.insert("high".to_string(), 100);
        let config = ThinkingConfig {
            default_level: ThinkingLevel::High,
            native_thinking: true,
            budget_tokens: overrides,
            ..ThinkingConfig::default()
        };
        let params = apply_thinking_level_with_config(ThinkingLevel::High, &config);
        let native = params
            .native_thinking
            .expect("native thinking should be set");
        assert_eq!(native.budget_tokens, MIN_BUDGET_TOKENS);
    }

    #[test]
    fn budget_tokens_preserved_within_range() {
        use std::collections::HashMap;
        let mut overrides = HashMap::new();
        overrides.insert("high".to_string(), 8_000);
        let config = ThinkingConfig {
            default_level: ThinkingLevel::High,
            native_thinking: true,
            budget_tokens: overrides,
            ..ThinkingConfig::default()
        };
        let params = apply_thinking_level_with_config(ThinkingLevel::High, &config);
        let native = params
            .native_thinking
            .expect("native thinking should be set");
        assert_eq!(native.budget_tokens, 8_000);
    }

    #[test]
    fn display_mode_propagates_into_native_params() {
        use zeroclaw_api::model_provider::ThinkingDisplay;
        use zeroclaw_config::scattered_types::ThinkingDisplayMode;

        let config = ThinkingConfig {
            default_level: ThinkingLevel::High,
            native_thinking: true,
            display: ThinkingDisplayMode::Updates,
            ..ThinkingConfig::default()
        };
        let params = apply_thinking_level_with_config(ThinkingLevel::High, &config);
        let native = params
            .native_thinking
            .expect("native thinking should be set");
        assert_eq!(native.display, Some(ThinkingDisplay::Updates));

        // Default config (`display: off`) must leave the wire field unset.
        let config = ThinkingConfig {
            default_level: ThinkingLevel::High,
            native_thinking: true,
            ..ThinkingConfig::default()
        };
        let params = apply_thinking_level_with_config(ThinkingLevel::High, &config);
        let native = params
            .native_thinking
            .expect("native thinking should be set");
        assert_eq!(native.display, None);
    }

    #[test]
    fn budget_tokens_clamped_to_max_when_above() {
        use std::collections::HashMap;
        use zeroclaw_config::scattered_types::MAX_BUDGET_TOKENS;
        let mut overrides = HashMap::new();
        overrides.insert("high".to_string(), MAX_BUDGET_TOKENS + 1_000);
        let config = ThinkingConfig {
            default_level: ThinkingLevel::High,
            native_thinking: true,
            budget_tokens: overrides,
            ..ThinkingConfig::default()
        };
        let params = apply_thinking_level_with_config(ThinkingLevel::High, &config);
        let native = params
            .native_thinking
            .expect("native thinking should be set");
        assert_eq!(native.budget_tokens, MAX_BUDGET_TOKENS);
    }

    // ── Serde round-trip ─────────────────────────────────────────

    #[test]
    fn thinking_config_deserializes_from_toml() {
        let toml_str = r#"default_level = "high""#;
        let config: ThinkingConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.display, ThinkingDisplayMode::Off);

        let toml_str = r#"
default_level = "high"
native_thinking = true
display = "updates"
"#;
        let config: ThinkingConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.default_level, ThinkingLevel::High);
        assert!(config.native_thinking);
        assert_eq!(config.display, ThinkingDisplayMode::Updates);
        assert_eq!(
            config.display.to_display(),
            Some(zeroclaw_api::model_provider::ThinkingDisplay::Updates)
        );

        // Round-trip: serialization keeps the knob settable again.
        let serialized = toml::to_string(&config).expect("ThinkingConfig must serialize");
        let reparsed: ThinkingConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(reparsed.display, ThinkingDisplayMode::Updates);
        assert_eq!(reparsed.default_level, ThinkingLevel::High);
        assert!(reparsed.native_thinking);
    }

    #[test]
    fn thinking_config_accepts_titles_display() {
        let config: ThinkingConfig = toml::from_str(r#"display = "titles""#).unwrap();
        assert_eq!(config.display, ThinkingDisplayMode::Titles);
        assert_eq!(
            config.display.to_display(),
            Some(zeroclaw_api::model_provider::ThinkingDisplay::Titles)
        );
    }

    #[test]
    fn thinking_config_default_level_deserializes() {
        let toml_str = "";
        let config: ThinkingConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.default_level, ThinkingLevel::Medium);
    }

    #[test]
    fn thinking_level_serializes_lowercase() {
        let level = ThinkingLevel::High;
        let json = serde_json::to_string(&level).unwrap();
        assert_eq!(json, "\"high\"");
    }

    #[tokio::test]
    async fn native_thinking_override_round_trips_through_scope() {
        use zeroclaw_config::scattered_types::NativeThinkingParams;
        let installed = Some(NativeThinkingParams {
            budget_tokens: 32_000,
            display: None,
        });
        let read_back = zeroclaw_api::NATIVE_THINKING_OVERRIDE
            .scope(installed, async {
                zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten()
            })
            .await;
        assert_eq!(
            read_back, installed,
            "NATIVE_THINKING_OVERRIDE.scope must round-trip params to the inner read-back"
        );
    }

    #[tokio::test]
    async fn native_thinking_override_returns_none_outside_scope() {
        let read_back = async {
            zeroclaw_api::NATIVE_THINKING_OVERRIDE
                .try_with(Clone::clone)
                .ok()
                .flatten()
        }
        .await;
        assert!(
            read_back.is_none(),
            "NATIVE_THINKING_OVERRIDE outside a scope must read None, got: {read_back:?}"
        );
    }

    #[test]
    fn reasoning_effort_follows_levels_that_differ_from_the_default() {
        let config = ThinkingConfig {
            default_level: ThinkingLevel::Medium,
            native_thinking: true,
            ..ThinkingConfig::default()
        };
        let effort = |level| apply_thinking_level_with_config(level, &config).reasoning_effort;
        assert_eq!(effort(ThinkingLevel::Medium), None);
        assert_eq!(effort(ThinkingLevel::Low), Some("low"));
        assert_eq!(effort(ThinkingLevel::Max), Some("xhigh"));

        let prompt_only = ThinkingConfig {
            native_thinking: false,
            ..config
        };
        assert_eq!(
            apply_thinking_level_with_config(ThinkingLevel::High, &prompt_only).reasoning_effort,
            None
        );
    }

    #[tokio::test]
    async fn thinking_params_scope_exposes_native_thinking_and_reasoning_effort() {
        let config = ThinkingConfig {
            native_thinking: true,
            ..ThinkingConfig::default()
        };
        let params = apply_thinking_level_with_config(ThinkingLevel::High, &config);
        let (native, effort) = params
            .scope(async {
                (
                    zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                    zeroclaw_api::reasoning_effort_override(),
                )
            })
            .await;
        assert_eq!(native, params.native_thinking);
        assert!(native.is_some());
        assert_eq!(effort, Some("high"));
        assert_eq!(zeroclaw_api::reasoning_effort_override(), None);
    }

    #[test]
    fn validate_thinking_config_accepts_arbitrary_inputs_without_panicking() {
        let mut cfg_with_unknown_key = ThinkingConfig::default();
        cfg_with_unknown_key
            .budget_tokens
            .insert("turbo".to_string(), 5_000); // not a valid ThinkingLevel
        validate_thinking_config(&cfg_with_unknown_key);

        let cfg_default = ThinkingConfig::default();
        validate_thinking_config(&cfg_default);

        let mut cfg_all_valid = ThinkingConfig::default();
        for level in ["off", "minimal", "low", "medium", "high", "max"] {
            cfg_all_valid
                .budget_tokens
                .insert(level.to_string(), 10_000);
        }
        validate_thinking_config(&cfg_all_valid);
    }
}
