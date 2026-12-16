//! Screenshots that take more than one callback: the full page, and one element.

use crate::*;

// `browser_screenshot` with a ref or selector: measure the element (scrolling
// it into view if need be), let the page paint if it scrolled, capture the
// viewport, crop. Two callbacks and a wait between them, so a job advanced from
// `poll()` like the full-page capture — but many may run, since none of them
// resizes anything.

/// The body of the element-capture measuring script.
pub(crate) const ELEMENT_JS: &str = include_str!("element.js");

/// Measure, paint and capture, together. Each is quick; this only catches a
/// callback that never comes.
const ELEMENT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

fn element_capture_script(target: &ElementTarget) -> String {
    let args = match target {
        ElementTarget::Ref(r) => serde_json::json!({ "ref": r }),
        ElementTarget::Selector(s) => serde_json::json!({ "selector": s }),
    };
    page_script("args", &args.to_string(), ELEMENT_JS)
}

/// What the measuring script found.
#[derive(Debug, PartialEq)]
pub(crate) struct ElementMeasure {
    /// The element as a snapshot names it: `[e8] button "Pay now"`.
    pub(crate) subject: String,
    pub(crate) notes: Vec<String>,
    bbox: capture::ElementBox,
    /// It was scrolled into view, so the page needs a moment to paint.
    pub(crate) scrolled: bool,
}

fn parse_element_measure(raw: &str) -> Result<ElementMeasure, String> {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    if let Some(e) = v["error"].as_str() {
        return Err(e.to_string());
    }
    let num = |k: &str| v[k].as_f64();
    let (Some(x), Some(y), Some(width), Some(height), Some(viewport_width)) = (
        num("x"),
        num("y"),
        num("width"),
        num("height"),
        num("viewport_width"),
    ) else {
        return Err(format!(
            "the page did not report where the element is; it answered: {}",
            raw.chars().take(200).collect::<String>(),
        ));
    };
    let element: ferrox_api::SnapshotElement = serde_json::from_value(v["element"].clone())
        .map_err(|e| format!("the page described the element unreadably ({e})"))?;
    Ok(ElementMeasure {
        subject: element.render(),
        notes: v["notes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| n.as_str().map(String::from))
            .collect(),
        bbox: capture::ElementBox {
            x,
            y,
            width,
            height,
            viewport_width,
        },
        scrolled: v["scrolled"].as_bool().unwrap_or(false),
    })
}

pub(crate) struct ElementShotJob {
    pub(crate) id: u64,
    pub(crate) tab_id: String,
    pub(crate) options: CaptureOptions,
    pub(crate) reply: oneshot::Sender<BrowserResponse>,
    pub(crate) issued_at: Instant,
    pub(crate) stage: ElementShotStage,
}

pub(crate) enum ElementShotStage {
    /// Waiting on `element.js`.
    Measuring,
    /// Scrolled; letting the page paint until `until`.
    Painting {
        until: Instant,
        measure: ElementMeasure,
    },
    /// The capture is running.
    Capturing { measure: ElementMeasure },
}

pub(crate) enum ElementShotEvent {
    Measured(String),
    Captured(Result<Vec<u8>, String>),
}

/// Everything, request to answer: a backstop for a callback that never comes.
const FULL_PAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// Breathing room after an element capture scrolls its element into view:
/// the compositor has not drawn the newly exposed part of the page yet.
const PAINT_GRACE: Duration = Duration::from_millis(150);

/// The document's height and width, in one round trip.
///
/// `documentElement` and `body` disagree depending on the page's doctype and
/// CSS, so both heights are asked and the larger believed. The width is the
/// layout viewport's, without its scrollbar: what the page lays out into.
const MEASURE_JS: &str = "(function(){var d=document.documentElement,b=document.body;\
return [Math.max(d?d.scrollHeight:0,b?b.scrollHeight:0),d?d.clientWidth:window.innerWidth];})()";

/// A full-page capture in progress. One at a time, which keeps the event
/// plumbing simple; a second is refused and can ask again.
pub(crate) struct FullPageJob {
    pub(crate) id: u64,
    /// Which tab, by id rather than index - a tab closed mid-capture must be
    /// noticed, and an index would silently become a different tab.
    pub(crate) tab_id: String,
    pub(crate) options: CaptureOptions,
    pub(crate) reply: oneshot::Sender<BrowserResponse>,
    /// What the finished image will claim to cover. Provisional until the
    /// measurement comes back and `capture::full_page_target` rules on it.
    pub(crate) scope: CaptureScope,
    pub(crate) stage: FullPageStage,
    /// Whether the capture reaches beyond the viewport, which needs the
    /// scrollbar put back afterwards. A page that fits is captured as the
    /// viewport: the same picture, faster.
    pub(crate) beyond: bool,
    pub(crate) issued_at: Instant,
}

pub(crate) enum FullPageStage {
    /// Waiting on `MEASURE_JS`.
    Measuring,
    /// The capture is running.
    Capturing,
}

/// Stage results, delivered from WebView2 callbacks on the main thread. Tagged
/// with the job id they belong to, so an answer that arrives after its job
/// ended is discarded instead of advancing whatever job came next.
pub(crate) enum FullPageEvent {
    Measured(String),
    Captured(Result<Vec<u8>, String>),
}

/// Whether a job has run out of time.
fn full_page_expired(job: &FullPageJob, now: Instant) -> bool {
    now.duration_since(job.issued_at) >= FULL_PAGE_TIMEOUT
}

/// Read a CSS-pixel length out of a JS result.
///
/// WebView2 returns script results JSON-encoded, and lengths come back
/// fractional often enough to matter - a document is routinely 4096.5 px tall.
/// Rounded up rather than truncated, because a capture one pixel short of the
/// document leaves a sliver off the bottom, which is the exact thing full-page
/// capture exists to prevent.
fn parse_js_length(raw: &str) -> Option<u32> {
    let n: f64 = serde_json::from_str(raw).ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Some(n.ceil().min(f64::from(u32::MAX)) as u32)
}

/// Read a pair of lengths: `MEASURE_JS`'s `[height, width]`.
///
/// A page that fails to produce the pair at all - `about:blank` before a
/// document exists, a script blocked by CSP - yields `None`, which the caller
/// turns into an error rather than a capture of a guessed size.
fn parse_length_pair(raw: &str) -> Option<(u32, u32)> {
    let parts: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    let [height, scroll_y] = parts.as_slice() else {
        return None;
    };
    Some((
        parse_js_length(&height.to_string())?,
        parse_js_length(&scroll_y.to_string())?,
    ))
}

impl BrowserState {
    /// Capture the active tab's viewport and answer `tx` when the bytes arrive.
    ///
    /// Mirrors `inject_js`: register first so the id exists, then start the work
    /// carrying that id. WebView2 runs the completion handler on this thread, so
    /// the handler only forwards down a channel — `poll()` does the answering,
    /// which keeps every response on one path.
    pub(crate) fn capture_viewport(
        &mut self,
        options: CaptureOptions,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        let id = self.mcp_pending_capture.register(options, tx);
        let cap_tx = self.mcp_capture_tx.clone();
        self.tabs[self.active_tab]
            .view
            .capture_png(Box::new(move |result| {
                let _ = cap_tx.send((id, result));
            }));
    }

    // -- Full-page capture ----------------------------------------------------

    /// Begin a full-page capture of the active tab.
    pub(crate) fn capture_full_page(
        &mut self,
        options: CaptureOptions,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        if self.full_page.is_some() {
            let _ = tx.send(BrowserResponse::Error(
                "a full-page capture is already running; try again in a moment".to_string(),
            ));
            return;
        }
        let id = self.next_full_page_id;
        self.next_full_page_id += 1;
        self.full_page = Some(FullPageJob {
            id,
            tab_id: self.tab().tab_id.clone(),
            options,
            reply: tx,
            // Corrected the moment the measurement lands; never read before then.
            scope: CaptureScope::FullPage,
            stage: FullPageStage::Measuring,
            beyond: false,
            issued_at: Instant::now(),
        });
        if let Err(e) = self.full_page_eval(MEASURE_JS, FullPageEvent::Measured) {
            self.finish_full_page(Err(e));
        }
    }

    /// Advance the job with whatever the WebView has answered, and end it if
    /// it has run out of time.
    pub(crate) fn poll_full_page(&mut self) {
        while let Ok((id, event)) = self.full_page_rx.try_recv() {
            if self.full_page.as_ref().is_some_and(|job| job.id == id) {
                match event {
                    FullPageEvent::Measured(raw) => self.capture_measured_page(&raw),
                    FullPageEvent::Captured(res) => self.finish_full_page(res),
                }
            } else {
                tracing::debug!("full-page event for finished job {id} - dropped");
            }
        }
        if self
            .full_page
            .as_ref()
            .is_some_and(|j| full_page_expired(j, Instant::now()))
        {
            self.finish_full_page(Err(
                "the page did not answer in time for a full-page capture".to_string(),
            ));
        }
    }

    /// The measurement came back: capture that much of the document.
    fn capture_measured_page(&mut self, raw: &str) {
        let Some((document_h, width)) = parse_length_pair(raw) else {
            return self.finish_full_page(Err(format!(
                "could not measure the page - the page answered {raw}"
            )));
        };
        let Some(idx) = self.full_page_tab() else {
            return self.finish_full_page(Err("the tab was closed mid-capture".to_string()));
        };
        let viewport = self.page_bounds(idx);
        let (height, scope) = capture::full_page_target(document_h, viewport.height);
        let width = if width == 0 { viewport.width } else { width };
        let Some(job) = self.full_page.as_mut() else {
            return;
        };
        job.scope = scope;
        job.stage = FullPageStage::Capturing;
        job.beyond = document_h > viewport.height;
        let (id, tx) = (job.id, self.full_page_tx.clone());
        let done: engine::CaptureDone = Box::new(move |result| {
            let _ = tx.send((id, FullPageEvent::Captured(result)));
        });
        tracing::debug!("full-page: document {document_h} px, capturing {width}×{height}");
        if job.beyond {
            self.tabs[idx].view.capture_page_png(width, height, done);
        } else {
            self.tabs[idx].view.capture_png(done);
        }
    }

    /// End the job however it ended, and answer.
    pub(crate) fn finish_full_page(&mut self, result: Result<Vec<u8>, String>) {
        let Some(job) = self.full_page.take() else {
            return;
        };
        tracing::debug!(
            "full-page: job {} finished after {:?}",
            job.id,
            job.issued_at.elapsed()
        );
        // The capture leaves the page without its scrollbar (see
        // `capture::capture_png`); a pixel's resize and back restores it.
        if job.beyond {
            if let Some(idx) = self.tab_index(&job.tab_id) {
                let b = self.page_bounds(idx);
                self.tabs[idx].view.set_bounds(Bounds {
                    height: b.height.saturating_sub(1),
                    ..b
                });
                self.apply_webview_bounds(idx);
            }
        }
        let sized = result.and_then(|png| capture::fit(&png, &job.options, job.scope));
        let _ = job.reply.send(match sized {
            Ok(image) => BrowserResponse::Image(image),
            Err(e) => BrowserResponse::Error(e),
        });
    }

    /// Index of the tab the job is capturing, if it is still open.
    fn full_page_tab(&self) -> Option<usize> {
        self.tab_index(&self.full_page.as_ref()?.tab_id)
    }

    /// Run `js` in the job's tab, delivering the result as `wrap(raw)` tagged
    /// with the job id.
    fn full_page_eval(&self, js: &str, wrap: fn(String) -> FullPageEvent) -> Result<(), String> {
        let job = self
            .full_page
            .as_ref()
            .ok_or("no full-page capture is running")?;
        let idx = self
            .full_page_tab()
            .ok_or("the tab was closed mid-capture")?;
        let id = job.id;
        let tx = self.full_page_tx.clone();
        self.tabs[idx].view.run_script_with_result(
            js,
            Box::new(move |raw| {
                let _ = tx.send((id, wrap(raw)));
            }),
        )
    }

    // -- Element capture ------------------------------------------------------

    /// Begin capturing one element of the active tab.
    pub(crate) fn capture_element(
        &mut self,
        target: &ElementTarget,
        options: CaptureOptions,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        let id = self.next_element_shot_id;
        self.next_element_shot_id += 1;
        let ev_tx = self.element_tx.clone();
        let sent = self.tab().view.run_script_with_result(
            &element_capture_script(target),
            Box::new(move |raw| {
                let _ = ev_tx.send((id, ElementShotEvent::Measured(raw)));
            }),
        );
        if let Err(e) = sent {
            let _ = tx.send(BrowserResponse::Error(e));
            return;
        }
        self.element_shots.push(ElementShotJob {
            id,
            tab_id: self.tab().tab_id.clone(),
            options,
            reply: tx,
            issued_at: Instant::now(),
            stage: ElementShotStage::Measuring,
        });
    }

    pub(crate) fn poll_element_shots(&mut self) {
        while let Ok((id, event)) = self.element_rx.try_recv() {
            let Some(i) = self.element_shots.iter().position(|j| j.id == id) else {
                continue;
            };
            match event {
                ElementShotEvent::Measured(raw) => match parse_element_measure(&raw) {
                    Err(e) => self.finish_element_shot(i, Err(e)),
                    Ok(measure) if measure.scrolled => {
                        let until = Instant::now() + PAINT_GRACE;
                        self.element_shots[i].stage = ElementShotStage::Painting { until, measure };
                    }
                    Ok(measure) => self.start_element_capture(i, measure),
                },
                ElementShotEvent::Captured(result) => {
                    let job = self.element_shots.swap_remove(i);
                    let image = match job.stage {
                        ElementShotStage::Capturing { measure } => result.and_then(|png| {
                            capture::fit_element(
                                &png,
                                &job.options,
                                &measure.bbox,
                                measure.subject,
                                measure.notes,
                            )
                        }),
                        _ => Err("internal error: a capture arrived before its measurement".into()),
                    };
                    let _ = job.reply.send(match image {
                        Ok(image) => BrowserResponse::Image(image),
                        Err(e) => BrowserResponse::Error(e),
                    });
                }
            }
        }

        let now = Instant::now();
        let mut i = 0;
        while i < self.element_shots.len() {
            let job = &self.element_shots[i];
            if now.duration_since(job.issued_at) >= ELEMENT_CAPTURE_TIMEOUT {
                self.finish_element_shot(
                    i,
                    Err("the element capture did not complete in time".into()),
                );
                continue;
            }
            if matches!(job.stage, ElementShotStage::Painting { until, .. } if now >= until) {
                let stage = std::mem::replace(
                    &mut self.element_shots[i].stage,
                    ElementShotStage::Measuring,
                );
                if let ElementShotStage::Painting { measure, .. } = stage {
                    self.start_element_capture(i, measure);
                    continue; // it may have finished, and moved another job into `i`
                }
            }
            i += 1;
        }
    }

    /// Photograph the viewport of job `i`'s tab, now that its element is in view.
    fn start_element_capture(&mut self, i: usize, measure: ElementMeasure) {
        let job = &self.element_shots[i];
        let Some(idx) = self.tab_index(&job.tab_id) else {
            return self.finish_element_shot(i, Err("the tab was closed mid-capture".into()));
        };
        let (id, ev_tx) = (job.id, self.element_tx.clone());
        self.element_shots[i].stage = ElementShotStage::Capturing { measure };
        self.tabs[idx].view.capture_png(Box::new(move |result| {
            let _ = ev_tx.send((id, ElementShotEvent::Captured(result)));
        }));
    }

    /// End job `i` with an error.
    fn finish_element_shot(&mut self, i: usize, result: Result<(), String>) {
        let job = self.element_shots.swap_remove(i);
        if let Err(e) = result {
            let _ = job.reply.send(BrowserResponse::Error(e));
        }
    }

    // -- Waiting --------------------------------------------------------------
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_element_measurement_parses_or_carries_the_pages_reason() {
        let m = parse_element_measure(
            r#"{"element":{"ref":"e8","role":"button","name":"Pay now"},"notes":["n"],
                "scrolled":true,"x":10.5,"y":20,"width":100,"height":40,"viewport_width":1280}"#,
        )
        .unwrap();
        assert_eq!(m.subject, r#"[e8] button "Pay now""#);
        assert_eq!(m.notes, vec!["n".to_string()]);
        assert!(m.scrolled);
        assert_eq!(
            m.bbox,
            capture::ElementBox {
                x: 10.5,
                y: 20.0,
                width: 100.0,
                height: 40.0,
                viewport_width: 1280.0,
            }
        );

        assert_eq!(
            parse_element_measure(r#"{"error":"[e3] link is not visible."}"#),
            Err("[e3] link is not visible.".to_string()),
        );
        // A script that threw comes back as null.
        assert!(parse_element_measure("null")
            .unwrap_err()
            .contains("did not report"));
    }

    fn job_issued(age: Duration) -> (FullPageJob, oneshot::Receiver<BrowserResponse>) {
        let (tx, rx) = oneshot::channel();
        let job = FullPageJob {
            id: 7,
            tab_id: "tab-0".to_string(),
            options: CaptureOptions::default(),
            reply: tx,
            scope: CaptureScope::FullPage,
            stage: FullPageStage::Measuring,
            beyond: false,
            issued_at: Instant::now() - age,
        };
        (job, rx)
    }

    #[test]
    fn a_full_page_job_waits_on_its_callbacks_until_the_timeout() {
        let (young, _rx) = job_issued(Duration::from_secs(1));
        let (old, _rx) = job_issued(FULL_PAGE_TIMEOUT);
        // After both, so neither looks younger than it is.
        let now = Instant::now();
        assert!(!full_page_expired(&young, now));
        assert!(full_page_expired(&old, now));
    }

    // -- Parsing what the page says --------------------------------------------

    #[test]
    fn a_whole_number_length_parses() {
        assert_eq!(parse_js_length("4096"), Some(4096));
        assert_eq!(parse_js_length("0"), Some(0));
    }

    /// Page heights are routinely fractional, and rounding down would leave a
    /// sliver of the document off the bottom of a "full page" capture.
    #[test]
    fn a_fractional_length_rounds_up_so_no_sliver_is_lost() {
        assert_eq!(parse_js_length("4096.5"), Some(4097));
        assert_eq!(parse_js_length("4096.001"), Some(4097));
    }

    #[test]
    fn a_length_that_is_not_a_usable_number_is_rejected() {
        assert_eq!(parse_js_length("null"), None);
        assert_eq!(parse_js_length("\"tall\""), None);
        assert_eq!(parse_js_length("-1"), None);
        assert_eq!(parse_js_length(""), None);
    }

    #[test]
    fn the_measurement_yields_height_and_width() {
        assert_eq!(parse_length_pair("[4096,1040]"), Some((4096, 1040)));
        assert_eq!(parse_length_pair("[1234.5,1040]"), Some((1235, 1040)));
    }

    /// A page with no document yet, or a script the page refused to run. The
    /// caller has to hear about it rather than capture at a guessed height.
    #[test]
    fn a_measurement_that_is_not_a_pair_of_numbers_is_rejected() {
        assert_eq!(parse_length_pair("null"), None);
        assert_eq!(parse_length_pair("[4096]"), None);
        assert_eq!(parse_length_pair("[4096,0,0]"), None);
        assert_eq!(parse_length_pair("[\"4096\",0]"), None);
        assert_eq!(parse_length_pair("4096"), None);
    }

    /// The measurement script is built by hand and never type-checked, so at
    /// minimum it has to read as one expression and mention what it reads.
    #[test]
    fn the_measurement_script_is_a_single_expression() {
        assert!(MEASURE_JS.starts_with("(function()"), "got {MEASURE_JS}");
        assert!(MEASURE_JS.ends_with("})()"), "got {MEASURE_JS}");
        assert!(MEASURE_JS.contains("scrollHeight") && MEASURE_JS.contains("clientWidth"));
        assert!(
            !MEASURE_JS.contains('\n'),
            "a newline would break the line-continued literal"
        );
    }
}
