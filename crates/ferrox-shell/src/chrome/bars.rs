//! The thin bars: the approval bar, the download shelf, the find bar and the
//! status bar.

use super::theme::icon_button;
use crate::*;

/// The oldest MCP request waiting for the user, above the status bar and the
/// shelf: what it would do, where, and Allow / Allow for this session / Deny.
pub(crate) fn draw_approval_bar(ui: &mut egui::Ui, state: &mut BrowserState) {
    let Some(p) = state.approvals.front() else {
        return;
    };
    let more = state.approvals.len() - 1;
    let left = p
        .deadline
        .saturating_duration_since(Instant::now())
        .as_secs();
    let mut decision = None;
    let Some(panel) = state.layout.panel(Component::Approval, "approval") else {
        return;
    };
    let theme = state.theme.clone();
    panel
        .frame(
            egui::Frame::new()
                .fill(theme.surface)
                .stroke(egui::Stroke::new(1.0, theme.border))
                .inner_margin(egui::Margin::symmetric(10, 0)),
        )
        .show_inside(ui, |ui| {
            // From the right: the buttons, then where and how long, and the
            // request in what is left, cut if need be and whole on hover.
            let right_to_left = egui::Layout::right_to_left(egui::Align::Center);
            ui.with_layout(right_to_left, |ui| {
                if ui.button("Deny").clicked() {
                    decision = Some(approval::Decision::Deny);
                }
                if ui
                    .button("Allow for this session")
                    .on_hover_text(format!(
                        "Allow {} without asking until the browser closes",
                        p.key
                    ))
                    .clicked()
                {
                    decision = Some(approval::Decision::Session);
                }
                // The answer most often wanted, set apart from the others.
                let allow =
                    egui::Button::new(egui::RichText::new("Allow").color(egui::Color32::WHITE))
                        .fill(theme.accent);
                if ui.add(allow).clicked() {
                    decision = Some(approval::Decision::Once);
                }
                let queued = if more > 0 {
                    format!(" · {more} more waiting")
                } else {
                    String::new()
                };
                // In a narrow bar the site gives way to the request, which
                // names it on hover: the two must never overlap.
                let small = egui::TextStyle::Small.resolve(ui.style());
                let mut note = format!("on {} · {left} s{queued}", p.site);
                let width = ui
                    .painter()
                    .layout_no_wrap(note.clone(), small, theme.weak)
                    .size()
                    .x;
                if ui.available_width() - width < 200.0 {
                    note = format!("{left} s{queued}");
                }
                ui.label(egui::RichText::new(note).small().color(theme.weak));
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(egui_phosphor::regular::WARNING)
                            .size(16.0)
                            .color(ui.visuals().warn_fg_color),
                    );
                    let ask = format!("The model wants to {}", p.summary);
                    ui.add(egui::Label::new(egui::RichText::new(&ask).strong()).truncate())
                        .on_hover_text(format!("{ask}\n\n{} on {} ({})", p.tool, p.site, p.tab_id));
                });
            });
        });
    if let Some(d) = decision {
        state.decide_approval(d);
    }
}

/// The downloads, newest first, in a strip above the status bar: each a
/// small card with its name and progress, Cancel while running and Show in
/// folder once done; then Clear finished and Hide.
pub(crate) fn draw_download_shelf(ui: &mut egui::Ui, state: &mut BrowserState) {
    use egui_phosphor::regular as icon;
    let theme = state.theme.clone();
    let mut cancel = None;
    let mut show = None;
    let mut close = false;
    let mut clear = false;
    let Some(panel) = state.layout.panel(Component::Shelf, "downloads") else {
        return;
    };
    let frame = egui::Frame::new()
        .fill(theme.bg)
        .stroke(egui::Stroke::new(1.0, theme.border))
        .inner_margin(egui::Margin::symmetric(8, 0));
    panel.frame(frame).show_inside(ui, |ui| {
        ui.horizontal_centered(|ui| {
            egui::ScrollArea::horizontal()
                .max_width(ui.available_width() - 80.0)
                .show(ui, |ui| {
                    ui.horizontal_centered(|ui| {
                        for d in &state.downloads {
                            let card = egui::Frame::new()
                                .fill(theme.surface)
                                .stroke(egui::Stroke::new(1.0, theme.border))
                                .corner_radius(egui::CornerRadius::same(theme.radius))
                                .inner_margin(egui::Margin::symmetric(8, 2));
                            card.show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let failed = matches!(d.state, DownloadState::Failed(_));
                                let tint = if failed {
                                    ui.visuals().warn_fg_color
                                } else {
                                    theme.weak
                                };
                                ui.label(egui::RichText::new(icon::FILE).size(15.0).color(tint));
                                let mut name = d.name();
                                if name.chars().count() > 28 {
                                    name = name.chars().take(26).collect::<String>() + "…";
                                }
                                ui.label(name).on_hover_text(d.path.display().to_string());
                                ui.label(egui::RichText::new(d.status()).small().color(tint));
                                match d.state {
                                    DownloadState::Running => {
                                        if icon_button(
                                            ui,
                                            &theme,
                                            icon::X,
                                            "Cancel download",
                                            "Cancel",
                                            true,
                                        )
                                        .clicked()
                                        {
                                            cancel = Some(d.id);
                                        }
                                    }
                                    DownloadState::Done => {
                                        if icon_button(
                                            ui,
                                            &theme,
                                            icon::FOLDER_OPEN,
                                            "Show in folder",
                                            "Show in folder",
                                            true,
                                        )
                                        .clicked()
                                        {
                                            show = Some(d.path.clone());
                                        }
                                    }
                                    _ => {}
                                }
                            });
                        }
                    });
                });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                close = icon_button(
                    ui,
                    &theme,
                    icon::X,
                    "Hide downloads",
                    "Hide downloads",
                    true,
                )
                .clicked();
                let finished = state
                    .downloads
                    .iter()
                    .any(|d| d.state != DownloadState::Running);
                clear = icon_button(
                    ui,
                    &theme,
                    icon::BROOM,
                    "Clear finished downloads",
                    "Clear finished downloads (the files stay)",
                    finished,
                )
                .clicked();
            });
        });
    });
    if let Some(path) = show {
        show_in_folder(&path);
    }
    if let Some(id) = cancel {
        if !state.engine.cancel_download(id) {
            tracing::warn!("download {id} could not be cancelled");
        }
    }
    if clear {
        state
            .downloads
            .retain(|d| d.state == DownloadState::Running);
        if state.downloads.is_empty() {
            state.resize_webviews();
        }
    }
    if close {
        state.set_shelf_open(false);
    }
}

/// The Ctrl+F find-in-page bar, under the toolbar: the query, previous and
/// next, and close. Enter finds the next match, Shift+Enter the previous.
pub(crate) fn draw_find_bar(ui: &mut egui::Ui, state: &mut BrowserState) {
    use egui_phosphor::regular as icon;
    let ctx = ui.ctx().clone();
    let theme = state.theme.clone();
    let Some(panel) = state.layout.panel(Component::Find, "find") else {
        return;
    };
    let frame = egui::Frame::new()
        .fill(theme.surface)
        .inner_margin(egui::Margin::symmetric(10, 0));
    let (mut next, mut previous, mut close) = (false, false, false);
    panel.frame(frame).show_inside(ui, |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let tab = state.tab_mut();
            let resp = ui.add(
                egui::TextEdit::singleline(&mut tab.find_query)
                    .hint_text("Find in page")
                    .desired_width(220.0),
            );
            if tab.focus_find_bar {
                resp.request_focus();
                tab.focus_find_bar = false;
            }
            if resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                if ctx.input(|i| i.modifiers.shift) {
                    previous = true;
                } else {
                    next = true;
                }
                // Keep typing: the next Enter finds the next match.
                resp.request_focus();
            }
            ui.add_space(4.0);
            let has_query = !state.tab().find_query.is_empty();
            previous |= icon_button(
                ui,
                &theme,
                icon::CARET_UP,
                "Previous match",
                "Previous  (Shift+Enter)",
                has_query,
            )
            .clicked();
            next |= icon_button(
                ui,
                &theme,
                icon::CARET_DOWN,
                "Next match",
                "Next  (Enter)",
                has_query,
            )
            .clicked();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                close =
                    icon_button(ui, &theme, icon::X, "Close find", "Close  (Esc)", true).clicked();
            });
        });
    });
    let query = state.tab().find_query.clone();
    if next || previous {
        state.find_in_page(&query, previous);
    }
    if close {
        state.tab_mut().find_bar_open = false;
    }
}

/// The URL of the active tab, or a storage failure until it is dismissed.
pub(crate) fn draw_status_bar(ui: &mut egui::Ui, state: &mut BrowserState) {
    let Some(panel) = state.layout.panel(Component::Status, "statusbar") else {
        return;
    };
    let theme = state.theme.clone();
    let frame = egui::Frame::new()
        .fill(theme.bg)
        .inner_margin(egui::Margin::symmetric(10, 0));
    panel.frame(frame).show_inside(ui, |ui| {
        ui.horizontal_centered(|ui| {
            // A storage failure takes the bar until dismissed: nothing else
            // tells the user their history or bookmarks are not being saved.
            if let Some(error) = state.storage.error.clone() {
                ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {error}"));
                if ui.small_button("Dismiss").clicked() {
                    state.storage.error = None;
                }
                return;
            }
            // Likewise a tool policy that could not be read: the model has
            // no tools, and nothing else would say why.
            if let Some(notice) = state.policy_notice.clone() {
                ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {notice}"));
                if ui.small_button("Dismiss").clicked() {
                    state.policy_notice = None;
                }
                return;
            }
            let tab = state.tab();
            let url = match tab.internal {
                Some(page) => page.url(),
                None => tab.current_url.as_str(),
            };
            let text = if url.is_empty() { "Ready" } else { url };
            ui.label(egui::RichText::new(text).small().color(theme.weak));
        });
    });
}

/// The page in this tab asks for a permission: a second download, the
/// camera, location. Asked here, under the toolbar, as browsers do; the
/// development tools may not press it, so a model cannot answer for you.
pub(crate) fn draw_permission_bar(ui: &mut egui::Ui, state: &mut BrowserState) {
    use egui_phosphor::regular as icon;
    let Some(ask) = state.tab().permissions.first().cloned() else {
        return;
    };
    let more = state.tab().permissions.len() - 1;
    let theme = state.theme.clone();
    let Some(panel) = state.layout.panel(Component::Permission, "permission") else {
        return;
    };
    let mut answer = None;
    // No stroke: the panel draws its own line, and a stroke would make the
    // bar taller than the layout says, under the page.
    let frame = egui::Frame::new()
        .fill(theme.surface)
        .inner_margin(egui::Margin::symmetric(10, 0));
    panel.frame(frame).show_inside(ui, |ui| {
        ui.horizontal_centered(|ui| {
            let glyph = if ask.kind == 7 {
                icon::DOWNLOAD_SIMPLE
            } else {
                icon::SHIELD_WARNING
            };
            ui.label(egui::RichText::new(glyph).size(16.0).color(theme.accent));
            ui.label(egui::RichText::new(&ask.site).strong());
            ui.label(format!("wants to {}", crate::permission_words(ask.kind)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Block").clicked() {
                    answer = Some(false);
                }
                let allow =
                    egui::Button::new(egui::RichText::new("Allow").color(egui::Color32::WHITE))
                        .fill(theme.accent);
                if ui.add(allow).clicked() {
                    answer = Some(true);
                }
                if more > 0 {
                    ui.label(
                        egui::RichText::new(format!("{more} more waiting"))
                            .small()
                            .color(theme.weak),
                    );
                }
            });
        });
    });
    if let Some(allow) = answer {
        let tab = state.tab_mut();
        tab.permissions.retain(|a| a.id != ask.id);
        tab.view.answer_permission(ask.id, allow);
        tracing::info!(site = %ask.site, kind = ask.kind, allow, "permission answered");
    }
}
