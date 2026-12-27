//! What of the window to repaint: nothing, a part, or all of it.
//!
//! egui lays the whole chrome out on every frame, and many frames look just
//! like the last: every MCP command asks for one in case it changed something.
//! [`LastFrame`] compares what egui wants drawn with what it wanted before, so
//! such a frame is neither drawn nor copied to the window, and one that
//! changed a button copies only the areas around what changed.
//!
//! The window keeps what was copied to it, so leaving pixels alone is safe
//! only while nothing else spoilt them. Everything that might have asks for
//! [`Paint::All`]: a new size or scale, a page view shown, hidden or moved
//! (`Scene`), a texture replaced, or Windows wanting an area repainted.

use crate::*;
use egui::epaint::{ClippedPrimitive, Primitive};

/// What the window shows apart from egui's output. The page is a native window
/// over the chrome, so when it moves, what was under it must be painted.
#[derive(Clone, PartialEq)]
pub(crate) struct Scene {
    pub(crate) size: (u32, u32),
    pub(crate) pixels_per_point: f32,
    /// Where the page is; `None` for the profile picker or a browser page.
    pub(crate) page: Option<Bounds>,
    /// The active tab's id.
    pub(crate) tab: Option<String>,
}

/// An area of the window in physical pixels, never empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Area {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: NonZeroU32,
    pub(crate) height: NonZeroU32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Paint {
    /// The window already shows this frame.
    Nothing,
    /// Only these areas differ from what the window shows. They may overlap.
    Parts(Vec<Area>),
    All,
}

/// The last frame painted.
#[derive(Default)]
pub(crate) struct LastFrame {
    primitives: Vec<ClippedPrimitive>,
    scene: Option<Scene>,
}

impl LastFrame {
    /// Take the next frame and say what to paint of it. `spoilt`: the
    /// window's own pixels may have changed since the last one.
    pub(crate) fn next(
        &mut self,
        primitives: Vec<ClippedPrimitive>,
        textures: &egui::TexturesDelta,
        scene: Scene,
        spoilt: bool,
    ) -> Paint {
        // A texture given whole may replace one in use. One given in part is
        // the font atlas with new letters in it, which leaves those already
        // drawn as they were; the renderer's own cache relies on that too.
        let replaced = textures.set.iter().any(|(_, delta)| delta.pos.is_none());
        let paint = if spoilt || replaced || self.scene.as_ref() != Some(&scene) {
            Paint::All
        } else {
            let mut areas: Vec<Area> = Vec::new();
            for p in changed(&self.primitives, &primitives) {
                if let Some(a) = area(extent(p), &scene) {
                    if !areas.contains(&a) {
                        areas.push(a);
                    }
                }
            }
            match (areas.is_empty(), textures.is_empty()) {
                (false, _) => Paint::Parts(areas),
                (true, true) => Paint::Nothing,
                // The renderer has to be run to be given the textures.
                (true, false) => Paint::All,
            }
        };
        self.primitives = primitives;
        self.scene = Some(scene);
        paint
    }

    /// What to draw: the frame `next` took.
    pub(crate) fn primitives(&self) -> &[ClippedPrimitive] {
        &self.primitives
    }
}

/// Everything drawn in one frame and not the other: together, all the places
/// where the two can look different.
///
/// What is left out of the answer is drawn by both frames in the same order,
/// so matching from the front is enough: missing a match repaints too much,
/// never too little.
fn changed<'a>(
    old: &'a [ClippedPrimitive],
    new: &'a [ClippedPrimitive],
) -> Vec<&'a ClippedPrimitive> {
    let mut out = Vec::new();
    let mut rest = old;
    for p in new {
        match rest.iter().position(|o| same(o, p)) {
            Some(at) => {
                out.extend(&rest[..at]);
                rest = &rest[at + 1..];
            }
            None => out.push(p),
        }
    }
    out.extend(rest);
    out
}

fn same(a: &ClippedPrimitive, b: &ClippedPrimitive) -> bool {
    a.clip_rect == b.clip_rect
        && match (&a.primitive, &b.primitive) {
            (Primitive::Mesh(a), Primitive::Mesh(b)) => a == b,
            // A callback may draw anything; the chrome has none.
            _ => false,
        }
}

/// Where a primitive can draw.
fn extent(p: &ClippedPrimitive) -> egui::Rect {
    match &p.primitive {
        Primitive::Mesh(mesh) => {
            let r = p.clip_rect.intersect(mesh.calc_bounds());
            if r.is_positive() {
                r
            } else {
                egui::Rect::NOTHING
            }
        }
        Primitive::Callback(_) => p.clip_rect,
    }
}

/// `points` in whole physical pixels inside the window, a pixel wider all
/// round for rounding. `None` if nothing of it is in the window.
fn area(points: egui::Rect, scene: &Scene) -> Option<Area> {
    if !points.is_positive() {
        return None;
    }
    let px = |v: f32, max: u32| (v * scene.pixels_per_point).clamp(0.0, max as f32);
    let (w, h) = scene.size;
    let x0 = (px(points.min.x, w).floor() as u32).saturating_sub(1);
    let y0 = (px(points.min.y, h).floor() as u32).saturating_sub(1);
    let x1 = (px(points.max.x, w).ceil() as u32 + 1).min(w);
    let y1 = (px(points.max.y, h).ceil() as u32 + 1).min(h);
    Some(Area {
        x: x0,
        y: y0,
        width: NonZeroU32::new(x1.saturating_sub(x0))?,
        height: NonZeroU32::new(y1.saturating_sub(y0))?,
    })
}

/// Whether Windows wants any of the window repainted, beyond the repaints
/// ferrox asks for: a page view uncovered it, or it was restored. Ask while
/// handling the repaint, before anything marks the window as painted.
#[cfg(windows)]
pub(crate) fn system_wants_paint(window: &winit::window::Window) -> bool {
    use windows::Win32::{Foundation::HWND, Graphics::Gdi::GetUpdateRect};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|h| h.as_raw()) else {
        return true;
    };
    // SAFETY: the window is alive, and this only reads its update region.
    unsafe { GetUpdateRect(HWND(handle.hwnd.get()), None, false) }.as_bool()
}

#[cfg(not(windows))]
pub(crate) fn system_wants_paint(_: &winit::window::Window) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2, Color32, Rect};

    fn square(x: f32, color: Color32) -> ClippedPrimitive {
        let mut mesh = egui::Mesh::default();
        mesh.add_colored_rect(Rect::from_min_size(pos2(x, 10.0), vec2(20.0, 20.0)), color);
        ClippedPrimitive {
            clip_rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 300.0)),
            primitive: Primitive::Mesh(mesh),
        }
    }

    fn scene() -> Scene {
        Scene {
            size: (500, 300),
            pixels_per_point: 1.0,
            page: None,
            tab: None,
        }
    }

    /// The squares at these places, each a pixel wider all round.
    fn squares(at: &[u32]) -> Paint {
        let side = NonZeroU32::new(22).unwrap();
        let area = |x: &u32| Area {
            x: x - 1,
            y: 9,
            width: side,
            height: side,
        };
        Paint::Parts(at.iter().map(area).collect())
    }

    fn textures(pos: Option<[usize; 2]>) -> egui::TexturesDelta {
        let image = egui::ColorImage::filled([1, 1], Color32::RED);
        let mut delta = egui::epaint::ImageDelta::full(image, Default::default());
        delta.pos = pos;
        egui::TexturesDelta {
            set: vec![(egui::TextureId::default(), delta)],
            free: vec![],
        }
    }

    #[test]
    fn the_same_frame_again_paints_nothing_and_a_change_paints_around_it() {
        let (red, blue) = (Color32::RED, Color32::BLUE);
        let none = egui::TexturesDelta::default();
        let mut last = LastFrame::default();
        let mut next =
            |frame: &[ClippedPrimitive]| last.next(frame.to_vec(), &none, scene(), false);
        let first = [square(1.0, red), square(100.0, red), square(200.0, red)];
        assert_eq!(next(&first), Paint::All);
        assert_eq!(next(&first), Paint::Nothing);
        // Two changes with something unchanged between them stay apart.
        let recoloured = [square(1.0, blue), square(100.0, red), square(200.0, blue)];
        assert_eq!(next(&recoloured), squares(&[1, 200]));
        // One gone from the middle: where it was is painted.
        let removed = [square(1.0, blue), square(200.0, blue)];
        assert_eq!(next(&removed), squares(&[100]));
        // One moved: where it was and where it is.
        let moved = [square(1.0, blue), square(300.0, blue)];
        assert_eq!(next(&moved), squares(&[300, 200]));
    }

    #[test]
    fn new_letters_do_not_repaint_the_old_but_a_new_atlas_does() {
        let frame = |x| vec![square(x, Color32::RED)];
        let none = egui::TexturesDelta::default();
        let mut last = LastFrame::default();
        last.next(frame(1.0), &none, scene(), false);
        let (letters, atlas) = (textures(Some([0, 0])), textures(None));
        let painted = last.next(frame(50.0), &letters, scene(), false);
        assert_eq!(painted, squares(&[50, 1]));
        // Nothing to paint, but the renderer must still be given them.
        assert_eq!(last.next(frame(50.0), &letters, scene(), false), Paint::All);
        assert_eq!(last.next(frame(50.0), &atlas, scene(), false), Paint::All);
    }

    #[test]
    fn whatever_may_have_spoilt_the_window_paints_all_of_it() {
        let frame = || vec![square(0.0, Color32::RED)];
        let page = Some(Bounds {
            x: 0,
            y: 44,
            width: 500,
            height: 200,
        });
        for (other, spoilt) in [
            (scene(), true),
            (
                Scene {
                    size: (501, 300),
                    ..scene()
                },
                false,
            ),
            (
                Scene {
                    pixels_per_point: 1.5,
                    ..scene()
                },
                false,
            ),
            (Scene { page, ..scene() }, false),
            (
                Scene {
                    tab: Some("tab-1".into()),
                    ..scene()
                },
                false,
            ),
        ] {
            let mut last = LastFrame::default();
            last.next(frame(), &Default::default(), scene(), false);
            assert_eq!(
                last.next(frame(), &Default::default(), other, spoilt),
                Paint::All
            );
        }
    }

    #[test]
    fn an_area_is_scaled_to_pixels_and_kept_in_the_window() {
        let at = Scene {
            pixels_per_point: 1.5,
            ..scene()
        };
        let r = |x0, y0, x1, y1| Rect::from_min_max(pos2(x0, y0), pos2(x1, y1));
        let got = area(r(10.1, 20.0, 30.0, 40.5), &at).unwrap();
        assert_eq!((got.x, got.y), (14, 29));
        assert_eq!((got.width.get(), got.height.get()), (32, 33));
        let edge = area(r(-50.0, 290.0, 9999.0, 9999.0), &scene()).unwrap();
        assert_eq!((edge.x, edge.y), (0, 289));
        assert_eq!((edge.width.get(), edge.height.get()), (500, 11));
    }
}
