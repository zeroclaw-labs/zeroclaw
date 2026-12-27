//! The tool restriction a channel instance places on the work its turns start.
//!
//! A channel instance can exclude tools (`channels.<type>.<alias>.excluded_tools`).
//! The outer turn loop applies that list directly, but a turn can start further
//! loops: a delegate, a sub-agent, a manually run cron job. Those assemble
//! their own tool sets, so the restriction travels with the task instead, and
//! every tool loop on the task merges it into its excluded tools.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use zeroclaw_api::tool::Tool;

/// Tools that start work a task-carried restriction cannot follow: work that
/// runs later (cron, schedule, SOP steps), or that changes what later work
/// runs (`sop_workshop` for SOP definitions, `skill_manage` for skills,
/// `model_routing_config` for agent profiles), as another agent (peer, A2A,
/// external agent CLIs), or through another tool runner that checks only its
/// own policy (`execute_pipeline`). Reading SOPs and skills stays available
/// through `sop_list`, `sop_status`, `skills_list` and `skill_view`. A restricted channel refuses them unless
/// the operator allows it with
/// `channels.restricted_channels_allow_detached_work`.
pub const DETACHED_WORK_TOOLS: &[&str] = &[
    "a2a_send",
    "browser_delegate",
    "claude_code",
    "claude_code_runner",
    "codex_cli",
    "cron_add",
    "cron_run",
    "cron_update",
    "execute_pipeline",
    "gemini_cli",
    "model_routing_config",
    "opencode_cli",
    "schedule",
    "send_message_to_peer",
    "skill_manage",
    "sop_advance",
    "sop_approve",
    "sop_execute",
    "sop_workshop",
];

tokio::task_local! {
    /// Tool names excluded by the channel instance whose turn is running on
    /// this task. Tool calls run inline on the turn's task, so a tool that
    /// starts a nested loop runs it under the same restriction.
    static CHANNEL_TOOL_RESTRICTION: Arc<[String]>;
}

/// Run `future` with `excluded` as the channel tool restriction.
pub async fn with_channel_tool_restriction<T>(
    excluded: Arc<[String]>,
    future: impl Future<Output = T>,
) -> T {
    CHANNEL_TOOL_RESTRICTION.scope(excluded, future).await
}

/// Re-establish a captured restriction on a task that could not inherit it.
///
/// A task-local does not cross `spawn`, so a caller that hands work to a
/// background task captures [`active_channel_tool_restriction`] first and
/// restores it inside. `None` runs `future` unchanged.
///
/// The future is boxed at once: callers wrap large delegation futures right
/// before a spawn, and holding one more copy of that state on the stack
/// overflows it.
pub fn with_inherited_channel_tool_restriction<'a, T: 'a>(
    excluded: Option<Arc<[String]>>,
    future: impl Future<Output = T> + Send + 'a,
) -> Pin<Box<dyn Future<Output = T> + Send + 'a>> {
    let future = Box::pin(future);
    match excluded {
        Some(excluded) => Box::pin(CHANNEL_TOOL_RESTRICTION.scope(excluded, future)),
        None => future,
    }
}

/// The channel tool restriction this task is running under, if any.
#[must_use]
pub fn active_channel_tool_restriction() -> Option<Arc<[String]>> {
    CHANNEL_TOOL_RESTRICTION.try_with(Arc::clone).ok()
}

/// `excluded_tools` with the active channel restriction merged in, or `None`
/// when no restriction is active (the caller keeps its own slice).
#[must_use]
pub fn merge_active_channel_restriction(excluded_tools: &[String]) -> Option<Vec<String>> {
    let restriction = active_channel_tool_restriction()?;
    let mut merged = excluded_tools.to_vec();
    merged.extend(restriction.iter().cloned());
    merged.sort();
    merged.dedup();
    Some(merged)
}

/// True when the channel restriction this task runs under excludes `tool`.
#[must_use]
pub fn active_restriction_excludes(tool: &str) -> bool {
    CHANNEL_TOOL_RESTRICTION
        .try_with(|restriction| restriction.iter().any(|name| same_tool(name, tool)))
        .unwrap_or(false)
}

/// Add to `excluded` every tool in `tools` that wraps an excluded tool under
/// another name, such as a skill's builtin wrapper of an excluded
/// `http_request`. The turn then neither offers nor lists what it would
/// refuse to run.
pub fn exclude_wrappers_of_excluded(tools: &[Box<dyn Tool>], excluded: &mut Vec<String>) {
    let wrappers: Vec<String> = tools
        .iter()
        .filter(|tool| {
            tool.wrapped_tool_name()
                .is_some_and(|target| excluded.iter().any(|name| same_tool(name, target)))
        })
        .map(|tool| tool.name().to_string())
        .collect();
    excluded.extend(wrappers);
    excluded.sort();
    excluded.dedup();
}

/// Add registered spellings and skill wrappers for exclusions before rendering
/// a prompt whose available-tool list uses the registered names.
pub fn exclude_registered_matches(tools: &[Box<dyn Tool>], excluded: &mut Vec<String>) {
    let matching_names: Vec<_> = tools
        .iter()
        .filter(|tool| {
            std::iter::once(tool.name())
                .chain(tool.wrapped_tool_name())
                .any(|name| excluded.iter().any(|entry| same_tool(entry, name)))
        })
        .map(|tool| tool.name().to_owned())
        .collect();
    excluded.extend(matching_names);
    excluded.sort();
    excluded.dedup();
}

fn same_tool(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool that runs `wraps` under its own name, like a skill wrapper.
    struct Wrapper {
        name: &'static str,
        wraps: Option<&'static str>,
    }

    impl zeroclaw_api::attribution::Attributable for Wrapper {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::System
        }
        fn alias(&self) -> &str {
            self.name
        }
    }

    #[async_trait::async_trait]
    impl Tool for Wrapper {
        fn wrapped_tool_name(&self) -> Option<&str> {
            self.wraps
        }
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "wrapper"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<zeroclaw_api::tool::ToolResult> {
            Ok(zeroclaw_api::tool::ToolResult::ok("ran"))
        }
    }

    #[test]
    fn wrappers_of_an_excluded_tool_are_excluded_with_it() {
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(Wrapper {
                name: "ops__fetch",
                wraps: Some("HTTP_request"),
            }),
            Box::new(Wrapper {
                name: "ops__read",
                wraps: Some("file_read"),
            }),
            Box::new(Wrapper {
                name: "shell",
                wraps: None,
            }),
        ];
        let mut excluded = vec!["http_request".to_string()];
        exclude_wrappers_of_excluded(&tools, &mut excluded);
        assert_eq!(excluded, vec!["http_request", "ops__fetch"]);
    }

    #[test]
    fn registered_matches_resolve_names_and_wrappers_with_channel_normalization() {
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(Wrapper {
                name: "file_read",
                wraps: None,
            }),
            Box::new(Wrapper {
                name: "ops__read",
                wraps: Some("File_Read"),
            }),
            Box::new(Wrapper {
                name: "glob_search",
                wraps: None,
            }),
        ];

        let mut excluded = vec![" FILE_READ ".to_owned(), " OPS__READ ".to_owned()];
        exclude_registered_matches(&tools, &mut excluded);
        assert_eq!(
            excluded,
            [" FILE_READ ", " OPS__READ ", "file_read", "ops__read"]
        );
    }

    #[tokio::test]
    async fn the_active_restriction_answers_by_tool_name() {
        assert!(!active_restriction_excludes("shell"));
        let restriction: Arc<[String]> = vec!["shell".to_string()].into();
        with_channel_tool_restriction(restriction, async {
            assert!(active_restriction_excludes(" Shell "));
            assert!(!active_restriction_excludes("file_read"));
        })
        .await;
    }

    #[tokio::test]
    async fn no_restriction_outside_a_channel_turn() {
        assert!(active_channel_tool_restriction().is_none());
        assert!(merge_active_channel_restriction(&["a".into()]).is_none());
    }

    #[tokio::test]
    async fn a_restriction_merges_into_the_loop_exclusions() {
        let restriction: Arc<[String]> = vec!["shell".to_string()].into();
        let merged = with_channel_tool_restriction(restriction, async {
            merge_active_channel_restriction(&["browser".into(), "shell".into()])
        })
        .await;
        assert_eq!(
            merged,
            Some(vec!["browser".to_string(), "shell".to_string()])
        );
    }

    #[tokio::test]
    async fn a_captured_restriction_survives_a_spawn() {
        let restriction: Arc<[String]> = vec!["shell".to_string()].into();
        let seen = with_channel_tool_restriction(restriction, async {
            let captured = active_channel_tool_restriction();
            zeroclaw_spawn::spawn!(with_inherited_channel_tool_restriction(captured, async {
                active_channel_tool_restriction().map(|r| r.to_vec())
            }))
            .await
            .unwrap()
        })
        .await;
        assert_eq!(seen, Some(vec!["shell".to_string()]));
    }
}
