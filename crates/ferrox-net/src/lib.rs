//! ferrox-net — HTTP client for requests the browser makes *itself*
//!
//! This is **not** the page-loading path. wry/WebView2 fetches every page,
//! subresource, and cookie on its own; ferrox-net exists for the requests the
//! chrome makes outside the WebView — today that is favicon fetching, and in
//! future any REST call the shell needs (feed polling, update checks).
//!
//! TLS uses the OS certificate store via `native-tls`, so ferrox trusts exactly
//! the CAs the rest of the machine does.
//!
//! Everything here is async. The caller drives the tokio runtime.

use anyhow::Result;
pub use bytes::Bytes;
use mime::Mime;
use std::str::FromStr;
use url::Url;

pub use reqwest::StatusCode;

// ── Response type ────────────────────────────────────────────────────────────

/// The content type of a fetched resource, so callers know how to handle it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentKind {
    Html,
    Pdf,
    PlainText,
    Image(String), // e.g. "image/png"
    Other(String), // raw mime string
}

impl ContentKind {
    fn from_mime(mime: &Mime) -> Self {
        match (mime.type_().as_str(), mime.subtype().as_str()) {
            ("text", "html")              => Self::Html,
            ("application", "pdf")        => Self::Pdf,
            ("text", "plain")             => Self::PlainText,
            ("image", sub)                => Self::Image(sub.to_string()),
            _                             => Self::Other(mime.to_string()),
        }
    }
}

/// A fully-fetched HTTP response.
#[derive(Debug)]
pub struct FetchResponse {
    pub url:           Url,
    pub status:        StatusCode,
    pub kind:          ContentKind,
    pub body:          Bytes,
    /// Value of the `ETag` response header, if present.
    pub etag:          Option<String>,
    /// Value of the `Last-Modified` response header, if present.
    pub last_modified: Option<String>,
    /// `Cache-Control: max-age=<seconds>` value, if present.
    pub max_age:       Option<u32>,
    /// Value of the `Content-Disposition` header, if present.
    pub content_disposition: Option<String>,
}

impl FetchResponse {
    /// Convenience: return body as UTF-8 string. Lossy — never panics.
    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }
}

// ── Client ───────────────────────────────────────────────────────────────────

/// Thin wrapper around reqwest::Client.
/// Build once, reuse across fetches — it manages a connection pool internally.
pub struct NetClient {
    inner: reqwest::Client,
}

impl NetClient {
    pub fn new() -> Result<Self> {
        let inner = reqwest::Client::builder()
            .use_native_tls()              // use OS certificate store — trusts same CAs as the system
            .gzip(true)
            .brotli(true)
            .user_agent("ferrox/0.1")
            .build()?;

        Ok(Self { inner })
    }

    /// Fetch a URL and return a typed response.
    ///
    /// # Errors
    /// Returns an error if:
    ///   - The URL is invalid
    ///   - The network request fails
    ///   - The response body cannot be read
    pub async fn fetch(&self, raw_url: &str) -> Result<FetchResponse> {
        self.fetch_conditional(raw_url, None, None).await
    }

    /// Conditional GET — sends `If-None-Match` / `If-Modified-Since` headers
    /// when validators are provided.
    ///
    /// Returns `None` for the body (status 304) when the cached copy is still fresh.
    /// In that case `FetchResponse::status` is `304 Not Modified` and `body` is empty.
    pub async fn fetch_conditional(
        &self,
        raw_url:       &str,
        etag:          Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FetchResponse> {
        // Handle file:// URLs by reading from disk
        if raw_url.starts_with("file://") {
            return self.fetch_file(raw_url).await;
        }

        let url = Url::parse(raw_url)?;
        tracing::debug!("GET {}", url);

        let mut req = self.inner.get(url.as_str());
        if let Some(e) = etag {
            req = req.header(reqwest::header::IF_NONE_MATCH, e);
        }
        if let Some(lm) = last_modified {
            req = req.header(reqwest::header::IF_MODIFIED_SINCE, lm);
        }

        let resp = req.send().await?;
        let status = resp.status();

        let etag_out = resp.headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let last_modified_out = resp.headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let max_age = resp.headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_max_age);

        let content_disposition = resp.headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        // Parse content-type header, defaulting to octet-stream if absent
        let kind = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| Mime::from_str(s).ok())
            .map(|m| ContentKind::from_mime(&m))
            .unwrap_or(ContentKind::Other("application/octet-stream".into()));

        let body = resp.bytes().await?;
        tracing::debug!("  {} {} bytes, {:?}", status, body.len(), kind);

        Ok(FetchResponse { url, status, kind, body, etag: etag_out, last_modified: last_modified_out, max_age, content_disposition })
    }

    /// Read a local file via a `file://` URL.
    async fn fetch_file(&self, raw_url: &str) -> Result<FetchResponse> {
        let url   = Url::parse(raw_url)?;
        let path  = url.to_file_path()
            .map_err(|_| anyhow::anyhow!("invalid file:// path: {raw_url}"))?;

        tracing::debug!("READ file {}", path.display());

        let bytes = tokio::fs::read(&path).await
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;

        // Guess content-type from extension
        let ext  = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
        let kind = match ext.as_str() {
            "pdf"              => ContentKind::Pdf,
            "html" | "htm"     => ContentKind::Html,
            "txt"              => ContentKind::PlainText,
            "png"              => ContentKind::Image("png".into()),
            "jpg" | "jpeg"     => ContentKind::Image("jpeg".into()),
            "webp"             => ContentKind::Image("webp".into()),
            "gif"              => ContentKind::Image("gif".into()),
            _                  => ContentKind::Other("application/octet-stream".into()),
        };

        Ok(FetchResponse {
            url,
            status:        StatusCode::OK,
            kind,
            body:          bytes::Bytes::from(bytes),
            etag:          None,
            last_modified: None,
            max_age:       None,
            content_disposition: None,
        })
    }
}

impl Default for NetClient {
    fn default() -> Self {
        Self::new().expect("failed to build NetClient")
    }
}

/// Extract `max-age=<seconds>` from a Cache-Control header value.
fn parse_max_age(header: &str) -> Option<u32> {
    for directive in header.split(',') {
        let d = directive.trim();
        if let Some(rest) = d.strip_prefix("max-age=") {
            return rest.trim().parse().ok();
        }
    }
    None
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // This test hits the real network — run with `cargo test -- --ignored`
    // to keep CI fast.
    #[tokio::test]
    #[ignore]
    async fn fetch_example_html() {
        let client = NetClient::new().unwrap();
        let resp = client.fetch("https://example.com").await.unwrap();
        assert_eq!(resp.kind, ContentKind::Html);
        assert!(resp.body.len() > 100);
    }
}
