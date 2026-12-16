//! `browser_wait_for`: a job that probes the page until its condition holds.

use crate::*;

// `browser_wait_for` cannot be one script: WebView2 does not await a promise,
// and a navigation — often the very thing being waited for — kills a running
// script without calling back. So a wait is a job that sends a short probe
// (`wait.js`) every `WAIT_PROBE_INTERVAL` until the probe says the condition
// holds or the deadline passes. Like the full-page capture, it is advanced from
// `poll()`; unlike it, any number can run at once, since a probe only reads.

/// The body of `browser_wait_for`'s probe.
pub(crate) const WAIT_JS: &str = include_str!("wait.js");

/// Gap between one probe's answer and the next probe.
const WAIT_PROBE_INTERVAL: Duration = Duration::from_millis(100);

/// A probe unanswered after this long is presumed lost — it was running when
/// the page navigated, and WebView2 never calls back for it — and another is
/// sent in its place.
const WAIT_PROBE_LOST: Duration = Duration::from_secs(2);

/// The probe for `condition`, its arguments a JSON literal like every page script's.
fn wait_script(condition: &WaitCondition) -> String {
    let args = match condition {
        WaitCondition::Element { target, visible } => {
            let mut args = serde_json::json!({ "kind": "element", "visible": visible });
            match target {
                ElementTarget::Ref(r) => args["ref"] = r.as_str().into(),
                ElementTarget::Selector(s) => args["selector"] = s.as_str().into(),
            }
            args
        }
        WaitCondition::Text { text, visible } => {
            serde_json::json!({ "kind": "text", "text": text, "visible": visible })
        }
        WaitCondition::Settled { quiet } => {
            serde_json::json!({ "kind": "settled", "quiet": quiet.as_millis() as u64 })
        }
    };
    page_script("args", &args.to_string(), WAIT_JS)
}

/// One `browser_wait_for` in progress.
pub(crate) struct WaitJob {
    pub(crate) id: u64,
    /// By id, not index: a tab closed mid-wait must end the wait, not move it
    /// onto whichever tab slid into the index.
    pub(crate) tab_id: String,
    pub(crate) script: String,
    pub(crate) reply: oneshot::Sender<BrowserResponse>,
    pub(crate) started: Instant,
    pub(crate) deadline: Instant,
    /// Where the tab was when the wait began, so the reply can say if it moved.
    start_url: String,
    probe: WaitProbe,
    /// Probes answered "not yet". Zero when the condition is met means it
    /// already held when the wait was asked for.
    pub(crate) misses: u32,
    /// What the latest probe saw — the substance of a timeout's reply.
    last_seen: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitProbe {
    /// The next probe may go at this time.
    Due(Instant),
    /// A probe went at this time and has not answered.
    InFlight(Instant),
}

#[derive(Debug, PartialEq, Eq)]
enum WaitAction {
    Wait,
    Probe,
    GiveUp,
}

/// What `poll()` should do with a wait. Pure, so the timing can be tested.
fn next_wait_action(probe: WaitProbe, deadline: Instant, now: Instant) -> WaitAction {
    if now >= deadline {
        return WaitAction::GiveUp;
    }
    match probe {
        WaitProbe::Due(at) if now >= at => WaitAction::Probe,
        WaitProbe::InFlight(sent) if now.duration_since(sent) >= WAIT_PROBE_LOST => {
            WaitAction::Probe
        }
        _ => WaitAction::Wait,
    }
}

/// One probe's answer.
#[derive(Debug, PartialEq, Eq)]
enum ProbeResult {
    Met(String),
    NotYet(String),
    /// The condition can never hold — an invalid selector, a removed ref.
    Failed(String),
}

fn parse_wait_probe(raw: &str) -> ProbeResult {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    if let Some(e) = v["error"].as_str() {
        return ProbeResult::Failed(e.to_string());
    }
    match (v["met"].as_bool(), v["observed"].as_str()) {
        (Some(true), Some(o)) => ProbeResult::Met(o.to_string()),
        (Some(false), Some(o)) => ProbeResult::NotYet(o.to_string()),
        // `null` is what a probe caught by a navigation returns. The next probe
        // runs on the new document, so this is "not yet", not a failure.
        _ => ProbeResult::NotYet(
            "The page did not answer — it may have been navigating.".to_string(),
        ),
    }
}

/// The reply to a wait that succeeded.
fn wait_met_message(
    seen: &str,
    elapsed: Duration,
    already: bool,
    moved_to: Option<&str>,
) -> String {
    let mut out = if already {
        format!("Already so: {seen}")
    } else {
        format!("After {:.1} s: {seen}", elapsed.as_secs_f64())
    };
    if let Some(url) = moved_to {
        out.push_str(&format!(
            "\nThe tab navigated during the wait and is now at {url}"
        ));
    }
    out
}

/// The reply to a wait that ran out of time.
fn wait_timeout_message(timeout: Duration, last_seen: Option<&str>) -> String {
    format!(
        "Gave up after {:.1} s. {} Take a browser_snapshot or browser_screenshot to see \
         what the page shows instead.",
        timeout.as_secs_f64(),
        last_seen.unwrap_or("The page never answered — it may still be loading."),
    )
}

impl BrowserState {
    /// Begin waiting for `condition` in the active tab. The first probe goes
    /// on the next `poll()`.
    pub(crate) fn start_wait(
        &mut self,
        condition: &WaitCondition,
        timeout: Duration,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        let now = Instant::now();
        let tab = self.tab();
        let job = WaitJob {
            id: self.next_wait_id,
            tab_id: tab.tab_id.clone(),
            script: wait_script(condition),
            reply: tx,
            started: now,
            deadline: now + timeout,
            start_url: tab.live_url(),
            probe: WaitProbe::Due(now),
            misses: 0,
            last_seen: None,
        };
        self.next_wait_id += 1;
        self.waits.push(job);
    }

    /// Route in probe answers, then send whatever probes are due and end
    /// whatever waits are out of time.
    pub(crate) fn poll_waits(&mut self) {
        while let Ok((id, raw)) = self.wait_rx.try_recv() {
            let Some(i) = self.waits.iter().position(|j| j.id == id) else {
                continue; // a late probe for a wait that already ended
            };
            match parse_wait_probe(&raw) {
                ProbeResult::Met(seen) => {
                    let job = self.waits.swap_remove(i);
                    self.finish_wait(job, &seen);
                }
                ProbeResult::Failed(reason) => {
                    let job = self.waits.swap_remove(i);
                    let _ = job.reply.send(BrowserResponse::Error(reason));
                }
                ProbeResult::NotYet(seen) => {
                    let job = &mut self.waits[i];
                    job.misses += 1;
                    job.last_seen = Some(seen);
                    job.probe = WaitProbe::Due(Instant::now() + WAIT_PROBE_INTERVAL);
                }
            }
        }

        let now = Instant::now();
        let mut i = 0;
        while i < self.waits.len() {
            let Some(idx) = self.tab_index(&self.waits[i].tab_id) else {
                let job = self.waits.swap_remove(i);
                let _ = job.reply.send(BrowserResponse::Error(
                    "The tab was closed during the wait.".to_string(),
                ));
                continue;
            };
            let job = &self.waits[i];
            match next_wait_action(job.probe, job.deadline, now) {
                WaitAction::Wait => {}
                WaitAction::GiveUp => {
                    let job = self.waits.swap_remove(i);
                    let message = wait_timeout_message(
                        job.deadline.duration_since(job.started),
                        job.last_seen.as_deref(),
                    );
                    let _ = job.reply.send(BrowserResponse::Error(message));
                    continue;
                }
                WaitAction::Probe => {
                    let (id, tx) = (job.id, self.wait_tx.clone());
                    let sent = self.tabs[idx].view.run_script_with_result(
                        &job.script,
                        Box::new(move |raw| {
                            let _ = tx.send((id, raw));
                        }),
                    );
                    if let Err(e) = sent {
                        let job = self.waits.swap_remove(i);
                        let _ = job.reply.send(BrowserResponse::Error(e));
                        continue;
                    }
                    self.waits[i].probe = WaitProbe::InFlight(now);
                }
            }
            i += 1;
        }
    }

    fn finish_wait(&self, job: WaitJob, seen: &str) {
        let now_url = self
            .tab_index(&job.tab_id)
            .map(|idx| self.tabs[idx].live_url());
        let moved_to = now_url.as_deref().filter(|u| *u != job.start_url);
        let message = wait_met_message(seen, job.started.elapsed(), job.misses == 0, moved_to);
        let _ = job.reply.send(BrowserResponse::Text(message));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_probe_carries_its_condition_as_json() {
        let arg_of = |js: String| -> serde_json::Value {
            let arg = js
                .rsplit_once("\n})(")
                .and_then(|(_, a)| a.strip_suffix(')'))
                .expect("the script ends in a call")
                .to_string();
            serde_json::from_str(&arg).expect("the argument is JSON")
        };
        let text = "\"); alert(1); //";
        assert_eq!(
            arg_of(wait_script(&WaitCondition::Text {
                text: text.into(),
                visible: true
            })),
            serde_json::json!({ "kind": "text", "text": text, "visible": true }),
        );
        assert_eq!(
            arg_of(wait_script(&WaitCondition::Element {
                target: ElementTarget::Selector(".done".into()),
                visible: false,
            })),
            serde_json::json!({ "kind": "element", "selector": ".done", "visible": false }),
        );
        assert_eq!(
            arg_of(wait_script(&WaitCondition::Settled {
                quiet: Duration::from_millis(750)
            })),
            serde_json::json!({ "kind": "settled", "quiet": 750 }),
        );
    }

    #[test]
    fn a_wait_probes_when_due_and_gives_up_at_its_deadline() {
        let now = Instant::now();
        let later = now + Duration::from_secs(5);
        assert_eq!(
            next_wait_action(WaitProbe::Due(now), later, now),
            WaitAction::Probe
        );
        assert_eq!(
            next_wait_action(WaitProbe::Due(now + WAIT_PROBE_INTERVAL), later, now),
            WaitAction::Wait,
        );
        // One probe at a time: an answer is still coming.
        assert_eq!(
            next_wait_action(WaitProbe::InFlight(now), later, now),
            WaitAction::Wait
        );
        // Unless it has been gone so long that a navigation must have eaten it.
        assert_eq!(
            next_wait_action(WaitProbe::InFlight(now - WAIT_PROBE_LOST), later, now),
            WaitAction::Probe,
        );
        // The deadline beats everything, a probe in flight included.
        assert_eq!(
            next_wait_action(WaitProbe::Due(now), now, now),
            WaitAction::GiveUp
        );
        assert_eq!(
            next_wait_action(WaitProbe::InFlight(now), now, now),
            WaitAction::GiveUp
        );
    }

    #[test]
    fn a_probe_answer_is_met_not_yet_or_failed() {
        assert_eq!(
            parse_wait_probe(r#"{"met":true,"observed":"\"Done\" is on the page."}"#),
            ProbeResult::Met("\"Done\" is on the page.".into())
        );
        assert_eq!(
            parse_wait_probe(r#"{"met":false,"observed":"Nothing matches."}"#),
            ProbeResult::NotYet("Nothing matches.".into())
        );
        assert_eq!(
            parse_wait_probe(r#"{"error":"Not a valid CSS selector."}"#),
            ProbeResult::Failed("Not a valid CSS selector.".into())
        );
        // A probe cut off by a navigation answers null: keep waiting.
        assert!(matches!(parse_wait_probe("null"), ProbeResult::NotYet(_)));
    }

    #[test]
    fn wait_replies_say_how_long_and_where_the_tab_went() {
        assert_eq!(
            wait_met_message(
                "[e3] button \"Next\" is visible.",
                Duration::from_millis(1240),
                false,
                None
            ),
            "After 1.2 s: [e3] button \"Next\" is visible.",
        );
        assert_eq!(
            wait_met_message(
                "\"Done\" is on the page.",
                Duration::ZERO,
                true,
                Some("https://e.com/ok")
            ),
            "Already so: \"Done\" is on the page.\n\
             The tab navigated during the wait and is now at https://e.com/ok",
        );
        let t = wait_timeout_message(
            Duration::from_secs(10),
            Some("Nothing on the page matches \".x\"."),
        );
        assert!(
            t.starts_with("Gave up after 10.0 s. Nothing on the page matches"),
            "{t}"
        );
        assert!(wait_timeout_message(Duration::from_secs(2), None).contains("never answered"));
    }
}
