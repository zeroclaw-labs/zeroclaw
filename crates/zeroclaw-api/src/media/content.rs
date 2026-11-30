use serde::{Deserialize, Serialize};

/// Opaque reference to a file in an agent session. Possession of the ID does
/// not grant access. The resolver must check the agent and session on use.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct FileId(String);

impl FileId {
    /// Mint an identifier independent of the file's path and content.
    pub fn generate() -> Result<Self, getrandom::Error> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)?;
        Ok(Self(hex::encode(bytes)))
    }
}

impl TryFrom<String> for FileId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 32
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            Ok(Self(value))
        } else {
            Err("file ID must contain exactly 32 lowercase hexadecimal digits")
        }
    }
}

/// A file enters a message only through the explicit file variant. The
/// original, display name and other file metadata belong to the resolver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContentPart {
    Text { text: String },
    File { file_id: FileId },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn text_that_looks_like_an_attachment_round_trips_as_text() {
        let part = json!({"kind":"text","text":"[IMAGE:/example.png]"});
        let decoded: ContentPart = from_value(part.clone()).unwrap();
        assert!(matches!(decoded, ContentPart::Text { .. }));
        assert_eq!(to_value(decoded).unwrap(), part);
    }

    #[test]
    fn file_reference_carries_only_the_opaque_id() {
        let id = FileId::generate().unwrap();
        let part = ContentPart::File {
            file_id: id.clone(),
        };
        let encoded = to_value(&part).unwrap();
        assert_eq!(encoded, json!({"kind":"file", "file_id": id}));
        assert_eq!(from_value::<ContentPart>(encoded).unwrap(), part);

        for invalid in [
            "/example.png",
            "sha256:abcdef",
            "abc",
            "A".repeat(32).as_str(),
        ] {
            assert!(from_value::<ContentPart>(json!({"kind":"file","file_id":invalid})).is_err());
        }
        assert!(
            from_value::<ContentPart>(json!({"kind":"file", "file_id":id, "path":"/example.png"}))
                .is_err()
        );
    }
}
