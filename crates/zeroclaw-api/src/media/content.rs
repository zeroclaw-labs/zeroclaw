use serde::{Deserialize, Serialize};

/// The host's random source could not supply a new ID.
#[derive(Debug, thiserror::Error)]
#[error("could not generate a file ID: {0}")]
pub struct FileIdGenerationError(#[source] getrandom::Error);

/// The supplied ID does not have the canonical 128-bit wire encoding.
#[derive(Debug, Copy, Clone, PartialEq, Eq, thiserror::Error)]
#[error("file ID must contain exactly 32 lowercase hexadecimal digits")]
pub struct InvalidFileId;

/// Opaque reference to a file in an agent session. Possession of the ID does
/// not grant access. The resolver must check the agent and session on use.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct FileId(String);

impl FileId {
    /// Mint an identifier independent of the file's path and content.
    pub fn generate() -> Result<Self, FileIdGenerationError> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(FileIdGenerationError)?;
        Ok(Self(hex::encode(bytes)))
    }

    /// Canonical spelling used in messages and resolver lookups.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for FileId {
    type Error = InvalidFileId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 32
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            Ok(Self(value))
        } else {
            Err(InvalidFileId)
        }
    }
}

/// A file enters a message only through the explicit file variant. The
/// original, display name and other file metadata belong to the resolver.
/// Readers reject unknown fields and kinds. A new wire shape requires a
/// compatible reader before a writer starts emitting it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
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
        assert_eq!(from_value::<FileId>(json!(id.as_str())).unwrap(), id);
        assert!(
            from_value::<ContentPart>(json!({"kind":"file", "file_id":id, "path":"/example.png"}))
                .is_err()
        );
    }

    #[test]
    fn file_ids_reject_noncanonical_input() {
        for invalid in [
            "/example.png",
            "sha256:abcdef",
            "abc",
            &"A".repeat(32),
            &"g".repeat(32),
            &"a".repeat(33),
        ] {
            assert_eq!(FileId::try_from(invalid.to_owned()), Err(InvalidFileId));
            assert!(from_value::<FileId>(json!(invalid)).is_err());
        }
    }

    #[test]
    fn text_and_unknown_kinds_cannot_smuggle_extra_fields() {
        let id = "00000000000000000000000000000001";
        assert!(
            from_value::<ContentPart>(json!({"kind":"text","text":"hello","file_id":id})).is_err()
        );
        assert!(from_value::<ContentPart>(json!({"kind":"image","file_id":id})).is_err());
    }
}
