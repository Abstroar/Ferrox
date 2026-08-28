# ferrox-ai

**Anthropic Messages API client for the AI sidebar.**

221 lines. Depends on `reqwest` (rustls TLS) and `tokio-stream`; it does *not*
depend on `ferrox-net`, despite what the old architecture notes claimed — it
builds its own `reqwest::Client`.

## API

```rust
pub struct AiClient { /* … */ }

impl AiClient {
    pub fn new(api_key: impl Into<String>) -> Result<Self>;
    pub fn from_env() -> Result<Self>;   // reads ANTHROPIC_API_KEY

    pub async fn ask(&self, page_context: &str, question: &str) -> Result<String>;

    pub async fn ask_stream(
        &self,
        page_context: &str,
        question:     &str,
        on_chunk:     impl FnMut(&str),
    ) -> Result<()>;
}
```

**Only `ask_stream` is used.** `ask` — the non-streaming variant — is called
solely by an `#[ignore]`d test. It is kept as a simpler entry point for future
non-UI callers (a summarise-on-open feature, a CLI mode), but today it is
unreachable from a running browser. See
[`_internal/dead-code.md`](../_internal/dead-code.md).

## Configuration

| Setting | Value | Where |
|---|---|---|
| Endpoint | `https://api.anthropic.com/v1/messages` | `lib.rs:17` |
| Model | `claude-sonnet-4-5` | `lib.rs:18` |
| API version | `2023-06-01` | `lib.rs:19` |
| Max tokens | 1024 | per request |
| Context cap | 8000 bytes | `MAX_CONTEXT_BYTES` |

The model is **hardcoded**. Per-profile model selection is a long-standing
roadmap item; `ProfileConfig` has no field for it today.

## Streaming

`ask_stream` sets `stream: true` and parses server-sent events by hand off
`resp.bytes_stream()`: accumulate bytes, split on `\n`, take lines beginning
`data: `, parse each as JSON, then dispatch on the event `type`.

| SSE event | Handling |
|---|---|
| `content_block_delta` | `on_chunk(delta.text)` |
| `error` | `bail!` with the API's message |
| `message_stop` | Return `Ok(())` |
| anything else | Ignored |

Ignoring unknown event types is the right default — the API adds them over time
and ferrox only needs the text.

The `on_chunk` callback is `FnMut(&str)` and is invoked on the tokio worker
thread. The shell's closure does nothing but push onto an unbounded mpsc channel,
which is what keeps this safe: the callback must never touch UI state directly.

## System prompt

Built by `system_prompt()`. With no page text it is a bare "helpful browser
assistant" instruction; with page text, the text is embedded and the model is
told the user is reading a page.

Truncation goes through `truncate_on_char_boundary`, which steps back from the
byte limit to the nearest character boundary. A raw `&s[..8000]` panics whenever
byte 8000 lands inside a multi-byte character — which any page containing an
emoji or non-Latin script can produce — so this is not defensive padding, it is
load-bearing.

The cap is nonetheless crude: a fixed byte count, not a token count, applied to
`innerText` with no attempt to keep the most relevant part. A long article is cut
mid-sentence and the model is not told. Better context selection is a roadmap
item.

## Conversation state

There is none. Every question is a fresh single-turn request; the model has no
memory of the previous answer in the same sidebar. Multi-turn chat is roadmapped.

## Error handling

`ask`/`ask_stream` return `Err` when the key is missing, the request fails, the
response status is not 2xx (the body is included in the message), or the stream
carries an `error` event. All messages are human-readable and go straight into
the sidebar via `AiStreamEvent::Error`.

## Testing

Five offline unit tests covering truncation boundaries and system-prompt
construction, plus one `#[ignore]`d test that hits the real API (`cargo test -p
ferrox-ai -- --ignored`, requires `ANTHROPIC_API_KEY`).

The SSE parser itself is untested and is the most intricate logic in the crate —
it is a hand-rolled incremental line splitter over a byte stream. Feeding it
canned chunk sequences, including splits mid-line and mid-UTF-8, needs no network
and is the highest-value test to add here.
