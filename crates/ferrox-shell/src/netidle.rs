//! Which requests a page still has open, so a settled wait can hold for them.
//!
//! Pure: no browser, and time is passed in. The events are the DevTools
//! protocol's `Network.*`, which `engine.rs` passes on for tabs the model
//! uses.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// A request open this long no longer holds a wait: long polls and streams
/// never end, and some ordinary requests never report an end.
pub(crate) const LONG_RUNNING: Duration = Duration::from_secs(5);

/// How long after a request ends a wait still holds, so the page can act on
/// what came back.
pub(crate) const SETTLE: Duration = Duration::from_millis(150);

/// Most requests kept; beyond it the oldest is forgotten.
const CAP: usize = 256;

/// Longest URL a reply shows, in characters.
const URL_SHOWN: usize = 60;

/// CDP resource types that never hold a wait. `Document` is covered by the
/// probe's `readyState`, and a cross-site frame's never reports an end.
const IGNORED_KINDS: [&str; 7] = [
    "Document",
    "EventSource",
    "WebSocket",
    "Ping",
    "Media",
    "Prefetch",
    "CSPViolationReport",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NetEvent {
    Sent {
        id: String,
        url: String,
        kind: String,
    },
    /// Finished or failed.
    Done { id: String },
}

/// Why a wait should hold.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Holding<'a> {
    /// A request is open; the newest one's address.
    Open(&'a str),
    /// A request ended moments ago.
    JustEnded,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct NetState<'a> {
    pub hold: Option<Holding<'a>>,
    /// Open too long to hold for, oldest first.
    pub ignored: Vec<&'a str>,
}

#[derive(Debug, Default)]
pub(crate) struct NetTracker {
    watching: bool,
    /// By request id: when it started, and its address, already shortened.
    open: HashMap<String, (Instant, String)>,
    /// When a counted request last ended.
    ended: Option<Instant>,
    /// Requests that were open when the latest navigation began.
    old: Vec<String>,
}

impl NetTracker {
    /// Start tracking. `true` if it was not already, so the engine must be
    /// told to report requests.
    pub(crate) fn watch(&mut self) -> bool {
        !std::mem::replace(&mut self.watching, true)
    }

    /// Stop tracking and forget what was open. `true` if it was tracking.
    pub(crate) fn unwatch(&mut self) -> bool {
        self.open.clear();
        self.old.clear();
        self.ended = None;
        std::mem::replace(&mut self.watching, false)
    }

    /// A navigation began; what is open now belongs to the page being left.
    pub(crate) fn leaving(&mut self) {
        self.old = self.open.keys().cloned().collect();
    }

    /// A new document replaced the page: forget what the old one asked for.
    /// A move to another site ends those requests without reporting it. Not
    /// done as the navigation begins, which may yet leave the page in place
    /// (a download, an empty response).
    pub(crate) fn left(&mut self) {
        for id in self.old.drain(..) {
            self.open.remove(&id);
        }
    }

    pub(crate) fn apply(&mut self, event: NetEvent, now: Instant) {
        // Events already on their way when tracking stopped.
        if !self.watching {
            return;
        }
        match event {
            NetEvent::Sent { id, url, kind } => {
                if IGNORED_KINDS.contains(&kind.as_str()) || inline(&url) {
                    return;
                }
                let url = short_url(&url);
                // A redirect sends the same id again and keeps its start.
                if let Some((_, old)) = self.open.get_mut(&id) {
                    *old = url;
                    return;
                }
                if self.open.len() >= CAP {
                    let oldest = self.open.iter().min_by_key(|(_, (at, _))| *at);
                    if let Some(oldest) = oldest.map(|(id, _)| id.clone()) {
                        self.open.remove(&oldest);
                    }
                }
                self.open.insert(id, (now, url));
            }
            NetEvent::Done { id } => {
                // An unknown id was ignored, or began before tracking did.
                if self.open.remove(&id).is_some() {
                    self.ended = Some(now);
                }
            }
        }
    }

    pub(crate) fn state(&self, now: Instant) -> NetState<'_> {
        let mut requests: Vec<&(Instant, String)> = self.open.values().collect();
        requests.sort();
        let young = |at: Instant| now.saturating_duration_since(at) < LONG_RUNNING;
        let hold = match requests.iter().rev().find(|(at, _)| young(*at)) {
            Some((_, url)) => Some(Holding::Open(url)),
            None => self
                .ended
                .filter(|at| now.saturating_duration_since(*at) < SETTLE)
                .map(|_| Holding::JustEnded),
        };
        let ignored = requests
            .iter()
            .filter(|(at, _)| !young(*at))
            .map(|(_, url)| url.as_str())
            .collect();
        NetState { hold, ignored }
    }
}

/// Carried in the address itself: nothing is fetched.
fn inline(url: &str) -> bool {
    let scheme = url.split(':').next().unwrap_or_default();
    scheme.eq_ignore_ascii_case("data") || scheme.eq_ignore_ascii_case("blob")
}

/// Host and path only: a query string, a fragment or a user name may hold a
/// secret, and the reply goes to the model and the audit log.
fn short_url(url: &str) -> String {
    let url = url.split(['?', '#']).next().unwrap_or_default();
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit('@').next().unwrap_or_default();
    let mut out = format!("{host}{path}");
    if out.chars().count() > URL_SHOWN {
        out = out.chars().take(URL_SHOWN - 1).collect();
        out.push('…');
    }
    out
}

/// One DevTools `Network` event, from its name and JSON parameters. `None` for
/// anything else, or anything without what is needed.
pub(crate) fn parse_cdp(method: &str, json: &str) -> Option<NetEvent> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let id = v["requestId"].as_str()?.to_string();
    match method {
        "Network.requestWillBeSent" => Some(NetEvent::Sent {
            id,
            url: v["request"]["url"].as_str()?.to_string(),
            kind: v["type"].as_str().unwrap_or("Other").to_string(),
        }),
        "Network.loadingFinished" | "Network.loadingFailed" => Some(NetEvent::Done { id }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watching() -> (NetTracker, Instant) {
        let mut t = NetTracker::default();
        t.watch();
        (t, Instant::now())
    }

    fn sent(id: &str, url: &str, kind: &str) -> NetEvent {
        NetEvent::Sent {
            id: id.into(),
            url: url.into(),
            kind: kind.into(),
        }
    }

    fn done(id: &str) -> NetEvent {
        NetEvent::Done { id: id.into() }
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn an_open_request_holds_until_it_is_five_seconds_old_and_is_then_named() {
        let (mut t, now) = watching();
        t.apply(sent("1", "https://a.example/d", "Fetch"), now);
        let young = t.state(now + LONG_RUNNING - MS);
        assert_eq!(young.hold, Some(Holding::Open("a.example/d")));
        assert!(young.ignored.is_empty());
        let old = t.state(now + LONG_RUNNING);
        assert_eq!(old.hold, None);
        assert_eq!(old.ignored, ["a.example/d"]);
    }

    #[test]
    fn a_request_that_ended_holds_for_150_ms_and_no_longer() {
        let (mut t, now) = watching();
        t.apply(sent("1", "https://a.example/", "XHR"), now);
        t.apply(done("1"), now + MS);
        assert_eq!(t.state(now + SETTLE).hold, Some(Holding::JustEnded));
        assert_eq!(t.state(now + MS + SETTLE).hold, None);
    }

    #[test]
    fn documents_streams_beacons_media_and_inline_urls_never_hold() {
        let (mut t, now) = watching();
        for (i, kind) in IGNORED_KINDS.iter().enumerate() {
            t.apply(sent(&i.to_string(), "https://a.example/", kind), now);
        }
        t.apply(sent("d", "data:text/plain,hi", "Fetch"), now);
        t.apply(sent("b", "blob:https://a.example/1", "Image"), now);
        assert_eq!(t.state(now), NetState::default());
        for (i, kind) in [
            "Stylesheet",
            "Script",
            "Image",
            "Font",
            "Preflight",
            "Other",
        ]
        .iter()
        .enumerate()
        {
            let (mut t, now) = watching();
            t.apply(sent(&i.to_string(), "https://a.example/", kind), now);
            assert!(t.state(now).hold.is_some(), "{kind}");
        }
    }

    #[test]
    fn the_end_of_a_request_never_seen_changes_nothing() {
        let (mut t, now) = watching();
        t.apply(done("9"), now);
        assert_eq!(t.state(now), NetState::default());
    }

    #[test]
    fn a_redirect_keeps_the_start_time_of_the_request_it_continues() {
        let (mut t, now) = watching();
        t.apply(sent("1", "https://a.example/old", "Fetch"), now);
        t.apply(sent("1", "https://a.example/new", "Fetch"), now + MS * 4000);
        assert_eq!(t.state(now + LONG_RUNNING).ignored, ["a.example/new"]);
    }

    #[test]
    fn no_more_than_256_requests_are_kept_and_the_oldest_is_dropped() {
        let (mut t, now) = watching();
        for i in 0..=CAP {
            let url = format!("https://a.example/{i}");
            t.apply(sent(&i.to_string(), &url, "Image"), now + MS * i as u32);
        }
        assert_eq!(t.open.len(), CAP);
        assert!(!t.open.contains_key("0"));
    }

    #[test]
    fn nothing_is_tracked_before_watching_or_kept_after_unwatching() {
        let mut t = NetTracker::default();
        let now = Instant::now();
        t.apply(sent("1", "https://a.example/", "Fetch"), now);
        assert_eq!(t.state(now), NetState::default());
        assert!(t.watch(), "the first time");
        assert!(!t.watch(), "already watching");
        t.apply(sent("1", "https://a.example/", "Fetch"), now);
        assert!(t.unwatch());
        assert!(!t.unwatch());
        assert_eq!(t.state(now), NetState::default());
        assert!(t.watch(), "watching again after unwatching");
    }

    #[test]
    fn a_new_document_forgets_the_old_pages_requests_and_keeps_its_own() {
        let (mut t, now) = watching();
        t.apply(sent("old", "https://a.example/old", "Fetch"), now);
        t.leaving();
        t.apply(sent("new", "https://b.example/new", "Script"), now);
        assert_eq!(t.open.len(), 2, "nothing is forgotten until it commits");
        t.left();
        assert_eq!(t.state(now).hold, Some(Holding::Open("b.example/new")));
        assert_eq!(t.open.len(), 1);
    }

    #[test]
    fn a_shown_address_has_no_query_fragment_or_user_and_is_short() {
        assert_eq!(
            short_url("https://u:pw@a.example:8/p/q?token=s#frag"),
            "a.example:8/p/q"
        );
        assert_eq!(short_url("http://a.example?token=s"), "a.example");
        let long = short_url(&format!("https://a.example/{}", "x".repeat(200)));
        assert_eq!(long.chars().count(), URL_SHOWN);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn devtools_events_are_read_and_junk_is_ignored() {
        assert_eq!(
            parse_cdp(
                "Network.requestWillBeSent",
                r#"{"requestId":"1","type":"Fetch","request":{"url":"https://a.example/"}}"#
            ),
            Some(sent("1", "https://a.example/", "Fetch"))
        );
        for method in ["Network.loadingFinished", "Network.loadingFailed"] {
            assert_eq!(parse_cdp(method, r#"{"requestId":"1"}"#), Some(done("1")));
        }
        for junk in ["", "null", "[]", "{", r#"{"requestId":7}"#, r#"{"x":1}"#] {
            assert_eq!(parse_cdp("Network.loadingFinished", junk), None, "{junk}");
        }
        assert_eq!(
            parse_cdp("Network.requestWillBeSent", r#"{"requestId":"1"}"#),
            None
        );
        assert_eq!(parse_cdp("Page.other", r#"{"requestId":"1"}"#), None);
    }
}
