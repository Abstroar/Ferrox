//! `browser_wait_for`: a job that probes the page until its condition holds.

use crate::netidle::{Holding, NetState};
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

/// Longest a settled page is held for the network, in all.
const WAIT_NET_HOLD: Duration = Duration::from_secs(5);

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
    /// Whether this waits only for the page to settle, and so for its
    /// requests too.
    settled: bool,
    /// When requests first held the wait. Never reset: `WAIT_NET_HOLD` is
    /// for the wait's whole life.
    held_since: Option<Instant>,
    /// Set while the latest answer was a settled page held for its requests.
    held: Option<Held>,
}

struct Held {
    /// What that probe saw.
    seen: String,
    /// The tab's document then: what settled is gone once another loads.
    document: u64,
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

/// What a settled reply says of the requests it did not wait out; empty when
/// there are none.
fn network_note(net: &NetState) -> String {
    let mut out = String::new();
    if let Some(Holding::Open(url)) = net.hold {
        out.push_str(&format!("\nRequests were still going: {url}"));
    }
    if let Some(first) = net.ignored.first() {
        let n = net.ignored.len();
        let (s, were) = if n == 1 { ("", "was") } else { ("s", "were") };
        out.push_str(&format!(
            "\n{n} request{s} open over 5 s {were} ignored: {first}"
        ));
    }
    out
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
            settled: matches!(condition, WaitCondition::Settled { .. }),
            held_since: None,
            held: None,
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
                ProbeResult::Met(seen) => self.met(i, seen),
                ProbeResult::Failed(reason) => {
                    let job = self.waits.swap_remove(i);
                    let _ = job.reply.send(BrowserResponse::Error(reason));
                }
                ProbeResult::NotYet(seen) => {
                    let job = &mut self.waits[i];
                    job.misses += 1;
                    job.last_seen = Some(seen);
                    job.held = None;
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
            // The gaps between a polling page's requests are shorter than the
            // probe interval: probe again as soon as one opens.
            let job = &mut self.waits[i];
            if job.held.is_some()
                && matches!(job.probe, WaitProbe::Due(_))
                && self.tabs[idx].net.state(now).hold.is_none()
            {
                job.probe = WaitProbe::Due(now);
            }
            let job = &self.waits[i];
            match next_wait_action(job.probe, job.deadline, now) {
                WaitAction::Wait => {}
                WaitAction::GiveUp => {
                    let document = self.tabs[idx].documents;
                    let job = self.waits.swap_remove(i);
                    // Settled but for the network is settled: holding must
                    // not turn a success into a failure.
                    if let Some(held) = job.held.as_ref().filter(|h| h.document == document) {
                        let mut seen = held.seen.clone();
                        seen.push_str(&network_note(&self.tabs[idx].net.state(now)));
                        self.finish_wait(job, &seen);
                        continue;
                    }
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

    /// The probe says the condition holds. A settled wait also holds for the
    /// page's requests, for at most `WAIT_NET_HOLD`; any other ends here.
    fn met(&mut self, i: usize, mut seen: String) {
        let now = Instant::now();
        let job = &mut self.waits[i];
        let tab = self.tabs.iter().find(|t| t.tab_id == job.tab_id);
        if let Some(tab) = tab.filter(|_| job.settled) {
            let since = job.held_since.unwrap_or(now);
            let net = tab.net.state(now);
            if net.hold.is_some() && now.duration_since(since) < WAIT_NET_HOLD {
                job.held_since = Some(since);
                job.held = Some(Held {
                    seen,
                    document: tab.documents,
                });
                job.misses += 1;
                job.probe = WaitProbe::Due(now + WAIT_PROBE_INTERVAL);
                return;
            }
            seen.push_str(&network_note(&net));
        }
        let job = self.waits.swap_remove(i);
        self.finish_wait(job, &seen);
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
    use crate::netidle::{LONG_RUNNING, SETTLE};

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

    use crate::netidle::NetEvent;
    use crate::testing::Browser;
    use crate::{LoadOutcome, PageEvent};

    const MET: &str = r#"{"met":true,"observed":"The page has settled."}"#;
    const NOT_YET: &str = r#"{"met":false,"observed":"The page is still changing."}"#;

    /// A browser whose tab the model has used, with a wait under way.
    fn waiting(condition: WaitCondition) -> (Browser, oneshot::Receiver<BrowserResponse>) {
        let mut b = Browser::new(900, 600, |_| {});
        b.state.tab_mut().watch_network();
        let (tx, rx) = oneshot::channel();
        b.state.start_wait(&condition, Duration::from_secs(20), tx);
        b.state.poll_waits();
        (b, rx)
    }

    fn settled() -> (Browser, oneshot::Receiver<BrowserResponse>) {
        waiting(WaitCondition::Settled {
            quiet: Duration::from_millis(500),
        })
    }

    fn answer(b: &mut Browser, probe: &str) {
        let id = b.state.waits[0].id;
        b.state.wait_tx.send((id, probe.to_string())).unwrap();
        b.state.poll_waits();
    }

    fn request(b: &mut Browser, id: &str, url: &str, age: Duration) {
        let event = NetEvent::Sent {
            id: id.into(),
            url: url.into(),
            kind: "Fetch".into(),
        };
        b.state.tab_mut().net.apply(event, Instant::now() - age);
    }

    fn finish(b: &mut Browser, id: &str, ago: Duration) {
        let event = NetEvent::Done { id: id.into() };
        b.state.tab_mut().net.apply(event, Instant::now() - ago);
    }

    fn text(rx: &mut oneshot::Receiver<BrowserResponse>) -> String {
        match rx.try_recv() {
            Ok(BrowserResponse::Text(t)) => t,
            other => panic!("expected a success, got {other:?}"),
        }
    }

    #[test]
    fn a_settled_wait_holds_while_a_request_is_open_and_ends_once_it_is_done() {
        let (mut b, mut rx) = settled();
        request(&mut b, "1", "https://a.example/d?token=s", Duration::ZERO);
        answer(&mut b, MET);
        assert!(rx.try_recv().is_err(), "held");
        let job = &b.state.waits[0];
        assert_eq!(job.misses, 1);
        assert!(
            matches!(job.probe, WaitProbe::Due(_)),
            "the page is probed again"
        );
        finish(&mut b, "1", SETTLE);
        answer(&mut b, MET);
        assert!(text(&mut rx).starts_with("After "), "not `Already so`");
    }

    #[test]
    fn a_request_that_just_ended_holds_a_settled_wait() {
        let (mut b, mut rx) = settled();
        request(&mut b, "1", "https://a.example/", Duration::ZERO);
        finish(&mut b, "1", Duration::ZERO);
        answer(&mut b, MET);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_settled_wait_is_never_held_longer_than_five_seconds_in_all() {
        let (mut b, mut rx) = settled();
        request(&mut b, "1", "https://a.example/d?token=s", Duration::ZERO);
        answer(&mut b, MET);
        // The page changing again does not start the five seconds over.
        answer(&mut b, NOT_YET);
        *b.state.waits[0].held_since.as_mut().unwrap() -= WAIT_NET_HOLD;
        request(
            &mut b,
            "2",
            "https://a.example/next?token=s",
            Duration::ZERO,
        );
        answer(&mut b, MET);
        let reply = text(&mut rx);
        assert!(
            reply.ends_with("Requests were still going: a.example/next"),
            "{reply}"
        );
        assert!(!reply.contains("token"), "{reply}");
    }

    #[test]
    fn a_request_open_over_five_seconds_does_not_hold_and_is_named() {
        let (mut b, mut rx) = settled();
        request(&mut b, "1", "https://a.example/poll", LONG_RUNNING);
        answer(&mut b, MET);
        let reply = text(&mut rx);
        assert!(reply.starts_with("Already so"), "{reply}");
        assert!(
            reply.ends_with("1 request open over 5 s was ignored: a.example/poll"),
            "{reply}"
        );
    }

    #[test]
    fn a_page_that_polls_does_not_hold_a_wait_once_its_request_is_done() {
        let (mut b, mut rx) = settled();
        // A short request every 300 ms: between two, nothing is open.
        request(&mut b, "1", "https://a.example/poll", Duration::ZERO);
        finish(&mut b, "1", SETTLE);
        answer(&mut b, MET);
        text(&mut rx);
    }

    #[test]
    fn a_held_wait_probes_again_as_soon_as_the_requests_allow() {
        let (mut b, mut rx) = settled();
        request(&mut b, "1", "https://a.example/poll", Duration::ZERO);
        answer(&mut b, MET);
        let sent = b.view(0).scripts.borrow().len();
        finish(&mut b, "1", SETTLE);
        // Well within the probe interval.
        b.state.poll_waits();
        assert_eq!(b.view(0).scripts.borrow().len(), sent + 1);
        answer(&mut b, MET);
        text(&mut rx);
    }

    #[test]
    fn a_held_wait_succeeds_at_its_deadline() {
        let (mut b, mut rx) = settled();
        request(&mut b, "1", "https://a.example/d", Duration::ZERO);
        answer(&mut b, MET);
        b.state.waits[0].deadline = Instant::now();
        b.state.poll_waits();
        let reply = text(&mut rx);
        assert!(reply.contains("The page has settled."), "{reply}");
        assert!(
            reply.ends_with("Requests were still going: a.example/d"),
            "{reply}"
        );
    }

    fn page_event(b: &mut Browser, event: PageEvent) {
        let sender = b.view(0).events.borrow().clone().unwrap();
        assert!(sender.send(event).is_ok());
        let state = &mut b.state;
        state.tabs[0].poll(&state.rt, &state.store, None, "", &mut state.storage);
    }

    fn navigation(b: &mut Browser, outcome: LoadOutcome) {
        let url = "https://a.example/next".to_string();
        page_event(b, PageEvent::NavStarted(url.clone()));
        page_event(b, PageEvent::NavFinished { url, outcome });
    }

    #[test]
    fn a_wait_held_on_a_page_that_was_then_replaced_does_not_succeed() {
        let (mut b, mut rx) = settled();
        request(&mut b, "1", "https://a.example/d", Duration::ZERO);
        answer(&mut b, MET);
        navigation(&mut b, LoadOutcome::Loaded);
        b.state.waits[0].deadline = Instant::now();
        b.state.poll_waits();
        assert!(
            matches!(rx.try_recv(), Ok(BrowserResponse::Error(_))),
            "what settled was the old page"
        );
    }

    #[test]
    fn a_navigation_that_leaves_the_page_in_place_does_not_void_a_held_success() {
        for outcome in [
            LoadOutcome::Download,
            LoadOutcome::Aborted,
            LoadOutcome::Superseded,
        ] {
            let (mut b, mut rx) = settled();
            request(&mut b, "1", "https://a.example/d", Duration::ZERO);
            answer(&mut b, MET);
            // A redirect hop starts again before anything ends.
            page_event(&mut b, PageEvent::NavStarted("https://a.example/r".into()));
            navigation(&mut b, outcome);
            b.state.waits[0].deadline = Instant::now();
            b.state.poll_waits();
            text(&mut rx);
        }
    }

    #[test]
    fn a_new_page_does_not_start_the_five_seconds_over() {
        let (mut b, mut rx) = settled();
        request(&mut b, "1", "https://a.example/d", Duration::ZERO);
        answer(&mut b, MET);
        *b.state.waits[0].held_since.as_mut().unwrap() -= WAIT_NET_HOLD;
        navigation(&mut b, LoadOutcome::Loaded);
        request(&mut b, "2", "https://a.example/e", Duration::ZERO);
        answer(&mut b, MET);
        text(&mut rx);
    }

    #[test]
    fn a_wait_whose_page_changed_after_the_hold_fails_at_its_deadline() {
        let (mut b, mut rx) = settled();
        request(&mut b, "1", "https://a.example/d", Duration::ZERO);
        answer(&mut b, MET);
        answer(&mut b, NOT_YET);
        b.state.waits[0].deadline = Instant::now();
        b.state.poll_waits();
        match rx.try_recv() {
            Ok(BrowserResponse::Error(e)) => assert!(e.contains("still changing"), "{e}"),
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    #[test]
    fn waits_for_an_element_or_text_do_not_wait_for_requests() {
        for condition in [
            WaitCondition::Text {
                text: "x".into(),
                visible: true,
            },
            WaitCondition::Element {
                target: ElementTarget::Selector("p".into()),
                visible: true,
            },
        ] {
            let (mut b, mut rx) = waiting(condition);
            request(&mut b, "1", "https://a.example/d", Duration::ZERO);
            request(&mut b, "2", "https://a.example/old", LONG_RUNNING);
            answer(&mut b, MET);
            assert_eq!(text(&mut rx), "Already so: The page has settled.");
        }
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
