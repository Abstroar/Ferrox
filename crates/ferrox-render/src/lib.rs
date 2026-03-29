//! ferrox-render — rasterizer
//!
//! Responsible for:
//!   - Taking a list of LayoutBoxes and painting them to a pixel buffer
//!   - The pixel buffer is a raw RGBA byte array you can blit to a window
//!
//! Phase 1: tiny-skia for background/box painting (pure Rust, CPU-based).
//! Phase 2: fontdue for real glyph rasterization (pure Rust, no system font).
//! Phase 3: swap tiny-skia for wgpu when GPU acceleration is needed.

use anyhow::Result;
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

use ferrox_layout::LayoutBox;

// ── Embedded fonts ────────────────────────────────────────────────────────────

/// Inter Variable — used for normal weight text.
static FONT_REGULAR_BYTES: &[u8] = include_bytes!("../fonts/InterVariable.ttf");
/// Inter Bold — used for headings (font-weight >= 600).
static FONT_BOLD_BYTES: &[u8]    = include_bytes!("../fonts/Inter-Bold.ttf");

// ── FontCache ────────────────────────────────────────────────────────────────

/// Holds the two loaded fontdue fonts.
/// Build once per Renderer; fontdue parsing is non-trivial.
struct FontCache {
    regular: fontdue::Font,
    bold:    fontdue::Font,
}

impl FontCache {
    fn build() -> Result<Self> {
        let regular = fontdue::Font::from_bytes(
            FONT_REGULAR_BYTES,
            fontdue::FontSettings::default(),
        ).map_err(|e| anyhow::anyhow!("failed to load regular font: {e}"))?;

        let bold = fontdue::Font::from_bytes(
            FONT_BOLD_BYTES,
            fontdue::FontSettings::default(),
        ).map_err(|e| anyhow::anyhow!("failed to load bold font: {e}"))?;

        Ok(Self { regular, bold })
    }

    fn pick(&self, weight: u16) -> &fontdue::Font {
        if weight >= 600 { &self.bold } else { &self.regular }
    }
}

// ── Frame ─────────────────────────────────────────────────────────────────────

/// A rendered frame: an RGBA pixel buffer + dimensions.
pub struct Frame {
    pub width:  u32,
    pub height: u32,
    /// Raw RGBA bytes, row-major, width*height*4 bytes
    pub pixels: Vec<u8>,
}

// ── Renderer ──────────────────────────────────────────────────────────────────

pub struct Renderer {
    pub viewport_width:  u32,
    pub viewport_height: u32,
    fonts: FontCache,
}

impl Renderer {
    pub fn new(width: u32, height: u32) -> Self {
        let fonts = FontCache::build().expect("failed to load embedded fonts");
        Self { viewport_width: width, viewport_height: height, fonts }
    }

    /// Paint a list of layout boxes into a Frame.
    pub fn paint(&self, boxes: &[LayoutBox]) -> Result<Frame> {
        let mut pixmap = Pixmap::new(self.viewport_width, self.viewport_height)
            .ok_or_else(|| anyhow::anyhow!("failed to create pixmap"))?;

        pixmap.fill(Color::WHITE);

        for b in boxes {
            self.paint_box(&mut pixmap, b);
        }

        let pixels = pixmap.data().to_vec();
        Ok(Frame { width: self.viewport_width, height: self.viewport_height, pixels })
    }

    fn paint_box(&self, pixmap: &mut Pixmap, b: &LayoutBox) {
        if b.width <= 0.0 || b.height <= 0.0 { return; }

        // Compute the visible rect by intersecting with the active clip_rect.
        // All painting below is bounded to this visible region.
        let (vis_x, vis_y, vis_w, vis_h) = if let Some((cx, cy, cw, ch)) = b.clip_rect {
            let x1 = b.x.max(cx);
            let y1 = b.y.max(cy);
            let x2 = (b.x + b.width).min(cx + cw);
            let y2 = (b.y + b.height).min(cy + ch);
            if x2 <= x1 || y2 <= y1 { return; } // fully clipped
            (x1, y1, x2 - x1, y2 - y1)
        } else {
            (b.x, b.y, b.width, b.height)
        };
        // Use a sub-pixmap mask via tiny-skia's clip path where clipping applies.
        let use_clip = b.clip_rect.is_some()
            && (vis_x != b.x || vis_y != b.y || vis_w != b.width || vis_h != b.height);

        let radius = b.style.border_radius;

        // ── Box shadow ───────────────────────────────────────────────────────
        if let Some(shadow) = &b.style.box_shadow {
            if !shadow.inset {
                let sc = shadow.color;
                let opacity = b.style.opacity;
                let sx = b.x + shadow.offset_x - shadow.spread;
                let sy = b.y + shadow.offset_y - shadow.spread;
                let sw = b.width  + shadow.spread * 2.0;
                let sh = b.height + shadow.spread * 2.0;
                let blur_r = shadow.blur.ceil() as i32;
                // Paint the shadow as a soft rect using a simple box blur approximation:
                // vary alpha by distance from the rect edge.
                let pw   = pixmap.width()  as i32;
                let ph   = pixmap.height() as i32;
                let pw_u = pixmap.width();
                let data = pixmap.data_mut();
                let sa = (sc.a as f32 / 255.0 * opacity).min(1.0);
                if sa > 0.0 && blur_r >= 0 {
                    let x0 = (sx - blur_r as f32) as i32;
                    let y0 = (sy - blur_r as f32) as i32;
                    let x1 = (sx + sw + blur_r as f32).ceil() as i32;
                    let y1 = (sy + sh + blur_r as f32).ceil() as i32;
                    for py in y0..=y1 {
                        if py < 0 || py >= ph { continue; }
                        for px in x0..=x1 {
                            if px < 0 || px >= pw { continue; }
                            // Signed distance to shadow rect edge
                            let dx = ((sx - px as f32).max(0.0)).max(px as f32 - (sx + sw)).max(0.0);
                            let dy = ((sy - py as f32).max(0.0)).max(py as f32 - (sy + sh)).max(0.0);
                            let dist = (dx * dx + dy * dy).sqrt();
                            let falloff = if blur_r == 0 {
                                if dist == 0.0 { 1.0 } else { 0.0 }
                            } else {
                                (1.0 - dist / blur_r as f32).clamp(0.0, 1.0)
                            };
                            let a = sa * falloff;
                            if a <= 0.0 { continue; }
                            let idx = (py as u32 * pw_u + px as u32) as usize * 4;
                            let ia  = 1.0 - a;
                            data[idx]     = (sc.r as f32 * a + data[idx]     as f32 * ia) as u8;
                            data[idx + 1] = (sc.g as f32 * a + data[idx + 1] as f32 * ia) as u8;
                            data[idx + 2] = (sc.b as f32 * a + data[idx + 2] as f32 * ia) as u8;
                            data[idx + 3] = 255;
                        }
                    }
                }
            }
        }

        // ── Background ───────────────────────────────────────────────────────
        let opacity = b.style.opacity;
        let bg = b.style.background_color;
        if bg.a > 0 && opacity > 0.0 {
            let effective_a = ((bg.a as f32) * opacity).round() as u8;
            let mut paint = Paint::default();
            paint.set_color_rgba8(bg.r, bg.g, bg.b, effective_a);
            paint.anti_alias = radius > 0.0;
            // When clipping, paint only the visible portion
            let (px, py, pw, ph) = if use_clip { (vis_x, vis_y, vis_w, vis_h) } else { (b.x, b.y, b.width, b.height) };
            if let Some(rect) = Rect::from_xywh(px, py, pw, ph) {
                let path = if radius > 0.0 && !use_clip {
                    rounded_rect_path(rect, radius)
                } else {
                    Some(PathBuilder::from_rect(rect))
                };
                if let Some(path) = path {
                    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                }
            }
        }

        // ── Background image ────────────────────────────────────────────────
        if let Some(bg_pixels) = &b.bg_image_pixels {
            if b.bg_image_w > 0 && b.bg_image_h > 0 {
                self.blit_image(pixmap, bg_pixels, b.bg_image_w, b.bg_image_h, b, vis_x, vis_y, vis_w, vis_h);
            }
        }

        // ── Border ───────────────────────────────────────────────────────────
        let bt = b.style.border_top_width;
        let br_w = b.style.border_right_width;
        let bb = b.style.border_bottom_width;
        let bl = b.style.border_left_width;
        let bc = b.style.border_color;

        if bt > 0.0 || br_w > 0.0 || bb > 0.0 || bl > 0.0 {
            if radius > 0.0 {
                // For rounded borders, use a single stroke with the uniform color
                let avg_w = (bt + br_w + bb + bl) / 4.0_f32.max(
                    (if bt > 0.0 { 1.0 } else { 0.0 })
                    + (if br_w > 0.0 { 1.0 } else { 0.0 })
                    + (if bb > 0.0 { 1.0 } else { 0.0 })
                    + (if bl > 0.0 { 1.0 } else { 0.0 }),
                );
                let mut paint = Paint::default();
                paint.set_color_rgba8(bc.r, bc.g, bc.b, bc.a);
                paint.anti_alias = true;
                if let Some(rect) = Rect::from_xywh(
                    b.x + avg_w * 0.5, b.y + avg_w * 0.5,
                    (b.width - avg_w).max(0.0), (b.height - avg_w).max(0.0),
                ) {
                    if let Some(path) = rounded_rect_path(rect, (radius - avg_w * 0.5).max(0.0)) {
                        let stroke = Stroke { width: avg_w, line_cap: LineCap::Square, line_join: LineJoin::Miter, ..Stroke::default() };
                        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                    }
                }
            } else {
                // Per-side borders with independent colors
                let sides: [(f32, ferrox_style::Color, f32, f32, f32, f32); 4] = [
                    // (width, color, x1, y1, x2, y2)
                    (bt,   b.style.border_top_color.unwrap_or(bc),    b.x,           b.y + bt * 0.5,           b.x + b.width, b.y + bt * 0.5),
                    (br_w, b.style.border_right_color.unwrap_or(bc),  b.x + b.width - br_w * 0.5, b.y,        b.x + b.width - br_w * 0.5, b.y + b.height),
                    (bb,   b.style.border_bottom_color.unwrap_or(bc), b.x,           b.y + b.height - bb * 0.5, b.x + b.width, b.y + b.height - bb * 0.5),
                    (bl,   b.style.border_left_color.unwrap_or(bc),   b.x + bl * 0.5, b.y,                     b.x + bl * 0.5, b.y + b.height),
                ];
                for (w, c, x1, y1, x2, y2) in &sides {
                    if *w <= 0.0 { continue; }
                    let mut paint = Paint::default();
                    paint.set_color_rgba8(c.r, c.g, c.b, c.a);
                    let mut pb = PathBuilder::new();
                    pb.move_to(*x1, *y1);
                    pb.line_to(*x2, *y2);
                    if let Some(path) = pb.finish() {
                        let stroke = Stroke { width: *w, line_cap: LineCap::Butt, ..Stroke::default() };
                        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                    }
                }
            }
        }

        // ── Image ────────────────────────────────────────────────────────────
        if let Some(pixels) = &b.image_pixels {
            self.blit_image(pixmap, pixels, b.image_w, b.image_h, b, vis_x, vis_y, vis_w, vis_h);
        }

        // ── Text ─────────────────────────────────────────────────────────────
        if let Some(text) = &b.text {
            if !text.is_empty() {
                self.paint_text(pixmap, text, b, vis_x, vis_y, vis_w, vis_h);
            }
        }
    }

    /// Blit decoded RGBA pixels (from the `image` crate) into the pixmap,
    /// scaling to fit the LayoutBox dimensions using nearest-neighbour sampling.
    #[allow(clippy::too_many_arguments)]
    fn blit_image(
        &self,
        pixmap:  &mut Pixmap,
        pixels:  &[u8],
        src_w:   u32,
        src_h:   u32,
        b:       &LayoutBox,
        vis_x:   f32,
        vis_y:   f32,
        vis_w:   f32,
        vis_h:   f32,
    ) {
        if src_w == 0 || src_h == 0 || b.width <= 0.0 || b.height <= 0.0 { return; }

        let dst_x = b.x as i32;
        let dst_y = b.y as i32;
        let dst_w = b.width  as u32;
        let dst_h = b.height as u32;
        // Clip loop bounds to visible rect
        let clip_x1 = vis_x as i32;
        let clip_y1 = vis_y as i32;
        let clip_x2 = (vis_x + vis_w) as i32;
        let clip_y2 = (vis_y + vis_h) as i32;
        let pw    = pixmap.width();
        let ph    = pixmap.height();
        let data  = pixmap.data_mut();

        for row in 0..dst_h {
            for col in 0..dst_w {
                let px = dst_x + col as i32;
                let py = dst_y + row as i32;
                if px < 0 || py < 0 { continue; }
                if px < clip_x1 || px >= clip_x2 || py < clip_y1 || py >= clip_y2 { continue; }
                let px = px as u32;
                let py = py as u32;
                if px >= pw || py >= ph { continue; }

                // Nearest-neighbour sample from source
                let src_col = (col * src_w / dst_w).min(src_w - 1);
                let src_row = (row * src_h / dst_h).min(src_h - 1);
                let si = ((src_row * src_w + src_col) * 4) as usize;

                let sr = pixels[si];
                let sg = pixels[si + 1];
                let sb = pixels[si + 2];
                let sa = pixels[si + 3];

                if sa == 0 { continue; }

                let di = (py * pw + px) as usize * 4;
                if sa == 255 {
                    data[di]     = sr;
                    data[di + 1] = sg;
                    data[di + 2] = sb;
                    data[di + 3] = 255;
                } else {
                    // Alpha-blend over background
                    let a  = sa as f32 / 255.0;
                    let ia = 1.0 - a;
                    data[di]     = (sr as f32 * a + data[di]     as f32 * ia) as u8;
                    data[di + 1] = (sg as f32 * a + data[di + 1] as f32 * ia) as u8;
                    data[di + 2] = (sb as f32 * a + data[di + 2] as f32 * ia) as u8;
                    data[di + 3] = 255;
                }
            }
        }
    }

    fn paint_text(&self, pixmap: &mut Pixmap, text: &str, b: &LayoutBox,
                  vis_x: f32, vis_y: f32, vis_w: f32, vis_h: f32) {
        let opacity   = b.style.opacity;
        if opacity <= 0.0 { return; }
        let font_size = b.style.font_size.max(6.0);
        let font      = self.fonts.pick(b.style.font_weight);
        let fg        = b.style.color;

        let clip_x1 = vis_x as i32;
        let clip_y1 = vis_y as i32;
        let clip_x2 = (vis_x + vis_w) as i32;
        let clip_y2 = (vis_y + vis_h) as i32;

        // Rasterize each glyph and blit it into the pixmap
        let metrics   = font.horizontal_line_metrics(font_size);
        // Baseline sits at top-of-box + ascent
        let ascent    = metrics.map(|m| m.ascent).unwrap_or(font_size * 0.8);
        let baseline_y = b.y + ascent;

        let mut cursor_x = b.x;

        for ch in text.chars() {
            if cursor_x >= b.x + b.width { break; }

            let (metrics, bitmap) = font.rasterize(ch, font_size);

            // Advance cursor even for whitespace / zero-bitmap glyphs
            if metrics.advance_width <= 0.0 {
                cursor_x += font_size * 0.3; // fallback space width
                continue;
            }

            // Top-left pixel of this glyph in the pixmap
            let glyph_x = (cursor_x + metrics.xmin as f32).round() as i32;
            let glyph_y = (baseline_y - metrics.ymin as f32 - metrics.height as f32).round() as i32;

            let w = metrics.width  as i32;
            let h = metrics.height as i32;

            for row in 0..h {
                for col in 0..w {
                    let coverage = bitmap[(row * w + col) as usize];
                    if coverage == 0 { continue; }

                    let px = glyph_x + col;
                    let py = glyph_y + row;
                    if px < 0 || py < 0 { continue; }
                    if px < clip_x1 || px >= clip_x2 || py < clip_y1 || py >= clip_y2 { continue; }
                    let px = px as u32;
                    let py = py as u32;
                    if px >= pixmap.width() || py >= pixmap.height() { continue; }

                    // Alpha-blend the glyph pixel over the background
                    let alpha = coverage as f32 / 255.0 * opacity;
                    let idx   = (py * pixmap.width() + px) as usize * 4;
                    let data  = pixmap.data_mut();

                    let dst_r = data[idx]     as f32;
                    let dst_g = data[idx + 1] as f32;
                    let dst_b = data[idx + 2] as f32;

                    data[idx]     = (fg.r as f32 * alpha + dst_r * (1.0 - alpha)) as u8;
                    data[idx + 1] = (fg.g as f32 * alpha + dst_g * (1.0 - alpha)) as u8;
                    data[idx + 2] = (fg.b as f32 * alpha + dst_b * (1.0 - alpha)) as u8;
                    data[idx + 3] = 255;
                }
            }

            cursor_x += metrics.advance_width;
        }

        // Draw text-decoration lines
        use ferrox_style::TextDecoration;
        match b.style.text_decoration {
            TextDecoration::Underline => {
                let line_y = (baseline_y + font_size * 0.15).round() as i32;
                self.draw_hline(pixmap, b.x as i32, cursor_x as i32, line_y, fg, opacity,
                                clip_x1, clip_x2, clip_y1, clip_y2);
            }
            TextDecoration::LineThrough => {
                let line_y = (b.y + ascent * 0.55).round() as i32;
                self.draw_hline(pixmap, b.x as i32, cursor_x as i32, line_y, fg, opacity,
                                clip_x1, clip_x2, clip_y1, clip_y2);
            }
            TextDecoration::Overline => {
                let line_y = b.y.round() as i32;
                self.draw_hline(pixmap, b.x as i32, cursor_x as i32, line_y, fg, opacity,
                                clip_x1, clip_x2, clip_y1, clip_y2);
            }
            TextDecoration::None => {}
        }
    }

    /// Draw a horizontal 1px line for text decoration.
    #[allow(clippy::too_many_arguments)]
    fn draw_hline(
        &self, pixmap: &mut Pixmap,
        x0: i32, x1: i32, y: i32,
        fg: ferrox_style::Color, opacity: f32,
        clip_x1: i32, clip_x2: i32, clip_y1: i32, clip_y2: i32,
    ) {
        if y < clip_y1 || y >= clip_y2 { return; }
        if y < 0 || y as u32 >= pixmap.height() { return; }
        let pw = pixmap.width();
        let data = pixmap.data_mut();
        for px in x0.max(clip_x1)..x1.min(clip_x2) {
            if px < 0 || px as u32 >= pw { continue; }
            let idx = (y as u32 * pw + px as u32) as usize * 4;
            let a = opacity;
            let ia = 1.0 - a;
            data[idx]     = (fg.r as f32 * a + data[idx]     as f32 * ia) as u8;
            data[idx + 1] = (fg.g as f32 * a + data[idx + 1] as f32 * ia) as u8;
            data[idx + 2] = (fg.b as f32 * a + data[idx + 2] as f32 * ia) as u8;
            data[idx + 3] = 255;
        }
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Build a rounded-rectangle path using cubic Bézier approximation of quarter-circles.
/// Returns None if the rect is degenerate.
fn rounded_rect_path(rect: Rect, radius: f32) -> Option<tiny_skia::Path> {
    let r  = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let x0 = rect.left();
    let y0 = rect.top();
    let x1 = rect.right();
    let y1 = rect.bottom();
    // Bézier control point offset for a quarter-circle approximation
    let k  = r * 0.5523;

    let mut pb = PathBuilder::new();
    pb.move_to(x0 + r, y0);
    pb.line_to(x1 - r, y0);
    pb.cubic_to(x1 - r + k, y0,     x1,     y0 + r - k, x1,     y0 + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1,     y1 - r + k, x1 - r + k, y1,     x1 - r, y1);
    pb.line_to(x0 + r, y1);
    pb.cubic_to(x0 + r - k, y1,     x0,     y1 - r + k, x0,     y1 - r);
    pb.line_to(x0, y0 + r);
    pb.cubic_to(x0,     y0 + r - k, x0 + r - k, y0,     x0 + r, y0);
    pb.close();
    pb.finish()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use ferrox_layout::LayoutBox;
    use ferrox_style::{Color as StyleColor, ComputedStyle};

    #[test]
    fn paint_single_box() {
        let renderer = Renderer::new(100, 100);

        let mut style = ComputedStyle::default();
        style.background_color = StyleColor { r: 255, g: 0, b: 0, a: 255 };

        let boxes = vec![LayoutBox {
            x: 10.0, y: 10.0, width: 80.0, height: 80.0,
            style,
            text: None,
            tag: "div".into(),
            href: None,
            image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: None,
            bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
        }];

        let frame = renderer.paint(&boxes).unwrap();
        assert_eq!(frame.pixels.len(), 100 * 100 * 4);
    }

    #[test]
    fn paint_text_does_not_panic() {
        let renderer = Renderer::new(400, 100);

        let mut style = ComputedStyle::default();
        style.font_size   = 16.0;
        style.font_weight = 400;
        style.color       = StyleColor { r: 0, g: 0, b: 0, a: 255 };

        let boxes = vec![LayoutBox {
            x: 0.0, y: 0.0, width: 400.0, height: 30.0,
            style,
            text: Some("Hello, ferrox!".into()),
            tag: "#text".into(),
            href: None,
            image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: None,
            bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
        }];

        let frame = renderer.paint(&boxes).unwrap();
        assert_eq!(frame.pixels.len(), 400 * 100 * 4);
        // At least some pixels should be non-white (text was painted)
        let has_dark = frame.pixels.chunks(4).any(|p| p[0] < 200);
        assert!(has_dark, "expected text pixels to be darker than white background");
    }
}
