//! Address-bar input and page URLs.

/// Extract `scheme://host[:port]` from a page URL, for building a
/// `/favicon.ico` request. Returns `None` for non-http(s) schemes.
pub(crate) fn page_origin(url: &str) -> Option<String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let scheme_end = url.find("://")?;
    let after_scheme = &url[scheme_end + 3..];
    let host_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    if host_end == 0 {
        return None;
    }
    Some(format!(
        "{}{}",
        &url[..scheme_end + 3],
        &after_scheme[..host_end]
    ))
}

/// Whether a visit to `url` belongs in history. Blank and inline pages are not
/// places anyone went: every new tab starts at `about:blank`.
pub(crate) fn records_history(url: &str) -> bool {
    !(url.is_empty() || url.starts_with("about:") || url.starts_with("data:"))
}

/// What the address bar does with what was typed: a URL as it is, something
/// shaped like a host with a scheme added, and anything else — a phrase, a
/// single word — searched for with `search_template` (`%s` for the query).
pub(crate) fn address_to_url(raw: &str, search_template: &str) -> String {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    if ["http://", "https://", "file://", "about:", "data:"]
        .iter()
        .any(|s| lower.starts_with(s))
    {
        return raw.to_string();
    }
    if !raw.contains(char::is_whitespace) {
        // The host part: up to the first `/`, `?` or `#`, less any port.
        let host_end = raw.find(['/', '?', '#']).unwrap_or(raw.len());
        let host = &raw[..host_end];
        let name = host.rsplit_once(':').map_or(host, |(name, port)| {
            if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
                name
            } else {
                host
            }
        });
        let is_local = name.eq_ignore_ascii_case("localhost")
            || (name.split('.').count() == 4
                && name
                    .split('.')
                    .all(|p| !p.is_empty() && p.parse::<u8>().is_ok()));
        if is_local {
            return format!("http://{raw}");
        }
        // A dotted name ending in an alphabetic label of two or more:
        // `docs.rs`, `example.co.uk` — not `1.5` or `v2.`.
        let looks_like_host = name.split('.').count() >= 2
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            && name
                .rsplit('.')
                .next()
                .is_some_and(|tld| tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()));
        if looks_like_host {
            return format!("https://{raw}");
        }
    }
    search_template.replace("%s", &encode_query(raw))
}

/// `application/x-www-form-urlencoded`: what a search box sends.
fn encode_query(q: &str) -> String {
    let mut out = String::with_capacity(q.len() * 3);
    for b in q.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Whether two addresses are the same one, however each is written: the host's
/// case, a missing `/` path, `%xx` escapes in the fragment.
pub(crate) fn same_address(a: &str, b: &str) -> bool {
    let parts = |s: &str| {
        let mut url = url::Url::parse(s).ok()?;
        let fragment = url.fragment().map(percent_decoded);
        url.set_fragment(None);
        Some((url, fragment))
    };
    match (parts(a), parts(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

/// `s` with its `%xx` escapes undone.
fn percent_decoded(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        let escaped = (b[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(escaped.unwrap_or(b[i]));
        i += if escaped.is_some() { 3 } else { 1 };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_the_same_however_it_is_written_but_not_on_another_page() {
        for (a, b) in [
            ("http://LOCALHOST:8/p#h", "http://localhost:8/p#h"),
            ("http://127.0.0.1:8#h", "http://127.0.0.1:8/#h"),
            (
                "https://a.example/#a b é",
                "https://a.example/#a%20b%20%C3%A9",
            ),
        ] {
            assert!(same_address(a, b), "{a} {b}");
        }
        for (a, b) in [
            ("https://a.example/x#h", "https://a.example/y#h"),
            ("https://a.example/#h", "https://a.example/#i"),
            ("https://a.example/", "https://a.example/#"),
            ("https://a.example/?q=1#h", "https://a.example/?q=2#h"),
        ] {
            assert!(!same_address(a, b), "{a} {b}");
        }
    }

    #[test]
    fn blank_and_inline_pages_are_not_history() {
        assert!(!records_history("about:blank"));
        assert!(!records_history("data:text/html,<p>hi</p>"));
        assert!(!records_history(""));
        assert!(records_history("https://example.com/"));
        assert!(records_history("file:///C:/notes.html"));
    }

    const DDG: &str = "https://duckduckgo.com/?q=%s";

    fn addr(raw: &str) -> String {
        address_to_url(raw, DDG)
    }

    #[test]
    fn full_urls_pass_through() {
        assert_eq!(addr("https://example.com"), "https://example.com");
        assert_eq!(
            addr("http://example.com/a?b=c#d"),
            "http://example.com/a?b=c#d"
        );
        assert_eq!(addr("file:///C:/tmp/a.html"), "file:///C:/tmp/a.html");
        assert_eq!(addr("about:blank"), "about:blank");
        assert_eq!(addr("  https://x.test/  "), "https://x.test/");
    }

    #[test]
    fn host_shaped_input_gets_a_scheme() {
        assert_eq!(addr("example.com"), "https://example.com");
        assert_eq!(addr("docs.rs/serde"), "https://docs.rs/serde");
        assert_eq!(addr("example.co.uk:8443/x"), "https://example.co.uk:8443/x");
        assert_eq!(addr("localhost:3000/app"), "http://localhost:3000/app");
        assert_eq!(addr("192.168.1.10"), "http://192.168.1.10");
    }

    #[test]
    fn anything_else_is_searched_for() {
        assert_eq!(
            addr("rust ownership rules"),
            "https://duckduckgo.com/?q=rust+ownership+rules"
        );
        assert_eq!(addr("tokio"), "https://duckduckgo.com/?q=tokio");
        assert_eq!(addr("1.5"), "https://duckduckgo.com/?q=1.5");
        assert_eq!(
            addr("c++ & rust?"),
            "https://duckduckgo.com/?q=c%2B%2B+%26+rust%3F"
        );
        assert_eq!(addr("café"), "https://duckduckgo.com/?q=caf%C3%A9");
        assert_eq!(
            address_to_url("serde", "https://www.google.com/search?q=%s"),
            "https://www.google.com/search?q=serde"
        );
    }

    #[test]
    fn page_origin_strips_path_query_and_fragment() {
        assert_eq!(
            page_origin("https://example.com/a/b?c=d#e").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            page_origin("http://example.com").as_deref(),
            Some("http://example.com")
        );
    }

    #[test]
    fn page_origin_keeps_the_port() {
        assert_eq!(
            page_origin("http://localhost:8080/x").as_deref(),
            Some("http://localhost:8080")
        );
    }

    #[test]
    fn page_origin_rejects_non_http_schemes() {
        assert_eq!(page_origin("about:blank"), None);
        assert_eq!(page_origin("file:///C:/tmp/a.html"), None);
        assert_eq!(page_origin(""), None);
    }

    #[test]
    fn page_origin_rejects_a_url_with_no_host() {
        assert_eq!(page_origin("https:///nohost"), None);
    }
}
