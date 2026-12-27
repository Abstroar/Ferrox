//! Screenshot tests for the whole chrome (drawn by `testing.rs`) and for its
//! own widgets: each widget is drawn in a headless
//! egui context with the theme's style and fonts, rasterised on the CPU by the
//! same backend the window uses, and compared with a PNG kept in
//! `tests/snapshots/`. They catch a widget that changes look by accident.
//!
//! The fonts are egui's built-in ones, not the system's, so the pictures do
//! not depend on the machine. A few pixels may differ between CPUs (SIMD
//! rounding), so a picture passes when nearly all its pixels match.
//!
//! After changing a widget on purpose, look at the new pictures and keep
//! them: `UPDATE_SNAPSHOTS=1 cargo test -p ferrox-shell snapshot`. A failing
//! test writes what it drew to `target/snapshots/` beside the expected one.

use super::tests::everything_open;
use super::theme::{icon_button, icon_toggle, row_button, segmented, tab_item, TabView, Theme};
use egui_phosphor::regular as icon;
use ferrox_config::ThemeConfig;
use ferrox_store::{AuditEntry, AuditOutcome};
use std::path::PathBuf;

/// A channel may differ this much and still match.
const CHANNEL_TOLERANCE: i32 = 24;
/// The share of pixels that may differ before the picture fails.
const PIXEL_TOLERANCE: f64 = 0.0001;

/// Draw `content` on a `width` × `height` window of the theme's background
/// and return its pixels, RGBA.
fn render(
    theme_cfg: &ThemeConfig,
    width: u32,
    height: u32,
    mut content: impl FnMut(&mut egui::Ui, &Theme),
) -> image::RgbaImage {
    let ctx = egui::Context::default();
    ctx.set_fonts(super::fonts(theme_cfg));
    let theme = Theme::from_config(theme_cfg);
    let mut renderer = egui_software_backend::EguiSoftwareRender::new(
        egui_software_backend::ColorFieldOrder::Rgba,
    );
    let mut pixels = vec![[0u8; 4]; (width * height) as usize];
    // Two frames: egui settles sizes on the first, and the font atlas goes to
    // the renderer with it.
    for _ in 0..2 {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width as f32, height as f32),
            )),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            ui.ctx()
                .set_global_style(theme.style(&ui.ctx().global_style()));
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(theme.bg).inner_margin(8))
                .show_inside(ui, |ui| content(ui, &theme));
        });
        let clipped = ctx.tessellate(output.shapes, output.pixels_per_point);
        pixels.fill([0, 0, 0, 255]);
        renderer.render(
            &mut egui_software_backend::BufferMutRef::new(
                &mut pixels,
                width as usize,
                height as usize,
            ),
            &clipped,
            &output.textures_delta,
            output.pixels_per_point,
        );
    }
    let bytes = pixels
        .into_iter()
        .flat_map(|[r, g, b, _]| [r, g, b, 255])
        .collect();
    image::RgbaImage::from_raw(width, height, bytes).expect("a buffer of the right size")
}

/// Compare `actual` with `tests/snapshots/<name>.png`, or write it there when
/// `UPDATE_SNAPSHOTS` is set.
fn check(name: &str, actual: &image::RgbaImage) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let expected_path = root
        .join("tests")
        .join("snapshots")
        .join(format!("{name}.png"));
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(expected_path.parent().unwrap()).unwrap();
        actual.save(&expected_path).unwrap();
        return;
    }
    let failed_dir = root.join("..").join("..").join("target").join("snapshots");
    let fail = |why: String| {
        std::fs::create_dir_all(&failed_dir).unwrap();
        let drawn = failed_dir.join(format!("{name}.png"));
        actual.save(&drawn).unwrap();
        panic!(
            "{why}\n  expected: {}\n  drawn:    {}\n  If the change is meant, keep it: UPDATE_SNAPSHOTS=1 cargo test -p ferrox-shell snapshot",
            expected_path.display(),
            drawn.display()
        );
    };
    let expected = match image::open(&expected_path) {
        Ok(img) => img.to_rgba8(),
        Err(e) => return fail(format!("no snapshot to compare with ({e})")),
    };
    if expected.dimensions() != actual.dimensions() {
        return fail(format!(
            "size changed: {:?} → {:?}",
            expected.dimensions(),
            actual.dimensions()
        ));
    }
    let differing = expected
        .pixels()
        .zip(actual.pixels())
        .filter(|(a, b)| {
            a.0.iter()
                .zip(b.0.iter())
                .any(|(x, y)| (i32::from(*x) - i32::from(*y)).abs() > CHANNEL_TOLERANCE)
        })
        .count();
    let share = differing as f64 / f64::from(actual.width() * actual.height());
    if share > PIXEL_TOLERANCE {
        fail(format!(
            "{differing} pixels differ ({:.2}%, more than {:.2}%)",
            share * 100.0,
            PIXEL_TOLERANCE * 100.0
        ));
    }
}

/// The widgets the chrome is built from, in their resting states: icon
/// buttons (enabled, disabled, on), tabs in a strip and rows in a list
/// (active, in a group, marked by the model), a segmented control and a row.
fn widget_sheet(ui: &mut egui::Ui, theme: &Theme) {
    ui.horizontal(|ui| {
        let _ = icon_button(ui, theme, icon::ARROW_LEFT, "Back", "", true);
        let _ = icon_button(ui, theme, icon::ARROW_RIGHT, "Forward", "", false);
        let _ = icon_button(ui, theme, icon::ARROW_CLOCKWISE, "Reload", "", true);
        let _ = icon_toggle(ui, theme, icon::STAR, "Bookmark", "", true, true);
        let _ = icon_toggle(ui, theme, icon::SPARKLE, "AI sidebar", "", true, false);
    });
    ui.add_space(6.0);
    let tab = |title, active, group, model, in_list| TabView {
        title,
        favicon: None,
        loading: false,
        active,
        closable: true,
        group,
        in_list,
        model,
    };
    let red = Some(egui::Color32::from_rgb(220, 60, 60));
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        let size = egui::vec2(150.0, 34.0);
        tab_item(
            ui,
            theme,
            &tab("Active tab", true, None, false, false),
            size,
            egui::Id::new("s1"),
        );
        tab_item(
            ui,
            theme,
            &tab("In a group", false, red, false, false),
            size,
            egui::Id::new("s2"),
        );
        tab_item(
            ui,
            theme,
            &tab("The model's", false, None, true, false),
            size,
            egui::Id::new("s3"),
        );
    });
    ui.add_space(6.0);
    let row = egui::vec2(240.0, 32.0);
    tab_item(
        ui,
        theme,
        &tab("A row in the list", true, red, true, true),
        row,
        egui::Id::new("l1"),
    );
    tab_item(
        ui,
        theme,
        &tab(
            "Another row, with a long title that is cut",
            false,
            None,
            false,
            true,
        ),
        row,
        egui::Id::new("l2"),
    );
    let _ = row_button(ui, theme, icon::PLUS, "New tab", theme.weak, row);
    ui.add_space(6.0);
    ui.allocate_ui(egui::vec2(300.0, 30.0), |ui| {
        let _ = segmented(ui, theme, &["AI", "Bookmarks", "Activity"], 1);
    });
}

fn builtin(background: &str, text: &str) -> ThemeConfig {
    ThemeConfig {
        background: background.to_string(),
        text_color: text.to_string(),
        font: "builtin".to_string(),
        ..Default::default()
    }
}

#[test]
fn snapshot_widgets_light() {
    let img = render(&builtin("#f1f3f4", "#202124"), 480, 300, widget_sheet);
    check("widgets-light", &img);
}

#[test]
fn snapshot_widgets_dark() {
    let img = render(&builtin("#1e1f22", "#e3e3e3"), 480, 300, widget_sheet);
    check("widgets-dark", &img);
}

/// The whole window with every bar open, tabs down the side.
#[test]
fn snapshot_chrome_side_light() {
    let mut b = everything_open(|_| {});
    b.settle();
    check("chrome-side-light", &b.picture());
}

/// The same with the tabs along the top, on a dark theme, and the sidebar on
/// the model's activity.
#[test]
fn snapshot_chrome_top_dark() {
    let mut b = everything_open(|p| {
        p.ui.tabs = ferrox_config::TabPlacement::Top;
        p.theme = builtin("#1e1f22", "#e3e3e3");
    });
    b.state.tab_mut().sidebar_tab = crate::SidebarTab::Activity;
    let day = 24 * 60 * 60 * 1000;
    let entry = |id, tool: &str, args: &str, outcome, detail: Option<&str>| AuditEntry {
        id,
        // Half a day past, so the age shown does not change mid-test.
        started_at_ms: super::sidebar::unix_now_ms() - 2 * day - day / 2,
        tool: tool.into(),
        args: args.into(),
        outcome,
        detail: detail.map(str::to_string),
        duration_ms: Some(12),
    };
    b.state.audit.recent = [
        entry(
            2,
            "browser_click",
            "ref=e12",
            AuditOutcome::Error,
            Some("e12 is hidden"),
        ),
        entry(1, "browser_snapshot", "", AuditOutcome::Ok, None),
    ]
    .into();
    b.settle();
    check("chrome-top-dark", &b.picture());
}

/// At rest: one blank tab and nothing open, as at first launch.
#[test]
fn snapshot_chrome_at_rest() {
    let b = crate::testing::Browser::new(1000, 640, |_| {});
    check("chrome-at-rest", &b.picture());
}
