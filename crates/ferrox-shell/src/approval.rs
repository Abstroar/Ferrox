//! Asking the user before a model runs a consequential tool.
//!
//! The profile's `[mcp] confirm` names the tools that ask —
//! `browser_execute_js` by default. When one arrives, `dispatch_audited` puts
//! it here instead of running it, and a bar above the status bar shows what is
//! asked and on which site, with **Allow**, **Allow for this session** and
//! **Deny**. The MCP request is held meanwhile, like any other slow command;
//! the bar takes its height from the page, as the downloads shelf does,
//! because egui cannot draw over a WebView.
//!
//! An approval is for the tab and site that were showing when it was asked.
//! If the user switched tabs, or the tab went to another site, before
//! answering, the command is refused rather than run somewhere the user did
//! not see. A request nobody answers within [`APPROVAL_WAIT`] is refused too.
//!
//! "Allow for this session" lasts until the browser closes, for that tool
//! only, and also lets through the requests for it already waiting.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use ferrox_api::{BrowserCommand, BrowserResponse};
use tokio::sync::oneshot;

/// How long a request waits for an answer before it is refused. Long enough
/// to notice the bar and read it; short enough that the MCP client, which is
/// holding the request open, has not given up first.
pub(crate) const APPROVAL_WAIT: Duration = Duration::from_secs(60);

/// A command waiting for the user.
pub(crate) struct Pending {
    pub(crate) cmd: BrowserCommand,
    pub(crate) reply: oneshot::Sender<BrowserResponse>,
    pub(crate) tool: &'static str,
    /// What it will do, in words, with its arguments.
    pub(crate) summary: String,
    /// Where: the active tab's id and site when it was asked.
    pub(crate) tab_id: String,
    pub(crate) site: String,
    pub(crate) deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Once,
    Session,
    Deny,
}

#[derive(Default)]
pub(crate) struct Approvals {
    queue: VecDeque<Pending>,
    /// Tools the user allowed for the rest of this session.
    allowed: HashSet<&'static str>,
}

impl Approvals {
    /// Whether `tool` must be asked about, given the profile asks for it.
    pub(crate) fn must_ask(&self, tool: &str) -> bool {
        !self.allowed.contains(tool)
    }

    pub(crate) fn ask(&mut self, pending: Pending) {
        tracing::info!(
            "asking the user before {} on {}",
            pending.tool,
            pending.site
        );
        self.queue.push_back(pending);
    }

    /// The request the bar shows: the oldest.
    pub(crate) fn front(&self) -> Option<&Pending> {
        self.queue.front()
    }

    pub(crate) fn len(&self) -> usize {
        self.queue.len()
    }

    /// Apply the user's answer to the oldest request. Returns the commands to
    /// run now: that one if allowed, and with `Session`, every other waiting
    /// request for the same tool. A denial is answered here.
    pub(crate) fn decide(&mut self, decision: Decision) -> Vec<Pending> {
        let Some(first) = self.queue.pop_front() else {
            return Vec::new();
        };
        match decision {
            Decision::Deny => {
                tracing::info!("the user denied {}", first.tool);
                let _ = first.reply.send(BrowserResponse::Error(format!(
                    "the user denied {} on {}",
                    first.tool, first.site
                )));
                Vec::new()
            }
            Decision::Once => vec![first],
            Decision::Session => {
                self.allowed.insert(first.tool);
                let tool = first.tool;
                let (same, rest) = std::mem::take(&mut self.queue)
                    .into_iter()
                    .partition::<Vec<_>, _>(|p| p.tool == tool);
                self.queue = rest.into();
                std::iter::once(first).chain(same).collect()
            }
        }
    }

    /// Refuse requests nobody answered in time, and drop ones whose client
    /// gave up. Whether anything changed.
    pub(crate) fn expire(&mut self, now: Instant) -> bool {
        let before = self.queue.len();
        let mut kept = VecDeque::new();
        for p in std::mem::take(&mut self.queue) {
            if p.reply.is_closed() {
                continue;
            }
            if now >= p.deadline {
                tracing::info!("nobody answered the request for {}", p.tool);
                let _ = p.reply.send(BrowserResponse::Error(format!(
                    "{} needs the user's approval in the browser window, and nobody \
                     answered within {} s",
                    p.tool,
                    APPROVAL_WAIT.as_secs()
                )));
                continue;
            }
            kept.push_back(p);
        }
        self.queue = kept;
        self.queue.len() != before
    }
}

/// What a request asks, for the bar: the tool in words, then its arguments.
pub(crate) fn summarise(cmd: &BrowserCommand, tool: &str) -> String {
    use BrowserCommand as C;
    let what = match cmd {
        C::ExecuteJs { code } => {
            return format!("run JavaScript: {}", one_line(code, 160));
        }
        C::Navigate { url } => return format!("open {}", one_line(url, 160)),
        C::Click { .. } => "click",
        C::Type { text, .. } => {
            return format!("type \"{}\" ({})", one_line(text, 80), args(cmd));
        }
        C::Select { .. } => "choose an option",
        C::PressKey { .. } => "press a key",
        C::CloseTab { .. } => "close a tab",
        C::AddBookmark { .. } => "add a bookmark",
        C::GetPageHtml | C::GetPageText { .. } => "read the page",
        C::Screenshot { .. } | C::ScreenshotElement { .. } => "take a screenshot",
        C::GetHistory { .. } => "read your history",
        _ => "",
    };
    let what = if what.is_empty() {
        format!("use {tool}")
    } else {
        what.to_string()
    };
    let args = args(cmd);
    if args.is_empty() {
        what
    } else {
        format!("{what}: {args}")
    }
}

fn args(cmd: &BrowserCommand) -> String {
    one_line(&crate::audit::describe_args(cmd), 160)
}

/// `s` on one line, cut to `max` characters.
fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        flat.chars().take(max).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(
        tool: &'static str,
        deadline: Instant,
    ) -> (Pending, oneshot::Receiver<BrowserResponse>) {
        let (reply, rx) = oneshot::channel();
        (
            Pending {
                cmd: BrowserCommand::GetUrl,
                reply,
                tool,
                summary: String::new(),
                tab_id: "tab-0".into(),
                site: "example.com".into(),
                deadline,
            },
            rx,
        )
    }

    fn later() -> Instant {
        Instant::now() + APPROVAL_WAIT
    }

    #[test]
    fn a_denial_is_answered_with_an_error_and_runs_nothing() {
        let mut a = Approvals::default();
        let (p, mut rx) = pending("browser_execute_js", later());
        a.ask(p);
        assert!(a.decide(Decision::Deny).is_empty());
        match rx.try_recv() {
            Ok(BrowserResponse::Error(e)) => assert!(e.contains("denied"), "{e}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(a.front().is_none());
    }

    #[test]
    fn allowing_once_runs_one_and_still_asks_next_time() {
        let mut a = Approvals::default();
        let (p, _rx) = pending("browser_execute_js", later());
        a.ask(p);
        assert_eq!(a.decide(Decision::Once).len(), 1);
        assert!(a.must_ask("browser_execute_js"));
    }

    #[test]
    fn allowing_for_the_session_releases_that_tool_only() {
        let mut a = Approvals::default();
        let mut rxs = Vec::new();
        for tool in ["browser_execute_js", "browser_click", "browser_execute_js"] {
            let (p, rx) = pending(tool, later());
            a.ask(p);
            rxs.push(rx);
        }
        let run = a.decide(Decision::Session);
        assert_eq!(run.len(), 2);
        assert!(run.iter().all(|p| p.tool == "browser_execute_js"));
        assert!(!a.must_ask("browser_execute_js"));
        assert!(a.must_ask("browser_click"));
        assert_eq!(a.front().map(|p| p.tool), Some("browser_click"));
    }

    #[test]
    fn an_unanswered_request_is_refused_at_its_deadline() {
        let mut a = Approvals::default();
        let (p, mut rx) = pending("browser_execute_js", Instant::now());
        a.ask(p);
        assert!(a.expire(Instant::now() + Duration::from_millis(1)));
        assert_eq!(a.len(), 0);
        match rx.try_recv() {
            Ok(BrowserResponse::Error(e)) => assert!(e.contains("nobody answered"), "{e}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_request_whose_client_left_is_dropped() {
        let mut a = Approvals::default();
        let (p, rx) = pending("browser_execute_js", later());
        a.ask(p);
        drop(rx);
        assert!(a.expire(Instant::now()));
        assert!(a.front().is_none());
    }

    #[test]
    fn a_summary_says_what_and_flattens_code() {
        let js = BrowserCommand::ExecuteJs {
            code: "document\n   .title".into(),
        };
        assert_eq!(
            summarise(&js, "browser_execute_js"),
            "run JavaScript: document .title"
        );
        let long = BrowserCommand::ExecuteJs {
            code: "x".repeat(500),
        };
        assert!(summarise(&long, "browser_execute_js").ends_with('…'));
        assert_eq!(
            summarise(&BrowserCommand::Reload, "browser_reload"),
            "use browser_reload"
        );
    }
}
