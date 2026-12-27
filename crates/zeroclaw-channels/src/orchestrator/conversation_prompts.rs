//! The base system prompt each channel conversation uses.

use std::sync::{Arc, Mutex};

type Render = dyn Fn() -> String + Send + Sync;
type PromptsByConversation = lru::LruCache<String, Arc<String>>;

/// Renders the base system prompt when a conversation starts and returns the
/// same text for the rest of that conversation.
///
/// Workspace files such as `MEMORY.md` can change at any time. Holding the
/// rendered text keeps the prompt prefix byte-stable between two resets.
/// Entries live in a bounded in-memory cache. A conversation whose entry is
/// gone, after an eviction or a restart, renders once from the current files.
#[derive(Clone)]
pub(super) struct ConversationPrompts {
    render: Option<Arc<Render>>,
    by_conversation: Arc<Mutex<PromptsByConversation>>,
}

impl Default for ConversationPrompts {
    /// Every conversation uses the startup prompt.
    fn default() -> Self {
        Self {
            render: None,
            by_conversation: Arc::new(Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(super::MAX_CONVERSATION_SENDERS)
                    .expect("MAX_CONVERSATION_SENDERS must be positive"),
            ))),
        }
    }
}

impl ConversationPrompts {
    pub(super) fn new(render: impl Fn() -> String + Send + Sync + 'static) -> Self {
        Self {
            render: Some(Arc::new(render)),
            ..Self::default()
        }
    }

    /// Render the prompt for a conversation that starts now and keep it.
    pub(super) fn begin(&self, conversation: &str, startup: &Arc<String>) -> Arc<String> {
        let Some(render) = self.render.as_ref() else {
            return Arc::clone(startup);
        };
        let rendered = render();
        let mut prompts = self
            .by_conversation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Conversations that start from the same files share one allocation.
        let prompt = std::iter::once(startup)
            .chain(prompts.iter().map(|(_, prompt)| prompt))
            .find(|prompt| ***prompt == rendered)
            .cloned()
            .unwrap_or_else(|| Arc::new(rendered));
        prompts.put(conversation.to_string(), Arc::clone(&prompt));
        prompt
    }

    /// The prompt kept for `conversation`, rendered and kept now when there is
    /// none.
    pub(super) fn current(&self, conversation: &str, startup: &Arc<String>) -> Arc<String> {
        let kept = self
            .by_conversation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(conversation)
            .cloned();
        kept.unwrap_or_else(|| self.begin(conversation, startup))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversation_keeps_its_prompt_until_it_begins_again() {
        let source = Arc::new(Mutex::new("one".to_string()));
        let prompts = ConversationPrompts::new({
            let source = Arc::clone(&source);
            move || source.lock().unwrap().clone()
        });
        let startup = Arc::new("startup".to_string());

        assert_eq!(*prompts.current("alice", &startup), "one");
        *source.lock().unwrap() = "two".to_string();
        assert_eq!(*prompts.current("alice", &startup), "one");
        assert_eq!(*prompts.begin("bob", &startup), "two");
        assert_eq!(*prompts.current("alice", &startup), "one");
        assert_eq!(*prompts.begin("alice", &startup), "two");
        assert!(Arc::ptr_eq(
            &prompts.current("alice", &startup),
            &prompts.current("bob", &startup)
        ));
    }

    #[test]
    fn an_unchanged_prompt_shares_the_startup_text() {
        let prompts = ConversationPrompts::new(|| "startup".to_string());
        let startup = Arc::new("startup".to_string());

        assert!(Arc::ptr_eq(&prompts.begin("alice", &startup), &startup));
    }
}
