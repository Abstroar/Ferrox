# ferrox-ai

**Anthropic Messages API client for the AI sidebar.**

622 lines, about half of them tests. Depends on `reqwest` and `tokio-stream`; it does
*not* depend on `ferrox-net`, despite what the old architecture notes claimed —
it builds its own `reqwest::Client`, with the same `native-tls` stack, so the
binary links one TLS implementation and trusts the OS certificate store.

## API

```rust
pub struct AiClient { /* … */ }

impl AiClient {
    pub fn new(api_key: impl Into<String>, proxy: Option<&str>) -> Result<Self>;
    pub fn from_env(proxy: Option<&str>) -> Result<Self>;   // reads ANTHROPIC_API_KEY

    pub async fn ask(&self, question: &Question<'_>) -> Result<(String, Ending)>;

    pub async fn ask_stream(
        &self,
        question: &Question<'_>,
        on_chunk: impl FnMut(&str),
    ) -> Result<Ending>;
}

pub struct Question<'a> {
    pub model: &'a str,                  // e.g. DEFAULT_MODEL
    pub page: Option<&'a PageContext>,
    pub history: &'a [Turn],             // earlier turns, oldest first
    pub text: &'a str,
}
pub struct Turn { pub question: String, pub answer: String }
pub enum Ending { Complete, MaxTokens, Refused }

pub struct PageContext { pub title: String, pub url: String, pub text: String, pub main_only: bool }

pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
pub const MODELS: &[(&str, &str)];       // (id, display name), for the picker
pub fn model_name(model: &str) -> &str;
pub const MAX_HISTORY_TURNS: usize = 20;
pub const MAX_CONTEXT_TOKENS: usize = 8_000;
pub fn estimate_tokens(s: &str) -> usize;
```

`PageContext` is what the shell's `content.js` extracted; `main_only` says the
text is the page's main content rather than the whole page.

`proxy` is the profile's `network.proxy`, threaded through by the shell. A
machine that only reaches the internet through a proxy would otherwise get a
working browser with a dead sidebar.

**Only `ask_stream` is used.** `ask` — the non-streaming variant — is called
solely by an `#[ignore]`d test. It is kept as a simpler entry point for future
non-UI callers (a summarise-on-open feature, a CLI mode), but today it is
unreachable from a running browser. See
[`_internal/dead-code.md`](../_internal/dead-code.md).

## Configuration

| Setting | Value | Where |
|---|---|---|
| Endpoint | `https://api.anthropic.com/v1/messages` | `API_URL` |
| Model | per profile, default `claude-opus-5-5` | `Question::model`, `DEFAULT_MODEL`, `MODELS` |
| API version | `2023-06-01` | `VERSION` |
| Max tokens | 16,000 (thinking shares it) | `MAX_TOKENS` |
| History | last 20 turns | `MAX_HISTORY_TURNS` |
| Context cap | 8,000 estimated tokens | `MAX_CONTEXT_TOKENS` |
| Connect timeout | 10 s | `CONNECT_TIMEOUT` |
| Read timeout | 60 s | `READ_TIMEOUT` |

The read timeout is deliberately *not* a total request timeout: a long streamed
answer legitimately takes minutes, and a cap on the whole request would truncate
it. It bounds the gap between two reads, so a stalled connection fails instead of
leaving the sidebar spinner turning forever.

The model is the caller's choice per question. The shell passes the
profile's `ai.model`, falling back to `DEFAULT_MODEL`; `MODELS` is the list
the sidebar's picker offers, and `model_name` gives a display name for one.
Nothing checks an id against that list — a model the API rejects fails with
the API's error, shown in the sidebar.

`max_tokens` is 16,000 rather than an answer-sized number because current
models think before they answer and the thinking is counted against the same
cap. Requests send no `thinking` field, so each model runs its default.

## Streaming

`ask_stream` sets `stream: true` and parses server-sent events by hand off
`resp.bytes_stream()`, in two pieces that are both testable on their own:

- **`SseParser`** accumulates **bytes**, splits on `\n`, and yields the payload
  of each complete `data:` line. Buffering bytes rather than characters is the
  load-bearing part: a chunk boundary can land inside a multi-byte UTF-8
  sequence, and decoding each chunk as it arrived turned the split halves into
  replacement characters. Both `data: x` and `data:x` are accepted, and `\r\n`
  line endings are handled.
- **`parse_event`** classifies one payload into `SseEvent`.

| SSE event | Handling |
|---|---|
| `content_block_delta` | `on_chunk(delta.text)` |
| `error` | `bail!` with the API's message |
| `message_stop` | Return `Ok(())` |
| anything else, or non-JSON | Ignored |

Ignoring unknown event types is the right default — the API adds them over time
and ferrox only needs the text.

The `on_chunk` callback is `FnMut(&str)` and is invoked on the tokio worker
thread. The shell's closure does nothing but push onto an unbounded mpsc channel,
which is what keeps this safe: the callback must never touch UI state directly.

## System prompt

Built by `system_prompt()`. With no page it is a bare "helpful browser
assistant" instruction; with page text, the text is embedded and the model is
told the user is reading a page. A page that gave no text — a PDF in the
built-in viewer, an image, a canvas — is named by URL, and the model is told
it cannot see the contents and should say so rather than answer blind.

With a page, the prompt names its title and URL, says whether the text is the
main content only, and wraps the text in `<page>` tags.

The text is cut by `truncate_to_tokens` to `MAX_CONTEXT_TOKENS`. There is no
tokenizer: `estimate_tokens` counts about four ASCII characters a token, two
for two-byte scripts (accented Latin, Greek, Cyrillic) and one for anything
wider, CJK and emoji included. It errs high on purpose — an overestimate cuts a
page slightly early, an underestimate overspends on every question.

The cut lands on the last paragraph break, then sentence end, then space within
the final fifth of the allowance, and always on a character boundary: slicing a
`&str` inside a multi-byte character panics, and any page with an emoji or a
non-Latin script can put one across the limit. When the page was cut, the
prompt says so and how much was left out, and asks the model to say when the
answer may be in the missing part.

## Conversation state

Held by the caller. `Question::history` is the conversation's earlier
`Turn { question, answer }` pairs, sent as alternating `user` / `assistant`
messages before the new question; only the last `MAX_HISTORY_TURNS` go.

History is plain text on purpose. No thinking block is kept or replayed, so
nothing in it is bound to an earlier request: dropping the oldest turns, or a
system prompt that changes because the user moved to another page, leaves the
conversation valid. The shell keeps one conversation per tab and leaves out
turns that failed.

`ask_stream` returns an `Ending`: `Complete`, `MaxTokens` or `Refused`, read
from `message_delta`'s `stop_reason`. A cut-off or declined answer is still
`Ok` — what streamed is worth showing — and `Ending::notice()` is the line the
sidebar appends to say what happened.

## Error handling

`ask`/`ask_stream` return `Err` when the key is missing, the request fails, the
response status is not 2xx (the body is included in the message), or the stream
carries an `error` event. All messages are human-readable and go straight into
the sidebar via `AiStreamEvent::Error`.

## Testing

Twenty-seven offline unit tests, plus one `#[ignore]`d test that hits the real API
(`cargo test -p ferrox-ai -- --ignored`, requires `ANTHROPIC_API_KEY`).

Five cover truncation boundaries and system-prompt construction. The other ten
cover the SSE path, which is the most intricate logic in the crate: complete
events, a line split across chunks, **every** byte boundary of a two-event body
split in two, a cut inside a four-byte emoji, `\r\n`, `data:` with no space,
non-JSON payloads, and both error shapes.
