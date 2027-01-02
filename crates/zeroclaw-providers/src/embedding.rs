use async_trait::async_trait;
use zeroclaw_api::embedding::EmbeddingProvider;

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
    base_url: String,
    api_key: String,
    model: String,
    dims: usize,
    request_timeout_secs: u64,
}

/// Upper bound on one embedding request. Recall waits for the query
/// embedding before a turn starts, so an embedder that never answers has to
/// fail rather than hold the turn indefinitely.
const EMBEDDING_REQUEST_TIMEOUT_SECS: u64 = 60;
const EMBEDDING_CONNECT_TIMEOUT_SECS: u64 = 10;

/// Whether `url` targets OpenRouter, judged by the destination host rather
/// than the configured provider name: a `custom:` URL may point at
/// OpenRouter or anywhere else. Subdomains count; lookalike hosts such as
/// `evilopenrouter.ai` or `openrouter.ai.evil.example` do not.
fn is_openrouter_host(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    match url.host_str() {
        Some(host) => host == "openrouter.ai" || host.ends_with(".openrouter.ai"),
        None => false,
    }
}

impl OpenAiEmbedding {
    pub fn new(base_url: &str, api_key: &str, model: &str, dims: usize) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            dims,
            request_timeout_secs: EMBEDDING_REQUEST_TIMEOUT_SECS,
        }
    }

    #[cfg(test)]
    fn with_request_timeout_secs(mut self, secs: u64) -> Self {
        self.request_timeout_secs = secs;
        self
    }

    fn http_client(&self) -> reqwest::Client {
        zeroclaw_config::schema::build_runtime_proxy_client_with_timeouts(
            "memory.embeddings",
            self.request_timeout_secs,
            EMBEDDING_CONNECT_TIMEOUT_SECS,
        )
    }

    fn has_explicit_api_path(&self) -> bool {
        let Ok(url) = reqwest::Url::parse(&self.base_url) else {
            return false;
        };

        let path = url.path().trim_end_matches('/');
        !path.is_empty() && path != "/"
    }

    fn has_embeddings_endpoint(&self) -> bool {
        let Ok(url) = reqwest::Url::parse(&self.base_url) else {
            return false;
        };

        url.path().trim_end_matches('/').ends_with("/embeddings")
    }

    fn embeddings_url(&self) -> String {
        if self.has_embeddings_endpoint() {
            return self.base_url.clone();
        }

        if self.has_explicit_api_path() {
            format!("{}/embeddings", self.base_url)
        } else {
            format!("{}/v1/embeddings", self.base_url)
        }
    }

    fn embeddings_request(&self, body: &serde_json::Value) -> reqwest::RequestBuilder {
        let url = self.embeddings_url();
        let mut request = self
            .http_client()
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json");
        // OpenRouter attribution headers, matching the chat path. Scoped to
        // the OpenRouter host so OpenAI and custom endpoints never see them.
        if is_openrouter_host(&url) {
            request = request
                .header("HTTP-Referer", "https://github.com/zeroclaw-labs/zeroclaw")
                .header("X-Title", "ZeroClaw")
                .header("X-OpenRouter-Categories", "personal-agent,cli-agent");
        }
        request.json(body)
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

        let body = serde_json::json!({
            "model": self.model,
            "input": texts,
        });

        let resp = self.embeddings_request(&body).send().await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Embedding API error {status}: {text}");
        }

        let json: serde_json::Value = resp.json().await?;
        let data = json.get("data").and_then(|d| d.as_array()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "embedding response missing 'data' field"
            );
            anyhow::Error::msg("Invalid embedding response: missing 'data'")
        })?;

        let mut embeddings = Vec::with_capacity(data.len());
        for item in data {
            let embedding = item
                .get("embedding")
                .and_then(|e| e.as_array())
                .ok_or_else(|| {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                        "embedding response item missing 'embedding' array"
                    );
                    anyhow::Error::msg("Invalid embedding item")
                })?;

            let vec: Vec<f32> = embedding
                .iter()
                .filter_map(|v| v.as_f64().map(|f| f as f32))
                .collect();

            embeddings.push(vec);
        }

        Ok(embeddings)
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
        assert_eq!(p.base_url, "https://api.openai.com");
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
            p.embeddings_url(),
            "https://openrouter.ai/api/v1/embeddings"
        );
    }

    #[test]
    fn embeddings_url_standard_openai() {
        let p = OpenAiEmbedding::new("https://api.openai.com", "key", "model", 1536);
        assert_eq!(p.embeddings_url(), "https://api.openai.com/v1/embeddings");
    }

    #[test]
    fn embeddings_url_base_with_v1_no_duplicate() {
        let p = OpenAiEmbedding::new("https://api.example.com/v1", "key", "model", 1536);
        assert_eq!(p.embeddings_url(), "https://api.example.com/v1/embeddings");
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
            p.embeddings_url(),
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
            p.embeddings_url(),
            "https://my-api.example.com/api/v2/embeddings"
        );
    }

    #[test]
    fn is_openrouter_host_matches_only_openrouter_hosts() {
        assert!(is_openrouter_host(
            "https://openrouter.ai/api/v1/embeddings"
        ));
        assert!(is_openrouter_host(
            "https://api.openrouter.ai/v1/embeddings"
        ));
        assert!(!is_openrouter_host("https://api.openai.com/v1/embeddings"));
        assert!(!is_openrouter_host(
            "https://evilopenrouter.ai/v1/embeddings"
        ));
        assert!(!is_openrouter_host(
            "https://openrouter.ai.evil.example/v1/embeddings"
        ));
        assert!(!is_openrouter_host("not a url"));
        assert!(!is_openrouter_host(""));
    }

    #[test]
    fn openrouter_request_carries_attribution_headers() {
        let p = OpenAiEmbedding::new(
            "https://openrouter.ai/api/v1",
            "key",
            "openai/text-embedding-3-small",
            1536,
        );
        let body = serde_json::json!({"model": "m", "input": ["hello"]});
        let request = p.embeddings_request(&body).build().unwrap();
        let headers = request.headers();
        assert_eq!(
            headers.get("HTTP-Referer").unwrap(),
            "https://github.com/zeroclaw-labs/zeroclaw"
        );
        assert_eq!(headers.get("X-Title").unwrap(), "ZeroClaw");
        assert_eq!(
            headers.get("X-OpenRouter-Categories").unwrap(),
            "personal-agent,cli-agent"
        );
    }

    #[tokio::test]
    async fn non_openrouter_request_omits_attribution_headers() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            // Read until the header block and the full body have arrived.
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let content_length = text[..head_end]
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if raw.len() >= head_end + 4 + content_length {
                        break;
                    }
                }
            }
            let payload = r#"{"data":[{"embedding":[0.1,0.2]}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&raw).into_owned()
        });

        let p = OpenAiEmbedding::new(&base_url, "key", "model", 2);
        let result = p.embed(&["hello"]).await.unwrap();
        assert_eq!(result, vec![vec![0.1, 0.2]]);

        let captured = server.join().unwrap().to_lowercase();
        assert!(
            captured.contains("authorization: bearer key"),
            "captured request should be the embedding call:\n{captured}"
        );
        assert!(!captured.contains("http-referer"), "{captured}");
        assert!(!captured.contains("x-title"), "{captured}");
        assert!(!captured.contains("x-openrouter-categories"), "{captured}");
    }
}
