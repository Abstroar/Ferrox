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
use tokio_stream::StreamExt;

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
    stream:     bool,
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
    /// Create a new client with an explicit API key (e.g. one stored per-profile).
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .use_rustls_tls()
            .build()?;

        Ok(Self { http, api_key: api_key.into() })
    }

    /// Create a new client. Reads ANTHROPIC_API_KEY from the environment.
    pub fn from_env() -> Result<Self> {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .map_err(|_| anyhow::anyhow!(
                "ANTHROPIC_API_KEY not set. Export it before running ferrox."
            ))?;

        Self::new(api_key)
    }

    /// Ask Claude a question, optionally with page context.
    ///
    /// `page_context` — the text content of the current page (can be empty).
    /// `question`     — the user's question typed in the sidebar.
    ///
    /// Returns the assistant's reply as a plain string.
    pub async fn ask(&self, page_context: &str, question: &str) -> Result<String> {
        let system = system_prompt(page_context);
        let body = Request {
            model:      MODEL,
            max_tokens: 1024,
            system:     &system,
            messages:   vec![Message { role: "user", content: question }],
            stream:     false,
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

    /// Ask Claude a question via SSE streaming. `on_chunk` is invoked with each
    /// incremental text delta as it arrives from the API.
    pub async fn ask_stream(
        &self,
        page_context: &str,
        question:     &str,
        mut on_chunk: impl FnMut(&str),
    ) -> Result<()> {
        let system = system_prompt(page_context);
        let body = Request {
            model:      MODEL,
            max_tokens: 1024,
            system:     &system,
            messages:   vec![Message { role: "user", content: question }],
            stream:     true,
        };

        tracing::debug!("sending streaming request to Claude API");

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

        let mut stream = resp.bytes_stream();
        let mut buf     = String::new();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buf.push_str(&String::from_utf8_lossy(&chunk));

            while let Some(pos) = buf.find('\n') {
                let line: String = buf[..pos].trim_end_matches('\r').to_string();
                buf.drain(..=pos);

                let Some(data) = line.strip_prefix("data: ") else { continue };
                let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else { continue };

                match event.get("type").and_then(|t| t.as_str()) {
                    Some("content_block_delta") => {
                        if let Some(text) = event.pointer("/delta/text").and_then(|t| t.as_str()) {
                            on_chunk(text);
                        }
                    }
                    Some("error") => {
                        let msg = event.pointer("/error/message").and_then(|m| m.as_str())
                            .unwrap_or("unknown streaming error");
                        bail!("Claude API stream error: {msg}");
                    }
                    Some("message_stop") => return Ok(()),
                    _ => {}
                }
            }
        }

        Ok(())
    }
}

/// Build the system prompt, optionally injecting truncated page context.
fn system_prompt(page_context: &str) -> String {
    if page_context.is_empty() {
        "You are a helpful browser assistant. Answer the user's questions clearly and concisely.".to_string()
    } else {
        format!(
            "You are a helpful browser assistant. The user is reading a web page.\n\
             Here is the page content:\n\n{}\n\n\
             Answer the user's questions about this page clearly and concisely.",
            &page_context[..page_context.len().min(8000)] // truncate to ~8k chars
        )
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
