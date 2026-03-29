//! ferrox-layout — layout engine
//!
//! Responsible for:
//!   - Taking the styled DOM tree and computing pixel positions for every node
//!   - Producing a flat list of LayoutBox structs the renderer can paint
//!
//! Block elements are laid out with a cursor-based algorithm that respects
//! margin-left, margin-right, padding-left, padding-right, and nests correctly.
//!
//! Inline elements (a, span, strong, em, code, b, i, and bare text) are
//! collected into "inline runs" and laid out left-to-right on the same line,
//! word-wrapping when the line is full.
//!
//! Flex containers delegate to the `taffy` crate for correct flex math.

use ferrox_style::{
    AlignItems, ComputedStyle, Display, FlexDirection, FlexWrap, Float, JustifyContent, Length,
    LineHeight, ListStyleType, Overflow, Position, TextAlign, Visibility,
};
use std::sync::Arc;
use taffy::prelude::*;

// ── Layout box ───────────────────────────────────────────────────────────────

/// A positioned, sized box ready to be painted.
/// One LayoutBox per DOM element that has display != none.
#[derive(Debug, Clone)]
pub struct LayoutBox {
    /// Top-left corner relative to the document origin (px)
    pub x:       f32,
    pub y:       f32,
    pub width:   f32,
    pub height:  f32,

    /// The computed style for this box (colours, font, etc.)
    pub style:   ComputedStyle,

    /// Text content if this is a text node
    pub text:    Option<String>,

    /// Tag name for debugging
    pub tag:     String,

    /// If this box (or any ancestor) is an `<a>` element, the resolved href.
    /// Used by the shell for click-navigation.
    pub href:    Option<String>,

    /// For `<img>` elements: the value of the `src` attribute (unresolved).
    /// The shell resolves + fetches this URL and fills in `image_pixels`.
    pub image_src: Option<String>,

    /// Decoded RGBA pixels for this image box (width × height × 4 bytes).
    /// Set by the shell after fetching + decoding; `None` during layout.
    pub image_pixels: Option<Arc<Vec<u8>>>,
    pub image_w:      u32,
    pub image_h:      u32,

    /// The active clip rectangle inherited from the nearest `overflow:hidden`
    /// ancestor, in document coordinates. `None` means no clipping.
    /// Format: (x, y, width, height)
    pub clip_rect: Option<(f32, f32, f32, f32)>,

    /// CSS `background-image: url(...)` — the unresolved URL.
    pub bg_image_src: Option<String>,
    /// Decoded RGBA pixels for the background image.
    pub bg_image_pixels: Option<Arc<Vec<u8>>>,
    pub bg_image_w: u32,
    pub bg_image_h: u32,
}

impl LayoutBox {
    pub fn right(&self)  -> f32 { self.x + self.width  }
    pub fn bottom(&self) -> f32 { self.y + self.height }
}

// ── Layout context ────────────────────────────────────────────────────────────

/// A float region that content must flow around.
#[derive(Clone)]
struct FloatRegion {
    x:      f32,
    y:      f32,
    width:  f32,
    height: f32,
    side:   Float,
}

/// Mutable state threaded through the layout pass.
struct LayoutCtx {
    /// Current vertical cursor — where the next block starts
    cursor_y:     f32,
    /// Left edge of the current block container (accounts for margin-left + padding-left)
    origin_x:     f32,
    /// Available width inside the current block container
    viewport_w:   f32,
    /// Inherited style from the nearest parent element (for text nodes)
    parent_style: ComputedStyle,
    /// If we are inside an `<a>` element, its href
    current_href: Option<String>,
    /// Active clip rectangle from the nearest overflow:hidden ancestor.
    /// Format: (x, y, w, h) in document coordinates. None = no clip.
    clip_rect:    Option<(f32, f32, f32, f32)>,
    /// Active float regions that content must flow around.
    floats:       Vec<FloatRegion>,
    /// Counter for ordered list items (reset on entering <ol>)
    list_item_counter: u32,
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Lay out a styled DOM tree into a flat list of LayoutBoxes.
pub fn layout(
    node:           &ferrox_dom::Node,
    stylesheet:     &ferrox_style::Stylesheet,
    viewport_width: f32,
) -> Vec<LayoutBox> {
    let mut ctx = LayoutCtx {
        cursor_y:     0.0,
        origin_x:     0.0,
        viewport_w:   viewport_width,
        parent_style: ComputedStyle::default(),
        current_href: None,
        clip_rect:    None,
        floats:       Vec::new(),
        list_item_counter: 0,
    };
    let mut boxes = Vec::new();
    layout_node(node, stylesheet, &mut ctx, &mut boxes);
    boxes
}

// ── Node dispatch ─────────────────────────────────────────────────────────────

fn layout_node(
    node:       &ferrox_dom::Node,
    stylesheet: &ferrox_style::Stylesheet,
    ctx:        &mut LayoutCtx,
    out:        &mut Vec<LayoutBox>,
) {
    match node {
        ferrox_dom::Node::Document(children) => {
            for child in children {
                layout_node(child, stylesheet, ctx, out);
            }
        }

        ferrox_dom::Node::Element { tag, attrs, children, .. } => {
            match tag.as_str() {
                "script" | "style" | "head" | "noscript" | "template" => return,
                _ => {}
            }

            let class_attr = attrs.iter()
                .find(|(k, _)| k == "class")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            let classes: Vec<&str> = class_attr.split_whitespace().collect();
            let id = attrs.iter()
                .find(|(k, _)| k == "id")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");

            let style = ferrox_style::compute_style(tag, &classes, id, &ctx.parent_style, stylesheet);

            if style.display == Display::None { return; }
            if style.visibility == Visibility::Hidden || style.visibility == Visibility::Collapse { return; }

            // position:absolute / position:fixed take elements out of normal flow.
            // We don't implement a stacking context yet, so just skip them — rendering
            // them in flow produces the overlapping nav-sidebar artifact seen on Wikipedia.
            if style.position == Position::Absolute || style.position == Position::Fixed { return; }

            // ── Float ───────────────────────────────────────────────────────
            if style.float != Float::None {
                layout_float(tag, children, style, stylesheet, ctx, out);
                return;
            }

            // Track anchor href
            let saved_href = ctx.current_href.clone();
            if tag == "a" {
                if let Some((_, href)) = attrs.iter().find(|(k, _)| k == "href") {
                    if !href.is_empty() {
                        ctx.current_href = Some(href.clone());
                    }
                }
            }

            // ── <img> ────────────────────────────────────────────────────────
            if tag == "img" {
                let src = attrs.iter().find(|(k, _)| k == "src").map(|(_, v)| v.clone());

                // Intrinsic size: explicit width/height attrs take priority,
                // then CSS width/height, then a sensible default.
                let attr_w = attrs.iter().find(|(k, _)| k == "width")
                    .and_then(|(_, v)| v.parse::<f32>().ok());
                let attr_h = attrs.iter().find(|(k, _)| k == "height")
                    .and_then(|(_, v)| v.parse::<f32>().ok());

                let w = match (attr_w, &style.width) {
                    (Some(aw), _)          => aw.min(ctx.viewport_w),
                    (_, Length::Px(px))    => (*px).min(ctx.viewport_w),
                    _                      => ctx.viewport_w,
                };
                let h = match (attr_h, &style.height) {
                    (Some(ah), _)          => ah,
                    (_, Length::Px(px))    => *px,
                    _                      => w * 0.5625, // 16:9 aspect-ratio placeholder
                };

                out.push(LayoutBox {
                    x:      ctx.origin_x,
                    y:      ctx.cursor_y,
                    width:  w,
                    height: h,
                    style,
                    text:   None,
                    tag:    "img".into(),
                    href:   ctx.current_href.clone(),
                    image_src:    src,
                    image_pixels: None,
                    image_w:      0,
                    image_h:      0,
                    clip_rect:    ctx.clip_rect,
                    bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
                });

                ctx.cursor_y += h;
                ctx.current_href = saved_href;
                return;
            }

            match style.display {
                Display::Flex              => layout_flex(tag, children, style, stylesheet, ctx, out),
                Display::Table             => layout_table(tag, children, style, stylesheet, ctx, out),
                Display::Inline            => layout_inline_element(tag, children, style, stylesheet, ctx, out),
                Display::InlineBlock | _   => layout_block(tag, children, style, stylesheet, ctx, out),
            }

            ctx.current_href = saved_href;
        }

        ferrox_dom::Node::Text(text) => {
            // Bare text node inside a block — treated as one inline line
            let trimmed = text.trim();
            if trimmed.is_empty() { return; }

            let font_size   = ctx.parent_style.font_size.max(6.0);
            let line_height = compute_line_height(font_size, ctx.parent_style.line_height);

            out.push(LayoutBox {
                x:      ctx.origin_x,
                y:      ctx.cursor_y,
                width:  ctx.viewport_w,
                height: line_height,
                style:  ctx.parent_style.clone(),
                text:   Some(trimmed.to_string()),
                tag:    "#text".into(),
                href:   ctx.current_href.clone(),
                image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: ctx.clip_rect,
                bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
            });

            ctx.cursor_y += line_height;
        }

        _ => {}
    }
}

// ── Block layout ──────────────────────────────────────────────────────────────

fn layout_block(
    tag:        &str,
    children:   &[ferrox_dom::Node],
    style:      ComputedStyle,
    stylesheet: &ferrox_style::Stylesheet,
    ctx:        &mut LayoutCtx,
    out:        &mut Vec<LayoutBox>,
) {
    let rel_start_idx = out.len();
    let ml = resolve_px(style.margin_left);
    let mr = resolve_px(style.margin_right);
    let mt = resolve_px(style.margin_top);
    let mb = resolve_px(style.margin_bottom);
    let pl = resolve_px(style.padding_left);
    let pr = resolve_px(style.padding_right);
    let pt = resolve_px(style.padding_top);
    let pb = resolve_px(style.padding_bottom);

    // Width: explicit px, or fill available space
    let w_unclamped = match style.width {
        Length::Px(px) => px,
        Length::Auto   => (ctx.viewport_w - ml - mr).max(0.0),
    };
    // Apply max-width / min-width
    let w_max = match style.max_width {
        Length::Px(px) => px,
        Length::Auto   => f32::INFINITY,
    };
    let w_min = match style.min_width {
        Length::Px(px) => px,
        Length::Auto   => 0.0,
    };
    let w = w_unclamped.min(w_max).max(w_min);

    // margin: auto centres a box when both margins are auto and width is constrained
    let leftover = (ctx.viewport_w - w).max(0.0);
    let ml = if matches!(style.margin_left, Length::Auto) && matches!(style.margin_right, Length::Auto) {
        leftover / 2.0
    } else if matches!(style.margin_left, Length::Auto) {
        leftover - mr
    } else {
        ml
    };

    // Outer box x position respects the parent's left edge + margin
    let box_x = ctx.origin_x + ml;

    let start_y = ctx.cursor_y;
    ctx.cursor_y += mt + pt;
    let content_start_y = ctx.cursor_y;

    // Children lay out inside the content area (inside padding)
    let saved_parent  = ctx.parent_style.clone();
    let saved_origin  = ctx.origin_x;
    let saved_vw      = ctx.viewport_w;

    ctx.origin_x  = box_x + pl;
    ctx.viewport_w = (w - pl - pr).max(0.0);
    ctx.parent_style = style.clone();

    // Reset list item counter when entering a list container
    let saved_counter = ctx.list_item_counter;
    if tag == "ul" || tag == "ol" {
        ctx.list_item_counter = 0;
    }

    // Emit list marker for <li> elements
    if tag == "li" {
        let list_type = ctx.parent_style.list_style_type;
        ctx.list_item_counter += 1;
        let marker_text = match list_type {
            ListStyleType::Disc    => "• ".to_string(),
            ListStyleType::Circle  => "◦ ".to_string(),
            ListStyleType::Square  => "▪ ".to_string(),
            ListStyleType::Decimal => format!("{}. ", ctx.list_item_counter),
            ListStyleType::None    => String::new(),
        };
        if !marker_text.is_empty() {
            let font_size = style.font_size.max(6.0);
            let lh = compute_line_height(font_size, style.line_height);
            let marker_w = marker_text.chars().count() as f32 * font_size * 0.55;
            out.push(LayoutBox {
                x: (ctx.origin_x - marker_w).max(0.0),
                y: ctx.cursor_y,
                width: marker_w,
                height: lh,
                style: style.clone(),
                text: Some(marker_text),
                tag: "#text".into(),
                href: None,
                image_src: None, image_pixels: None, image_w: 0, image_h: 0,
                clip_rect: ctx.clip_rect,
                bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
            });
        }
    }

    // If this box clips overflow, push a new clip rect for all descendants.
    let saved_clip   = ctx.clip_rect;
    let clip_idx_start = out.len(); // index of first child box — used to backfill height
    let clips_overflow = style.overflow == Overflow::Hidden
        || style.overflow == Overflow::Scroll
        || style.overflow == Overflow::Auto;
    if clips_overflow {
        let box_y = start_y + mt;
        ctx.clip_rect = Some(match saved_clip {
            None => (box_x, box_y, w, f32::MAX),
            Some((cx, cy, cw, _)) => {
                let ix = box_x.max(cx);
                let iy = box_y.max(cy);
                let ir = (box_x + w).min(cx + cw);
                (ix, iy, (ir - ix).max(0.0), f32::MAX)
            }
        });
    }

    // Check if all children are inline — if so use inline layout
    if children_are_all_inline(children, stylesheet, &style) {
        layout_inline_children(children, stylesheet, ctx, out);
    } else {
        for child in children {
            layout_node(child, stylesheet, ctx, out);
        }
    }

    ctx.parent_style = saved_parent;
    ctx.origin_x     = saved_origin;
    ctx.viewport_w   = saved_vw;
    ctx.clip_rect    = saved_clip;
    if tag == "ul" || tag == "ol" {
        ctx.list_item_counter = saved_counter;
    }

    ctx.cursor_y += pb;

    let h = match style.height {
        Length::Px(px) => px,
        Length::Auto   => (ctx.cursor_y - content_start_y).max(0.0),
    };

    // Backfill the real height into clip_rects of all child boxes emitted
    // while this overflow:hidden container was active.
    if clips_overflow {
        let box_y = start_y + mt;
        for child_box in &mut out[clip_idx_start..] {
            if let Some((cx, cy, cw, _)) = child_box.clip_rect {
                // Only update entries that were set by this container (same origin)
                if cx == box_x && cy == box_y {
                    child_box.clip_rect = Some((cx, cy, cw, h));
                }
            }
        }
    }

    let bg_src = style.background_image.clone();
    out.push(LayoutBox {
        x:      box_x,
        y:      start_y + mt,
        width:  w,
        height: h,
        style:  style.clone(),
        text:   None,
        tag:    tag.to_string(),
        href:   ctx.current_href.clone(),
        image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: ctx.clip_rect,
        bg_image_src: bg_src, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
    });

    apply_relative_offset(out, rel_start_idx, &style);

    ctx.cursor_y += mb;
}

// ── Inline layout ─────────────────────────────────────────────────────────────

/// Returns true if a node is inline (text node or display:inline element).
fn is_inline(node: &ferrox_dom::Node, stylesheet: &ferrox_style::Stylesheet, parent: &ComputedStyle) -> bool {
    match node {
        ferrox_dom::Node::Text(t) => !t.trim().is_empty(),
        ferrox_dom::Node::Element { tag, attrs, .. } => {
            match tag.as_str() {
                "script" | "style" | "head" | "noscript" | "template" => false,
                _ => {
                    let class_attr = attrs.iter().find(|(k,_)| k=="class").map(|(_,v)| v.as_str()).unwrap_or("");
                    let classes: Vec<&str> = class_attr.split_whitespace().collect();
                    let id = attrs.iter().find(|(k,_)| k=="id").map(|(_,v)| v.as_str()).unwrap_or("");
                    let s = ferrox_style::compute_style(tag, &classes, id, parent, stylesheet);
                    s.display == Display::Inline
                        && s.position != Position::Absolute
                        && s.position != Position::Fixed
                }
            }
        }
        _ => false,
    }
}

/// True when ALL visible children are inline (so we can run inline layout).
fn children_are_all_inline(
    children:   &[ferrox_dom::Node],
    stylesheet: &ferrox_style::Stylesheet,
    parent:     &ComputedStyle,
) -> bool {
    let visible: Vec<&ferrox_dom::Node> = children.iter().filter(|n| match n {
        ferrox_dom::Node::Text(t) => !t.trim().is_empty(),
        ferrox_dom::Node::Element { tag, .. } => !matches!(
            tag.as_str(), "script"|"style"|"head"|"noscript"|"template"
        ),
        _ => false,
    }).collect();

    !visible.is_empty() && visible.iter().all(|n| is_inline(n, stylesheet, parent))
}

/// An inline segment: a piece of text with its style and optional href.
struct InlineSegment {
    text:  String,
    style: ComputedStyle,
    href:  Option<String>,
}

/// Flatten an element's children into inline segments, recursing into inline elements.
fn collect_inline_segments(
    children:     &[ferrox_dom::Node],
    stylesheet:   &ferrox_style::Stylesheet,
    parent_style: &ComputedStyle,
    current_href: &Option<String>,
    out:          &mut Vec<InlineSegment>,
) {
    for node in children {
        match node {
            ferrox_dom::Node::Text(t) => {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    out.push(InlineSegment {
                        text:  trimmed.to_string(),
                        style: parent_style.clone(),
                        href:  current_href.clone(),
                    });
                }
            }
            ferrox_dom::Node::Element { tag, attrs, children: sub, .. } => {
                match tag.as_str() {
                    "script"|"style"|"head"|"noscript"|"template" => continue,
                    _ => {}
                }
                let class_attr = attrs.iter().find(|(k,_)| k=="class").map(|(_,v)| v.as_str()).unwrap_or("");
                let classes: Vec<&str> = class_attr.split_whitespace().collect();
                let id = attrs.iter().find(|(k,_)| k=="id").map(|(_,v)| v.as_str()).unwrap_or("");
                let child_style = ferrox_style::compute_style(tag, &classes, id, parent_style, stylesheet);
                if child_style.display == Display::None { continue; }

                let child_href = if tag == "a" {
                    attrs.iter().find(|(k,_)| k=="href")
                        .map(|(_,v)| v.clone())
                        .filter(|v| !v.is_empty())
                        .or_else(|| current_href.clone())
                } else {
                    current_href.clone()
                };

                collect_inline_segments(sub, stylesheet, &child_style, &child_href, out);
            }
            _ => {}
        }
    }
}

/// Lay out a list of inline segments onto lines, emitting LayoutBoxes.
/// Uses simple character-width estimation (font_size * 0.55 per char).
fn layout_inline_children(
    children:   &[ferrox_dom::Node],
    stylesheet: &ferrox_style::Stylesheet,
    ctx:        &mut LayoutCtx,
    out:        &mut Vec<LayoutBox>,
) {
    let mut segments: Vec<InlineSegment> = Vec::new();
    collect_inline_segments(children, stylesheet, &ctx.parent_style, &ctx.current_href, &mut segments);

    if segments.is_empty() { return; }

    let text_align = ctx.parent_style.text_align;
    let base_font  = ctx.parent_style.font_size.max(6.0);
    let base_lh    = compute_line_height(base_font, ctx.parent_style.line_height);
    let (float_left, float_avail) = float_adjusted_line(ctx, ctx.cursor_y, base_lh);
    let mut avail_w  = if float_avail < ctx.viewport_w { float_avail } else { ctx.viewport_w };
    let mut line_x   = if float_avail < ctx.viewport_w { float_left } else { ctx.origin_x };
    let mut line_y   = ctx.cursor_y;
    let mut run_text = String::new();
    let mut run_style: Option<ComputedStyle> = None;
    let mut run_href:  Option<String> = None;
    let mut run_x     = ctx.origin_x;
    let mut line_h    = 0.0f32;
    // index into `out` where the current line's first box was pushed
    let mut line_start_idx = out.len();

    // Shift all boxes in the current line right by `offset` for text-align.
    let align_line = |out: &mut Vec<LayoutBox>, line_start: usize, line_end_x: f32,
                      origin_x: f32, avail_w: f32, align: TextAlign| {
        let used_w = line_end_x - origin_x;
        let offset = match align {
            TextAlign::Center  => ((avail_w - used_w) / 2.0).max(0.0),
            TextAlign::Right   => (avail_w - used_w).max(0.0),
            _                  => 0.0,
        };
        if offset > 0.0 {
            for b in &mut out[line_start..] {
                b.x += offset;
            }
        }
    };

    let flush_run = |run_text: &mut String,
                     run_style: &mut Option<ComputedStyle>,
                     run_href:  &mut Option<String>,
                     run_x:     f32,
                     line_y:    f32,
                     out:       &mut Vec<LayoutBox>| {
        let text = run_text.trim().to_string();
        if text.is_empty() { run_text.clear(); return; }
        if let Some(sty) = run_style.take() {
            let font_size   = sty.font_size.max(6.0);
            let lh          = compute_line_height(font_size, sty.line_height);
            let char_w      = font_size * 0.55;
            let w           = text.chars().count() as f32 * char_w;
            out.push(LayoutBox {
                x: run_x, y: line_y,
                width: w, height: lh,
                style: sty,
                text:  Some(text),
                tag:   "#text".into(),
                href:  run_href.take(),
                image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: ctx.clip_rect,
                bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
            });
        }
        run_text.clear();
    };

    for seg in &segments {
        let font_size = seg.style.font_size.max(6.0);
        let lh        = compute_line_height(font_size, seg.style.line_height);
        let char_w    = font_size * 0.55;
        line_h        = line_h.max(lh);

        let words: Vec<&str> = seg.text.split_whitespace().collect();
        for (wi, word) in words.iter().enumerate() {
            let word_w      = word.chars().count() as f32 * char_w;
            let needs_space = if run_text.is_empty() { 0.0 } else { char_w };
            let fits        = line_x - ctx.origin_x + needs_space + word_w <= avail_w + 0.5;

            let style_changed = run_style.as_ref()
                .map(|s| s.font_size != seg.style.font_size
                    || s.font_weight != seg.style.font_weight
                    || s.color != seg.style.color)
                .unwrap_or(false)
                || run_href != seg.href;

            if !fits || style_changed {
                flush_run(&mut run_text, &mut run_style, &mut run_href, run_x, line_y, out);

                if !fits {
                    // Apply text-align to completed line then wrap
                    align_line(out, line_start_idx, line_x, ctx.origin_x, avail_w, text_align);
                    line_start_idx = out.len();
                    line_y  += line_h;
                    // Recalculate available width for new line (floats may end)
                    let (fl, fa) = float_adjusted_line(ctx, line_y, lh);
                    avail_w = if fa < ctx.viewport_w { fa } else { ctx.viewport_w };
                    line_x  = if fa < ctx.viewport_w { fl } else { ctx.origin_x };
                    line_h  = lh;
                }

                run_x = line_x;
            }

            if run_style.is_none() {
                run_style = Some(seg.style.clone());
                run_href  = seg.href.clone();
                run_x     = line_x;
            }
            if !run_text.is_empty() { run_text.push(' '); }
            run_text.push_str(word);

            let advance = if wi == 0 && run_text.len() == word.len() { word_w }
                          else { char_w + word_w };
            line_x += advance;
        }
    }

    // Flush final run + align final line
    flush_run(&mut run_text, &mut run_style, &mut run_href, run_x, line_y, out);
    align_line(out, line_start_idx, line_x, ctx.origin_x, avail_w, text_align);

    ctx.cursor_y = line_y + line_h;
}

/// Called when an element with display:inline is encountered inside a mixed
/// block/inline context.  We just collect its text content and emit it inline.
fn layout_inline_element(
    _tag:       &str,
    children:   &[ferrox_dom::Node],
    style:      ComputedStyle,
    stylesheet: &ferrox_style::Stylesheet,
    ctx:        &mut LayoutCtx,
    out:        &mut Vec<LayoutBox>,
) {
    // Inline elements inside a block that wasn't fully-inline are rare
    // (mixed content).  Fall back to treating them as a mini block line.
    let saved_parent = ctx.parent_style.clone();
    ctx.parent_style = style;
    for child in children {
        layout_node(child, stylesheet, ctx, out);
    }
    ctx.parent_style = saved_parent;
}

// ── Table layout ──────────────────────────────────────────────────────────

fn layout_table(
    tag:        &str,
    children:   &[ferrox_dom::Node],
    style:      ComputedStyle,
    stylesheet: &ferrox_style::Stylesheet,
    ctx:        &mut LayoutCtx,
    out:        &mut Vec<LayoutBox>,
) {
    let ml = resolve_px(style.margin_left);
    let mr = resolve_px(style.margin_right);
    let mt = resolve_px(style.margin_top);
    let mb = resolve_px(style.margin_bottom);
    let pt = resolve_px(style.padding_top);
    let pb = resolve_px(style.padding_bottom);
    let pl = resolve_px(style.padding_left);
    let pr = resolve_px(style.padding_right);

    let table_x = ctx.origin_x + ml;
    let table_w = match style.width {
        Length::Px(px) => px,
        Length::Auto   => (ctx.viewport_w - ml - mr).max(0.0),
    };

    let start_y = ctx.cursor_y + mt;

    // Collect all <tr> nodes (direct or inside thead/tbody/tfoot)
    let mut row_nodes: Vec<&ferrox_dom::Node> = Vec::new();
    for child in children {
        match child {
            ferrox_dom::Node::Element { tag: ctag, children: sub, .. }
                if ctag == "thead" || ctag == "tbody" || ctag == "tfoot" =>
            {
                for sc in sub {
                    if let ferrox_dom::Node::Element { tag: st, .. } = sc {
                        if st == "tr" { row_nodes.push(sc); }
                    }
                }
            }
            ferrox_dom::Node::Element { tag: ctag, .. } if ctag == "tr" => {
                row_nodes.push(child);
            }
            _ => {}
        }
    }

    // Determine column count
    let num_cols = row_nodes.iter().map(|rn| {
        if let ferrox_dom::Node::Element { children: cells, .. } = rn {
            cells.iter().filter(|c| matches!(c,
                ferrox_dom::Node::Element { tag, .. } if tag == "td" || tag == "th"
            )).count()
        } else { 0 }
    }).max().unwrap_or(0);

    if num_cols == 0 {
        layout_block(tag, children, style, stylesheet, ctx, out);
        return;
    }

    let content_w = (table_w - pl - pr).max(0.0);
    let col_w = content_w / num_cols as f32;

    let mut cursor_y = start_y + pt;

    for row_node in &row_nodes {
        if let ferrox_dom::Node::Element { tag: rtag, attrs: rattrs, children: rcells, .. } = row_node {
            let rclass = rattrs.iter().find(|(k,_)| k=="class").map(|(_,v)| v.as_str()).unwrap_or("");
            let rclasses: Vec<&str> = rclass.split_whitespace().collect();
            let rid = rattrs.iter().find(|(k,_)| k=="id").map(|(_,v)| v.as_str()).unwrap_or("");
            let row_style = ferrox_style::compute_style(rtag, &rclasses, rid, &style, stylesheet);

            let mut row_h = 0.0f32;
            let cell_start_idx = out.len();
            let mut col_idx = 0usize;

            for cell_node in rcells {
                if let ferrox_dom::Node::Element { tag: ctag, attrs: cattrs, children: cell_children, .. } = cell_node {
                    if ctag != "td" && ctag != "th" { continue; }

                    let cc = cattrs.iter().find(|(k,_)| k=="class").map(|(_,v)| v.as_str()).unwrap_or("");
                    let ccl: Vec<&str> = cc.split_whitespace().collect();
                    let cid = cattrs.iter().find(|(k,_)| k=="id").map(|(_,v)| v.as_str()).unwrap_or("");
                    let cell_style = ferrox_style::compute_style(ctag, &ccl, cid, &row_style, stylesheet);

                    let cell_x = table_x + pl + col_idx as f32 * col_w;
                    let cell_pt = resolve_px(cell_style.padding_top);
                    let cell_pb = resolve_px(cell_style.padding_bottom);
                    let cell_pl = resolve_px(cell_style.padding_left);
                    let cell_pr = resolve_px(cell_style.padding_right);
                    let cell_content_w = (col_w - cell_pl - cell_pr).max(0.0);

                    let mut cell_ctx = LayoutCtx {
                        cursor_y:    cursor_y + cell_pt,
                        origin_x:    cell_x + cell_pl,
                        viewport_w:  cell_content_w,
                        parent_style: cell_style.clone(),
                        current_href: ctx.current_href.clone(),
                        clip_rect:   ctx.clip_rect,
                        floats:      Vec::new(),
                        list_item_counter: 0,
                    };

                    for cc in cell_children {
                        layout_node(cc, stylesheet, &mut cell_ctx, out);
                    }

                    let cell_h = (cell_ctx.cursor_y - (cursor_y + cell_pt) + cell_pt + cell_pb).max(0.0);
                    row_h = row_h.max(cell_h);

                    out.push(LayoutBox {
                        x: cell_x, y: cursor_y,
                        width: col_w, height: cell_h,
                        style: cell_style, text: None, tag: ctag.clone(),
                        href: ctx.current_href.clone(),
                        image_src: None, image_pixels: None, image_w: 0, image_h: 0,
                        clip_rect: ctx.clip_rect,
                        bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
                    });

                    col_idx += 1;
                }
            }

            // Backfill cell heights to match the tallest cell
            for b in &mut out[cell_start_idx..] {
                if b.tag == "td" || b.tag == "th" {
                    b.height = row_h;
                }
            }

            cursor_y += row_h;
        }
    }

    cursor_y += pb;

    let table_h = match style.height {
        Length::Px(px) => px,
        Length::Auto   => cursor_y - start_y,
    };

    out.push(LayoutBox {
        x: table_x, y: start_y,
        width: table_w, height: table_h,
        style, text: None, tag: tag.to_string(),
        href: ctx.current_href.clone(),
        image_src: None, image_pixels: None, image_w: 0, image_h: 0,
        clip_rect: ctx.clip_rect,
        bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
    });

    ctx.cursor_y = start_y + table_h + mb;
}

// ── Flex layout ───────────────────────────────────────────────────────────────

fn layout_flex(
    tag:        &str,
    children:   &[ferrox_dom::Node],
    style:      ComputedStyle,
    stylesheet: &ferrox_style::Stylesheet,
    ctx:        &mut LayoutCtx,
    out:        &mut Vec<LayoutBox>,
) {
    let ml = resolve_px(style.margin_left);
    let mr = resolve_px(style.margin_right);
    let mt = resolve_px(style.margin_top);
    let mb = resolve_px(style.margin_bottom);
    let pt = resolve_px(style.padding_top);
    let pb = resolve_px(style.padding_bottom);
    let pl = resolve_px(style.padding_left);
    let pr = resolve_px(style.padding_right);
    let gap_px = resolve_px(style.gap);

    let container_x = ctx.origin_x + ml;
    let container_w = match style.width {
        Length::Px(px) => px,
        Length::Auto   => (ctx.viewport_w - ml - mr).max(0.0),
    };
    let container_y = ctx.cursor_y + mt;

    // ── Collect visible flex children ──────────────────────────────────────
    struct FlexChild {
        node_idx: usize,
        style:    ComputedStyle,
        tag:      String,
        is_text:  bool,
    }

    let mut flex_children: Vec<FlexChild> = Vec::new();
    for (i, child) in children.iter().enumerate() {
        match child {
            ferrox_dom::Node::Element { tag: ctag, attrs, .. } => {
                match ctag.as_str() {
                    "script" | "style" | "head" | "noscript" | "template" => continue,
                    _ => {}
                }
                let class_attr = attrs.iter()
                    .find(|(k, _)| k == "class")
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("");
                let classes: Vec<&str> = class_attr.split_whitespace().collect();
                let id = attrs.iter()
                    .find(|(k, _)| k == "id")
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("");
                let child_style = ferrox_style::compute_style(ctag, &classes, id, &style, stylesheet);
                if child_style.display != Display::None {
                    flex_children.push(FlexChild {
                        node_idx: i,
                        style:    child_style,
                        tag:      ctag.clone(),
                        is_text:  false,
                    });
                }
            }
            ferrox_dom::Node::Text(t) => {
                if !t.trim().is_empty() {
                    flex_children.push(FlexChild {
                        node_idx: i,
                        style:    style.clone(),
                        tag:      "#text".into(),
                        is_text:  true,
                    });
                }
            }
            _ => {}
        }
    }

    if flex_children.is_empty() {
        let h = resolve_px(style.height);
        out.push(LayoutBox {
            x: container_x, y: container_y,
            width: container_w, height: h,
            style, text: None, tag: tag.to_string(),
            href: ctx.current_href.clone(),
            image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: ctx.clip_rect,
            bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
        });
        ctx.cursor_y = container_y + h + mb;
        return;
    }

    // ── Build taffy tree ──────────────────────────────────────────────────
    let mut taffy: TaffyTree<()> = TaffyTree::new();

    let child_nodes: Vec<NodeId> = flex_children.iter().map(|fc| {
        let basis = match fc.style.flex_basis {
            Length::Px(px) => Dimension::Length(px),
            Length::Auto   => Dimension::Auto,
        };
        let (cw, ch) = match (&fc.style.width, &fc.style.height) {
            (Length::Px(w), Length::Px(h)) => (Dimension::Length(*w), Dimension::Length(*h)),
            (Length::Px(w), Length::Auto)  => (Dimension::Length(*w), Dimension::Auto),
            (Length::Auto,  Length::Px(h)) => (Dimension::Auto,       Dimension::Length(*h)),
            (Length::Auto,  Length::Auto)  => (Dimension::Auto,       Dimension::Auto),
        };
        let child_style = Style {
            flex_grow:   fc.style.flex_grow,
            flex_shrink: fc.style.flex_shrink,
            flex_basis:  basis,
            size: taffy::geometry::Size { width: cw, height: ch },
            margin: Rect {
                left:   length_to_lpr(fc.style.margin_left).into(),
                right:  length_to_lpr(fc.style.margin_right).into(),
                top:    length_to_lpr(fc.style.margin_top).into(),
                bottom: length_to_lpr(fc.style.margin_bottom).into(),
            },
            padding: Rect {
                left:   length_to_lpr(fc.style.padding_left),
                right:  length_to_lpr(fc.style.padding_right),
                top:    length_to_lpr(fc.style.padding_top),
                bottom: length_to_lpr(fc.style.padding_bottom),
            },
            ..Style::default()
        };
        taffy.new_leaf(child_style).unwrap()
    }).collect();

    let container_style = Style {
        display: taffy::style::Display::Flex,
        flex_direction: match style.flex_direction {
            FlexDirection::Row           => taffy::style::FlexDirection::Row,
            FlexDirection::RowReverse    => taffy::style::FlexDirection::RowReverse,
            FlexDirection::Column        => taffy::style::FlexDirection::Column,
            FlexDirection::ColumnReverse => taffy::style::FlexDirection::ColumnReverse,
        },
        flex_wrap: match style.flex_wrap {
            FlexWrap::NoWrap      => taffy::style::FlexWrap::NoWrap,
            FlexWrap::Wrap        => taffy::style::FlexWrap::Wrap,
            FlexWrap::WrapReverse => taffy::style::FlexWrap::WrapReverse,
        },
        align_items: Some(match style.align_items {
            AlignItems::Stretch   => taffy::style::AlignItems::Stretch,
            AlignItems::FlexStart => taffy::style::AlignItems::FlexStart,
            AlignItems::FlexEnd   => taffy::style::AlignItems::FlexEnd,
            AlignItems::Center    => taffy::style::AlignItems::Center,
            AlignItems::Baseline  => taffy::style::AlignItems::Baseline,
        }),
        justify_content: Some(match style.justify_content {
            JustifyContent::FlexStart    => taffy::style::JustifyContent::FlexStart,
            JustifyContent::FlexEnd      => taffy::style::JustifyContent::FlexEnd,
            JustifyContent::Center       => taffy::style::JustifyContent::Center,
            JustifyContent::SpaceBetween => taffy::style::JustifyContent::SpaceBetween,
            JustifyContent::SpaceAround  => taffy::style::JustifyContent::SpaceAround,
            JustifyContent::SpaceEvenly  => taffy::style::JustifyContent::SpaceEvenly,
        }),
        gap: taffy::geometry::Size {
            width:  LengthPercentage::Length(gap_px),
            height: LengthPercentage::Length(gap_px),
        },
        size: taffy::geometry::Size {
            width:  Dimension::Length(container_w),
            height: match style.height {
                Length::Px(h) => Dimension::Length(h),
                Length::Auto  => Dimension::Auto,
            },
        },
        padding: Rect {
            left:   LengthPercentage::Length(pl),
            right:  LengthPercentage::Length(pr),
            top:    LengthPercentage::Length(pt),
            bottom: LengthPercentage::Length(pb),
        },
        ..Style::default()
    };

    let container_node = taffy.new_with_children(container_style, &child_nodes).unwrap();

    taffy.compute_layout(
        container_node,
        taffy::geometry::Size {
            width:  AvailableSpace::Definite(container_w),
            height: AvailableSpace::MaxContent,
        },
    ).unwrap();

    let container_layout = taffy.layout(container_node).unwrap();
    let container_h = container_layout.size.height;

    out.push(LayoutBox {
        x:      container_x,
        y:      container_y,
        width:  container_w,
        height: container_h,
        style:  style.clone(),
        text:   None,
        tag:    tag.to_string(),
        href:   ctx.current_href.clone(),
        image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: ctx.clip_rect,
        bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
    });

    for (fc, &child_node) in flex_children.iter().zip(child_nodes.iter()) {
        let cl = taffy.layout(child_node).unwrap();
        let cx = container_x + cl.location.x;
        let cy = container_y + cl.location.y;
        let cw = cl.size.width;
        let ch = cl.size.height;

        if fc.is_text {
            if let ferrox_dom::Node::Text(t) = &children[fc.node_idx] {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    out.push(LayoutBox {
                        x: cx, y: cy,
                        width: cw.max(ctx.viewport_w),
                        height: ch.max(fc.style.font_size * 1.4),
                        style: fc.style.clone(),
                        text:  Some(trimmed.to_string()),
                        tag:   "#text".into(),
                        href:  ctx.current_href.clone(),
                        image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: ctx.clip_rect,
                        bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
                    });
                }
            }
        } else if let ferrox_dom::Node::Element {
            tag: child_tag, attrs: child_attrs, children: grandchildren, ..
        } = &children[fc.node_idx] {
            let child_href = if child_tag == "a" {
                child_attrs.iter().find(|(k, _)| k == "href")
                    .map(|(_, v)| v.clone())
                    .filter(|v| !v.is_empty())
                    .or_else(|| ctx.current_href.clone())
            } else {
                ctx.current_href.clone()
            };

            out.push(LayoutBox {
                x: cx, y: cy,
                width: cw, height: ch,
                style: fc.style.clone(),
                text:  None,
                tag:   fc.tag.clone(),
                href:  child_href.clone(),
                image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: ctx.clip_rect,
                bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
            });

            let mut child_ctx = LayoutCtx {
                cursor_y:     cy + resolve_px(fc.style.padding_top),
                origin_x:     cx + resolve_px(fc.style.padding_left),
                viewport_w:   (cw - resolve_px(fc.style.padding_left) - resolve_px(fc.style.padding_right)).max(0.0),
                parent_style: fc.style.clone(),
                current_href: child_href,
                clip_rect:    ctx.clip_rect,
                floats:       Vec::new(),
                list_item_counter: 0,
            };
            for gc in grandchildren {
                layout_node(gc, stylesheet, &mut child_ctx, out);
            }
        }
    }

    ctx.cursor_y = container_y + container_h + mb;
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Lay out a floated element: position it to the left or right edge, record
/// the region so subsequent content flows around it.
fn layout_float(
    tag:        &str,
    children:   &[ferrox_dom::Node],
    style:      ComputedStyle,
    stylesheet: &ferrox_style::Stylesheet,
    ctx:        &mut LayoutCtx,
    out:        &mut Vec<LayoutBox>,
) {
    let float_side = style.float;
    let ml = resolve_px(style.margin_left);
    let mr = resolve_px(style.margin_right);
    let mt = resolve_px(style.margin_top);
    let mb = resolve_px(style.margin_bottom);
    let pl = resolve_px(style.padding_left);
    let pr = resolve_px(style.padding_right);
    let pt = resolve_px(style.padding_top);
    let pb = resolve_px(style.padding_bottom);

    let w = match style.width {
        Length::Px(px) => px,
        Length::Auto   => ctx.viewport_w * 0.5, // float without explicit width gets half
    };

    let float_y = ctx.cursor_y + mt;
    let float_x = match float_side {
        Float::Left  => ctx.origin_x + ml,
        Float::Right => (ctx.origin_x + ctx.viewport_w - w - mr).max(ctx.origin_x),
        Float::None  => ctx.origin_x, // shouldn't happen
    };

    // Lay out children inside the float
    let saved_parent = ctx.parent_style.clone();
    let saved_origin = ctx.origin_x;
    let saved_vw     = ctx.viewport_w;
    let saved_cursor = ctx.cursor_y;

    ctx.origin_x    = float_x + pl;
    ctx.viewport_w  = (w - pl - pr).max(0.0);
    ctx.cursor_y    = float_y + pt;
    ctx.parent_style = style.clone();

    for child in children {
        layout_node(child, stylesheet, ctx, out);
    }

    let content_h = (ctx.cursor_y - (float_y + pt)).max(0.0);
    let h = match style.height {
        Length::Px(px) => px,
        Length::Auto   => content_h + pt + pb,
    };

    ctx.parent_style = saved_parent;
    ctx.origin_x     = saved_origin;
    ctx.viewport_w   = saved_vw;
    ctx.cursor_y     = saved_cursor; // floats don't advance the cursor

    out.push(LayoutBox {
        x: float_x, y: float_y,
        width: w, height: h,
        style: style.clone(),
        text: None, tag: tag.to_string(),
        href: ctx.current_href.clone(),
        image_src: None, image_pixels: None, image_w: 0, image_h: 0, clip_rect: ctx.clip_rect,
        bg_image_src: None, bg_image_pixels: None, bg_image_w: 0, bg_image_h: 0,
    });

    ctx.floats.push(FloatRegion {
        x: float_x, y: float_y,
        width: w + ml + mr,
        height: h + mt + mb,
        side: float_side,
    });
}

/// Compute available width and x-offset at a given y, accounting for active floats.
/// Returns (left_edge, available_width).
fn float_adjusted_line(ctx: &LayoutCtx, y: f32, line_h: f32) -> (f32, f32) {
    let mut left_edge = ctx.origin_x;
    let mut right_edge = ctx.origin_x + ctx.viewport_w;
    for fr in &ctx.floats {
        // Check vertical overlap
        if y + line_h > fr.y && y < fr.y + fr.height {
            match fr.side {
                Float::Left  => {
                    let float_right = fr.x + fr.width;
                    if float_right > left_edge {
                        left_edge = float_right;
                    }
                }
                Float::Right => {
                    if fr.x < right_edge {
                        right_edge = fr.x;
                    }
                }
                Float::None => {}
            }
        }
    }
    (left_edge, (right_edge - left_edge).max(0.0))
}

/// Apply position:relative offset to all boxes emitted after `start_idx`.
fn apply_relative_offset(boxes: &mut [LayoutBox], start_idx: usize, style: &ComputedStyle) {
    if style.position != Position::Relative { return; }
    let dx = match (style.left, style.right) {
        (Length::Px(l), _)          => l,
        (Length::Auto, Length::Px(r)) => -r,
        _                           => 0.0,
    };
    let dy = match (style.top, style.bottom) {
        (Length::Px(t), _)           => t,
        (Length::Auto, Length::Px(b)) => -b,
        _                            => 0.0,
    };
    if dx == 0.0 && dy == 0.0 { return; }
    for b in &mut boxes[start_idx..] {
        b.x += dx;
        b.y += dy;
    }
}

fn resolve_px(length: Length) -> f32 {
    match length {
        Length::Px(v) => v,
        Length::Auto  => 0.0,
    }
}

fn compute_line_height(font_size: f32, lh: LineHeight) -> f32 {
    match lh {
        LineHeight::Normal        => font_size * 1.4,
        LineHeight::Multiplier(m) => font_size * m,
        LineHeight::Px(px)        => px,
    }
}

fn length_to_lpr(length: Length) -> LengthPercentage {
    match length {
        Length::Px(v) => LengthPercentage::Length(v),
        Length::Auto  => LengthPercentage::Length(0.0),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use ferrox_dom::parse;
    use ferrox_style::parse_css;

    #[test]
    fn layout_simple_page() {
        let html = "<html><body><p>Hello world</p></body></html>";
        let tree = parse(html).unwrap();
        let sheet = parse_css("body { display: block; }").unwrap();
        let boxes = layout(&tree, &sheet, 800.0);
        assert!(!boxes.is_empty());
    }

    #[test]
    fn block_respects_margin_left() {
        let html = "<html><body><div id=\"d\">text</div></body></html>";
        let css  = "#d { display: block; margin-left: 40px; width: 200px; }";
        let tree = parse(html).unwrap();
        let sheet = parse_css(css).unwrap();
        let boxes = layout(&tree, &sheet, 800.0);
        let div = boxes.iter().find(|b| b.tag == "div");
        assert!(div.is_some(), "div box missing");
        let div = div.unwrap();
        assert!((div.x - 40.0).abs() < 2.0, "expected x≈40, got {}", div.x);
        assert!((div.width - 200.0).abs() < 2.0, "expected width≈200, got {}", div.width);
    }

    #[test]
    fn inline_links_get_x_offsets() {
        let html = "<html><body><p><a href=\"/a\">Alpha</a> <a href=\"/b\">Beta</a></p></body></html>";
        let css  = "a { display: inline; color: blue; }";
        let tree = parse(html).unwrap();
        let sheet = parse_css(css).unwrap();
        let boxes = layout(&tree, &sheet, 800.0);
        // Both link text boxes should have hrefs
        let linked: Vec<&LayoutBox> = boxes.iter().filter(|b| b.href.is_some()).collect();
        assert!(linked.len() >= 2, "expected 2 linked boxes, got {}", linked.len());
        // Second link should be to the right of the first
        if linked.len() >= 2 {
            assert!(linked[1].x > linked[0].x || linked[1].y > linked[0].y,
                "second link should be after first");
        }
    }

    #[test]
    fn flex_row_produces_side_by_side_boxes() {
        let html = r#"<html><body>
            <div id="container">
                <div id="a"></div>
                <div id="b"></div>
            </div>
        </body></html>"#;
        let css = r#"
            #container { display: flex; flex-direction: row; width: 200px; height: 50px; }
            #a { flex: 1; }
            #b { flex: 1; }
        "#;
        let tree = parse(html).unwrap();
        let sheet = parse_css(css).unwrap();
        let boxes = layout(&tree, &sheet, 800.0);
        let container = boxes.iter().find(|b| b.tag == "div" && b.width == 200.0);
        assert!(container.is_some(), "container box with width=200 not found");
        let child_boxes: Vec<&LayoutBox> = boxes.iter()
            .filter(|b| b.tag == "div" && (b.width - 100.0).abs() < 2.0)
            .collect();
        assert!(child_boxes.len() >= 2, "expected 2 flex children with width≈100");
    }

    #[test]
    fn flex_column_stacks_vertically() {
        let html = r#"<html><body>
            <div id="col">
                <div id="r1"></div>
                <div id="r2"></div>
            </div>
        </body></html>"#;
        let css = r#"
            #col { display: flex; flex-direction: column; width: 300px; }
            #r1  { height: 40px; }
            #r2  { height: 60px; }
        "#;
        let tree = parse(html).unwrap();
        let sheet = parse_css(css).unwrap();
        let boxes = layout(&tree, &sheet, 800.0);
        assert!(!boxes.is_empty());
        let col = boxes.iter().find(|b| b.tag == "div" && b.width == 300.0);
        assert!(col.is_some());
    }
}
