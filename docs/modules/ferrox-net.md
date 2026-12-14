# ferrox-net

**HTTP client for requests the browser makes itself.**

319 lines. A leaf crate wrapping `reqwest`.

## What it is not

It is **not the page-loading path**. WebView2 fetches every page, subresource,
stylesheet, and script, with its own cookie jar, cache, and TLS stack. ferrox-net
never sees any of that.

This is the single most common misreading of the crate — it looks like a browser
network layer and it is not one. It survives from the era when ferrox fetched and
rendered pages itself.

## What it is used for

Exactly one thing today: **favicons**. On `NavFinished`, the shell derives the
page's origin, and if it differs from the last one fetched for that tab, spawns a
task that gets `{origin}/favicon.ico`, decodes it with `image`, and sends RGBA
pixels back over a channel (`ferrox-shell/src/lib.rs`, `TabState::poll`).

The origin check means one fetch per site, not one per navigation.

## API

```rust
let client = NetClient::new()?;                     // default options
let client = NetClient::with_options(&NetOptions {  // or explicit ones
    proxy: Some("http://proxy.corp:8080".into()),
    ..Default::default()
})?;
let resp = client.fetch("https://example.com").await?;

resp.url                  // url::Url
resp.status               // reqwest::StatusCode
resp.kind                 // ContentKind
resp.body                 // Bytes
resp.text()               // Cow<str>, lossy UTF-8
resp.etag / .last_modified / .max_age / .content_disposition
```

`ContentKind` is `Html | Pdf | PlainText | Image(String) | Other(String)`,
derived from the `Content-Type` header.

Client configuration: OS certificate store via `native-tls`, gzip and brotli, and
a `ferrox/0.1` user agent. `ferrox-ai` builds its own client but uses the same
TLS stack, so one binary links one.

`NetOptions` carries the tunables:

| Field | Default | |
|---|---|---|
| `proxy` | `None` | From the profile's `network.proxy`; applied to http and https. A blank string is ignored, an unparseable one is an error. |
| `timeout` | 15 s | Whole request, headers and body. |
| `connect_timeout` | 5 s | TCP + TLS handshake. |

Both timeouts matter: with none configured, a favicon fetch from an unresponsive
host held a task until the OS-level default expired.

## Unused surface

Most of this crate is unreferenced:

| Item | Status |
|---|---|
| `fetch()` | **Used** — favicons |
| `fetch_conditional(url, etag, last_modified)` | Only called by `fetch()` with `None, None` |
| `fetch_file()` — `file://` reads | Unreachable; WebView2 handles `file://` |
| `ContentKind` variants | Constructed, never matched on by any caller |
| `etag`, `last_modified`, `max_age`, `content_disposition` | Populated, never read |
| `NetClient::default()` | Never called — and it `expect()`s, so it can panic |

The conditional-GET machinery pairs with `ferrox-store`'s dead `http_cache`
table: together they are two halves of an HTTP caching layer that was never
finished and is no longer needed. See
[`_internal/dead-code.md`](../_internal/dead-code.md).

## Testing

Five offline tests: the default options, client construction with a valid, blank,
and unparseable proxy, and `parse_max_age`. One further test is `#[ignore]`d
because it hits the real network (`cargo test -p ferrox-net -- --ignored`).

`fetch_file` could be tested against a temp file, and is not.
