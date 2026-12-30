//! User input requested by an authorized Goal parent, never by verifier JSON.
use crate::{GoalBlocker, GoalBlockerKind, GoalPauseReason, GoalPauseState, GoalTaskRecord};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalPendingInput {
    pub request_id: String,
    pub question: String,
    pub choices: Vec<String>,
}

impl std::fmt::Debug for GoalPendingInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoalPendingInput")
            .field("choices", &self.choices.len())
            .finish_non_exhaustive()
    }
}

impl GoalPendingInput {
    pub(crate) fn new(question: String, choices: Vec<String>) -> Result<Self> {
        let input = Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            question,
            choices,
        };
        ensure!(input.valid(), "Invalid Goal question or choices");
        Ok(input)
    }

    fn valid(&self) -> bool {
        let safe = |s: &str| {
            !s.trim().is_empty()
                && !s.chars().any(|c| {
                    (c.is_control() && c != '\n')
                        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
        };
        uuid::Uuid::try_parse(&self.request_id).is_ok()
            && safe(&self.question)
            && self.choices.iter().all(|s| safe(s))
            && self.choices.len() <= 32
            && self.question.len() + self.choices.iter().map(String::len).sum::<usize>() <= 8192
    }

    pub fn render(&self, heading: &str) -> String {
        use std::fmt::Write;
        let mut text = format!("{heading}\n{}", self.question);
        if !self.choices.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        for (i, choice) in self.choices.iter().enumerate() {
            let _ = write!(text, "\n{}. {choice}", i + 1);
        }
        text
    }

    pub(crate) fn pause(&self, revision: i64) -> Result<GoalPauseState> {
        Ok(GoalPauseState {
            reason: GoalPauseReason::NeedsUserInput,
            description: None,
            blockers: vec![GoalBlocker {
                kind: GoalBlockerKind::NeedsUserInput,
                input_revision: Some(revision),
                message: "Waiting for your answer.".into(),
                payload: Some(serde_json::to_value(self)?),
            }],
        })
    }
}

impl GoalTaskRecord {
    /// Legacy and verifier blockers, even those with identical nested JSON,
    /// cannot supply the controller-owned revision outside the payload.
    pub fn pending_input(&self) -> Option<GoalPendingInput> {
        let [blocker] = self.blockers.as_slice() else {
            return None;
        };
        if self.pause_reason != Some(GoalPauseReason::NeedsUserInput)
            || blocker.kind != GoalBlockerKind::NeedsUserInput
            || blocker.input_revision != Some(self.objective_revision)
        {
            return None;
        }
        let input = GoalPendingInput::deserialize(blocker.payload.as_ref()?).ok()?;
        input.valid().then_some(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_user_requires_valid_text_and_controller_provenance() {
        for bad in [" ", "bad\u{1b}", "\u{202e}hidden"] {
            assert!(GoalPendingInput::new(bad.into(), vec![]).is_err());
            assert!(GoalPendingInput::new("OK?".into(), vec![bad.into()]).is_err());
        }
        let input =
            GoalPendingInput::new("Amend?".into(), vec!["Yes".into(), "No".into()]).unwrap();
        assert_eq!(input.render("❓"), "❓\nAmend?\n\n1. Yes\n2. No");
        let free_text = GoalPendingInput::new("Why?".into(), vec![]).unwrap();
        assert_eq!(free_text.render("❓"), "❓\nWhy?");
        let multiline =
            GoalPendingInput::new("Context\nWhich?\n".into(), vec!["One".into()]).unwrap();
        assert_eq!(multiline.render("❓"), "❓\nContext\nWhich?\n\n1. One");
        let pause = input.pause(1).unwrap();
        let mut record = GoalTaskRecord {
            pause_reason: Some(pause.reason),
            blockers: pause.blockers,
            ..Default::default()
        };
        assert_eq!(record.pending_input(), Some(input));
        record.objective_revision += 1;
        assert!(record.pending_input().is_none());
        record.objective_revision = 1;
        record.blockers[0].input_revision = None;
        assert!(record.pending_input().is_none());
    }
}
