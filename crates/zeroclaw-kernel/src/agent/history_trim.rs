//! Whole-turn history trimming. One rule: keep the most recent whole turns
//! that fit the token budget, drop the rest, never cut a turn in half.

use crate::agent::history::estimate_history_tokens;
use std::collections::HashSet;
use std::sync::Arc;
use zeroclaw_api::model_provider::ConversationMessage;
use zeroclaw_providers::ChatMessage;

/// Prefixes of the user-role rows the tool loop itself appends mid-turn to give
/// the model feedback on its own output (see the malformed-protocol retry in
/// `turn/mod.rs`). They are user-role only because no `tool_call_id` exists to
/// attach them to, and they belong to the turn they interrupt.
pub(crate) const RUNTIME_FEEDBACK_PREFIXES: &[&str] =
    &[TOOL_CALL_PARSE_ERROR_PREFIX, TOOL_CALL_NOT_EXECUTED_PREFIX];

/// Header of the retry feedback when the withheld reply named no known tool.
pub(crate) const TOOL_CALL_PARSE_ERROR_PREFIX: &str = "[Tool call parse error]";

/// Header of the retry feedback that names the withheld calls.
pub(crate) const TOOL_CALL_NOT_EXECUTED_PREFIX: &str = "[Tool call not executed]";

/// Fixed tail of the synthetic user-role prompt the max-iteration exit
/// appends to the loop history to ask for a tools-free final summary (see
/// `turn/max_iter.rs`). It is runtime scaffolding, not something the user
/// said, so transcript owners that persist the loop history use
/// [`is_max_iteration_summary_prompt`] to keep it out of the stored
/// conversation.
pub const MAX_ITERATION_SUMMARY_PROMPT_SUFFIX: &str = ". Please provide your best answer based on \
     the work completed so far. Summarize what you accomplished and what remains to be done.";

/// Openings of the exhaustion explanations the max-iteration exit puts in
/// front of [`MAX_ITERATION_SUMMARY_PROMPT_SUFFIX`].
const MAX_ITERATION_SUMMARY_PROMPT_OPENINGS: &[&str] = &[
    "Agent exceeded maximum tool iterations (",
    "Agent exhausted the execution-tree iteration budget",
    "Repeated tool calls were stopped by the loop detector",
];

/// Whether `content` is the synthetic summary prompt the max-iteration exit
/// appends to the loop history.
pub fn is_max_iteration_summary_prompt(content: &str) -> bool {
    content.ends_with(MAX_ITERATION_SUMMARY_PROMPT_SUFFIX)
        && MAX_ITERATION_SUMMARY_PROMPT_OPENINGS
            .iter()
            .any(|opening| content.starts_with(opening))
}

/// Prefix of the prompt a live SOP step appends to the caller's history
/// (`format_step_context` in the SOP engine). A step runs inside the caller's
/// turn, so its prompt row belongs to that turn for retention: otherwise each
/// step would age the running turn by one, and with a small window the caller
/// would resume without the tool results it still needs.
pub(crate) const SOP_STEP_PROMPT_PREFIX: &str = "[SOP: ";

/// The fixed last line of every step prompt the SOP engine writes.
pub(crate) const SOP_STEP_PROMPT_TRAILER: &str = "When done, report your result.";

/// Whether `content` is the prompt a live SOP step appends, judged by the
/// shape the engine writes around the SOP's name rather than by the prefix
/// alone: the header `[SOP: <name> (run <id>) — Step <n> of <m>]` closing a
/// line, and the fixed last line. The name is not parsed, since a SOP name
/// is free text and may hold newlines or brackets of its own; the step
/// numbers after it and the trailer are what a user message does not carry.
#[doc(hidden)]
pub fn is_sop_step_prompt(content: &str) -> bool {
    let Some(after_prefix) = content.strip_prefix(SOP_STEP_PROMPT_PREFIX) else {
        return false;
    };
    let Some((_, after_step)) = after_prefix.split_once(") — Step ") else {
        return false;
    };
    let Some((n, after_n)) = after_step.split_once(" of ") else {
        return false;
    };
    let Some((m, _)) = after_n.split_once("]\n") else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(n) && digits(m) && content.trim_end().ends_with(SOP_STEP_PROMPT_TRAILER)
}

/// A user row that opens a turn for tool-context retention: a turn boundary
/// that is neither runtime feedback nor a live SOP step prompt. Whole-turn
/// trimming keeps its own boundary rule; retention must not let a row the
/// loop itself appended mid-turn push the running turn's tool rows out of the
/// retained window.
fn opens_retention_turn(msg: &ChatMessage) -> bool {
    is_turn_boundary(msg)
        && !RUNTIME_FEEDBACK_PREFIXES
            .iter()
            .any(|prefix| msg.content.starts_with(prefix))
        && !is_sop_step_prompt(&msg.content)
}

/// Outcome of a trim pass. `trimmed` is true only when at least one whole turn
/// was dropped, in which case the caller emits a user-visible event and injects
/// a breadcrumb so the loss is never silent.
#[derive(Debug, Clone)]
pub struct TrimResult {
    pub history: Vec<ChatMessage>,
    pub dropped_messages: usize,
    pub dropped_turns: usize,
    pub kept_turns: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub trimmed: bool,
}

#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct TurnCountTrimResult<T> {
    pub history: Vec<T>,
    pub dropped_messages: usize,
    pub dropped_turns: usize,
    pub kept_turns: usize,
    pub trimmed: bool,
}

fn is_conversation_system(msg: &ConversationMessage) -> bool {
    matches!(msg, ConversationMessage::Chat(chat) if chat.role == "system")
}

fn is_conversation_turn_boundary(msg: &ConversationMessage, is_breadcrumb: bool) -> bool {
    matches!(
        msg,
        ConversationMessage::Chat(chat)
            if chat.role == "user"
                && !chat
                    .content
                    .starts_with(zeroclaw_api::tool_carrier::TOOL_RESULTS_PREFIX)
                && !is_breadcrumb
    )
}

/// Keep at most `max_turns` recent structured conversation turns, while always
/// retaining the newest complete turn and, when the owner records one, the
/// leading trim breadcrumb. The legacy config key is named
/// `max_history_messages`, but tool-call and tool-result rows do not consume
/// independent slots.
#[doc(hidden)]
pub fn trim_conversation_to_recent_turns(
    history: Vec<ConversationMessage>,
    max_turns: usize,
    has_leading_breadcrumb: bool,
) -> TurnCountTrimResult<ConversationMessage> {
    trim_conversation_with_reply_rows(
        history,
        max_turns,
        has_leading_breadcrumb,
        &mut Default::default(),
    )
}

pub(super) fn trim_conversation_with_reply_rows(
    history: Vec<ConversationMessage>,
    max_turns: usize,
    has_leading_breadcrumb: bool,
    reply_rows: &mut std::collections::BTreeMap<usize, String>,
) -> TurnCountTrimResult<ConversationMessage> {
    let first_non_system = history
        .iter()
        .position(|message| !is_conversation_system(message));
    let breadcrumb_index = first_non_system.filter(|_| has_leading_breadcrumb);
    let synthetic_messages = usize::from(breadcrumb_index.is_some());
    let total_turns = history
        .iter()
        .enumerate()
        .filter(|(index, message)| {
            is_conversation_turn_boundary(message, Some(*index) == breadcrumb_index)
        })
        .count();
    if total_turns <= max_turns || total_turns <= 1 {
        return TurnCountTrimResult {
            history,
            dropped_messages: 0,
            dropped_turns: 0,
            kept_turns: total_turns,
            trimmed: false,
        };
    }

    let mut kept = Vec::new();
    let mut body = Vec::new();
    let mut body_replies = Vec::new();
    for (index, message) in history.into_iter().enumerate() {
        if is_conversation_system(&message) {
            kept.push(message);
        } else {
            if let Some(occurrence) = reply_rows.remove(&index) {
                body_replies.push((body.len(), occurrence));
            }
            body.push(message);
        }
    }

    let boundaries: Vec<usize> = body
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            is_conversation_turn_boundary(message, has_leading_breadcrumb && index == 0)
                .then_some(index)
        })
        .collect();

    let kept_turns = max_turns.max(1).min(boundaries.len());
    let dropped_turns = boundaries.len() - kept_turns;
    let first_kept = boundaries[dropped_turns];

    let dropped_messages = first_kept - synthetic_messages;
    // The breadcrumb may carry the only copy of the client's trim context.
    let mut body = body.into_iter();
    kept.extend(body.by_ref().take(synthetic_messages));

    // The Agent inserts a breadcrumb when this history did not already have
    // one. Otherwise it only updates the retained row in place.
    let first_retained_row = kept.len() + usize::from(!has_leading_breadcrumb);
    reply_rows.clear();
    for (index, occurrence) in body_replies {
        if let Some(retained) = index.checked_sub(first_kept) {
            reply_rows.insert(first_retained_row + retained, occurrence);
        }
    }
    kept.extend(body.skip(dropped_messages));
    TurnCountTrimResult {
        history: kept,
        dropped_messages,
        dropped_turns,
        kept_turns,
        trimmed: true,
    }
}

pub(crate) fn is_turn_boundary(msg: &ChatMessage) -> bool {
    msg.role == "user"
        && !msg
            .content
            .starts_with(zeroclaw_api::tool_carrier::TOOL_RESULTS_PREFIX)
}

fn is_system(msg: &ChatMessage) -> bool {
    msg.role == "system"
}

/// Drop oldest whole turns until the history fits `budget_tokens`, always
/// keeping leading system messages and at least the most recent whole turn.
/// When `budget_tokens` is zero the history is returned untouched.
pub fn trim_to_recent_turns(history: Vec<ChatMessage>, budget_tokens: usize) -> TrimResult {
    trim_to_recent_turns_with_crumb(history, budget_tokens, false)
}

/// Crumb-aware variant of `trim_to_recent_turns`: when `crumb_present` is
/// true the population is assumed to carry the synthetic breadcrumb immediately
/// after the leading system messages. That breadcrumb is never counted as a
/// turn boundary, never dropped, and never double-counted in
/// `dropped_messages`. The owner flag decides, not message text.
pub fn trim_to_recent_turns_with_crumb(
    history: Vec<ChatMessage>,
    budget_tokens: usize,
    crumb_present: bool,
) -> TrimResult {
    let tokens_before = estimate_history_tokens(&history);
    let leading_system = history.iter().take_while(|m| is_system(m)).count();
    let crumb_offset = usize::from(crumb_present && history.len() > leading_system);
    // `total_turns` excludes the synthetic crumb so `kept_turns` stays
    // breadcrumb-aware. When the flag is set the crumb is at
    // `leading_system` by contract, so the body starts after it.
    let body_start = leading_system + crumb_offset;
    let body = if body_start <= history.len() {
        &history[body_start..]
    } else {
        &[][..]
    };
    let total_turns = body.iter().filter(|m| is_turn_boundary(m)).count();
    if budget_tokens == 0 || tokens_before <= budget_tokens {
        return TrimResult {
            history,
            dropped_messages: 0,
            dropped_turns: 0,
            kept_turns: total_turns,
            tokens_before,
            tokens_after: tokens_before,
            trimmed: false,
        };
    }

    let prefix: Vec<ChatMessage> = history[..body_start].to_vec();

    let boundaries: Vec<usize> = body
        .iter()
        .enumerate()
        .filter(|(_, message)| is_turn_boundary(message))
        .map(|(i, _)| i)
        .collect();

    if boundaries.len() <= 1 {
        return TrimResult {
            history,
            dropped_messages: 0,
            dropped_turns: 0,
            kept_turns: total_turns,
            tokens_before,
            tokens_after: tokens_before,
            trimmed: false,
        };
    }

    let mut start = 0usize;
    for &b in boundaries.iter().take(boundaries.len() - 1) {
        let candidate_start = next_boundary_after(&boundaries, b);
        let mut probe = prefix.clone();
        probe.extend_from_slice(&body[candidate_start..]);
        start = candidate_start;
        if estimate_history_tokens(&probe) <= budget_tokens {
            break;
        }
    }

    if start == 0 {
        return TrimResult {
            history,
            dropped_messages: 0,
            dropped_turns: 0,
            kept_turns: total_turns,
            tokens_before,
            tokens_after: tokens_before,
            trimmed: false,
        };
    }

    let dropped_messages = start;
    let dropped_turns = boundaries.iter().filter(|&&b| b < start).count();
    let mut kept = prefix;
    kept.extend_from_slice(&body[start..]);
    let kept_turns = total_turns - dropped_turns;
    let tokens_after = estimate_history_tokens(&kept);

    TrimResult {
        history: kept,
        dropped_messages,
        dropped_turns,
        kept_turns,
        tokens_before,
        tokens_after,
        trimmed: true,
    }
}

/// Keep at most `max_turns` recent provider-facing turns. This is the
/// count-based companion to [`trim_to_recent_turns`]; both use identical turn
/// boundaries and always retain the newest complete turn.
pub(crate) fn trim_to_recent_turn_count(
    history: Vec<ChatMessage>,
    max_turns: usize,
    has_leading_breadcrumb: bool,
) -> TurnCountTrimResult<ChatMessage> {
    let total_turns = count_turns(&history).saturating_sub(usize::from(has_leading_breadcrumb));
    if total_turns <= max_turns || total_turns <= 1 {
        return TurnCountTrimResult {
            history,
            dropped_messages: 0,
            dropped_turns: 0,
            kept_turns: total_turns,
            trimmed: false,
        };
    }

    let leading_system = history
        .iter()
        .take_while(|message| is_system(message))
        .count();
    let system = history[..leading_system].to_vec();
    let body = &history[leading_system..];
    let breadcrumb_index = has_leading_breadcrumb.then_some(0);
    let boundaries: Vec<usize> = body
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            (is_turn_boundary(message) && Some(index) != breadcrumb_index).then_some(index)
        })
        .collect();
    let kept_turns = max_turns.max(1).min(boundaries.len());
    let dropped_turns = boundaries.len() - kept_turns;
    let first_kept = boundaries[dropped_turns];

    let mut kept = system;
    if has_leading_breadcrumb {
        kept.push(body[0].clone());
    }
    kept.extend_from_slice(&body[first_kept..]);
    TurnCountTrimResult {
        history: kept,
        dropped_messages: first_kept - usize::from(has_leading_breadcrumb),
        dropped_turns,
        kept_turns,
        trimmed: true,
    }
}

pub fn trim_to_reported_budget(
    history: Vec<ChatMessage>,
    budget_tokens: usize,
    reported_input_tokens: usize,
    // Estimated token count of the exact message population that produced
    // `reported_input_tokens` (the pre-request `prepared_messages`, before any
    // assistant/tool-result output for this iteration was appended to
    // `history`). Scaling the selection target against this measured population
    // keeps it consistent with the calibration ratio used for `tokens_after`;
    // re-estimating the larger post-append `history` here would select more
    // retention than the calibration justifies and let the final history
    // overrun the budget.
    reported_population_estimated: usize,
    tool_schema_tokens: usize,
) -> TrimResult {
    trim_to_reported_budget_with_crumb(
        history,
        budget_tokens,
        reported_input_tokens,
        reported_population_estimated,
        tool_schema_tokens,
        false,
    )
}

/// Crumb-aware variant: when `crumb_present` is true the population carries
/// the synthetic breadcrumb immediately after leading system messages.
/// The breadcrumb is never counted as a turn and never dropped.
pub fn trim_to_reported_budget_with_crumb(
    history: Vec<ChatMessage>,
    budget_tokens: usize,
    reported_input_tokens: usize,
    reported_population_estimated: usize,
    tool_schema_tokens: usize,
    crumb_present: bool,
) -> TrimResult {
    let estimated = reported_population_estimated;
    if budget_tokens == 0 || reported_input_tokens <= budget_tokens || estimated == 0 {
        let total_turns = count_turns(&history).saturating_sub(usize::from(crumb_present));
        return TrimResult {
            tokens_before: reported_input_tokens,
            tokens_after: reported_input_tokens,
            history,
            dropped_messages: 0,
            dropped_turns: 0,
            kept_turns: total_turns,
            trimmed: false,
        };
    }
    // Native tool schemas are constant across a trim, so reserve them inside
    // the scaled total and trim the history portion to what remains: the
    // retained history plus tools then fits the budget when the reported
    // count is faithful.
    let target_total =
        (budget_tokens as u128 * estimated as u128 / reported_input_tokens as u128).max(1) as usize;
    let scaled = target_total.saturating_sub(tool_schema_tokens).max(1);
    let result = trim_to_recent_turns_with_crumb(history, scaled, crumb_present);
    let ratio = reported_input_tokens as f64 / estimated as f64;
    TrimResult {
        tokens_before: reported_input_tokens,
        tokens_after: ((result.tokens_after + tool_schema_tokens) as f64 * ratio).round() as usize,
        ..result
    }
}

fn next_boundary_after(boundaries: &[usize], current: usize) -> usize {
    boundaries
        .iter()
        .copied()
        .find(|&b| b > current)
        .unwrap_or(current)
}

pub(crate) fn count_turns(history: &[ChatMessage]) -> usize {
    history.iter().filter(|m| is_turn_boundary(m)).count()
}

/// Provider-facing population derived from a history whose older turns lost
/// their tool context. `source_rows[i]` is the index, in the input history, of
/// the row `messages[i]` stands for; a tool-exchange summary stands for the
/// assistant row that issued the calls it summarises. The input is never
/// modified, so the working history and every transcript an owner persists
/// from it keep all their rows.
#[derive(Debug, Clone, Default)]
pub(crate) struct CollapsedToolContext {
    pub messages: Vec<ChatMessage>,
    pub source_rows: Vec<usize>,
    /// Tool-call and tool-result rows that `messages` leaves out.
    pub dropped_messages: usize,
    pub collapsed_turns: usize,
}

impl CollapsedToolContext {
    fn keep(&mut self, source_row: usize, message: ChatMessage) {
        self.messages.push(message);
        self.source_rows.push(source_row);
    }

    fn identity(history: &[ChatMessage]) -> Self {
        Self {
            messages: history.to_vec(),
            source_rows: (0..history.len()).collect(),
            dropped_messages: 0,
            collapsed_turns: 0,
        }
    }
}

/// Whether an assistant row is a tool-call carrier the runtime issued, as
/// opposed to an ordinary reply whose JSON merely contains a `tool_calls`
/// array. Flat provider JSON cannot tell the two apart by shape, so the rule
/// is what the loop itself applies when it parses a response: a call is
/// executed only when it names a tool the loop can execute. A row naming one
/// is a carrier, answered or not (an unanswered one is an interrupted
/// exchange); a row naming none executed nothing and is the turn's reply.
/// `known_tools` holds the lower-cased names of the loop's registered tools.
fn is_tool_call_carrier(message: &ChatMessage, known_tools: &HashSet<String>) -> bool {
    message.role == "assistant"
        && crate::agent::history_pruner::extract_assistant_tool_call_ids(&message.content).is_some()
        && assistant_tool_call_names(&message.content)
            .iter()
            .any(|name| known_tools.contains(&name.to_ascii_lowercase()))
}

/// The tool names an assistant row's `tool_calls` array carries, in either
/// the flat (`name`) or the OpenAI (`function.name`) layout.
fn assistant_tool_call_names(content: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
        return Vec::new();
    };
    value
        .get("tool_calls")
        .and_then(serde_json::Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .filter_map(|call| {
                    call.get("name")
                        .or_else(|| call.get("function").and_then(|f| f.get("name")))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A closing reply is a turn's last assistant row when it is not a tool-call
/// carrier; a carrier there is an exchange whose results never arrived.
fn is_closing_reply(message: &ChatMessage, known_tools: &HashSet<String>) -> bool {
    message.role == "assistant" && !is_tool_call_carrier(message, known_tools)
}

fn count_tool_calls(rows: &[ChatMessage], known_tools: &HashSet<String>) -> usize {
    let from_carriers: usize = rows
        .iter()
        .filter(|m| is_tool_call_carrier(m, known_tools))
        .filter_map(|m| crate::agent::history_pruner::extract_assistant_tool_call_ids(&m.content))
        .map(|ids| ids.len())
        .sum();
    if from_carriers > 0 {
        return from_carriers;
    }
    rows.iter()
        .filter(|m| {
            m.role == "tool"
                || (m.role == "user"
                    && m.content
                        .starts_with(zeroclaw_api::tool_carrier::TOOL_RESULTS_PREFIX))
        })
        .count()
        .max(1)
}

/// Build the provider-facing population in which every turn older than the
/// newest `keep_prior_turns + 1` turns keeps its user prompt and closing
/// assistant reply but loses its tool-call and tool-result rows. The running
/// turn is always sent whole because the model needs its own results, so `0`
/// keeps tool context for the running turn only. Leading system messages and
/// the breadcrumb are copied through. A turn collapses as a unit: the assistant
/// row that issued the calls is replaced by one `[Tool exchange: …]` summary
/// row (the marker providers already recognise) and the rows that answered it
/// are left out, so no orphan call or result is created. A turn that ended on a
/// call or a result keeps only its prompt and the summary. `known_tools` holds
/// the lower-cased names of the tools the loop can execute; it is how a call
/// row is told apart from an ordinary reply whose JSON merely contains a
/// `tool_calls` array (see [`is_tool_call_carrier`]).
pub(crate) fn collapse_tool_context_older_than(
    history: &[ChatMessage],
    keep_prior_turns: usize,
    crumb_present: bool,
    known_tools: &HashSet<String>,
) -> CollapsedToolContext {
    let leading_system = history.iter().take_while(|m| is_system(m)).count();
    let body_start = leading_system + usize::from(crumb_present);
    let boundaries: Vec<usize> = history
        .iter()
        .enumerate()
        .skip(body_start)
        .filter(|(_, m)| opens_retention_turn(m))
        .map(|(i, _)| i)
        .collect();
    let protected = keep_prior_turns.saturating_add(1);
    if boundaries.len() <= protected {
        return CollapsedToolContext::identity(history);
    }
    let mut out = CollapsedToolContext::default();
    let mut cursor = 0;
    for turn in 0..boundaries.len() - protected {
        let boundary = boundaries[turn];
        for (row, message) in history.iter().enumerate().take(boundary + 1).skip(cursor) {
            out.keep(row, message.clone());
        }
        let span_start = boundary + 1;
        let span_end = boundaries[turn + 1];
        let closing = (span_end > span_start
            && is_closing_reply(&history[span_end - 1], known_tools))
        .then_some(span_end - 1);
        let drain_end = closing.unwrap_or(span_end);
        if drain_end > span_start {
            let drained = &history[span_start..drain_end];
            out.dropped_messages += drained.len();
            out.collapsed_turns += 1;
            // A turn with a closing reply is sent as prompt and reply alone:
            // user and assistant rows that alternate on every provider. The
            // summary stands in only where no reply closed the turn, so the
            // model still sees that calls were made and the prompt is not
            // left answered by nothing.
            if closing.is_none() && history[span_start].role == "assistant" {
                out.keep(
                    span_start,
                    ChatMessage::assistant(ChatMessage::pruned_tool_exchange_summary(
                        count_tool_calls(drained, known_tools),
                    )),
                );
            }
        }
        if let Some(row) = closing {
            out.keep(row, history[row].clone());
        }
        cursor = span_end;
    }
    for (row, message) in history.iter().enumerate().skip(cursor) {
        out.keep(row, message.clone());
    }
    out
}

/// Drop the oldest whole turn (after leading system messages and an optional
/// breadcrumb), preserving the most recent whole turn and the system prefix.
/// `crumb_present` is the OWNER's authoritative record that the population
/// carries the synthetic trim breadcrumb — never inferred from message text,
/// so a genuine user turn that happens to equal the localized breadcrumb
/// string keeps its turn-boundary role regardless of locale. Returns how many
/// messages were dropped — zero when only the newest turn remains, which the
/// caller treats as the unsatisfiable floor rather than silently claiming the
/// history fits.
pub(crate) fn drop_oldest_whole_turn(history: &mut Vec<ChatMessage>, crumb_present: bool) -> usize {
    let leading_system = history.iter().take_while(|m| is_system(m)).count();
    let body_start = leading_system + usize::from(crumb_present);
    let body = &history[body_start..];
    let boundaries: Vec<usize> = body
        .iter()
        .enumerate()
        .filter(|(_, m)| is_turn_boundary(m))
        .map(|(i, _)| body_start + i)
        .collect();
    if boundaries.len() <= 1 {
        return 0;
    }
    let drop_end = next_boundary_after(&boundaries, boundaries[0]);
    let dropped = drop_end - body_start;
    history.drain(body_start..drop_end);
    dropped
}

tokio::task_local! {
    /// Text the client asked to keep in front of the model whenever this turn
    /// trims history. The client owns it; the turn only carries it.
    ///
    /// Clearing is opt-out: any model loop that runs on the same task with a
    /// transcript of its own must run inside [`without_breadcrumb_context`],
    /// as `agent::run`, the delegate tool and a live SOP step of another agent
    /// do, or it inherits this text.
    static BREADCRUMB_CONTEXT: Option<Arc<str>>;
}

/// Run `future` with `context` appended to every breadcrumb row it writes,
/// whether a trim or a summary compaction writes it.
/// `None` or blank text writes the plain breadcrumb, also inside an outer
/// scope.
pub async fn scope_breadcrumb_context<F: std::future::Future>(
    context: Option<Arc<str>>,
    future: F,
) -> F::Output {
    let context = context.filter(|context| !context.trim().is_empty());
    BREADCRUMB_CONTEXT.scope(context, future).await
}

/// Run an independent transcript (a delegate, a subagent, a separate agent
/// run) without the calling turn's breadcrumb context: that context belongs
/// to the client's transcript and must not reach another transcript or its
/// provider.
pub async fn without_breadcrumb_context<F: std::future::Future>(future: F) -> F::Output {
    BREADCRUMB_CONTEXT.scope(None, future).await
}

pub(crate) fn scoped_breadcrumb_context() -> Option<Arc<str>> {
    BREADCRUMB_CONTEXT.try_with(Clone::clone).ok().flatten()
}

/// Markers around the summary of a compaction row, the other kind of row the
/// breadcrumb slot can hold (see `turn/summary_compaction.rs`).
pub(crate) const SUMMARY_OPEN: &str = "\n\n<summary>\n";
pub(crate) const SUMMARY_CLOSE: &str = "\n</summary>";

const CLIENT_CONTEXT_SEPARATOR: &str = "\n\n";

/// A row of the breadcrumb slot, split into what the runtime wrote and the
/// client context after it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BreadcrumbRow<'a> {
    /// The omission notice, or the whole summary block of a compaction row.
    own: &'a str,
    pub(crate) summary: Option<&'a str>,
    pub(crate) client_context: Option<&'a str>,
}

impl<'a> BreadcrumbRow<'a> {
    /// `None` when `message` has neither shape, so it is not the breadcrumb.
    pub(crate) fn parse(message: &'a ChatMessage) -> Option<Self> {
        if message.role != "user" {
            return None;
        }
        let content = message.content.as_str();
        let notice = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
        let notice_len = [
            notice.as_str(),
            crate::agent::history::HISTORY_TRIM_BREADCRUMB_CANONICAL,
        ]
        .into_iter()
        .find(|notice| content.starts_with(notice))
        .map(str::len);
        let (own_len, summary) = match notice_len {
            Some(len) => (len, None),
            None => {
                let (header, rest) = content.split_once(SUMMARY_OPEN)?;
                if header.contains('\n') {
                    return None;
                }
                // The model's summary may contain the marker, the client
                // context never does (see `breadcrumb_row`): the last one is real.
                let summary = rest.get(..rest.rfind(SUMMARY_CLOSE)?)?;
                let len = header.len() + SUMMARY_OPEN.len() + summary.len() + SUMMARY_CLOSE.len();
                (len, Some(summary))
            }
        };
        let (own, tail) = content.split_at(own_len);
        let client_context = match tail {
            "" => None,
            tail => Some(tail.strip_prefix(CLIENT_CONTEXT_SEPARATOR)?),
        };
        Some(Self {
            own,
            summary,
            client_context,
        })
    }
}

/// The client context as a summary row carries it: without the marker that
/// ends the summary.
pub(crate) fn escape_summary_close(context: &str) -> String {
    context.replace("</summary>", "&lt;/summary>")
}

/// A breadcrumb-slot row: the runtime's `own` text, then the client's context.
pub(crate) fn breadcrumb_row(own: &str, client_context: Option<&str>) -> ChatMessage {
    match client_context {
        Some(context) if own.ends_with(SUMMARY_CLOSE) => ChatMessage::user(format!(
            "{own}{CLIENT_CONTEXT_SEPARATOR}{}",
            escape_summary_close(context)
        )),
        Some(context) => ChatMessage::user(format!("{own}{CLIENT_CONTEXT_SEPARATOR}{context}")),
        None => ChatMessage::user(own),
    }
}

/// Front breadcrumb injected after the system messages so the model SEES that
/// earlier turns were cut and cannot confabulate dropped work as present.
/// Inside [`scope_breadcrumb_context`] it also carries the client's context,
/// which therefore outlives the turns the trim dropped.
pub fn breadcrumb() -> ChatMessage {
    let notice = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
    breadcrumb_row(&notice, scoped_breadcrumb_context().as_deref())
}

/// Put `context` in the existing breadcrumb row and keep the rest of it: the
/// notice, or the summary a compaction wrote there. The owner's record says
/// `row` is the breadcrumb. It is checked before overwriting, so a stale
/// record fails loudly instead of replacing a real message.
fn replace_client_context(row: Option<&mut ChatMessage>, context: &str) {
    if let Some(row) = row
        && let Some(parsed) = BreadcrumbRow::parse(row)
    {
        let replacement = breadcrumb_row(parsed.own, Some(context));
        *row = replacement;
    } else {
        debug_assert!(
            false,
            "crumb_present names a row that is not the breadcrumb"
        );
    }
}

/// Insert the trim breadcrumb after the leading system messages unless the
/// owner's `crumb_present` record says one is already sitting there. Returns
/// whether a breadcrumb is present after the call, so the caller can store it
/// as the population's authoritative provenance instead of re-inferring it
/// from text later.
///
/// An existing breadcrumb is rewritten only inside
/// [`scope_breadcrumb_context`], so a later trim carries the client's current
/// context rather than the one from the trim that first wrote it. The rewrite
/// costs no extra cache: the trim calling this already changed the prefix.
pub fn insert_breadcrumb_deduped(history: &mut Vec<ChatMessage>, crumb_present: bool) -> bool {
    let system_count = history.iter().take_while(|m| is_system(m)).count();
    if !crumb_present {
        history.insert(system_count, breadcrumb());
    } else if let Some(context) = scoped_breadcrumb_context() {
        replace_client_context(history.get_mut(system_count), &context);
    }
    true
}

/// [`insert_breadcrumb_deduped`] for structured history: an existing breadcrumb
/// is rewritten only inside [`scope_breadcrumb_context`] and otherwise keeps
/// the client context it already carries. The owning Agent tracks whether a
/// synthetic breadcrumb exists.
pub(crate) fn insert_conversation_breadcrumb(
    history: &mut Vec<ConversationMessage>,
    crumb_present: bool,
) {
    let system_count = history
        .iter()
        .take_while(|message| is_conversation_system(message))
        .count();
    if !crumb_present {
        history.insert(system_count, ConversationMessage::Chat(breadcrumb()));
    } else if let Some(context) = scoped_breadcrumb_context() {
        let row = match history.get_mut(system_count) {
            Some(ConversationMessage::Chat(row)) => Some(row),
            _ => None,
        };
        replace_client_context(row, &context);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_providers::{ToolCall, ToolResultMessage};

    fn sys(c: &str) -> ChatMessage {
        ChatMessage::system(c)
    }
    fn user(c: &str) -> ChatMessage {
        ChatMessage::user(c)
    }
    fn asst(c: &str) -> ChatMessage {
        ChatMessage::assistant(c)
    }
    fn tool(c: &str) -> ChatMessage {
        ChatMessage::tool(c)
    }

    #[test]
    fn max_iteration_summary_prompt_is_recognised_and_nothing_else() {
        for exhaustion in [
            "Agent exceeded maximum tool iterations (10)",
            "Agent exhausted the execution-tree iteration budget",
        ] {
            assert!(is_max_iteration_summary_prompt(&format!(
                "{exhaustion}{MAX_ITERATION_SUMMARY_PROMPT_SUFFIX}"
            )));
        }
        assert!(!is_max_iteration_summary_prompt(
            "Please provide your best answer based on the work completed so far."
        ));
        assert!(!is_max_iteration_summary_prompt(&format!(
            "my own words{MAX_ITERATION_SUMMARY_PROMPT_SUFFIX}"
        )));
    }

    /// A declared native tool-result carrier for one image: the envelope the
    /// runtime writes, with the attachment at the fixed position.
    fn image_tool_carrier(target: &str) -> String {
        let attachments = vec![zeroclaw_api::media::RenderedMarker {
            target: target.to_string(),
            kind: zeroclaw_api::media::MarkerKind::Image,
        }];
        serde_json::json!({
            "tool_call_id": "call_image",
            "content": "",
            "attachments": zeroclaw_api::tool_carrier::render_native_attachments(&attachments),
        })
        .to_string()
    }

    fn conversation_system(content: &str) -> ConversationMessage {
        ConversationMessage::Chat(ChatMessage::system(content))
    }

    fn conversation_user(content: &str) -> ConversationMessage {
        ConversationMessage::Chat(ChatMessage::user(content))
    }

    fn conversation_assistant(content: &str) -> ConversationMessage {
        ConversationMessage::Chat(ChatMessage::assistant(content))
    }

    fn push_tool_exchange(history: &mut Vec<ConversationMessage>, index: usize) {
        let id = format!("call-{index}");
        history.push(ConversationMessage::AssistantToolCalls {
            text: Some(format!("calling tool {index}")),
            tool_calls: vec![ToolCall {
                id: id.clone(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            reasoning_content: None,
        });
        history.push(ConversationMessage::ToolResults(vec![ToolResultMessage {
            session_prompt_tool_result: false,
            tool_call_id: id,
            content: format!("result {index}"),
            tool_name: "shell".into(),
        }]));
    }

    fn assert_structural_tool_pairs(history: &[ConversationMessage]) {
        for (index, message) in history.iter().enumerate() {
            match message {
                ConversationMessage::AssistantToolCalls { tool_calls, .. } => {
                    let Some(ConversationMessage::ToolResults(results)) = history.get(index + 1)
                    else {
                        panic!("assistant tool calls must be followed by tool results");
                    };
                    assert_eq!(results.len(), tool_calls.len());
                    assert_eq!(results[0].tool_call_id, tool_calls[0].id);
                }
                ConversationMessage::ToolResults(_) => assert!(matches!(
                    index
                        .checked_sub(1)
                        .and_then(|previous| history.get(previous)),
                    Some(ConversationMessage::AssistantToolCalls { .. })
                )),
                ConversationMessage::Chat(_) => {}
            }
        }
    }

    #[test]
    fn trim_conversation_to_recent_turns_keeps_single_tool_heavy_turn_over_cap() {
        let mut history = vec![conversation_user("run the workflow")];
        for index in 0..31 {
            push_tool_exchange(&mut history, index);
        }
        history.push(conversation_assistant("workflow complete"));
        assert_eq!(history.len(), 64);

        let result = trim_conversation_to_recent_turns(history, 50, false);

        assert!(!result.trimmed);
        assert_eq!(result.dropped_messages, 0);
        assert_eq!(result.dropped_turns, 0);
        assert_eq!(result.kept_turns, 1);
        assert_eq!(result.history.len(), 64);
        assert!(matches!(
            result.history.first(),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == "run the workflow"
        ));
        assert!(matches!(
            result.history.last(),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == "workflow complete"
        ));
        assert_structural_tool_pairs(&result.history);
    }

    #[test]
    fn trim_conversation_to_recent_turns_drops_old_turn_at_one_turn_limit() {
        let mut history = vec![
            conversation_user("old request"),
            conversation_assistant("old answer"),
            conversation_user("new request"),
        ];
        for index in 0..25 {
            push_tool_exchange(&mut history, index);
        }
        history.push(conversation_assistant("new answer"));

        let result = trim_conversation_to_recent_turns(history, 1, false);

        assert!(result.trimmed);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.kept_turns, 1);
        assert!(matches!(
            result.history.first(),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == "new request"
        ));
        assert!(matches!(
            result.history.last(),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == "new answer"
        ));
        assert_structural_tool_pairs(&result.history);
    }

    #[test]
    fn structured_turn_trim_preserves_context_and_remaps_only_retained_replies() {
        for had_breadcrumb in [false, true] {
            let mut history = vec![conversation_system("system")];
            let original_breadcrumb = breadcrumb_row(&breadcrumb().content, Some("client context"));
            if had_breadcrumb {
                history.push(ConversationMessage::Chat(original_breadcrumb.clone()));
            }
            let first_turn = history.len();
            history.extend([
                conversation_user("old request"),
                conversation_assistant("old answer"),
                conversation_user("new request"),
                conversation_assistant("new answer"),
            ]);
            let mut replies = std::collections::BTreeMap::from([
                (first_turn + 1, "old occurrence".to_owned()),
                (first_turn + 3, "new occurrence".to_owned()),
            ]);
            let mut trim =
                trim_conversation_with_reply_rows(history, 1, had_breadcrumb, &mut replies);
            assert!(trim.trimmed);
            assert_eq!(trim.dropped_messages, 2);
            assert_eq!(trim.history.len(), 3 + usize::from(had_breadcrumb));

            insert_conversation_breadcrumb(&mut trim.history, had_breadcrumb);
            assert_eq!(trim.history.len(), 4);
            let ConversationMessage::Chat(crumb) = &trim.history[1] else {
                panic!("expected the breadcrumb after the system row");
            };
            if had_breadcrumb {
                assert_eq!(crumb.content, original_breadcrumb.content);
            } else {
                assert_eq!(crumb.content, breadcrumb().content);
            }
            assert_eq!(
                replies,
                std::collections::BTreeMap::from([(3, "new occurrence".to_owned())])
            );
            assert!(matches!(
                &trim.history[3],
                ConversationMessage::Chat(message)
                    if message.role == "assistant" && message.content == "new answer"
            ));
        }
    }

    #[test]
    fn trim_conversation_to_recent_turns_counts_turns_not_tool_rows() {
        let mut history = vec![conversation_system("system")];
        for turn in 0..60 {
            history.push(conversation_user(&format!("request {turn}")));
            for tool in 0..3 {
                push_tool_exchange(&mut history, turn * 10 + tool);
            }
            history.push(conversation_assistant(&format!("answer {turn}")));
        }

        let result = trim_conversation_to_recent_turns(history, 50, false);

        assert!(result.trimmed);
        assert_eq!(result.dropped_turns, 10);
        assert_eq!(result.kept_turns, 50);
        assert!(matches!(
            result.history.get(1),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == "request 10"
        ));
        assert!(matches!(
            result.history.last(),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == "answer 59"
        ));
        assert_structural_tool_pairs(&result.history);
    }

    #[test]
    fn trim_conversation_to_recent_turns_zero_cap_preserves_newest_complete_turn() {
        let history = vec![
            conversation_user("old request"),
            conversation_assistant("old answer"),
            conversation_user("new request"),
            conversation_assistant("new answer"),
        ];

        let result = trim_conversation_to_recent_turns(history, 0, false);

        assert!(result.trimmed);
        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.kept_turns, 1);
        assert_eq!(result.history.len(), 2);
        assert!(matches!(
            result.history.first(),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == "new request"
        ));
    }

    #[test]
    fn trim_conversation_to_recent_turns_excludes_and_normalizes_system_messages() {
        let history = vec![
            conversation_system("primary system"),
            conversation_user("old request"),
            conversation_assistant("old answer"),
            conversation_system("late system"),
            conversation_user("new request"),
            conversation_assistant("new answer"),
        ];

        let result = trim_conversation_to_recent_turns(history, 1, false);

        assert!(result.trimmed);
        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.kept_turns, 1);
        assert_eq!(result.history.len(), 4);
        assert!(matches!(
            &result.history[..],
            [
                ConversationMessage::Chat(first_system),
                ConversationMessage::Chat(second_system),
                ConversationMessage::Chat(user),
                ConversationMessage::Chat(assistant),
            ] if first_system.role == "system"
                && first_system.content == "primary system"
                && second_system.role == "system"
                && second_system.content == "late system"
                && user.role == "user"
                && user.content == "new request"
                && assistant.role == "assistant"
                && assistant.content == "new answer"
        ));
    }

    #[test]
    fn trim_conversation_to_recent_turns_under_cap_preserves_late_system_order() {
        let history = vec![
            conversation_user("request"),
            conversation_assistant("answer"),
            conversation_system("late system"),
        ];
        let original = serde_json::to_value(&history).expect("fixture should serialize");

        let result = trim_conversation_to_recent_turns(history, 3, false);

        assert!(!result.trimmed);
        assert_eq!(result.dropped_messages, 0);
        assert_eq!(result.dropped_turns, 0);
        assert_eq!(result.kept_turns, 1);
        assert_eq!(
            serde_json::to_value(&result.history).expect("result should serialize"),
            original,
            "under-cap history must remain shape- and order-identical"
        );
    }

    #[test]
    fn trim_conversation_to_recent_turns_non_system_at_cap_preserves_late_system_order() {
        let history = vec![
            conversation_user("request"),
            conversation_assistant("answer"),
            conversation_system("late system"),
        ];
        let original = serde_json::to_value(&history).expect("fixture should serialize");

        let result = trim_conversation_to_recent_turns(history, 1, false);

        assert!(!result.trimmed);
        assert_eq!(result.dropped_messages, 0);
        assert_eq!(result.dropped_turns, 0);
        assert_eq!(result.kept_turns, 1);
        assert_eq!(
            serde_json::to_value(&result.history).expect("result should serialize"),
            original,
            "system messages must not create cap pressure or change history order"
        );
    }

    #[test]
    fn trim_conversation_to_recent_turns_leaves_history_without_user_boundary_unchanged() {
        let mut history = vec![conversation_system("system")];
        push_tool_exchange(&mut history, 0);
        history.push(conversation_assistant("done"));
        let original = serde_json::to_value(&history).expect("fixture should serialize");

        let result = trim_conversation_to_recent_turns(history, 1, false);

        assert!(!result.trimmed);
        assert_eq!(result.dropped_messages, 0);
        assert_eq!(result.dropped_turns, 0);
        assert_eq!(result.kept_turns, 0);
        assert_eq!(
            serde_json::to_value(&result.history).expect("result should serialize"),
            original
        );
        assert_structural_tool_pairs(&result.history);
    }

    #[test]
    fn trim_conversation_to_recent_turns_counts_later_user_matching_breadcrumb() {
        let breadcrumb_content = breadcrumb().content;
        let history = vec![
            conversation_system("system"),
            conversation_user("old request"),
            conversation_assistant("old answer"),
            conversation_user(&breadcrumb_content),
            conversation_assistant("new answer"),
        ];

        let result = trim_conversation_to_recent_turns(history, 1, false);

        assert!(result.trimmed);
        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.kept_turns, 1);
        assert!(matches!(
            &result.history[..],
            [
                ConversationMessage::Chat(system),
                ConversationMessage::Chat(user),
                ConversationMessage::Chat(assistant),
            ] if system.role == "system"
                && user.role == "user"
                && user.content == breadcrumb_content
                && assistant.role == "assistant"
                && assistant.content == "new answer"
        ));
    }

    #[test]
    fn trim_conversation_to_recent_turns_does_not_mistake_first_user_for_breadcrumb() {
        let breadcrumb_content = breadcrumb().content;
        let history = vec![
            conversation_system("system"),
            conversation_user(&breadcrumb_content),
            conversation_assistant("old answer"),
            conversation_user("new request"),
            conversation_assistant("new answer"),
        ];

        let result = trim_conversation_to_recent_turns(history, 1, false);

        assert!(result.trimmed);
        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.kept_turns, 1);
        assert!(matches!(
            &result.history[..],
            [
                ConversationMessage::Chat(system),
                ConversationMessage::Chat(user),
                ConversationMessage::Chat(assistant),
            ] if system.role == "system"
                && user.role == "user"
                && user.content == "new request"
                && assistant.role == "assistant"
                && assistant.content == "new answer"
        ));
    }

    #[test]
    fn trim_conversation_to_recent_turns_drops_minimum_oldest_turns_for_turn_cap() {
        let history = vec![
            conversation_user("old request"),
            conversation_assistant("old answer"),
            conversation_user("middle request"),
            conversation_assistant("middle answer"),
            conversation_user("new request"),
            conversation_assistant("new answer"),
        ];

        let result = trim_conversation_to_recent_turns(history, 2, false);

        assert!(result.trimmed);
        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.kept_turns, 2);
        assert_eq!(result.history.len(), 4);
        assert!(matches!(
            result.history.first(),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == "middle request"
        ));
        assert!(matches!(
            result.history.last(),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == "new answer"
        ));
    }

    #[test]
    fn trim_conversation_to_recent_turns_second_trim_excludes_leading_breadcrumb() {
        let mut history = vec![
            conversation_system("system"),
            ConversationMessage::Chat(breadcrumb()),
            conversation_user("old request"),
            conversation_assistant("old answer"),
            conversation_user("middle request"),
            conversation_assistant("middle answer"),
        ];

        let first = trim_conversation_to_recent_turns(history, 2, true);
        assert!(
            !first.trimmed,
            "a synthetic breadcrumb must not push an exactly-at-cap body over the limit"
        );

        history = first.history;
        history.push(conversation_user("new request"));
        history.push(conversation_assistant("new answer"));
        let mut second = trim_conversation_to_recent_turns(history, 2, true);

        assert!(second.trimmed);
        assert_eq!(second.dropped_messages, 2);
        assert_eq!(second.dropped_turns, 1);
        assert_eq!(second.kept_turns, 2);
        assert_eq!(second.history.len(), 6, "the breadcrumb is kept");
        insert_conversation_breadcrumb(&mut second.history, true);
        let breadcrumb_content = breadcrumb().content;
        assert_eq!(
            second
                .history
                .iter()
                .filter(|message| matches!(
                    message,
                    ConversationMessage::Chat(chat)
                        if chat.role == "user" && chat.content == breadcrumb_content
                ))
                .count(),
            1
        );
        assert!(matches!(
            second.history.get(2),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == "middle request"
        ));
        assert!(matches!(
            second.history.last(),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == "new answer"
        ));
    }

    #[test]
    fn under_budget_is_untouched() {
        let h = vec![sys("s"), user("hi"), asst("yo")];
        let n = h.len();
        let r = trim_to_recent_turns_with_crumb(h, 1_000_000, false);
        assert!(!r.trimmed);
        assert_eq!(r.history.len(), n);
        assert_eq!(r.dropped_turns, 0);
    }

    #[test]
    fn zero_budget_is_untouched() {
        let h = vec![sys("s"), user("hi"), asst("yo")];
        let n = h.len();
        let r = trim_to_recent_turns_with_crumb(h, 0, false);
        assert!(!r.trimmed);
        assert_eq!(r.history.len(), n);
    }

    #[test]
    fn drops_oldest_whole_turns_keeps_system() {
        let big = "x".repeat(2000);
        let h = vec![
            sys("system"),
            user(&format!("turn1 {big}")),
            asst("a1"),
            user(&format!("turn2 {big}")),
            asst("a2"),
            user("turn3 short"),
            asst("a3"),
        ];
        let r = trim_to_recent_turns_with_crumb(h, 200, false);
        assert!(r.trimmed);
        assert_eq!(r.history[0].role, "system");
        assert!(r.dropped_turns >= 1);
        assert!(r.kept_turns >= 1);
        // most recent turn survived
        assert!(r.history.iter().any(|m| m.content.contains("turn3 short")));
    }

    #[test]
    fn token_accounting_is_populated_and_coherent() {
        let big = "x".repeat(2000);
        let h = vec![
            sys("system"),
            user(&format!("turn1 {big}")),
            asst("a1"),
            user(&format!("turn2 {big}")),
            asst("a2"),
            user("turn3 short"),
            asst("a3"),
        ];
        let r = trim_to_recent_turns_with_crumb(h, 200, false);
        assert!(r.trimmed);
        // the sick-log fields must reflect a real reduction
        assert!(r.tokens_before > r.tokens_after);
        assert!(r.tokens_before > 200, "before should exceed budget");
        assert!(
            r.tokens_before.saturating_sub(r.tokens_after) > 0,
            "reclaimed must be positive when trimmed"
        );
    }

    #[test]
    fn untouched_reports_equal_before_after() {
        let h = vec![sys("s"), user("hi"), asst("yo")];
        let r = trim_to_recent_turns_with_crumb(h, 1_000_000, false);
        assert!(!r.trimmed);
        assert_eq!(r.tokens_before, r.tokens_after);
    }

    #[test]
    fn never_splits_tool_pair() {
        let big = "y".repeat(2000);
        let h = vec![
            sys("system"),
            user(&format!("turn1 {big}")),
            asst("calling tool"),
            tool("tool_use_1 result"),
            user("[Tool results]\nmore"),
            asst("done1"),
            user("turn2 short"),
            asst("done2"),
        ];
        let r = trim_to_recent_turns_with_crumb(h, 150, false);
        assert!(r.trimmed);
        // a tool row must never appear without its preceding assistant turn-head
        let mut seen_user = false;
        for m in &r.history {
            if is_turn_boundary(m) {
                seen_user = true;
            }
            if m.role == "tool" {
                assert!(seen_user, "tool result kept without its turn head");
            }
        }
    }

    /// Known limit of prefix provenance: the trimmer identifies a prompt-mode
    /// tool-result row as a `user` row whose content starts with
    /// `[Tool results]`, so a genuine user message that happens to begin with
    /// that prefix is grouped with the preceding assistant turn instead of
    /// opening a turn of its own. This pins that grouping: the row is dropped
    /// together with that turn and never counted as an independent turn.
    #[test]
    fn user_text_matching_tool_results_prefix_is_dropped_with_its_turn() {
        let history = vec![
            sys("system"),
            user("old request"),
            asst("old answer"),
            user("[Tool results]\nthis is literal user text"),
            asst("middle answer"),
            user("new request"),
            asst("new answer"),
        ];

        let result = trim_to_recent_turn_count(history, 1, false);

        assert!(result.trimmed);
        assert_eq!(
            result.dropped_turns, 1,
            "the prefix-matching row must not count as a turn of its own"
        );
        assert_eq!(result.kept_turns, 1);
        assert_eq!(result.dropped_messages, 4);
        assert!(
            !result
                .history
                .iter()
                .any(|message| message.content == "[Tool results]\nthis is literal user text"),
            "the prefix-matching row drops with its turn rather than surviving as its own"
        );
    }

    #[test]
    fn keeps_last_turn_even_if_over_budget() {
        let huge = "z".repeat(10_000);
        let h = vec![
            sys("system"),
            user("old"),
            asst("a"),
            user(&format!("recent {huge}")),
            asst("a2"),
        ];
        let r = trim_to_recent_turns_with_crumb(h, 50, false);
        // last turn alone exceeds budget; option a keeps it rather than nuking.
        assert!(r.kept_turns >= 1);
        assert!(r.history.iter().any(|m| m.content.contains("recent")));
    }

    #[test]
    fn breadcrumb_is_user_role() {
        assert_eq!(breadcrumb().role, "user");
    }

    #[test]
    fn trimmed_history_has_no_orphan_tool_calls() {
        use crate::agent::history_pruner::remove_orphaned_tool_messages;
        let big = "q".repeat(3000);
        let asst_call = |id: &str| {
            asst(
                &serde_json::json!({
                    "content": "",
                    "tool_calls": [{"id": id, "name": "file_read", "arguments": "{}"}]
                })
                .to_string(),
            )
        };
        let tool_res =
            |id: &str| tool(&serde_json::json!({"tool_call_id": id, "content": "ok"}).to_string());
        let h = vec![
            sys("system"),
            user(&format!("turn1 {big}")),
            asst_call("call_1"),
            tool_res("call_1"),
            asst("summary1"),
            user("turn2"),
            asst_call("call_2"),
            tool_res("call_2"),
            asst("summary2"),
        ];
        let r = trim_to_recent_turns_with_crumb(h, 200, false);
        assert!(r.trimmed, "oversized history must trim");
        let mut kept = r.history.clone();
        let swept = remove_orphaned_tool_messages(&mut kept);
        assert_eq!(
            swept.removed, 0,
            "whole-turn trim must leave zero orphan tool messages; the orphan \
             sweep (the anti-400 net) should find nothing to remove"
        );
        assert_eq!(kept.len(), r.history.len(), "no messages removed by sweep");
    }

    #[test]
    fn preserves_kept_tool_call_id_envelope_when_trimming_whole_turns() {
        let old_big = "old ".repeat(2000);
        let envelope = serde_json::json!({
            "tool_call_id": "call_1",
            "content": "raw tool output",
        });
        let h = vec![
            sys("system"),
            user(&format!("old turn {old_big}")),
            asst("old answer"),
            user("recent"),
            asst("calling tool"),
            tool(&envelope.to_string()),
            asst("done"),
        ];

        let r = trim_to_recent_turns_with_crumb(h, 200, false);

        assert!(r.trimmed, "oversized history must drop an old whole turn");
        assert_eq!(r.dropped_turns, 1);
        let kept_tool = r
            .history
            .iter()
            .find(|msg| msg.role == "tool")
            .expect("recent tool result should be kept");
        let kept_envelope: serde_json::Value =
            serde_json::from_str(&kept_tool.content).expect("tool content remains JSON");
        assert_eq!(
            kept_envelope
                .get("tool_call_id")
                .and_then(serde_json::Value::as_str),
            Some("call_1"),
        );
        assert_eq!(
            kept_envelope
                .get("content")
                .and_then(serde_json::Value::as_str),
            Some("raw tool output"),
        );
    }

    #[test]
    fn breadcrumb_inserts_after_leading_system() {
        let big = "w".repeat(3000);
        let h = vec![
            sys("sysA"),
            sys("sysB"),
            user(&format!("old {big}")),
            asst("a"),
            user("recent"),
            asst("a2"),
        ];
        let r = trim_to_recent_turns_with_crumb(h, 120, false);
        assert!(r.trimmed);
        let mut trimmed = r.history;
        let system_count = trimmed.iter().take_while(|m| m.role == "system").count();
        trimmed.insert(system_count, breadcrumb());
        assert_eq!(trimmed[0].role, "system");
        assert_eq!(trimmed[system_count].role, "user");
        assert!(
            trimmed[..system_count].iter().all(|m| m.role == "system"),
            "breadcrumb must sit after every leading system message"
        );
    }

    #[test]
    fn second_budget_trim_excludes_explicit_leading_breadcrumb_from_turn_counts() {
        let old = "old ".repeat(2_000);
        let history = vec![
            sys("system"),
            breadcrumb(),
            user(&old),
            asst("old answer"),
            user("new request"),
            asst("new answer"),
        ];

        let result = trim_to_recent_turns_with_crumb(history, 200, true);

        assert!(result.trimmed);
        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.kept_turns, 1);
        assert!(result.history.iter().any(|m| m.content == "new request"));
    }

    #[test]
    fn second_count_trim_excludes_explicit_leading_breadcrumb_from_turn_counts() {
        let history = vec![
            sys("system"),
            breadcrumb(),
            user("old request"),
            asst("old answer"),
            user("new request"),
            asst("new answer"),
        ];

        let result = trim_to_recent_turn_count(history, 1, true);

        assert!(result.trimmed);
        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.kept_turns, 1);
        assert!(result.history.iter().any(|m| m.content == "new request"));
    }

    #[test]
    fn reported_budget_trims_when_reported_exceeds_budget() {
        let big = "x".repeat(2000);
        let h = vec![
            sys("system"),
            user(&format!("turn1 {big}")),
            asst("a1"),
            user(&format!("turn2 {big}")),
            asst("a2"),
            user("turn3 short"),
            asst("a3"),
        ];
        let estimated = estimate_history_tokens(&h);
        let reported = estimated * 4;
        let budget = reported / 2;
        let r = trim_to_reported_budget(h, budget, reported, estimated, 0);
        assert!(
            r.trimmed,
            "must trim when provider-reported tokens exceed budget"
        );
        assert!(r.dropped_turns >= 1);
        assert!(r.history.iter().any(|m| m.content.contains("turn3 short")));
    }

    #[test]
    fn reported_budget_no_trim_when_real_tokens_fit() {
        let h = vec![sys("system"), user("hi"), asst("hello")];
        let estimated = estimate_history_tokens(&h);
        let r = trim_to_reported_budget(h, estimated * 4, estimated, estimated, 0);
        assert!(!r.trimmed);
    }

    #[test]
    fn reported_budget_trims_under_extreme_ratio() {
        let big = "x".repeat(4000);
        let h = vec![
            sys("system"),
            user(&format!("old {big}")),
            asst("a1"),
            user("recent short"),
            asst("a2"),
        ];
        let estimated = estimate_history_tokens(&h);
        let reported = estimated * 5000;
        let budget = reported / 100;
        let r = trim_to_reported_budget(h, budget, reported, estimated, 0);
        assert!(r.trimmed, "extreme ratio must still enforce, not no-op");
        assert!(r.history.iter().any(|m| m.content.contains("recent short")));
    }

    #[test]
    fn reported_budget_reserves_room_for_large_native_tool_schema() {
        let big = "x".repeat(2000);
        let h = vec![
            sys("system"),
            user(&format!("turn1 {big}")),
            asst("a1"),
            user(&format!("turn2 {big}")),
            asst("a2"),
            user("turn3 short"),
            asst("a3"),
        ];
        // A large native tool schema that a provider would serialize into the
        // request and count in `input_tokens` alongside the messages.
        let spec = crate::tools::ToolSpec::new(
            "large_schema_tool",
            "a tool with a very large parameter schema",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "payload": {
                        "type": "string",
                        "description": "big".repeat(300),
                    }
                }
            }),
        );
        let tool_tokens = crate::agent::history::estimate_tool_schema_tokens(&[spec]);
        assert!(
            tool_tokens > 0,
            "a large tool schema must contribute a nonzero token estimate"
        );

        // Faithful provider: reported == messages + tool schemas.
        let estimated = estimate_history_tokens(&h) + tool_tokens;
        let reported = estimated;
        let budget = reported / 2;
        assert!(budget > tool_tokens, "budget must leave headroom for tools");

        let r = trim_to_reported_budget(h, budget, reported, estimated, tool_tokens);
        assert!(
            r.trimmed,
            "must trim when reported population exceeds budget"
        );
        let kept_total = estimate_history_tokens(&r.history) + tool_tokens;
        assert!(
            kept_total <= budget,
            "retained history plus constant tool schemas must fit the budget (kept {kept_total}, budget {budget})"
        );
        assert_eq!(
            r.tokens_after, kept_total,
            "tokens_after must cover the full provider population, tool schemas included"
        );
        assert!(r.history.iter().any(|m| m.content.contains("turn3 short")));
    }

    #[test]
    fn reported_budget_calibrates_selection_against_the_measured_population() {
        // `reported_population_estimated` describes the population that produced
        // `reported` — the pre-request transcript. `history` here is the
        // already-appended transcript (the provider calls back with a larger
        // estimate after the assistant/tool output was added). The selection
        // target must scale from the MEASURED population, not from the fresher,
        // larger post-append estimate, or the retained set would exceed the
        // budget once calibrated.
        let big = "x".repeat(2000);
        // The measured (pre-request) population: several substantial turns so
        // there is plenty of room to trim toward the budget.
        let mut measured = vec![sys("system")];
        for i in 0..8 {
            measured.push(user(format!("m{i} {big}").as_str()));
            measured.push(asst(format!("a{i}").as_str()));
        }
        let reported = estimate_history_tokens(&measured) * 4;
        let budget = reported / 2;
        let measured_population_estimated = estimate_history_tokens(&measured);

        // Post-request append: this iteration's assistant output lands on the
        // same transcript `trim_to_reported_budget` sees, making it larger than
        // the measured population — but small enough that the newest whole turn
        // still fits the post-trim target (no oversized-turn exception).
        let appended = "y".repeat(400);
        let mut history = measured;
        history.push(ChatMessage::assistant(&appended));
        assert!(
            estimate_history_tokens(&history) > measured_population_estimated,
            "the appended output must make the post-append estimate the larger one"
        );

        let r =
            trim_to_reported_budget(history, budget, reported, measured_population_estimated, 0);
        assert!(r.trimmed, "must trim when reported exceeds budget");
        assert!(
            r.tokens_after <= budget,
            "selection must not outpace the calibration ratio: tokens_after {} > budget {budget}",
            r.tokens_after
        );
        // The retained history must also fit the budget under the measured
        // calibration ratio (the calibration's own check).
        let kept = estimate_history_tokens(&r.history);
        let calibrated = (kept as f64 * reported as f64
            / measured_population_estimated.max(1) as f64)
            .round() as u64;
        assert!(
            calibrated <= budget as u64,
            "retained history must respect the budget under the measured ratio \
             (calibrated {calibrated}, budget {budget})"
        );
    }

    #[tokio::test]
    async fn breadcrumb_carries_the_scoped_client_context() {
        let notice = breadcrumb().content;
        let mut h = vec![sys("system"), user("turn1"), asst("a1")];
        let present = scope_breadcrumb_context(Some(Arc::from("sources: a, b")), async {
            insert_breadcrumb_deduped(&mut h, false)
        })
        .await;
        assert!(present);
        assert_eq!(h[1].role, "user");
        assert_eq!(h[1].content, format!("{notice}\n\nsources: a, b"));
        assert_eq!(h.len(), 4);
    }

    #[tokio::test]
    async fn a_later_trim_rewrites_the_existing_breadcrumb_only_inside_a_scope() {
        let notice = breadcrumb().content;
        let mut h = vec![sys("system"), user("turn1"), asst("a1")];
        let present = scope_breadcrumb_context(Some(Arc::from("old ledger")), async {
            insert_breadcrumb_deduped(&mut h, false)
        })
        .await;

        // No scope: the stored breadcrumb, client text included, is kept.
        insert_breadcrumb_deduped(&mut h, present);
        assert_eq!(h[1].content, format!("{notice}\n\nold ledger"));

        scope_breadcrumb_context(Some(Arc::from("new ledger")), async {
            insert_breadcrumb_deduped(&mut h, present)
        })
        .await;
        assert_eq!(h[1].content, format!("{notice}\n\nnew ledger"));
        assert_eq!(h.len(), 4, "the rewrite must not add a second breadcrumb");
        assert_eq!(h[2].content, "turn1");
    }

    /// The structured counterpart: a turn-count trim drops whole turns, and
    /// must not drop the client's context with them.
    #[tokio::test]
    async fn a_structured_trim_keeps_the_client_context_until_it_is_replaced() {
        fn crumb_row(history: &[ConversationMessage]) -> &str {
            match &history[1] {
                ConversationMessage::Chat(message) => &message.content,
                other => panic!("expected the breadcrumb, got {other:?}"),
            }
        }
        fn trim_after_a_new_turn(history: &mut Vec<ConversationMessage>, crumb_present: bool) {
            history.push(conversation_user("next request"));
            history.push(conversation_assistant("next answer"));
            let trim = trim_conversation_to_recent_turns(std::mem::take(history), 1, crumb_present);
            assert!(trim.trimmed);
            assert_eq!(trim.dropped_messages, 2);
            assert_eq!(trim.kept_turns, 1);
            *history = trim.history;
            insert_conversation_breadcrumb(history, crumb_present);
            assert_eq!(history.len(), 4, "one breadcrumb and the newest turn");
        }

        let notice = breadcrumb().content;
        let mut history = vec![
            conversation_system("system"),
            conversation_user("first request"),
            conversation_assistant("first answer"),
        ];
        scope_breadcrumb_context(Some(Arc::from("old ledger")), async {
            trim_after_a_new_turn(&mut history, false);
        })
        .await;
        assert_eq!(crumb_row(&history), format!("{notice}\n\nold ledger"));

        // Turns that send no context, or a blank one, leave it in place.
        trim_after_a_new_turn(&mut history, true);
        assert_eq!(crumb_row(&history), format!("{notice}\n\nold ledger"));
        scope_breadcrumb_context(Some(Arc::from("  ")), async {
            trim_after_a_new_turn(&mut history, true);
        })
        .await;
        assert_eq!(crumb_row(&history), format!("{notice}\n\nold ledger"));

        scope_breadcrumb_context(Some(Arc::from("new ledger")), async {
            trim_after_a_new_turn(&mut history, true);
        })
        .await;
        assert_eq!(crumb_row(&history), format!("{notice}\n\nnew ledger"));
    }

    /// A compaction leaves its summary in the breadcrumb slot. A later trim
    /// must put the client's context beside that summary, not skip it and not
    /// replace the summary.
    #[tokio::test]
    async fn a_trim_after_a_compaction_updates_the_context_and_keeps_the_summary() {
        let summary_row = format!("[summarized]{SUMMARY_OPEN}goals and facts{SUMMARY_CLOSE}");
        let mut flat = vec![sys("system"), user(&summary_row), user("turn1")];
        let mut structured = vec![
            conversation_system("system"),
            conversation_user(&summary_row),
            conversation_user("turn1"),
        ];
        for context in ["old ledger", "new ledger"] {
            scope_breadcrumb_context(Some(Arc::from(context)), async {
                insert_breadcrumb_deduped(&mut flat, true);
                insert_conversation_breadcrumb(&mut structured, true);
            })
            .await;
            let expected = format!("{summary_row}\n\n{context}");
            assert_eq!(flat[1].content, expected);
            let ConversationMessage::Chat(row) = &structured[1] else {
                panic!("expected the breadcrumb, got {:?}", structured[1]);
            };
            assert_eq!(row.content, expected);
        }
        assert_eq!((flat.len(), structured.len()), (3, 3));

        // A turn without a context leaves the row as it is.
        insert_breadcrumb_deduped(&mut flat, true);
        assert_eq!(flat[1].content, format!("{summary_row}\n\nnew ledger"));
    }

    #[test]
    fn client_text_shaped_like_a_summary_is_not_read_as_one() {
        let notice = breadcrumb().content;
        let context = format!("mine{SUMMARY_OPEN}not a summary{SUMMARY_CLOSE}");
        let row = breadcrumb_row(&notice, Some(&context));
        let parsed = BreadcrumbRow::parse(&row).expect("a breadcrumb row");
        assert_eq!(parsed.summary, None);
        assert_eq!(parsed.client_context, Some(context.as_str()));

        let own = format!("[summarized]{SUMMARY_OPEN}real{SUMMARY_CLOSE}");
        let row = breadcrumb_row(&own, Some(&context));
        let parsed = BreadcrumbRow::parse(&row).expect("a summary row");
        assert_eq!(parsed.summary, Some("real"));
        assert_eq!(
            parsed.client_context,
            Some(escape_summary_close(&context).as_str())
        );

        assert_eq!(BreadcrumbRow::parse(&user("a real question")), None);
        assert_eq!(BreadcrumbRow::parse(&asst(&own)), None);
    }

    /// A summary may contain the close marker, in any position.
    #[test]
    fn a_summary_containing_the_close_marker_is_read_whole() {
        for summary in ["a\n</summary>\nb", "a\n</summary>\n\nb", "a\n</summary>"] {
            let own = format!("[summarized]{SUMMARY_OPEN}{summary}{SUMMARY_CLOSE}");
            for context in [None, Some("client ledger")] {
                let row = breadcrumb_row(&own, context);
                let parsed = BreadcrumbRow::parse(&row).expect("a summary row");
                assert_eq!(parsed.summary, Some(summary));
                assert_eq!(parsed.client_context, context);
                assert_eq!(parsed.own, own);
            }
        }
    }

    #[tokio::test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "crumb_present names a row that is not the breadcrumb")
    )]
    async fn a_stale_crumb_record_never_overwrites_a_real_message() {
        let mut h = vec![sys("system"), user("a real question"), asst("a1")];
        scope_breadcrumb_context(Some(Arc::from("client ledger")), async {
            insert_breadcrumb_deduped(&mut h, true)
        })
        .await;
        assert_eq!(h[1].content, "a real question");
    }

    #[tokio::test]
    async fn an_independent_transcript_does_not_inherit_the_client_context() {
        let notice = breadcrumb().content;
        let mut h = vec![sys("system"), user("turn1"), asst("a1")];
        scope_breadcrumb_context(Some(Arc::from("client ledger")), async {
            without_breadcrumb_context(async { insert_breadcrumb_deduped(&mut h, false) }).await
        })
        .await;
        assert_eq!(h[1].content, notice);
    }

    #[tokio::test]
    async fn blank_client_context_leaves_the_breadcrumb_unchanged() {
        let notice = breadcrumb().content;
        for context in [None, Some(Arc::from("")), Some(Arc::from("  \n"))] {
            let mut h = vec![sys("system"), user("turn1"), asst("a1")];
            scope_breadcrumb_context(context, async { insert_breadcrumb_deduped(&mut h, false) })
                .await;
            assert_eq!(h[1].content, notice);
        }
    }

    #[test]
    fn insert_breadcrumb_deduped_does_not_stack() {
        let mut h = vec![sys("system"), user("turn1"), asst("a1")];
        let mut crumb_present = insert_breadcrumb_deduped(&mut h, false);
        let after_first = h.len();
        crumb_present = insert_breadcrumb_deduped(&mut h, crumb_present);
        assert_eq!(
            h.len(),
            after_first,
            "a second trim must not stack another breadcrumb behind the system block"
        );
        let crumbs = h
            .iter()
            .filter(|m| m.role == breadcrumb().role && m.content == breadcrumb().content)
            .count();
        assert_eq!(crumbs, 1);
        assert!(crumb_present);
        // A genuine first user turn equal to the breadcrumb string must not
        // be mistaken for an existing crumb: the OWNER record decides.
        let mut colliding = vec![sys("system"), user(&breadcrumb().content), asst("a1")];
        let inserted = insert_breadcrumb_deduped(&mut colliding, false);
        assert!(
            inserted,
            "the owner record says no crumb exists, so a fresh one is inserted"
        );
        let crumbs = colliding
            .iter()
            .filter(|m| m.role == breadcrumb().role && m.content == breadcrumb().content)
            .count();
        assert_eq!(
            crumbs, 2,
            "the real user turn stays untouched and the synthetic crumb is added"
        );
    }

    #[test]
    fn repeated_interactive_recovery_keeps_one_breadcrumb_and_real_turn_counts() {
        // Mirrors the interactive overflow-recovery sequence in
        // `agent::loop_`: on each provider context-overflow error it must
        // call the crumb-aware trim with the owner's current flag, then
        // insert the breadcrumb only if it isn't already present. A
        // crumb-blind call (the pre-fix bug) would treat an existing
        // synthetic breadcrumb as the oldest real user turn and drop it as
        // though real history had been removed.
        let big = "x".repeat(400);
        let mut history = vec![sys("system")];
        for i in 0..6 {
            history.push(user(&format!("turn {i} {big}")));
            history.push(asst(&format!("reply {i} {big}")));
        }
        let mut crumb_present = false;

        // First overflow: trims some real turns and inserts the crumb.
        let budget_after_first_trim = estimate_history_tokens(&history) / 2;
        let result = trim_to_recent_turns_with_crumb(
            std::mem::take(&mut history),
            budget_after_first_trim,
            crumb_present,
        );
        assert!(result.trimmed, "fixture must overflow the first budget");
        history = result.history;
        crumb_present = insert_breadcrumb_deduped(&mut history, crumb_present);
        assert!(crumb_present);
        let real_turns_after_first = history.iter().filter(|m| is_turn_boundary(m)).count() - /* crumb counts as a user turn boundary */ 1;

        // Second overflow on the already-recovered history: the crumb must
        // not be miscounted as a droppable real turn, and inserting again
        // must not stack a second marker.
        let budget_after_second_trim = estimate_history_tokens(&history) / 2;
        let result = trim_to_recent_turns_with_crumb(
            std::mem::take(&mut history),
            budget_after_second_trim,
            crumb_present,
        );
        history = result.history;
        crumb_present = insert_breadcrumb_deduped(&mut history, crumb_present);
        assert!(crumb_present);

        let crumbs = history
            .iter()
            .filter(|m| m.role == breadcrumb().role && m.content == breadcrumb().content)
            .count();
        assert_eq!(
            crumbs, 1,
            "repeated recovery must never stack a second synthetic breadcrumb"
        );
        assert!(
            result.kept_turns <= real_turns_after_first,
            "the second recovery must not report more kept real turns than existed \
             before it (kept_turns {}, real turns before {real_turns_after_first})",
            result.kept_turns
        );
    }

    #[test]
    fn insert_breadcrumb_deduped_sits_after_leading_system() {
        let mut h = vec![sys("s1"), sys("s2"), user("turn1"), asst("a1")];
        let has_breadcrumb = insert_breadcrumb_deduped(&mut h, false);
        assert_eq!(h[0].role, "system");
        assert_eq!(h[1].role, "system");
        assert_eq!(h[2].role, breadcrumb().role);
        assert_eq!(h[2].content, breadcrumb().content);
        assert!(has_breadcrumb);
    }

    #[test]
    fn five_image_tool_results_in_one_round_are_budgeted_as_images() {
        use crate::agent::history::IMAGE_TOKEN_ESTIMATE;

        let assistant_tool_calls = serde_json::json!({
            "content": "",
            "tool_calls": (0..5)
                .map(|index| {
                    serde_json::json!({
                        "id": format!("call_{index}"),
                        "name": "image_info",
                        "arguments": "{}",
                    })
                })
                .collect::<Vec<_>>(),
        })
        .to_string();

        let image_history = |tool_contents: Vec<String>| {
            vec![
                sys("system"),
                user(&format!("old turn {}", "x".repeat(8_000))),
                asst("old answer"),
                user("new turn"),
                asst(&assistant_tool_calls),
            ]
            .into_iter()
            .chain(tool_contents.into_iter().map(|content| tool(&content)))
            .collect::<Vec<ChatMessage>>()
        };

        // Path targets: five images coming back in one native-tool round as
        // declared carriers, the shape the runtime writes.
        let history = image_history(
            (0..5)
                .map(|index| image_tool_carrier(&format!("/tmp/slide-{index}.png")))
                .collect(),
        );
        assert!(
            estimate_history_tokens(&history) >= 5 * IMAGE_TOKEN_ESTIMATE,
            "five image tool results must be budgeted as five images"
        );

        let result = trim_to_recent_turns(history, 5 * IMAGE_TOKEN_ESTIMATE + 1_000);
        assert!(result.trimmed, "the old text turn must be dropped to fit");
        assert_eq!(result.dropped_turns, 1);
        assert!(
            !result
                .history
                .iter()
                .any(|m| m.content.contains("old turn")),
            "the old turn should be dropped"
        );
        assert!(
            result
                .history
                .iter()
                .any(|m| m.content.contains("new turn")),
            "the newest turn head must survive"
        );
        assert_eq!(
            result.history.iter().filter(|m| m.role == "tool").count(),
            5,
            "the newest round must keep all five image results whole"
        );

        // The same round as ~600 KB data-URI attachments: per-image pricing
        // keeps the history under a 20k budget, where per-byte pricing would
        // see ~150k tokens per result and throw the old turn away.
        let history = image_history(
            (0..5)
                .map(|_| {
                    image_tool_carrier(&format!("data:image/png;base64,{}", "A".repeat(600_000)))
                })
                .collect(),
        );
        let before = history.len();
        let result = trim_to_recent_turns(history, 20_000);
        assert!(
            !result.trimmed,
            "data-URI markers must price like the path form, not like bytes/4"
        );
        assert_eq!(result.dropped_turns, 0);
        assert_eq!(result.history.len(), before);
        assert!(
            result
                .history
                .iter()
                .any(|m| m.content.contains("old turn")),
            "nothing should be dropped when the estimate fits the budget"
        );
    }

    // Legacy path markers are text under the attachment-identity contract,
    // so a stale legacy carrier is delivered and priced as its bytes: the
    // marker syntax stays in the body and nothing is stripped. Thirty short
    // markers fit the 32k budget by bytes, so a tool round that only ever
    // quoted markers cannot evict a turn that fits.
    #[test]
    fn stale_tool_images_do_not_force_a_trim() {
        let markers: Vec<String> = (0..30)
            .map(|index| format!("[IMAGE:/tmp/stale-{index}.png]"))
            .collect();
        // The latest message is a genuine user turn, so the whole tool run is
        // stale: replay delivers it verbatim, and its price is its bytes.
        let history = vec![
            sys("s"),
            user("u"),
            asst("a"),
            tool(&markers.join("\n")),
            user("v"),
        ];

        let result = trim_to_recent_turns(history, 32_000);

        assert!(
            !result.trimmed,
            "stale tool images are text, not per-image charges, and must not force a trim"
        );
        assert_eq!(result.dropped_turns, 0);
        assert_eq!(result.history.len(), 5);
    }

    #[test]
    fn drop_oldest_whole_turn_uses_owner_crumb_record_not_text_inference() {
        // The history's first non-system turn IS the exact localized
        // breadcrumb text — but the owner record says it is a REAL user turn.
        // Whole-turn selection must treat it as a turn boundary, never skip
        // it as synthetic, regardless of the active locale's wording.
        let mut h = vec![
            sys("system"),
            user(&breadcrumb().content),
            asst("answer to what looks like a crumb"),
            user("newest request"),
            asst("newest answer"),
        ];
        let dropped = drop_oldest_whole_turn(&mut h, false);
        assert_eq!(dropped, 2, "the colliding first turn drops as a whole turn");
        assert!(
            matches!(
                h.get(1),
                Some(m) if m.role == "user" && m.content == "newest request"
            ),
            "the colliding turn is dropped whole and the newest turn survives"
        );
        // With the owner record saying a crumb IS present, selection starts
        // after it even when the crumb slot holds ordinary text.
        let mut with_marker = vec![
            sys("system"),
            user("[synthetic] earlier history was trimmed"),
            user("old request"),
            asst("old answer"),
            user("newest request"),
            asst("newest answer"),
        ];
        let dropped = drop_oldest_whole_turn(&mut with_marker, true);
        assert_eq!(
            dropped, 2,
            "drop starts after the owner-recorded synthetic crumb"
        );
        assert!(matches!(
            with_marker.get(1),
            Some(m) if m.role == "user" && m.content.contains("synthetic")
        ));
        assert!(matches!(
            with_marker.get(2),
            Some(m) if m.role == "user" && m.content == "newest request"
        ));
    }
}

#[cfg(test)]
mod collapse_tests {
    use super::*;

    fn sys(c: &str) -> ChatMessage {
        ChatMessage::system(c)
    }
    fn user(c: &str) -> ChatMessage {
        ChatMessage::user(c)
    }
    fn asst(c: &str) -> ChatMessage {
        ChatMessage::assistant(c)
    }
    fn tool(c: &str) -> ChatMessage {
        ChatMessage::tool(c)
    }
    /// A runtime-issued carrier: every call names the `shell` tool the loop
    /// can execute, as the runtime's own serialization does.
    fn carrier(ids: &[&str]) -> ChatMessage {
        let calls: Vec<String> = ids
            .iter()
            .map(|id| format!("{{\"id\":\"{id}\",\"name\":\"shell\",\"arguments\":\"{{}}\"}}"))
            .collect();
        asst(&format!("{{\"tool_calls\":[{}]}}", calls.join(",")))
    }

    /// The tools the loop can execute in these tests.
    fn known() -> HashSet<String> {
        HashSet::from(["shell".to_string()])
    }

    /// user → assistant(call) → tool → assistant(final)
    fn native_turn(n: usize) -> Vec<ChatMessage> {
        vec![
            user(&format!("request {n}")),
            carrier(&[&format!("call_{n}")]),
            tool(&format!(
                "{{\"tool_call_id\":\"call_{n}\",\"content\":\"result {n}\"}}"
            )),
            asst(&format!("answer {n}")),
        ]
    }

    /// user → assistant(call) → user([Tool results]) → assistant(final)
    fn prompt_mode_turn(n: usize) -> Vec<ChatMessage> {
        vec![
            user(&format!("request {n}")),
            asst(&format!("[tool_call] shell {n}")),
            user(&format!("[Tool results]\nresult {n}")),
            asst(&format!("answer {n}")),
        ]
    }

    fn rows(history: &[ChatMessage]) -> Vec<(String, String)> {
        history
            .iter()
            .map(|m| (m.role.clone(), m.content.clone()))
            .collect()
    }

    fn summary(calls: usize) -> String {
        ChatMessage::pruned_tool_exchange_summary(calls)
    }

    fn assert_identity(c: &CollapsedToolContext, history: &[ChatMessage]) {
        assert_eq!(rows(&c.messages), rows(history));
        assert_eq!(c.source_rows, (0..history.len()).collect::<Vec<_>>());
        assert_eq!(c.dropped_messages, 0);
        assert_eq!(c.collapsed_turns, 0);
    }

    #[test]
    fn keeps_running_turn_plus_prior_turns_and_summarises_older_ones() {
        let mut h = vec![sys("s")];
        for n in 1..=4 {
            h.extend(native_turn(n));
        }
        let before = rows(&h);
        let c = collapse_tool_context_older_than(&h, 1, false, &known());
        assert_eq!(rows(&h), before, "input history is never modified");
        assert_eq!(c.collapsed_turns, 2);
        assert_eq!(c.dropped_messages, 4);
        // A closed turn is sent as its prompt and its reply: no summary row,
        // so roles alternate on every provider.
        let expected: Vec<(String, String)> = [
            ("system", "s"),
            ("user", "request 1"),
            ("assistant", "answer 1"),
            ("user", "request 2"),
            ("assistant", "answer 2"),
        ]
        .iter()
        .map(|(r, t)| (r.to_string(), t.to_string()))
        .chain(rows(&native_turn(3)))
        .chain(rows(&native_turn(4)))
        .collect();
        assert_eq!(rows(&c.messages), expected);
        assert!(
            c.messages
                .iter()
                .all(|m| !m.is_pruned_tool_exchange_summary())
        );
        assert!(
            c.messages
                .windows(2)
                .all(|pair| pair[0].role != pair[1].role || pair[0].role == "system"),
            "roles alternate: {:?}",
            rows(&c.messages)
        );
        // Every request row maps to the history row it stands for.
        assert_eq!(
            c.source_rows,
            vec![0, 1, 4, 5, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
        assert_eq!(c.source_rows.len(), c.messages.len());
    }

    #[test]
    fn prompt_mode_results_carrier_is_not_a_turn_boundary() {
        let mut h = vec![sys("s")];
        for n in 1..=3 {
            h.extend(prompt_mode_turn(n));
        }
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        assert_eq!(c.collapsed_turns, 2);
        assert_eq!(c.dropped_messages, 4);
        assert_eq!(count_turns(&c.messages), 3);
        assert!(
            !c.messages
                .iter()
                .any(|m| m.content == "[Tool results]\nresult 1")
        );
        assert!(
            c.messages
                .iter()
                .any(|m| m.content == "[Tool results]\nresult 3")
        );
        assert_eq!(c.messages[2].content, "answer 1");
    }

    #[test]
    fn zero_keeps_tool_context_for_the_running_turn_only() {
        let mut h = native_turn(1);
        h.extend(native_turn(2));
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        assert_eq!(c.collapsed_turns, 1);
        let mut expected = vec![
            ("user".to_string(), "request 1".to_string()),
            ("assistant".to_string(), "answer 1".to_string()),
        ];
        expected.extend(rows(&native_turn(2)));
        assert_eq!(rows(&c.messages), expected);
    }

    #[test]
    fn breadcrumb_and_system_prefix_are_copied_and_not_counted() {
        let mut h = vec![sys("a"), sys("b"), breadcrumb()];
        h.extend(native_turn(1));
        h.extend(native_turn(2));
        let c = collapse_tool_context_older_than(&h, 0, true, &known());
        assert_eq!(c.collapsed_turns, 1);
        assert_eq!(rows(&c.messages[..3]), rows(&h[..3]));
        assert_eq!(c.messages[3].content, "request 1");
        assert_eq!(c.messages[4].content, "answer 1");
        assert_eq!(&c.source_rows[..5], &[0, 1, 2, 3, 6]);
    }

    #[test]
    fn aborted_turn_keeps_prompt_and_summary_but_never_a_dangling_carrier() {
        let mut h = vec![
            user("request 1"),
            carrier(&["call_1"]),
            tool("{\"tool_call_id\":\"call_1\",\"content\":\"done\"}"),
            carrier(&["call_2", "call_3"]),
        ];
        h.extend(native_turn(2));
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        assert_eq!(c.dropped_messages, 3);
        let mut expected = vec![
            ("user".to_string(), "request 1".to_string()),
            ("assistant".to_string(), summary(3)),
        ];
        expected.extend(rows(&native_turn(2)));
        assert_eq!(rows(&c.messages), expected);
    }

    #[test]
    fn runtime_feedback_rows_do_not_split_the_running_turn() {
        // The running turn already holds a tool round when the loop appends
        // its own feedback row (twice, the retry budget). With the smallest
        // window the model must still see that round.
        let mut h = native_turn(1);
        h.extend(native_turn(2));
        h.pop();
        h.push(user(
            "[Tool call parse error]\nYour previous response looked like...",
        ));
        h.push(user(
            "[Tool call not executed]\nYour previous response was withheld...",
        ));
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        assert_eq!(c.collapsed_turns, 1, "only the prior turn collapses");
        let mut expected = vec![
            ("user".to_string(), "request 1".to_string()),
            ("assistant".to_string(), "answer 1".to_string()),
        ];
        expected.extend(rows(&h[4..]));
        assert_eq!(rows(&c.messages), expected);
        assert!(
            c.messages
                .iter()
                .any(|m| m.role == "tool" && m.content.contains("result 2")),
            "the running turn keeps its own tool result"
        );
    }

    #[test]
    fn ordinary_json_reply_is_kept_as_the_closing_reply() {
        // A final answer whose JSON merely contains a `tool_calls` array: it
        // names no tool the loop can execute, so it executed nothing. It is
        // the turn's reply and must survive collapse whole, exactly as the
        // history-window preflight leaves it.
        let json_reply =
            r#"{"answer":"here","tool_calls":[{"id":"x","name":"noop","arguments":"{}"}]}"#;
        let mut h = vec![user("request 1"), asst(json_reply)];
        h.extend(native_turn(2));
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        assert_eq!(c.collapsed_turns, 0, "{:?}", rows(&c.messages));
        assert_identity(&c, &h);

        // The same reply after a real exchange: the exchange collapses, the
        // reply is kept.
        let mut h = vec![
            user("request 1"),
            carrier(&["call_1"]),
            tool("{\"tool_call_id\":\"call_1\",\"content\":\"result 1\"}"),
            asst(json_reply),
        ];
        h.extend(native_turn(2));
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        let mut expected = vec![
            ("user".to_string(), "request 1".to_string()),
            ("assistant".to_string(), json_reply.to_string()),
        ];
        expected.extend(rows(&native_turn(2)));
        assert_eq!(rows(&c.messages), expected);
    }

    #[test]
    fn an_unanswered_call_to_a_known_tool_is_still_summarised() {
        // The interrupted exchange keeps its protection: the carrier names a
        // tool the loop executes, so it is a call whose results never came,
        // not a reply, and the turn keeps only its prompt and the summary.
        let mut h = vec![user("request 1"), carrier(&["call_1"])];
        h.extend(native_turn(2));
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        let mut expected = vec![
            ("user".to_string(), "request 1".to_string()),
            ("assistant".to_string(), summary(1)),
        ];
        expected.extend(rows(&native_turn(2)));
        assert_eq!(rows(&c.messages), expected);

        // The same row answered by its result is a carrier for the same
        // reason: it names the tool the loop executed.
        let mut h = native_turn(1);
        h.extend(native_turn(2));
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        assert_eq!(c.collapsed_turns, 1, "{:?}", rows(&c.messages));
    }

    #[test]
    fn sop_step_prompts_do_not_split_the_running_turn() {
        // A live SOP step appends its prompt to the caller's history and runs
        // on it; when the caller resumes, with the smallest window, the tool
        // round that began its turn must still be in the request. Three steps
        // would otherwise age the turn past the default window too.
        let mut h = native_turn(1);
        h.push(user("request 2"));
        h.push(carrier(&["call_2"]));
        h.push(tool(
            "{\"tool_call_id\":\"call_2\",\"content\":\"result 2\"}",
        ));
        for step in 1..=3 {
            h.push(user(&format!(
                "[SOP: Deploy (run r1) — Step {step} of 3]\n\nCurrent step: **do it**\nWhen done, report your result.\n"
            )));
            h.push(asst(&format!("step {step} done")));
        }
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        assert_eq!(c.collapsed_turns, 1, "only the prior turn collapses");
        let mut expected = vec![
            ("user".to_string(), "request 1".to_string()),
            ("assistant".to_string(), "answer 1".to_string()),
        ];
        expected.extend(rows(&h[4..]));
        assert_eq!(rows(&c.messages), expected);
        assert!(
            c.messages
                .iter()
                .any(|m| m.role == "tool" && m.content.contains("result 2")),
            "the running turn keeps its own tool result across the step prompts"
        );
    }

    #[test]
    fn a_user_message_that_merely_starts_like_a_step_prompt_opens_a_turn() {
        // Only the engine's full header marks a step prompt. A user who
        // types `[SOP: ` opens a turn of their own, so neither their prompt
        // nor the answer before it can be drained with a prior turn's tools.
        assert!(!is_sop_step_prompt(
            "[SOP: notes for today]\nplease summarise"
        ));
        assert!(!is_sop_step_prompt(
            "[SOP: x (run 1) — Step one of 3]\n\nWhen done, report your result.\n"
        ));
        assert!(!is_sop_step_prompt(
            "[SOP: Deploy (run r1) — Step 2 of 3]\n\nCurrent step: **do it**\n"
        ));
        assert!(is_sop_step_prompt(
            "[SOP: Deploy (run r1) — Step 2 of 3]\n\nCurrent step: **do it**\n\nWhen done, report your result.\n"
        ));
        // A SOP name is free text: newlines and brackets inside it do not
        // hide the step prompt, so the caller's turn is not aged by it.
        assert!(is_sop_step_prompt(
            "[SOP: Deploy\nproduction (run r1) — Step 2 of 3]\n\nCurrent step: **do it**\n\nWhen done, report your result.\n"
        ));
        assert!(is_sop_step_prompt(
            "[SOP: Deploy [eu] (run r1) — Step 2 of 3]\n\nCurrent step: **do it**\n\nWhen done, report your result.\n"
        ));

        let mut h = native_turn(1);
        h.push(user("[SOP: notes for today] what did we decide?"));
        h.push(asst("we decided X"));
        h.extend(native_turn(2));
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        assert!(
            c.messages
                .iter()
                .any(|m| m.role == "user" && m.content.starts_with("[SOP: notes")),
            "the user's own prompt is kept: {:?}",
            rows(&c.messages)
        );
        assert!(
            c.messages.iter().any(|m| m.content == "answer 1"),
            "the answer before it is kept as its turn's closing reply: {:?}",
            rows(&c.messages)
        );
    }

    #[test]
    fn text_only_turns_and_small_histories_pass_through_unchanged() {
        let mut h = vec![
            user("hi"),
            asst("hello"),
            user("again"),
            asst("hello again"),
        ];
        h.extend(native_turn(3));
        let c = collapse_tool_context_older_than(&h, 0, false, &known());
        assert_identity(&c, &h);

        let mut h2 = native_turn(1);
        h2.extend(native_turn(2));
        let c2 = collapse_tool_context_older_than(&h2, 1, false, &known());
        assert_identity(&c2, &h2);

        let mut h3 = vec![sys("s")];
        for n in 1..=6 {
            h3.extend(native_turn(n));
        }
        let c3 = collapse_tool_context_older_than(&h3, usize::MAX, false, &known());
        assert_identity(&c3, &h3);
    }
}
