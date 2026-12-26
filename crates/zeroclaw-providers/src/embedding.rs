use std::num::NonZeroU64;

use async_trait::async_trait;
use zeroclaw_api::embedding::EmbeddingProvider;
use zeroclaw_config::provider_registry::Override;

use crate::transport::HttpTransportConfig;

/// The text embedded for a search query: `prefix` followed by the query, or
/// the query unchanged when no prefix is configured. The prefixed text is also
/// what an embedding cache keys on, so a query never reuses the vector of the
/// same text stored as a memory.
pub fn query_embedding_text<'a>(prefix: Option<&str>, query: &'a str) -> std::borrow::Cow<'a, str> {
    match prefix.filter(|prefix| !prefix.is_empty()) {
        Some(prefix) => std::borrow::Cow::Owned(format!("{prefix}{query}")),
        None => std::borrow::Cow::Borrowed(query),
    }
}

// ── Noop model_provider (keyword-only fallback) ────────────────────

pub struct NoopEmbedding;

#[async_trait]
impl EmbeddingProvider for NoopEmbedding {
    fn name(&self) -> &str {
        "none"
    }

    fn dimensions(&self) -> usize {
        0
    }

    async fn embed(&self, _texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(Vec::new())
    }
}

// ── OpenAI-compatible embedding model_provider ─────────────────────

pub struct OpenAiEmbedding {
    transport: HttpTransportConfig,
    model: String,
    dims: usize,
}

/// Upper bound on one embedding request. Recall waits for the query
/// embedding before a turn starts, so an embedder that never answers has to
/// fail rather than hold the turn indefinitely.
const EMBEDDING_REQUEST_TIMEOUT_SECS: u64 = 60;

impl OpenAiEmbedding {
    pub fn new(base_url: &str, api_key: &str, model: &str, dims: usize) -> Self {
        let mut transport = HttpTransportConfig::with_base_url(
            base_url.trim_end_matches('/'),
            Some(api_key.to_string()),
        );
        transport.request_timeout_secs =
            NonZeroU64::new(EMBEDDING_REQUEST_TIMEOUT_SECS).map(Override::Set);
        Self {
            transport,
            model: model.to_string(),
            dims,
        }
    }

    #[cfg(test)]
    fn with_request_timeout_secs(mut self, secs: u64) -> Self {
        self.transport.request_timeout_secs = NonZeroU64::new(secs).map(Override::Set);
        self
    }

    fn embeddings_url(&self) -> anyhow::Result<String> {
        self.transport.endpoint("embeddings")
    }
}

#[async_trait]
impl EmbeddingProvider for OpenAiEmbedding {
    fn name(&self) -> &str {
        "openai"
    }

    fn dimensions(&self) -> usize {
        self.dims
    }

    async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let body = crate::protocols::openai::embedding::EmbeddingRequest {
            model: &self.model,
            input: texts,
        };

        let client = self.transport.client(
            std::time::Duration::from_secs(EMBEDDING_REQUEST_TIMEOUT_SECS),
            "memory.embeddings",
        )?;
        let resp = self
            .transport
            .bearer(client.post(self.embeddings_url()?))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await?;

        crate::protocols::openai::embedding::vectors(resp, texts.len(), None).await
    }
}

// ── Factory ──────────────────────────────────────────────────

pub fn create_embedding_provider(
    model_provider: &str,
    api_key: Option<&str>,
    model: &str,
    dims: usize,
) -> Box<dyn EmbeddingProvider> {
    match model_provider {
        "openai" => {
            let key = api_key.unwrap_or("");
            Box::new(OpenAiEmbedding::new(
                "https://api.openai.com",
                key,
                model,
                dims,
            ))
        }
        "openrouter" => {
            let key = api_key.unwrap_or("");
            Box::new(OpenAiEmbedding::new(
                "https://openrouter.ai/api/v1",
                key,
                model,
                dims,
            ))
        }
        name if name.starts_with("custom:") => {
            let base_url = name.strip_prefix("custom:").unwrap_or("");
            let key = api_key.unwrap_or("");
            Box::new(OpenAiEmbedding::new(base_url, key, model, dims))
        }
        _ => Box::new(NoopEmbedding),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_embedder_that_never_answers_fails_instead_of_hanging() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        // Accept the connection and hold it open without ever replying.
        let server = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            let _ = done_rx.recv();
        });

        let p = OpenAiEmbedding::new(&base_url, "key", "model", 4).with_request_timeout_secs(1);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), p.embed_one("hello"))
            .await
            .expect("the embedding request must time out on its own");
        assert!(result.is_err());

        done_tx.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn query_embedding_text_prepends_only_a_non_empty_prefix() {
        assert_eq!(query_embedding_text(None, "red car"), "red car");
        assert_eq!(query_embedding_text(Some(""), "red car"), "red car");
        assert_eq!(
            query_embedding_text(Some("query: "), "red car"),
            "query: red car"
        );
        assert_eq!(
            query_embedding_text(Some("Instruct: find it\nQuery:"), "red car"),
            "Instruct: find it\nQuery:red car"
        );
    }

    #[test]
    fn noop_name() {
        let p = NoopEmbedding;
        assert_eq!(p.name(), "none");
        assert_eq!(p.dimensions(), 0);
    }

    #[tokio::test]
    async fn noop_embed_returns_empty() {
        let p = NoopEmbedding;
        let result = p.embed(&["hello"]).await.unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn factory_none() {
        let p = create_embedding_provider("none", None, "model", 1536);
        assert_eq!(p.name(), "none");
    }

    #[test]
    fn factory_openai() {
        let p = create_embedding_provider("openai", Some("key"), "text-embedding-3-small", 1536);
        assert_eq!(p.name(), "openai");
        assert_eq!(p.dimensions(), 1536);
    }

    #[test]
    fn factory_openrouter() {
        let p = create_embedding_provider(
            "openrouter",
            Some("sk-or-test"),
            "openai/text-embedding-3-small",
            1536,
        );
        assert_eq!(p.name(), "openai"); // uses OpenAiEmbedding internally
        assert_eq!(p.dimensions(), 1536);
    }

    #[test]
    fn factory_custom_url() {
        let p = create_embedding_provider("custom:http://localhost:1234", None, "model", 768);
        assert_eq!(p.name(), "openai"); // uses OpenAiEmbedding internally
        assert_eq!(p.dimensions(), 768);
    }

    // ── Edge cases ───────────────────────────────────────────────

    #[tokio::test]
    async fn noop_embed_one_returns_error() {
        let p = NoopEmbedding;
        // embed returns empty vec → pop() returns None → error
        let result = p.embed_one("hello").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn noop_embed_empty_batch() {
        let p = NoopEmbedding;
        let result = p.embed(&[]).await.unwrap();
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn noop_embed_multiple_texts() {
        let p = NoopEmbedding;
        let result = p.embed(&["a", "b", "c"]).await.unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn factory_empty_string_returns_noop() {
        let p = create_embedding_provider("", None, "model", 1536);
        assert_eq!(p.name(), "none");
    }

    #[test]
    fn factory_unknown_provider_returns_noop() {
        let p = create_embedding_provider("cohere", None, "model", 1536);
        assert_eq!(p.name(), "none");
    }

    #[test]
    fn factory_custom_empty_url() {
        // "custom:" with no URL — should still construct without panic
        let p = create_embedding_provider("custom:", None, "model", 768);
        assert_eq!(p.name(), "openai");
    }

    #[test]
    fn factory_openai_no_api_key() {
        let p = create_embedding_provider("openai", None, "text-embedding-3-small", 1536);
        assert_eq!(p.name(), "openai");
        assert_eq!(p.dimensions(), 1536);
    }

    #[test]
    fn openai_trailing_slash_stripped() {
        let p = OpenAiEmbedding::new("https://api.openai.com/", "key", "model", 1536);
        assert_eq!(p.transport.base_url, "https://api.openai.com");
    }

    #[test]
    fn openai_dimensions_custom() {
        let p = OpenAiEmbedding::new("http://localhost", "k", "m", 384);
        assert_eq!(p.dimensions(), 384);
    }

    #[test]
    fn embeddings_url_openrouter() {
        let p = OpenAiEmbedding::new(
            "https://openrouter.ai/api/v1",
            "key",
            "openai/text-embedding-3-small",
            1536,
        );
        assert_eq!(
            p.embeddings_url().unwrap(),
            "https://openrouter.ai/api/v1/embeddings"
        );
    }

    #[test]
    fn embeddings_url_standard_openai() {
        let p = OpenAiEmbedding::new("https://api.openai.com", "key", "model", 1536);
        assert_eq!(
            p.embeddings_url().unwrap(),
            "https://api.openai.com/v1/embeddings"
        );
    }

    #[test]
    fn embeddings_url_base_with_v1_no_duplicate() {
        let p = OpenAiEmbedding::new("https://api.example.com/v1", "key", "model", 1536);
        assert_eq!(
            p.embeddings_url().unwrap(),
            "https://api.example.com/v1/embeddings"
        );
    }

    #[test]
    fn embeddings_url_non_v1_api_path_uses_raw_suffix() {
        let p = OpenAiEmbedding::new(
            "https://api.example.com/api/coding/v3",
            "key",
            "model",
            1536,
        );
        assert_eq!(
            p.embeddings_url().unwrap(),
            "https://api.example.com/api/coding/v3/embeddings"
        );
    }

    #[test]
    fn embeddings_url_custom_full_endpoint() {
        let p = OpenAiEmbedding::new(
            "https://my-api.example.com/api/v2/embeddings",
            "key",
            "model",
            1536,
        );
        assert_eq!(
            p.embeddings_url().unwrap(),
            "https://my-api.example.com/api/v2/embeddings"
        );
    }
}
