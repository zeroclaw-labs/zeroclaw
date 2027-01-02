//! Speaker attribution for retained turns.
/// Orient extraction as the resolved assistant's own memory, while keeping
/// the user's actions and preferences attributed to the user.
pub fn conversation_context(names: &zeroclaw_config::speakers::SpeakerNames) -> String {
    let assistant = &names.assistant;
    let user = &names.user;
    format!(
        "This is your conversation history. You are {assistant}; {user} is the user. \
         Extract memories from your own perspective, using \"I\" and \"my\" for your actions and experiences. \
         Keep {user}'s actions and preferences attributed to {user}."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_context_uses_resolved_names_and_separates_user_attribution() {
        let names = zeroclaw_config::speakers::SpeakerNames {
            assistant: "Nova".into(),
            user: "Alex".into(),
        };
        assert_eq!(
            conversation_context(&names),
            "This is your conversation history. You are Nova; Alex is the user. \
             Extract memories from your own perspective, using \"I\" and \"my\" for your actions and experiences. \
             Keep Alex's actions and preferences attributed to Alex."
        );
    }
}
