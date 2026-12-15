//! The tab strip, its menus, and the favicons it shows.

use super::theme::{icon_button, tab_item, TabView};
use crate::*;

/// Tabs, grouped and ungrouped, the new-tab button and the group-name input.
pub(crate) fn draw_tab_strip(ui: &mut egui::Ui, state: &mut BrowserState) {
    use egui_phosphor::regular as icon;
    let ctx = &ui.ctx().clone();
    let theme = state.theme.clone();
    let Some(panel) = state.layout.panel(Component::Tabs, "tabstrip") else {
        return;
    };
    let frame = egui::Frame::new()
        .fill(theme.bg)
        .inner_margin(egui::Margin::symmetric(6, 0));
    panel.frame(frame).show_inside(ui, |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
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

            // Every tab shown gets the same width: as wide as fits, within
            // reason, after the buttons, the group names and any open menu.
            let side = ui.spacing().interact_size.y + 4.0;
            let shown = state
                .tabs
                .iter()
                .filter(|t| {
                    t.group_id.is_none_or(|g| {
                        !group_snap
                            .iter()
                            .any(|(id, _, _, collapsed)| *id == g && *collapsed)
                    })
                })
                .count()
                .max(1);
            let menu_open = state.strip_menu.is_some() || state.group_input.is_some();
            let reserve = 2.0 * (side + 2.0)
                + 96.0 * group_snap.len() as f32
                + if menu_open { 320.0 } else { 0.0 };
            let tab_w = ((ui.available_width() - reserve) / shown as f32).clamp(72.0, 220.0);
            let tab_size = egui::vec2(tab_w, ui.available_height());

            let draw_tab = |ui: &mut egui::Ui,
                            state: &mut BrowserState,
                            i: usize,
                            group: Option<egui::Color32>| {
                ensure_favicon_texture(ctx, &mut state.tabs[i]);
                let t = &state.tabs[i];
                let view = TabView {
                    title: t.title_short(),
                    favicon: t.favicon_texture.as_ref().map(|tex| tex.id()),
                    loading: t.nav_loading,
                    active: i == state.active_tab,
                    closable: n > 1,
                    group,
                };
                let id = egui::Id::new(("tab", &t.tab_id));
                tab_item(ui, &theme, &view, tab_size, id)
            };

            // Grouped tabs, each group led by its name
            'groups: for (gid, gname, gcolor, gcollapsed) in &group_snap {
                let [r, gc, b] = *gcolor;
                let col = egui::Color32::from_rgb(r, gc, b);
                let caret = if *gcollapsed {
                    icon::CARET_RIGHT
                } else {
                    icon::CARET_DOWN
                };
                let resp = ui
                    .add(egui::Button::new(
                        egui::RichText::new(format!("{caret} {gname}")).color(col),
                    ))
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
                        let clicks = draw_tab(ui, state, i, Some(col));
                        if clicks.activate {
                            activate_idx = Some(i);
                        }
                        if clicks.menu {
                            open_menu = Some(StripMenu::Tab(state.tabs[i].tab_id.clone()));
                        }
                        if clicks.close {
                            close_idx = Some(i);
                            break 'groups;
                        }
                    }
                }
                ui.add_space(6.0);
            }

            // Ungrouped tabs
            if close_idx.is_none() {
                let ungrouped: Vec<usize> = state
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.group_id.is_none())
                    .map(|(i, _)| i)
                    .collect();
                for i in ungrouped {
                    let clicks = draw_tab(ui, state, i, None);
                    if clicks.activate {
                        activate_idx = Some(i);
                    }
                    if clicks.menu {
                        open_menu = Some(StripMenu::Tab(state.tabs[i].tab_id.clone()));
                    }
                    if clicks.close {
                        close_idx = Some(i);
                        break;
                    }
                }
            }

            if icon_button(ui, &theme, icon::PLUS, "New tab", "New tab  (Ctrl+T)", true).clicked() {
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
                        .desired_width(120.0),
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
            } else if icon_button(
                ui,
                &theme,
                icon::STACK,
                "New group",
                "Put this tab in a new group  (Ctrl+Shift+G)",
                true,
            )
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
