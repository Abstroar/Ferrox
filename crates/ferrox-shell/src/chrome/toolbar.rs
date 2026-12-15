//! The toolbar: navigation buttons, the address bar and its suggestions.

use crate::*;

/// Back, forward, the sidebar and bookmark toggles, and the address bar.
/// Returns whether the address bar has focus, which is when its history
/// suggestions show.
pub(crate) fn draw_toolbar(ui: &mut egui::Ui, state: &mut BrowserState) -> bool {
    let ctx = &ui.ctx().clone();
    let mut addr_has_focus = false;
    let Some(panel) = state.layout.panel(Component::Toolbar, "toolbar") else {
        return false;
    };
    panel.show_inside(ui, |ui| {
        ui.horizontal_centered(|ui| {
            let (back, forward) = (state.tab().can_go_back(), state.tab().can_go_forward());
            if ui
                .add_enabled(back, egui::Button::new("◀"))
                .on_hover_text("Back (Alt+←)")
                .clicked()
            {
                state.go_back();
            }
            if ui
                .add_enabled(forward, egui::Button::new("▶"))
                .on_hover_text("Forward (Alt+→)")
                .clicked()
            {
                state.go_forward();
            }
            if ui.button("⟳").on_hover_text("Reload (Ctrl+R)").clicked() {
                state.reload();
            }
            ui.separator();

            let was_open = state.tab().show_sidebar;
            let label = if was_open { "AI ▶" } else { "AI ◀" };
            if ui.button(label).clicked() {
                state.tab_mut().show_sidebar = !was_open;
                state.apply_webview_bounds(state.active_tab);
            }

            let star = if state.tab().is_bookmarked {
                "★"
            } else {
                "☆"
            };
            if ui
                .button("⚙")
                .on_hover_text("Settings, history and bookmarks  (Ctrl+,)")
                .clicked()
            {
                state.open_internal(InternalPage::Settings);
            }
            if !state.downloads.is_empty() {
                let running = state
                    .downloads
                    .iter()
                    .filter(|d| d.state == DownloadState::Running)
                    .count();
                let label = if running > 0 {
                    format!("⬇ {running}")
                } else {
                    "⬇".to_string()
                };
                if ui.button(label).on_hover_text("Downloads").clicked() {
                    let open = !state.shelf_open;
                    state.set_shelf_open(open);
                }
            }
            if ui
                .button(star)
                .on_hover_text(if state.tab().is_bookmarked {
                    "Remove bookmark  (Ctrl+D)"
                } else {
                    "Bookmark this page  (Ctrl+D)"
                })
                .clicked()
                && !state.tab().current_url.is_empty()
            {
                state.toggle_bookmark();
            }
            ui.separator();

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
            addr_has_focus = resp.has_focus();

            if tab.nav_loading {
                ui.spinner();
                ctx.request_repaint();
            } else {
                let go = ui.button("Go").clicked();
                let enter = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                if go || enter {
                    let raw = state.tab().url_input.clone();
                    if let Some(page) = InternalPage::from_url(&raw) {
                        state.show_internal(page);
                    } else if !raw.is_empty() {
                        let url = address_to_url(&raw, state.profile.search.template());
                        state.tab_mut().url_input = url.clone();
                        state.navigate_push(url);
                    }
                }
            }
        });
    });
    addr_has_focus
}

/// History matches for what is typed in the address bar, under it.
pub(crate) fn draw_address_suggestions(ctx: &egui::Context, state: &mut BrowserState) {
    // Just below the toolbar, wherever the layout puts it.
    let below = state
        .layout
        .inner_edge(Component::Toolbar, &|c| state.bar_showing(c))
        .unwrap_or(0);
    let query = state.tab().url_input.clone();
    let suggestions: Vec<ferrox_store::HistoryEntry> = if query.is_empty() {
        Vec::new()
    } else {
        // Best effort, and run every frame while typing: a failure here
        // only means no suggestions, and recording it would log each frame.
        state
            .store
            .as_ref()
            .and_then(|s| s.search_history(&query, 8).ok())
            .unwrap_or_default()
    };
    if !suggestions.is_empty() {
        egui::Area::new(egui::Id::new("addr_suggestions"))
            .fixed_pos(egui::pos2(70.0, below as f32))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(320.0);
                    let mut chosen: Option<String> = None;
                    for entry in &suggestions {
                        let label = entry
                            .title
                            .as_deref()
                            .filter(|t| !t.is_empty())
                            .unwrap_or(&entry.url);
                        let text = format!("{label}  —  {}", entry.url);
                        if ui.selectable_label(false, text).clicked() {
                            chosen = Some(entry.url.clone());
                        }
                    }
                    if let Some(url) = chosen {
                        state.tab_mut().url_input = url.clone();
                        state.navigate_push(url);
                    }
                });
            });
    }
}
