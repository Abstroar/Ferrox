//! Which sites a model may use in this profile: `[mcp] allow_sites` and
//! `deny_sites`.
//!
//! A site is a host name, and names its subdomains too: `github.com` covers
//! `gist.github.com`. Checked in `BrowserState::dispatch_audited`, before a
//! command runs:
//!
//! - `browser_navigate` and `browser_new_tab` by where they would go;
//! - every tool that reads or acts on the page by the site the active tab is
//!   on — so a page that redirected, or a tab the user opened, is covered.
//!
//! With `allow_sites` set, only `http`/`https` pages on those sites are open
//! to the model, plus `about:blank`; a `file:` or `data:` page is not. Tab
//! lists, history and events still name other sites' URLs: this limits what
//! the model can do and read on a site, not what it can learn exists.

/// The profile's site rules, ready to check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SitePolicy {
    allow: Option<Vec<String>>,
    deny: Vec<String>,
    /// Sites where changing the page asks the user first
    /// (`[mcp] confirm_sites`).
    confirm: Vec<String>,
}

impl SitePolicy {
    /// Read the rules, or say which entry is not a site.
    pub(crate) fn from_config(cfg: &ferrox_config::McpConfig) -> Result<Self, String> {
        let read = |list: &[String]| -> Result<Vec<String>, String> {
            list.iter()
                .map(|raw| {
                    site_name(raw).ok_or_else(|| {
                        format!(
                            "config.toml [mcp] names {raw:?} as a site, which is not a host name"
                        )
                    })
                })
                .collect()
        };
        Ok(Self {
            allow: cfg.allow_sites.as_deref().map(read).transpose()?,
            deny: read(&cfg.deny_sites)?,
            confirm: read(&cfg.confirm_sites)?,
        })
    }

    /// The `confirm_sites` rule covering the page at `url`, if any: the model
    /// changing that page asks the user first.
    pub(crate) fn asks_on(&self, url: &str) -> Option<&str> {
        let host = url_host(url.trim())?;
        self.confirm
            .iter()
            .find(|s| covers(s, &host))
            .map(String::as_str)
    }

    /// Whether any rule is set.
    pub(crate) fn restricts(&self) -> bool {
        self.allow.is_some() || !self.deny.is_empty()
    }

    /// Whether the model may use the page at `url`, and if not, why.
    pub(crate) fn check(&self, url: &str) -> Result<(), String> {
        let url = url.trim();
        if url.is_empty() || url == "about:blank" || url.starts_with("ferrox://") {
            return Ok(());
        }
        let Some(host) = url_host(url) else {
            return match &self.allow {
                Some(_) => Err(format!(
                    "{} is not a web page on a site this profile lets the model use \
                     ([mcp] allow_sites)",
                    clip(url)
                )),
                None => Ok(()),
            };
        };
        if let Some(rule) = self.deny.iter().find(|s| covers(s, &host)) {
            return Err(format!(
                "{host} is closed to the model in this profile ([mcp] deny_sites has {rule})"
            ));
        }
        match &self.allow {
            Some(allow) if !allow.iter().any(|s| covers(s, &host)) => Err(format!(
                "{host} is not among the sites this profile lets the model use \
                 ([mcp] allow_sites: {})",
                if allow.is_empty() {
                    "none".to_string()
                } else {
                    allow.join(", ")
                }
            )),
            _ => Ok(()),
        }
    }
}

/// Refuse a `javascript:` URL as a place to go. Loading one runs its script
/// in the page that is showing, so a navigation would do what
/// `browser_execute_js` does without its checks — `[mcp] deny`, `confirm`, or
/// the site rules for the page it runs on. Checked before anything else, for
/// every profile.
pub(crate) fn refuse_script_url(url: &str) -> Result<(), String> {
    // The URL parser drops leading spaces and control characters, and tabs
    // and newlines anywhere, so `java\nscript:` is `javascript:` to it.
    let scheme: String = url
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
        .take(11)
        .collect::<String>()
        .to_ascii_lowercase();
    if scheme.starts_with("javascript:") {
        return Err(
            "a javascript: URL runs a script in the current page; use browser_execute_js \
             for that"
                .to_string(),
        );
    }
    Ok(())
}

/// Whether the rule `site` covers `host`: the same name, or a subdomain of it.
fn covers(site: &str, host: &str) -> bool {
    host == site
        || host
            .strip_suffix(site)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// A config entry as a bare host name. Forgiving of what people paste — a
/// scheme, a path, a port, a leading `*.` — but not of anything else.
fn site_name(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    let s = s.split_once("://").map_or(s.as_str(), |(_, rest)| rest);
    let s = s.split(['/', '?', '#']).next().unwrap_or_default();
    let s = s.strip_prefix("*.").unwrap_or(s);
    let s = strip_port(s);
    let s = s.trim_end_matches('.');
    let ok = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '[' | ']'));
    ok.then(|| s.to_string())
}

/// The host of an `http`/`https` URL, lowercased, without user, port or
/// trailing dot. A URL with no scheme is read as `https://`, as the address
/// bar would.
pub(crate) fn url_host(url: &str) -> Option<String> {
    let lower = url.trim().to_ascii_lowercase();
    let rest = match lower.split_once("://") {
        Some(("http" | "https", rest)) => rest,
        Some(_) => return None,
        // `about:`, `data:`, `mailto:`… have a scheme and no `//`; a
        // `host:port` has digits after its colon.
        None => match lower.split_once(':') {
            Some((scheme, after))
                if scheme.chars().all(|c| c.is_ascii_alphabetic())
                    && !after.starts_with(|c: char| c.is_ascii_digit()) =>
            {
                return None
            }
            _ => lower.as_str(),
        },
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = strip_port(host).trim_end_matches('.');
    (!host.is_empty()).then(|| host.to_string())
}

fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        // IPv6: `[::1]:8080`
        return host
            .split_once(']')
            .map_or(host, |(h, _)| &host[..h.len() + 1]);
    }
    host.split_once(':').map_or(host, |(h, _)| h)
}

fn clip(s: &str) -> String {
    if s.chars().count() > 60 {
        s.chars().take(60).collect::<String>() + "…"
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(allow: Option<&[&str]>, deny: &[&str]) -> SitePolicy {
        SitePolicy::from_config(&ferrox_config::McpConfig {
            allow_sites: allow.map(|a| a.iter().map(|s| s.to_string()).collect()),
            deny_sites: deny.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn a_confirm_site_covers_its_subdomains_and_nothing_else() {
        let p = SitePolicy::from_config(&ferrox_config::McpConfig {
            confirm_sites: vec!["bank.example".into()],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(p.asks_on("https://bank.example/pay"), Some("bank.example"));
        assert_eq!(p.asks_on("https://www.bank.example/"), Some("bank.example"));
        assert_eq!(p.asks_on("https://notbank.example/"), None);
        assert_eq!(p.asks_on("about:blank"), None);
        assert!(!p.restricts(), "asking is not restricting");
        let bad = SitePolicy::from_config(&ferrox_config::McpConfig {
            confirm_sites: vec!["a bank".into()],
            ..Default::default()
        });
        assert!(bad.unwrap_err().contains("a bank"));
    }

    #[test]
    fn no_rules_allow_everything() {
        let p = policy(None, &[]);
        assert!(!p.restricts());
        assert!(p.check("https://anything.test/").is_ok());
        assert!(p.check("file:///C:/secret.txt").is_ok());
    }

    #[test]
    fn a_site_covers_its_subdomains_but_not_lookalikes() {
        let p = policy(Some(&["github.com"]), &[]);
        assert!(p.check("https://github.com/").is_ok());
        assert!(p.check("https://gist.GitHub.com:443/x").is_ok());
        assert!(p.check("https://user@github.com./").is_ok());
        let err = p.check("https://evilgithub.com/").unwrap_err();
        assert!(
            err.contains("evilgithub.com") && err.contains("github.com"),
            "{err}"
        );
        assert!(p.check("https://github.com.evil.test/").is_err());
    }

    #[test]
    fn an_allow_list_closes_non_web_pages_but_not_blank_or_browser_pages() {
        let p = policy(Some(&["example.com"]), &[]);
        assert!(p.check("file:///C:/secret.txt").is_err());
        assert!(p.check("data:text/html,hi").is_err());
        assert!(p.check("about:blank").is_ok());
        assert!(p.check("ferrox://history").is_ok());
        assert!(p.check("").is_ok());
        assert!(
            p.check("example.com/page").is_ok(),
            "no scheme is read as https"
        );
    }

    #[test]
    fn deny_wins_over_allow() {
        let p = policy(Some(&["example.com"]), &["admin.example.com"]);
        assert!(p.check("https://www.example.com/").is_ok());
        let err = p.check("https://admin.example.com/").unwrap_err();
        assert!(err.contains("deny_sites"), "{err}");
        let only_deny = policy(None, &["bank.test"]);
        assert!(only_deny.check("http://bank.test/").is_err());
        assert!(only_deny.check("http://other.test/").is_ok());
    }

    #[test]
    fn config_entries_are_read_forgivingly_but_nonsense_is_an_error() {
        assert_eq!(
            site_name("https://GitHub.com/login"),
            Some("github.com".into())
        );
        assert_eq!(site_name("*.example.com"), Some("example.com".into()));
        assert_eq!(site_name("localhost:8080"), Some("localhost".into()));
        assert_eq!(site_name("[::1]:3000"), Some("[::1]".into()));
        assert_eq!(site_name(""), None);
        assert_eq!(site_name("not a site"), None);
        let bad = SitePolicy::from_config(&ferrox_config::McpConfig {
            deny_sites: vec!["bank site".into()],
            ..Default::default()
        });
        assert!(bad.unwrap_err().contains("bank site"));
    }

    #[test]
    fn script_urls_are_refused_however_they_are_spelt() {
        for url in [
            "javascript:alert(1)",
            "  JavaScript:alert(1)",
            "java\nscript:alert(1)",
            "\u{1}javascript:void 0",
            "jav\tascript:x",
        ] {
            assert!(refuse_script_url(url).is_err(), "{url:?}");
        }
        assert!(refuse_script_url("https://example.com/javascript:").is_ok());
        assert!(refuse_script_url("about:blank").is_ok());
    }

    #[test]
    fn hosts_come_out_of_urls() {
        assert_eq!(
            url_host("http://localhost:8765/x"),
            Some("localhost".into())
        );
        assert_eq!(url_host("https://[::1]:8080/"), Some("[::1]".into()));
        assert_eq!(url_host("about:blank"), None);
        assert_eq!(url_host("ftp://example.com/"), None);
        assert_eq!(url_host("javascript:alert(1)"), None);
        assert_eq!(url_host("mailto:a@b.com"), None);
        assert_eq!(url_host("localhost:8080/x"), Some("localhost".into()));
    }
}
