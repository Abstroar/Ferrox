//! The whole browser without a window or WebView2, for tests: a real
//! [`BrowserState`] on a stand-in window, a stand-in engine and an in-memory
//! store, with the chrome drawn in a headless egui context.
//!
//! [`Browser::click`] finds a widget by its accessible name and presses it
//! with the pointer, so a button that is covered or off the window fails the
//! test as it would fail the user. What reached the page is in [`View`].
//!
//! Nothing here touches the disk or the network: the browser is started as
//! with `--mcp`, which never saves a session. A test must not press Save on
//! the settings page, which writes the profile.

use crate::engine::{CaptureDone, ScriptDone};
use crate::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// What a stand-in page was asked to do.
#[derive(Default)]
pub(crate) struct View {
    pub loaded: RefCell<Vec<String>>,
    pub scripts: RefCell<Vec<String>>,
    /// Permission answers: the request's id, and whether it was allowed.
    pub answers: RefCell<Vec<(u64, bool)>>,
    pub bounds: Cell<Option<Bounds>>,
    pub visible: Cell<bool>,
}

struct FakeView(Rc<View>);

impl PageView for FakeView {
    fn load_url(&self, url: &str) {
        self.0.loaded.borrow_mut().push(url.to_string());
    }
    fn url(&self) -> Option<String> {
        self.0.loaded.borrow().last().cloned()
    }
    fn run_script(&self, js: &str) {
        self.0.scripts.borrow_mut().push(js.to_string());
    }
    /// The script never answers, as when a page is stuck.
    fn run_script_with_result(&self, js: &str, _done: ScriptDone) -> Result<(), String> {
        self.0.scripts.borrow_mut().push(js.to_string());
        Ok(())
    }
    fn go_back(&self) {}
    fn go_forward(&self) {}
    fn reload(&self) {}
    fn set_bounds(&self, bounds: Bounds) {
        self.0.bounds.set(Some(bounds));
    }
    fn set_visible(&self, visible: bool) {
        self.0.visible.set(visible);
    }
    fn focus(&self) {}
    fn capture_png(&self, done: CaptureDone) {
        done(Err("no captures in tests".into()));
    }
    fn capture_page_png(&self, _: u32, _: u32, done: CaptureDone) {
        done(Err("no captures in tests".into()));
    }
    fn suspend(&self) {}
    fn resume(&self) {}
    fn answer_permission(&self, id: u64, allow: bool) {
        self.0.answers.borrow_mut().push((id, allow));
    }
}

/// What the engine made and was asked, shared with the test.
#[derive(Default)]
struct EngineLog {
    views: RefCell<Vec<Rc<View>>>,
    cancelled: RefCell<Vec<u64>>,
}

struct FakeEngine(Rc<EngineLog>);

impl Engine for FakeEngine {
    fn new_view(
        &mut self,
        bounds: Bounds,
        _events: mpsc::UnboundedSender<PageEvent>,
    ) -> Result<Box<dyn PageView>> {
        let view = Rc::new(View::default());
        view.bounds.set(Some(bounds));
        view.visible.set(true);
        self.0.views.borrow_mut().push(view.clone());
        Ok(Box::new(FakeView(view)))
    }
    fn cancel_download(&self, id: u64) -> bool {
        self.0.cancelled.borrow_mut().push(id);
        true
    }
    fn set_download_dir(&mut self, _: Option<PathBuf>) {}
}

struct FakeWindow {
    width: u32,
    height: u32,
}

impl HostWindow for FakeWindow {
    fn logical_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    fn request_attention(&self) {}
}

/// Drawn before the chrome, as in the window (`app.rs`): what shows where
/// the chrome draws nothing, which is where the page goes.
pub(crate) const PAGE: [u8; 4] = [0xF8, 0xF8, 0xF8, 255];

/// A browser under test.
pub(crate) struct Browser {
    pub state: BrowserState,
    ctx: egui::Context,
    engine: Rc<EngineLog>,
    width: u32,
    height: u32,
    renderer: egui_software_backend::EguiSoftwareRender,
    pixels: Vec<[u8; 4]>,
    painted: paint::LastFrame,
    /// What the window would show, painted only as `paint.rs` says.
    screen: Vec<[u8; 4]>,
    /// What the last frame painted.
    pub(crate) paint: paint::Paint,
    /// The last frame's widgets.
    widgets: Vec<Widget>,
}

struct Widget {
    name: String,
    rect: egui::Rect,
    pressable: bool,
}

impl Browser {
    /// A profile with the defaults and egui's own fonts, in a window of
    /// `width` × `height`, changed by `configure`.
    pub(crate) fn new(
        width: u32,
        height: u32,
        configure: impl FnOnce(&mut ferrox_config::ProfileConfig),
    ) -> Self {
        let mut profile = ferrox_config::ProfileConfig::new("test");
        profile.theme.font = "builtin".into();
        configure(&mut profile);
        let store = ferrox_store::Store::open_in_memory().unwrap();
        // So the AI pane does not depend on this machine having a key.
        store.set_api_key("not-a-key").unwrap();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        ctx.set_fonts(chrome::fonts(&profile.theme));
        let engine = Rc::new(EngineLog::default());
        let (_, download_rx) = mpsc::unbounded_channel();
        let state = BrowserState::with_parts(
            profile,
            Arc::new(FakeWindow { width, height }),
            Box::new(FakeEngine(engine.clone())),
            download_rx,
            Some(store),
            StorageHealth::default(),
            true,
        )
        .unwrap();
        let mut browser = Self {
            state,
            ctx,
            engine,
            width,
            height,
            renderer: egui_software_backend::EguiSoftwareRender::new(
                egui_software_backend::ColorFieldOrder::Rgba,
            ),
            pixels: vec![PAGE; (width * height) as usize],
            painted: paint::LastFrame::default(),
            screen: vec![PAGE; (width * height) as usize],
            paint: paint::Paint::All,
            widgets: Vec::new(),
        };
        browser.settle();
        browser
    }

    /// The page of the `i`th tab ever opened, closed ones included.
    pub(crate) fn view(&self, i: usize) -> Rc<View> {
        self.engine.views.borrow()[i].clone()
    }

    pub(crate) fn cancelled_downloads(&self) -> Vec<u64> {
        self.engine.cancelled.borrow().clone()
    }

    /// Draw one frame with this input.
    pub(crate) fn frame(&mut self, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(self.width as f32, self.height as f32),
            )),
            events,
            ..Default::default()
        };
        let state = &mut self.state;
        let output = self.ctx.run_ui(input, |ui| draw_chrome(ui, state));
        if let Some(tree) = &output.platform_output.accesskit_update {
            self.widgets = tree.nodes.iter().filter_map(widget).collect();
        }
        let clipped = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        let scene = paint::Scene {
            size: (self.width, self.height),
            pixels_per_point: output.pixels_per_point,
            page: self.state.page_on_screen(),
            tab: Some(self.state.tab().tab_id.clone()),
        };
        self.paint = self
            .painted
            .next(clipped, &output.textures_delta, scene, false);
        self.pixels.fill(PAGE);
        self.renderer.render(
            &mut egui_software_backend::BufferMutRef::new(
                &mut self.pixels,
                self.width as usize,
                self.height as usize,
            ),
            self.painted.primitives(),
            &output.textures_delta,
            output.pixels_per_point,
        );
        self.update_screen();
    }

    /// Copy to the screen what `paint` says, as the window does, and check
    /// that it then shows the whole frame: nothing that changed was left out.
    fn update_screen(&mut self) {
        match &self.paint {
            paint::Paint::Nothing => {}
            paint::Paint::All => self.screen.copy_from_slice(&self.pixels),
            paint::Paint::Parts(areas) => {
                for a in areas {
                    for y in a.y..a.y + a.height.get() {
                        let start = (y * self.width + a.x) as usize;
                        let row = start..start + a.width.get() as usize;
                        self.screen[row.clone()].copy_from_slice(&self.pixels[row]);
                    }
                }
            }
        }
        assert!(
            self.screen == self.pixels,
            "{:?} left something that changed unpainted",
            self.paint
        );
    }

    /// Draw until a change made by the last input, or by the test, shows:
    /// one frame applies it, the next is laid out with it.
    pub(crate) fn settle(&mut self) {
        self.frame(vec![]);
        self.frame(vec![]);
    }

    /// Whether a widget with this accessible name is on the window.
    pub(crate) fn shows(&self, name: &str) -> bool {
        self.widgets.iter().any(|w| w.name == name)
    }

    /// Where the first widget whose accessible name matches is.
    pub(crate) fn rect_where(&self, matches: impl Fn(&str) -> bool) -> egui::Rect {
        let found = self.widgets.iter().find(|w| matches(&w.name));
        found.expect("no such widget").rect
    }

    /// Press the one button or field with this accessible name.
    pub(crate) fn click(&mut self, name: &str) {
        let found: Vec<egui::Pos2> = self
            .widgets
            .iter()
            .filter(|w| w.pressable && w.name == name)
            .map(|w| w.rect.center())
            .collect();
        let [pos] = found[..] else {
            let names: Vec<&str> = self
                .widgets
                .iter()
                .filter(|w| w.pressable)
                .map(|w| w.name.as_str())
                .collect();
            panic!(
                "{} widgets named {name:?}; there are {names:?}",
                found.len()
            );
        };
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        self.frame(vec![egui::Event::PointerMoved(pos)]);
        self.frame(vec![button(true)]);
        self.frame(vec![button(false)]);
        self.frame(vec![egui::Event::PointerGone]);
        self.settle();
    }

    /// Type into the focused field, then press Enter.
    pub(crate) fn type_and_enter(&mut self, text: &str) {
        self.frame(vec![egui::Event::Text(text.into())]);
        self.frame(vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }]);
        self.settle();
    }

    /// The window as last drawn.
    pub(crate) fn picture(&self) -> image::RgbaImage {
        let bytes = self
            .pixels
            .iter()
            .flat_map(|&[r, g, b, _]| [r, g, b, 255])
            .collect();
        image::RgbaImage::from_raw(self.width, self.height, bytes).unwrap()
    }
}

fn widget((_, node): &(egui::accesskit::NodeId, egui::accesskit::Node)) -> Option<Widget> {
    use egui::accesskit::Action;
    let bounds = node.bounds()?;
    let name = node.label().or(node.placeholder()).or(node.value())?;
    Some(Widget {
        name: name.to_string(),
        rect: egui::Rect::from_min_max(
            egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
            egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
        ),
        pressable: !node.is_disabled()
            && (node.supports_action(Action::Click) || node.supports_action(Action::Focus)),
    })
}
