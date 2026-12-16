//! The event log: what happened in the browser — tabs opened, closed and
//! switched, loads started and ended, downloads — numbered in order, so a model
//! can learn of it without polling the page.
//!
//! `BrowserState` records events as it notices them (see its `poll`), and the
//! `browser_events` tool reads them: everything after a number the model
//! already saw, filtered by type or tab, waiting up to
//! [`EventQuery::MAX_WAIT`] for one when there is none yet. A waiting read is
//! answered from `poll`, as `browser_navigate` is, never by blocking.
//!
//! The log also publishes an [`EventMark`] — the newest event's number — which
//! the MCP server watches to tell a subscribed client that `browser://events`
//! (or `browser://tabs`) has changed. That is the push half; reading is still
//! a request, because MCP clients do not show a server's notifications to the
//! model, only re-read what changed.
//!
//! Only the last [`KEEP`] events are held. A reader that fell further behind
//! is told how many it missed.

use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferrox_api::{BrowserEvent, BrowserResponse, EventBatch, EventKind, EventMark, EventQuery};
use tokio::sync::oneshot;

/// How many events are held.
pub(crate) const KEEP: usize = 1000;

/// A `browser_events` read with nothing to return yet.
struct Waiter {
    query: EventQuery,
    /// Answer with events numbered after this.
    after: u64,
    deadline: Instant,
    reply: oneshot::Sender<BrowserResponse>,
}

#[derive(Default)]
pub(crate) struct EventLog {
    events: VecDeque<BrowserEvent>,
    latest: u64,
    /// The newest event that changed the tab list.
    tabs: u64,
    waiters: Vec<Waiter>,
}

impl EventLog {
    /// Record an event, numbering it, and return its number.
    pub(crate) fn record(&mut self, tab_id: Option<String>, kind: EventKind) -> u64 {
        self.latest += 1;
        if kind.changes_tabs() {
            self.tabs = self.latest;
        }
        tracing::debug!("event {}: {} {:?}", self.latest, kind.name(), tab_id);
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.events.push_back(BrowserEvent {
            seq: self.latest,
            at_ms,
            tab_id,
            kind,
        });
        while self.events.len() > KEEP {
            self.events.pop_front();
        }
        self.latest
    }

    pub(crate) fn mark(&self) -> EventMark {
        EventMark {
            latest: self.latest,
            tabs: self.tabs,
        }
    }

    /// Answer a read now if it has something to return or will not wait;
    /// otherwise hold it until an event it wants arrives or its wait ends.
    pub(crate) fn start(&mut self, query: EventQuery, reply: oneshot::Sender<BrowserResponse>) {
        let waits = !query.wait.is_zero();
        let after = match query.since {
            Some(since) => since,
            // Waiting with no `since` means "the next thing that happens".
            None if waits => self.latest,
            None => {
                let _ = reply.send(BrowserResponse::Events(self.recent(&query)));
                return;
            }
        };
        let batch = self.after(&query, after);
        if !batch.events.is_empty() || batch.missed > 0 || !waits {
            let _ = reply.send(BrowserResponse::Events(batch));
            return;
        }
        let wait = query.wait.min(EventQuery::MAX_WAIT);
        self.waiters.push(Waiter {
            query,
            after,
            deadline: Instant::now() + wait,
            reply,
        });
    }

    /// Answer the reads that have something now, and those whose time is up —
    /// with nothing, which is an answer, not an error.
    /// Whether a `browser_events` request is waiting for events.
    pub(crate) fn has_waiters(&self) -> bool {
        !self.waiters.is_empty()
    }

    pub(crate) fn poll(&mut self, now: Instant) {
        if self.waiters.is_empty() {
            return;
        }
        let mut waiting = Vec::new();
        for w in std::mem::take(&mut self.waiters) {
            if w.reply.is_closed() {
                continue; // the request was cancelled
            }
            let batch = self.after(&w.query, w.after);
            if !batch.events.is_empty() || now >= w.deadline {
                let _ = w.reply.send(BrowserResponse::Events(batch));
            } else {
                waiting.push(w);
            }
        }
        self.waiters = waiting;
    }

    /// The newest `limit` matching events.
    fn recent(&self, query: &EventQuery) -> EventBatch {
        let mut events: Vec<BrowserEvent> = self
            .events
            .iter()
            .rev()
            .filter(|e| query.matches(e))
            .take(limit(query))
            .cloned()
            .collect();
        events.reverse();
        EventBatch {
            events,
            next: self.latest,
            missed: 0,
        }
    }

    /// Matching events numbered after `after`, oldest first, at most `limit`
    /// of them — the newest, since those say how things stand now.
    fn after(&self, query: &EventQuery, after: u64) -> EventBatch {
        let oldest = self.events.front().map_or(self.latest + 1, |e| e.seq);
        // Numbers after `after` that are no longer held.
        let mut missed = oldest.saturating_sub(after.saturating_add(1));
        let mut events: Vec<BrowserEvent> = self
            .events
            .iter()
            .filter(|e| e.seq > after && query.matches(e))
            .cloned()
            .collect();
        let limit = limit(query);
        if events.len() > limit {
            missed += (events.len() - limit) as u64;
            events.drain(..events.len() - limit);
        }
        EventBatch {
            events,
            next: self.latest,
            missed,
        }
    }
}

fn limit(query: &EventQuery) -> usize {
    match query.limit {
        0 => EventQuery::DEFAULT_LIMIT,
        n => n.min(KEEP),
    }
}

/// `Duration` from an MCP argument in seconds, clamped to the longest wait.
pub(crate) fn wait_from_secs(secs: f64) -> Duration {
    if secs.is_finite() && secs > 0.0 {
        Duration::from_secs_f64(secs.min(EventQuery::MAX_WAIT.as_secs_f64()))
    } else {
        Duration::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(rx: &mut oneshot::Receiver<BrowserResponse>) -> Option<EventBatch> {
        match rx.try_recv() {
            Ok(BrowserResponse::Events(b)) => Some(b),
            Ok(other) => panic!("unexpected answer {other:?}"),
            Err(_) => None,
        }
    }

    fn read(log: &mut EventLog, query: EventQuery) -> oneshot::Receiver<BrowserResponse> {
        let (tx, rx) = oneshot::channel();
        log.start(query, tx);
        rx
    }

    fn seqs(b: &EventBatch) -> Vec<u64> {
        b.events.iter().map(|e| e.seq).collect()
    }

    #[test]
    fn events_are_numbered_and_read_after_a_number() {
        let mut log = EventLog::default();
        log.record(
            Some("tab-0".into()),
            EventKind::TabOpened { url: "a".into() },
        );
        log.record(Some("tab-0".into()), EventKind::TabActivated);
        log.record(None, EventKind::TabClosed);
        let b = batch(&mut read(
            &mut log,
            EventQuery {
                since: Some(1),
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(seqs(&b), [2, 3]);
        assert_eq!((b.next, b.missed), (3, 0));
    }

    #[test]
    fn without_since_a_read_returns_the_most_recent() {
        let mut log = EventLog::default();
        for _ in 0..5 {
            log.record(None, EventKind::TabActivated);
        }
        let b = batch(&mut read(
            &mut log,
            EventQuery {
                limit: 2,
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(seqs(&b), [4, 5]);
    }

    #[test]
    fn a_waiting_read_is_answered_by_the_next_matching_event() {
        let mut log = EventLog::default();
        log.record(Some("tab-0".into()), EventKind::TabActivated);
        let mut rx = read(
            &mut log,
            EventQuery {
                types: vec!["tab_closed".into()],
                wait: Duration::from_secs(10),
                ..Default::default()
            },
        );
        assert!(batch(&mut rx).is_none(), "nothing has happened yet");
        log.record(Some("tab-0".into()), EventKind::TabActivated);
        log.poll(Instant::now());
        assert!(batch(&mut rx).is_none(), "not the type it waits for");
        log.record(Some("tab-0".into()), EventKind::TabClosed);
        log.poll(Instant::now());
        let b = batch(&mut rx).expect("answered");
        assert_eq!(seqs(&b), [3]);
        assert_eq!(b.next, 3);
    }

    #[test]
    fn a_wait_that_runs_out_is_answered_with_nothing() {
        let mut log = EventLog::default();
        let mut rx = read(
            &mut log,
            EventQuery {
                since: Some(0),
                wait: Duration::from_secs(1),
                ..Default::default()
            },
        );
        log.poll(Instant::now());
        assert!(batch(&mut rx).is_none());
        log.poll(Instant::now() + Duration::from_secs(2));
        let b = batch(&mut rx).expect("answered at the deadline");
        assert!(b.events.is_empty());
        assert!(log.waiters.is_empty());
    }

    #[test]
    fn a_reader_that_fell_behind_is_told_what_it_missed() {
        let mut log = EventLog::default();
        for _ in 0..KEEP + 10 {
            log.record(None, EventKind::TabActivated);
        }
        let b = batch(&mut read(
            &mut log,
            EventQuery {
                since: Some(0),
                limit: 5,
                ..Default::default()
            },
        ))
        .unwrap();
        // 10 dropped from the log, and all but 5 of the rest past the limit.
        assert_eq!(b.missed, 10 + (KEEP as u64 - 5));
        assert_eq!(seqs(&b).last(), Some(&(KEEP as u64 + 10)));
    }

    #[test]
    fn the_mark_follows_tab_list_changes_separately() {
        let mut log = EventLog::default();
        log.record(
            Some("tab-0".into()),
            EventKind::TabOpened { url: "a".into() },
        );
        log.record(
            None,
            EventKind::DownloadStarted {
                id: 1,
                url: "u".into(),
                path: "p".into(),
            },
        );
        assert_eq!(log.mark(), EventMark { latest: 2, tabs: 1 });
    }

    #[test]
    fn waits_are_clamped() {
        assert_eq!(wait_from_secs(-1.0), Duration::ZERO);
        assert_eq!(wait_from_secs(f64::NAN), Duration::ZERO);
        assert_eq!(wait_from_secs(999.0), EventQuery::MAX_WAIT);
        assert_eq!(wait_from_secs(1.5), Duration::from_millis(1500));
    }
}
