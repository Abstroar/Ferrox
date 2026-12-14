//! ferrox-ai — Claude integration for the AI sidebar
//!
//! Sends the current page's text plus a user question to the Anthropic Messages
//! API and streams the reply back. This is the *outbound* half of ferrox's LLM
//! story — the browser asking Claude about a page. The inbound half, Claude
//! driving the browser, lives in `ferrox-shell::mcp`.
//!
//! The key comes from the profile's store, falling back to `ANTHROPIC_API_KEY`;
//! `ferrox-shell` decides which and hands it to [`AiClient::new`].
//!
//! API reference: <https://docs.anthropic.com/en/api/messages>

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio_stream::StreamExt;

const API_URL: &str = "https://api.anthropic.com/v1/messages";
const MODEL: &str = "claude-sonnet-4-5";
const VERSION: &str = "2023-06-01";

/// Time allowed to establish the connection to the API.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed between two reads from the response body. Deliberately *not* a
/// total request timeout: a long streamed answer legitimately takes minutes,
/// while a stalled connection must not hang the sidebar forever.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

// ── Request / response types ──────────────────────────────────────────────────

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    max_tokens: u32,
    system: &'a str,
    messages: Vec<Message<'a>>,
    stream: bool,
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'a str,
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
    http: reqwest::Client,
    api_key: String,
}

impl AiClient {
    /// Create a new client with an explicit API key (e.g. one stored per-profile).
    ///
    /// `proxy` is the profile's `network.proxy` setting, if any — the Claude
    /// request has to take the same route out as everything else, or a machine
    /// that only reaches the internet through a proxy gets a working browser
    /// with a dead sidebar.
    ///
    /// TLS is `native-tls`, matching `ferrox-net`: one stack per binary, and the
    /// OS certificate store, so a corporate root CA that the rest of the machine
    /// trusts works here too.
    pub fn new(api_key: impl Into<String>, proxy: Option<&str>) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .use_native_tls()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT);

        if let Some(url) = proxy.map(str::trim).filter(|p| !p.is_empty()) {
            builder = builder.proxy(
                reqwest::Proxy::all(url)
                    .map_err(|e| anyhow::anyhow!("invalid network.proxy setting '{url}': {e}"))?,
            );
        }

        Ok(Self {
            http: builder.build()?,
            api_key: api_key.into(),
        })
    }

    /// Create a new client. Reads ANTHROPIC_API_KEY from the environment.
    pub fn from_env(proxy: Option<&str>) -> Result<Self> {
        let api_key = std::env::var("ANTHROPIC_API_KEY").map_err(|_| {
            anyhow::anyhow!("ANTHROPIC_API_KEY not set. Export it before running ferrox.")
        })?;

        Self::new(api_key, proxy)
    }

    /// Ask Claude a question, optionally about a page.
    ///
    /// Returns the assistant's reply as a plain string.
    pub async fn ask(&self, page: Option<&PageContext>, question: &str) -> Result<String> {
        let system = system_prompt(page);
        let body = Request {
            model: MODEL,
            max_tokens: 1024,
            system: &system,
            messages: vec![Message {
                role: "user",
                content: question,
            }],
            stream: false,
        };

        tracing::debug!("sending request to Claude API");

        let resp = self
            .http
            .post(API_URL)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", VERSION)
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Claude API error {status}: {body}");
        }

        let api_resp: ApiResponse = resp.json().await?;

        let text = api_resp
            .content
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
        page: Option<&PageContext>,
        question: &str,
        mut on_chunk: impl FnMut(&str),
    ) -> Result<()> {
        let system = system_prompt(page);
        let body = Request {
            model: MODEL,
            max_tokens: 1024,
            system: &system,
            messages: vec![Message {
                role: "user",
                content: question,
            }],
            stream: true,
        };

        tracing::debug!("sending streaming request to Claude API");

        let resp = self
            .http
            .post(API_URL)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", VERSION)
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Claude API error {status}: {body}");
        }

        let mut stream = resp.bytes_stream();
        let mut parser = SseParser::new();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            for data in parser.push(&chunk) {
                match parse_event(&data) {
                    Some(SseEvent::Delta(text)) => on_chunk(&text),
                    Some(SseEvent::Stop) => return Ok(()),
                    Some(SseEvent::Error(msg)) => bail!("Claude API stream error: {msg}"),
                    None => {}
                }
            }
        }

        Ok(())
    }
}

// ── SSE parsing ───────────────────────────────────────────────────────────────

/// Incremental parser for the `text/event-stream` body.
///
/// Buffers **bytes**, not characters. A chunk boundary can land anywhere,
/// including inside a multi-byte UTF-8 sequence — decoding each chunk on
/// arrival would turn the split halves into replacement characters and corrupt
/// the answer. Lines are only decoded once they are complete.
struct SseParser {
    buf: Vec<u8>,
}

impl SseParser {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Feed the next network chunk; returns the payload of every complete
    /// `data:` line it completes, in order.
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);

        let mut out = Vec::new();
        let mut start = 0;
        while let Some(nl) = self.buf[start..].iter().position(|b| *b == b'\n') {
            let end = start + nl;
            let line = String::from_utf8_lossy(&self.buf[start..end]);
            let line = line.trim_end_matches('\r');
            if let Some(rest) = line.strip_prefix("data:") {
                out.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
            }
            start = end + 1;
        }
        self.buf.drain(..start);
        out
    }
}

/// The subset of Anthropic stream events the sidebar acts on.
#[derive(Debug, PartialEq)]
enum SseEvent {
    /// An incremental piece of the answer.
    Delta(String),
    /// The API reported an error mid-stream.
    Error(String),
    /// The message is complete.
    Stop,
}

/// Classify one `data:` payload. Returns `None` for events we ignore and for
/// payloads that are not valid JSON (`[DONE]`-style sentinels included).
fn parse_event(data: &str) -> Option<SseEvent> {
    let event: serde_json::Value = serde_json::from_str(data).ok()?;
    match event.get("type").and_then(|t| t.as_str()) {
        Some("content_block_delta") => event
            .pointer("/delta/text")
            .and_then(|t| t.as_str())
            .map(|t| SseEvent::Delta(t.to_string())),
        Some("error") => Some(SseEvent::Error(
            event
                .pointer("/error/message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown streaming error")
                .to_string(),
        )),
        Some("message_stop") => Some(SseEvent::Stop),
        _ => None,
    }
}

// ── Page context ──────────────────────────────────────────────────────────────

/// The page the user is asking about, as the shell extracted it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageContext {
    pub title: String,
    pub url: String,
    /// Readable text, with `#` headings and blank lines between blocks.
    pub text: String,
    /// The text is the page's main content only — navigation, headers,
    /// footers and sidebars left out — rather than the whole page.
    pub main_only: bool,
}

/// Most page text sent as context, in *estimated* tokens. Bounds the cost of
/// every question — the page goes with each one — while leaving room for a long
/// article; see `docs/modules/ferrox-ai.md`.
pub const MAX_CONTEXT_TOKENS: usize = 8_000;

/// Estimated tokens in `s`, without a tokenizer. ASCII runs about four
/// characters a token in English prose and code; two-byte scripts (accented
/// Latin, Greek, Cyrillic) about two; everything wider — CJK above all — about
/// one a character. Deliberately on the high side: an overestimate only cuts
/// a page a little early, an underestimate overspends.
pub fn estimate_tokens(s: &str) -> usize {
    let quarters: usize = s
        .chars()
        .map(|c| match c.len_utf8() {
            1 => 1,
            2 => 2,
            _ => 4,
        })
        .sum();
    quarters.div_ceil(4)
}

/// `s` cut to at most `budget` estimated tokens, at the last paragraph break,
/// sentence end or space in the final fifth of the allowance, so the model
/// is not handed half a word or half a sentence. The cut is always on a
/// character boundary. Returns the text and whether anything was cut.
fn truncate_to_tokens(s: &str, budget: usize) -> (&str, bool) {
    if estimate_tokens(s) <= budget {
        return (s, false);
    }
    // The byte offset where the estimate reaches the budget.
    let mut quarters = 0;
    let mut end = 0;
    for (i, c) in s.char_indices() {
        quarters += match c.len_utf8() {
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if quarters > budget * 4 {
            break;
        }
        end = i + c.len_utf8();
    }
    let hard = &s[..end];
    let floor = end - end / 5;
    let at = [
        hard.rfind("\n\n"),
        hard.rfind(['.', '!', '?', '。'])
            .map(|i| i + hard[i..].chars().next().map_or(1, char::len_utf8)),
        hard.rfind(char::is_whitespace),
    ]
    .into_iter()
    .flatten()
    .find(|&i| i >= floor && i > 0);
    (at.map_or(hard, |i| &hard[..i]).trim_end(), true)
}

const ASSISTANT: &str = "You are a helpful browser assistant. Answer the user's \
                         questions clearly and concisely.";

/// The system prompt: the bare assistant instruction, or with a page, the page
/// itself — cut to [`MAX_CONTEXT_TOKENS`] — and what the model is and is not
/// seeing of it.
fn system_prompt(page: Option<&PageContext>) -> String {
    let Some(page) = page.filter(|p| !p.text.trim().is_empty()) else {
        return ASSISTANT.to_string();
    };
    let (text, cut) = truncate_to_tokens(&page.text, MAX_CONTEXT_TOKENS);
    let mut prompt = format!(
        "{ASSISTANT}\n\nThe user is reading this web page.\nTitle: {}\nURL: {}\n",
        page.title.trim(),
        page.url.trim(),
    );
    if page.main_only {
        prompt.push_str(
            "Below is the page's main content; navigation, headers, footers and \
             sidebars were left out.\n",
        );
    }
    prompt.push_str("\n<page>\n");
    prompt.push_str(text);
    prompt.push_str("\n</page>\n");
    if cut {
        prompt.push_str(&format!(
            "\nThe page text was cut off after about {} of an estimated {} tokens. \
             If the answer may be in the part you cannot see, say so.\n",
            estimate_tokens(text),
            estimate_tokens(&page.text),
        ));
    }
    prompt
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn page(text: &str) -> PageContext {
        PageContext {
            title: "Title".into(),
            url: "https://example.com/".into(),
            text: text.into(),
            main_only: false,
        }
    }

    #[test]
    fn estimates_ascii_at_four_characters_a_token() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens(&"a".repeat(4000)), 1000);
    }

    #[test]
    fn estimates_wide_scripts_at_a_token_a_character() {
        // Two-byte scripts at two characters a token, CJK and emoji at one.
        assert_eq!(estimate_tokens("éé"), 1);
        assert_eq!(estimate_tokens("日本語"), 3);
        assert_eq!(estimate_tokens("🦀🦀"), 2);
    }

    #[test]
    fn short_text_is_not_cut() {
        assert_eq!(truncate_to_tokens("hello", 10), ("hello", false));
    }

    #[test]
    fn cuts_at_a_paragraph_break_near_the_limit() {
        let first = "word ".repeat(90);
        let text = format!("{}\n\n{}", first.trim(), "more ".repeat(200));
        let (cut, was_cut) = truncate_to_tokens(&text, 120);
        assert!(was_cut);
        assert_eq!(cut, first.trim());
    }

    #[test]
    fn cuts_at_a_sentence_end_when_no_paragraph_is_near() {
        let text = format!("{}. {}", "word ".repeat(95).trim(), "tail ".repeat(200));
        let (cut, _) = truncate_to_tokens(&text, 120);
        assert!(
            cut.ends_with("word."),
            "got ...{:?}",
            &cut[cut.len() - 10..]
        );
    }

    #[test]
    fn falls_back_to_a_space_and_never_splits_a_character() {
        let text = "🦀a ".repeat(500);
        let (cut, was_cut) = truncate_to_tokens(&text, 100);
        assert!(was_cut);
        assert!(estimate_tokens(cut) <= 100);
        assert!(cut.ends_with('a'), "cut at a space, then trimmed");
    }

    #[test]
    fn a_text_with_no_break_is_cut_hard_within_budget() {
        let text = "日".repeat(1000);
        let (cut, was_cut) = truncate_to_tokens(&text, 100);
        assert!(was_cut);
        assert_eq!(cut.chars().count(), 100);
    }

    #[test]
    fn system_prompt_without_a_page_is_the_bare_instruction() {
        assert_eq!(system_prompt(None), ASSISTANT);
        assert_eq!(system_prompt(Some(&page("  \n "))), ASSISTANT);
    }

    #[test]
    fn system_prompt_names_the_page_and_says_what_was_left_out() {
        let mut p = page("Body text.");
        let prompt = system_prompt(Some(&p));
        assert!(prompt.contains("Title: Title"));
        assert!(prompt.contains("URL: https://example.com/"));
        assert!(prompt.contains("<page>\nBody text.\n</page>"));
        assert!(!prompt.contains("main content"));
        assert!(!prompt.contains("cut off"));

        p.main_only = true;
        assert!(system_prompt(Some(&p)).contains("main content"));
    }

    #[test]
    fn system_prompt_tells_the_model_when_the_page_was_cut() {
        let long = "Sentence. ".repeat(MAX_CONTEXT_TOKENS);
        let prompt = system_prompt(Some(&page(&long)));
        assert!(prompt.contains("cut off after about"));
        assert!(estimate_tokens(&prompt) < MAX_CONTEXT_TOKENS + 300);
    }

    #[test]
    fn system_prompt_survives_multibyte_page_text() {
        let prompt = system_prompt(Some(&page(&"🦀".repeat(MAX_CONTEXT_TOKENS * 2))));
        assert!(prompt.contains("browser assistant"));
    }

    // ── SSE parser ────────────────────────────────────────────────────────────

    /// Feed a whole body through the parser one chunk at a time and collect the
    /// resulting deltas — the same path `ask_stream` takes.
    fn deltas(chunks: &[&[u8]]) -> Vec<String> {
        let mut parser = SseParser::new();
        let mut out = Vec::new();
        for chunk in chunks {
            for data in parser.push(chunk) {
                if let Some(SseEvent::Delta(text)) = parse_event(&data) {
                    out.push(text);
                }
            }
        }
        out
    }

    fn delta_line(text: &str) -> String {
        format!(
            "event: content_block_delta\ndata: {}\n\n",
            serde_json::json!({
                "type":  "content_block_delta",
                "delta": { "type": "text_delta", "text": text }
            })
        )
    }

    #[test]
    fn parses_complete_events_in_one_chunk() {
        let body = format!("{}{}", delta_line("Hello, "), delta_line("world"));
        assert_eq!(deltas(&[body.as_bytes()]), vec!["Hello, ", "world"]);
    }

    #[test]
    fn holds_a_line_split_across_chunks() {
        let body = delta_line("split");
        let (a, b) = body.split_at(body.len() / 2);
        // The first half completes nothing; the delta only appears once the
        // newline arrives in the second.
        let mut parser = SseParser::new();
        assert!(parser.push(a.as_bytes()).is_empty());
        assert_eq!(deltas(&[a.as_bytes(), b.as_bytes()]), vec!["split"]);
    }

    #[test]
    fn splits_every_byte_boundary_without_loss() {
        let body = format!("{}{}", delta_line("one"), delta_line("two"));
        for cut in 0..body.len() {
            let (a, b) = body.as_bytes().split_at(cut);
            assert_eq!(deltas(&[a, b]), vec!["one", "two"], "cut at {cut}");
        }
    }

    #[test]
    fn survives_a_split_inside_a_utf8_sequence() {
        // "🦀" is four bytes; cutting inside it must not produce U+FFFD.
        let body = delta_line("héllo 🦀");
        let bytes = body.as_bytes();
        let crab = body.find('🦀').expect("emoji present");
        let (a, b) = bytes.split_at(crab + 2); // mid-emoji
        assert!(
            std::str::from_utf8(a).is_err(),
            "the cut really is mid-character"
        );
        assert_eq!(deltas(&[a, b]), vec!["héllo 🦀"]);
    }

    #[test]
    fn handles_crlf_and_dataless_lines() {
        let body = "event: ping\r\n\r\ndata: {\"type\":\"message_stop\"}\r\n\r\n";
        let mut parser = SseParser::new();
        let lines = parser.push(body.as_bytes());
        assert_eq!(lines, vec!["{\"type\":\"message_stop\"}"]);
        assert_eq!(parse_event(&lines[0]), Some(SseEvent::Stop));
    }

    #[test]
    fn accepts_data_without_a_leading_space() {
        let mut parser = SseParser::new();
        assert_eq!(
            parser.push(b"data:{\"type\":\"message_stop\"}\n"),
            vec!["{\"type\":\"message_stop\"}"]
        );
    }

    #[test]
    fn ignores_events_that_are_not_json_or_not_interesting() {
        assert_eq!(parse_event("[DONE]"), None);
        assert_eq!(parse_event(r#"{"type":"ping"}"#), None);
        assert_eq!(
            parse_event(r#"{"type":"content_block_delta","delta":{}}"#),
            None
        );
    }

    #[test]
    fn reports_a_stream_error() {
        let data = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert_eq!(
            parse_event(data),
            Some(SseEvent::Error("Overloaded".into()))
        );
    }

    #[test]
    fn error_without_a_message_still_reports() {
        assert_eq!(
            parse_event(r#"{"type":"error"}"#),
            Some(SseEvent::Error("unknown streaming error".into())),
        );
    }

    #[test]
    fn parser_buffer_drains_as_lines_complete() {
        let mut parser = SseParser::new();
        parser.push(b"data: {\"type\":\"message_stop\"}\n\npartial");
        assert_eq!(parser.buf, b"partial");
    }

    // Hits the real API — requires ANTHROPIC_API_KEY to be set.
    // Run with: cargo test -- --ignored
    #[tokio::test]
    #[ignore]
    async fn ask_simple_question() {
        let client = AiClient::from_env(None).unwrap();
        let reply = client.ask(None, "Say 'hello' in one word.").await.unwrap();
        assert!(!reply.is_empty());
        println!("Claude said: {reply}");
    }
}
