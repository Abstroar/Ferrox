//! Commands waiting on a WebView2 callback, matched to their results by id.

use crate::*;

/// How long a command waits for its WebView2 callback before its reply channel
/// is dropped. Applies to JS injection and to viewport capture alike.
pub(crate) const JS_CALLBACK_TIMEOUT: Duration = Duration::from_secs(30);

/// One command waiting for a WebView2 callback, with whatever the completion
/// path needs to turn the raw result into a response (`M`).
pub(crate) struct Pending<M> {
    meta: M,
    pub(crate) reply: oneshot::Sender<BrowserResponse>,
    pub(crate) issued_at: Instant,
}

/// Outstanding WebView2 callbacks, keyed by request id.
///
/// WebView2 gives no ordering guarantee across concurrent `ExecuteScript` calls,
/// so results cannot be paired with requests by arrival order — with two
/// commands in flight, the answers can swap. Every request gets an id, its
/// callback closure carries that id back, and the result is routed by it.
///
/// `M` is per-request context the completion needs: which transformer to apply
/// for JS, nothing at all for a capture. The routing, failure, and expiry rules
/// are identical for both, which is why they share one map rather than two.
pub(crate) struct PendingMap<M> {
    pub(crate) next_id: u64,
    pub(crate) entries: std::collections::HashMap<u64, Pending<M>>,
}

/// Hand-written rather than derived: `#[derive(Default)]` would demand
/// `M: Default`, which the meta types have no reason to satisfy.
impl<M> Default for PendingMap<M> {
    fn default() -> Self {
        Self {
            next_id: 0,
            entries: std::collections::HashMap::new(),
        }
    }
}

impl<M> PendingMap<M> {
    /// Reserve an id for a request that is about to be issued.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn register(&mut self, meta: M, reply: oneshot::Sender<BrowserResponse>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.entries.insert(
            id,
            Pending {
                meta,
                reply,
                issued_at: Instant::now(),
            },
        );
        id
    }

    /// Claim the request that issued `id`, if it is still waiting. An id with no
    /// entry — a duplicate callback, or one that arrived after expiry — yields
    /// `None` rather than an answer routed to the wrong caller.
    pub(crate) fn take(&mut self, id: u64) -> Option<(M, oneshot::Sender<BrowserResponse>)> {
        match self.entries.remove(&id) {
            Some(p) => Some((p.meta, p.reply)),
            None => {
                tracing::warn!("callback for unknown request {id} — dropped");
                None
            }
        }
    }

    /// Answer a request that could not be issued at all.
    pub(crate) fn fail(&mut self, id: u64, message: String) {
        if let Some((_, reply)) = self.take(id) {
            let _ = reply.send(BrowserResponse::Error(message));
        }
    }

    /// Drop requests whose callback never fired — a navigation mid-script, a
    /// crashed renderer. Dropping the sender makes the MCP client fail with
    /// "browser did not respond" instead of waiting forever.
    pub(crate) fn expire(&mut self, timeout: Duration) {
        let now = Instant::now();
        self.entries.retain(|id, p| {
            let live = now.duration_since(p.issued_at) < timeout;
            if !live {
                tracing::warn!("request {id} expired with no callback");
            }
            live
        });
    }
}

/// JS-injection requests: the meta is which transformer decodes the result.
pub(crate) type PendingJsMap = PendingMap<JsTransformer>;

impl PendingJsMap {
    /// Route a script result to the request that issued it, decoded according to
    /// the transformer that request registered.
    ///
    /// A page that says it is a PDF is not answered here: its tab, its
    /// navigation count and the asker are returned, for `read_pdf`.
    pub(crate) fn complete(&mut self, id: u64, raw: String) -> Option<(String, u64, pdf::Asker)> {
        let (transformer, reply) = self.take(id)?;
        if let JsTransformer::Content {
            scope,
            from_page,
            tab_id,
            nav,
        } = &transformer
        {
            let page = serde_json::from_str::<PageText>(&raw).ok();
            if let Some(page) = page.filter(|p| p.content_type == pdf::PDF_MIME) {
                let from = pdf::Who::Tool {
                    reply,
                    scope: *scope,
                    from_page: *from_page,
                };
                return Some((tab_id.clone(), *nav, pdf::Asker { page, from }));
            }
        }
        let _ = reply.send(transformer.apply(raw));
        None
    }
}

/// Viewport-capture requests. The meta is the sizing the caller asked for: the
/// raw PNG arrives from WebView2 at whatever size the viewport happens to be,
/// and `capture::fit` turns it into the image this particular request wanted.
pub(crate) type PendingCaptureMap = PendingMap<CaptureOptions>;

impl PendingCaptureMap {
    /// Answer a capture request with its encoded image, or with why there is
    /// none. Sizing happens here rather than in the completion handler so that
    /// the handler stays a bare channel send — it runs inside a COM callback,
    /// which is no place to be decoding and re-encoding an image.
    pub(crate) fn complete(&mut self, id: u64, result: Result<Vec<u8>, String>) {
        if let Some((opts, reply)) = self.take(id) {
            let scoped = result.and_then(|png| capture::fit(&png, &opts, CaptureScope::Viewport));
            let _ = reply.send(match scoped {
                Ok(image) => BrowserResponse::Image(image),
                Err(e) => BrowserResponse::Error(e),
            });
        }
    }
}

// -- Full-page capture --------------------------------------------------------
//
// A full-page capture measures the document with a script, then captures
// that region beyond the viewport in one DevTools call. Two callbacks, so a
// small job advanced from `poll()` rather than a `PendingMap`. Nothing is
// resized: an earlier version stretched the WebView to the document and came
// back black below the first screenful (see `capture::capture_png`).

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_js_routes_results_by_id_not_by_arrival_order() {
        let mut pending = PendingJsMap::default();
        let (tx_a, rx_a) = oneshot::channel();
        let (tx_b, rx_b) = oneshot::channel();

        let id_a = pending.register(JsTransformer::Html, tx_a);
        let id_b = pending.register(JsTransformer::Exec, tx_b);
        assert_ne!(id_a, id_b);

        // The second request completes first — the old FIFO pairing swapped
        // these two answers.
        pending.complete(id_b, "42".to_string());
        pending.complete(id_a, serde_json::to_string("page text").expect("encode"));

        assert!(matches!(rx_a.blocking_recv(), Ok(BrowserResponse::Html(t)) if t == "page text"));
        assert!(
            matches!(rx_b.blocking_recv(), Ok(BrowserResponse::JsResult(v)) if v == serde_json::json!(42))
        );
    }

    #[test]
    fn pending_js_drops_a_result_for_an_unknown_id() {
        let mut pending = PendingJsMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(JsTransformer::Html, tx);

        pending.complete(id + 999, "\"stray\"".to_string());

        // The registered request is still waiting, not answered with the stray
        // value — the misrouting this whole map exists to prevent.
        assert!(pending.entries.contains_key(&id));
        drop(rx);
    }

    #[test]
    fn pending_js_completes_each_id_only_once() {
        let mut pending = PendingJsMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(JsTransformer::Html, tx);

        pending.complete(id, "\"first\"".to_string());
        pending.complete(id, "\"second\"".to_string()); // duplicate callback

        assert!(matches!(rx.blocking_recv(), Ok(BrowserResponse::Html(t)) if t == "first"));
        assert!(pending.entries.is_empty());
    }

    #[test]
    fn pending_js_reports_an_injection_failure() {
        let mut pending = PendingJsMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(JsTransformer::Html, tx);

        pending.fail(id, "script evaluation failed".to_string());

        assert!(
            matches!(rx.blocking_recv(), Ok(BrowserResponse::Error(e)) if e.contains("failed"))
        );
    }

    #[test]
    fn pending_js_expiry_releases_a_callback_that_never_fired() {
        let mut pending = PendingJsMap::default();
        let (tx, rx) = oneshot::channel();
        pending.register(JsTransformer::Html, tx);

        pending.expire(Duration::from_secs(30)); // still young
        assert_eq!(pending.entries.len(), 1);

        pending.expire(Duration::ZERO); // now overdue
        assert!(pending.entries.is_empty());
        // Dropping the sender is what turns a lost callback into a clean
        // "browser did not respond" instead of a hang.
        assert!(rx.blocking_recv().is_err());
    }

    // -- Full-page capture ----------------------------------------------------

    // The generic routing is covered above; these cover what capture adds on
    // top — turning bytes into the right response, applying the sizing the
    // request asked for, and inheriting the same id-routing guarantee now that
    // two maps share one implementation.

    /// A real PNG of the given size. `complete` runs the bytes through
    /// `capture::fit`, which reads the image header, so these tests cannot use
    /// a made-up byte string the way they did before sizing existed.
    fn png_of(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([0, 128, 255, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode test PNG");
        out.into_inner()
    }

    #[test]
    fn capture_completion_becomes_a_png_image_response() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(CaptureOptions::default(), tx);

        let png = png_of(40, 20);
        pending.complete(id, Ok(png.clone()));

        match rx.blocking_recv() {
            Ok(BrowserResponse::Image(image)) => {
                assert_eq!(image.mime(), "image/png");
                assert_eq!((image.width, image.height), (40, 20));
                // Unchanged sizing means the exact capture bytes, not a re-encode.
                assert_eq!(image.bytes, png);
                assert!(!image.was_downscaled());
            }
            other => panic!("expected Image, got {other:?}"),
        }
    }

    /// The options are per request, not global, so the map has to carry them
    /// from `register` through to the completion that arrives later.
    #[test]
    fn capture_completion_applies_the_sizing_that_request_asked_for() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(
            CaptureOptions {
                format: ferrox_api::ImageFormat::Jpeg,
                max_width: Some(20),
                full_page: false,
            },
            tx,
        );

        pending.complete(id, Ok(png_of(80, 40)));

        match rx.blocking_recv() {
            Ok(BrowserResponse::Image(image)) => {
                assert_eq!(image.mime(), "image/jpeg");
                assert_eq!(image.width, 20);
                assert_eq!((image.source_width, image.source_height), (80, 40));
                assert!(image.was_downscaled());
            }
            other => panic!("expected Image, got {other:?}"),
        }
    }

    /// Capture succeeded, sizing did not. The caller still has to be told
    /// something rather than left on the 30-second expiry.
    #[test]
    fn undecodable_capture_bytes_become_an_error_response() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(CaptureOptions::default(), tx);

        pending.complete(id, Ok(b"not a PNG".to_vec()));

        assert!(matches!(rx.blocking_recv(), Ok(BrowserResponse::Error(_))));
    }

    #[test]
    fn capture_failure_becomes_an_error_response() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(CaptureOptions::default(), tx);

        pending.complete(id, Err("WebView2 controller unavailable".to_string()));

        assert!(matches!(
            rx.blocking_recv(),
            Ok(BrowserResponse::Error(e)) if e.contains("controller unavailable")
        ));
    }

    #[test]
    fn capture_results_are_routed_by_id_not_by_arrival_order() {
        let mut pending = PendingCaptureMap::default();
        let (tx_a, rx_a) = oneshot::channel();
        let (tx_b, rx_b) = oneshot::channel();

        let id_a = pending.register(CaptureOptions::default(), tx_a);
        let id_b = pending.register(CaptureOptions::default(), tx_b);

        // Two captures in flight, the second one answering first. Distinguished
        // by size, since that is what now survives the trip through `fit`.
        pending.complete(id_b, Ok(png_of(2, 2)));
        pending.complete(id_a, Ok(png_of(1, 1)));

        assert!(matches!(rx_a.blocking_recv(), Ok(BrowserResponse::Image(i)) if i.width == 1));
        assert!(matches!(rx_b.blocking_recv(), Ok(BrowserResponse::Image(i)) if i.width == 2));
    }

    #[test]
    fn capture_expiry_releases_a_capture_that_never_completed() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        pending.register(CaptureOptions::default(), tx);

        pending.expire(Duration::ZERO);

        assert!(pending.entries.is_empty());
        assert!(rx.blocking_recv().is_err());
    }
}
