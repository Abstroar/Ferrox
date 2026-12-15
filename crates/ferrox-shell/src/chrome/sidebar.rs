//! The side panel: the AI pane, bookmarks, and the model's activity.

use crate::*;

/// The right sidebar: the AI and Bookmarks panes.
pub(crate) fn draw_sidebar(ui: &mut egui::Ui, state: &mut BrowserState) {
    let ctx = &ui.ctx().clone();
    if state.bookmarks_dirty && state.tab().sidebar_tab == SidebarTab::Bookmarks {
        state.refresh_bookmarks();
    }
    let Some(panel) = state.layout.panel(Component::Sidebar, "sidebar") else {
        return;
    };
    panel.show_inside(ui, |ui| {
        // Tab selector
        ui.horizontal(|ui| {
            let current = state.tab().sidebar_tab;
            for (pane, label) in [
                (SidebarTab::Ai, "AI"),
                (SidebarTab::Bookmarks, "Bookmarks"),
                (SidebarTab::Activity, "Activity"),
            ] {
                if ui.selectable_label(current == pane, label).clicked() {
                    state.tab_mut().sidebar_tab = pane;
                    if pane == SidebarTab::Bookmarks && state.bookmarks_dirty {
                        state.refresh_bookmarks();
                    }
                }
            }
        });
        ui.separator();

        match state.tab().sidebar_tab {
            SidebarTab::Ai => draw_ai_pane(ctx, ui, state),
            SidebarTab::Bookmarks => draw_bookmarks_pane(ui, state),
            SidebarTab::Activity => draw_activity_pane(ctx, ui, state),
        }
    });
}

/// The AI pane: API key entry, model picker, the question box and the
/// conversation.
pub(crate) fn draw_ai_pane(ctx: &egui::Context, ui: &mut egui::Ui, state: &mut BrowserState) {
    ui.heading("Claude AI");
    ui.separator();

    let has_key = state
        .store
        .as_ref()
        .and_then(|s| s.has_api_key().ok())
        .unwrap_or(false)
        || std::env::var("ANTHROPIC_API_KEY").is_ok();

    if !has_key {
        ui.label("No Claude API key configured for this profile.");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut state.tab_mut().api_key_input)
                    .password(true)
                    .hint_text("sk-ant-…")
                    .desired_width(ui.available_width() - 60.0),
            );
            if ui.button("Save").clicked() {
                let key = state.tab().api_key_input.trim().to_string();
                if !key.is_empty() {
                    if let Some(store) = &state.store {
                        state
                            .storage
                            .check("save the API key", store.set_api_key(&key));
                    }
                    state.tab_mut().api_key_input.clear();
                }
            }
        });
        ui.separator();
    }

    // Model picker and "New chat". Changes are collected and
    // applied after the row, outside the borrow of `state`.
    let current_model = state.ai_model().to_string();
    let mut chosen_model: Option<&str> = None;
    let mut new_chat = false;
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("ai_model")
            .selected_text(ferrox_ai::model_name(&current_model))
            .show_ui(ui, |ui| {
                for (id, name) in ferrox_ai::MODELS {
                    if ui.selectable_label(current_model == *id, *name).clicked() {
                        chosen_model = Some(id);
                    }
                }
            });
        let t = state.tab();
        new_chat = ui
            .add_enabled(
                !t.ai_loading && !t.ai_chat.is_empty(),
                egui::Button::new("New chat"),
            )
            .on_hover_text("Forget this tab's conversation")
            .clicked();
    });
    if let Some(model) = chosen_model.filter(|m| *m != current_model) {
        state.set_ai_model(model);
    }
    if new_chat {
        state.tab_mut().ai_chat.clear();
    }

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
    let ask = ui.button("Ask").clicked();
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
    if tab.ai_chat.is_empty() {
        ui.label("Ask a question about this page. Follow-ups remember the conversation.");
    } else {
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for entry in &tab.ai_chat {
                    ui.label(egui::RichText::new(&entry.question).strong());
                    match entry.status {
                        ChatStatus::Streaming if entry.answer.is_empty() => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Asking Claude…");
                            });
                        }
                        ChatStatus::Streaming => {
                            ui.label(&entry.answer);
                            ui.spinner();
                        }
                        ChatStatus::Answered => {
                            ui.label(&entry.answer);
                        }
                        ChatStatus::Failed => {
                            ui.colored_label(ui.visuals().warn_fg_color, &entry.answer);
                        }
                    }
                    ui.add_space(8.0);
                }
            });
    }
}

/// The Bookmarks pane: each bookmark as a link, with a remove button.
pub(crate) fn draw_bookmarks_pane(ui: &mut egui::Ui, state: &mut BrowserState) {
    ui.heading("Bookmarks");
    ui.separator();
    let bookmarks = state.bookmarks_cache.clone();
    if bookmarks.is_empty() {
        ui.label("No bookmarks yet.  Press ★ or Ctrl+D to add one.");
    } else {
        let mut navigate_url: Option<String> = None;
        let mut remove_url: Option<String> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for bm in &bookmarks {
                let label = bm.title.as_deref().unwrap_or(&bm.url);
                ui.horizontal(|ui| {
                    if ui.link(label).on_hover_text(&bm.url).clicked() {
                        navigate_url = Some(bm.url.clone());
                    }
                    if ui.small_button("×").clicked() {
                        remove_url = Some(bm.url.clone());
                    }
                });
            }
        });
        if let Some(url) = navigate_url {
            state.tab_mut().url_input = url.clone();
            state.navigate_push(url);
        }
        if let Some(url) = remove_url {
            if let Some(store) = &state.store {
                state
                    .storage
                    .check("remove the bookmark", store.remove_bookmark(&url));
            }
            if state.tab().current_url == url {
                state.tab_mut().is_bookmarked = false;
            }
            state.bookmarks_dirty = true;
            state.refresh_bookmarks();
        }
    }
}

/// The audit log: every MCP command this profile has run, newest first, with
/// its arguments and how it ended.
pub(crate) fn draw_activity_pane(ctx: &egui::Context, ui: &mut egui::Ui, state: &mut BrowserState) {
    ui.heading("Activity");
    ui.label("What models did in this profile over MCP, newest first.");
    ui.separator();
    if state.audit.recent.is_empty() {
        ui.weak("Nothing yet. Commands a model sends over MCP are listed here.");
        return;
    }
    // The ages below are relative; keep them current while the pane is open.
    ctx.request_repaint_after(Duration::from_secs(1));
    let now_ms = unix_now_ms();
    let visuals = ui.visuals().clone();
    egui::ScrollArea::vertical().show(ui, |ui| {
        for entry in &state.audit.recent {
            let (word, colour) = match entry.outcome {
                ferrox_store::AuditOutcome::Ok => ("ok", egui::Color32::from_rgb(90, 170, 100)),
                ferrox_store::AuditOutcome::Error => ("error", visuals.error_fg_color),
                ferrox_store::AuditOutcome::Pending => ("running", visuals.weak_text_color()),
                ferrox_store::AuditOutcome::Interrupted => ("interrupted", visuals.warn_fg_color),
            };
            ui.horizontal(|ui| {
                let tool = entry.tool.strip_prefix("browser_").unwrap_or(&entry.tool);
                ui.monospace(egui::RichText::new(tool).strong());
                ui.colored_label(colour, word);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let took = entry
                        .duration_ms
                        .map(|ms| format!(", took {ms} ms"))
                        .unwrap_or_default();
                    ui.weak(age(now_ms - entry.started_at_ms))
                        .on_hover_text(format!("#{}{took}", entry.id));
                });
            });
            if !entry.args.is_empty() {
                let short = clip_chars(&entry.args, 160);
                let shown = ui.small(&short);
                if short != entry.args {
                    shown.on_hover_text(&entry.args);
                }
            }
            if let Some(detail) = entry.detail.as_deref().filter(|d| !d.is_empty()) {
                ui.small(egui::RichText::new(detail).color(colour));
            }
            ui.separator();
        }
    });
}

/// "12 s ago", "4 min ago", "3 h ago", "2 d ago".
pub(crate) fn age(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    match s {
        0..=59 => format!("{s} s ago"),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

/// `s` cut to `max` characters, with an ellipsis if anything was cut.
pub(crate) fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

pub(crate) fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}
