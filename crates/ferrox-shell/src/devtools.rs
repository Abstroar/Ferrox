//! Development tools: MCP tools that see and drive ferrox's own chrome, so
//! changes to it can be checked in the running app. Compiled only with the
//! `dev-tools` feature; no other build has them.
//!
//! The chrome is found through egui's accessibility tree (AccessKit), which
//! egui builds each frame once it is enabled: every widget, its role, name and
//! rectangle. A click is an AccessKit "click" request fed into the next frame,
//! which egui treats as the widget being pressed, so no pointer is faked.
//!
//! **The approval and permission bars are never pressed this way**, in any
//! build: a model that can answer its own approval request, or allow a page
//! the camera or a run of downloads, makes asking meaningless. Any widget
//! inside either bar's rectangle is refused, and no tool here
//! sends keys that could move focus onto it. Settings under `[mcp]`, which
//! decide what a model may do, cannot be changed either.

use std::collections::VecDeque;
use std::time::Duration;

use egui::accesskit;
use ferrox_api::{
    BrowserResponse, CaptureScope, CapturedImage, DevCommand, DevTarget, ImageFormat,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::chrome::Component;
use crate::engine::Bounds;
use crate::BrowserState;

/// How many frame times `dev_perf` keeps.
const FRAME_HISTORY: usize = 240;

/// A chrome widget, as the last frame's accessibility tree described it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Element {
    pub id: u64,
    pub role: String,
    /// What a person would call it: its label, a label's text, or an empty
    /// text field's placeholder.
    pub name: String,
    /// A text field's text.
    pub value: Option<String>,
    /// In egui points, which are logical pixels.
    pub rect: egui::Rect,
    pub enabled: bool,
    pub clickable: bool,
    pub focusable: bool,
}

impl Element {
    fn describe(&self) -> String {
        if self.name.is_empty() {
            format!("{} #{:x}", self.role, self.id)
        } else {
            format!("{} \"{}\"", self.role, self.name)
        }
    }

    fn to_json(&self) -> Value {
        let r = self.rect;
        let mut v = json!({
            "id": format!("{:x}", self.id),
            "role": self.role,
            "name": self.name,
            "rect": [r.min.x.round(), r.min.y.round(), r.width().round(), r.height().round()],
        });
        if let Some(value) = &self.value {
            v["value"] = json!(value);
        }
        if !self.enabled {
            v["disabled"] = json!(true);
        }
        let actions: Vec<&str> = [(self.clickable, "click"), (self.focusable, "focus")]
            .into_iter()
            .filter_map(|(has, name)| has.then_some(name))
            .collect();
        if !actions.is_empty() {
            v["actions"] = json!(actions);
        }
        v
    }

    fn matches(&self, filter: &str) -> bool {
        let f = filter.to_lowercase();
        self.name.to_lowercase().contains(&f)
            || self.role.to_lowercase().contains(&f)
            || self
                .value
                .as_ref()
                .is_some_and(|v| v.to_lowercase().contains(&f))
    }
}

/// The widgets in an AccessKit tree update: those with a name or an action,
/// top to bottom and left to right.
pub(crate) fn elements(update: &accesskit::TreeUpdate) -> Vec<Element> {
    let mut out: Vec<Element> = update
        .nodes
        .iter()
        .filter_map(|(id, node)| {
            let bounds = node.bounds()?;
            let role = node.role();
            let value = node.value().map(str::to_string);
            let name = node
                .label()
                .map(str::to_string)
                .or_else(|| {
                    (role == accesskit::Role::Label)
                        .then(|| value.clone())
                        .flatten()
                })
                .or_else(|| node.placeholder().map(str::to_string))
                .unwrap_or_default();
            let clickable = node.supports_action(accesskit::Action::Click);
            let focusable = node.supports_action(accesskit::Action::Focus);
            if name.is_empty() && !clickable && !focusable {
                return None;
            }
            Some(Element {
                id: id.0,
                role: format!("{role:?}"),
                value: (role != accesskit::Role::Label).then_some(value).flatten(),
                name,
                rect: egui::Rect::from_min_max(
                    egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                    egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
                ),
                enabled: !node.is_disabled(),
                clickable,
                focusable,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        (a.rect.min.y, a.rect.min.x)
            .partial_cmp(&(b.rect.min.y, b.rect.min.x))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// Which element a target names, among `elements`.
pub(crate) fn find<'a>(elements: &'a [Element], target: &DevTarget) -> Result<&'a Element, String> {
    if let Some(id) = target.id {
        return elements.iter().find(|e| e.id == id).ok_or_else(|| {
            format!("no chrome element #{id:x} (ids change as the chrome changes: list them again)")
        });
    }
    let Some(name) = target.name.as_deref() else {
        return Err("name an element: id or name".into());
    };
    let wanted = name.to_lowercase();
    let same: Vec<&Element> = elements
        .iter()
        .filter(|e| e.name.to_lowercase() == wanted)
        .collect();
    match same.get(target.nth) {
        Some(e) => Ok(e),
        None if same.is_empty() => Err(format!(
            "no chrome element is named \"{name}\" (dev_chrome_elements lists them)"
        )),
        None => Err(format!(
            "only {} chrome elements are named \"{name}\"; nth counts from 0",
            same.len()
        )),
    }
}

/// Refuse anything inside the approval bar or the permission bar: see the
/// module docs.
pub(crate) fn refuse_approval(
    el: &Element,
    guarded: impl IntoIterator<Item = egui::Rect>,
) -> Result<(), String> {
    if guarded.into_iter().any(|bar| bar.intersects(el.rect)) {
        return Err(
            "the approval and permission bars are answered by the user, so no model may \
             press them, not even through the development tools"
                .into(),
        );
    }
    Ok(())
}

/// Settings a development tool may not change: what a model is allowed to do
/// (`mcp`), and the profile's identity.
pub(crate) fn refuse_setting(key: &str) -> Result<(), String> {
    let top = key.split('.').next().unwrap_or_default();
    if top == "mcp" || key == "name" || key == "created_at" {
        Err(format!(
            "{key} cannot be changed by a model: [mcp] decides what a model may do, \
             and the name is the profile's identity"
        ))
    } else {
        Ok(())
    }
}

/// `config` with the setting at the dotted `key` set to `value`, which is
/// read as JSON when it parses as JSON and as a string otherwise. An unknown
/// key is an error, so a misspelling is not silently ignored.
pub(crate) fn set_setting(
    config: &ferrox_config::ProfileConfig,
    key: &str,
    value: &str,
) -> Result<ferrox_config::ProfileConfig, String> {
    refuse_setting(key)?;
    let mut doc = serde_json::to_value(config).map_err(|e| e.to_string())?;
    let mut at = &mut doc;
    let parts: Vec<&str> = key.split('.').collect();
    let (last, path) = parts.split_last().ok_or("empty setting name")?;
    for part in path {
        at = at
            .get_mut(*part)
            .filter(|v| v.is_object())
            .ok_or_else(|| format!("unknown setting: {key}"))?;
    }
    let value: Value = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
    at.as_object_mut()
        .ok_or_else(|| format!("unknown setting: {key}"))?
        .insert((*last).to_string(), value);
    let changed: ferrox_config::ProfileConfig =
        serde_json::from_value(doc).map_err(|e| format!("{key}: {e}"))?;
    // A key serde does not know is dropped on the way back in.
    let mut back = serde_json::to_value(&changed).map_err(|e| e.to_string())?;
    for part in &parts {
        back = back
            .get(*part)
            .cloned()
            .ok_or_else(|| format!("unknown setting: {key}"))?;
    }
    Ok(changed)
}

/// What a deferred command says once the next frame has been drawn.
enum Deferred {
    Elements(Option<String>),
    Done(String),
}

/// The development tools' state, kept by the window.
#[derive(Default)]
pub(crate) struct DevTools {
    /// The last frame's widgets.
    elements: Vec<Element>,
    /// Input for the next frames, one batch per frame: AccessKit requests,
    /// keys and typed text. Typing takes several frames: a field must have
    /// focus before it takes keys, and Enter must arrive after the text.
    inject: VecDeque<Vec<egui::Event>>,
    /// Commands answered once the next frame is drawn.
    after_frame: Vec<(oneshot::Sender<BrowserResponse>, Deferred)>,
    frame_ms: VecDeque<f32>,
    frames: u64,
}

impl DevTools {
    /// Events to add to the next frame's input.
    pub(crate) fn take_input(&mut self) -> Vec<egui::Event> {
        self.inject.pop_front().unwrap_or_default()
    }

    /// Read a frame's accessibility tree, before the platform output is
    /// handed on.
    pub(crate) fn read_tree(&mut self, update: Option<&accesskit::TreeUpdate>) {
        if let Some(update) = update {
            self.elements = elements(update);
        }
    }

    /// A frame was drawn and presented in `took`: answer what waited for it,
    /// once all the input queued for it has gone in. Returns whether another
    /// frame is needed for input still queued.
    pub(crate) fn frame_done(&mut self, took: Duration) -> bool {
        self.frames += 1;
        if self.frame_ms.len() == FRAME_HISTORY {
            self.frame_ms.pop_front();
        }
        self.frame_ms.push_back(took.as_secs_f32() * 1000.0);
        if !self.inject.is_empty() {
            return true;
        }
        for (tx, what) in self.after_frame.drain(..) {
            let reply = match what {
                Deferred::Done(text) => BrowserResponse::Text(text),
                Deferred::Elements(filter) => {
                    // One element per line: a model reads it more easily than
                    // a pretty-printed tree, and at a third of the length.
                    let lines: Vec<String> = self
                        .elements
                        .iter()
                        .filter(|e| filter.as_deref().is_none_or(|f| e.matches(f)))
                        .map(|e| e.to_json().to_string())
                        .collect();
                    BrowserResponse::Text(if lines.is_empty() {
                        "no chrome elements match".into()
                    } else {
                        format!(
                            "{} chrome elements; rect is [x, y, width, height] in logical pixels\n{}",
                            lines.len(),
                            lines.join("\n")
                        )
                    })
                }
            };
            let _ = tx.send(reply);
        }
        false
    }

    /// Answer a development command, now or after the next frame.
    pub(crate) fn handle(
        &mut self,
        cmd: DevCommand,
        tx: oneshot::Sender<BrowserResponse>,
        window: &winit::window::Window,
        st: &mut BrowserState,
    ) {
        match cmd {
            DevCommand::WindowScreenshot => {
                send(tx, capture_window(window).map(BrowserResponse::Image))
            }
            DevCommand::Layout => send(tx, Ok(BrowserResponse::Text(layout_json(window, st)))),
            DevCommand::Elements { filter } => {
                self.after_frame.push((tx, Deferred::Elements(filter)));
                window.request_redraw();
            }
            DevCommand::Click { target } => match self.target(&target, window, st) {
                Ok(el) => {
                    let what = format!("pressed {}", el.describe());
                    self.inject
                        .push_back(vec![action(accesskit::Action::Click, el.id)]);
                    self.after_frame.push((tx, Deferred::Done(what)));
                    window.request_redraw();
                }
                Err(e) => send(tx, Err(e)),
            },
            DevCommand::Type {
                target,
                text,
                submit,
            } => match self.target(&target, window, st) {
                Ok(el) if !el.focusable => {
                    send(tx, Err(format!("{} cannot take text", el.describe())))
                }
                Ok(el) => {
                    let what = format!(
                        "typed {} characters into {}{}",
                        text.chars().count(),
                        el.describe(),
                        if submit { " and pressed Enter" } else { "" }
                    );
                    // Focus first; then select what is there, so the text
                    // replaces it; then Enter, on its own frame, after the text.
                    self.inject
                        .push_back(vec![action(accesskit::Action::Focus, el.id)]);
                    let mut keys = key(egui::Key::A, egui::Modifiers::COMMAND);
                    keys.push(egui::Event::Text(text));
                    self.inject.push_back(keys);
                    if submit {
                        self.inject
                            .push_back(key(egui::Key::Enter, egui::Modifiers::NONE));
                    }
                    self.after_frame.push((tx, Deferred::Done(what)));
                    window.request_redraw();
                }
                Err(e) => send(tx, Err(e)),
            },
            DevCommand::Set { key, value } => send(
                tx,
                set_setting(&st.profile, &key, &value).map(|changed| {
                    st.profile = changed;
                    window.request_redraw();
                    BrowserResponse::Text(format!(
                        "{key} = {value} for this session; not saved. Settings read only \
                         at start-up take effect on the next start."
                    ))
                }),
            ),
            DevCommand::Perf => send(tx, Ok(BrowserResponse::Text(self.perf_json()))),
        }
    }

    /// The element a target names, unless it is in the approval bar.
    fn target(
        &self,
        target: &DevTarget,
        window: &winit::window::Window,
        st: &BrowserState,
    ) -> Result<Element, String> {
        if self.elements.is_empty() {
            return Err("the chrome has not been drawn yet; try again".into());
        }
        let el = find(&self.elements, target)?;
        refuse_approval(el, guarded_rects(window, st))?;
        if !el.enabled {
            return Err(format!("{} is disabled", el.describe()));
        }
        Ok(el.clone())
    }

    fn perf_json(&self) -> String {
        let mut ms: Vec<f32> = self.frame_ms.iter().copied().collect();
        ms.sort_by(f32::total_cmp);
        let pick = |q: f32| {
            ms.get(((ms.len() as f32 - 1.0) * q).round() as usize)
                .map(|v| (v * 100.0).round() / 100.0)
        };
        let mut v = json!({
            "frames_drawn": self.frames,
            "recent_frames": ms.len(),
            "frame_ms": { "p50": pick(0.5), "p95": pick(0.95), "max": pick(1.0) },
        });
        if let Some((working_set, private)) = process_memory() {
            v["ferrox_process_mb"] = json!({
                "working_set": mb(working_set),
                "private": mb(private),
                "note": "this process only; each tab's page runs in WebView2 processes \
                         of its own (tools/perf measures all of them)",
            });
        }
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }
}

fn send(tx: oneshot::Sender<BrowserResponse>, r: Result<BrowserResponse, String>) {
    let _ = tx.send(r.unwrap_or_else(BrowserResponse::Error));
}

fn mb(bytes: u64) -> f64 {
    (bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0
}

/// A key pressed and released.
fn key(key: egui::Key, modifiers: egui::Modifiers) -> Vec<egui::Event> {
    [true, false]
        .into_iter()
        .map(|pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        })
        .collect()
}

fn action(action: accesskit::Action, id: u64) -> egui::Event {
    egui::Event::AccessKitActionRequest(accesskit::ActionRequest {
        action,
        target_tree: accesskit::TreeId::ROOT,
        target_node: accesskit::NodeId(id),
        data: None,
    })
}

/// The window's size in logical pixels.
fn logical_size(window: &winit::window::Window) -> (u32, u32) {
    let size = window.inner_size().to_logical::<u32>(window.scale_factor());
    (size.width, size.height)
}

/// Where the approval and permission bars are, while they are showing.
fn guarded_rects(window: &winit::window::Window, st: &BrowserState) -> Vec<egui::Rect> {
    let (w, h) = logical_size(window);
    st.layout
        .component_rects(w, h, |c| st.showing(st.active_tab, c))
        .into_iter()
        .filter(|(c, _, _)| matches!(c, Component::Approval | Component::Permission))
        .map(|(_, _, b)| to_rect(&b))
        .collect()
}

fn to_rect(b: &Bounds) -> egui::Rect {
    egui::Rect::from_min_size(
        egui::pos2(b.x as f32, b.y as f32),
        egui::vec2(b.width as f32, b.height as f32),
    )
}

fn layout_json(window: &winit::window::Window, st: &BrowserState) -> String {
    // Compact: a rectangle reads better on one line than on six.
    let (w, h) = logical_size(window);
    let rect = |b: &Bounds| json!([b.x, b.y, b.width, b.height]);
    let showing = |c| st.showing(st.active_tab, c);
    let placed: Vec<Value> = st
        .layout
        .component_rects(w, h, showing)
        .iter()
        .map(|(c, slot, b)| json!({ "component": c.name(), "slot": slot.name(), "rect": rect(b) }))
        .collect();
    let hidden: Vec<&str> = [
        Component::Toolbar,
        Component::Tabs,
        Component::Sidebar,
        Component::Approval,
        Component::Shelf,
        Component::Status,
    ]
    .into_iter()
    .filter(|&c| st.layout.slot_of(c).is_none() || !showing(c))
    .map(Component::name)
    .collect();
    serde_json::to_string(&json!({
        "window": [w, h],
        "scale_factor": window.scale_factor(),
        "units": "logical pixels; rect is [x, y, width, height]",
        "components": placed,
        "not_showing": hidden,
        "page": rect(&st.page_bounds(st.active_tab)),
    }))
    .unwrap_or_default()
}

/// The whole client area as the user sees it, page included: Windows draws
/// the window, its WebView child and all, into a bitmap.
#[cfg(windows)]
fn capture_window(window: &winit::window::Window) -> Result<CapturedImage, String> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
        ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let hwnd = match window.window_handle().map_err(|e| e.to_string())?.as_raw() {
        RawWindowHandle::Win32(h) => HWND(h.hwnd.get()),
        _ => return Err("not a Win32 window".into()),
    };
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) }.map_err(|e| format!("GetClientRect: {e}"))?;
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    if w <= 0 || h <= 0 {
        return Err("the window has no area (minimised?)".into());
    }
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    // PW_CLIENTONLY | PW_RENDERFULLCONTENT: the client area, with content
    // composed by DirectComposition (the WebView) included.
    const FLAGS: u32 = 0x1 | 0x2;
    unsafe {
        let screen = GetDC(HWND(0));
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp);
        let printed = PrintWindow(hwnd, mem, PRINT_WINDOW_FLAGS(FLAGS)).as_bool();
        SelectObject(mem, old);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let rows = GetDIBits(
            mem,
            bmp,
            0,
            h as u32,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        ReleaseDC(HWND(0), screen);
        if !printed || rows != h {
            return Err("Windows could not draw the window into a bitmap".into());
        }
    }
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    let (w, h) = (w as u32, h as u32);
    let img = image::RgbaImage::from_raw(w, h, bgra).ok_or("bitmap size mismatch")?;
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| format!("PNG encoding failed: {e}"))?;
    Ok(CapturedImage {
        format: ImageFormat::Png,
        bytes: png.into_inner(),
        width: w,
        height: h,
        source_width: w,
        source_height: h,
        scope: CaptureScope::Viewport,
        subject: Some("the whole ferrox window, chrome included, in physical pixels".into()),
        notes: Vec::new(),
    })
}

#[cfg(not(windows))]
fn capture_window(_: &winit::window::Window) -> Result<CapturedImage, String> {
    Err("window capture is only implemented on Windows".into())
}

/// This process's working set and private bytes.
#[cfg(windows)]
fn process_memory() -> Option<(u64, u64)> {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            pmc.cb,
        )
        .ok()?;
    }
    Some((pmc.WorkingSetSize as u64, pmc.PrivateUsage as u64))
}

#[cfg(not(windows))]
fn process_memory() -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: u64, name: &str, y: f32) -> Element {
        Element {
            id,
            role: "Button".into(),
            name: name.into(),
            value: None,
            rect: egui::Rect::from_min_size(egui::pos2(10.0, y), egui::vec2(40.0, 20.0)),
            enabled: true,
            clickable: true,
            focusable: true,
        }
    }

    #[test]
    fn a_target_is_found_by_id_or_by_name_and_position() {
        let list = vec![el(1, "Go", 10.0), el(2, "Allow", 700.0), el(3, "go", 40.0)];
        let by_id = DevTarget {
            id: Some(2),
            ..Default::default()
        };
        assert_eq!(find(&list, &by_id).unwrap().id, 2);
        let first = DevTarget {
            name: Some("GO".into()),
            ..Default::default()
        };
        assert_eq!(find(&list, &first).unwrap().id, 1);
        let second = DevTarget {
            name: Some("go".into()),
            nth: 1,
            ..Default::default()
        };
        assert_eq!(find(&list, &second).unwrap().id, 3);
        let third = DevTarget {
            name: Some("go".into()),
            nth: 2,
            ..Default::default()
        };
        assert!(find(&list, &third).unwrap_err().contains("only 2"));
        let none = DevTarget {
            name: Some("Stop".into()),
            ..Default::default()
        };
        assert!(find(&list, &none).is_err());
    }

    #[test]
    fn nothing_inside_the_approval_bar_can_be_pressed() {
        let bar = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 690.0),
            egui::vec2(1280.0, 34.0),
        ));
        // "Allow" inside the bar is refused, whatever it is called.
        assert!(refuse_approval(&el(2, "Allow", 700.0), bar).is_err());
        assert!(refuse_approval(&el(2, "anything", 695.0), bar).is_err());
        // Outside it, or with no bar showing, a widget can be pressed.
        assert!(refuse_approval(&el(1, "Go", 10.0), bar).is_ok());
        assert!(refuse_approval(&el(2, "Allow", 700.0), None).is_ok());
    }

    #[test]
    fn a_setting_changes_for_the_session_and_an_unknown_one_is_an_error() {
        let config = ferrox_config::ProfileConfig::new("dev");
        let changed = set_setting(&config, "theme.background", "#202124").unwrap();
        assert_eq!(changed.theme.background, "#202124");
        let changed = set_setting(&config, "history.keep_days", "7").unwrap();
        assert_eq!(changed.history.keep_days, 7);
        assert!(set_setting(&config, "theme.backgrund", "#000").is_err());
        assert!(set_setting(&config, "nosuch.key", "1").is_err());
        assert!(set_setting(&config, "history.keep_days", "\"many\"").is_err());
    }

    #[test]
    fn what_a_model_may_do_cannot_be_changed() {
        let config = ferrox_config::ProfileConfig::new("dev");
        for key in ["mcp.confirm", "mcp.allow", "mcp", "name"] {
            assert!(set_setting(&config, key, "[]").is_err(), "{key}");
        }
    }

    #[test]
    fn widgets_are_read_from_an_accessibility_tree() {
        let mut button = accesskit::Node::new(accesskit::Role::Button);
        button.set_label("Go");
        button.add_action(accesskit::Action::Click);
        button.set_bounds(accesskit::Rect {
            x0: 5.0,
            y0: 6.0,
            x1: 25.0,
            y1: 26.0,
        });
        let mut label = accesskit::Node::new(accesskit::Role::Label);
        label.set_value("Ready");
        label.set_bounds(accesskit::Rect {
            x0: 0.0,
            y0: 780.0,
            x1: 50.0,
            y1: 800.0,
        });
        let mut field = accesskit::Node::new(accesskit::Role::TextInput);
        field.set_placeholder("Search");
        field.set_value("");
        field.add_action(accesskit::Action::Focus);
        field.set_bounds(accesskit::Rect {
            x0: 30.0,
            y0: 6.0,
            x1: 400.0,
            y1: 26.0,
        });
        // A pane with nothing to say or do is left out.
        let mut pane = accesskit::Node::new(accesskit::Role::Pane);
        pane.set_bounds(accesskit::Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 10.0,
            y1: 10.0,
        });
        let update = accesskit::TreeUpdate {
            nodes: vec![
                (accesskit::NodeId(1), button),
                (accesskit::NodeId(2), label),
                (accesskit::NodeId(3), field),
                (accesskit::NodeId(4), pane),
            ],
            tree: None,
            tree_id: accesskit::TreeId::ROOT,
            focus: accesskit::NodeId(1),
        };
        let list = elements(&update);
        let names: Vec<&str> = list.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Go", "Search", "Ready"]);
        assert!(list[0].clickable);
        assert_eq!(list[1].value.as_deref(), Some(""));
        assert_eq!(list[2].value, None);
    }
}
