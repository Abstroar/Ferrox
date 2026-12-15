//! The tab strip, its menus, and the favicons it shows.

use crate::*;

/// Tabs, grouped and ungrouped, the new-tab button and the group-name input.
pub(crate) fn draw_tab_strip(ui: &mut egui::Ui, state: &mut BrowserState) {
    let ctx = &ui.ctx().clone();
    let Some(panel) = state.layout.panel(Component::Tabs, "tabstrip") else {
        return;
    };
    panel.show_inside(ui, |ui| {
        ui.horizontal(|ui| {
            let mut activate_idx: Option<usize> = None;
            let mut close_idx: Option<usize> = None;
            let mut toggle_group: Option<usize> = None;
            let mut open_menu: Option<StripMenu> = None;

            let group_snap: Vec<(usize, String, [u8; 3], bool)> = state
                .groups
                .iter()
                .map(|g| (g.id, g.name.clone(), g.color, g.collapsed))
                .collect();
            let n = state.tabs.len();

            // Grouped tabs
            for (gid, gname, gcolor, gcollapsed) in &group_snap {
                let [r, gc, b] = *gcolor;
                let col = egui::Color32::from_rgb(r, gc, b);
                let arrow = if *gcollapsed { "⏵" } else { "⏷" };
                let lbl = egui::RichText::new(format!("{arrow} {gname}"))
                    .color(col)
                    .small();
                let resp = ui
                    .small_button(lbl)
                    .on_hover_text("Click to collapse or expand; right-click for more");
                if resp.clicked() {
                    toggle_group = Some(*gid);
                }
                if resp.secondary_clicked() {
                    open_menu = Some(StripMenu::Group(*gid));
                }
                if !gcollapsed {
                    let indices: Vec<usize> = state
                        .tabs
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| t.group_id == Some(*gid))
                        .map(|(i, _)| i)
                        .collect();
                    for i in indices {
                        ensure_favicon_texture(ctx, &mut state.tabs[i]);
                        if let Some(tex) = &state.tabs[i].favicon_texture {
                            ui.image((tex.id(), egui::vec2(14.0, 14.0)));
                        }
                        let title = state.tabs[i]
                            .title_short()
                            .chars()
                            .take(16)
                            .collect::<String>();
                        let label = if state.tabs[i].nav_loading {
                            format!("⏳ {title}")
                        } else {
                            title
                        };
                        let resp = ui.selectable_label(i == state.active_tab, &label);
                        if resp.clicked() {
                            activate_idx = Some(i);
                        }
                        if resp.secondary_clicked() {
                            open_menu = Some(StripMenu::Tab(state.tabs[i].tab_id.clone()));
                        }
                        if n > 1 && ui.small_button("⊗").clicked() {
                            close_idx = Some(i);
                            break;
                        }
                    }
                }
                ui.separator();
            }

            // Ungrouped tabs
            let ungrouped: Vec<usize> = state
                .tabs
                .iter()
                .enumerate()
                .filter(|(_, t)| t.group_id.is_none())
                .map(|(i, _)| i)
                .collect();
            for i in ungrouped {
                ensure_favicon_texture(ctx, &mut state.tabs[i]);
                if let Some(tex) = &state.tabs[i].favicon_texture {
                    ui.image((tex.id(), egui::vec2(14.0, 14.0)));
                }
                let title = state.tabs[i]
                    .title_short()
                    .chars()
                    .take(20)
                    .collect::<String>();
                let label = if state.tabs[i].nav_loading {
                    format!("⏳ {title}")
                } else {
                    title
                };
                let resp = ui
                    .selectable_label(i == state.active_tab, &label)
                    .on_hover_text("Right-click to move to a group");
                if resp.clicked() {
                    activate_idx = Some(i);
                }
                if resp.secondary_clicked() {
                    open_menu = Some(StripMenu::Tab(state.tabs[i].tab_id.clone()));
                }
                if n > 1 && ui.small_button("⊗").clicked() {
                    close_idx = Some(i);
                    break;
                }
            }

            if ui.small_button("+").clicked() {
                state.new_tab(None);
            }

            if let Some(menu) = state.strip_menu.clone() {
                ui.separator();
                draw_strip_menu(ui, state, menu);
            }

            // Inline group-name input. Escape cancels it, but that is handled
            // once for the whole window in `run` — see `handle_escape`.
            if let Some(ref mut name) = state.group_input {
                let resp = ui.add(
                    egui::TextEdit::singleline(name)
                        .hint_text("Group name…")
                        .desired_width(100.0),
                );
                resp.request_focus();
                let enter = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                if enter {
                    let n = name.trim().to_string();
                    if !n.is_empty() {
                        let gid = state.create_group(&n);
                        let target = state
                            .group_input_tab
                            .take()
                            .and_then(|id| state.tab_index(&id))
                            .unwrap_or(state.active_tab);
                        state.assign_tab_to_group(target, Some(gid));
                    }
                    state.group_input = None;
                    state.group_input_tab = None;
                }
            } else if ui
                .small_button("⊞")
                .on_hover_text("Add current tab to a new group  (Ctrl+Shift+G)")
                .clicked()
            {
                state.group_input = Some(String::new());
            }

            // Apply deferred mutations (avoids mid-render borrow conflicts)
            if let Some(i) = activate_idx {
                state.switch_tab(i);
            }
            if let Some(id) = toggle_group {
                if let Some(g) = state.groups.iter_mut().find(|g| g.id == id) {
                    g.collapsed = !g.collapsed;
                }
            }
            if let Some(i) = close_idx {
                state.close_tab_at(i);
            }
            if let Some(menu) = open_menu {
                state.group_input = None;
                state.strip_menu = Some(menu);
            }
        });
    });
}

/// The inline menu a right-click opened, at the end of the strip.
pub(crate) fn draw_strip_menu(ui: &mut egui::Ui, state: &mut BrowserState, menu: StripMenu) {
    let mut done = false;
    match menu {
        StripMenu::Tab(tab_id) => {
            let Some(idx) = state.tab_index(&tab_id) else {
                state.strip_menu = None;
                return;
            };
            let current = state.tabs[idx].group_id;
            let title: String = state.tabs[idx].title_short().chars().take(16).collect();
            ui.label(egui::RichText::new(format!("Move “{title}” to:")).small());
            let groups: Vec<(usize, String, [u8; 3])> = state
                .groups
                .iter()
                .filter(|g| Some(g.id) != current)
                .map(|g| (g.id, g.name.clone(), g.color))
                .collect();
            for (gid, name, [r, g, b]) in groups {
                let label = egui::RichText::new(name)
                    .color(egui::Color32::from_rgb(r, g, b))
                    .small();
                if ui.small_button(label).clicked() {
                    state.assign_tab_to_group(idx, Some(gid));
                    done = true;
                }
            }
            if ui.small_button("New group…").clicked() {
                state.group_input = Some(String::new());
                state.group_input_tab = Some(tab_id.clone());
                done = true;
            }
            if current.is_some() && ui.small_button("No group").clicked() {
                state.assign_tab_to_group(idx, None);
                done = true;
            }
        }
        StripMenu::Group(gid) => {
            let Some(name) = state
                .groups
                .iter()
                .find(|g| g.id == gid)
                .map(|g| g.name.clone())
            else {
                state.strip_menu = None;
                return;
            };
            ui.label(egui::RichText::new(format!("“{name}”:")).small());
            if ui
                .small_button("Ungroup")
                .on_hover_text("Keep the tabs, remove the group")
                .clicked()
            {
                state.ungroup(gid);
                done = true;
            }
            if ui.small_button("Close tabs").clicked() {
                state.close_group(gid);
                done = true;
            }
        }
    }
    if ui.small_button("Cancel").clicked() || done {
        state.strip_menu = None;
    }
}

/// Upload the tab's decoded favicon pixels to a GPU texture, if not done already.
pub(crate) fn ensure_favicon_texture(ctx: &egui::Context, tab: &mut TabState) {
    if tab.favicon_texture.is_some() {
        return;
    }
    let Some((rgba, w, h)) = &tab.favicon_pixels else {
        return;
    };
    let image = egui::ColorImage::from_rgba_unmultiplied([*w as usize, *h as usize], rgba);
    let tex = ctx.load_texture(
        format!("favicon-{}", tab.tab_id),
        image,
        egui::TextureOptions::default(),
    );
    tab.favicon_texture = Some(tex);
}
