//! Host adapter for the registered native tool. The controller, not this
//! adapter, owns the durable pause and subsequent resume.

use super::{AskUserTool, Tool, ToolResult};
use crate::goal_accounting::GoalForegroundContext;
use crate::i18n::get_required_cli_string;
use serde_json::Value;
use zeroclaw_goal::child_fence;

tokio::task_local! {
    // A pipeline can invoke this same registered tool at parent depth. Only
    // the resolved direct dispatch enters this scope, never composite steps.
    static DIRECT_ASK: ();
}

pub(crate) async fn direct_dispatch<F: std::future::Future>(call: F) -> F::Output {
    DIRECT_ASK.scope((), call).await
}

fn goal_context() -> bool {
    child_fence::is_goal_scoped() || GoalForegroundContext::is_participating()
}

/// Keep the accepted question out of progress events. Execution, integrity
/// receipts and provider history still receive the original arguments.
pub(crate) fn event_args<'a>(name: &str, args: &'a Value) -> std::borrow::Cow<'a, Value> {
    if name == "ask_user" && goal_context() {
        std::borrow::Cow::Owned(serde_json::json!({}))
    } else {
        std::borrow::Cow::Borrowed(args)
    }
}

pub(crate) struct GoalAwareAskUser(pub(crate) AskUserTool);

impl zeroclaw_api::attribution::Attributable for GoalAwareAskUser {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        self.0.role()
    }

    fn alias(&self) -> &str {
        self.0.alias()
    }

    fn tool_provenance(&self) -> zeroclaw_api::attribution::ToolProvenance {
        self.0.tool_provenance()
    }
}

#[derive(serde::Deserialize)]
struct Question {
    question: String,
    #[serde(default)]
    choices: Vec<String>,
}

/// Approval summaries truncate arguments. Scrub the actual user-facing fields
/// first so a truncated credential cannot escape prefix detection. Routing
/// and timeout arguments have no effect on a Goal request.
pub(crate) fn approval_args(name: &str, args: &Value) -> Value {
    use zeroclaw_infra::redact::scrub_for_export;
    if name != "ask_user" || !goal_context() {
        return args.clone();
    }
    let Ok(request) = <Question as serde::Deserialize>::deserialize(args) else {
        return serde_json::json!({});
    };
    let mut display = serde_json::json!({"question": scrub_for_export(&request.question)});
    if !request.choices.is_empty() {
        display["choices"] = Value::Array(
            request
                .choices
                .iter()
                .map(|choice| Value::String(scrub_for_export(choice)))
                .collect(),
        );
    }
    display
}

#[async_trait::async_trait]
impl Tool for GoalAwareAskUser {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn description(&self) -> &str {
        AskUserTool::description_for_goal(goal_context())
    }

    fn parameters_schema(&self) -> Value {
        self.0.parameters_schema()
    }

    async fn execute(&self, args: Value) -> anyhow::Result<ToolResult> {
        if !goal_context() {
            return self.0.execute(args).await;
        }
        if DIRECT_ASK.try_with(|()| ()).is_err()
            || !child_fence::is_goal_scoped()
            || !matches!(GoalForegroundContext::current_for_child(), Ok(Some(context)) if context.depth() == 0)
        {
            return Ok(ToolResult::err(get_required_cli_string(
                "goal-mode-input-parent-only",
            )));
        }
        if let Err(reason) = self.0.enforce_action() {
            return Ok(ToolResult::err(reason));
        }
        let Some(request) = args
            .is_object()
            .then(|| serde_json::from_value::<Question>(args).ok())
            .flatten()
        else {
            return Ok(ToolResult::err(get_required_cli_string(
                "goal-mode-input-invalid",
            )));
        };
        if child_fence::request_input(request.question, request.choices).is_err() {
            return Ok(ToolResult::err(get_required_cli_string(
                "goal-mode-input-invalid",
            )));
        }
        Ok(ToolResult::ok(get_required_cli_string(
            "goal-mode-input-accepted",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn goal_ask_user_scrubs_approval_before_truncation_only_for_goal_questions() {
        let marker = ["ghp_", "approvalSyntheticInputCredential12345"].concat();
        let args = serde_json::json!({
            "question": format!("Use password=fixtureSyntheticValue or {marker}?"),
            "choices": [format!("{}{}", "a ".repeat(29), marker), "Decline"],
            "channel": "not-a-destination",
        });
        assert_eq!(approval_args("ask_user", &args), args);
        child_fence::scope_goal_parent(async {
            assert_eq!(approval_args("other", &args), args);
            let display = approval_args("ask_user", &args);
            assert_eq!(display["choices"][1], "Decline");
            assert!(display.get("channel").is_none());
            let summary = crate::approval::summarize_args(&display);
            assert!(summary.contains("question: Use"));
            for text in [summary, display.to_string()] {
                assert!(!text.contains("approvalSynthetic"));
                assert!(!text.contains("SyntheticValue"));
            }
        })
        .await;
    }
}
