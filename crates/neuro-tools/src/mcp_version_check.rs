//! Best-effort "what's the latest `aiworkers-mcp` git rev" check.
//!
//! GitHub stays the canonical source; this module only adds a short TTL
//! cache so repeated `/mcp`/`/update` calls don't hammer the unauthenticated
//! GitHub API rate limit. A fetch failure is never fatal to a caller — every
//! function here returns `Result`, and callers that only *display* the
//! latest rev (the `/mcp` card, the `/update` hint) are expected to treat
//! `Err` as "unknown" rather than surfacing it.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

const AIWORKERS_MCP_COMMITS_URL: &str =
    "https://api.github.com/repos/dimaneuron/aiworkers-mcp/commits/HEAD";

/// How long a fetched "latest rev" is trusted before refetching.
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);

static LATEST_AIWORKERS_REV: parking_lot::RwLock<Option<(Instant, String)>> =
    parking_lot::RwLock::new(None);

/// Fetch the `aiworkers-mcp` default branch's HEAD commit SHA, using a
/// process-local cache so callers can check freely without rate-limiting
/// themselves against GitHub.
pub async fn fetch_latest_aiworkers_rev(client: &reqwest::Client) -> Result<String> {
    if let Some((fetched_at, rev)) = LATEST_AIWORKERS_REV.read().clone()
        && fetched_at.elapsed() < CACHE_TTL
    {
        return Ok(rev);
    }

    let rev = fetch_rev_from(client, AIWORKERS_MCP_COMMITS_URL).await?;
    *LATEST_AIWORKERS_REV.write() = Some((Instant::now(), rev.clone()));
    Ok(rev)
}

/// Split out so tests can point it at a mock server instead of GitHub — a
/// parameterized URL, not an env-var override, so parallel tests in this
/// binary never race over shared process state.
async fn fetch_rev_from(client: &reqwest::Client, url: &str) -> Result<String> {
    let resp = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("failed to reach GitHub API for aiworkers-mcp commits")?;

    if !resp.status().is_success() {
        bail!(
            "GitHub API returned {} for aiworkers-mcp commits",
            resp.status()
        );
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .context("failed to parse aiworkers-mcp commits response")?;
    let sha = body["sha"]
        .as_str()
        .context("aiworkers-mcp commits response had no `sha`")?;
    if sha.is_empty() {
        bail!("aiworkers-mcp commits response had an empty `sha`");
    }
    Ok(sha.to_string())
}

/// A `reqwest::Client` suited to this module's GitHub calls: short timeout,
/// identifiable user agent. Mirrors `src/commands/update.rs::check()`'s
/// client for Neuro's own self-update checks.
pub fn github_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("neuro/{}", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(15))
        .build()
        .context("failed to build GitHub API client")
}

/// Shorten a git SHA to the 7-char form operators recognize (GitHub's own
/// default short-SHA length). Returns the input unchanged if shorter.
#[must_use]
pub fn short_rev(rev: &str) -> &str {
    &rev[..rev.len().min(7)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_rev_truncates_to_seven_chars() {
        assert_eq!(
            short_rev("27e0f8ca092bcef869a4ed3d1f5344d2b2054ab5"),
            "27e0f8c"
        );
    }

    #[test]
    fn short_rev_leaves_short_strings_alone() {
        assert_eq!(short_rev("abc"), "abc");
        assert_eq!(short_rev(""), "");
    }

    #[tokio::test]
    async fn fetch_rev_from_parses_the_sha() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/commits/HEAD"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "sha": "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2",
            })))
            .mount(&server)
            .await;

        let client = github_client().unwrap();
        let rev = fetch_rev_from(&client, &format!("{}/commits/HEAD", server.uri()))
            .await
            .unwrap();
        assert_eq!(rev, "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2");
    }

    #[tokio::test]
    async fn fetch_rev_from_rejects_missing_sha() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/commits/HEAD"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let client = github_client().unwrap();
        let err = fetch_rev_from(&client, &format!("{}/commits/HEAD", server.uri()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no `sha`"), "got: {err}");
    }

    #[tokio::test]
    async fn fetch_rev_from_rejects_non_success_status() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/commits/HEAD"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let client = github_client().unwrap();
        let err = fetch_rev_from(&client, &format!("{}/commits/HEAD", server.uri()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "got: {err}");
    }
}
