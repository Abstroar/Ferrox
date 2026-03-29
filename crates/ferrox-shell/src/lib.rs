//! ferrox-shell — window, event loop, and browser chrome
//!
//! This is the outermost layer of ferrox. It:
//!   - Creates a winit window and runs the event loop
//!   - Draws the egui browser chrome (address bar, AI sidebar)
//!   - Blits the rendered frame to the screen via softbuffer
//!   - Orchestrates navigation and AI queries via tokio tasks

#[cfg(feature = "gpu")]
mod gpu;

use anyhow::Result;
#[cfg(not(feature = "gpu"))]
use std::num::NonZeroU32;
use std::sync::Arc;
use tokio::sync::mpsc;
use winit::{
    event::{ElementState, Event, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    keyboard::{Key, NamedKey},
    window::{CursorIcon, WindowBuilder},
};

// ── Constants ────────────────────────────────────────────────────────────────

const VIEWPORT_W: u32 = 1280;
const VIEWPORT_H: u32 = 800;
const TAB_H:      u32 = 28;  // height of the tab strip panel
const CHROME_H:   u32 = 48 + TAB_H; // toolbar + tab strip

// ── Nav result ───────────────────────────────────────────────────────────────

/// A clickable link region in the rendered page.
#[derive(Clone)]
struct LinkRegion {
    x:    f32,
    y:    f32,
    w:    f32,
    h:    f32,
    href: String,
}

/// An interactive form widget extracted from the page.
#[derive(Clone)]
struct FormWidget {
    x:          f32,
    y:          f32,
    w:          f32,
    h:          f32,
    kind:       FormWidgetKind,
    /// For <input>: the current text value (egui edits this live)
    value:      String,
    /// For <input type="search"/"text"> inside a <form>: the form's action URL
    form_action: Option<String>,
    /// name attribute (used to build query string)
    name:       String,
}

#[derive(Clone, PartialEq)]
enum FormWidgetKind {
    TextInput,
    SearchInput,
    Button,
    SubmitButton,
    Select(Vec<(String, String)>), // (value, display_text) pairs
    TextArea,
}

// ── Tab groups ────────────────────────────────────────────────────────────────

/// A named, coloured cluster of tabs within a profile session.
struct TabGroup {
    id:        usize,
    name:      String,
    /// Accent colour (RGB 0–255) shown on the group label in the tab strip.
    color:     [u8; 3],
    collapsed: bool,
}

/// Predefined palette — cycles when more groups are created than colours.
const GROUP_COLORS: &[[u8; 3]] = &[
    [0xe8, 0x3a, 0x3a],  // red
    [0xe8, 0x85, 0x1a],  // orange
    [0xe8, 0xd4, 0x1a],  // yellow
    [0x1a, 0xe8, 0x5a],  // green
    [0x1a, 0x8c, 0xe8],  // blue
    [0x8c, 0x1a, 0xe8],  // purple
    [0xe8, 0x1a, 0xa0],  // pink
];

struct NavResult {
    url:     String,
    title:   String,
    frame:   ferrox_render::Frame,
    text:    String,
    links:   Vec<LinkRegion>,
    widgets: Vec<FormWidget>,
    /// Cache metadata to store back on the main thread (url, etag, last_modified, body, content_type, max_age)
    cache_entry: Option<(String, Option<String>, Option<String>, Vec<u8>, String, Option<u32>)>,
    /// Decoded favicon RGBA pixels + dimensions, if found.
    favicon: Option<(Vec<u8>, u32, u32)>,
}

// ── Per-tab state ─────────────────────────────────────────────────────────────

struct TabState {
    url_input:    String,
    current_url:  String,
    page_title:   String,
    page_text:    String,
    frame:        Option<ferrox_render::Frame>,

    nav_tx: mpsc::UnboundedSender<NavResult>,
    nav_rx: mpsc::UnboundedReceiver<NavResult>,

    ai_tx: mpsc::UnboundedSender<String>,
    ai_rx: mpsc::UnboundedReceiver<String>,

    ai_input:     String,
    ai_response:  String,
    ai_loading:   bool,
    show_sidebar: bool,

    scroll_y: f32,
    links:    Vec<LinkRegion>,
    widgets:  Vec<FormWidget>,

    history:     Vec<String>,
    history_pos: usize,
    nav_loading: bool,
    focus_address_bar: bool,
    /// Decoded favicon RGBA + dimensions for setting the window icon.
    favicon: Option<(Vec<u8>, u32, u32)>,
    /// The group this tab belongs to, if any.
    group_id: Option<usize>,
}

impl TabState {
    fn new() -> Self {
        let (nav_tx, nav_rx) = mpsc::unbounded_channel();
        let (ai_tx,  ai_rx)  = mpsc::unbounded_channel();
        Self {
            url_input:    String::new(),
            current_url:  String::new(),
            page_title:   String::new(),
            page_text:    String::new(),
            frame:        None,
            nav_tx, nav_rx,
            ai_tx, ai_rx,
            ai_input:     String::new(),
            ai_response:  String::new(),
            ai_loading:   false,
            show_sidebar: false,
            scroll_y:     0.0,
            links:        Vec::new(),
            widgets:      Vec::new(),
            history:      Vec::new(),
            history_pos:  0,
            nav_loading:  false,
            focus_address_bar: false,
            favicon:      None,
            group_id:     None,
        }
    }

    fn title_short(&self) -> &str {
        if self.page_title.is_empty() {
            if self.current_url.is_empty() { "New Tab" } else { &self.current_url }
        } else {
            &self.page_title
        }
    }

    fn can_go_back(&self)    -> bool { self.history_pos > 0 }
    fn can_go_forward(&self) -> bool { self.history_pos + 1 < self.history.len() }

    fn navigate_push(
        &mut self,
        rt:    &tokio::runtime::Runtime,
        url:   String,
        cache: Option<ferrox_store::CachedResponse>,
    ) {
        self.history.truncate(self.history_pos + 1);
        if self.history.last().map(|u| u == &url).unwrap_or(false) {
            self.nav_loading = true;
            self.spawn_navigate(rt, url, cache);
            return;
        }
        self.history.push(url.clone());
        self.history_pos = self.history.len() - 1;
        self.nav_loading = true;
        self.spawn_navigate(rt, url, cache);
    }

    fn go_back(&mut self, rt: &tokio::runtime::Runtime, cache: Option<ferrox_store::CachedResponse>) {
        if self.can_go_back() {
            self.history_pos -= 1;
            let url = self.history[self.history_pos].clone();
            self.url_input   = url.clone();
            self.nav_loading = true;
            self.spawn_navigate(rt, url, cache);
        }
    }

    fn go_forward(&mut self, rt: &tokio::runtime::Runtime, cache: Option<ferrox_store::CachedResponse>) {
        if self.can_go_forward() {
            self.history_pos += 1;
            let url = self.history[self.history_pos].clone();
            self.url_input   = url.clone();
            self.nav_loading = true;
            self.spawn_navigate(rt, url, cache);
        }
    }

    fn reload(&mut self, rt: &tokio::runtime::Runtime) {
        if !self.current_url.is_empty() {
            self.nav_loading = true;
            self.spawn_navigate(rt, self.current_url.clone(), None); // bypass cache on reload
        }
    }

    fn spawn_navigate(
        &self,
        rt:    &tokio::runtime::Runtime,
        url:   String,
        cache: Option<ferrox_store::CachedResponse>,
    ) {
        let tx = self.nav_tx.clone();
        rt.spawn(async move {
            match fetch_and_render(&url, cache).await {
                Ok(result) => { let _ = tx.send(result); }
                Err(e) => {
                    tracing::error!("navigation failed: {e:#}");
                    let html = format!("<html><body><h1>Error</h1><p>{e}</p></body></html>");
                    if let Ok(net) = ferrox_net::NetClient::new() {
                        if let Ok(mut r) = render_html(&html, &url, &net).await {
                            r.cache_entry = None;
                            let _ = tx.send(r);
                        }
                    }
                }
            }
        });
    }

    fn ask_ai(&mut self, rt: &tokio::runtime::Runtime, question: String) {
        let tx      = self.ai_tx.clone();
        let context = self.page_text.clone();
        self.ai_loading = true;
        rt.spawn(async move {
            match ferrox_ai::AiClient::from_env() {
                Ok(client) => match client.ask(&context, &question).await {
                    Ok(reply) => { let _ = tx.send(reply); }
                    Err(e)    => { let _ = tx.send(format!("Error: {e:#}")); }
                },
                Err(e) => { let _ = tx.send(format!("AI not available: {e:#}")); }
            }
        });
    }

    fn poll(&mut self, store: &Option<ferrox_store::Store>) {
        while let Ok(result) = self.nav_rx.try_recv() {
            if let Some(s) = store {
                let _ = s.add_history(&result.url, Some(&result.title));
                if let Some((url, etag, lm, body, ct, max_age)) = &result.cache_entry {
                    let _ = s.cache_put(
                        url,
                        etag.as_deref(),
                        lm.as_deref(),
                        body,
                        ct,
                        *max_age,
                    );
                }
            }
            self.current_url = result.url;
            self.page_title  = result.title;
            self.page_text   = result.text;
            self.frame       = Some(result.frame);
            self.scroll_y    = 0.0;
            self.links       = result.links;
            self.widgets     = result.widgets;
            self.favicon     = result.favicon;
            self.nav_loading = false;
        }
        while let Ok(reply) = self.ai_rx.try_recv() {
            self.ai_response = reply;
            self.ai_loading  = false;
        }
    }
}

// ── Browser state ─────────────────────────────────────────────────────────────

struct BrowserState {
    rt:    tokio::runtime::Runtime,
    store: Option<ferrox_store::Store>,

    /// Active profile configuration. Controls theme, homepage, proxy, etc.
    profile: ferrox_config::ProfileConfig,

    tabs:       Vec<TabState>,
    active_tab: usize,

    /// Current mouse position in window coordinates
    mouse_x: f32,
    mouse_y: f32,

    alt_held:   bool,
    ctrl_held:  bool,
    shift_held: bool,

    /// Tab groups for this profile session.
    groups:        Vec<TabGroup>,
    next_group_id: usize,
    /// When `Some`, the tab strip shows an inline text field for naming a new group.
    group_input: Option<String>,
}

impl BrowserState {
    fn new(profile: ferrox_config::ProfileConfig) -> Result<Self> {
        let rt    = tokio::runtime::Runtime::new()?;
        let store = open_store_for_profile(&profile.name);
        Ok(Self {
            rt,
            store,
            profile,
            tabs:          vec![TabState::new()],
            active_tab:    0,
            mouse_x:       0.0,
            mouse_y:       0.0,
            alt_held:      false,
            ctrl_held:     false,
            shift_held:    false,
            groups:        Vec::new(),
            next_group_id: 0,
            group_input:   None,
        })
    }

    fn tab(&self)         -> &TabState     { &self.tabs[self.active_tab] }
    fn tab_mut(&mut self) -> &mut TabState { &mut self.tabs[self.active_tab] }

    fn new_tab(&mut self) {
        self.tabs.push(TabState::new());
        self.active_tab = self.tabs.len() - 1;
    }

    fn close_tab(&mut self) {
        if self.tabs.len() == 1 {
            self.tabs[0] = TabState::new();
            return;
        }
        self.tabs.remove(self.active_tab);
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
    }

    fn poll(&mut self) {
        let store = &self.store;
        for tab in &mut self.tabs {
            tab.poll(store);
        }
    }

    // ── Proxy methods so call sites don't need .tab_mut() everywhere ──────────

    fn can_go_back(&self)    -> bool { self.tab().can_go_back() }
    fn can_go_forward(&self) -> bool { self.tab().can_go_forward() }

    fn cache_get(&self, url: &str) -> Option<ferrox_store::CachedResponse> {
        self.store.as_ref().and_then(|s| s.cache_get(url).ok().flatten())
    }

    fn navigate_push(&mut self, url: String) {
        let cache = self.cache_get(&url);
        let i = self.active_tab;
        self.tabs[i].navigate_push(&self.rt, url, cache);
    }

    fn go_back(&mut self) {
        let back_url = self.tabs[self.active_tab].history
            .get(self.tabs[self.active_tab].history_pos.saturating_sub(1))
            .cloned();
        let cache = back_url.as_deref().and_then(|u| self.cache_get(u));
        let i = self.active_tab;
        self.tabs[i].go_back(&self.rt, cache);
    }

    fn go_forward(&mut self) {
        let fwd_url = self.tabs[self.active_tab].history
            .get(self.tabs[self.active_tab].history_pos + 1)
            .cloned();
        let cache = fwd_url.as_deref().and_then(|u| self.cache_get(u));
        let i = self.active_tab;
        self.tabs[i].go_forward(&self.rt, cache);
    }

    fn reload(&mut self) {
        let i = self.active_tab;
        self.tabs[i].reload(&self.rt);
    }

    fn ask_ai(&mut self, question: String) {
        let i = self.active_tab;
        self.tabs[i].ask_ai(&self.rt, question);
    }

    // ── Tab group management ──────────────────────────────────────────────────

    /// Create a new tab group with an auto-assigned colour. Returns the new group's ID.
    fn create_group(&mut self, name: &str) -> usize {
        let id    = self.next_group_id;
        let color = GROUP_COLORS[id % GROUP_COLORS.len()];
        self.groups.push(TabGroup { id, name: name.to_string(), color, collapsed: false });
        self.next_group_id += 1;
        id
    }

    /// Move a tab into a group (or remove it from any group when `group_id` is `None`).
    fn assign_tab_to_group(&mut self, tab_idx: usize, group_id: Option<usize>) {
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.group_id = group_id;
        }
    }
}

// ── Fetch + render pipeline ───────────────────────────────────────────────────

async fn fetch_and_render(
    raw_url: &str,
    cached:  Option<ferrox_store::CachedResponse>,
) -> Result<NavResult> {
    let net = ferrox_net::NetClient::new()?;

    // Check if cached response is still fresh (within max-age)
    if let Some(ref c) = cached {
        if ferrox_store::Store::cache_is_fresh(c) {
            tracing::debug!("cache hit (fresh, max-age): {raw_url}");
            let kind = content_kind_from_str(&c.content_type);
            let body = ferrox_net::Bytes::from(c.body.clone());
            let url = raw_url.to_string();

            let mut result = match kind {
                ferrox_net::ContentKind::Html | ferrox_net::ContentKind::PlainText =>
                    render_html(&String::from_utf8_lossy(&body), &url, &net).await?,
                ferrox_net::ContentKind::Pdf =>
                    render_pdf(&body, &url, &net).await?,
                _ => render_html(
                    "<html><body><p>Cannot display this content type.</p></body></html>",
                    &url, &net,
                ).await?,
            };
            result.cache_entry = None; // already cached, no need to re-store
            return Ok(result);
        }
    }

    // Conditional GET: send validators if we have a cached copy
    let (etag_hint, lm_hint) = cached.as_ref()
        .map(|c| (c.etag.as_deref(), c.last_modified.as_deref()))
        .unwrap_or((None, None));

    let resp = net.fetch_conditional(raw_url, etag_hint, lm_hint).await?;
    let url  = resp.url.to_string();
    let resp_max_age = resp.max_age;

    // Download detection: Content-Disposition: attachment
    if let Some(cd) = &resp.content_disposition {
        if cd.trim_start().to_lowercase().starts_with("attachment") {
            return handle_download(&url, cd, &resp.body, &net).await;
        }
    }

    // 304 Not Modified — use cached body
    let (body, kind, etag_out, lm_out) = if resp.status == ferrox_net::StatusCode::NOT_MODIFIED {
        if let Some(c) = cached {
            tracing::debug!("cache hit (304): {url}");
            let kind = content_kind_from_str(&c.content_type);
            (ferrox_net::Bytes::from(c.body), kind, c.etag, c.last_modified)
        } else {
            let r2 = net.fetch(raw_url).await?;
            (r2.body, r2.kind, r2.etag, r2.last_modified)
        }
    } else {
        (resp.body, resp.kind, resp.etag, resp.last_modified)
    };

    // Build cache entry if the server sent validators or max-age
    let cache_entry: Option<(String, Option<String>, Option<String>, Vec<u8>, String, Option<u32>)> =
        if etag_out.is_some() || lm_out.is_some() || resp_max_age.is_some() {
            let ct = kind_to_mime(&kind);
            Some((url.clone(), etag_out, lm_out, body.to_vec(), ct, resp_max_age))
        } else {
            None
        };

    let mut result = match kind {
        ferrox_net::ContentKind::Html | ferrox_net::ContentKind::PlainText =>
            render_html(&String::from_utf8_lossy(&body), &url, &net).await?,
        ferrox_net::ContentKind::Pdf =>
            render_pdf(&body, &url, &net).await?,
        _ => render_html(
            "<html><body><p>Cannot display this content type.</p></body></html>",
            &url,
            &net,
        ).await?,
    };

    result.cache_entry = cache_entry;
    Ok(result)
}

/// Handle a download by saving the response body to the user's Downloads folder.
async fn handle_download(
    url: &str,
    content_disposition: &str,
    body: &ferrox_net::Bytes,
    net: &ferrox_net::NetClient,
) -> Result<NavResult> {
    // Extract filename from Content-Disposition header or URL
    let filename = extract_download_filename(content_disposition, url);

    // Save to Downloads directory
    let download_dir = download_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let path = download_dir.join(&filename);
    tokio::fs::write(&path, body).await?;

    tracing::info!("downloaded {} to {}", filename, path.display());

    // Render a confirmation page
    let html = format!(
        "<html><body style='font-family: sans-serif; padding: 40px;'>\
         <h2>Download complete</h2>\
         <p>Saved <b>{}</b> ({} bytes) to:</p>\
         <p><code>{}</code></p>\
         </body></html>",
        filename, body.len(), path.display()
    );
    render_html(&html, url, net).await
}

/// Extract a filename from Content-Disposition or fall back to the URL path.
fn extract_download_filename(cd: &str, url: &str) -> String {
    // Try filename="..." or filename=...
    if let Some(pos) = cd.to_lowercase().find("filename=") {
        let rest = &cd[pos + 9..];
        let name = if rest.starts_with('"') {
            rest[1..].split('"').next().unwrap_or("download")
        } else {
            rest.split(';').next().unwrap_or("download").trim()
        };
        if !name.is_empty() {
            return name.to_string();
        }
    }
    // Fall back to URL path
    url::Url::parse(url).ok()
        .and_then(|u| u.path_segments()?.last().map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "download".to_string())
}

fn content_kind_from_str(ct: &str) -> ferrox_net::ContentKind {
    let lower = ct.to_lowercase();
    if lower.contains("text/html")       { ferrox_net::ContentKind::Html }
    else if lower.contains("application/pdf") { ferrox_net::ContentKind::Pdf }
    else if lower.contains("text/plain") { ferrox_net::ContentKind::PlainText }
    else if lower.contains("image/")     {
        let sub = lower.split('/').nth(1).unwrap_or("png").to_string();
        ferrox_net::ContentKind::Image(sub)
    } else {
        ferrox_net::ContentKind::Other(ct.to_string())
    }
}

fn kind_to_mime(kind: &ferrox_net::ContentKind) -> String {
    match kind {
        ferrox_net::ContentKind::Html      => "text/html".into(),
        ferrox_net::ContentKind::Pdf       => "application/pdf".into(),
        ferrox_net::ContentKind::PlainText => "text/plain".into(),
        ferrox_net::ContentKind::Image(s)  => format!("image/{s}"),
        ferrox_net::ContentKind::Other(s)  => s.clone(),
    }
}

async fn render_pdf(body: &[u8], url: &str, net: &ferrox_net::NetClient) -> Result<NavResult> {
    let doc   = ferrox_pdf::PdfDocument::from_bytes(body)?;
    let title = doc.title().unwrap_or_else(|| "PDF Document".into());

    // Try pdfium pixel rendering first; fall back to lopdf text extraction.
    let page_count = doc.page_count();
    let mut rendered_pages: Vec<ferrox_pdf::RenderedPage> = Vec::new();
    let mut pdfium_ok = false;

    if page_count > 0 {
        // Attempt to render the first page — if it succeeds, render all.
        match doc.render_page(0, 1.5) {
            Ok(first) => {
                pdfium_ok = true;
                rendered_pages.push(first);
                for i in 1..page_count {
                    match doc.render_page(i, 1.5) {
                        Ok(p) => rendered_pages.push(p),
                        Err(e) => { tracing::warn!("pdfium page {i} failed: {e}"); break; }
                    }
                }
            }
            Err(e) => {
                tracing::debug!("pdfium not available ({e}), falling back to lopdf text");
            }
        }
    }

    let text = {
        let pages = doc.extract_text()?;
        pages.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n\n")
    };

    if pdfium_ok && !rendered_pages.is_empty() {
        // Composite all pages vertically into one tall Frame
        let page_w   = rendered_pages.iter().map(|p| p.width).max().unwrap_or(VIEWPORT_W);
        let total_h  = rendered_pages.iter().map(|p| p.height + 8).sum::<u32>();
        let frame_w  = page_w.max(VIEWPORT_W);
        let frame_h  = total_h.max(VIEWPORT_H);

        let mut pixels = vec![255u8; (frame_w * frame_h * 4) as usize];
        let mut y_off: u32 = 0;
        for page in &rendered_pages {
            let src_stride = page.width * 4;
            let dst_stride = frame_w  * 4;
            let copy_w = page.width.min(frame_w);
            for row in 0..page.height {
                let src_start = (row * src_stride) as usize;
                let dst_start = ((y_off + row) * dst_stride) as usize;
                let len = (copy_w * 4) as usize;
                pixels[dst_start..dst_start + len]
                    .copy_from_slice(&page.pixels[src_start..src_start + len]);
            }
            y_off += page.height + 8; // 8px gap between pages
        }

        let frame = ferrox_render::Frame { width: frame_w, height: frame_h, pixels };
        return Ok(NavResult {
            url:   url.to_string(),
            title,
            frame,
            text,
            links:       Vec::new(),
            widgets:     Vec::new(),
            cache_entry: None,
            favicon:     None,
        });
    }

    // Fallback: render extracted text as HTML
    let safe_text = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let html  = format!("<html><body><h1>{title}</h1><pre>{safe_text}</pre></body></html>");
    let mut r = render_html(&html, url, net).await?;
    r.title       = title;
    r.text        = text;
    r.cache_entry = None;
    Ok(r)
}

async fn render_html(html: &str, url: &str, net: &ferrox_net::NetClient) -> Result<NavResult> {
    let dom = ferrox_dom::parse(html)?;

    // Collect CSS from all sources, in order (later rules override earlier ones):
    //   1. Browser default styles
    //   2. Inline <style> tags in the document
    //   3. External <link rel="stylesheet"> files
    let mut css = browser_default_css().to_string();

    collect_inline_styles(&dom, &mut css);
    collect_external_styles(&dom, url, net, &mut css).await;

    let stylesheet  = ferrox_style::parse_css(&css)?;
    let mut boxes   = ferrox_layout::layout(&dom, &stylesheet, VIEWPORT_W as f32);
    fetch_images(&mut boxes, url, net).await;
    let renderer    = ferrox_render::Renderer::new(VIEWPORT_W, VIEWPORT_H);
    let frame       = renderer.paint(&boxes)?;
    let text       = extract_text(&dom);
    let title      = find_title(&dom).unwrap_or_else(|| url.to_string());

    // Extract clickable link regions from layout boxes
    let links = extract_links(&boxes, url);

    // Extract interactive form widgets from the DOM + layout
    let widgets = extract_form_widgets(&dom, &boxes, url);

    // Fetch favicon if present
    let favicon = fetch_favicon(&dom, url, net).await;

    Ok(NavResult { url: url.to_string(), title, frame, text, links, widgets, cache_entry: None, favicon })
}

/// Fetch and decode all `<img>` boxes and background-image boxes in parallel, injecting RGBA pixels.
async fn fetch_images(
    boxes:    &mut Vec<ferrox_layout::LayoutBox>,
    base_url: &str,
    net:      &ferrox_net::NetClient,
) {
    // Collect (index, absolute_url, is_bg) for each box that has an image to fetch
    let tasks: Vec<(usize, String, bool)> = boxes.iter().enumerate()
        .filter_map(|(i, b)| {
            if b.tag == "img" {
                let src = b.image_src.as_ref()?;
                let abs = resolve_url(base_url, src).unwrap_or_else(|| src.clone());
                return Some((i, abs, false));
            }
            if let Some(src) = b.bg_image_src.as_ref() {
                let abs = resolve_url(base_url, src).unwrap_or_else(|| src.clone());
                return Some((i, abs, true));
            }
            None
        })
        .collect();

    if tasks.is_empty() { return; }

    // Fetch all images concurrently
    let fetches: Vec<_> = tasks.iter()
        .map(|(_, abs_url, _)| net.fetch(abs_url))
        .collect();

    let results = futures::future::join_all(fetches).await;

    for ((idx, _, is_bg), result) in tasks.iter().zip(results) {
        let resp = match result {
            Ok(r)  => r,
            Err(e) => { tracing::warn!("image fetch failed: {e}"); continue; }
        };

        // Decode with the `image` crate
        let decoded = match image::load_from_memory(&resp.body) {
            Ok(img) => img,
            Err(e)  => { tracing::warn!("image decode failed: {e}"); continue; }
        };

        let rgba   = decoded.to_rgba8();
        let iw     = rgba.width();
        let ih     = rgba.height();
        let pixels = Arc::new(rgba.into_raw());

        let b = &mut boxes[*idx];
        if *is_bg {
            b.bg_image_pixels = Some(pixels);
            b.bg_image_w      = iw;
            b.bg_image_h      = ih;
        } else {
            b.image_pixels = Some(pixels);
            b.image_w      = iw;
            b.image_h      = ih;
        }
    }
}

/// Build link regions from layout boxes that carry an href.
fn extract_links(boxes: &[ferrox_layout::LayoutBox], base_url: &str) -> Vec<LinkRegion> {
    boxes.iter()
        .filter_map(|b| {
            let href = b.href.as_ref()?;
            let abs = resolve_url(base_url, href).unwrap_or_else(|| href.clone());
            Some(LinkRegion { x: b.x, y: b.y, w: b.width, h: b.height, href: abs })
        })
        .collect()
}

/// Walk the DOM and collect form widgets with their approximate positions.
/// We match each found input/button to a layout box by tag + occurrence order.
fn extract_form_widgets(
    dom:     &ferrox_dom::Node,
    boxes:   &[ferrox_layout::LayoutBox],
    base_url: &str,
) -> Vec<FormWidget> {
    let mut result = Vec::new();
    // Collect form actions (action attr, or current URL as fallback)
    let mut forms: Vec<Option<String>> = Vec::new();
    collect_forms(dom, base_url, &mut forms);
    let default_action = forms.first().and_then(|a| a.clone());

    // Walk DOM for input/button, match to layout boxes
    let mut input_idx  = 0usize; // how many inputs we've seen
    let mut button_idx = 0usize;
    collect_form_widgets_inner(
        dom, boxes, &default_action,
        &mut input_idx, &mut button_idx, &mut result,
    );
    result
}

fn collect_forms(node: &ferrox_dom::Node, base_url: &str, out: &mut Vec<Option<String>>) {
    match node {
        ferrox_dom::Node::Element { tag, attrs, children, .. } => {
            if tag == "form" {
                let action = attrs.iter().find(|(k, _)| k == "action")
                    .map(|(_, v)| v.as_str())
                    .filter(|v| !v.is_empty())
                    .and_then(|v| resolve_url(base_url, v));
                out.push(action);
            }
            for child in children { collect_forms(child, base_url, out); }
        }
        ferrox_dom::Node::Document(children) => {
            for child in children { collect_forms(child, base_url, out); }
        }
        _ => {}
    }
}

fn collect_form_widgets_inner(
    node:       &ferrox_dom::Node,
    boxes:      &[ferrox_layout::LayoutBox],
    form_action: &Option<String>,
    input_idx:  &mut usize,
    button_idx: &mut usize,
    out:        &mut Vec<FormWidget>,
) {
    match node {
        ferrox_dom::Node::Element { tag, attrs, children, .. } => {
            if tag == "input" {
                let input_type = attrs.iter().find(|(k, _)| k == "type")
                    .map(|(_, v)| v.to_lowercase())
                    .unwrap_or_else(|| "text".into());
                let name = attrs.iter().find(|(k, _)| k == "name")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                let value = attrs.iter().find(|(k, _)| k == "value")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();

                let kind = match input_type.as_str() {
                    "search" => FormWidgetKind::SearchInput,
                    "submit" => FormWidgetKind::SubmitButton,
                    _        => FormWidgetKind::TextInput,
                };

                // Find the nth input box in the layout
                let box_pos = boxes.iter()
                    .filter(|b| b.tag == "input")
                    .nth(*input_idx);
                *input_idx += 1;

                let (x, y, w, h) = box_pos
                    .map(|b| (b.x, b.y, b.width.max(200.0), b.height.max(28.0)))
                    .unwrap_or((0.0, 0.0, 200.0, 28.0));

                out.push(FormWidget { x, y, w, h, kind, value, form_action: form_action.clone(), name });
            } else if tag == "button" {
                let btn_type = attrs.iter().find(|(k, _)| k == "type")
                    .map(|(_, v)| v.to_lowercase())
                    .unwrap_or_else(|| "submit".into());
                let kind = if btn_type == "submit" { FormWidgetKind::SubmitButton } else { FormWidgetKind::Button };
                let name = attrs.iter().find(|(k, _)| k == "name")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();

                let box_pos = boxes.iter()
                    .filter(|b| b.tag == "button")
                    .nth(*button_idx);
                *button_idx += 1;

                let (x, y, w, h) = box_pos
                    .map(|b| (b.x, b.y, b.width.max(80.0), b.height.max(28.0)))
                    .unwrap_or((0.0, 0.0, 80.0, 28.0));

                out.push(FormWidget { x, y, w, h, kind, value: String::new(), form_action: form_action.clone(), name });
            } else if tag == "select" {
                let name = attrs.iter().find(|(k, _)| k == "name")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();

                // Collect <option> children
                let mut options: Vec<(String, String)> = Vec::new();
                collect_select_options(children, &mut options);

                let first_value = options.first().map(|(v, _)| v.clone()).unwrap_or_default();

                let box_pos = boxes.iter()
                    .filter(|b| b.tag == "select")
                    .nth(*input_idx);

                let (x, y, w, h) = box_pos
                    .map(|b| (b.x, b.y, b.width.max(150.0), b.height.max(28.0)))
                    .unwrap_or((0.0, 0.0, 150.0, 28.0));

                out.push(FormWidget {
                    x, y, w, h,
                    kind: FormWidgetKind::Select(options),
                    value: first_value,
                    form_action: form_action.clone(),
                    name,
                });
                return; // don't recurse into <option> children
            } else if tag == "textarea" {
                let name = attrs.iter().find(|(k, _)| k == "name")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                let value = children.iter()
                    .filter_map(|c| if let ferrox_dom::Node::Text(t) = c { Some(t.as_str()) } else { None })
                    .collect::<Vec<_>>().join("");

                let box_pos = boxes.iter()
                    .filter(|b| b.tag == "textarea")
                    .nth(*input_idx);

                let (x, y, w, h) = box_pos
                    .map(|b| (b.x, b.y, b.width.max(200.0), b.height.max(60.0)))
                    .unwrap_or((0.0, 0.0, 200.0, 60.0));

                out.push(FormWidget {
                    x, y, w, h,
                    kind: FormWidgetKind::TextArea,
                    value,
                    form_action: form_action.clone(),
                    name,
                });
                return;
            }
            for child in children {
                collect_form_widgets_inner(child, boxes, form_action, input_idx, button_idx, out);
            }
        }
        ferrox_dom::Node::Document(children) => {
            for child in children {
                collect_form_widgets_inner(child, boxes, form_action, input_idx, button_idx, out);
            }
        }
        _ => {}
    }
}

/// Collect (value, display_text) pairs from <option> elements inside a <select>.
fn collect_select_options(children: &[ferrox_dom::Node], out: &mut Vec<(String, String)>) {
    for child in children {
        if let ferrox_dom::Node::Element { tag, attrs, children: sub, .. } = child {
            if tag == "option" {
                let value = attrs.iter().find(|(k, _)| k == "value")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                let display = sub.iter()
                    .filter_map(|c| if let ferrox_dom::Node::Text(t) = c { Some(t.trim()) } else { None })
                    .collect::<Vec<_>>().join("");
                let display = if display.is_empty() { value.clone() } else { display };
                out.push((value, display));
            } else if tag == "optgroup" {
                collect_select_options(sub, out);
            }
        }
    }
}

/// Minimal browser default stylesheet — the styles every browser applies
/// before any page CSS. Gives headings their size, paragraphs their margins, etc.
fn browser_default_css() -> &'static str {
    r#"
    body    { display: block; margin-top: 8px; margin-right: 8px;
              margin-bottom: 8px; margin-left: 8px; font-size: 16px; color: black; }
    h1      { display: block; font-size: 32px; font-weight: 700;
              margin-top: 21px; margin-bottom: 21px; line-height: 1.2; }
    h2      { display: block; font-size: 24px; font-weight: 700;
              margin-top: 19px; margin-bottom: 19px; line-height: 1.2; }
    h3      { display: block; font-size: 18px; font-weight: 700;
              margin-top: 16px; margin-bottom: 16px; line-height: 1.3; }
    h4      { display: block; font-size: 16px; font-weight: 700;
              margin-top: 14px; margin-bottom: 14px; line-height: 1.3; }
    h5      { display: block; font-size: 13px; font-weight: 700;
              margin-top: 12px; margin-bottom: 12px; line-height: 1.4; }
    h6      { display: block; font-size: 10px; font-weight: 700;
              margin-top: 10px; margin-bottom: 10px; line-height: 1.4; }
    p       { display: block; margin-top: 16px; margin-bottom: 16px;
              line-height: 1.5; }
    div     { display: block; }
    article { display: block; }
    section { display: block; }
    header  { display: block; }
    footer  { display: block; }
    main    { display: block; }
    nav     { display: block; }
    aside   { display: block; }
    ul, ol  { display: block; margin-top: 16px; margin-bottom: 16px;
              margin-left: 40px; }
    ul      { list-style-type: disc; }
    ol      { list-style-type: decimal; }
    li      { display: block; }
    pre     { display: block; font-size: 14px;
              margin-top: 16px; margin-bottom: 16px; line-height: 1.5; }
    a       { display: inline; color: blue; text-decoration: underline; cursor: pointer; }
    strong, b { display: inline; font-weight: 700; }
    em, i   { display: inline; }
    span    { display: inline; }
    code    { display: inline; font-size: 14px; }
    small   { display: inline; font-size: 12px; }
    table   { display: table; border-width: 1px; border-color: #cccccc;
              margin-top: 8px; margin-bottom: 8px; }
    tr      { display: table-row; }
    td, th  { display: table-cell; padding-top: 4px; padding-right: 8px;
              padding-bottom: 4px; padding-left: 8px; }
    th      { font-weight: 700; }
    caption { display: block; text-align: center; font-weight: 700;
              margin-bottom: 4px; }
    thead, tbody, tfoot { display: block; }
    del, s  { display: inline; text-decoration: line-through; }
    select  { display: inline-block; width: 150px; height: 28px; }
    textarea { display: block; width: 300px; height: 80px; }
    input   { display: inline-block; height: 28px; }
    "#
}

/// Walk the DOM and append the text content of every `<style>` element to `css`.
fn collect_inline_styles(node: &ferrox_dom::Node, css: &mut String) {
    match node {
        ferrox_dom::Node::Element { tag, children, .. } if tag == "style" => {
            for child in children {
                if let ferrox_dom::Node::Text(t) = child {
                    css.push('\n');
                    css.push_str(t);
                }
            }
        }
        ferrox_dom::Node::Document(children) |
        ferrox_dom::Node::Element { children, .. } => {
            for child in children {
                collect_inline_styles(child, css);
            }
        }
        _ => {}
    }
}

/// Walk the DOM, find `<link rel="stylesheet" href="...">` elements,
/// fetch each one, and append the result to `css`.
async fn collect_external_styles(
    node:   &ferrox_dom::Node,
    base:   &str,
    net:    &ferrox_net::NetClient,
    css:    &mut String,
) {
    let links = collect_stylesheet_urls(node, base);
    for href in links {
        match net.fetch(&href).await {
            Ok(resp) => {
                css.push('\n');
                css.push_str(&resp.text());
                tracing::debug!("loaded stylesheet: {href}");
            }
            Err(e) => {
                tracing::warn!("failed to fetch stylesheet {href}: {e}");
            }
        }
    }
}

/// Collect all `<link rel="stylesheet" href="...">` URLs, resolved to absolute.
fn collect_stylesheet_urls(node: &ferrox_dom::Node, base: &str) -> Vec<String> {
    let mut urls = Vec::new();
    collect_stylesheet_urls_inner(node, base, &mut urls);
    urls
}

fn collect_stylesheet_urls_inner(
    node: &ferrox_dom::Node,
    base: &str,
    out:  &mut Vec<String>,
) {
    match node {
        ferrox_dom::Node::Element { tag, attrs, children, .. } => {
            if tag == "link" {
                let rel  = attrs.iter().find(|(k,_)| k == "rel") .map(|(_,v)| v.as_str()).unwrap_or("");
                let href = attrs.iter().find(|(k,_)| k == "href").map(|(_,v)| v.as_str()).unwrap_or("");
                if rel.eq_ignore_ascii_case("stylesheet") && !href.is_empty() {
                    if let Some(abs) = resolve_url(base, href) {
                        out.push(abs);
                    }
                }
            }
            for child in children {
                collect_stylesheet_urls_inner(child, base, out);
            }
        }
        ferrox_dom::Node::Document(children) => {
            for child in children {
                collect_stylesheet_urls_inner(child, base, out);
            }
        }
        _ => {}
    }
}

/// Resolve a potentially relative URL against a base URL.
fn resolve_url(base: &str, href: &str) -> Option<String> {
    // Already absolute
    if href.starts_with("http://") || href.starts_with("https://") || href.starts_with("file://") {
        return Some(href.to_string());
    }
    // Protocol-relative  //example.com/foo.css
    if href.starts_with("//") {
        let scheme = if base.starts_with("https") { "https:" } else { "http:" };
        return Some(format!("{scheme}{href}"));
    }
    // Parse base URL for origin + path
    let base_url = url::Url::parse(base).ok()?;
    let resolved = base_url.join(href).ok()?;
    Some(resolved.to_string())
}

fn extract_text(node: &ferrox_dom::Node) -> String {
    match node {
        ferrox_dom::Node::Document(children) |
        ferrox_dom::Node::Element { children, .. } =>
            children.iter().map(extract_text).collect::<Vec<_>>().join(" "),
        ferrox_dom::Node::Text(t) => t.trim().to_string(),
        _ => String::new(),
    }
}

fn find_title(node: &ferrox_dom::Node) -> Option<String> {
    match node {
        ferrox_dom::Node::Element { tag, children, .. } if tag == "title" => {
            let t = children.iter().map(extract_text).collect::<Vec<_>>().join("").trim().to_string();
            if t.is_empty() { None } else { Some(t) }
        }
        ferrox_dom::Node::Document(children) |
        ferrox_dom::Node::Element { children, .. } =>
            children.iter().find_map(find_title),
        _ => None,
    }
}

/// Find a favicon href from `<link rel="icon" href="...">` or `<link rel="shortcut icon" ...>`.
fn find_favicon_href(node: &ferrox_dom::Node) -> Option<String> {
    match node {
        ferrox_dom::Node::Element { tag, attrs, children, .. } => {
            if tag == "link" {
                let rel = attrs.iter().find(|(k, _)| k == "rel").map(|(_, v)| v.as_str()).unwrap_or("");
                if rel.contains("icon") {
                    if let Some((_, href)) = attrs.iter().find(|(k, _)| k == "href") {
                        if !href.is_empty() {
                            return Some(href.clone());
                        }
                    }
                }
            }
            children.iter().find_map(find_favicon_href)
        }
        ferrox_dom::Node::Document(children) => children.iter().find_map(find_favicon_href),
        _ => None,
    }
}

/// Fetch and decode the favicon from the DOM, returning RGBA pixels + dimensions.
async fn fetch_favicon(
    dom:      &ferrox_dom::Node,
    base_url: &str,
    net:      &ferrox_net::NetClient,
) -> Option<(Vec<u8>, u32, u32)> {
    let href = find_favicon_href(dom)?;
    let abs  = resolve_url(base_url, &href).unwrap_or(href);
    let resp = net.fetch(&abs).await.ok()?;
    let decoded = image::load_from_memory(&resp.body).ok()?;
    let rgba = decoded.to_rgba8();
    Some((rgba.clone().into_raw(), rgba.width(), rgba.height()))
}

// ── Storage helpers ───────────────────────────────────────────────────────────

fn open_store_for_profile(profile_name: &str) -> Option<ferrox_store::Store> {
    let path = ferrox_config::db_path(profile_name).ok()?;
    // Ensure the profile directory exists before opening the DB.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    match ferrox_store::Store::open(&path) {
        Ok(s)  => { tracing::info!("store opened at {}", path.display()); Some(s) }
        Err(e) => { tracing::warn!("could not open store: {e}"); None }
    }
}

fn download_dir() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "windows")]
    {
        // USERPROFILE\Downloads
        std::env::var("USERPROFILE").ok().map(|d| std::path::PathBuf::from(d).join("Downloads"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var("HOME").ok().map(|h| std::path::PathBuf::from(h).join("Downloads"))
    }
}

// ── Theme engine ──────────────────────────────────────────────────────────────

/// Translate a profile's `ThemeConfig` into egui `Visuals` so the chrome
/// reflects the active profile's colors.
fn build_visuals(theme: &ferrox_config::ThemeConfig) -> egui::Visuals {
    let bg  = theme.background_rgb();
    let pri = theme.primary_rgb();

    // Pick light or dark base from background luminance.
    let lum = 0.299 * bg[0] as f32 + 0.587 * bg[1] as f32 + 0.114 * bg[2] as f32;
    let mut vis = if lum > 128.0 { egui::Visuals::light() } else { egui::Visuals::dark() };

    let bg_color  = egui::Color32::from_rgb(bg[0],  bg[1],  bg[2]);
    let pri_color = egui::Color32::from_rgb(pri[0], pri[1], pri[2]);

    vis.panel_fill  = bg_color;
    vis.window_fill = bg_color;
    vis.selection.bg_fill      = pri_color.linear_multiply(0.5);
    vis.widgets.active.bg_fill  = pri_color;
    vis.widgets.hovered.bg_fill = pri_color.linear_multiply(0.7);

    vis
}

// ── egui chrome ───────────────────────────────────────────────────────────────

fn draw_chrome(ctx: &egui::Context, state: &mut BrowserState) {
    ctx.set_visuals(build_visuals(&state.profile.theme));

    egui::TopBottomPanel::top("toolbar").exact_height(CHROME_H as f32).show(ctx, |ui| {
        ui.horizontal_centered(|ui| {
            // Back / Forward
            if ui.add_enabled(state.can_go_back(), egui::Button::new("◀")).clicked() {
                state.go_back();
            }
            if ui.add_enabled(state.can_go_forward(), egui::Button::new("▶")).clicked() {
                state.go_forward();
            }
            ui.separator();
            let label = if state.tab().show_sidebar { "AI ▶" } else { "AI ◀" };
            if ui.button(label).clicked() { state.tab_mut().show_sidebar = !state.tab().show_sidebar; }
            ui.separator();
            // Address bar — request focus when Ctrl+L was pressed
            let tab = state.tab_mut();
            let mut addr_edit = egui::TextEdit::singleline(&mut tab.url_input)
                .hint_text("Enter URL…")
                .desired_width(ui.available_width() - 70.0);
            if tab.focus_address_bar {
                addr_edit = addr_edit.cursor_at_end(true);
            }
            let resp = ui.add(addr_edit);
            if tab.focus_address_bar {
                resp.request_focus();
                tab.focus_address_bar = false;
            }

            // Go button or spinner
            if tab.nav_loading {
                ui.spinner();
                ctx.request_repaint();
            } else {
                let go    = ui.button("Go").clicked();
                let enter = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                if go || enter {
                    let raw = state.tab().url_input.clone();
                    if !raw.is_empty() {
                        let url = if raw.starts_with("http://")
                            || raw.starts_with("https://")
                            || raw.starts_with("file://")
                        {
                            raw
                        } else if !raw.contains('.') {
                            format!("https://{raw}.com")
                        } else {
                            format!("https://{raw}")
                        };
                        state.tab_mut().url_input = url.clone();
                        state.navigate_push(url);
                    }
                }
            }
        });
    });

    // ── Tab strip ─────────────────────────────────────────────────────────────
    egui::TopBottomPanel::top("tabstrip").exact_height(28.0).show(ctx, |ui| {
        ui.horizontal(|ui| {
            // Collect mutations to apply after rendering (avoids borrow conflicts).
            let mut activate_idx:  Option<usize> = None;
            let mut close_idx:     Option<usize> = None;
            let mut toggle_group:  Option<usize> = None;

            // Snapshot groups to avoid holding an immutable borrow while we mutate later.
            let group_snapshots: Vec<(usize, String, [u8; 3], bool)> = state.groups.iter()
                .map(|g| (g.id, g.name.clone(), g.color, g.collapsed))
                .collect();

            let n = state.tabs.len();

            // ── Grouped tabs ──────────────────────────────────────────────────
            for (gid, gname, gcolor, gcollapsed) in &group_snapshots {
                let [r, g_c, b] = *gcolor;
                let col   = egui::Color32::from_rgb(r, g_c, b);
                let arrow = if *gcollapsed { "▶" } else { "▼" };
                let lbl   = egui::RichText::new(format!("{arrow} {gname}")).color(col).small();
                if ui.small_button(lbl).on_hover_text("Click to collapse/expand group").clicked() {
                    toggle_group = Some(*gid);
                }

                if !gcollapsed {
                    let tab_indices: Vec<usize> = state.tabs.iter().enumerate()
                        .filter(|(_, t)| t.group_id == Some(*gid))
                        .map(|(i, _)| i)
                        .collect();
                    for i in tab_indices {
                        let title = state.tabs[i].title_short().chars().take(16).collect::<String>();
                        let label = if state.tabs[i].nav_loading { format!("⏳ {title}") } else { title };
                        if ui.selectable_label(i == state.active_tab, &label).clicked() {
                            activate_idx = Some(i);
                        }
                        if n > 1 && ui.small_button("⊗").clicked() {
                            close_idx = Some(i);
                            break;
                        }
                    }
                }
                ui.separator();
            }

            // ── Ungrouped tabs ────────────────────────────────────────────────
            let ungrouped: Vec<usize> = state.tabs.iter().enumerate()
                .filter(|(_, t)| t.group_id.is_none())
                .map(|(i, _)| i)
                .collect();
            for i in ungrouped {
                let title = state.tabs[i].title_short().chars().take(20).collect::<String>();
                let label = if state.tabs[i].nav_loading { format!("⏳ {title}") } else { title };
                if ui.selectable_label(i == state.active_tab, &label).clicked() {
                    activate_idx = Some(i);
                }
                if n > 1 && ui.small_button("⊗").clicked() {
                    close_idx = Some(i);
                    break;
                }
            }

            if ui.small_button("＋").clicked() {
                state.new_tab();
            }

            // ── Group creation button / inline input ──────────────────────────
            if let Some(ref mut name) = state.group_input {
                let resp = ui.add(
                    egui::TextEdit::singleline(name)
                        .hint_text("Group name…")
                        .desired_width(100.0),
                );
                resp.request_focus();
                let enter  = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
                if enter {
                    let n = name.trim().to_string();
                    if !n.is_empty() {
                        let gid = state.create_group(&n);
                        let ai  = state.active_tab;
                        state.assign_tab_to_group(ai, Some(gid));
                    }
                    state.group_input = None;
                } else if escape {
                    state.group_input = None;
                }
            } else {
                let btn = ui.small_button("⊞").on_hover_text("Add current tab to a new group  (Ctrl+Shift+G)");
                if btn.clicked() {
                    state.group_input = Some(String::new());
                }
            }

            // ── Apply deferred mutations ──────────────────────────────────────
            if let Some(i) = activate_idx { state.active_tab = i; }
            if let Some(id) = toggle_group {
                if let Some(g) = state.groups.iter_mut().find(|g| g.id == id) {
                    g.collapsed = !g.collapsed;
                }
            }
            if let Some(i) = close_idx {
                state.tabs[i].group_id = None;
                state.active_tab = i;
                state.close_tab();
            }
        });
    });

    if state.tab().show_sidebar {
        egui::SidePanel::right("ai_sidebar").min_width(300.0).max_width(500.0).show(ctx, |ui| {
            ui.heading("Claude AI");
            ui.separator();
            let page_title = state.tab().page_title.clone();
            if !page_title.is_empty() {
                ui.label(format!("Page: {page_title}"));
                ui.separator();
            }
            let ir = ui.add(
                egui::TextEdit::singleline(&mut state.tab_mut().ai_input)
                    .hint_text("Ask about this page…")
                    .desired_width(ui.available_width()),
            );
            let ask   = ui.button("Ask").clicked();
            let enter = ir.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
            let (ai_ready, q) = {
                let t = state.tab();
                (!t.ai_input.is_empty() && !t.ai_loading, t.ai_input.clone())
            };
            if (ask || enter) && ai_ready {
                state.tab_mut().ai_input.clear();
                state.ask_ai(q);
            }
            ui.separator();
            let tab = state.tab();
            if tab.ai_loading {
                ui.spinner();
                ui.label("Asking Claude…");
            } else if !tab.ai_response.is_empty() {
                let resp = tab.ai_response.clone();
                egui::ScrollArea::vertical().show(ui, |ui| { ui.label(&resp); });
            } else {
                ui.label("No response yet.");
            }
        });
    }

    egui::TopBottomPanel::bottom("statusbar").exact_height(20.0).show(ctx, |ui| {
        ui.horizontal(|ui| {
            let url = &state.tab().current_url;
            if url.is_empty() { ui.label("Ready"); }
            else { ui.label(url.as_str()); }
        });
    });
}

// ── Page widget overlay ───────────────────────────────────────────────────────

/// Renders interactive egui widgets (inputs, buttons) on top of the page frame
/// at the pixel positions computed by the layout pass.
///
/// Each widget is placed using `egui::Area` with a fixed screen position.
/// When the user submits a search form, the shell navigates to the action URL.
fn draw_page_widgets(ctx: &egui::Context, state: &mut BrowserState) {
    if state.tab().widgets.is_empty() { return; }

    let scroll = state.tab().scroll_y;
    let chrome = CHROME_H as f32;

    // We need to collect navigate actions outside the borrow of state.widgets
    let mut nav_url: Option<String> = None;

    for (i, widget) in state.tab_mut().widgets.iter_mut().enumerate() {
        // Convert page coordinates to screen coordinates
        let screen_x = widget.x;
        let screen_y = widget.y - scroll + chrome;

        // Don't render if off-screen
        if screen_y + widget.h < chrome || screen_y > ctx.screen_rect().max.y { continue; }

        let area_id = egui::Id::new(("page_widget", i));

        match &widget.kind {
            FormWidgetKind::TextInput | FormWidgetKind::SearchInput => {
                egui::Area::new(area_id)
                    .fixed_pos(egui::pos2(screen_x, screen_y))
                    .show(ctx, |ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut widget.value)
                                .desired_width(widget.w)
                                .hint_text("Search…"),
                        );
                        // Submit on Enter
                        if resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                            if let Some(action) = &widget.form_action {
                                let sep = if action.contains('?') { "&" } else { "?" };
                                let q = urlencoding_simple(&widget.value);
                                let name = if widget.name.is_empty() { "q" } else { &widget.name };
                                nav_url = Some(format!("{action}{sep}{name}={q}"));
                            }
                        }
                    });
            }
            FormWidgetKind::Button | FormWidgetKind::SubmitButton => {
                egui::Area::new(area_id)
                    .fixed_pos(egui::pos2(screen_x, screen_y))
                    .show(ctx, |ui| {
                        let label = if widget.value.is_empty() { "Search" } else { &widget.value };
                        if ui.button(label).clicked() {
                            if let Some(action) = &widget.form_action {
                                nav_url = Some(action.clone());
                            }
                        }
                    });
            }
            FormWidgetKind::Select(ref options) => {
                let options = options.clone();
                egui::Area::new(area_id)
                    .fixed_pos(egui::pos2(screen_x, screen_y))
                    .show(ctx, |ui| {
                        let current_display = options.iter()
                            .find(|(v, _)| v == &widget.value)
                            .map(|(_, d)| d.as_str())
                            .unwrap_or(&widget.value);
                        egui::ComboBox::from_id_source(("select_combo", i))
                            .selected_text(current_display)
                            .width(widget.w)
                            .show_ui(ui, |ui| {
                                for (val, display) in &options {
                                    let selected = widget.value == *val;
                                    if ui.selectable_label(selected, display).clicked() {
                                        widget.value = val.clone();
                                    }
                                }
                            });
                    });
            }
            FormWidgetKind::TextArea => {
                egui::Area::new(area_id)
                    .fixed_pos(egui::pos2(screen_x, screen_y))
                    .show(ctx, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut widget.value)
                                .desired_width(widget.w)
                                .desired_rows(3),
                        );
                    });
            }
        }
    }

    if let Some(url) = nav_url {
        state.tab_mut().url_input = url.clone();
        state.navigate_push(url);
    }
}

/// Minimal percent-encoding for query string values.
/// Only handles common characters; a full implementation would use the `url` crate.
fn urlencoding_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(ch),
            ' ' => out.push('+'),
            _ => {
                let mut buf = [0u8; 4];
                for byte in ch.encode_utf8(&mut buf).bytes() {
                    out.push('%');
                    out.push(char::from_digit((byte >> 4) as u32, 16).unwrap_or('0').to_ascii_uppercase());
                    out.push(char::from_digit((byte & 0xF) as u32, 16).unwrap_or('0').to_ascii_uppercase());
                }
            }
        }
    }
    out
}

// ── Software egui painter ────────────────────────────────────────────────────
//
// Egui tessellates its UI into triangles. Each triangle vertex has:
//   - pos:   screen position (logical points)
//   - uv:    texture coordinate in [0,1] (used for the font atlas)
//   - color: tint multiplied with the texture sample
//
// The font atlas is a greyscale image egui manages internally. We receive
// updates via `TexturesDelta` on each frame and store the atlas as an RGBA
// CPU image so we can sample it during rasterization.
//
// Texture ID 0 is always the font atlas. Other IDs are user images (none in
// Phase 1). When the mesh uses the font atlas we alpha-multiply the atlas
// sample; otherwise we treat the triangle as a solid-colour shape.

/// A simple CPU-side texture atlas (RGBA, premultiplied alpha).
#[cfg(not(feature = "gpu"))]
struct CpuTexture {
    pixels: Vec<[u8; 4]>, // RGBA, row-major
    width:  usize,
    height: usize,
}

#[cfg(not(feature = "gpu"))]
impl CpuTexture {
    fn empty() -> Self {
        Self { pixels: vec![[255, 255, 255, 255]], width: 1, height: 1 }
    }

    /// Nearest-neighbour sample in [0,1]×[0,1] UV space.
    #[inline]
    fn sample(&self, u: f32, v: f32) -> [u8; 4] {
        let x = (u * self.width  as f32).clamp(0.0, self.width  as f32 - 1.0) as usize;
        let y = (v * self.height as f32).clamp(0.0, self.height as f32 - 1.0) as usize;
        self.pixels[y * self.width + x]
    }
}

/// Apply egui `TexturesDelta` to our CPU texture store.
/// We only track TextureId::Managed(0) — the font atlas.
#[cfg(not(feature = "gpu"))]
fn apply_texture_delta(atlas: &mut CpuTexture, delta: &egui::TexturesDelta) {
    for (id, image_delta) in &delta.set {
        if *id != egui::TextureId::default() { continue; } // only font atlas

        let [w, h] = image_delta.image.size();

        // Determine the write origin
        let (ox, oy) = if let Some(pos) = image_delta.pos {
            (pos[0], pos[1])
        } else {
            // Full replace — resize the atlas
            atlas.pixels = vec![[0, 0, 0, 0]; w * h];
            atlas.width  = w;
            atlas.height = h;
            (0, 0)
        };

        // Copy pixels into the atlas
        match &image_delta.image {
            egui::ImageData::Font(font_img) => {
                for py in 0..h {
                    for px in 0..w {
                        let coverage = font_img.pixels[py * w + px]; // f32 in [0,1]
                        let a = (coverage * 255.0) as u8;
                        let dst = (oy + py) * atlas.width + (ox + px);
                        if dst < atlas.pixels.len() {
                            atlas.pixels[dst] = [255, 255, 255, a];
                        }
                    }
                }
            }
            egui::ImageData::Color(color_img) => {
                for py in 0..h {
                    for px in 0..w {
                        let c = color_img.pixels[py * w + px];
                        let dst = (oy + py) * atlas.width + (ox + px);
                        if dst < atlas.pixels.len() {
                            atlas.pixels[dst] = [c.r(), c.g(), c.b(), c.a()];
                        }
                    }
                }
            }
        }
    }
}

#[cfg(not(feature = "gpu"))]
fn paint_egui_software(
    prims:         &[egui::ClippedPrimitive],
    atlas:         &CpuTexture,
    buf:           &mut softbuffer::Buffer<'_, Arc<winit::window::Window>, Arc<winit::window::Window>>,
    win_w:         u32,
    win_h:         u32,
    pixels_per_pt: f32,
) {
    for cp in prims {
        let clip    = &cp.clip_rect;
        let clip_x0 = (clip.min.x * pixels_per_pt) as i32;
        let clip_y0 = (clip.min.y * pixels_per_pt) as i32;
        let clip_x1 = (clip.max.x * pixels_per_pt) as i32;
        let clip_y1 = (clip.max.y * pixels_per_pt) as i32;

        if let egui::epaint::Primitive::Mesh(mesh) = &cp.primitive {
            let use_atlas = mesh.texture_id == egui::TextureId::default();
            let indices   = &mesh.indices;
            let verts     = &mesh.vertices;
            let n = indices.len() / 3;

            for tri in 0..n {
                let i0 = indices[tri * 3]     as usize;
                let i1 = indices[tri * 3 + 1] as usize;
                let i2 = indices[tri * 3 + 2] as usize;
                if i0 >= verts.len() || i1 >= verts.len() || i2 >= verts.len() { continue; }
                let v0 = &verts[i0];
                let v1 = &verts[i1];
                let v2 = &verts[i2];

                let px = [v0.pos.x * pixels_per_pt, v1.pos.x * pixels_per_pt, v2.pos.x * pixels_per_pt];
                let py = [v0.pos.y * pixels_per_pt, v1.pos.y * pixels_per_pt, v2.pos.y * pixels_per_pt];

                let min_x = px.iter().cloned().fold(f32::INFINITY,     f32::min).floor() as i32;
                let max_x = px.iter().cloned().fold(f32::NEG_INFINITY, f32::max).ceil()  as i32;
                let min_y = py.iter().cloned().fold(f32::INFINITY,     f32::min).floor() as i32;
                let max_y = py.iter().cloned().fold(f32::NEG_INFINITY, f32::max).ceil()  as i32;

                let x0 = min_x.max(clip_x0).max(0);
                let x1 = max_x.min(clip_x1).min(win_w as i32 - 1);
                let y0 = min_y.max(clip_y0).max(0);
                let y1 = max_y.min(clip_y1).min(win_h as i32 - 1);

                for iy in y0..=y1 {
                    for ix in x0..=x1 {
                        let fx = ix as f32 + 0.5;
                        let fy = iy as f32 + 0.5;
                        if !point_in_triangle(fx, fy, px[0], py[0], px[1], py[1], px[2], py[2]) { continue; }

                        let (bx, by, bz) = barycentric(fx, fy, px[0], py[0], px[1], py[1], px[2], py[2]);

                        // Vertex tint colour
                        let vr = blend_u8(v0.color.r(), v1.color.r(), v2.color.r(), bx, by, bz);
                        let vg = blend_u8(v0.color.g(), v1.color.g(), v2.color.g(), bx, by, bz);
                        let vb = blend_u8(v0.color.b(), v1.color.b(), v2.color.b(), bx, by, bz);
                        let va = blend_u8(v0.color.a(), v1.color.a(), v2.color.a(), bx, by, bz);

                        // Sample the font atlas if this mesh uses it
                        let (r, g, b, a) = if use_atlas {
                            let u = bx * v0.uv.x + by * v1.uv.x + bz * v2.uv.x;
                            let v = bx * v0.uv.y + by * v1.uv.y + bz * v2.uv.y;
                            let tex = atlas.sample(u, v);
                            // Multiply vertex colour by atlas sample (standard egui blending)
                            (
                                (vr as u32 * tex[0] as u32 / 255) as u8,
                                (vg as u32 * tex[1] as u32 / 255) as u8,
                                (vb as u32 * tex[2] as u32 / 255) as u8,
                                (va as u32 * tex[3] as u32 / 255) as u8,
                            )
                        } else {
                            (vr, vg, vb, va)
                        };

                        if a == 0 { continue; }

                        let idx = iy as usize * win_w as usize + ix as usize;
                        if idx >= buf.len() { continue; }

                        let existing = buf[idx];
                        let dst_r = ((existing >> 16) & 0xFF) as u8;
                        let dst_g = ((existing >>  8) & 0xFF) as u8;
                        let dst_b = ( existing        & 0xFF) as u8;
                        let af    = a as f32 / 255.0;
                        let out_r = (r as f32 * af + dst_r as f32 * (1.0 - af)) as u8;
                        let out_g = (g as f32 * af + dst_g as f32 * (1.0 - af)) as u8;
                        let out_b = (b as f32 * af + dst_b as f32 * (1.0 - af)) as u8;
                        buf[idx]  = (0xFF << 24) | ((out_r as u32) << 16) | ((out_g as u32) << 8) | out_b as u32;
                    }
                }
            }
        }
    }
}

#[cfg(not(feature = "gpu"))]
#[inline]
fn point_in_triangle(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> bool {
    let d1 = sign(px, py, ax, ay, bx, by);
    let d2 = sign(px, py, bx, by, cx, cy);
    let d3 = sign(px, py, cx, cy, ax, ay);
    !((d1 < 0.0 || d2 < 0.0 || d3 < 0.0) && (d1 > 0.0 || d2 > 0.0 || d3 > 0.0))
}

#[cfg(not(feature = "gpu"))]
#[inline]
fn sign(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    (px - bx) * (ay - by) - (ax - bx) * (py - by)
}

#[cfg(not(feature = "gpu"))]
#[inline]
fn barycentric(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> (f32, f32, f32) {
    let denom = (by - cy) * (ax - cx) + (cx - bx) * (ay - cy);
    if denom.abs() < 1e-10 { return (1.0/3.0, 1.0/3.0, 1.0/3.0); }
    let u = ((by - cy) * (px - cx) + (cx - bx) * (py - cy)) / denom;
    let v = ((cy - ay) * (px - cx) + (ax - cx) * (py - cy)) / denom;
    (u, v, 1.0 - u - v)
}

#[cfg(not(feature = "gpu"))]
#[inline]
fn blend_u8(a: u8, b: u8, c: u8, wa: f32, wb: f32, wc: f32) -> u8 {
    (a as f32 * wa + b as f32 * wb + c as f32 * wc).clamp(0.0, 255.0) as u8
}

// ── Public entry point ────────────────────────────────────────────────────────

/// State for the profile-picker shown when no `--profile` flag was given and
/// multiple profiles already exist.
#[cfg(not(feature = "gpu"))]
struct ProfilePickerState {
    profiles:          Vec<String>,
    new_name:          String,
    error:             Option<String>,
    /// Set by `draw_profile_picker`; consumed by the event loop to trigger the transition.
    pending_selection: Option<String>,
}

/// Decide whether to go straight to the browser or show the profile picker.
///
/// Returns `(Some(profile), None)` when a profile is already chosen, or
/// `(None, Some(profile_names))` when the picker should be displayed.
#[cfg(not(feature = "gpu"))]
fn resolve_startup_profile(
    profile_name: Option<String>,
) -> (Option<ferrox_config::ProfileConfig>, Option<Vec<String>>) {
    if let Some(name) = profile_name {
        let profile = ferrox_config::load_or_create_profile(&name).unwrap_or_else(|e| {
            tracing::warn!("could not load profile '{name}': {e} — using defaults");
            ferrox_config::ProfileConfig::new(&name)
        });
        return (Some(profile), None);
    }
    let profiles = ferrox_config::list_profiles().unwrap_or_default();
    match profiles.len() {
        // No profiles yet: silently create "default" and go straight to the browser.
        0 => {
            let p = ferrox_config::load_or_create_profile("default").unwrap_or_else(|e| {
                tracing::warn!("could not create default profile: {e}");
                ferrox_config::ProfileConfig::new("default")
            });
            (Some(p), None)
        }
        // Exactly one profile: use it without bothering the user.
        1 => {
            let p = ferrox_config::load_or_create_profile(&profiles[0]).unwrap_or_else(|e| {
                tracing::warn!("could not load profile '{}': {e}", profiles[0]);
                ferrox_config::ProfileConfig::new(&profiles[0])
            });
            (Some(p), None)
        }
        // Two or more profiles: show the picker.
        _ => (None, Some(profiles)),
    }
}

/// Render the profile-picker inside an egui `CentralPanel`.
/// Sets `picker.pending_selection` when the user picks or creates a profile.
#[cfg(not(feature = "gpu"))]
fn draw_profile_picker(ctx: &egui::Context, picker: &mut ProfilePickerState) {
    egui::CentralPanel::default().show(ctx, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(40.0);
            ui.heading("Choose a Profile");
            ui.add_space(24.0);

            // Profile cards — up to 3 per row
            egui::Grid::new("profile_grid")
                .num_columns(3)
                .spacing([16.0, 16.0])
                .show(ui, |ui| {
                    for (i, name) in picker.profiles.iter().enumerate() {
                        if i > 0 && i % 3 == 0 {
                            ui.end_row();
                        }
                        let btn = egui::Button::new(
                            egui::RichText::new(name).size(16.0),
                        )
                        .min_size(egui::vec2(140.0, 70.0));
                        if ui.add(btn).clicked() {
                            picker.pending_selection = Some(name.clone());
                        }
                    }
                });

            ui.add_space(32.0);
            ui.separator();
            ui.add_space(16.0);

            ui.label(egui::RichText::new("New profile").strong());
            ui.horizontal(|ui| {
                let response = ui.text_edit_singleline(&mut picker.new_name);
                let create = ui.button("Create");
                if create.clicked()
                    || (response.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                {
                    let n = picker.new_name.trim().to_string();
                    if n.is_empty() {
                        picker.error = Some("Profile name cannot be empty.".into());
                    } else {
                        picker.error = None;
                        picker.pending_selection = Some(n);
                    }
                }
            });

            if let Some(err) = &picker.error {
                ui.colored_label(egui::Color32::RED, err);
            }
        });
    });
}

/// Called from `main.rs`. Opens the window and runs until the user closes it.
///
/// `profile_name` — if `Some`, load (or create) that profile; if `None`, use
/// the "default" profile so there is always a valid isolated browsing context.
pub fn run(profile_name: Option<String>) -> Result<()> {
    #[cfg(feature = "gpu")]
    {
        return gpu::run_gpu();
    }
    #[cfg(not(feature = "gpu"))]
    run_softbuffer(profile_name)
}

/// CPU softbuffer rendering path (default).
#[cfg(not(feature = "gpu"))]
fn run_softbuffer(profile_name: Option<String>) -> Result<()> {
    let (initial_profile, picker_profiles) = resolve_startup_profile(profile_name);
    let window_title = match &initial_profile {
        Some(p) => format!("ferrox — {}", p.name),
        None    => "ferrox — Choose Profile".to_string(),
    };

    let event_loop = EventLoop::new()?;

    let window = Arc::new(
        WindowBuilder::new()
            .with_title(window_title)
            .with_inner_size(winit::dpi::LogicalSize::new(VIEWPORT_W, VIEWPORT_H))
            .build(&event_loop)?,
    );

    let sb_context = softbuffer::Context::new(window.clone()).expect("softbuffer context");
    let mut surface = softbuffer::Surface::new(&sb_context, window.clone())
        .expect("softbuffer surface");

    let egui_ctx = egui::Context::default();
    let mut egui_state = egui_winit::State::new(
        egui_ctx.clone(),
        egui::ViewportId::ROOT,
        &*window,
        None,
        None,
    );

    let mut browser_state: Option<BrowserState> = initial_profile
        .map(BrowserState::new)
        .transpose()?;
    let mut picker: Option<ProfilePickerState> = picker_profiles.map(|profiles| {
        ProfilePickerState { profiles, new_name: String::new(), error: None, pending_selection: None }
    });
    let mut atlas = CpuTexture::empty();

    event_loop.run(move |event, elwt| {
        elwt.set_control_flow(ControlFlow::Poll);

        match event {
            Event::WindowEvent { event: ref wev, .. } => {
                let resp = egui_state.on_window_event(&window, wev);
                if resp.repaint { window.request_redraw(); }

                match wev {
                    WindowEvent::CloseRequested => { elwt.exit(); }
                    WindowEvent::ModifiersChanged(mods) => {
                        if let Some(st) = &mut browser_state {
                            st.alt_held   = mods.state().alt_key();
                            st.ctrl_held  = mods.state().control_key();
                            st.shift_held = mods.state().shift_key();
                        }
                    }
                    WindowEvent::KeyboardInput { event: key_event, .. } => {
                        if key_event.state == ElementState::Pressed {
                            if let Key::Named(NamedKey::Escape) = &key_event.logical_key {
                                elwt.exit();
                            }
                            if let Some(st) = &mut browser_state {
                                match &key_event.logical_key {
                                    Key::Named(NamedKey::ArrowLeft) if st.alt_held => {
                                        st.go_back();
                                        window.request_redraw();
                                    }
                                    Key::Named(NamedKey::ArrowRight) if st.alt_held => {
                                        st.go_forward();
                                        window.request_redraw();
                                    }
                                    Key::Character(c) if st.ctrl_held => {
                                        match c.as_str() {
                                            "l" | "L" if !st.shift_held => {
                                                st.tab_mut().focus_address_bar = true;
                                                window.request_redraw();
                                            }
                                            "r" | "R" if !st.shift_held => {
                                                st.reload();
                                                window.request_redraw();
                                            }
                                            "t" | "T" if !st.shift_held => {
                                                st.new_tab();
                                                window.request_redraw();
                                            }
                                            "w" | "W" if !st.shift_held => {
                                                st.close_tab();
                                                window.request_redraw();
                                            }
                                            "g" | "G" if st.shift_held => {
                                                // Open inline group-name input in the tab strip
                                                st.group_input = Some(String::new());
                                                window.request_redraw();
                                            }
                                            _ => {}
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    WindowEvent::Resized(_) => { window.request_redraw(); }
                    WindowEvent::CursorMoved { position, .. } => {
                        if let Some(st) = &mut browser_state {
                            st.mouse_x = position.x as f32;
                            st.mouse_y = position.y as f32;
                            let page_y = st.mouse_y - CHROME_H as f32 + st.tab().scroll_y;
                            let mx = st.mouse_x;
                            let hovering_link = st.tab().links.iter().any(|lr| {
                                mx >= lr.x && mx <= lr.x + lr.w
                                    && page_y >= lr.y && page_y <= lr.y + lr.h
                            });
                            let hovering_widget = st.tab().widgets.iter().any(|w| {
                                let wy = w.y - st.tab().scroll_y + CHROME_H as f32;
                                mx >= w.x && mx <= w.x + w.w
                                    && st.mouse_y >= wy && st.mouse_y <= wy + w.h
                                    && (w.kind == FormWidgetKind::Button || w.kind == FormWidgetKind::SubmitButton)
                            });
                            window.set_cursor_icon(
                                if hovering_link || hovering_widget { CursorIcon::Pointer }
                                else { CursorIcon::Default }
                            );
                        }
                    }
                    WindowEvent::MouseInput { state: btn_state, button, .. } => {
                        if *btn_state == ElementState::Released && *button == MouseButton::Left && !resp.consumed {
                            if let Some(st) = &mut browser_state {
                                let page_y = st.mouse_y - CHROME_H as f32 + st.tab().scroll_y;
                                let mx = st.mouse_x;
                                let target = st.tab().links.iter().find(|lr| {
                                    mx >= lr.x && mx <= lr.x + lr.w
                                        && page_y >= lr.y && page_y <= lr.y + lr.h
                                }).map(|lr| lr.href.clone());
                                if let Some(url) = target {
                                    st.tab_mut().url_input = url.clone();
                                    st.navigate_push(url);
                                    window.request_redraw();
                                }
                            }
                        }
                    }
                    WindowEvent::MouseWheel { delta, .. } => {
                        if !resp.consumed {
                            if let Some(st) = &mut browser_state {
                                let lines = match delta {
                                    MouseScrollDelta::LineDelta(_, y)  => *y * 40.0,
                                    MouseScrollDelta::PixelDelta(pos)  => pos.y as f32,
                                };
                                let max_scroll = st.tab().frame.as_ref()
                                    .map(|f| (f.height as f32 - (window.inner_size().height as f32 - CHROME_H as f32)).max(0.0))
                                    .unwrap_or(0.0);
                                let cur = st.tab().scroll_y;
                                st.tab_mut().scroll_y = (cur - lines).clamp(0.0, max_scroll);
                                window.request_redraw();
                            }
                        }
                    }
                    WindowEvent::RedrawRequested => {
                        // Poll for completed async navigation results (browser mode only)
                        if let Some(st) = &mut browser_state {
                            st.poll();
                        }

                        // Update window title / favicon (browser mode only)
                        if let Some(st) = &browser_state {
                            let title = &st.tab().page_title;
                            if title.is_empty() {
                                window.set_title(&format!("ferrox — {}", st.profile.name));
                            } else {
                                window.set_title(&format!("{title} — ferrox"));
                            }
                            if let Some((data, w, h)) = &st.tab().favicon {
                                if let Ok(icon) = winit::window::Icon::from_rgba(data.clone(), *w, *h) {
                                    window.set_window_icon(Some(icon));
                                }
                            } else {
                                window.set_window_icon(None);
                            }
                        }

                        let size  = window.inner_size();
                        let win_w = size.width.max(1);
                        let win_h = size.height.max(1);

                        // egui pass — dispatch to picker or browser chrome
                        let raw_input   = egui_state.take_egui_input(&window);
                        let full_output = egui_ctx.run(raw_input, |ctx| {
                            if let Some(p) = &mut picker {
                                draw_profile_picker(ctx, p);
                            } else if let Some(st) = &mut browser_state {
                                draw_chrome(ctx, st);
                                draw_page_widgets(ctx, st);
                            }
                        });
                        egui_state.handle_platform_output(&window, full_output.platform_output);
                        apply_texture_delta(&mut atlas, &full_output.textures_delta);

                        // Handle picker → browser transition (must happen after egui run)
                        if let Some(chosen) = picker
                            .as_mut()
                            .and_then(|p| p.pending_selection.take())
                        {
                            match ferrox_config::load_or_create_profile(&chosen)
                                .and_then(BrowserState::new)
                            {
                                Ok(bs) => {
                                    window.set_title(&format!("ferrox — {}", bs.profile.name));
                                    browser_state = Some(bs);
                                    picker        = None;
                                    window.request_redraw();
                                }
                                Err(e) => {
                                    tracing::error!("failed to start profile '{chosen}': {e}");
                                    if let Some(p) = &mut picker {
                                        p.error = Some(format!("{e}"));
                                    }
                                }
                            }
                        }

                        // softbuffer
                        surface
                            .resize(
                                NonZeroU32::new(win_w).unwrap(),
                                NonZeroU32::new(win_h).unwrap(),
                            )
                            .expect("resize softbuffer");

                        let mut buf = surface.buffer_mut().expect("softbuffer buffer");
                        buf.fill(0xFF_F8_F8_F8_u32);

                        // Blit page frame below chrome, offset by scroll_y (browser mode only)
                        if let Some(st) = &browser_state {
                            if let Some(frame) = &st.tab().frame {
                                let fw    = frame.width  as usize;
                                let fh    = frame.height as usize;
                                let off_y = CHROME_H as usize;
                                let scroll = st.tab().scroll_y as usize;
                                for row in 0..fh {
                                    let src_row = row + scroll;
                                    if src_row >= fh { break; }
                                    let dst_y = row + off_y;
                                    if dst_y >= win_h as usize { break; }
                                    for col in 0..fw {
                                        if col >= win_w as usize { break; }
                                        let src = (src_row * fw + col) * 4;
                                        if src + 3 >= frame.pixels.len() { break; }
                                        let r = frame.pixels[src]     as u32;
                                        let g = frame.pixels[src + 1] as u32;
                                        let b = frame.pixels[src + 2] as u32;
                                        buf[dst_y * win_w as usize + col] =
                                            (0xFF << 24) | (r << 16) | (g << 8) | b;
                                    }
                                }
                            }
                        }

                        // Paint egui chrome on top
                        let clipped = egui_ctx.tessellate(
                            full_output.shapes,
                            full_output.pixels_per_point,
                        );
                        paint_egui_software(&clipped, &atlas, &mut buf, win_w, win_h, full_output.pixels_per_point);

                        buf.present().expect("softbuffer present");
                    }
                    _ => {}
                }
            }

            Event::AboutToWait => {
                window.request_redraw();
            }

            _ => {}
        }
    })?;

    Ok(())
}
