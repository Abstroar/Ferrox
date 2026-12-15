//! The tab strip, its menus, and the favicons it shows.

use super::theme::{icon_button, row_button, tab_item, TabClicks, TabView};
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
                    in_list: false,
                    model: t.model_working(),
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
                // Named without the caret, which is an icon font character.
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        format!("Group {gname}"),
                    )
                });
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
            if state.group_input.is_some() {
                group_name_input(ui, state, 120.0);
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
            apply_tab_actions(state, activate_idx, toggle_group, close_idx, open_menu);
        });
    });
}

/// The tabs as a list down the side: a New tab row, then each group's name
/// and its tabs, then the tabs in no group, scrolling when they do not fit;
/// at the bottom, a right-click's menu, the group-name input, or New group.
pub(crate) fn draw_tab_list(ui: &mut egui::Ui, state: &mut BrowserState) {
    use egui_phosphor::regular as icon;
    let theme = state.theme.clone();
    let ctx = &ui.ctx().clone();
    let Some(panel) = state.layout.panel(Component::Tabs, "tablist") else {
        return;
    };
    let frame = egui::Frame::new()
        .fill(theme.bg)
        .inner_margin(egui::Margin::symmetric(6, 8));
    panel.frame(frame).show_inside(ui, |ui| {
        let mut activate_idx: Option<usize> = None;
        let mut close_idx: Option<usize> = None;
        let mut toggle_group: Option<usize> = None;
        let mut open_menu: Option<StripMenu> = None;
        let row = egui::vec2(ui.available_width(), (theme.font_size + 19.0).round());

        // The footer first, so the list can take what is left above it.
        egui::Panel::bottom("tablist-footer")
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(0, 4)))
            .show_separator_line(false)
            .resizable(false)
            .show_inside(ui, |ui| {
                if let Some(menu) = state.strip_menu.clone() {
                    ui.vertical(|ui| draw_strip_menu(ui, state, menu));
                } else if state.group_input.is_some() {
                    group_name_input(ui, state, ui.available_width());
                } else if row_button(ui, &theme, icon::STACK, "New group", row)
                    .on_hover_text("Put this tab in a new group  (Ctrl+Shift+G)")
                    .clicked()
                {
                    state.group_input = Some(String::new());
                }
            });

        if row_button(ui, &theme, icon::PLUS, "New tab", row)
            .on_hover_text("New tab  (Ctrl+T)")
            .clicked()
        {
            state.new_tab(None);
        }
        ui.add_space(4.0);

        let n = state.tabs.len();
        let group_snap: Vec<(usize, String, [u8; 3], bool)> = state
            .groups
            .iter()
            .map(|g| (g.id, g.name.clone(), g.color, g.collapsed))
            .collect();
        let mut clicked: Vec<(usize, TabClicks)> = Vec::new();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut draw = |ui: &mut egui::Ui,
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
                        in_list: true,
                        model: t.model_working(),
                    };
                    let id = egui::Id::new(("tab", &t.tab_id));
                    clicked.push((i, tab_item(ui, &theme, &view, row, id)));
                };

                for (gid, gname, [r, g, b], collapsed) in &group_snap {
                    let col = egui::Color32::from_rgb(*r, *g, *b);
                    let caret = if *collapsed {
                        icon::CARET_RIGHT
                    } else {
                        icon::CARET_DOWN
                    };
                    let header = egui::RichText::new(format!("{caret}  {gname}"))
                        .color(col)
                        .strong();
                    let resp = ui
                        .add_sized(row, egui::Button::new(header))
                        .on_hover_text("Click to collapse or expand; right-click for more");
                    // Named without the caret, which is an icon font character.
                    resp.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::WidgetType::Button,
                            true,
                            format!("Group {gname}"),
                        )
                    });
                    if resp.clicked() {
                        toggle_group = Some(*gid);
                    }
                    if resp.secondary_clicked() {
                        open_menu = Some(StripMenu::Group(*gid));
                    }
                    if !collapsed {
                        let indices: Vec<usize> = state
                            .tabs
                            .iter()
                            .enumerate()
                            .filter(|(_, t)| t.group_id == Some(*gid))
                            .map(|(i, _)| i)
                            .collect();
                        for i in indices {
                            draw(ui, state, i, Some(col));
                        }
                    }
                    ui.add_space(6.0);
                }
                let ungrouped: Vec<usize> = state
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.group_id.is_none())
                    .map(|(i, _)| i)
                    .collect();
                for i in ungrouped {
                    draw(ui, state, i, None);
                }
            });

        for (i, clicks) in clicked {
            if clicks.activate {
                activate_idx = Some(i);
            }
            if clicks.menu {
                open_menu = Some(StripMenu::Tab(state.tabs[i].tab_id.clone()));
            }
            if clicks.close {
                close_idx = Some(i);
            }
        }
        apply_tab_actions(state, activate_idx, toggle_group, close_idx, open_menu);
    });
}

/// What a frame's clicks on the tabs asked for, applied once drawing is done,
/// so nothing is changed while a tab is borrowed.
fn apply_tab_actions(
    state: &mut BrowserState,
    activate: Option<usize>,
    toggle_group: Option<usize>,
    close: Option<usize>,
    menu: Option<StripMenu>,
) {
    if let Some(i) = activate {
        state.switch_tab(i);
    }
    if let Some(id) = toggle_group {
        if let Some(g) = state.groups.iter_mut().find(|g| g.id == id) {
            g.collapsed = !g.collapsed;
        }
    }
    if let Some(i) = close {
        state.close_tab_at(i);
    }
    if let Some(menu) = menu {
        state.group_input = None;
        state.strip_menu = Some(menu);
    }
}

/// The input that names a new group, focused; Enter makes the group and moves
/// the tab it was opened for (or the active tab) into it.
fn group_name_input(ui: &mut egui::Ui, state: &mut BrowserState, width: f32) {
    let ctx = ui.ctx().clone();
    let Some(name) = state.group_input.as_mut() else {
        return;
    };
    let resp = ui.add(
        egui::TextEdit::singleline(name)
            .hint_text("Group name…")
            .desired_width(width),
    );
    // Decided before asking for focus again, which would undo the focus
    // Enter just gave up.
    let enter = submitted(&resp, &ctx);
    resp.request_focus();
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
}

/// Whether Enter was pressed in a text field this frame: a single-line field
/// gives up focus on Enter. Ask before any `request_focus` on the field, which
/// takes the focus back and hides that it was given up.
fn submitted(resp: &egui::Response, ctx: &egui::Context) -> bool {
    resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter))
}

/// The inline menu a right-click opened, at the end of the strip or the
/// bottom of the list.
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

#[cfg(test)]
mod tests {
    use super::submitted;

    /// Type "Work" then press Enter in a field that may ask for focus every
    /// frame; returns whether each frame counted as submitted.
    fn type_and_enter(refocus: bool, window_focused: bool) -> Vec<bool> {
        let ctx = egui::Context::default();
        let id = egui::Id::new("field");
        ctx.memory_mut(|m| m.request_focus(id));
        let mut text = String::new();
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        let frames = vec![
            vec![],
            vec![egui::Event::Text("Work".into())],
            vec![enter],
            vec![],
        ];
        frames
            .into_iter()
            .map(|events| {
                let mut hit = false;
                let input = egui::RawInput {
                    events,
                    focused: window_focused,
                    ..Default::default()
                };
                let _ = ctx.run_ui(input, |ui| {
                    let resp = ui.add(egui::TextEdit::singleline(&mut text).id(id));
                    hit = submitted(&resp, ui.ctx());
                    if refocus {
                        resp.request_focus();
                    }
                });
                hit
            })
            .collect()
    }

    /// Also with the window unfocused, as when the development tools type
    /// into it: egui's `Response::has_focus` is false then.
    #[test]
    fn enter_submits_a_field_once_whether_or_not_it_keeps_asking_for_focus() {
        for window_focused in [true, false] {
            assert_eq!(
                type_and_enter(false, window_focused),
                [false, false, true, false]
            );
            assert_eq!(
                type_and_enter(true, window_focused),
                [false, false, true, false]
            );
        }
    }
}
