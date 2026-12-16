//! Page capture, and sizing it to something worth sending.
//!
//! `wry 0.40` exposes no screenshot API. It does expose the underlying WebView2
//! controller on Windows (`WebViewExtWindows::controller()`), through which
//! the DevTools protocol's `Page.captureScreenshot` can be called. This module
//! is the bridge between the two.
//!
//! # Threading
//!
//! `capture_png` must be called on the main thread — it touches the WebView, and
//! that is a hard WebView2 requirement (see `CLAUDE.md`). The completion handler
//! is invoked by WebView2 on the same thread that owns the controller, which is
//! also the main thread, so `done` runs there too. That is why the caller can
//! hand it a plain channel sender and let `BrowserState::poll()` pick the result
//! up on a later frame, exactly like a JS callback.
//!
//! # What is captured
//!
//! The capture is of the WebView's **viewport** — what is on screen right
//! now, not the whole document. ferrox sizes each WebView to the content area
//! below the chrome, so a capture contains the page and none of ferrox's own
//! toolbar, tab strip, or sidebar. For a model driving the page that is the
//! right frame.
//!
//! A full-page capture is the same call given a region: the document's width
//! and height, captured beyond the viewport without resizing anything.
//! `BrowserState` measures the document first (a script, so a small job in
//! `shots.rs`); what lives here is the *policy* — [`full_page_target`] decides
//! how tall is too tall, and `fit` prices the result.
//!
//! # Two halves
//!
//! `capture_png` is COM and Windows-only. Everything under *Sizing* is neither:
//! `fit` takes the bytes it produced and turns them into the image a particular
//! request asked for, bounded by a budget the caller cannot raise. That half is
//! ordinary Rust, runs on any target, and carries the file's tests.

use ferrox_api::{CaptureOptions, CaptureScope, CapturedImage, ImageFormat};

/// Capture the WebView's viewport as PNG bytes, or, given `region`, the top
/// `width` × `height` CSS pixels of the document, beyond the viewport.
///
/// `done` is called once, on the main thread, with either the encoded image or a
/// human-readable reason it could not be produced. It is never called twice and
/// never dropped without being called — except if WebView2 itself abandons the
/// request, which is why callers register the pending capture with a timeout.
///
/// This asks the DevTools protocol (`Page.captureScreenshot`) with
/// `fromSurface: false`, which has the renderer paint the view afresh, rather
/// than `ICoreWebView2::CapturePreview`. Both give the same picture, but
/// `CapturePreview`, and the protocol reading the composited surface, wait for
/// the compositor's next frame, which took anywhere from 50 ms to 1.6 s
/// depending on whether the window was in front. Painting afresh takes about
/// 270 ms every time. Measured with `tools/perf`; see `docs/performance.md`.
///
/// A `region` capture is `captureBeyondViewport` with a clip, read from the
/// surface (`fromSurface: false` ignores the clip and returns the viewport).
/// It takes 1–2 s, but it paints the whole region and lays the page out at
/// its real viewport, so `vh` stays what the page shows. The resize this
/// replaced came back black below the first screenful.
///
/// It leaves the page without its scrollbar, laid out the scrollbar's width
/// wider. The DevTools calls that should undo that
/// (`Emulation.setScrollbarsHidden`, `clearDeviceMetricsOverride`) succeed
/// and change nothing; resizing the view does, so the caller nudges it
/// (`BrowserState::finish_full_page`).
#[cfg(windows)]
pub fn capture_png(
    webview: &wry::WebView,
    region: Option<(u32, u32)>,
    done: impl FnOnce(Result<Vec<u8>, String>) + 'static,
) {
    use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
    use windows::core::{HSTRING, PCWSTR};
    use wry::WebViewExtWindows;

    // Two paths can reach `done`: the completion handler, or the early return
    // taken when the call is refused and so never invokes that handler. The
    // cell lets either be the one to call it, at most once. `Rc` and not `Arc`
    // on purpose: both paths are the main thread.
    let done = Answer::new(done);
    let core = match unsafe { webview.controller().CoreWebView2() } {
        Ok(c) => c,
        Err(e) => return done.send(Err(format!("WebView2 controller unavailable: {e}"))),
    };
    let started = std::time::Instant::now();
    let answer = done.clone();
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
        move |outcome, reply: String| {
            let png = outcome
                .map_err(|e| format!("capture failed: {e}"))
                .and_then(|()| decode_reply(&reply));
            tracing::debug!(
                ms = started.elapsed().as_secs_f64() * 1000.0,
                bytes = png.as_ref().map_or(0, Vec::len),
                "page captured"
            );
            answer.send(png);
            Ok(())
        },
    ));
    let method = HSTRING::from("Page.captureScreenshot");
    let params = HSTRING::from(match region {
        None => r#"{"format":"png","fromSurface":false}"#.to_string(),
        Some((width, height)) => format!(
            r#"{{"format":"png","captureBeyondViewport":true,"clip":{{"x":0,"y":0,"width":{width},"height":{height},"scale":1}}}}"#
        ),
    });
    if let Err(e) = unsafe {
        core.CallDevToolsProtocolMethod(PCWSTR(method.as_ptr()), PCWSTR(params.as_ptr()), &handler)
    } {
        // The handler was never armed, so nothing else will answer this request.
        done.send(Err(format!("could not start capture: {e}")));
    }
}

/// The PNG in a `Page.captureScreenshot` reply: `{"data": "<base64>"}`.
fn decode_reply(reply: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;

    let v: serde_json::Value =
        serde_json::from_str(reply).map_err(|e| format!("capture reply was not JSON: {e}"))?;
    let data = v["data"].as_str().ok_or("capture reply had no image")?;
    let png = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("capture reply was not base64: {e}"))?;
    if png.is_empty() {
        return Err("capture produced no image data".to_string());
    }
    Ok(png)
}

/// A `FnOnce` callback that several code paths may hold, of which at most one
/// will fire it. Calls after the first are dropped.
#[cfg(windows)]
#[derive(Clone)]
struct Answer(std::rc::Rc<std::cell::RefCell<Option<Reply>>>);

/// What a capture is answered with: the PNG, or why there is none.
#[cfg(windows)]
type Reply = Box<dyn FnOnce(Result<Vec<u8>, String>)>;

#[cfg(windows)]
impl Answer {
    fn new(f: impl FnOnce(Result<Vec<u8>, String>) + 'static) -> Self {
        Self(std::rc::Rc::new(std::cell::RefCell::new(Some(Box::new(f)))))
    }

    fn send(&self, result: Result<Vec<u8>, String>) {
        // Taken out of the cell *before* calling, so a callback that somehow
        // re-enters finds the slot already empty instead of a borrow panic.
        let f = self.0.borrow_mut().take();
        if let Some(f) = f {
            f(result);
        }
    }
}

/// Non-Windows stub. ferrox targets WebView2, so this path is unreachable in
/// practice; it exists so the crate still type-checks off Windows rather than
/// failing with a wall of missing-symbol errors.
#[cfg(not(windows))]
pub fn capture_png(
    _webview: &wry::WebView,
    _region: Option<(u32, u32)>,
    done: impl FnOnce(Result<Vec<u8>, String>) + 'static,
) {
    done(Err("screenshots require WebView2 (Windows)".to_string()));
}

// ── Sizing ──────────────────────────────────────────────────────────────────

/// Longest edge, in pixels, worth sending.
///
/// The Claude API resizes anything longer than this before the model ever sees
/// it, so pixels above the line cost transfer and encode time and buy nothing.
/// Capping here rather than there means the cost is paid once, on bytes we
/// already hold, instead of on a megabyte pushed through stdio first.
const MAX_EDGE: u32 = 1568;

/// Total pixel budget for one capture, ~1,500 image tokens.
///
/// The 1280×704 viewport is 901k pixels, comfortably under, so an ordinary
/// screenshot is unaffected. This is the ceiling that stops a capture of an
/// unusually large window — or a full-page capture of a tall document — from
/// arriving as a five-figure token bill nobody asked for.
const MAX_PIXELS: u64 = 1_150_000;

/// Quality for JPEG output. 80 is the usual knee — visually clean on page text
/// without spending bytes on detail nobody will look at. Not exposed as a knob:
/// a model asking for a cheaper capture wants fewer pixels, not a quality dial,
/// and `max_width` is the control that actually delivers that.
const JPEG_QUALITY: u8 = 80;

/// Size and encode raw capture bytes to fit the response budget.
///
/// Called on the main thread from `poll()`, on bytes `capture_png` produced.
/// Pure input-to-output: no WebView, no COM, so it is testable everywhere the
/// crate builds, which is why the whole size policy lives here rather than
/// being spread across the dispatch path.
pub fn fit(
    png: &[u8],
    opts: &CaptureOptions,
    scope: CaptureScope,
) -> Result<CapturedImage, String> {
    let (sw, sh) = png_dimensions(png)?;
    let (tw, th) = fit_within(sw, sh, opts.max_width);

    // Fast path: PNG asked for, PNG in hand, nothing to shrink. Decoding and
    // re-encoding here would burn milliseconds to produce different bytes for
    // the same picture — and a re-encode is not guaranteed to be smaller.
    if opts.format == ImageFormat::Png && (tw, th) == (sw, sh) {
        return Ok(CapturedImage {
            subject: None,
            notes: Vec::new(),
            format: ImageFormat::Png,
            bytes: png.to_vec(),
            width: sw,
            height: sh,
            source_width: sw,
            source_height: sh,
            scope,
        });
    }

    fit_decoded(decode(png)?, opts, scope)
}

/// [`fit`], for one rectangle of the capture rather than all of it — an
/// element capture. The region is in the capture's own pixels, as
/// [`element_region`] computes it, and the reported source size is the
/// region's, since that is what the model is looking at.
pub fn fit_region(
    png: &[u8],
    opts: &CaptureOptions,
    scope: CaptureScope,
    region: Region,
) -> Result<CapturedImage, String> {
    let img = decode(png)?;
    if region.width == 0
        || region.height == 0
        || region.x + region.width > img.width()
        || region.y + region.height > img.height()
    {
        return Err(format!(
            "the element's box {region:?} does not lie inside the {}\u{d7}{} capture",
            img.width(),
            img.height(),
        ));
    }
    fit_decoded(
        img.crop_imm(region.x, region.y, region.width, region.height),
        opts,
        scope,
    )
}

fn decode(png: &[u8]) -> Result<image::DynamicImage, String> {
    image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .map_err(|e| format!("could not decode the capture: {e}"))
}

fn fit_decoded(
    img: image::DynamicImage,
    opts: &CaptureOptions,
    scope: CaptureScope,
) -> Result<CapturedImage, String> {
    let (sw, sh) = (img.width(), img.height());
    let (tw, th) = fit_within(sw, sh, opts.max_width);

    // `resize` fits inside the box preserving aspect ratio, so it can land a
    // pixel under what was asked for. The delivered dimensions are read back
    // off the result rather than assumed, so `describe()` never lies.
    let img = if (tw, th) == (sw, sh) {
        img
    } else {
        img.resize(tw, th, image::imageops::FilterType::Lanczos3)
    };

    let bytes = encode(&img, opts.format)?;
    Ok(CapturedImage {
        subject: None,
        notes: Vec::new(),
        format: opts.format,
        width: img.width(),
        height: img.height(),
        source_width: sw,
        source_height: sh,
        scope,
        bytes,
    })
}

/// A rectangle of a capture, in the capture's own pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Where an element sits, as the page measured it: its bounding box in CSS
/// pixels relative to the viewport, and the viewport's own width.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ElementBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub viewport_width: f64,
}

/// The part of a `png_w` × `png_h` viewport capture that `b` covers, and
/// whether any of the element fell outside it.
///
/// The scale comes from the capture itself — its pixel width over the page's
/// `innerWidth` — rather than from `devicePixelRatio`, so a zoomed page or a
/// DPI change between measuring and capturing cannot misplace the crop. The box
/// is rounded outwards, so an element is never shaved by a pixel. `None` when
/// nothing of it is inside the capture.
pub fn element_region(b: &ElementBox, png_w: u32, png_h: u32) -> Option<(Region, bool)> {
    // NaN, from a page that reported nothing, is as unusable as zero.
    if b.viewport_width.is_nan() || b.viewport_width <= 0.0 || png_w == 0 || png_h == 0 {
        return None;
    }
    let s = f64::from(png_w) / b.viewport_width;
    let (left, top) = (b.x * s, b.y * s);
    let (right, bottom) = ((b.x + b.width) * s, (b.y + b.height) * s);
    let x0 = left.floor().max(0.0);
    let y0 = top.floor().max(0.0);
    let x1 = right.ceil().min(f64::from(png_w));
    let y1 = bottom.ceil().min(f64::from(png_h));
    if x1 - x0 < 1.0 || y1 - y0 < 1.0 {
        return None;
    }
    // A pixel of slack: sub-pixel layout puts edges a hair past the viewport.
    let clipped = left < -1.0
        || top < -1.0
        || right > f64::from(png_w) + 1.0
        || bottom > f64::from(png_h) + 1.0;
    let region = Region {
        x: x0 as u32,
        y: y0 as u32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    };
    Some((region, clipped))
}

/// An element capture, start to finish: find `b` in the viewport capture `png`,
/// crop it out, size it like any capture, and caption it with `subject`, its
/// size on the page, and `notes`.
pub fn fit_element(
    png: &[u8],
    opts: &CaptureOptions,
    b: &ElementBox,
    subject: String,
    notes: Vec<String>,
) -> Result<CapturedImage, String> {
    let (w, h) = png_dimensions(png)?;
    let (region, clipped) = element_region(b, w, h).ok_or_else(|| {
        format!(
            "{subject} was not inside the captured viewport — it may have moved or been \
         hidden between measuring and capturing. Try again."
        )
    })?;
    let scope = CaptureScope::Element {
        clipped,
        css_width: b.width.round().max(0.0) as u32,
        css_height: b.height.round().max(0.0) as u32,
    };
    let mut image = fit_region(png, opts, scope, region)?;
    image.subject = Some(subject);
    image.notes = notes;
    Ok(image)
}

/// Tallest page ferrox will resize a WebView to in order to photograph it.
///
/// Two separate ceilings meet here and the lower one is this.
///
/// *Mechanical*: a WebView2 bound to some tens of thousands of pixels is a
/// surface allocation that fails somewhere unhelpful, and an infinite-scroll
/// feed will happily report a `scrollHeight` like that.
///
/// *Useful*: a capture is delivered under a 1568 px long-edge cap, so a tall
/// image is scaled by `1568 / height`. At 4096 px that is a 1280-wide page
/// arriving ~490 px wide — small text is gone, but the layout still reads. At
/// 12,000 px it would arrive ~167 px wide, which is a colour swatch, not a
/// screenshot. Past this point another screenful of page buys the model
/// nothing, so the honest move is to capture the top and say what was left off.
pub const MAX_FULL_PAGE_HEIGHT: u32 = 4096;

/// How tall to make the WebView for a full-page capture, and what the resulting
/// image will actually cover.
///
/// Separate from `fit` on purpose: this runs *before* the capture and decides
/// what gets rendered, where `fit` runs after and decides what gets sent.
pub fn full_page_target(document_height: u32, viewport_height: u32) -> (u32, CaptureScope) {
    // Never shrink below the viewport. A page shorter than the window is
    // already fully visible, and a 40 px WebView is a worse picture of it than
    // the viewport ferrox is already showing.
    let wanted = document_height.max(viewport_height);
    if wanted > MAX_FULL_PAGE_HEIGHT {
        (
            MAX_FULL_PAGE_HEIGHT,
            CaptureScope::FullPageTruncated { document_height },
        )
    } else {
        (wanted, CaptureScope::FullPage)
    }
}

/// The largest size at or below `w`×`h` that satisfies every limit at once:
/// the caller's `max_width`, the long-edge cap, and the pixel budget.
///
/// Only ever shrinks. A `max_width` above the capture's own width is not an
/// instruction to enlarge it — upscaling a screenshot invents detail the page
/// never had.
fn fit_within(w: u32, h: u32, max_width: Option<u32>) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (w, h);
    }

    let mut scale = 1.0f64;
    if let Some(mw) = max_width.filter(|mw| *mw > 0) {
        scale = scale.min(f64::from(mw) / f64::from(w));
    }
    scale = scale.min(f64::from(MAX_EDGE) / f64::from(w.max(h)));

    let pixels = u64::from(w) * u64::from(h);
    if pixels > MAX_PIXELS {
        scale = scale.min((MAX_PIXELS as f64 / pixels as f64).sqrt());
    }

    if scale >= 1.0 {
        return (w, h);
    }
    // `max(1)`: a scale small enough to round an edge to zero would otherwise
    // produce an image the encoder rejects.
    (
        ((f64::from(w) * scale).round() as u32).max(1),
        ((f64::from(h) * scale).round() as u32).max(1),
    )
}

/// Read a PNG's dimensions without decoding its pixels — the fast path needs
/// the numbers, not the image.
fn png_dimensions(png: &[u8]) -> Result<(u32, u32), String> {
    image::ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png)
        .into_dimensions()
        .map_err(|e| format!("could not read the capture header: {e}"))
}

fn encode(img: &image::DynamicImage, format: ImageFormat) -> Result<Vec<u8>, String> {
    let mut out = std::io::Cursor::new(Vec::new());
    match format {
        ImageFormat::Png => img
            .write_to(&mut out, image::ImageFormat::Png)
            .map_err(|e| format!("could not encode the capture as PNG: {e}"))?,
        // JPEG has no alpha channel; handing the encoder RGBA fails outright,
        // so the flatten to RGB is required rather than an optimisation.
        ImageFormat::Jpeg => img
            .to_rgb8()
            .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut out,
                JPEG_QUALITY,
            ))
            .map_err(|e| format!("could not encode the capture as JPEG: {e}"))?,
    }
    Ok(out.into_inner())
}

// ── Tests ────────────────────────────────────────────────────────────────────
//
// `capture_png` needs a live WebView2 and cannot be tested here. Everything
// after it can: `fit` is bytes in, bytes out, which is most of what could
// plausibly be wrong — and all of the arithmetic.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_reply_decodes_to_its_png_and_a_bad_one_is_an_error() {
        use base64::Engine as _;
        let bytes = png(4, 3);
        let reply = serde_json::json!({
            "data": base64::engine::general_purpose::STANDARD.encode(&bytes)
        })
        .to_string();
        assert_eq!(decode_reply(&reply).unwrap(), bytes);
        assert!(decode_reply("not json").is_err());
        assert!(decode_reply("{}").is_err());
        assert!(decode_reply(r#"{"data":"%%%"}"#).is_err());
        assert!(decode_reply(r#"{"data":""}"#).is_err());
    }

    /// A PNG of the requested size, standing in for what a capture hands
    /// back. Flat colour, so the file stays small.
    fn png(w: u32, h: u32) -> Vec<u8> {
        encode_test_png(image::RgbaImage::from_pixel(
            w,
            h,
            image::Rgba([16, 96, 192, 255]),
        ))
    }

    fn encode_test_png(img: image::RgbaImage) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode test PNG");
        out.into_inner()
    }

    fn opts(format: ImageFormat, max_width: Option<u32>) -> CaptureOptions {
        CaptureOptions {
            format,
            max_width,
            full_page: false,
        }
    }

    /// `fit` at the sizing under test, for the ordinary viewport case. The
    /// scope is inert here — it is metadata `fit` carries through untouched —
    /// so only the tests that are *about* scope pass anything else.
    fn fit_viewport(png: &[u8], opts: &CaptureOptions) -> Result<CapturedImage, String> {
        fit(png, opts, CaptureScope::Viewport)
    }

    // ── element capture ───────────────────────────────────────────────────────

    fn boxed(x: f64, y: f64, width: f64, height: f64) -> ElementBox {
        ElementBox {
            x,
            y,
            width,
            height,
            viewport_width: 1000.0,
        }
    }

    #[test]
    fn an_element_maps_onto_the_capture_at_its_scale() {
        // A 1.5x display: 1000 CSS px across, 1500 captured.
        let (r, clipped) = element_region(&boxed(100.0, 40.0, 200.0, 30.0), 1500, 900).unwrap();
        assert_eq!(
            r,
            Region {
                x: 150,
                y: 60,
                width: 300,
                height: 45
            }
        );
        assert!(!clipped);
    }

    #[test]
    fn a_fractional_box_is_rounded_outwards() {
        let (r, _) = element_region(&boxed(10.4, 10.6, 20.2, 5.1), 1000, 800).unwrap();
        assert_eq!(
            r,
            Region {
                x: 10,
                y: 10,
                width: 21,
                height: 6
            }
        );
    }

    #[test]
    fn an_element_past_the_viewport_is_clipped_and_says_so() {
        let (r, clipped) = element_region(&boxed(0.0, 500.0, 1000.0, 2000.0), 1000, 800).unwrap();
        assert_eq!(
            r,
            Region {
                x: 0,
                y: 500,
                width: 1000,
                height: 300
            }
        );
        assert!(clipped);
        // Half a pixel over is layout rounding, not clipping.
        let (_, clipped) = element_region(&boxed(0.0, 0.0, 1000.5, 10.0), 1000, 800).unwrap();
        assert!(!clipped);
    }

    #[test]
    fn an_element_wholly_outside_the_capture_has_no_region() {
        assert_eq!(
            element_region(&boxed(0.0, 900.0, 50.0, 50.0), 1000, 800),
            None
        );
        assert_eq!(element_region(&boxed(0.0, 0.0, 0.0, 10.0), 1000, 800), None);
        let mut b = boxed(0.0, 0.0, 10.0, 10.0);
        b.viewport_width = 0.0;
        assert_eq!(element_region(&b, 1000, 800), None);
    }

    #[test]
    fn a_region_is_cropped_out_and_reported_at_its_own_size() {
        let scope = CaptureScope::Element {
            clipped: false,
            css_width: 300,
            css_height: 100,
        };
        let region = Region {
            x: 50,
            y: 20,
            width: 300,
            height: 100,
        };
        let out = fit_region(&png(800, 600), &opts(ImageFormat::Png, None), scope, region).unwrap();
        assert_eq!((out.width, out.height), (300, 100));
        assert_eq!((out.source_width, out.source_height), (300, 100));
        assert_eq!(out.scope, scope);

        let outside = Region {
            x: 700,
            y: 0,
            width: 300,
            height: 100,
        };
        assert!(fit_region(
            &png(800, 600),
            &opts(ImageFormat::Png, None),
            scope,
            outside
        )
        .is_err());
    }

    // ── fit_within ────────────────────────────────────────────────────────────

    /// The size ferrox actually captures. If the budget ever starts shrinking
    /// this, every ordinary screenshot silently got worse.
    #[test]
    fn the_default_viewport_is_inside_every_limit() {
        assert_eq!(fit_within(1280, 704, None), (1280, 704));
    }

    #[test]
    fn max_width_shrinks_and_keeps_the_aspect_ratio() {
        assert_eq!(fit_within(1280, 704, Some(640)), (640, 352));
    }

    /// Asking for more than was captured is not a request to upscale — there is
    /// no detail there to recover.
    #[test]
    fn max_width_above_the_capture_changes_nothing() {
        assert_eq!(fit_within(800, 600, Some(4000)), (800, 600));
        assert_eq!(fit_within(800, 600, Some(800)), (800, 600));
    }

    #[test]
    fn a_zero_max_width_is_ignored_rather_than_producing_nothing() {
        assert_eq!(fit_within(800, 600, Some(0)), (800, 600));
    }

    /// A tall page — what full-page capture will produce. The pixel budget is
    /// what stops it arriving as a five-figure token bill.
    #[test]
    fn a_capture_over_the_pixel_budget_is_scaled_to_fit_it() {
        let (w, h) = fit_within(1280, 8000, None);
        assert!(u64::from(w) * u64::from(h) <= MAX_PIXELS, "got {w}x{h}");

        let ratio_in = 1280.0 / 8000.0;
        let ratio_out = f64::from(w) / f64::from(h);
        assert!(
            (ratio_in - ratio_out).abs() < 0.01,
            "aspect ratio drifted: {w}x{h}"
        );
    }

    #[test]
    fn no_edge_survives_longer_than_the_cap() {
        let (w, h) = fit_within(1280, 8000, None);
        assert!(w.max(h) <= MAX_EDGE, "got {w}x{h}");

        // Wide as well as tall: the cap is on the long edge, not on height.
        let (w, h) = fit_within(6000, 400, None);
        assert!(w.max(h) <= MAX_EDGE, "got {w}x{h}");
    }

    /// Every limit applies at once; the smallest wins.
    #[test]
    fn the_tightest_limit_is_the_one_that_applies() {
        // max_width is stricter than the budget here...
        assert_eq!(fit_within(1280, 800, Some(320)).0, 320);
        // ...and here the budget is stricter than max_width.
        let (w, h) = fit_within(1280, 8000, Some(1200));
        assert!(w < 1200, "got {w}x{h}");
    }

    #[test]
    fn an_extreme_scale_never_rounds_an_edge_to_zero() {
        let (w, h) = fit_within(20_000, 4, None);
        assert!(w >= 1 && h >= 1, "got {w}x{h}");
    }

    // ── fit ───────────────────────────────────────────────────────────────────

    /// The fast path: nothing to do, so the exact bytes WebView2 produced are
    /// what the model receives. A re-encode here would be pure loss — slower,
    /// and not reliably smaller.
    #[test]
    fn an_unchanged_png_is_passed_through_untouched() {
        let source = png(400, 300);
        let out = fit_viewport(&source, &opts(ImageFormat::Png, None)).expect("fit");

        assert_eq!(out.bytes, source);
        assert_eq!((out.width, out.height), (400, 300));
        assert_eq!((out.source_width, out.source_height), (400, 300));
        assert!(!out.was_downscaled());
    }

    #[test]
    fn a_downscaled_png_reports_both_sizes() {
        let out = fit_viewport(&png(800, 600), &opts(ImageFormat::Png, Some(200))).expect("fit");

        assert_eq!(out.format, ImageFormat::Png);
        assert_eq!(out.width, 200);
        assert_eq!((out.source_width, out.source_height), (800, 600));
        assert!(out.was_downscaled());
        // Really re-encoded at the new size, not just relabelled.
        assert_eq!(
            png_dimensions(&out.bytes).expect("re-encoded PNG"),
            (out.width, out.height)
        );
    }

    /// JPEG's whole case is image-heavy pages, and this pins down that it wins
    /// there. It loses on a page of text, which is why the tool description
    /// says so rather than selling it as the cheap option — that is `max_width`.
    #[test]
    fn jpeg_is_smaller_than_png_for_photographic_content() {
        // A gradient, not flat colour: PNG compresses a flat field almost to
        // nothing, and on that input JPEG is the larger of the two.
        let source = encode_test_png(image::RgbaImage::from_fn(320, 240, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x * y) % 256) as u8, 255])
        }));

        let as_png = fit_viewport(&source, &opts(ImageFormat::Png, None)).expect("fit png");
        let as_jpeg = fit_viewport(&source, &opts(ImageFormat::Jpeg, None)).expect("fit jpeg");

        assert_eq!(as_jpeg.mime(), "image/jpeg");
        assert!(
            as_jpeg.bytes.len() < as_png.bytes.len(),
            "jpeg {} bytes vs png {}",
            as_jpeg.bytes.len(),
            as_png.bytes.len(),
        );
        // Same picture, same size — only the encoding changed.
        assert_eq!((as_jpeg.width, as_jpeg.height), (320, 240));
        assert!(!as_jpeg.was_downscaled());
    }

    /// JPEG has no alpha channel; handing the encoder RGBA fails outright, so
    /// the flatten to RGB in `encode` is load-bearing rather than tidy.
    #[test]
    fn jpeg_encoding_survives_an_image_with_an_alpha_channel() {
        let source = encode_test_png(image::RgbaImage::from_pixel(
            64,
            64,
            image::Rgba([255, 0, 0, 0]),
        ));
        let out = fit_viewport(&source, &opts(ImageFormat::Jpeg, None)).expect("fit");
        assert!(!out.bytes.is_empty());
    }

    /// Scope is metadata, not a size input: `fit` must carry whatever the job
    /// determined through to the caption untouched, on both of its paths.
    #[test]
    fn the_scope_survives_both_the_fast_path_and_a_re_encode() {
        let truncated = CaptureScope::FullPageTruncated {
            document_height: 12_000,
        };

        // Fast path — bytes passed straight through.
        let out = fit(
            &png(400, 300),
            &opts(ImageFormat::Png, None),
            CaptureScope::FullPage,
        )
        .expect("fit");
        assert_eq!(out.scope, CaptureScope::FullPage);
        assert!(
            out.describe().contains("full page"),
            "got {}",
            out.describe()
        );

        // Re-encode path — a different branch builds the CapturedImage.
        let out = fit(&png(1280, 4096), &opts(ImageFormat::Jpeg, None), truncated).expect("fit");
        assert_eq!(out.scope, truncated);
        assert!(out.describe().contains("12000"), "got {}", out.describe());
    }

    // ── full_page_target ──────────────────────────────────────────────────────

    #[test]
    fn an_ordinary_article_is_captured_at_its_full_height() {
        assert_eq!(full_page_target(3000, 704), (3000, CaptureScope::FullPage));
    }

    /// A page shorter than the window is already entirely visible. Shrinking the
    /// WebView to it would photograph the same content in a smaller box.
    #[test]
    fn a_page_shorter_than_the_viewport_does_not_shrink_the_webview() {
        assert_eq!(full_page_target(200, 704), (704, CaptureScope::FullPage));
        assert_eq!(full_page_target(0, 704), (704, CaptureScope::FullPage));
    }

    /// The case this clamp exists for: an infinite-scroll feed reporting a
    /// scrollHeight that is both an unsafe surface size and, once scaled to the
    /// long-edge cap, too narrow to read anything off.
    #[test]
    fn an_endless_page_is_capped_and_the_cap_is_reported_not_hidden() {
        let (h, scope) = full_page_target(50_000, 704);
        assert_eq!(h, MAX_FULL_PAGE_HEIGHT);
        assert_eq!(
            scope,
            CaptureScope::FullPageTruncated {
                document_height: 50_000
            }
        );
    }

    /// Exactly at the cap is still the whole page — off-by-one here would label
    /// a complete capture as truncated and send the model hunting for content
    /// that is already in the image.
    #[test]
    fn a_page_exactly_at_the_cap_is_not_called_truncated() {
        assert_eq!(
            full_page_target(MAX_FULL_PAGE_HEIGHT, 704),
            (MAX_FULL_PAGE_HEIGHT, CaptureScope::FullPage),
        );
    }

    /// The cap is chosen so the delivered image is still legible as a layout.
    /// If `MAX_FULL_PAGE_HEIGHT` ever rises without `MAX_EDGE` moving, full-page
    /// captures quietly become unreadable slivers — this is the tripwire.
    #[test]
    fn a_capture_at_the_cap_is_still_wide_enough_to_read_as_a_layout() {
        let (w, h) = fit_within(1280, MAX_FULL_PAGE_HEIGHT, None);
        assert!(
            w >= 400,
            "a full-page capture at the cap arrives {w}x{h} — too narrow to use"
        );
    }

    #[test]
    fn bytes_that_are_not_a_png_are_reported_rather_than_panicking() {
        let err = fit_viewport(b"definitely not a PNG", &opts(ImageFormat::Png, None))
            .expect_err("should fail");
        assert!(err.contains("capture"), "got {err}");
    }
}
