//! Provider-neutral decision protocol types.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

// ── Wire protocol (TypeSafe `/v1/systemone`, also served by `laya-serve`) ──

/// One typed question. Only the two shapes dispatch needs are modeled.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Question {
    Noul {
        instructions: String,
    },
    Choice {
        instructions: String,
        criteria: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Answer {
    Noul {
        #[serde(deserialize_with = "deserialize_probability")]
        noul: f64,
    },
    Choice {
        choice: String,
        #[serde(deserialize_with = "deserialize_probabilities")]
        probabilities: BTreeMap<String, f64>,
        #[serde(deserialize_with = "deserialize_probability")]
        confidence: f64,
    },
}

// Tagged enum deserialization buffers values through Serde. Decode JSON
// numbers explicitly so arbitrary-precision buffering also accepts f64 fields.
fn deserialize_probability<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<f64, D::Error> {
    Value::deserialize(deserializer)?
        .as_f64()
        .ok_or_else(|| serde::de::Error::custom("expected a numeric probability"))
}

fn deserialize_probabilities<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, f64>, D::Error> {
    BTreeMap::<String, Value>::deserialize(deserializer)?
        .into_iter()
        .map(|(key, value)| {
            value
                .as_f64()
                .map(|number| (key, number))
                .ok_or_else(|| serde::de::Error::custom("expected a numeric probability"))
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
pub struct Answers {
    #[serde(default)]
    pub model: Option<String>,
    pub answers: BTreeMap<String, Answer>,
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
}

/// Provider-neutral decision call; SOP policy remains a consumer.
#[async_trait::async_trait]
pub trait DecisionModel: Send + Sync {
    /// Short identifier recorded with each decision (`jev-latest`, `laya`, ...).
    fn id(&self) -> &str;
    async fn ask(&self, state: Value, questions: BTreeMap<String, Question>) -> Result<Answers>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_probabilities_survive_tagged_answer_deserialization() {
        let noul: Answer = serde_json::from_str(r#"{"type":"noul","noul":0.9}"#).unwrap();
        assert_eq!(noul, Answer::Noul { noul: 0.9 });
        let choice: Answer = serde_json::from_str(r#"{"type":"choice","choice":"run","probabilities":{"run":0.8,"wait":0.2},"confidence":0.8}"#).unwrap();
        let Answer::Choice {
            choice,
            probabilities,
            confidence,
        } = choice
        else {
            panic!("expected choice")
        };
        assert_eq!(choice, "run");
        assert_eq!(probabilities["run"], 0.8);
        assert_eq!(probabilities["wait"], 0.2);
        assert_eq!(confidence, 0.8);
        assert!(serde_json::from_str::<Answer>(r#"{"type":"noul","noul":"0.9"}"#).is_err());
    }
}
