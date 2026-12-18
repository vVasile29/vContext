//! LLM plumbing for vContext.
//!
//! One job today: [`LlmExpander`], a [`QueryExpander`] backed by any
//! OpenAI-compatible `/chat/completions` endpoint. The hard rule inherited
//! from the core trait: **the search path must never depend on the LLM**.
//! Every failure mode — connection refused, timeout, non-2xx, malformed
//! JSON, a model that rambles in prose — degrades to "no expansion" with a
//! debug log line, never an error the caller has to handle.

use async_trait::async_trait;
use vctx_core::expand::{sanitize_variant, QueryExpander, MAX_VARIANTS};

const SYSTEM_PROMPT: &str = "You rewrite a search query into alternative queries that improve \
document search recall. Reply with ONLY a JSON array of up to 3 short query strings that express \
the same information need using different words, synonyms, or closely related technical terms. \
No prose, no markdown fences. Do not invent entities the original query does not imply.";

/// Query expansion via an OpenAI-compatible chat completions endpoint.
pub struct LlmExpander {
    http: reqwest::Client,
    /// Full completions URL, e.g. `https://api.openai.com/v1/chat/completions`.
    url: String,
    api_key: String,
    model: String,
}

impl LlmExpander {
    /// `timeout` bounds the whole HTTP call; when it expires the search
    /// proceeds unexpanded (it sits inside a user-facing search request).
    pub fn new(
        url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        timeout: std::time::Duration,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_default();
        Self {
            http,
            url: url.into(),
            api_key: api_key.into(),
            model: model.into(),
        }
    }
}

/// Parse a model reply into candidate variants. Accepts a JSON array of
/// strings and tolerates markdown code fences around it; anything else is
/// ignored whole (a reply we cannot parse is treated as "no expansion" —
/// we never split prose into pseudo-queries).
pub fn parse_variants(reply: &str) -> Vec<String> {
    let text = reply.trim();
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .unwrap_or(text);
    let text = text.trim().strip_suffix("```").unwrap_or(text).trim();

    // Strings out of any JSON array; non-string elements are dropped.
    let ok = serde_json::from_str::<Vec<String>>(text)
        .or_else(|_| {
            serde_json::from_str::<Vec<serde_json::Value>>(text).map(|vals| {
                vals.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
        })
        .unwrap_or_default();
    ok
}

#[async_trait]
impl QueryExpander for LlmExpander {
    async fn expand(&self, query: &str) -> Vec<String> {
        let body = serde_json::json!({
            "model": self.model,
            "temperature": 0.0,
            "max_tokens": 200,
            "messages": [
                { "role": "system", "content": SYSTEM_PROMPT },
                { "role": "user", "content": query },
            ],
        });
        let reply = match self
            .http
            .post(&self.url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => match resp.json::<serde_json::Value>().await {
                Ok(v) => v["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                Err(err) => {
                    tracing::debug!("query expansion: unreadable LLM body ({err})");
                    return Vec::new();
                }
            },
            Err(err) => {
                tracing::debug!("query expansion skipped: LLM unreachable ({err})");
                return Vec::new();
            }
        };
        parse_variants(&reply)
            .into_iter()
            .filter_map(|s| sanitize_variant(&s, query))
            .take(MAX_VARIANTS)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_array() {
        assert_eq!(
            parse_variants(r#"["kubernetes rollback", "helm undo"]"#),
            vec!["kubernetes rollback", "helm undo"]
        );
    }

    #[test]
    fn parses_fenced_array() {
        let reply = "```json\n[\"deploy revert steps\"]\n```";
        assert_eq!(parse_variants(reply), vec!["deploy revert steps"]);
    }

    #[test]
    fn drops_non_string_elements() {
        assert_eq!(
            parse_variants(r#"["good", 7, null, "also good"]"#),
            vec!["good", "also good"]
        );
    }

    #[test]
    fn prose_and_garbage_yield_nothing() {
        assert!(parse_variants("Sure! I'd suggest searching for kubernetes.").is_empty());
        assert!(parse_variants("").is_empty());
        assert!(parse_variants("{}").is_empty());
        assert!(parse_variants("```not json at all```").is_empty());
    }

    #[tokio::test]
    async fn unreachable_endpoint_degrades_to_no_expansion() {
        // Port 9 (discard) on localhost: connection refused, instant.
        let exp = LlmExpander::new(
            "http://127.0.0.1:9/v1/chat/completions",
            "k",
            "m",
            std::time::Duration::from_millis(250),
        );
        assert!(exp.expand("undo deploy").await.is_empty());
    }
}
