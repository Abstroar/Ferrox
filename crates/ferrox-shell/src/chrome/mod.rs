//! The browser chrome around the page view, drawn by egui: one module per
//! part, placed by a [`Layout`] (`layout.rs`) that also decides where the page
//! view goes, and [`draw_chrome`] drawing them in the order egui needs.

mod bars;
mod layout;
#[cfg(test)]
mod menu_tests;
#[cfg(test)]
mod page_tests;
mod sidebar;
#[cfg(test)]
mod sidebar_tests;
#[cfg(test)]
mod snapshot;
mod tabs;
#[cfg(test)]
mod tests;
mod theme;
mod toolbar;

use crate::*;
use bars::*;
pub(crate) use layout::{Component, Layout, Slot};
use sidebar::*;
use tabs::*;
pub(crate) use theme::{fonts, Theme};
use toolbar::*;

// ── Layout ────────────────────────────────────────────────────────────────────

/// The browser chrome around the page view: each component the layout places
/// and that is showing, slot by slot in the order egui must lay them out, then
/// the overlays, then the browser's own page if the tab shows one.
pub(crate) fn draw_chrome(ui: &mut egui::Ui, state: &mut BrowserState) {
    let ctx = &ui.ctx().clone();
    // The look and the layout follow the profile, so a setting changed while
    // the browser runs shows at once; a layout change moves the pages too.
    state.theme = Theme::from_config(&state.profile.theme);
    ctx.set_global_style(state.theme.style(&ctx.global_style()));
    // A tab the model used stays marked for a moment; nothing else would
    // repaint to take the mark off once it is due to go.
    let latest = state.tabs.iter().filter_map(|t| t.model_at).max();
    if let Some(left) = latest.and_then(|at| MODEL_MARK_FOR.checked_sub(at.elapsed())) {
        ctx.request_repaint_after(left + std::time::Duration::from_millis(50));
    }
    let layout = Layout::from_ui(&state.profile.ui);
    if layout != state.layout {
        state.layout = layout;
        state.resize_webviews();
    }
    // Bars come and go — a notice in the status bar, the find bar — and the
    // pages move with them, whatever opened or closed them.
    let page = state.page_bounds(state.active_tab);
    if state.page_shown != Some(page) {
        state.page_shown = Some(page);
        state.resize_webviews();
    }

    let mut addr_has_focus = false;
    for slot in Slot::DRAW_ORDER {
        for c in state.layout.slot(slot).to_vec() {
            if !state.showing(state.active_tab, c) {
                continue;
            }
            match c {
                Component::Toolbar => addr_has_focus = draw_toolbar(ui, state),
                // A strip across the top or bottom, a list down a side.
                Component::Tabs if matches!(slot, Slot::Left | Slot::Right) => {
                    draw_tab_list(ui, state)
                }
                Component::Tabs => draw_tab_strip(ui, state),
                Component::Sidebar => draw_sidebar(ui, state),
                Component::Approval => draw_approval_bar(ui, state),
                Component::Shelf => draw_download_shelf(ui, state),
                Component::Status => draw_status_bar(ui, state),
                Component::Find => draw_find_bar(ui, state),
                Component::Permission => draw_permission_bar(ui, state),
            }
        }
    }

    if addr_has_focus {
        draw_address_suggestions(ctx, state);
    }
    // Last: the central panel takes what the other panels leave.
    if let Some(page) = state.tab().internal {
        egui::CentralPanel::default().show_inside(ui, |ui| pages::draw(ui, state, page));
    }
}
