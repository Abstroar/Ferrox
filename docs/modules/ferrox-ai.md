# ferrox-ai

**Anthropic Messages API client for the AI sidebar.**

459 lines, ~230 of them tests. Depends on `reqwest` and `tokio-stream`; it does
*not* depend on `ferrox-net`, despite what the old architecture notes claimed —
it builds its own `reqwest::Client`, with the same `native-tls` stack, so the
binary links one TLS implementation and trusts the OS certificate store.

## API

```rust
pub struct AiClient { /* … */ }

impl AiClient {
    pub fn new(api_key: impl Into<String>, proxy: Option<&str>) -> Result<Self>;
    pub fn from_env(proxy: Option<&str>) -> Result<Self>;   // reads ANTHROPIC_API_KEY

    pub async fn ask(&self, page_context: &str, question: &str) -> Result<String>;

    pub async fn ask_stream(
        &self,
        page_context: &str,
        question:     &str,
        on_chunk:     impl FnMut(&str),
    ) -> Result<()>;
}
```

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
| Model | `claude-sonnet-4-5` | `MODEL` |
| API version | `2023-06-01` | `VERSION` |
| Max tokens | 1024 | per request |
| Context cap | 8000 bytes | `MAX_CONTEXT_BYTES` |
| Connect timeout | 10 s | `CONNECT_TIMEOUT` |
| Read timeout | 60 s | `READ_TIMEOUT` |

The read timeout is deliberately *not* a total request timeout: a long streamed
answer legitimately takes minutes, and a cap on the whole request would truncate
it. It bounds the gap between two reads, so a stalled connection fails instead of
leaving the sidebar spinner turning forever.

The model is **hardcoded**. Per-profile model selection is a long-standing
roadmap item; `ProfileConfig` has no field for it today.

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

Fifteen offline unit tests, plus one `#[ignore]`d test that hits the real API
(`cargo test -p ferrox-ai -- --ignored`, requires `ANTHROPIC_API_KEY`).

Five cover truncation boundaries and system-prompt construction. The other ten
cover the SSE path, which is the most intricate logic in the crate: complete
events, a line split across chunks, **every** byte boundary of a two-event body
split in two, a cut inside a four-byte emoji, `\r\n`, `data:` with no space,
non-JSON payloads, and both error shapes.
