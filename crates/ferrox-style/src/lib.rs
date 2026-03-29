//! ferrox-style — CSS parsing and computed styles
//!
//! Responsible for:
//!   - Parsing CSS text into a list of rules (selector + declarations)
//!   - Matching rules against DOM nodes
//!   - Producing a ComputedStyle for each node
//!
//! Phase 1: supports a small but useful subset of CSS.
//! Phase 2: expand selector matching and add inheritance.

use anyhow::Result;

// ── CSS value types ──────────────────────────────────────────────────────────

/// An RGBA colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const BLACK:       Self = Self { r: 0,   g: 0,   b: 0,   a: 255 };
    pub const WHITE:       Self = Self { r: 255, g: 255, b: 255, a: 255 };
    pub const TRANSPARENT: Self = Self { r: 0,   g: 0,   b: 0,   a: 0   };

    pub fn from_hex(hex: &str) -> Option<Self> {
        let hex = hex.trim_start_matches('#');
        if hex.len() == 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(Self { r, g, b, a: 255 })
        } else {
            None
        }
    }
}

/// A length value — pixels only for Phase 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Length {
    Px(f32),
    Auto,
}

// ── Flex properties ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlexDirection {
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

impl Default for FlexDirection {
    fn default() -> Self { Self::Row }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlexWrap {
    NoWrap,
    Wrap,
    WrapReverse,
}

impl Default for FlexWrap {
    fn default() -> Self { Self::NoWrap }
}

/// Maps to CSS align-items / align-self / justify-content
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignItems {
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    Baseline,
}

impl Default for AlignItems {
    fn default() -> Self { Self::Stretch }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JustifyContent {
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

impl Default for JustifyContent {
    fn default() -> Self { Self::FlexStart }
}

impl Default for Length {
    fn default() -> Self { Self::Auto }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
    Justify,
}

impl Default for TextAlign {
    fn default() -> Self { Self::Left }
}

/// CSS line-height: either a unitless multiplier or a px value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineHeight {
    Normal,          // browser default ~1.2
    Multiplier(f32), // e.g. line-height: 1.5
    Px(f32),         // e.g. line-height: 24px
}

impl Default for LineHeight {
    fn default() -> Self { Self::Normal }
}

// ── Text decoration ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextDecoration {
    #[default]
    None,
    Underline,
    LineThrough,
    Overline,
}

// ── List style ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListStyleType {
    #[default]
    None,
    Disc,
    Circle,
    Square,
    Decimal,
}

// ── Cursor ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Cursor {
    #[default]
    Auto,
    Pointer,
    Default,
    Text,
    Crosshair,
}

// ── Float ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Float {
    #[default]
    None,
    Left,
    Right,
}

// ── Computed style ───────────────────────────────────────────────────────────

/// The resolved style for a single DOM node.
/// All values are concrete — percentages and inheritance already resolved.
///
/// Phase 1 covers the properties you need to paint a basic page.
/// Add more fields here as the engine grows.
#[derive(Debug, Clone)]
pub struct ComputedStyle {
    // Box model
    pub width:          Length,
    pub height:         Length,
    pub margin_top:     Length,
    pub margin_right:   Length,
    pub margin_bottom:  Length,
    pub margin_left:    Length,
    pub padding_top:    Length,
    pub padding_right:  Length,
    pub padding_bottom: Length,
    pub padding_left:   Length,

    // Visual
    pub background_color: Color,
    pub color:            Color,
    pub font_size:        f32,   // px
    pub font_weight:      u16,   // 100-900
    pub display:          Display,

    // Sizing constraints
    pub max_width:        Length,   // Length::Auto means no constraint
    pub min_width:        Length,

    // Text
    pub text_align:       TextAlign,
    pub line_height:      LineHeight,

    // Border
    pub border_top_width:    f32,
    pub border_right_width:  f32,
    pub border_bottom_width: f32,
    pub border_left_width:   f32,
    pub border_color:        Color,
    pub border_radius:       f32,   // px, uniform for all corners

    // Flexbox (only used when display == Flex)
    pub flex_direction:   FlexDirection,
    pub flex_wrap:        FlexWrap,
    pub align_items:      AlignItems,
    pub justify_content:  JustifyContent,
    pub gap:              Length,   // row-gap and column-gap (uniform for Phase 2)
    pub flex_grow:        f32,
    pub flex_shrink:      f32,
    pub flex_basis:       Length,

    // Positioning
    pub position:         Position,
    pub visibility:       Visibility,

    // Overflow
    pub overflow:         Overflow,

    // Compositing
    /// CSS opacity: 0.0 (transparent) → 1.0 (opaque)
    pub opacity: f32,

    /// CSS box-shadow: offset-x, offset-y, blur, spread, color.
    /// None means no shadow.
    pub box_shadow: Option<BoxShadow>,

    // Positioning offsets (used with position: relative)
    pub top:    Length,
    pub right:  Length,
    pub bottom: Length,
    pub left:   Length,

    // Text decoration
    pub text_decoration: TextDecoration,

    // List style
    pub list_style_type: ListStyleType,

    // Cursor
    pub cursor: Cursor,

    // Background image URL
    pub background_image: Option<String>,

    // Per-side border colors (None means use border_color)
    pub border_top_color:    Option<Color>,
    pub border_right_color:  Option<Color>,
    pub border_bottom_color: Option<Color>,
    pub border_left_color:   Option<Color>,

    // Float
    pub float: Float,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxShadow {
    pub offset_x: f32,
    pub offset_y: f32,
    pub blur:     f32,
    pub spread:   f32,
    pub color:    Color,
    pub inset:    bool,
}

/// CSS overflow property (x and y treated uniformly for now).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Overflow {
    #[default]
    Visible,
    Hidden,
    Scroll,
    Auto,
}

impl Default for ComputedStyle {
    fn default() -> Self {
        Self {
            width:            Length::Auto,
            height:           Length::Auto,
            margin_top:       Length::Px(0.0),
            margin_right:     Length::Px(0.0),
            margin_bottom:    Length::Px(0.0),
            margin_left:      Length::Px(0.0),
            padding_top:      Length::Px(0.0),
            padding_right:    Length::Px(0.0),
            padding_bottom:   Length::Px(0.0),
            padding_left:     Length::Px(0.0),
            background_color: Color::TRANSPARENT,
            color:            Color::BLACK,
            font_size:        16.0,
            font_weight:      400,
            display:          Display::Block,
            max_width:        Length::Auto,
            min_width:        Length::Px(0.0),
            text_align:       TextAlign::Left,
            line_height:      LineHeight::Normal,
            border_top_width:    0.0,
            border_right_width:  0.0,
            border_bottom_width: 0.0,
            border_left_width:   0.0,
            border_color:        Color::BLACK,
            border_radius:       0.0,
            flex_direction:   FlexDirection::Row,
            flex_wrap:        FlexWrap::NoWrap,
            align_items:      AlignItems::Stretch,
            justify_content:  JustifyContent::FlexStart,
            gap:              Length::Px(0.0),
            flex_grow:        0.0,
            flex_shrink:      1.0,
            flex_basis:       Length::Auto,
            position:         Position::Static,
            visibility:       Visibility::Visible,
            overflow:         Overflow::Visible,
            opacity:          1.0,
            box_shadow:       None,
            top:              Length::Auto,
            right:            Length::Auto,
            bottom:           Length::Auto,
            left:             Length::Auto,
            text_decoration:  TextDecoration::None,
            list_style_type:  ListStyleType::None,
            cursor:           Cursor::Auto,
            background_image: None,
            border_top_color:    None,
            border_right_color:  None,
            border_bottom_color: None,
            border_left_color:   None,
            float:               Float::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Display {
    Block,
    Inline,
    InlineBlock,
    Flex,
    Table,
    TableRow,
    TableCell,
    None,
}

/// CSS position property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Position {
    #[default]
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

/// CSS visibility property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Visibility {
    #[default]
    Visible,
    Hidden,
    Collapse,
}

// ── CSS rule types ───────────────────────────────────────────────────────────

/// A single CSS declaration: property + value as raw strings.
/// We parse them into ComputedStyle fields when applying to a node.
#[derive(Debug, Clone)]
pub struct Declaration {
    pub property: String,
    pub value:    String,
}

/// A CSS rule: one or more selectors + a list of declarations.
#[derive(Debug, Clone)]
pub struct Rule {
    pub selectors:    Vec<String>,
    pub declarations: Vec<Declaration>,
}

/// The parsed stylesheet.
#[derive(Debug, Default)]
pub struct Stylesheet {
    pub rules: Vec<Rule>,
}

// ── Parser ───────────────────────────────────────────────────────────────────

/// Parse a CSS string into a Stylesheet.
///
/// Phase 1 implementation: a hand-written tokeniser that handles the
/// common case (selector { prop: value; } blocks).
/// Replace with full cssparser integration in Phase 2.
pub fn parse_css(css: &str) -> Result<Stylesheet> {
    let mut rules = Vec::new();
    let mut remaining = css.trim();

    while !remaining.is_empty() {
        // Find the opening brace
        let Some(brace_open) = remaining.find('{') else { break };
        let selector_str = remaining[..brace_open].trim();
        let selectors: Vec<String> = selector_str
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        remaining = &remaining[brace_open + 1..];

        // Find the closing brace
        let Some(brace_close) = remaining.find('}') else { break };
        let decl_str = &remaining[..brace_close];

        let declarations: Vec<Declaration> = decl_str
            .split(';')
            .filter_map(|d| {
                let mut parts = d.splitn(2, ':');
                let property = parts.next()?.trim().to_lowercase();
                let value    = parts.next()?.trim().to_string();
                if property.is_empty() { return None; }
                Some(Declaration { property, value })
            })
            .collect();

        if !selectors.is_empty() {
            rules.push(Rule { selectors, declarations });
        }

        remaining = remaining[brace_close + 1..].trim();
    }

    Ok(Stylesheet { rules })
}

/// Apply a stylesheet to an element, returning its ComputedStyle.
///
/// `tag`       — e.g. `"div"`, `"p"`, `"h1"`
/// `classes`   — list of class names from the `class` attribute (may be empty)
/// `id`        — value of the `id` attribute (may be empty string)
/// `inherited` — the parent's ComputedStyle; inheritable properties start
///               from these values instead of browser defaults.
///
/// CSS-inherited properties (color, font-size, font-weight) flow from parent
/// to child automatically. Non-inherited properties (background, margins,
/// padding) always start from their initial value.
///
/// Selector matching order (lowest → highest specificity, last wins):
///   `*`  →  tag  →  .class  →  #id
pub fn compute_style(
    tag:       &str,
    classes:   &[&str],
    id:        &str,
    inherited: &ComputedStyle,
    stylesheet: &Stylesheet,
) -> ComputedStyle {
    // Start from initial values for non-inherited properties, but seed
    // inheritable properties from the parent.
    let mut style = ComputedStyle {
        color:           inherited.color,
        font_size:       inherited.font_size,
        font_weight:     inherited.font_weight,
        text_decoration: inherited.text_decoration,
        list_style_type: inherited.list_style_type,
        cursor:          inherited.cursor,
        ..ComputedStyle::default()
    };

    // Apply rules in source order; last matching rule wins (no specificity sort yet)
    for rule in &stylesheet.rules {
        for sel in &rule.selectors {
            if selector_matches(sel, tag, classes, id) {
                apply_declarations(&mut style, &rule.declarations);
                break; // only apply once per rule even if multiple selectors match
            }
        }
    }

    style
}

/// Returns true if `selector` matches the element described by tag/classes/id.
/// Supports: `*`, `tag`, `.class`, `#id`, and simple `tag.class` / `tag#id`.
fn selector_matches(selector: &str, tag: &str, classes: &[&str], id: &str) -> bool {
    let sel = selector.trim();
    if sel == "*" { return true; }

    // #id
    if let Some(sel_id) = sel.strip_prefix('#') {
        return !id.is_empty() && id == sel_id;
    }

    // .class
    if let Some(sel_class) = sel.strip_prefix('.') {
        return classes.contains(&sel_class);
    }

    // tag.class  e.g. "p.intro"
    if let Some(dot) = sel.find('.') {
        let (sel_tag, rest) = sel.split_at(dot);
        let sel_class = &rest[1..];
        return sel_tag == tag && classes.contains(&sel_class);
    }

    // tag#id  e.g. "div#header"
    if let Some(hash) = sel.find('#') {
        let (sel_tag, rest) = sel.split_at(hash);
        let sel_id = &rest[1..];
        return sel_tag == tag && !id.is_empty() && id == sel_id;
    }

    // plain tag
    sel == tag
}

fn apply_declarations(style: &mut ComputedStyle, decls: &[Declaration]) {
    for d in decls {
        match d.property.as_str() {
            "background-color" | "background" => {
                if let Some(c) = parse_color(&d.value) {
                    style.background_color = c;
                }
            }
            "color" => {
                if let Some(c) = parse_color(&d.value) {
                    style.color = c;
                }
            }
            "font-size" => {
                if let Some(px) = parse_px(&d.value) {
                    style.font_size = px;
                }
            }
            "font-weight" => {
                if let Ok(w) = d.value.trim().parse::<u16>() {
                    style.font_weight = w;
                }
            }
            "display" => {
                style.display = match d.value.trim() {
                    "block"        => Display::Block,
                    "inline"       => Display::Inline,
                    "inline-block" => Display::InlineBlock,
                    "flex"         | "inline-flex" => Display::Flex,
                    "table"        => Display::Table,
                    "table-row"    => Display::TableRow,
                    "table-cell"   => Display::TableCell,
                    "none"         => Display::None,
                    _              => Display::Block,
                };
            }
            "position" => {
                style.position = match d.value.trim() {
                    "relative" => Position::Relative,
                    "absolute" => Position::Absolute,
                    "fixed"    => Position::Fixed,
                    "sticky"   => Position::Sticky,
                    _          => Position::Static,
                };
            }
            "visibility" => {
                style.visibility = match d.value.trim() {
                    "hidden"   => Visibility::Hidden,
                    "collapse" => Visibility::Collapse,
                    _          => Visibility::Visible,
                };
            }
            "overflow" | "overflow-x" | "overflow-y" => {
                style.overflow = match d.value.trim() {
                    "hidden" => Overflow::Hidden,
                    "scroll" => Overflow::Scroll,
                    "auto"   => Overflow::Auto,
                    _        => Overflow::Visible,
                };
            }
            "opacity" => {
                if let Ok(v) = d.value.trim().parse::<f32>() {
                    style.opacity = v.clamp(0.0, 1.0);
                }
            }
            "box-shadow" => {
                let v = d.value.trim();
                if v == "none" {
                    style.box_shadow = None;
                } else {
                    style.box_shadow = parse_box_shadow(v);
                }
            }
            "width"     => { style.width     = parse_length(&d.value); }
            "height"    => { style.height    = parse_length(&d.value); }
            "max-width" => { style.max_width = parse_length(&d.value); }
            "min-width" => { style.min_width = parse_length(&d.value); }
            "text-align" => {
                style.text_align = match d.value.trim() {
                    "center"  => TextAlign::Center,
                    "right"   => TextAlign::Right,
                    "justify" => TextAlign::Justify,
                    _         => TextAlign::Left,
                };
            }
            "line-height" => {
                let v = d.value.trim();
                if v == "normal" {
                    style.line_height = LineHeight::Normal;
                } else if let Some(px) = parse_px(v) {
                    style.line_height = LineHeight::Px(px);
                } else if let Ok(n) = v.parse::<f32>() {
                    style.line_height = LineHeight::Multiplier(n);
                }
            }
            "border-radius" => {
                if let Some(px) = parse_px(d.value.trim()) {
                    style.border_radius = px;
                }
            }
            "border-width" => {
                if let Some(px) = parse_px(d.value.trim()) {
                    style.border_top_width    = px;
                    style.border_right_width  = px;
                    style.border_bottom_width = px;
                    style.border_left_width   = px;
                }
            }
            "border-top-width"    => { if let Some(px) = parse_px(d.value.trim()) { style.border_top_width    = px; } }
            "border-right-width"  => { if let Some(px) = parse_px(d.value.trim()) { style.border_right_width  = px; } }
            "border-bottom-width" => { if let Some(px) = parse_px(d.value.trim()) { style.border_bottom_width = px; } }
            "border-left-width"   => { if let Some(px) = parse_px(d.value.trim()) { style.border_left_width   = px; } }
            "border-color" => {
                if let Some(c) = parse_color(d.value.trim()) {
                    style.border_color = c;
                }
            }
            "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => {
                // Shorthand: [width] [style] [color]  e.g. "1px solid #ccc"
                // We only care about width and color; ignore style keyword.
                let parts: Vec<&str> = d.value.split_whitespace().collect();
                let mut width_px: Option<f32> = None;
                let mut color: Option<Color> = None;
                for part in &parts {
                    if width_px.is_none() {
                        if let Some(px) = parse_px(part) { width_px = Some(px); continue; }
                    }
                    if color.is_none() {
                        if let Some(c) = parse_color(part) { color = Some(c); continue; }
                    }
                }
                if let Some(px) = width_px {
                    match d.property.as_str() {
                        "border-top"    => { style.border_top_width = px; }
                        "border-right"  => { style.border_right_width = px; }
                        "border-bottom" => { style.border_bottom_width = px; }
                        "border-left"   => { style.border_left_width = px; }
                        _ => {
                            style.border_top_width    = px;
                            style.border_right_width  = px;
                            style.border_bottom_width = px;
                            style.border_left_width   = px;
                        }
                    }
                }
                if let Some(c) = color {
                    match d.property.as_str() {
                        "border-top"    => { style.border_top_color    = Some(c); }
                        "border-right"  => { style.border_right_color  = Some(c); }
                        "border-bottom" => { style.border_bottom_color = Some(c); }
                        "border-left"   => { style.border_left_color   = Some(c); }
                        _ => { style.border_color = c; }
                    }
                }
            }
            "margin-top"    => { style.margin_top    = parse_length(&d.value); }
            "margin-right"  => { style.margin_right  = parse_length(&d.value); }
            "margin-bottom" => { style.margin_bottom = parse_length(&d.value); }
            "margin-left"   => { style.margin_left   = parse_length(&d.value); }
            "margin" => {
                // shorthand: 1–4 values
                let v: Vec<Length> = d.value.split_whitespace().map(|s| parse_length(s)).collect();
                match v.len() {
                    1 => { style.margin_top = v[0]; style.margin_right = v[0]; style.margin_bottom = v[0]; style.margin_left = v[0]; }
                    2 => { style.margin_top = v[0]; style.margin_right = v[1]; style.margin_bottom = v[0]; style.margin_left = v[1]; }
                    3 => { style.margin_top = v[0]; style.margin_right = v[1]; style.margin_bottom = v[2]; style.margin_left = v[1]; }
                    4 => { style.margin_top = v[0]; style.margin_right = v[1]; style.margin_bottom = v[2]; style.margin_left = v[3]; }
                    _ => {}
                }
            }
            "padding-top"    => { style.padding_top    = parse_length(&d.value); }
            "padding-right"  => { style.padding_right  = parse_length(&d.value); }
            "padding-bottom" => { style.padding_bottom = parse_length(&d.value); }
            "padding-left"   => { style.padding_left   = parse_length(&d.value); }
            "padding" => {
                let v: Vec<Length> = d.value.split_whitespace().map(|s| parse_length(s)).collect();
                match v.len() {
                    1 => { style.padding_top = v[0]; style.padding_right = v[0]; style.padding_bottom = v[0]; style.padding_left = v[0]; }
                    2 => { style.padding_top = v[0]; style.padding_right = v[1]; style.padding_bottom = v[0]; style.padding_left = v[1]; }
                    3 => { style.padding_top = v[0]; style.padding_right = v[1]; style.padding_bottom = v[2]; style.padding_left = v[1]; }
                    4 => { style.padding_top = v[0]; style.padding_right = v[1]; style.padding_bottom = v[2]; style.padding_left = v[3]; }
                    _ => {}
                }
            }
            "flex-direction" => {
                style.flex_direction = match d.value.as_str() {
                    "row"            => FlexDirection::Row,
                    "row-reverse"    => FlexDirection::RowReverse,
                    "column"         => FlexDirection::Column,
                    "column-reverse" => FlexDirection::ColumnReverse,
                    _                => FlexDirection::Row,
                };
            }
            "flex-wrap" => {
                style.flex_wrap = match d.value.as_str() {
                    "nowrap"       => FlexWrap::NoWrap,
                    "wrap"         => FlexWrap::Wrap,
                    "wrap-reverse" => FlexWrap::WrapReverse,
                    _              => FlexWrap::NoWrap,
                };
            }
            "align-items" => {
                style.align_items = match d.value.as_str() {
                    "stretch"    => AlignItems::Stretch,
                    "flex-start" | "start" => AlignItems::FlexStart,
                    "flex-end"   | "end"   => AlignItems::FlexEnd,
                    "center"     => AlignItems::Center,
                    "baseline"   => AlignItems::Baseline,
                    _            => AlignItems::Stretch,
                };
            }
            "justify-content" => {
                style.justify_content = match d.value.as_str() {
                    "flex-start" | "start" => JustifyContent::FlexStart,
                    "flex-end"   | "end"   => JustifyContent::FlexEnd,
                    "center"               => JustifyContent::Center,
                    "space-between"        => JustifyContent::SpaceBetween,
                    "space-around"         => JustifyContent::SpaceAround,
                    "space-evenly"         => JustifyContent::SpaceEvenly,
                    _                      => JustifyContent::FlexStart,
                };
            }
            "gap" | "row-gap" => {
                style.gap = parse_length(&d.value);
            }
            "flex-grow" => {
                if let Ok(v) = d.value.trim().parse::<f32>() {
                    style.flex_grow = v;
                }
            }
            "flex-shrink" => {
                if let Ok(v) = d.value.trim().parse::<f32>() {
                    style.flex_shrink = v;
                }
            }
            "flex-basis" => {
                style.flex_basis = parse_length(&d.value);
            }
            "flex" => {
                // Shorthand: <flex-grow> [<flex-shrink> [<flex-basis>]]
                // Also handles keywords: "none" (0 1 auto), "auto" (1 1 auto)
                let v = d.value.trim();
                match v {
                    "none" => { style.flex_grow = 0.0; style.flex_shrink = 0.0; style.flex_basis = Length::Auto; }
                    "auto" => { style.flex_grow = 1.0; style.flex_shrink = 1.0; style.flex_basis = Length::Auto; }
                    _ => {
                        let parts: Vec<&str> = v.split_whitespace().collect();
                        if let Some(grow) = parts.first().and_then(|s| s.parse::<f32>().ok()) {
                            style.flex_grow = grow;
                            if parts.len() == 1 {
                                // single number: flex-grow only, basis = 0
                                style.flex_basis = Length::Px(0.0);
                            }
                        }
                        if let Some(shrink) = parts.get(1).and_then(|s| s.parse::<f32>().ok()) {
                            style.flex_shrink = shrink;
                        }
                        if let Some(basis) = parts.get(2) {
                            style.flex_basis = parse_length(basis);
                        }
                    }
                }
            }
            // Positioning offsets
            "top"    => { style.top    = parse_length(&d.value); }
            "right"  => { style.right  = parse_length(&d.value); }
            "bottom" => { style.bottom = parse_length(&d.value); }
            "left"   => { style.left   = parse_length(&d.value); }

            // Text decoration
            "text-decoration" | "text-decoration-line" => {
                style.text_decoration = match d.value.trim() {
                    "underline"    => TextDecoration::Underline,
                    "line-through" => TextDecoration::LineThrough,
                    "overline"     => TextDecoration::Overline,
                    "none"         => TextDecoration::None,
                    _              => TextDecoration::None,
                };
            }

            // List style
            "list-style-type" | "list-style" => {
                let v = d.value.trim();
                style.list_style_type = match v {
                    "disc"    => ListStyleType::Disc,
                    "circle"  => ListStyleType::Circle,
                    "square"  => ListStyleType::Square,
                    "decimal" => ListStyleType::Decimal,
                    "none"    => ListStyleType::None,
                    _         => style.list_style_type,
                };
            }

            // Cursor
            "cursor" => {
                style.cursor = match d.value.trim() {
                    "pointer"   => Cursor::Pointer,
                    "default"   => Cursor::Default,
                    "text"      => Cursor::Text,
                    "crosshair" => Cursor::Crosshair,
                    "auto"      => Cursor::Auto,
                    _           => Cursor::Auto,
                };
            }

            // Background image
            "background-image" => {
                let v = d.value.trim();
                if v == "none" {
                    style.background_image = None;
                } else if let Some(url) = extract_url_value(v) {
                    style.background_image = Some(url);
                }
            }

            // Float
            "float" => {
                style.float = match d.value.trim() {
                    "left"  => Float::Left,
                    "right" => Float::Right,
                    _       => Float::None,
                };
            }

            // Per-side border colors
            "border-top-color"    => { if let Some(c) = parse_color(d.value.trim()) { style.border_top_color    = Some(c); } }
            "border-right-color"  => { if let Some(c) = parse_color(d.value.trim()) { style.border_right_color  = Some(c); } }
            "border-bottom-color" => { if let Some(c) = parse_color(d.value.trim()) { style.border_bottom_color = Some(c); } }
            "border-left-color"   => { if let Some(c) = parse_color(d.value.trim()) { style.border_left_color   = Some(c); } }

            _ => {} // unknown properties are silently ignored (correct CSS behaviour)
        }
    }
}

// ── Value parsers ─────────────────────────────────────────────────────────────

/// Parse `box-shadow: [inset] <x> <y> [blur] [spread] <color>`
/// Returns the first shadow only (comma-separated multiple shadows not yet supported).
fn parse_box_shadow(value: &str) -> Option<BoxShadow> {
    // Take only the first shadow (before any comma)
    let first = value.split(',').next()?.trim();
    let mut inset = false;
    let tokens: Vec<&str> = first.split_whitespace()
        .filter(|t| if *t == "inset" { inset = true; false } else { true })
        .collect();

    // Collect numeric lengths and the color token
    let mut lengths: Vec<f32> = Vec::new();
    let mut color = Color { r: 0, g: 0, b: 0, a: 80 }; // default: semi-transparent black

    for tok in &tokens {
        if let Some(px) = parse_px(tok) {
            lengths.push(px);
        } else if let Some(c) = parse_color(tok) {
            color = c;
        }
    }

    if lengths.len() < 2 { return None; }

    Some(BoxShadow {
        offset_x: lengths[0],
        offset_y: lengths[1],
        blur:     lengths.get(2).copied().unwrap_or(0.0),
        spread:   lengths.get(3).copied().unwrap_or(0.0),
        color,
        inset,
    })
}

fn parse_color(value: &str) -> Option<Color> {
    let v = value.trim();
    if v.starts_with('#') {
        return Color::from_hex(v);
    }
    // Named colours — add more as needed
    match v {
        "black"   => Some(Color { r: 0,   g: 0,   b: 0,   a: 255 }),
        "white"   => Some(Color { r: 255, g: 255, b: 255, a: 255 }),
        "red"     => Some(Color { r: 255, g: 0,   b: 0,   a: 255 }),
        "green"   => Some(Color { r: 0,   g: 128, b: 0,   a: 255 }),
        "blue"    => Some(Color { r: 0,   g: 0,   b: 255, a: 255 }),
        "gray" | "grey" => Some(Color { r: 128, g: 128, b: 128, a: 255 }),
        "transparent"   => Some(Color::TRANSPARENT),
        _ => None,
    }
}

fn parse_px(value: &str) -> Option<f32> {
    value.trim().strip_suffix("px")?.trim().parse().ok()
}

/// Extract URL from `url("...")` or `url(...)` CSS notation.
fn extract_url_value(value: &str) -> Option<String> {
    let v = value.trim();
    let inner = v.strip_prefix("url(")?.strip_suffix(')')?;
    let inner = inner.trim();
    // Remove surrounding quotes if present
    let inner = inner.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        .or_else(|| inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(inner);
    if inner.is_empty() { return None; }
    Some(inner.to_string())
}

fn parse_length(value: &str) -> Length {
    let v = value.trim();
    if v == "auto" { return Length::Auto; }
    if let Some(px) = parse_px(v) { return Length::Px(px); }
    Length::Auto
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic_rule() {
        let css = "body { background-color: #ffffff; color: black; font-size: 16px; }";
        let sheet = parse_css(css).unwrap();
        assert_eq!(sheet.rules.len(), 1);
        assert_eq!(sheet.rules[0].selectors, vec!["body"]);
        assert_eq!(sheet.rules[0].declarations.len(), 3);
    }

    #[test]
    fn compute_body_style() {
        let css = "body { background-color: #ff0000; font-size: 18px; }";
        let sheet = parse_css(css).unwrap();
        let style = compute_style("body", &[], "", &ComputedStyle::default(), &sheet);
        assert_eq!(style.background_color, Color { r: 255, g: 0, b: 0, a: 255 });
        assert_eq!(style.font_size, 18.0);
    }

    #[test]
    fn class_selector_matches() {
        let css = ".highlight { background-color: #ffff00; }";
        let sheet = parse_css(css).unwrap();
        let style = compute_style("p", &["highlight"], "", &ComputedStyle::default(), &sheet);
        assert_eq!(style.background_color, Color { r: 255, g: 255, b: 0, a: 255 });
    }

    #[test]
    fn id_selector_matches() {
        let css = "#header { font-size: 24px; }";
        let sheet = parse_css(css).unwrap();
        let style = compute_style("div", &[], "header", &ComputedStyle::default(), &sheet);
        assert_eq!(style.font_size, 24.0);
    }

    #[test]
    fn color_inherits_from_parent() {
        let css = "body { color: red; }";
        let sheet = parse_css(css).unwrap();
        // body sets color=red
        let body_style = compute_style("body", &[], "", &ComputedStyle::default(), &sheet);
        // p has no color rule — should inherit red from body
        let p_style = compute_style("p", &[], "", &body_style, &sheet);
        assert_eq!(p_style.color, Color { r: 255, g: 0, b: 0, a: 255 });
    }

    #[test]
    fn font_size_inherits_from_parent() {
        let css = "body { font-size: 20px; }";
        let sheet = parse_css(css).unwrap();
        let body_style = compute_style("body", &[], "", &ComputedStyle::default(), &sheet);
        let span_style = compute_style("span", &[], "", &body_style, &sheet);
        assert_eq!(span_style.font_size, 20.0);
    }
}
