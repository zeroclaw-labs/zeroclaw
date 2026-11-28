//! Checkpoint of a turn that stopped before it finished.
//!
//! One typed record, built from the [`TurnStopCode`] and the turn's working
//! history, that every delivery surface can use the same way: persist
//! [`TurnCheckpoint::history_note`] so the next turn knows what happened and
//! what to do, and offer [`TurnCheckpoint::suggested_replies`] as quick
//! answers. Surfaces differ only in how they present the replies.
//!
//! The turn engine records a checkpoint into a task-local sink when it closes
//! a turn out gracefully (the tools-free summary after an iteration cap); the
//! caller that owns the turn boundary scopes the sink and takes the record.

use neuro_api::turn_stop::TurnStopCode;
use neuro_providers::ChatMessage;
use std::cell::RefCell;
use std::future::Future;

/// Opening tag of the model-written quick-reply block in a summary.
pub const REPLIES_OPEN: &str = "<next_replies>";
/// Closing tag of the model-written quick-reply block in a summary.
pub const REPLIES_CLOSE: &str = "</next_replies>";

const MAX_REPLIES: usize = 4;
/// Telegram keyboard buttons truncate long labels; keep replies short.
const MAX_REPLY_CHARS: usize = 48;
const MAX_REQUEST_CHARS: usize = 300;
const MAX_PROGRESS_ITEMS: usize = 3;
const MAX_PROGRESS_CHARS: usize = 160;

/// What a stopped turn leaves behind for the next one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnCheckpoint {
    /// Why the turn stopped.
    pub code: TurnStopCode,
    /// The request that was being worked on (truncated).
    pub request: String,
    /// Excerpts of the most recent tool results, oldest first.
    pub progress: Vec<String>,
    /// The model's own account of what is done and what remains, if it wrote one.
    pub summary: Option<String>,
    /// Short replies the model proposed; may be empty.
    pub suggested_replies: Vec<String>,
}

fn reason(code: TurnStopCode) -> &'static str {
    match code {
        TurnStopCode::MaxIterations => "the tool-iteration limit was reached",
        TurnStopCode::StepTimeout | TurnStopCode::TurnTimeout => "the turn timed out",
        TurnStopCode::BudgetExhausted => "the cost budget was exhausted",
        TurnStopCode::ContextOverflow => "the context window overflowed",
        TurnStopCode::ProviderAuth | TurnStopCode::ProviderUnavailable => {
            "the model provider failed"
        }
        TurnStopCode::Panicked => "an internal error occurred",
        TurnStopCode::Cancelled => "the turn was cancelled",
        TurnStopCode::LoopDetector | TurnStopCode::IdenticalOutput => {
            "a repeating loop was detected"
        }
        TurnStopCode::PromptRequiredRepeat => "an approval prompt was left pending",
    }
}

fn one_line(text: &str, limit: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        flat
    } else {
        let mut cut: String = flat.chars().take(limit).collect();
        cut.push('…');
        cut
    }
}

impl TurnCheckpoint {
    /// Build a checkpoint from the turn's working history.
    ///
    /// `history` is the buffer the turn ran on; the current request is its
    /// last user message and the progress is read from the tool results after
    /// it. Call it before any synthetic closing prompt is appended.
    pub fn from_history(
        code: TurnStopCode,
        history: &[ChatMessage],
        summary: Option<String>,
        suggested_replies: Vec<String>,
    ) -> Self {
        let last_user = history.iter().rposition(|m| m.role == "user");
        let request = last_user
            .map(|idx| one_line(&history[idx].content, MAX_REQUEST_CHARS))
            .unwrap_or_default();
        let tail = last_user.map_or(history, |idx| &history[idx + 1..]);
        let mut progress: Vec<String> = tail
            .iter()
            .rev()
            .filter(|m| m.role == "tool")
            .take(MAX_PROGRESS_ITEMS)
            .map(|m| one_line(&m.content, MAX_PROGRESS_CHARS))
            .collect();
        progress.reverse();
        Self {
            code,
            request,
            progress,
            summary,
            suggested_replies,
        }
    }

    /// Note stored in the conversation so the next turn resumes instead of
    /// starting over. Addressed to the model, not the user.
    pub fn history_note(&self) -> String {
        let mut note = format!("[Interrupted turn: {}.", reason(self.code));
        if !self.request.is_empty() {
            note.push_str(&format!(" Request being worked on: \"{}\".", self.request));
        }
        if !self.progress.is_empty() {
            note.push_str(&format!(
                " Latest tool results: {}.",
                self.progress.join(" | ")
            ));
        }
        note.push_str(
            " This reply is a checkpoint, not a final answer. If the user asks to continue, \
             resume from what remains using tools; do not restart or ask for context again.]",
        );
        note
    }
}

/// Split the model-written `<next_replies>` block off a summary.
///
/// Returns the text without the block and the cleaned replies. An unclosed
/// block is dropped from the text too, so a cut-off tag never reaches the user.
pub fn split_suggested_replies(text: &str) -> (String, Vec<String>) {
    let Some(open) = text.rfind(REPLIES_OPEN) else {
        return (text.to_string(), Vec::new());
    };
    let after_open = open + REPLIES_OPEN.len();
    let (block, rest) = match text[after_open..].find(REPLIES_CLOSE) {
        Some(close) => (
            &text[after_open..after_open + close],
            &text[after_open + close + REPLIES_CLOSE.len()..],
        ),
        None => (&text[after_open..], ""),
    };
    let mut cleaned = text[..open].trim_end().to_string();
    if !rest.trim().is_empty() {
        cleaned.push_str("\n\n");
        cleaned.push_str(rest.trim());
    }
    let mut replies: Vec<String> = Vec::new();
    for line in block.lines() {
        let reply = line
            .trim()
            .trim_start_matches(|c: char| {
                c.is_ascii_digit() || matches!(c, '-' | '*' | '•' | '.' | ')' | ' ')
            })
            .trim()
            .trim_matches(|c| matches!(c, '"' | '«' | '»'))
            .trim();
        if reply.is_empty()
            || reply.chars().count() > MAX_REPLY_CHARS
            || replies.iter().any(|r| r.to_lowercase() == reply.to_lowercase())
        {
            continue;
        }
        replies.push(reply.to_string());
        if replies.len() == MAX_REPLIES {
            break;
        }
    }
    (cleaned, replies)
}

tokio::task_local! {
    static CHECKPOINT: RefCell<Option<TurnCheckpoint>>;
}

/// Run `future` with a checkpoint sink; [`record`] and [`take`] only see it
/// from inside this scope.
pub async fn scope<F: Future>(future: F) -> F::Output {
    CHECKPOINT.scope(RefCell::new(None), future).await
}

/// Record the checkpoint of the turn that just closed out. Outside a
/// [`scope`] this is a no-op.
pub fn record(checkpoint: TurnCheckpoint) {
    let _ = CHECKPOINT.try_with(|cell| *cell.borrow_mut() = Some(checkpoint));
}

/// Take the recorded checkpoint, if any.
pub fn take() -> Option<TurnCheckpoint> {
    CHECKPOINT
        .try_with(|cell| cell.borrow_mut().take())
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_extracts_and_strips_block() {
        let text = "Done A, B remains.\n<next_replies>\n- Continue\n2. Show status\n\"Start over\"\n</next_replies>";
        let (clean, replies) = split_suggested_replies(text);
        assert_eq!(clean, "Done A, B remains.");
        assert_eq!(replies, vec!["Continue", "Show status", "Start over"]);
    }

    #[test]
    fn split_drops_unclosed_block_and_overlong_and_duplicate_replies() {
        let long = "x".repeat(MAX_REPLY_CHARS + 1);
        let text = format!("Summary\n<next_replies>\nGo\ngo\n{long}\nStop");
        let (clean, replies) = split_suggested_replies(&text);
        assert_eq!(clean, "Summary");
        assert_eq!(replies, vec!["Go", "Stop"]);
    }

    #[test]
    fn split_without_block_is_identity() {
        let (clean, replies) = split_suggested_replies("plain");
        assert_eq!(clean, "plain");
        assert!(replies.is_empty());
    }

    #[test]
    fn from_history_reads_request_and_latest_tool_results() {
        let history = vec![
            ChatMessage::user("old"),
            ChatMessage::assistant("old reply"),
            ChatMessage::user("fix   the\nbot"),
            ChatMessage::assistant("call"),
            ChatMessage::tool("one"),
            ChatMessage::tool("two"),
            ChatMessage::tool("three"),
            ChatMessage::tool("four"),
        ];
        let cp = TurnCheckpoint::from_history(TurnStopCode::MaxIterations, &history, None, vec![]);
        assert_eq!(cp.request, "fix the bot");
        assert_eq!(cp.progress, vec!["two", "three", "four"]);
        let note = cp.history_note();
        assert!(note.contains("tool-iteration limit"));
        assert!(note.contains("fix the bot"));
        assert!(note.contains("do not restart"));
    }

    #[tokio::test]
    async fn sink_is_scoped_and_taken_once() {
        record(TurnCheckpoint::from_history(
            TurnStopCode::Panicked,
            &[],
            None,
            vec![],
        ));
        assert!(take().is_none(), "record outside a scope must be a no-op");
        scope(async {
            record(TurnCheckpoint::from_history(
                TurnStopCode::StepTimeout,
                &[],
                None,
                vec![],
            ));
            assert_eq!(take().map(|c| c.code), Some(TurnStopCode::StepTimeout));
            assert!(take().is_none());
        })
        .await;
    }
}
