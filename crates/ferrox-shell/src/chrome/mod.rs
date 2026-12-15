//! The browser chrome around the page view, drawn by egui: one module per
//! part, placed by a [`Layout`] (`layout.rs`) that also decides where the page
//! view goes, and [`draw_chrome`] drawing them in the order egui needs.

mod bars;
mod layout;
mod sidebar;
mod tabs;
mod toolbar;

use crate::*;
use bars::*;
pub(crate) use layout::{Component, Layout, Slot};
use sidebar::*;
use tabs::*;
use toolbar::*;

// ── Theme ─────────────────────────────────────────────────────────────────────

/// Minimum luminance gap between `theme.text_color` and `theme.background`
/// before the configured text colour is used at all.
pub(crate) const MIN_TEXT_CONTRAST: f32 = 64.0;

/// Perceptual luminance of an `[r, g, b]` triple, 0–255.
pub(crate) fn luminance(rgb: [u8; 3]) -> f32 {
    0.299 * rgb[0] as f32 + 0.587 * rgb[1] as f32 + 0.114 * rgb[2] as f32
}

pub(crate) fn build_visuals(theme: &ferrox_config::ThemeConfig) -> egui::Visuals {
    let bg = theme.background_rgb();
    let pri = theme.primary_rgb();
    let txt = theme.text_rgb();
    let lum = luminance(bg);
    let mut vis = if lum > 128.0 {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    let bg_c = egui::Color32::from_rgb(bg[0], bg[1], bg[2]);
    let pri_c = egui::Color32::from_rgb(pri[0], pri[1], pri[2]);
    vis.panel_fill = bg_c;
    vis.window_fill = bg_c;
    vis.selection.bg_fill = pri_c.linear_multiply(0.5);
    vis.widgets.active.bg_fill = pri_c;
    vis.widgets.hovered.bg_fill = pri_c.linear_multiply(0.7);

    // Apply `text_color` only when it is legible on this background. Someone
    // who darkens `background` and leaves `text_color` at its near-black
    // default would otherwise get an unreadable chrome with no way to fix it
    // from inside the app; egui's own light/dark text is the safe fallback.
    if (luminance(txt) - lum).abs() >= MIN_TEXT_CONTRAST {
        vis.override_text_color = Some(egui::Color32::from_rgb(txt[0], txt[1], txt[2]));
    }
    vis
}

// ── Layout ────────────────────────────────────────────────────────────────────

/// The browser chrome around the page view: each component the layout places
/// and that is showing, slot by slot in the order egui must lay them out, then
/// the overlays, then the browser's own page if the tab shows one.
pub(crate) fn draw_chrome(ui: &mut egui::Ui, state: &mut BrowserState) {
    let ctx = &ui.ctx().clone();
    ctx.set_visuals(build_visuals(&state.profile.theme));

    let mut addr_has_focus = false;
    for slot in Slot::DRAW_ORDER {
        for c in state.layout.slot(slot).to_vec() {
            if !state.showing(state.active_tab, c) {
                continue;
            }
            match c {
                Component::Toolbar => addr_has_focus = draw_toolbar(ui, state),
                Component::Tabs => draw_tab_strip(ui, state),
                Component::Sidebar => draw_sidebar(ui, state),
                Component::Approval => draw_approval_bar(ui, state),
                Component::Shelf => draw_download_shelf(ui, state),
                Component::Status => draw_status_bar(ui, state),
            }
        }
    }

    if addr_has_focus {
        draw_address_suggestions(ctx, state);
    }
    if state.tab().find_bar_open {
        draw_find_bar(ctx, state);
    }
    // Last: the central panel takes what the other panels leave.
    if let Some(page) = state.tab().internal {
        egui::CentralPanel::default().show_inside(ui, |ui| pages::draw(ui, state, page));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme(primary: &str, background: &str, text: &str) -> ferrox_config::ThemeConfig {
        ferrox_config::ThemeConfig {
            primary_color: primary.into(),
            background: background.into(),
            text_color: text.into(),
        }
    }

    #[test]
    fn build_visuals_picks_light_or_dark_from_background_luminance() {
        assert!(!build_visuals(&theme("#1a73e8", "#f1f3f4", "#202124")).dark_mode);
        assert!(build_visuals(&theme("#1a73e8", "#202124", "#f1f3f4")).dark_mode);
    }

    #[test]
    fn build_visuals_applies_the_configured_colours() {
        let vis = build_visuals(&theme("#ff0000", "#00ff00", "#0000ff"));
        assert_eq!(vis.panel_fill, egui::Color32::from_rgb(0, 255, 0));
        assert_eq!(vis.window_fill, egui::Color32::from_rgb(0, 255, 0));
        assert_eq!(
            vis.widgets.active.bg_fill,
            egui::Color32::from_rgb(255, 0, 0)
        );
    }

    #[test]
    fn build_visuals_uses_text_colour_when_it_is_readable() {
        let vis = build_visuals(&theme("#1a73e8", "#f1f3f4", "#202124"));
        assert_eq!(
            vis.override_text_color,
            Some(egui::Color32::from_rgb(0x20, 0x21, 0x24))
        );
    }

    #[test]
    fn build_visuals_ignores_text_colour_that_would_be_invisible() {
        // Dark background left with the default near-black text: egui's own
        // dark-mode text wins instead of rendering black on black.
        let vis = build_visuals(&theme("#1a73e8", "#202124", "#202124"));
        assert_eq!(vis.override_text_color, None);
        assert!(vis.dark_mode);
    }

    #[test]
    fn build_visuals_falls_back_on_unparseable_colours() {
        let vis = build_visuals(&theme("nonsense", "nonsense", "nonsense"));
        assert_eq!(vis.panel_fill, egui::Color32::from_rgb(0xf1, 0xf3, 0xf4));
        assert_eq!(
            vis.widgets.active.bg_fill,
            egui::Color32::from_rgb(0x1a, 0x73, 0xe8)
        );
    }
}
