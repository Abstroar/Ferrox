//! The thin bars: the approval bar, the download shelf, the find bar and the
//! status bar.

use crate::*;

/// The oldest MCP request waiting for the user, above the status bar and the
/// shelf: what it would do, where, and Allow / Allow for this session / Deny.
pub(crate) fn draw_approval_bar(ui: &mut egui::Ui, state: &mut BrowserState) {
    let ctx = &ui.ctx().clone();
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
    panel
        .frame(
            egui::Frame::side_top_panel(&ctx.global_style())
                .fill(ctx.global_style().visuals.extreme_bg_color),
        )
        .show_inside(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.colored_label(ui.visuals().warn_fg_color, "⚠");
                ui.label(egui::RichText::new(format!("The model wants to {}", p.summary)).strong())
                    .on_hover_text(format!("{} on {} ({})", p.tool, p.site, p.tab_id));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Deny").clicked() {
                        decision = Some(approval::Decision::Deny);
                    }
                    if ui
                        .button("Allow for this session")
                        .on_hover_text(format!(
                            "Allow {} without asking until the browser closes",
                            p.tool
                        ))
                        .clicked()
                    {
                        decision = Some(approval::Decision::Session);
                    }
                    // The answer most often wanted, set apart from the others.
                    let allow =
                        egui::Button::new(egui::RichText::new("Allow").color(egui::Color32::WHITE))
                            .fill(state.theme.accent);
                    if ui.add(allow).clicked() {
                        decision = Some(approval::Decision::Once);
                    }
                    let queued = if more > 0 {
                        format!(" · {more} more waiting")
                    } else {
                        String::new()
                    };
                    ui.label(
                        egui::RichText::new(format!("on {} · {left} s{queued}", p.site)).small(),
                    );
                });
            });
        });
    if let Some(d) = decision {
        state.decide_approval(d);
    }
}

/// The downloads, newest first, in a strip above the status bar: progress
/// and Cancel while running, Show in folder once done.
pub(crate) fn draw_download_shelf(ui: &mut egui::Ui, state: &mut BrowserState) {
    let mut cancel = None;
    let mut close = false;
    let mut clear = false;
    let Some(panel) = state.layout.panel(Component::Shelf, "downloads") else {
        return;
    };
    panel.show_inside(ui, |ui| {
        ui.horizontal_centered(|ui| {
            egui::ScrollArea::horizontal()
                .max_width(ui.available_width() - 150.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for d in &state.downloads {
                            ui.group(|ui| {
                                let mut name = d.name();
                                if name.chars().count() > 28 {
                                    name = name.chars().take(26).collect::<String>() + "…";
                                }
                                ui.label(egui::RichText::new(name).strong())
                                    .on_hover_text(d.path.display().to_string());
                                let status = egui::RichText::new(d.status()).small();
                                match &d.state {
                                    DownloadState::Failed(_) => {
                                        ui.colored_label(ui.visuals().warn_fg_color, status);
                                    }
                                    _ => {
                                        ui.label(status);
                                    }
                                }
                                match d.state {
                                    DownloadState::Running => {
                                        if ui.small_button("×").on_hover_text("Cancel").clicked() {
                                            cancel = Some(d.id);
                                        }
                                    }
                                    DownloadState::Done => {
                                        if ui
                                            .small_button("Show")
                                            .on_hover_text("Show in folder")
                                            .clicked()
                                        {
                                            show_in_folder(&d.path);
                                        }
                                    }
                                    _ => {}
                                }
                            });
                        }
                    });
                });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("×")
                    .on_hover_text("Hide downloads")
                    .clicked()
                {
                    close = true;
                }
                if state
                    .downloads
                    .iter()
                    .any(|d| d.state != DownloadState::Running)
                    && ui
                        .small_button("Clear")
                        .on_hover_text("Remove finished downloads")
                        .clicked()
                {
                    clear = true;
                }
            });
        });
    });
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

/// The Ctrl+F find-in-page bar.
pub(crate) fn draw_find_bar(ctx: &egui::Context, state: &mut BrowserState) {
    egui::Area::new(egui::Id::new("find_bar"))
        .anchor(
            egui::Align2::RIGHT_TOP,
            egui::vec2(-12.0, state.page_bounds(state.active_tab).y as f32 + 6.0),
        )
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let tab = state.tab_mut();
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut tab.find_query)
                            .hint_text("Find in page…")
                            .desired_width(160.0),
                    );
                    if tab.focus_find_bar {
                        resp.request_focus();
                        tab.focus_find_bar = false;
                    }
                    let enter = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                    let find_next = ui.button("Find").clicked() || enter;
                    let close = ui.button("×").clicked();

                    if find_next {
                        let query = state.tab().find_query.clone();
                        state.find_in_page(&query, false);
                    }
                    if close {
                        state.tab_mut().find_bar_open = false;
                    }
                });
            });
        });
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
