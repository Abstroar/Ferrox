//! ferrox-ai — Claude integration
//!
//! Responsible for:
//!   - Sending page text or user questions to the Anthropic API
//!   - Streaming the response back to the sidebar UI
//!
//! API reference: https://docs.anthropic.com/en/api/messages
//!
//! Usage:
//!   Set the ANTHROPIC_API_KEY environment variable before running ferrox.
//!   The sidebar calls AiClient::ask() with the page content + a user question.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

const API_URL:  &str = "https://api.anthropic.com/v1/messages";
const MODEL:    &str = "claude-sonnet-4-5";
const VERSION:  &str = "2023-06-01";

// ── Request / response types ──────────────────────────────────────────────────

#[derive(Serialize)]
struct Request<'a> {
    model:      &'a str,
    max_tokens: u32,
    system:     &'a str,
    messages:   Vec<Message<'a>>,
}

#[derive(Serialize)]
struct Message<'a> {
    role:    &'a str,
    content: &'a str,
}

#[derive(Deserialize, Debug)]
struct ApiResponse {
    content: Vec<ContentBlock>,
}

#[derive(Deserialize, Debug)]
struct ContentBlock {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
}

// ── Client ────────────────────────────────────────────────────────────────────

pub struct AiClient {
    http:    reqwest::Client,
    api_key: String,
}

impl AiClient {
    /// Create a new client. Reads ANTHROPIC_API_KEY from the environment.
    pub fn from_env() -> Result<Self> {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .map_err(|_| anyhow::anyhow!(
                "ANTHROPIC_API_KEY not set. Export it before running ferrox."
            ))?;

        let http = reqwest::Client::builder()
            .use_rustls_tls()
            .build()?;

        Ok(Self { http, api_key })
    }

    /// Ask Claude a question, optionally with page context.
    ///
    /// `page_context` — the text content of the current page (can be empty).
    /// `question`     — the user's question typed in the sidebar.
    ///
    /// Returns the assistant's reply as a plain string.
    pub async fn ask(&self, page_context: &str, question: &str) -> Result<String> {
        // Build the system prompt
        let system = if page_context.is_empty() {
            "You are a helpful browser assistant. Answer the user's questions clearly and concisely.".to_string()
        } else {
            format!(
                "You are a helpful browser assistant. The user is reading a web page.\n\
                 Here is the page content:\n\n{}\n\n\
                 Answer the user's questions about this page clearly and concisely.",
                &page_context[..page_context.len().min(8000)] // truncate to ~8k chars
            )
        };

        let body = Request {
            model:      MODEL,
            max_tokens: 1024,
            system:     &system,
            messages:   vec![Message { role: "user", content: question }],
        };

        tracing::debug!("sending request to Claude API");

        let resp = self.http
            .post(API_URL)
            .header("x-api-key",         &self.api_key)
            .header("anthropic-version",  VERSION)
            .header("content-type",       "application/json")
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body   = resp.text().await.unwrap_or_default();
            bail!("Claude API error {status}: {body}");
        }

        let api_resp: ApiResponse = resp.json().await?;

        let text = api_resp.content
            .into_iter()
            .filter(|b| b.kind == "text")
            .filter_map(|b| b.text)
            .collect::<Vec<_>>()
            .join("");

        Ok(text)
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // Hits the real API — requires ANTHROPIC_API_KEY to be set.
    // Run with: cargo test -- --ignored
    #[tokio::test]
    #[ignore]
    async fn ask_simple_question() {
        let client = AiClient::from_env().unwrap();
        let reply  = client.ask("", "Say 'hello' in one word.").await.unwrap();
        assert!(!reply.is_empty());
        println!("Claude said: {reply}");
    }
}
