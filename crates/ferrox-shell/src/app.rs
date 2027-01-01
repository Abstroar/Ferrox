//! The window and its event loop: `run`, start-up, and turning winit's events
//! into browser actions.

use crate::*;

/// How often the event loop wakes to drain its channels when nothing else wakes
/// it. One frame at 60 Hz: the longest a WebView2 callback, an AI chunk or an
/// MCP command waits to be picked up. Waking costs a few `try_recv`s; only a
/// change repaints.
const POLL_INTERVAL: Duration = Duration::from_millis(16);

/// How long the event loop sleeps when nothing is in flight (`needs_ticks`
/// is false). Input, WebView2's callbacks and MCP commands wake it at once;
/// this bounds only what has no wake of its own, such as a client
/// disconnecting.
const IDLE_WAIT: Duration = Duration::from_secs(1);

/// Wakes the event loop from another thread. Set once, in `run`.
static LOOP_WAKE: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

/// Wake the event loop so `poll` runs now: for a result sent from a tokio
/// task, which no window message announces.
pub(crate) fn wake_loop() {
    if let Some(wake) = LOOP_WAKE.get() {
        wake();
    }
}

/// Logs, once, that the window has been drawn: the start-up mark a profiling
/// trace measures to (`docs/performance.md`).
static FIRST_FRAME: std::sync::Once = std::sync::Once::new();

/// Resolve Escape against whatever is open, innermost first. Returns whether
/// anything was dismissed, so the caller knows to redraw.
///
/// Escape never exits: in a browser it cancels the current thing, and quitting
/// is the window close button or Alt+F4. It used to call `elwt.exit()`, which
/// also made Escape-to-cancel on the group-name field unreachable.
fn handle_escape(state: Option<&mut BrowserState>) -> bool {
    let Some(state) = state else { return false };
    if state.tab().find_bar_open {
        state.tab_mut().find_bar_open = false;
        true
    } else if state.group_input.is_some() {
        state.group_input = None;
        state.group_input_tab = None;
        true
    } else if state.strip_menu.is_some() {
        state.strip_menu = None;
        true
    } else {
        false
    }
}

/// Open the browser window and run until it closes.
///
/// `profile_name` selects a profile directly; `None` shows the profile picker
/// (or auto-selects when zero or one profile exists). `mcp` additionally starts
/// the MCP stdio server on a dedicated thread.
pub fn run(profile_name: Option<String>, mcp: bool) -> Result<()> {
    let event_loop = EventLoop::new()?;
    let proxy = std::sync::Mutex::new(event_loop.create_proxy());
    let _ = LOOP_WAKE.set(Box::new(move || {
        if let Ok(proxy) = proxy.lock() {
            let _ = proxy.send_event(());
        }
    }));
    // Create the MCP command bus and launch the server thread if requested.
    // The bus is created here (inside the shell) so MCP is not a separate layer.
    // Each command wakes the event loop, so it is picked up at once rather
    // than at the next POLL_INTERVAL tick.
    let cmd_rx: Option<CommandReceiver> = if mcp {
        let (sender, receiver) = ferrox_api::command_bus();
        let sender = sender.with_wake(Arc::new(wake_loop));
        std::thread::Builder::new()
            .name("ferrox-mcp".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("MCP thread runtime");
                rt.block_on(mcp::serve(sender));
            })
            .expect("MCP thread spawn");
        Some(receiver)
    } else {
        None
    };
    let (initial_profile, picker_profiles) = resolve_startup_profile(profile_name);
    let window_title = match &initial_profile {
        Some(p) => format!("ferrox — {}", p.name),
        None => "ferrox — Choose Profile".to_string(),
    };

    let mut app = App {
        startup: Some(Startup {
            profile: initial_profile,
            mcp,
            picker_profiles,
            window_title,
        }),
        cmd_rx,
        ui: None,
        failed: None,
    };
    event_loop.run_app(&mut app)?;
    match app.failed {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// What `run` resolved before the event loop started, for the first `resumed`.
struct Startup {
    pub(crate) profile: Option<ferrox_config::ProfileConfig>,
    /// Started with `--mcp`.
    pub(crate) mcp: bool,
    /// The picker's profiles, when there is no single profile to open.
    picker_profiles: Option<Vec<String>>,
    window_title: String,
}

/// Everything that needs the window. winit hands out windows only from inside
/// the running event loop, so this is built on the first `resumed`.
struct Ui {
    pub(crate) window: Arc<winit::window::Window>,
    /// Kept alive for as long as `surface`.
    _sb_context: softbuffer::Context<Arc<winit::window::Window>>,
    pub(crate) surface: softbuffer::Surface<Arc<winit::window::Window>, Arc<winit::window::Window>>,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    browser_state: Option<BrowserState>,
    pub(crate) picker: Option<ProfilePickerState>,
    /// Started with `--mcp`, for a profile chosen later in the picker.
    pub(crate) mcp: bool,
    /// Draws egui's output into the window buffer, re-rasterising only what
    /// changed since the last frame.
    pub(crate) renderer: egui_software_backend::EguiSoftwareRender,
    /// The last frame painted, to paint only what the next one changes.
    painted: paint::LastFrame,
    /// The window was resized, moved, hidden or shown since: paint all of it.
    spoilt: bool,
    /// When egui last asked to be repainted (a spinner, an animation, a
    /// tooltip delay); `None` when it has not.
    repaint_at: Option<Instant>,
    /// When the last frame was drawn, to keep repaints to one per
    /// `POLL_INTERVAL`.
    last_frame: Instant,
    /// A repaint is owed but waits for `last_frame + POLL_INTERVAL`.
    redraw_owed: bool,
    /// The development tools' view of the chrome, and input for its next frame.
    #[cfg(feature = "dev-tools")]
    pub(crate) dev: devtools::DevTools,
}

impl Ui {
    pub(crate) fn new(event_loop: &ActiveEventLoop, startup: Startup) -> Result<Self> {
        let window = Arc::new(
            event_loop.create_window(
                winit::window::Window::default_attributes()
                    .with_title(startup.window_title)
                    .with_inner_size(winit::dpi::LogicalSize::new(VIEWPORT_W, VIEWPORT_H)),
            )?,
        );

        let sb_context = softbuffer::Context::new(window.clone())
            .map_err(|e| anyhow::anyhow!("softbuffer context: {e}"))?;
        let surface = softbuffer::Surface::new(&sb_context, window.clone())
            .map_err(|e| anyhow::anyhow!("softbuffer surface: {e}"))?;

        let egui_ctx = egui::Context::default();
        // The development tools find the chrome's widgets in the accessibility
        // tree egui builds each frame once this is on.
        #[cfg(feature = "dev-tools")]
        egui_ctx.enable_accesskit();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &*window,
            None,
            None,
            None,
        );

        let mut browser_state: Option<BrowserState> = startup
            .profile
            .map(|p| BrowserState::new(p, window.clone(), startup.mcp))
            .transpose()?;
        if let Some(st) = &mut browser_state {
            st.restore_session();
            st.open_startup_page();
        }
        // The profile's font; the picker, before there is one, gets the default.
        let theme_cfg = browser_state
            .as_ref()
            .map(|st| st.profile.theme.clone())
            .unwrap_or_default();
        egui_ctx.set_fonts(chrome::fonts(&theme_cfg));
        let picker = startup.picker_profiles.map(|profiles| ProfilePickerState {
            profiles,
            new_name: String::new(),
            error: None,
            pending_selection: None,
        });

        Ok(Ui {
            window,
            _sb_context: sb_context,
            surface,
            egui_ctx,
            egui_state,
            browser_state,
            picker,
            mcp: startup.mcp,
            renderer: egui_software_backend::EguiSoftwareRender::new(
                egui_software_backend::ColorFieldOrder::Bgra,
            ),
            painted: paint::LastFrame::default(),
            spoilt: true,
            repaint_at: None,
            last_frame: Instant::now(),
            redraw_owed: false,
            #[cfg(feature = "dev-tools")]
            dev: devtools::DevTools::default(),
        })
    }
}

/// The winit application: the MCP command bus, and the window once it exists.
struct App {
    /// Taken by the first `resumed`.
    pub(crate) startup: Option<Startup>,
    cmd_rx: Option<CommandReceiver>,
    pub(crate) ui: Option<Ui>,
    /// A startup failure, returned from `run` once the loop has exited.
    pub(crate) failed: Option<anyhow::Error>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Windows resumes once; this keeps a second resume from opening a
        // second window.
        let Some(startup) = self.startup.take() else {
            return;
        };
        match Ui::new(event_loop, startup) {
            Ok(ui) => {
                ui.window.request_redraw();
                self.ui = Some(ui);
            }
            Err(e) => {
                self.failed = Some(e);
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        let Some(Ui {
            window,
            surface,
            egui_ctx,
            egui_state,
            browser_state,
            picker,
            mcp,
            renderer,
            painted,
            spoilt,
            repaint_at,
            last_frame,
            redraw_owed,
            #[cfg(feature = "dev-tools")]
            dev,
            ..
        }) = &mut self.ui
        else {
            return;
        };
        let wev = &event;
        *spoilt |= matches!(
            wev,
            WindowEvent::Resized(_)
                | WindowEvent::Moved(_)
                | WindowEvent::Focused(_)
                | WindowEvent::Occluded(_)
                | WindowEvent::ScaleFactorChanged { .. }
                | WindowEvent::ThemeChanged(_)
        );
        let resp = egui_state.on_window_event(window, wev);
        // egui-winit asks for a repaint on RedrawRequested itself; honouring
        // that would turn every frame into a request for the next one. Other
        // input repaints through `about_to_wait`, which runs right after this
        // batch of events and holds repaints to one per POLL_INTERVAL: a mouse
        // sends far more moves than that.
        if resp.repaint && !matches!(wev, WindowEvent::RedrawRequested) {
            *redraw_owed = true;
        }

        match wev {
            WindowEvent::CloseRequested => {
                if let Some(st) = browser_state {
                    st.save_session();
                }
                event_loop.exit();
            }

            WindowEvent::ModifiersChanged(mods) => {
                if let Some(st) = browser_state {
                    st.alt_held = mods.state().alt_key();
                    st.ctrl_held = mods.state().control_key();
                    st.shift_held = mods.state().shift_key();
                }
            }

            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                if key_event.state == ElementState::Pressed {
                    if let Key::Named(NamedKey::Escape) = &key_event.logical_key {
                        if handle_escape(browser_state.as_mut()) {
                            window.request_redraw();
                        }
                    }
                    if let Some(st) = browser_state {
                        match &key_event.logical_key {
                            Key::Named(NamedKey::ArrowLeft) if st.alt_held => {
                                st.go_back();
                                window.request_redraw();
                            }
                            Key::Named(NamedKey::ArrowRight) if st.alt_held => {
                                st.go_forward();
                                window.request_redraw();
                            }
                            Key::Character(c) if st.ctrl_held => match c.as_str() {
                                "l" | "L" if !st.shift_held => {
                                    st.tab_mut().focus_address_bar = true;
                                    window.request_redraw();
                                }
                                "r" | "R" if !st.shift_held => {
                                    st.reload();
                                    window.request_redraw();
                                }
                                "t" | "T" if !st.shift_held => {
                                    st.new_tab(None);
                                    window.request_redraw();
                                }
                                "w" | "W" if !st.shift_held => {
                                    st.close_tab();
                                    window.request_redraw();
                                }
                                "d" | "D" if !st.shift_held => {
                                    if !st.tab().current_url.is_empty() {
                                        st.toggle_bookmark();
                                        window.request_redraw();
                                    }
                                }
                                "f" | "F" if !st.shift_held => {
                                    st.tab_mut().find_bar_open = true;
                                    st.tab_mut().focus_find_bar = true;
                                    window.request_redraw();
                                }
                                "h" | "H" if !st.shift_held => {
                                    st.open_internal(InternalPage::History);
                                    window.request_redraw();
                                }
                                "o" | "O" if st.shift_held => {
                                    st.open_internal(InternalPage::Bookmarks);
                                    window.request_redraw();
                                }
                                "," => {
                                    st.open_internal(InternalPage::Settings);
                                    window.request_redraw();
                                }
                                "g" | "G" if st.shift_held => {
                                    st.group_input = Some(String::new());
                                    st.group_input_tab = None;
                                    window.request_redraw();
                                }
                                _ => {}
                            },
                            _ => {}
                        }
                    }
                }
            }

            WindowEvent::Resized(_) => {
                if let Some(st) = browser_state {
                    st.resize_webviews();
                }
                window.request_redraw();
            }

            WindowEvent::RedrawRequested => {
                let _frame = tracing::trace_span!("frame").entered();
                *last_frame = Instant::now();
                *spoilt |= paint::system_wants_paint(window);
                // Only on a change: setting a window's title makes Windows
                // repaint it, which arrives as another RedrawRequested, so
                // setting it every frame kept the window painting forever.
                if let Some(st) = browser_state {
                    let page = &st.tab().page_title;
                    let title = if page.is_empty() {
                        format!("ferrox — {}", st.profile.name)
                    } else {
                        format!("{page} — ferrox")
                    };
                    if window.title() != title {
                        window.set_title(&title);
                    }
                }

                let size = window.inner_size();
                let win_w = size.width.max(1);
                let win_h = size.height.max(1);

                #[allow(unused_mut)]
                let mut raw_input = egui_state.take_egui_input(window);
                #[cfg(feature = "dev-tools")]
                raw_input.events.extend(dev.take_input());
                let egui_span = tracing::trace_span!("frame.egui").entered();
                let full_output = egui_ctx.run_ui(raw_input, |ui| {
                    if let Some(p) = picker {
                        draw_profile_picker(ui, p);
                    } else if let Some(st) = browser_state {
                        draw_chrome(ui, st);
                    }
                });
                drop(egui_span);
                #[cfg(feature = "dev-tools")]
                dev.read_tree(full_output.platform_output.accesskit_update.as_ref());
                egui_state.handle_platform_output(window, full_output.platform_output);
                // egui says when it next wants a frame; "never" is a huge
                // duration, which must not be added to an Instant.
                *repaint_at = full_output
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .map(|v| v.repaint_delay)
                    .filter(|d| *d < Duration::from_secs(3600))
                    .map(|d| Instant::now() + d);

                // Profile picker → browser transition
                if let Some(chosen) = picker.as_mut().and_then(|p| p.pending_selection.take()) {
                    match ferrox_config::load_or_create_profile(&chosen)
                        .and_then(|p| BrowserState::new(p, window.clone(), *mcp))
                    {
                        Ok(mut bs) => {
                            window.set_title(&format!("ferrox — {}", bs.profile.name));
                            egui_ctx.set_fonts(chrome::fonts(&bs.profile.theme));
                            bs.restore_session();
                            bs.open_startup_page();
                            *browser_state = Some(bs);
                            *picker = None;
                            window.request_redraw();
                        }
                        Err(e) => {
                            tracing::error!("failed to start profile '{chosen}': {e}");
                            if let Some(p) = picker {
                                p.error = Some(format!("{e}"));
                            }
                        }
                    }
                }

                let clipped = {
                    let _t = tracing::trace_span!("frame.tessellate").entered();
                    egui_ctx.tessellate(full_output.shapes, full_output.pixels_per_point)
                };
                let textures = &full_output.textures_delta;
                let scene = paint::Scene {
                    size: (win_w, win_h),
                    pixels_per_point: full_output.pixels_per_point,
                    page: browser_state.as_ref().and_then(|st| st.page_on_screen()),
                    tab: browser_state.as_ref().map(|st| st.tab().tab_id.clone()),
                };
                let paint = painted.next(clipped, textures, scene, std::mem::take(spoilt));
                tracing::trace!(?paint, "paint");

                // softbuffer — paints only the egui chrome; wry child window covers content
                if paint != paint::Paint::Nothing {
                    surface
                        .resize(
                            NonZeroU32::new(win_w).unwrap(),
                            NonZeroU32::new(win_h).unwrap(),
                        )
                        .expect("resize softbuffer");

                    let raster_span = tracing::trace_span!("frame.raster").entered();
                    let mut buf = surface.buffer_mut().expect("softbuffer buffer");
                    // All of it, whatever changed: the renderer blends onto
                    // what is there, so old pixels must not be.
                    buf.fill(0xFF_F8_F8_F8_u32);
                    // softbuffer's pixels are 0RGB `u32`s, which in memory on
                    // little-endian Windows are the bytes B, G, R, 0.
                    renderer.render(
                        &mut egui_software_backend::BufferMutRef::new(
                            bytemuck::cast_slice_mut(&mut buf),
                            win_w as usize,
                            win_h as usize,
                        ),
                        painted.primitives(),
                        textures,
                        full_output.pixels_per_point,
                    );
                    drop(raster_span);
                    let _t = tracing::trace_span!("frame.present").entered();
                    match paint {
                        paint::Paint::Parts(areas) => {
                            let rect = |a: paint::Area| softbuffer::Rect {
                                x: a.x,
                                y: a.y,
                                width: a.width,
                                height: a.height,
                            };
                            let areas: Vec<_> = areas.into_iter().map(rect).collect();
                            buf.present_with_damage(&areas)
                        }
                        _ => buf.present(),
                    }
                    .expect("softbuffer present");
                }
                #[cfg(feature = "dev-tools")]
                if dev.frame_done(last_frame.elapsed()) {
                    window.request_redraw();
                }
                FIRST_FRAME.call_once(|| tracing::trace!("first frame"));
            }

            _ => {}
        }
    }

    /// Runs after each batch of events: drains every channel, answers MCP
    /// commands, and repaints only when something changed. The loop then sleeps
    /// until the next tick, so an idle window costs almost nothing, while a
    /// result from a WebView callback, the AI stream or the MCP bus waits at
    /// most one tick.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(Ui {
            window,
            browser_state,
            repaint_at,
            last_frame,
            redraw_owed,
            #[cfg(feature = "dev-tools")]
            dev,
            ..
        }) = &mut self.ui
        else {
            return;
        };
        let _tick = tracing::trace_span!("tick").entered();
        let mut redraw = false;
        if let Some(st) = browser_state.as_mut() {
            let _t = tracing::trace_span!("tick.poll").entered();
            redraw |= st.poll();
        }
        // Poll the MCP command bus (non-blocking — never stalls the event loop).
        // A command may change anything on screen, so each one repaints.
        if let Some(rx) = &mut self.cmd_rx {
            while let Some((cmd, tx)) = rx.try_recv() {
                redraw = true;
                if let Some(st) = browser_state.as_mut() {
                    st.dispatch_audited(cmd, tx);
                } else {
                    let _ = tx.send(BrowserResponse::Error("browser not ready".into()));
                }
            }
            // Development commands that passed the policy, answered with the
            // window, which they need.
            #[cfg(feature = "dev-tools")]
            if let Some(st) = browser_state.as_mut() {
                for (cmd, tx) in std::mem::take(&mut st.dev_queue) {
                    dev.handle(cmd, tx, window, st);
                }
            }
            if let Some(st) = browser_state.as_ref() {
                rx.publish_events(st.events.mark());
            }
            // The MCP server stopped: its client went away. A browser started
            // with `--mcp` exists for that client, so it goes too, saving its
            // session as a closed window would.
            if rx.is_closed() {
                tracing::info!("MCP client disconnected — exiting");
                if let Some(st) = browser_state.as_mut() {
                    st.save_session();
                }
                event_loop.exit();
                return;
            }
        }
        let now = Instant::now();
        if repaint_at.is_some_and(|at| at <= now) {
            *repaint_at = None;
            redraw = true;
        }
        // Tick every POLL_INTERVAL while something is in flight; otherwise
        // sleep until egui's next repaint, the session check, or IDLE_WAIT.
        let wait = match browser_state.as_ref() {
            Some(st) if !st.needs_ticks() => IDLE_WAIT,
            _ => POLL_INTERVAL,
        };
        let mut until = now + wait;
        if let Some(at) = *repaint_at {
            until = until.min(at);
        }
        if let Some(st) = browser_state.as_ref() {
            until = until.min(st.next_session_check);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(until.max(now)));
        // At most one frame per POLL_INTERVAL. Without the cap, anything
        // animating (the loading spinner) asked for its next frame at once,
        // the loop came straight back here, and the chrome repainted 250-850
        // times a second while a page loaded (docs/performance.md).
        *redraw_owed |= redraw;
        if *redraw_owed {
            let due = *last_frame + POLL_INTERVAL;
            if due <= now {
                *redraw_owed = false;
                window.request_redraw();
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(due));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One thing per press, the find bar first; with nothing open the key is
    /// the page's.
    #[test]
    fn escape_closes_one_thing_at_a_time() {
        let mut b = crate::testing::Browser::new(1000, 640, |_| {});
        b.state.tab_mut().find_bar_open = true;
        b.state.group_input = Some("Wo".into());
        assert!(handle_escape(Some(&mut b.state)));
        assert!(!b.state.tab().find_bar_open);
        assert!(b.state.group_input.is_some());
        assert!(handle_escape(Some(&mut b.state)));
        assert!(b.state.group_input.is_none());
        assert!(!handle_escape(Some(&mut b.state)));
        assert!(!handle_escape(None));
    }
}
