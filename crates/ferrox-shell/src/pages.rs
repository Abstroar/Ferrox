//! The browser's own pages — `ferrox://settings`, `ferrox://history`,
//! `ferrox://bookmarks` — drawn by egui in the content area while the tab's
//! web page is hidden (nothing egui draws can overlap a page).
//!
//! Each page collects what was clicked into an action and applies it after
//! drawing, so no store call or navigation happens while a row is borrowed.

use crate::{ai_model, BrowserState, InternalPage};

/// State the pages keep between frames. Reset when a page is opened.
#[derive(Default)]
pub(crate) struct PagesState {
    /// The settings form: a copy of the profile, saved only on Save.
    pub settings: Option<ferrox_config::ProfileConfig>,
    /// What the last Save did: `Ok` text or the error.
    pub settings_notice: Option<Result<String, String>>,
    pub history_query: String,
    /// History rows for the query they were loaded for.
    pub history: Option<(String, Vec<ferrox_store::HistoryEntry>)>,
    /// "Clear all history" was pressed once and waits for confirmation.
    pub confirm_clear: bool,
    pub bookmark_filter: String,
    /// The bookmark being renamed: its URL and the title being typed.
    pub bookmark_edit: Option<(String, String)>,
}

/// Rows loaded on the history page at most.
const HISTORY_ROWS: u32 = 500;

pub(crate) fn draw(ui: &mut egui::Ui, state: &mut BrowserState, page: InternalPage) {
    ui.horizontal(|ui| {
        for p in InternalPage::ALL {
            let label = egui::RichText::new(p.title()).heading();
            if ui.selectable_label(p == page, label).clicked() && p != page {
                state.show_internal(p);
            }
            ui.add_space(8.0);
        }
    });
    ui.separator();
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.set_max_width(820.0);
            match page {
                InternalPage::Settings => settings(ui, state),
                InternalPage::History => history(ui, state),
                InternalPage::Bookmarks => bookmarks(ui, state),
            }
        });
}

// ── Settings ──────────────────────────────────────────────────────────────────

const ENGINES: [(&str, &str); 3] = [
    ("duckduckgo", "DuckDuckGo"),
    ("google", "Google"),
    ("bing", "Bing"),
];

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(14.0);
    ui.label(egui::RichText::new(title).strong().size(15.0));
    ui.add_space(4.0);
}

fn hint(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).small().weak());
}

fn settings(ui: &mut egui::Ui, state: &mut BrowserState) {
    let saved = state.profile.clone();
    let mcp = state.mcp;
    let draft = state.pages.settings.get_or_insert_with(|| saved.clone());

    if let Ok(path) = ferrox_config::config_path(&saved.name) {
        hint(
            ui,
            &format!("Profile “{}” — saved in {}", saved.name, path.display()),
        );
    }

    section(ui, "On startup");
    ui.horizontal(|ui| {
        ui.label("Home page");
        ui.add(
            egui::TextEdit::singleline(&mut draft.startup.homepage)
                .hint_text("blank")
                .desired_width(360.0),
        );
    });
    hint(
        ui,
        "Opened at launch and in every new tab. Empty leaves new tabs blank.",
    );
    ui.checkbox(
        &mut draft.startup.restore_session,
        "Reopen the tabs and groups from last time",
    );
    if mcp {
        hint(
            ui,
            "This window was started with --mcp, so it never restores or saves tabs.",
        );
    }

    section(ui, "Search");
    let lower = draft.search.engine.trim().to_ascii_lowercase();
    let known = ENGINES
        .iter()
        .find(|(id, _)| *id == lower || (lower == "ddg" && *id == "duckduckgo"));
    let shown = known.map_or("Custom", |(_, name)| *name);
    ui.horizontal(|ui| {
        ui.label("Address bar searches with");
        egui::ComboBox::from_id_salt("search_engine")
            .selected_text(shown)
            .show_ui(ui, |ui| {
                for (id, name) in ENGINES {
                    if ui.selectable_label(shown == name, name).clicked() {
                        draft.search.engine = id.to_string();
                    }
                }
                if ui.selectable_label(known.is_none(), "Custom").clicked() && known.is_some() {
                    draft.search.engine = "https://".into();
                }
            });
    });
    if known.is_none() {
        ui.horizontal(|ui| {
            ui.label("Search URL");
            ui.add(
                egui::TextEdit::singleline(&mut draft.search.engine)
                    .hint_text("https://example.com/search?q=%s")
                    .desired_width(360.0),
            );
        });
        if !draft.search.engine.contains("%s") {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "Put %s where the search words go; without it DuckDuckGo is used.",
            );
        }
    }

    section(ui, "Downloads");
    ui.horizontal(|ui| {
        ui.label("Save files in");
        ui.add(
            egui::TextEdit::singleline(&mut draft.downloads.dir)
                .hint_text("your Downloads folder")
                .desired_width(360.0),
        );
    });
    let dir = draft.downloads.dir.trim();
    if !dir.is_empty() && !std::path::Path::new(dir).is_dir() {
        ui.colored_label(ui.visuals().warn_fg_color, "There is no such folder.");
    }

    section(ui, "History");
    ui.horizontal(|ui| {
        ui.label("Keep history for");
        ui.add(
            egui::DragValue::new(&mut draft.history.keep_days)
                .range(0..=3650)
                .suffix(" days"),
        );
    });
    hint(
        ui,
        "0 keeps everything. Older visits are deleted when you save and at each launch.",
    );

    section(ui, "AI sidebar");
    let model = ai_model(draft).to_string();
    ui.horizontal(|ui| {
        ui.label("Model");
        egui::ComboBox::from_id_salt("ai_model")
            .selected_text(ferrox_ai::model_name(&model))
            .show_ui(ui, |ui| {
                for (id, name) in ferrox_ai::MODELS {
                    if ui.selectable_label(model == *id, *name).clicked() {
                        draft.ai.model = Some(id.to_string());
                    }
                }
            });
    });

    section(ui, "Network");
    let mut proxy = draft.network.proxy.clone().unwrap_or_default();
    ui.horizontal(|ui| {
        ui.label("Proxy");
        ui.add(
            egui::TextEdit::singleline(&mut proxy)
                .hint_text("none, e.g. http://proxy.corp:8080")
                .desired_width(360.0),
        );
    });
    draft.network.proxy = Some(proxy).filter(|p| !p.trim().is_empty());
    hint(
        ui,
        "Used for favicons and the AI sidebar. Web pages use Windows' proxy settings.",
    );

    section(ui, "Appearance");
    for (label, value) in [
        ("Accent", &mut draft.theme.primary_color),
        ("Background", &mut draft.theme.background),
        ("Text", &mut draft.theme.text_color),
    ] {
        ui.horizontal(|ui| {
            ui.add_sized([90.0, 18.0], egui::Label::new(label));
            if let Some(mut rgb) = parse_hex(value) {
                if ui.color_edit_button_srgb(&mut rgb).changed() {
                    *value = format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]);
                }
            }
            ui.add(egui::TextEdit::singleline(value).desired_width(80.0));
        });
    }
    hint(
        ui,
        "Text that would be unreadable on the background is replaced by black or white.",
    );

    section(ui, "Model access (MCP)");
    let allow = match &saved.mcp.allow {
        None => "every tool".to_string(),
        Some(list) if list.is_empty() => "no tools".to_string(),
        Some(list) => list.join(", "),
    };
    hint(ui, &format!("Allowed: {allow}"));
    if !saved.mcp.deny.is_empty() {
        hint(ui, &format!("Denied: {}", saved.mcp.deny.join(", ")));
    }
    let confirm = if saved.mcp.confirm.is_empty() {
        "nothing".to_string()
    } else {
        saved.mcp.confirm.join(", ")
    };
    hint(ui, &format!("Asks you first: {confirm}"));
    let sites = match &saved.mcp.allow_sites {
        None => "every site".to_string(),
        Some(list) if list.is_empty() => "no sites".to_string(),
        Some(list) => list.join(", "),
    };
    hint(ui, &format!("Sites: {sites}"));
    if !saved.mcp.deny_sites.is_empty() {
        hint(
            ui,
            &format!("Closed sites: {}", saved.mcp.deny_sites.join(", ")),
        );
    }
    hint(
        ui,
        "Change these in the [mcp] section of config.toml; they take effect at the next launch.",
    );

    ui.add_space(18.0);
    let changed = *draft != saved;
    let mut save = false;
    let mut revert = false;
    ui.horizontal(|ui| {
        save = ui.add_enabled(changed, egui::Button::new("Save")).clicked();
        revert = ui
            .add_enabled(changed, egui::Button::new("Revert"))
            .clicked();
        match &state.pages.settings_notice {
            Some(Ok(text)) if !changed => {
                ui.label(egui::RichText::new(text).weak());
            }
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("Not saved: {e}"));
            }
            _ => {}
        }
    });

    if revert {
        state.pages.settings = None;
        state.pages.settings_notice = None;
    } else if save {
        if let Some(new) = state.pages.settings.clone() {
            state.pages.settings_notice =
                Some(state.apply_settings(new).map(|()| "Saved.".to_string()));
        }
    }
}

/// `#rrggbb` as RGB.
fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let hex = s.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?])
}

// ── History ───────────────────────────────────────────────────────────────────

enum HistoryAction {
    Open(String),
    Delete(String),
    AskClear,
    Clear,
    CancelClear,
}

fn history(ui: &mut egui::Ui, state: &mut BrowserState) {
    let Some(store) = state.store.as_ref() else {
        ui.label("History is not available: the profile's database could not be opened.");
        return;
    };
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut state.pages.history_query)
                .hint_text("Search history")
                .desired_width(320.0),
        );
    });
    let query = state.pages.history_query.trim().to_string();
    if state.pages.history.as_ref().map(|(q, _)| q) != Some(&query) {
        let rows = if query.is_empty() {
            store.recent_history(HISTORY_ROWS)
        } else {
            store.search_history(&query, HISTORY_ROWS)
        };
        let rows = state
            .storage
            .check("read history", rows)
            .unwrap_or_default();
        state.pages.history = Some((query.clone(), rows));
    }
    let rows = state
        .pages
        .history
        .as_ref()
        .map(|(_, r)| r.as_slice())
        .unwrap_or_default();

    let mut action = None;
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if state.pages.confirm_clear {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "Delete all history? Bookmarks are kept. This cannot be undone.",
            );
            if ui.button("Delete all").clicked() {
                action = Some(HistoryAction::Clear);
            }
            if ui.button("Cancel").clicked() {
                action = Some(HistoryAction::CancelClear);
            }
        } else if !rows.is_empty() && ui.button("Clear all history…").clicked() {
            action = Some(HistoryAction::AskClear);
        }
    });
    ui.add_space(6.0);

    if rows.is_empty() {
        ui.label(if query.is_empty() {
            "No history yet."
        } else {
            "Nothing in history matches."
        });
    }
    let now = unix_now();
    egui::Grid::new("history_rows")
        .num_columns(3)
        .striped(true)
        .spacing([12.0, 4.0])
        .show(ui, |ui| {
            for entry in rows {
                ui.label(egui::RichText::new(when(now, entry.visited_at)).weak());
                ui.vertical(|ui| {
                    title_column(ui);
                    let title = entry.title.as_deref().filter(|t| !t.is_empty());
                    if ui
                        .link(title.unwrap_or(&entry.url))
                        .on_hover_text(&entry.url)
                        .clicked()
                    {
                        action = Some(HistoryAction::Open(entry.url.clone()));
                    }
                    if title.is_some() {
                        ui.label(egui::RichText::new(&entry.url).small().weak());
                    }
                });
                if ui
                    .small_button("×")
                    .on_hover_text("Remove every visit to this address")
                    .clicked()
                {
                    action = Some(HistoryAction::Delete(entry.url.clone()));
                }
                ui.end_row();
            }
        });

    match action {
        None => {}
        Some(HistoryAction::Open(url)) => state.navigate_push(url),
        Some(HistoryAction::Delete(url)) => {
            if let Some(store) = &state.store {
                state
                    .storage
                    .check("delete history", store.delete_history_url(&url));
            }
            state.pages.history = None;
        }
        Some(HistoryAction::AskClear) => state.pages.confirm_clear = true,
        Some(HistoryAction::CancelClear) => state.pages.confirm_clear = false,
        Some(HistoryAction::Clear) => {
            if let Some(store) = &state.store {
                state.storage.check("clear history", store.clear_history());
            }
            state.pages.confirm_clear = false;
            state.pages.history = None;
        }
    }
}

// ── Bookmarks ─────────────────────────────────────────────────────────────────

enum BookmarkAction {
    Open(String),
    Remove(String),
    StartRename(String, String),
    SaveRename,
    CancelRename,
}

fn bookmarks(ui: &mut egui::Ui, state: &mut BrowserState) {
    if state.store.is_none() {
        ui.label("Bookmarks are not available: the profile's database could not be opened.");
        return;
    }
    ui.add(
        egui::TextEdit::singleline(&mut state.pages.bookmark_filter)
            .hint_text("Filter bookmarks")
            .desired_width(320.0),
    );
    ui.add_space(6.0);
    let filter = state.pages.bookmark_filter.trim().to_lowercase();
    let shown: Vec<ferrox_store::Bookmark> = state
        .bookmarks_cache
        .iter()
        .filter(|b| {
            filter.is_empty()
                || b.url.to_lowercase().contains(&filter)
                || b.title
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(&filter))
        })
        .cloned()
        .collect();
    if shown.is_empty() {
        ui.label(if state.bookmarks_cache.is_empty() {
            "No bookmarks yet. ☆ in the toolbar, or Ctrl+D, bookmarks a page."
        } else {
            "No bookmark matches."
        });
    }

    let mut action = None;
    let now = unix_now();
    egui::Grid::new("bookmark_rows")
        .num_columns(3)
        .striped(true)
        .spacing([12.0, 4.0])
        .show(ui, |ui| {
            for b in &shown {
                let editing = state
                    .pages
                    .bookmark_edit
                    .as_mut()
                    .filter(|(url, _)| *url == b.url);
                ui.vertical(|ui| {
                    title_column(ui);
                    if let Some((_, title)) = editing {
                        let resp = ui.add(
                            egui::TextEdit::singleline(title)
                                .hint_text("no title")
                                .desired_width(360.0),
                        );
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            action = Some(BookmarkAction::SaveRename);
                        }
                    } else {
                        let title = b.title.as_deref().filter(|t| !t.is_empty());
                        if ui
                            .link(title.unwrap_or(&b.url))
                            .on_hover_text(&b.url)
                            .clicked()
                        {
                            action = Some(BookmarkAction::Open(b.url.clone()));
                        }
                    }
                    ui.label(egui::RichText::new(&b.url).small().weak());
                });
                ui.label(egui::RichText::new(when(now, b.created_at)).weak());
                ui.horizontal(|ui| {
                    if state
                        .pages
                        .bookmark_edit
                        .as_ref()
                        .is_some_and(|(u, _)| *u == b.url)
                    {
                        if ui.small_button("Save").clicked() {
                            action = Some(BookmarkAction::SaveRename);
                        }
                        if ui.small_button("Cancel").clicked() {
                            action = Some(BookmarkAction::CancelRename);
                        }
                    } else {
                        if ui.small_button("Rename").clicked() {
                            action = Some(BookmarkAction::StartRename(
                                b.url.clone(),
                                b.title.clone().unwrap_or_default(),
                            ));
                        }
                        if ui
                            .small_button("×")
                            .on_hover_text("Remove bookmark")
                            .clicked()
                        {
                            action = Some(BookmarkAction::Remove(b.url.clone()));
                        }
                    }
                });
                ui.end_row();
            }
        });

    let Some(action) = action else { return };
    match action {
        BookmarkAction::Open(url) => state.navigate_push(url),
        BookmarkAction::StartRename(url, title) => {
            state.pages.bookmark_edit = Some((url, title));
        }
        BookmarkAction::CancelRename => state.pages.bookmark_edit = None,
        BookmarkAction::SaveRename => {
            if let (Some(store), Some((url, title))) =
                (&state.store, state.pages.bookmark_edit.take())
            {
                state
                    .storage
                    .check("rename bookmark", store.set_bookmark_title(&url, &title));
            }
            state.refresh_bookmarks();
        }
        BookmarkAction::Remove(url) => {
            if let Some(store) = &state.store {
                state
                    .storage
                    .check("remove bookmark", store.remove_bookmark(&url));
                // A tab on that page shows its star empty again.
                for tab in &mut state.tabs {
                    if tab.current_url == url {
                        tab.is_bookmarked = false;
                    }
                }
            }
            state.refresh_bookmarks();
        }
    }
}

/// The title-and-address column of a list: wide enough to read, with long
/// titles and addresses cut short rather than wrapped a few letters a line.
fn title_column(ui: &mut egui::Ui) {
    ui.set_width(540.0);
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
}

// ── Time ──────────────────────────────────────────────────────────────────────

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// When something happened, as a person says it: "just now", "5 min ago",
/// "3 h ago", "yesterday", then the date (UTC).
fn when(now: i64, t: i64) -> String {
    let ago = now - t;
    match ago {
        i64::MIN..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", ago / 60),
        3600..=86_399 => format!("{} h ago", ago / 3600),
        86_400..=172_799 => "yesterday".into(),
        _ => {
            let (y, m, d) = civil_date(t.div_euclid(86_400));
            format!("{y:04}-{m:02}-{d:02}")
        }
    }
}

/// Days since 1970-01-01 to a calendar date (Howard Hinnant's algorithm).
fn civil_date(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_the_way_people_say_them() {
        let now = 1_797_285_204; // 2026-12-14
        assert_eq!(when(now, now - 5), "just now");
        assert_eq!(when(now, now - 300), "5 min ago");
        assert_eq!(when(now, now - 3 * 3600), "3 h ago");
        assert_eq!(when(now, now - 30 * 3600), "yesterday");
        assert_eq!(when(now, 0), "1970-01-01");
        assert_eq!(when(now, 951_782_400), "2000-02-29");
        assert_eq!(when(now, now - 3 * 86_400), "2026-12-11");
    }

    #[test]
    fn colours_are_read_from_hex() {
        assert_eq!(parse_hex("#1a73e8"), Some([0x1a, 0x73, 0xe8]));
        assert_eq!(parse_hex(" #FFFFFF "), Some([255, 255, 255]));
        assert_eq!(parse_hex("1a73e8"), None);
        assert_eq!(parse_hex("#12345"), None);
        assert_eq!(parse_hex("#ééé"), None);
    }
}
