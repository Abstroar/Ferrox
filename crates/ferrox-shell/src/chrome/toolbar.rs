//! The toolbar: navigation buttons, the address bar and its suggestions.

use super::theme::{icon_button, icon_toggle};
use crate::*;

/// Back, forward and reload; the address field, with the bookmark star in
/// it; then the downloads, the sidebar and the settings. Returns whether the
/// address field has focus, which is when its history suggestions show.
pub(crate) fn draw_toolbar(ui: &mut egui::Ui, state: &mut BrowserState) -> bool {
    use egui_phosphor::regular as icon;
    let theme = state.theme.clone();
    let mut addr_has_focus = false;
    let Some(panel) = state.layout.panel(Component::Toolbar, "toolbar") else {
        return false;
    };
    let frame = egui::Frame::new()
        .fill(theme.surface)
        .inner_margin(egui::Margin::symmetric(8, 0));
    panel.frame(frame).show_inside(ui, |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let (back, forward) = (state.tab().can_go_back(), state.tab().can_go_forward());
            if icon_button(ui, &theme, icon::ARROW_LEFT, "Back", "Back  (Alt+←)", back).clicked()
            {
                state.go_back();
            }
            if icon_button(
                ui,
                &theme,
                icon::ARROW_RIGHT,
                "Forward",
                "Forward  (Alt+→)",
                forward,
            )
            .clicked()
            {
                state.go_forward();
            }
            if icon_button(
                ui,
                &theme,
                icon::ARROW_CLOCKWISE,
                "Reload",
                "Reload  (Ctrl+R)",
                true,
            )
            .clicked()
            {
                state.reload();
            }
            ui.add_space(6.0);

            // The buttons after the field, so the field can take the rest.
            let side = ui.spacing().interact_size.y + 4.0;
            let after = if state.downloads.is_empty() { 2.0 } else { 3.0 };
            let field_w = (ui.available_width() - after * (side + 2.0) - 16.0).max(120.0);
            addr_has_focus = address_field(ui, state, &theme, field_w);
            ui.add_space(6.0);

            if !state.downloads.is_empty() {
                let running = state
                    .downloads
                    .iter()
                    .filter(|d| d.state == DownloadState::Running)
                    .count();
                let tip = if running > 0 {
                    format!("Downloads: {running} running")
                } else {
                    "Downloads".to_string()
                };
                if icon_toggle(
                    ui,
                    &theme,
                    icon::DOWNLOAD_SIMPLE,
                    "Downloads",
                    &tip,
                    true,
                    state.shelf_open || running > 0,
                )
                .clicked()
                {
                    let open = !state.shelf_open;
                    state.set_shelf_open(open);
                }
            }
            let open = state.tab().show_sidebar;
            if icon_toggle(
                ui,
                &theme,
                icon::SPARKLE,
                "AI sidebar",
                "AI, bookmarks and the model's activity",
                true,
                open,
            )
            .clicked()
            {
                state.tab_mut().show_sidebar = !open;
                state.apply_webview_bounds(state.active_tab);
            }
            if icon_button(
                ui,
                &theme,
                icon::GEAR_SIX,
                "Settings",
                "Settings, history and bookmarks  (Ctrl+,)",
                true,
            )
            .clicked()
            {
                state.open_internal(InternalPage::Settings);
            }
        });
    });
    addr_has_focus
}

/// The address field: a rounded box with what the page is (a padlock on
/// https, a globe otherwise, a magnifier while typing), the address, and the
/// bookmark star or, while the page loads, a spinner. Enter goes there.
/// Returns whether it has focus.
fn address_field(ui: &mut egui::Ui, state: &mut BrowserState, theme: &Theme, width: f32) -> bool {
    use egui_phosphor::regular as icon;
    let ctx = ui.ctx().clone();
    let id = egui::Id::new("address-field");
    let focused = ctx.memory(|m| m.has_focus(id));
    let height = ui.spacing().interact_size.y + 6.0;
    let stroke = if focused {
        egui::Stroke::new(1.5, theme.accent)
    } else {
        egui::Stroke::new(1.0, theme.border)
    };
    let mut has_focus = false;
    let mut submit = false;
    egui::Frame::new()
        .fill(if focused { theme.surface } else { theme.bg })
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(theme.radius.saturating_add(4)))
        .inner_margin(egui::Margin::symmetric(10, 0))
        .show(ui, |ui| {
            ui.set_width(width - 20.0);
            ui.set_height(height);
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let url = state.tab().current_url.clone();
                // Painted rather than a label, so it is named for what it
                // means, not by the icon font's private character.
                let (lead, meaning) = if focused || url.is_empty() {
                    (icon::MAGNIFYING_GLASS, "Search")
                } else if url.starts_with("https://") {
                    (icon::LOCK_SIMPLE, "Secure connection")
                } else {
                    (icon::GLOBE_SIMPLE, "Not a secure connection")
                };
                let (rect, resp) =
                    ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Label, true, meaning)
                });
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    lead,
                    egui::FontId::proportional(14.0),
                    theme.weak,
                );

                // At rest the site stands out from the rest of its address,
                // so a look-alike is easier to catch; while typing, it is all
                // plain text.
                let (strong, weak) = (theme.text, theme.weak);
                let font = egui::FontId::proportional(theme.font_size);
                let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, _wrap: f32| {
                    let text = buf.as_str();
                    let mut job = egui::text::LayoutJob::default();
                    let parts = if focused { None } else { address_parts(text) };
                    match parts {
                        Some((before, host, after)) => {
                            for (part, color) in [(before, weak), (host, strong), (after, weak)] {
                                job.append(
                                    part,
                                    0.0,
                                    egui::TextFormat::simple(font.clone(), color),
                                );
                            }
                        }
                        None => {
                            job.append(text, 0.0, egui::TextFormat::simple(font.clone(), strong))
                        }
                    }
                    ui.fonts_mut(|f| f.layout_job(job))
                };
                // While the model works in this tab, what it is doing, at the
                // field's end: the step to the marker on the tab.
                let step = state
                    .tab()
                    .model_working()
                    .then(|| model_step_galley(ui, &state.tab().model_step, theme));
                let step_w = step.as_ref().map_or(0.0, |g| g.size().x + 22.0);
                let tab = state.tab_mut();
                let mut edit = egui::TextEdit::singleline(&mut tab.url_input)
                    .id(id)
                    .frame(egui::Frame::NONE)
                    .hint_text("Search or enter an address")
                    .layouter(&mut layouter)
                    .desired_width(ui.available_width() - 30.0 - step_w);
                if tab.focus_address_bar {
                    edit = edit.cursor_at_end(true);
                }
                let resp = ui.add(edit);
                if tab.focus_address_bar {
                    resp.request_focus();
                    tab.focus_address_bar = false;
                }
                has_focus = resp.has_focus();
                submit = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if state.tab().nav_loading {
                        ui.add(egui::Spinner::new().size(14.0).color(theme.accent));
                        ctx.request_repaint();
                    } else {
                        let marked = state.tab().is_bookmarked;
                        let has_page = !state.tab().current_url.is_empty();
                        let tip = if marked {
                            "Remove bookmark  (Ctrl+D)"
                        } else {
                            "Bookmark this page  (Ctrl+D)"
                        };
                        let star =
                            icon_toggle(ui, theme, icon::STAR, "Bookmark", tip, has_page, marked);
                        if star.clicked() {
                            state.toggle_bookmark();
                        }
                    }
                    if let Some(galley) = step {
                        model_step(ui, galley, &state.tab().model_step, theme);
                    }
                });
            });
        });
    if submit {
        let raw = state.tab().url_input.clone();
        if let Some(page) = InternalPage::from_url(&raw) {
            state.show_internal(page);
        } else if !raw.is_empty() {
            let url = address_to_url(&raw, state.profile.search.template());
            state.tab_mut().url_input = url.clone();
            state.navigate_push(url);
        }
    }
    has_focus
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

/// The model's step, laid out to fit the address field: a short line, cut
/// with an ellipsis.
fn model_step_galley(ui: &egui::Ui, step: &str, theme: &Theme) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(
        step.to_string(),
        egui::FontId::proportional(theme.font_size - 1.0),
        theme.accent,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(260.0);
    ui.fonts_mut(|f| f.layout_job(job))
}

/// Draw the model's step: an accent dot, the same as the tab's marker, then
/// the step. Its accessible name says whose step it is.
fn model_step(ui: &mut egui::Ui, galley: std::sync::Arc<egui::Galley>, step: &str, theme: &Theme) {
    let size = egui::vec2(galley.size().x + 14.0, galley.size().y);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let name = format!("The model: {step}");
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &name));
    let _ = resp.on_hover_text(&name);
    let dot = egui::pos2(rect.left() + 4.0, rect.center().y);
    ui.painter().circle_filled(dot, 3.0, theme.accent);
    ui.painter().galley(
        egui::pos2(rect.left() + 14.0, rect.center().y - galley.size().y / 2.0),
        galley,
        theme.accent,
    );
}

/// An address split around its site: what comes before the host (the scheme,
/// and any `www.`), the host with its port, and the rest. `None` for anything
/// that is not `scheme://host…`, which is shown plain.
fn address_parts(address: &str) -> Option<(&str, &str, &str)> {
    let start = address.find("://")? + 3;
    let rest = &address[start..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    // Anything before an `@` is a user name, not the site.
    let host_start = rest[..end].rfind('@').map_or(0, |at| at + 1);
    let mut from = start + host_start;
    if address[from..start + end].starts_with("www.") {
        from += 4;
    }
    let to = start + end;
    if from == to {
        return None;
    }
    Some((&address[..from], &address[from..to], &address[to..]))
}

#[cfg(test)]
mod tests {
    use super::address_parts;

    #[test]
    fn the_site_is_picked_out_of_an_address() {
        assert_eq!(
            address_parts("https://www.example.com/a?b#c"),
            Some(("https://www.", "example.com", "/a?b#c"))
        );
        assert_eq!(
            address_parts("http://127.0.0.1:8080"),
            Some(("http://", "127.0.0.1:8080", ""))
        );
        assert_eq!(
            address_parts("ferrox://settings"),
            Some(("ferrox://", "settings", ""))
        );
        // A look-alike's real site is what stands out, not its user name.
        assert_eq!(
            address_parts("https://paypal.com@evil.test/login"),
            Some(("https://paypal.com@", "evil.test", "/login"))
        );
        assert_eq!(address_parts("rust borrow checker"), None);
        assert_eq!(address_parts("about:blank"), None);
        assert_eq!(address_parts("https://"), None);
    }
}
