//! The audit log: every MCP command this profile ran, what it was given, and
//! how it ended.
//!
//! A command is recorded when the event loop takes it off the bus, before it
//! runs, and finished when its answer goes back — so a command that never
//! finished (the browser closed or crashed mid-way) still shows, and the next
//! start marks it interrupted. Recording sits between the bus and
//! `dispatch_command`: the command's reply channel is swapped for one this
//! module owns, and `poll` forwards each answer once it has been written down.
//! Nothing in `dispatch_command` knows it is being audited, so no command can
//! skip it.
//!
//! Only commands that reach the browser are recorded. A call the MCP layer
//! refuses — unknown tool, bad arguments — never becomes a command and did
//! nothing.

use std::collections::VecDeque;
use std::time::Instant;

use ferrox_api::{BrowserCommand, BrowserResponse};
use ferrox_store::{AuditEntry, AuditOutcome, Store};
use tokio::sync::oneshot;

use crate::StorageHealth;

/// How many recent commands the Activity pane holds.
pub(crate) const RECENT: usize = 200;
/// How many rows a profile keeps; older ones are deleted when it opens.
const KEEP: u32 = 10_000;
/// Longest argument text stored. A long script is cut, and says so.
const MAX_ARGS: usize = 1_000;
/// Longest result or error text stored.
const MAX_DETAIL: usize = 300;

/// A command in flight: where its answer will arrive, and where it goes next.
struct Job {
    /// The store row, or a negative id when there is no store.
    id: i64,
    started: Instant,
    answer: oneshot::Receiver<BrowserResponse>,
    reply: oneshot::Sender<BrowserResponse>,
}

#[derive(Default)]
pub(crate) struct AuditLog {
    jobs: Vec<Job>,
    /// The profile's most recent commands, newest first.
    pub(crate) recent: VecDeque<AuditEntry>,
    /// Ids for entries kept in memory only, when the store is unavailable.
    next_local_id: i64,
}

impl AuditLog {
    /// Open the profile's log: tidy what the last run left and load the most
    /// recent entries.
    pub(crate) fn load(store: Option<&Store>, storage: &mut StorageHealth) -> Self {
        let mut log = Self::default();
        if let Some(store) = store {
            if let Some(n) = storage.check("tidy the activity log", store.tidy_audit(KEEP)) {
                if n > 0 {
                    tracing::warn!("{n} MCP command(s) from the last run never finished");
                }
            }
            if let Some(rows) =
                storage.check("read the activity log", store.recent_audit(RECENT as u32))
            {
                log.recent = rows.into();
            }
        }
        log
    }

    /// Record `cmd` as started, and return the reply channel to hand to
    /// `dispatch_command` in place of `reply`.
    pub(crate) fn start(
        &mut self,
        store: Option<&Store>,
        storage: &mut StorageHealth,
        cmd: &BrowserCommand,
        reply: oneshot::Sender<BrowserResponse>,
    ) -> oneshot::Sender<BrowserResponse> {
        let tool = tool_name(cmd);
        let args = describe_args(cmd);
        let id = store
            .and_then(|s| storage.check("record an MCP command", s.begin_audit(tool, &args)))
            .unwrap_or_else(|| {
                self.next_local_id -= 1;
                self.next_local_id
            });
        self.recent.push_front(AuditEntry {
            id,
            started_at_ms: now_ms(),
            tool: tool.to_string(),
            args,
            outcome: AuditOutcome::Pending,
            detail: None,
            duration_ms: None,
        });
        self.recent.truncate(RECENT);

        let (tx, answer) = oneshot::channel();
        self.jobs.push(Job {
            id,
            started: Instant::now(),
            answer,
            reply,
        });
        tx
    }

    /// Finish every command whose answer has arrived and pass the answer on.
    /// Returns whether any did, so the Activity pane repaints.
    /// Whether a command's answer is still awaited, to be logged.
    pub(crate) fn is_waiting(&self) -> bool {
        !self.jobs.is_empty()
    }

    pub(crate) fn poll(&mut self, store: Option<&Store>, storage: &mut StorageHealth) -> bool {
        let mut changed = false;
        let mut i = 0;
        while i < self.jobs.len() {
            let answer = match self.jobs[i].answer.try_recv() {
                Ok(resp) => Some(resp),
                Err(oneshot::error::TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                // The command dropped its reply without answering. The client
                // sees "browser did not respond"; the log says the same.
                Err(oneshot::error::TryRecvError::Closed) => None,
            };
            let job = self.jobs.swap_remove(i);
            changed = true;
            let (outcome, detail) = match &answer {
                Some(resp) => outcome(resp),
                None => (AuditOutcome::Error, "no response".to_string()),
            };
            let ms = u64::try_from(job.started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if job.id > 0 {
                if let Some(s) = store {
                    storage.check(
                        "record an MCP command",
                        s.finish_audit(job.id, outcome, &detail, ms),
                    );
                }
            }
            if let Some(entry) = self.recent.iter_mut().find(|e| e.id == job.id) {
                entry.outcome = outcome;
                entry.detail = Some(detail);
                entry.duration_ms = Some(i64::try_from(ms).unwrap_or(i64::MAX));
            }
            if let Some(resp) = answer {
                let _ = job.reply.send(resp);
            }
        }
        changed
    }
}

/// The MCP tool a command came from. Exhaustive, so a new command cannot be
/// added without a name; `mcp`'s catalogue test checks each name against the
/// tool that produces it.
pub(crate) fn tool_name(cmd: &BrowserCommand) -> &'static str {
    use BrowserCommand as C;
    match cmd {
        C::Navigate { .. } => "browser_navigate",
        C::GetUrl => "browser_get_url",
        C::GetPageText { .. } => "browser_get_page_text",
        C::GetPageHtml => "browser_get_page_html",
        C::ListTabs => "browser_list_tabs",
        C::NewTab { .. } => "browser_new_tab",
        C::CloseTab { .. } => "browser_close_tab",
        C::SwitchTab { .. } => "browser_switch_tab",
        C::GoBack => "browser_go_back",
        C::GoForward => "browser_go_forward",
        C::Reload => "browser_reload",
        C::ExecuteJs { .. } => "browser_execute_js",
        C::Scroll { .. } => "browser_scroll",
        C::FindText { .. } => "browser_find_text",
        C::GetHistory { .. } => "browser_get_history",
        C::GetBookmarks => "browser_get_bookmarks",
        C::AddBookmark { .. } => "browser_add_bookmark",
        C::Screenshot { .. } | C::ScreenshotElement { .. } => "browser_screenshot",
        C::Snapshot { .. } => "browser_snapshot",
        C::Click { .. } => "browser_click",
        C::Hover { .. } => "browser_hover",
        C::Type { .. } => "browser_type",
        C::Select { .. } => "browser_select",
        C::PressKey { .. } => "browser_press_key",
        C::WaitFor { .. } => "browser_wait_for",
        C::Events { .. } => "browser_events",
        C::Dev(dev) => {
            use ferrox_api::DevCommand as D;
            match dev {
                D::WindowScreenshot => "dev_window_screenshot",
                D::Layout => "dev_chrome_layout",
                D::Elements { .. } => "dev_chrome_elements",
                D::Click { .. } => "dev_chrome_click",
                D::Type { .. } => "dev_chrome_type",
                D::Set { .. } => "dev_set_setting",
                D::Perf => "dev_perf",
            }
        }
    }
}

/// The command's arguments as text: its `Debug` form without the variant
/// name, so every field of every command is recorded without a hand-written
/// list to fall out of date. Empty for a command that takes none.
pub(crate) fn describe_args(cmd: &BrowserCommand) -> String {
    let debug = format!("{cmd:?}");
    let args = debug
        .find([' ', '{', '('])
        .map_or("", |at| debug[at..].trim());
    clip(args, MAX_ARGS)
}

/// How an answer reads in the log: its outcome, and a short line about it.
/// Page content is counted, not copied — the log is a record of what the
/// model did, not a second copy of what it read.
fn outcome(resp: &BrowserResponse) -> (AuditOutcome, String) {
    use BrowserResponse as R;
    let ok = |s: String| (AuditOutcome::Ok, s);
    match resp {
        R::Error(e) => (AuditOutcome::Error, clip(e, MAX_DETAIL)),
        R::Ok => ok("OK".into()),
        R::Url(u) => ok(clip(u, MAX_DETAIL)),
        R::TabId(id) => ok(id.clone()),
        R::Text(t) => ok(format!("{} characters of text", t.chars().count())),
        R::Html(h) => ok(format!("{} characters of HTML", h.chars().count())),
        R::Tabs(t) => ok(format!("{} tab(s)", t.len())),
        R::JsResult(v) => ok(clip(&v.to_string(), MAX_DETAIL)),
        R::History(h) => ok(format!("{} history entries", h.len())),
        R::Bookmarks(b) => ok(format!("{} bookmark(s)", b.len())),
        R::Image(img) => ok(format!(
            "{}×{} {:?}, {} bytes",
            img.width,
            img.height,
            img.format,
            img.bytes.len()
        )),
        R::Snapshot(s) => ok(format!(
            "{} of {} elements on {}",
            s.elements.len(),
            s.total,
            clip(&s.url, 100)
        )),
        R::Action(a) => ok(clip(&a.did, MAX_DETAIL)),
        R::Events(b) => ok(format!("{} event(s), up to {}", b.events.len(), b.next)),
    }
}

/// `s` cut to `max` characters, saying how much was left out.
fn clip(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max).collect();
    format!("{kept}… ({} more characters)", total - max)
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn navigate(url: &str) -> BrowserCommand {
        BrowserCommand::Navigate { url: url.into() }
    }

    #[test]
    fn arguments_are_the_fields_without_the_variant_name() {
        assert_eq!(
            describe_args(&navigate("https://a.test/")),
            r#"{ url: "https://a.test/" }"#
        );
        assert_eq!(describe_args(&BrowserCommand::GetUrl), "");
    }

    #[test]
    fn a_long_script_is_cut_and_says_so() {
        let code = "x".repeat(MAX_ARGS * 2);
        let args = describe_args(&BrowserCommand::ExecuteJs { code });
        assert!(args.chars().count() < MAX_ARGS + 40);
        assert!(args.ends_with("more characters)"), "{args}");
    }

    #[test]
    fn page_content_is_counted_not_copied() {
        let (o, d) = outcome(&BrowserResponse::Text("secret page".into()));
        assert_eq!(o, AuditOutcome::Ok);
        assert_eq!(d, "11 characters of text");
        let (o, d) = outcome(&BrowserResponse::Error("no such tab".into()));
        assert_eq!((o, d.as_str()), (AuditOutcome::Error, "no such tab"));
    }

    #[test]
    fn a_command_is_logged_then_finished_and_its_answer_passed_on() {
        let store = Store::open_in_memory().unwrap();
        let mut storage = StorageHealth::default();
        let mut log = AuditLog::load(Some(&store), &mut storage);
        let (reply, mut client) = oneshot::channel();

        let tx = log.start(
            Some(&store),
            &mut storage,
            &navigate("https://a.test/"),
            reply,
        );
        assert_eq!(log.recent[0].outcome, AuditOutcome::Pending);
        assert_eq!(
            store.recent_audit(1).unwrap()[0].outcome,
            AuditOutcome::Pending
        );
        assert!(
            !log.poll(Some(&store), &mut storage),
            "nothing answered yet"
        );

        tx.send(BrowserResponse::Ok).unwrap();
        assert!(log.poll(Some(&store), &mut storage));
        assert!(matches!(client.try_recv(), Ok(BrowserResponse::Ok)));
        let row = &store.recent_audit(1).unwrap()[0];
        assert_eq!(row.tool, "browser_navigate");
        assert_eq!(row.outcome, AuditOutcome::Ok);
        assert_eq!(log.recent[0].outcome, AuditOutcome::Ok);
        assert!(log.jobs.is_empty());
        assert!(storage.error.is_none());
    }

    #[test]
    fn a_command_that_never_answers_is_logged_as_an_error() {
        let mut storage = StorageHealth::default();
        let mut log = AuditLog::default();
        let (reply, mut client) = oneshot::channel();
        let tx = log.start(None, &mut storage, &BrowserCommand::GetUrl, reply);
        drop(tx);
        assert!(log.poll(None, &mut storage));
        assert_eq!(log.recent[0].outcome, AuditOutcome::Error);
        assert_eq!(log.recent[0].detail.as_deref(), Some("no response"));
        assert!(log.recent[0].id < 0, "kept in memory without a store");
        // The client's reply was dropped too, so it hears "did not respond".
        assert!(client.try_recv().is_err());
    }
}
