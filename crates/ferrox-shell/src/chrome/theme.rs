//! The chrome's look, from the profile's `[theme]`: a handful of colours
//! derived from three, the rounding, the text size and the font, applied to
//! egui's style once a frame. And the widgets every panel shares, drawn from
//! it: the icon button and the tab.
//!
//! Only three colours are configured (background, text, accent). Everything
//! else is mixed from them, so any background a user picks gets a matching
//! raised surface, border and hover shade, in light or dark.

use egui::{Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle};
use ferrox_config::ThemeConfig;

/// Minimum luminance gap between `theme.text_color` and `theme.background`
/// before the configured text colour is used at all.
pub(crate) const MIN_TEXT_CONTRAST: f32 = 64.0;

/// Size of an icon glyph, in points.
pub(crate) const ICON_SIZE: f32 = 16.0;

/// Perceptual luminance of an `[r, g, b]` triple, 0–255.
pub(crate) fn luminance(rgb: [u8; 3]) -> f32 {
    0.299 * rgb[0] as f32 + 0.587 * rgb[1] as f32 + 0.114 * rgb[2] as f32
}

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

/// `a` moved `t` of the way to `b` (0 is `a`, 1 is `b`).
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

/// The chrome's colours and measures for one frame.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Theme {
    pub dark: bool,
    /// Behind the tab strip and the bars.
    pub bg: Color32,
    /// Raised above `bg`: the toolbar, the active tab, text fields.
    pub surface: Color32,
    /// Lines between panels, and around fields.
    pub border: Color32,
    pub text: Color32,
    /// Secondary text: the status bar, hints, a disabled button.
    pub weak: Color32,
    pub accent: Color32,
    /// Under a widget the pointer is over.
    pub hover: Color32,
    /// Under a widget being pressed.
    pub pressed: Color32,
    /// Whether `text` came from the profile (it is readable) or from the
    /// light/dark default.
    pub text_from_profile: bool,
    pub radius: u8,
    pub font_size: f32,
}

impl Theme {
    pub(crate) fn from_config(cfg: &ThemeConfig) -> Self {
        let bg_rgb = cfg.background_rgb();
        let dark = luminance(bg_rgb) <= 128.0;
        let bg = rgb(bg_rgb);
        let (white, black) = (Color32::WHITE, Color32::BLACK);

        // Apply `text_color` only when it is legible on this background.
        // Someone who darkens `background` and leaves `text_color` at its
        // near-black default would otherwise get an unreadable chrome with no
        // way to fix it from inside the app.
        let txt = cfg.text_rgb();
        let text_from_profile = (luminance(txt) - luminance(bg_rgb)).abs() >= MIN_TEXT_CONTRAST;
        let text = if text_from_profile {
            rgb(txt)
        } else if dark {
            Color32::from_rgb(0xe8, 0xea, 0xed)
        } else {
            Color32::from_rgb(0x20, 0x21, 0x24)
        };

        Self {
            dark,
            bg,
            surface: if dark {
                mix(bg, white, 0.07)
            } else {
                mix(bg, white, 0.75)
            },
            border: mix(
                bg,
                if dark { white } else { black },
                if dark { 0.14 } else { 0.12 },
            ),
            text,
            weak: mix(text, bg, 0.42),
            accent: rgb(cfg.primary_rgb()),
            hover: mix(bg, text, if dark { 0.12 } else { 0.07 }),
            pressed: mix(bg, text, if dark { 0.20 } else { 0.13 }),
            text_from_profile,
            radius: cfg.radius.min(16),
            font_size: f32::from(cfg.font_size.clamp(9, 24)),
        }
    }

    /// egui's whole style for this theme.
    pub(crate) fn style(&self, base: &egui::Style) -> egui::Style {
        let mut style = base.clone();
        style.visuals = self.visuals();

        let s = &mut style.spacing;
        s.item_spacing = egui::vec2(6.0, 6.0);
        s.button_padding = egui::vec2(8.0, 4.0);
        s.interact_size.y = (self.font_size + 11.0).round();
        s.menu_margin = egui::Margin::same(6);

        let f = self.font_size;
        style.text_styles = [
            (
                TextStyle::Small,
                FontId::new(f - 2.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(f, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(f, FontFamily::Proportional)),
            (
                TextStyle::Heading,
                FontId::new(f + 6.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(f - 1.0, FontFamily::Monospace),
            ),
        ]
        .into();
        style
    }

    pub(crate) fn visuals(&self) -> egui::Visuals {
        let mut v = if self.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        let r = CornerRadius::same(self.radius);
        v.panel_fill = self.bg;
        v.window_fill = self.surface;
        v.extreme_bg_color = self.surface;
        v.faint_bg_color = self.hover;
        v.window_stroke = Stroke::new(1.0, self.border);
        v.window_corner_radius = CornerRadius::same(self.radius.saturating_add(2));
        v.menu_corner_radius = r;
        v.hyperlink_color = self.accent;
        v.selection.bg_fill = self
            .accent
            .linear_multiply(if self.dark { 0.45 } else { 0.25 });
        v.selection.stroke = Stroke::new(1.5, self.accent);
        if self.text_from_profile {
            v.override_text_color = Some(self.text);
        }

        let w = &mut v.widgets;
        // Labels and separators.
        w.noninteractive.bg_fill = self.bg;
        w.noninteractive.weak_bg_fill = self.bg;
        w.noninteractive.bg_stroke = Stroke::new(1.0, self.border);
        w.noninteractive.fg_stroke = Stroke::new(1.0, self.text);
        w.noninteractive.corner_radius = r;
        // Buttons at rest are flat; text fields sit on the surface.
        w.inactive.weak_bg_fill = Color32::TRANSPARENT;
        w.inactive.bg_fill = self.surface;
        w.inactive.bg_stroke = Stroke::new(1.0, self.border);
        w.inactive.fg_stroke = Stroke::new(1.0, self.text);
        w.inactive.corner_radius = r;
        w.hovered.weak_bg_fill = self.hover;
        w.hovered.bg_fill = self.hover;
        w.hovered.bg_stroke = Stroke::new(1.0, self.border);
        w.hovered.fg_stroke = Stroke::new(1.5, self.text);
        w.hovered.corner_radius = r;
        w.hovered.expansion = 0.0;
        w.active.weak_bg_fill = self.pressed;
        w.active.bg_fill = self.pressed;
        w.active.bg_stroke = Stroke::new(1.0, self.accent);
        w.active.fg_stroke = Stroke::new(1.5, self.text);
        w.active.corner_radius = r;
        w.active.expansion = 0.0;
        w.open = w.hovered;
        v
    }
}

// ── Fonts ─────────────────────────────────────────────────────────────────────

/// The chrome's fonts: the platform's UI font first when `font` is `"system"`
/// and there is one, egui's own after it for anything it lacks, and the
/// Phosphor icons last, so an icon can sit in any label.
pub(crate) fn fonts(cfg: &ThemeConfig) -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    if cfg.font != "builtin" {
        if let Some(bytes) = system_ui_font() {
            fonts
                .font_data
                .insert("system-ui".into(), egui::FontData::from_owned(bytes).into());
            if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
                family.insert(0, "system-ui".into());
            }
        }
    }
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    fonts
}

/// The platform's UI font, read from where the system keeps it. Not bundled:
/// it is the user's own, and costs nothing to ship.
fn system_ui_font() -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        let dir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
        let path = std::path::Path::new(&dir).join("Fonts").join("segoeui.ttf");
        match std::fs::read(&path) {
            Ok(bytes) => return Some(bytes),
            Err(e) => tracing::debug!("no system UI font at {}: {e}", path.display()),
        }
    }
    None
}

// ── Shared widgets ────────────────────────────────────────────────────────────

/// A flat, square button showing one icon: shaded on hover and press, dimmed
/// when disabled. `name` is what it is called to screen readers and the
/// development tools; `tip` shows on hover.
pub(crate) fn icon_button(
    ui: &mut egui::Ui,
    theme: &Theme,
    icon: &str,
    name: &str,
    tip: &str,
    enabled: bool,
) -> egui::Response {
    icon_toggle(ui, theme, icon, name, tip, enabled, false)
}

/// [`icon_button`] that can show as on: an accent-coloured icon on a shaded
/// square, for a panel that is open or a page that is bookmarked.
pub(crate) fn icon_toggle(
    ui: &mut egui::Ui,
    theme: &Theme,
    icon: &str,
    name: &str,
    tip: &str,
    enabled: bool,
    on: bool,
) -> egui::Response {
    let side = ui.spacing().interact_size.y + 4.0;
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(side, side), sense);
    let label = name.to_string();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, &label));
    if ui.is_rect_visible(rect) {
        let fill = if !enabled {
            None
        } else if resp.is_pointer_button_down_on() {
            Some(theme.pressed)
        } else if resp.hovered() || on {
            Some(theme.hover)
        } else {
            None
        };
        if let Some(fill) = fill {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(theme.radius), fill);
        }
        let color = if !enabled {
            theme.weak.linear_multiply(0.6)
        } else if on {
            theme.accent
        } else {
            theme.text
        };
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            icon,
            FontId::proportional(ICON_SIZE),
            color,
        );
    }
    if tip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tip)
    }
}

/// A flat, full-width row with an icon and a label in `color`, like a list's
/// "New tab" or a group's name: shaded on hover and press.
pub(crate) fn row_button(
    ui: &mut egui::Ui,
    theme: &Theme,
    icon: &str,
    label: &str,
    color: Color32,
    size: egui::Vec2,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let name = label.to_string();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &name));
    if ui.is_rect_visible(rect) {
        let inner = rect.shrink2(egui::vec2(2.0, 1.0));
        if resp.is_pointer_button_down_on() {
            ui.painter()
                .rect_filled(inner, CornerRadius::same(theme.radius), theme.pressed);
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(inner, CornerRadius::same(theme.radius), theme.hover);
        }
        let x = inner.left() + 10.0;
        ui.painter().text(
            egui::pos2(x + 8.0, inner.center().y),
            egui::Align2::CENTER_CENTER,
            icon,
            FontId::proportional(ICON_SIZE - 2.0),
            color,
        );
        ui.painter().text(
            egui::pos2(x + 24.0, inner.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::proportional(theme.font_size),
            color,
        );
    }
    resp
}

/// A segmented control: `labels` side by side in one rounded track, the one
/// at `selected` raised. Returns the one clicked, if another was.
pub(crate) fn segmented(
    ui: &mut egui::Ui,
    theme: &Theme,
    labels: &[&str],
    selected: usize,
) -> Option<usize> {
    let height = (theme.font_size + 15.0).round();
    let (track, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    let radius = CornerRadius::same(theme.radius.saturating_add(2));
    ui.painter().rect_filled(track, radius, theme.hover);
    let each = track.width() / labels.len().max(1) as f32;
    let mut clicked = None;
    for (i, label) in labels.iter().enumerate() {
        let rect = egui::Rect::from_min_size(
            track.min + egui::vec2(each * i as f32, 0.0),
            egui::vec2(each, height),
        )
        .shrink(2.0);
        let id = ui.id().with(("segment", i));
        let resp = ui.interact(rect, id, egui::Sense::click());
        let name = label.to_string();
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Button, true, i == selected, &name)
        });
        let on = i == selected;
        if on {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(theme.radius), theme.surface);
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(theme.radius),
                Stroke::new(1.0, theme.border),
                egui::StrokeKind::Inside,
            );
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(theme.radius), theme.pressed);
        }
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            *label,
            FontId::proportional(theme.font_size),
            if on { theme.text } else { theme.weak },
        );
        if resp.clicked() && !on {
            clicked = Some(i);
        }
    }
    clicked
}

/// What a tab shows.
pub(crate) struct TabView<'a> {
    pub title: &'a str,
    pub favicon: Option<egui::TextureId>,
    pub loading: bool,
    pub active: bool,
    /// Whether it has a close button: not when it is the last tab.
    pub closable: bool,
    /// A group's colour, shown as a stripe: under a tab in a strip, beside a
    /// row in a list.
    pub group: Option<Color32>,
    /// A row in a list down the side rather than a tab in a strip.
    pub in_list: bool,
    /// The model used this tab a moment ago: a dot on its icon.
    pub model: bool,
}

/// What happened to a tab this frame.
#[derive(Default)]
pub(crate) struct TabClicks {
    pub activate: bool,
    pub close: bool,
    pub menu: bool,
}

/// One tab, `size` big: its icon (or a spinner while it loads), its title cut
/// to fit, and a close button on the active or hovered tab. The active tab is
/// raised onto the surface. The same widget makes a tab in a strip along the
/// top or a row in a list down the side.
pub(crate) fn tab_item(
    ui: &mut egui::Ui,
    theme: &Theme,
    tab: &TabView<'_>,
    size: egui::Vec2,
    id: egui::Id,
) -> TabClicks {
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let title = tab.title.to_string();
    let active = tab.active;
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, active, &title)
    });
    let mut clicks = TabClicks {
        activate: resp.clicked(),
        menu: resp.secondary_clicked(),
        close: resp.middle_clicked() && tab.closable,
    };
    if !ui.is_rect_visible(rect) {
        return clicks;
    }
    let painter = ui.painter_at(rect);
    let radius = CornerRadius::same(theme.radius);
    let inner = rect.shrink2(egui::vec2(2.0, 3.0));
    if active {
        painter.rect(
            inner,
            radius,
            theme.surface,
            Stroke::new(1.0, theme.border),
            egui::StrokeKind::Inside,
        );
    } else if resp.hovered() {
        painter.rect_filled(inner, radius, theme.hover);
    }
    if let Some(color) = tab.group {
        let stripe = if tab.in_list {
            egui::Rect::from_min_size(
                egui::pos2(inner.left() + 2.0, inner.top() + 6.0),
                egui::vec2(3.0, inner.height() - 12.0),
            )
        } else {
            egui::Rect::from_min_size(
                egui::pos2(inner.left() + 6.0, inner.bottom() - 3.0),
                egui::vec2(inner.width() - 12.0, 2.0),
            )
        };
        painter.rect_filled(stripe, CornerRadius::same(1), color);
    }

    let pad = 8.0;
    let icon = egui::Rect::from_center_size(
        egui::pos2(inner.left() + pad + 8.0, inner.center().y),
        egui::vec2(16.0, 16.0),
    );
    if tab.loading {
        let t = ui.input(|i| i.time) as f32;
        let a = t * 6.0;
        let pts: Vec<egui::Pos2> = (0..=16)
            .map(|k| {
                let ang = a + k as f32 / 16.0 * std::f32::consts::PI * 1.5;
                icon.center() + 6.0 * egui::vec2(ang.cos(), ang.sin())
            })
            .collect();
        painter.add(egui::Shape::line(pts, Stroke::new(1.6, theme.accent)));
        ui.ctx().request_repaint();
    } else if let Some(tex) = tab.favicon {
        painter.image(
            tex,
            icon,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        painter.text(
            icon.center(),
            egui::Align2::CENTER_CENTER,
            egui_phosphor::regular::GLOBE_SIMPLE,
            FontId::proportional(14.0),
            theme.weak,
        );
    }

    if tab.model {
        // Ringed in the tab's own fill, so it reads over any favicon.
        let at = icon.right_bottom() - egui::vec2(1.0, 1.0);
        let under = if active { theme.surface } else { theme.bg };
        painter.circle_filled(at, 4.5, under);
        painter.circle_filled(at, 3.0, theme.accent);
    }

    let show_close = tab.closable && (active || resp.hovered());
    let close_side = 20.0;
    let close = egui::Rect::from_center_size(
        egui::pos2(
            inner.right() - pad - close_side / 2.0 + 2.0,
            inner.center().y,
        ),
        egui::vec2(close_side, close_side),
    );
    let text_left = icon.right() + 8.0;
    let text_right = if show_close {
        close.left() - 4.0
    } else {
        inner.right() - pad
    };
    let color = if active {
        theme.text
    } else {
        mix(theme.text, theme.bg, 0.2)
    };
    let mut job = egui::text::LayoutJob::simple_singleline(
        tab.title.to_string(),
        FontId::proportional(theme.font_size),
        color,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width((text_right - text_left).max(0.0));
    let galley = ui.painter().layout_job(job);
    painter.galley(
        egui::pos2(text_left, inner.center().y - galley.size().y / 2.0),
        galley,
        color,
    );

    if show_close {
        let c = ui.interact(close, id.with("close"), egui::Sense::click());
        c.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Close tab"));
        if c.hovered() {
            painter.rect_filled(
                close,
                CornerRadius::same(theme.radius.min(4)),
                theme.pressed,
            );
        }
        painter.text(
            close.center(),
            egui::Align2::CENTER_CENTER,
            egui_phosphor::regular::X,
            FontId::proportional(12.0),
            theme.weak,
        );
        if c.clicked() {
            clicks.close = true;
            clicks.activate = false;
        }
    }
    clicks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme(primary: &str, background: &str, text: &str) -> ThemeConfig {
        ThemeConfig {
            primary_color: primary.into(),
            background: background.into(),
            text_color: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn light_or_dark_follows_the_background() {
        assert!(!Theme::from_config(&theme("#1a73e8", "#f1f3f4", "#202124")).dark);
        assert!(Theme::from_config(&theme("#1a73e8", "#202124", "#f1f3f4")).dark);
        assert!(
            Theme::from_config(&theme("#1a73e8", "#202124", "#f1f3f4"))
                .visuals()
                .dark_mode
        );
    }

    #[test]
    fn the_configured_colours_are_used() {
        let t = Theme::from_config(&theme("#ff0000", "#00ff00", "#0000ff"));
        let v = t.visuals();
        assert_eq!(v.panel_fill, Color32::from_rgb(0, 255, 0));
        assert_eq!(t.accent, Color32::from_rgb(255, 0, 0));
        assert_eq!(v.selection.stroke.color, Color32::from_rgb(255, 0, 0));
    }

    #[test]
    fn the_surface_is_raised_from_the_background_and_borders_are_visible() {
        for (bg, dark) in [("#f1f3f4", false), ("#202124", true)] {
            let t = Theme::from_config(&theme("#1a73e8", bg, "#888888"));
            assert_eq!(t.dark, dark);
            let lum = |c: Color32| luminance([c.r(), c.g(), c.b()]);
            // Lighter than the background either way, as a raised panel is.
            assert!(lum(t.surface) > lum(t.bg), "{bg}");
            assert!((lum(t.border) - lum(t.bg)).abs() >= 15.0, "{bg}");
            assert!((lum(t.hover) - lum(t.bg)).abs() >= 5.0, "{bg}");
        }
    }

    #[test]
    fn a_readable_text_colour_is_used() {
        let v = Theme::from_config(&theme("#1a73e8", "#f1f3f4", "#202124")).visuals();
        assert_eq!(
            v.override_text_color,
            Some(Color32::from_rgb(0x20, 0x21, 0x24))
        );
    }

    #[test]
    fn an_unreadable_text_colour_is_ignored() {
        // Dark background left with the default near-black text: the dark
        // default text wins instead of rendering black on black.
        let t = Theme::from_config(&theme("#1a73e8", "#202124", "#202124"));
        assert_eq!(t.visuals().override_text_color, None);
        assert!(luminance([t.text.r(), t.text.g(), t.text.b()]) > 200.0);
    }

    #[test]
    fn unparseable_colours_fall_back() {
        let t = Theme::from_config(&theme("nonsense", "nonsense", "nonsense"));
        assert_eq!(t.bg, Color32::from_rgb(0xf1, 0xf3, 0xf4));
        assert_eq!(t.accent, Color32::from_rgb(0x1a, 0x73, 0xe8));
    }

    #[test]
    fn rounding_and_text_size_are_kept_in_range() {
        let cfg = ThemeConfig {
            radius: 200,
            font_size: 2,
            ..Default::default()
        };
        let t = Theme::from_config(&cfg);
        assert_eq!(t.radius, 16);
        assert_eq!(t.font_size, 9.0);
        let style = t.style(&egui::Style::default());
        assert_eq!(style.text_styles[&TextStyle::Body].size, 9.0);
    }

    #[test]
    fn the_icons_are_in_the_fonts() {
        let fonts = fonts(&ThemeConfig {
            font: "builtin".into(),
            ..Default::default()
        });
        assert!(fonts.font_data.contains_key("phosphor"));
        assert!(!fonts.font_data.contains_key("system-ui"));
    }
}
