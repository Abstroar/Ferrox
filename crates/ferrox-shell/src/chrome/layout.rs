//! Where each part of the chrome goes, and what is left for the page.
//!
//! The chrome is a set of named [`Component`]s, each placed in a [`Slot`] at
//! one edge of the window. A [`Layout`] is data: which components go in which
//! slot, in what order, and how thick each is. [`draw_chrome`](super::draw_chrome)
//! draws from it, and [`Layout::page_rect`] gives the page view the rest of the
//! window, so the two cannot disagree about where the page is.
//!
//! The WebView is a native window drawn above egui, so anything egui draws
//! where the page view sits is hidden. That is why every panel here has an
//! exact size: a panel that grew past what `page_rect` allowed for would slide
//! under the page.

use crate::engine::Bounds;
use ferrox_config::TabPlacement;

/// A part of the chrome that has a place in the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Component {
    /// Back, forward, reload, the address bar.
    Toolbar,
    /// The open tabs.
    Tabs,
    /// The AI, bookmarks and activity panes.
    Sidebar,
    /// The bar asking the user to approve a model's request.
    Approval,
    /// The downloads.
    Shelf,
    /// The URL of the page, or a warning.
    Status,
    /// Find in page (Ctrl+F), under the toolbar.
    Find,
    /// A page asking for a permission: a second download, the camera.
    Permission,
}

impl Component {
    /// Its name in settings and in the development tools.
    #[cfg_attr(not(feature = "dev-tools"), allow(dead_code))]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Component::Toolbar => "toolbar",
            Component::Tabs => "tabs",
            Component::Sidebar => "sidebar",
            Component::Approval => "approval",
            Component::Shelf => "shelf",
            Component::Status => "status",
            Component::Find => "find",
            Component::Permission => "permission",
        }
    }
}

/// An edge of the window a component can sit against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    Top,
    Left,
    Right,
    Bottom,
}

impl Slot {
    /// Its name in settings and in the development tools.
    #[cfg_attr(not(feature = "dev-tools"), allow(dead_code))]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Slot::Top => "top",
            Slot::Left => "left",
            Slot::Right => "right",
            Slot::Bottom => "bottom",
        }
    }

    /// Every slot, in the order egui must lay panels out: a panel takes the
    /// whole of the space left along its edge, so the top bars span the
    /// window, the side panels run between them and the bottom of the window,
    /// and the bottom bars sit between the side panels.
    pub(crate) const DRAW_ORDER: [Slot; 4] = [Slot::Top, Slot::Left, Slot::Right, Slot::Bottom];
}

/// How thick each component is across its edge, in logical pixels: a height
/// for a top or bottom bar, a width for a side panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sizes {
    pub toolbar: u32,
    pub tabs: u32,
    pub sidebar: u32,
    pub approval: u32,
    pub shelf: u32,
    pub status: u32,
    pub find: u32,
    pub permission: u32,
}

impl Sizes {
    /// The profile's `[ui]` sizes, kept usable; the approval bar and the
    /// shelf are not configurable.
    pub(crate) fn from_ui(ui: &ferrox_config::UiConfig) -> Self {
        let ui = ui.clamped();
        Self {
            toolbar: ui.toolbar_height,
            // Across its edge: a strip's height, a list's width.
            tabs: match ui.tabs {
                TabPlacement::Top => ui.tab_height,
                TabPlacement::Side => ui.side_width,
            },
            sidebar: ui.sidebar_width,
            approval: 34,
            shelf: 34,
            status: ui.status_height,
            find: 36,
            permission: 40,
        }
    }
}

impl Default for Sizes {
    fn default() -> Self {
        Self::from_ui(&ferrox_config::UiConfig::default())
    }
}

/// Which components go in which slot, and how big they are.
///
/// Each slot lists its components from the window's edge inwards: the first
/// in `top` is at the very top, the first in `bottom` at the very bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layout {
    pub sizes: Sizes,
    pub top: Vec<Component>,
    pub left: Vec<Component>,
    pub right: Vec<Component>,
    pub bottom: Vec<Component>,
}

impl Default for Layout {
    fn default() -> Self {
        Self::from_ui(&ferrox_config::UiConfig::default())
    }
}

impl Layout {
    /// The layout a profile's `[ui]` asks for. The tabs go down the left side
    /// below the toolbar, or along the top above it, as in most browsers, so
    /// the active tab joins the toolbar. Find in page sits under the toolbar,
    /// over the page it searches.
    pub(crate) fn from_ui(ui: &ferrox_config::UiConfig) -> Self {
        let (top, left) = match ui.tabs {
            TabPlacement::Side => (
                vec![Component::Toolbar, Component::Find, Component::Permission],
                vec![Component::Tabs],
            ),
            TabPlacement::Top => (
                vec![
                    Component::Tabs,
                    Component::Toolbar,
                    Component::Find,
                    Component::Permission,
                ],
                vec![],
            ),
        };
        Self {
            sizes: Sizes::from_ui(ui),
            top,
            left,
            right: vec![Component::Sidebar],
            bottom: vec![Component::Status, Component::Shelf, Component::Approval],
        }
    }
}

impl Layout {
    /// The components in a slot, from the window's edge inwards.
    pub(crate) fn slot(&self, slot: Slot) -> &[Component] {
        match slot {
            Slot::Top => &self.top,
            Slot::Left => &self.left,
            Slot::Right => &self.right,
            Slot::Bottom => &self.bottom,
        }
    }

    /// Which slot a component is in, or `None` when the layout leaves it out.
    pub(crate) fn slot_of(&self, c: Component) -> Option<Slot> {
        Slot::DRAW_ORDER
            .into_iter()
            .find(|&s| self.slot(s).contains(&c))
    }

    /// How thick a component is across its edge.
    pub(crate) fn size(&self, c: Component) -> u32 {
        let s = &self.sizes;
        match c {
            Component::Toolbar => s.toolbar,
            Component::Tabs => s.tabs,
            Component::Sidebar => s.sidebar,
            Component::Approval => s.approval,
            Component::Shelf => s.shelf,
            Component::Status => s.status,
            Component::Find => s.find,
            Component::Permission => s.permission,
        }
    }

    /// The total thickness of the components showing in a slot.
    fn inset(&self, slot: Slot, showing: &impl Fn(Component) -> bool) -> u32 {
        self.slot(slot)
            .iter()
            .filter(|&&c| showing(c))
            .map(|&c| self.size(c))
            .sum()
    }

    /// How far a component's inner edge is from the window's edge: the
    /// thickness of it and everything outside it in its slot. `None` when the
    /// layout leaves it out. Overlays anchor to this (the address-bar
    /// suggestions open below the toolbar's inner edge).
    pub(crate) fn inner_edge(
        &self,
        c: Component,
        showing: &impl Fn(Component) -> bool,
    ) -> Option<u32> {
        let slot = self.slot_of(c)?;
        let mut edge = 0;
        for &other in self.slot(slot) {
            if showing(other) {
                edge += self.size(other);
            }
            if other == c {
                return Some(edge);
            }
        }
        None
    }

    /// The rectangle left for the page in a `width` × `height` window, once
    /// every component that is `showing` has taken its edge.
    pub(crate) fn page_rect(
        &self,
        width: u32,
        height: u32,
        showing: impl Fn(Component) -> bool,
    ) -> Bounds {
        let top = self.inset(Slot::Top, &showing);
        let left = self.inset(Slot::Left, &showing);
        let right = self.inset(Slot::Right, &showing);
        let bottom = self.inset(Slot::Bottom, &showing);
        Bounds {
            x: left.min(width),
            y: top.min(height),
            width: width.saturating_sub(left + right),
            height: height.saturating_sub(top + bottom),
        }
    }

    /// Where each showing component sits in a `width` × `height` window, in
    /// the order egui lays them out: each takes the whole of what is left
    /// along its edge, which is how the side panels come to run between the
    /// top and the bottom of the window and the bottom bars between them.
    #[cfg_attr(not(feature = "dev-tools"), allow(dead_code))]
    pub(crate) fn component_rects(
        &self,
        width: u32,
        height: u32,
        showing: impl Fn(Component) -> bool,
    ) -> Vec<(Component, Slot, Bounds)> {
        // What is still free: x0..x1, y0..y1.
        let (mut x0, mut y0, mut x1, mut y1) = (0u32, 0u32, width, height);
        let mut out = Vec::new();
        for slot in Slot::DRAW_ORDER {
            for &c in self.slot(slot) {
                if !showing(c) {
                    continue;
                }
                let (w, h) = (x1 - x0, y1 - y0);
                let size = self.size(c);
                let r = match slot {
                    Slot::Top => {
                        let t = size.min(h);
                        y0 += t;
                        Bounds {
                            x: x0,
                            y: y0 - t,
                            width: w,
                            height: t,
                        }
                    }
                    Slot::Bottom => {
                        let t = size.min(h);
                        y1 -= t;
                        Bounds {
                            x: x0,
                            y: y1,
                            width: w,
                            height: t,
                        }
                    }
                    Slot::Left => {
                        let t = size.min(w);
                        x0 += t;
                        Bounds {
                            x: x0 - t,
                            y: y0,
                            width: t,
                            height: h,
                        }
                    }
                    Slot::Right => {
                        let t = size.min(w);
                        x1 -= t;
                        Bounds {
                            x: x1,
                            y: y0,
                            width: t,
                            height: h,
                        }
                    }
                };
                out.push((c, slot, r));
            }
        }
        out
    }

    /// An egui panel for a component, at its slot's edge and its exact size.
    /// `None` when the layout leaves the component out.
    pub(crate) fn panel(&self, c: Component, id: &'static str) -> Option<egui::Panel> {
        let panel = match self.slot_of(c)? {
            Slot::Top => egui::Panel::top(id),
            Slot::Left => egui::Panel::left(id),
            Slot::Right => egui::Panel::right(id),
            Slot::Bottom => egui::Panel::bottom(id),
        };
        Some(panel.exact_size(self.size(c) as f32).resizable(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tabs along the top: what most of these tests were written for.
    fn top_tabs() -> Layout {
        Layout::from_ui(&ferrox_config::UiConfig {
            tabs: TabPlacement::Top,
            ..Default::default()
        })
    }

    #[test]
    fn by_default_the_tabs_run_down_the_left_below_the_toolbar() {
        let layout = Layout::default();
        assert_eq!(layout.slot_of(Component::Tabs), Some(Slot::Left));
        let r = layout.page_rect(1280, 800, bars_only);
        // Toolbar 44 above, the 240-wide list on the left, status 22 below.
        assert_eq!((r.x, r.y, r.width, r.height), (240, 44, 1040, 734));
        let rects = layout.component_rects(1280, 800, bars_only);
        let tabs = rects
            .iter()
            .find(|(c, _, _)| *c == Component::Tabs)
            .unwrap()
            .2;
        assert_eq!((tabs.x, tabs.y, tabs.width, tabs.height), (0, 44, 240, 756));
    }

    fn all(_: Component) -> bool {
        true
    }

    fn bars_only(c: Component) -> bool {
        matches!(c, Component::Toolbar | Component::Tabs | Component::Status)
    }

    #[test]
    fn the_default_layout_leaves_the_page_what_the_old_constants_did() {
        // Tabs 36 + toolbar 44 above, the status bar's 22 below.
        let r = top_tabs().page_rect(1280, 800, bars_only);
        assert_eq!((r.x, r.y, r.width, r.height), (0, 80, 1280, 698));
    }

    #[test]
    fn each_showing_component_takes_its_edge() {
        let r = top_tabs().page_rect(1280, 800, all);
        // Find 36 and a permission request 40 under the toolbar; sidebar 320
        // on the right; status, shelf and approval below.
        assert_eq!((r.x, r.y, r.width, r.height), (0, 156, 960, 800 - 156 - 90));
    }

    #[test]
    fn a_component_on_the_left_moves_the_page_right() {
        let mut layout = top_tabs();
        layout.top.retain(|&c| c != Component::Tabs);
        layout.left.push(Component::Tabs);
        layout.sizes.tabs = 220;
        let r = layout.page_rect(1280, 800, bars_only);
        assert_eq!((r.x, r.y, r.width, r.height), (220, 44, 1060, 734));
    }

    #[test]
    fn a_component_left_out_takes_nothing_and_has_no_panel() {
        let mut layout = top_tabs();
        layout.bottom.retain(|&c| c != Component::Status);
        assert_eq!(layout.slot_of(Component::Status), None);
        assert!(layout.panel(Component::Status, "statusbar").is_none());
        assert_eq!(layout.page_rect(1280, 800, all).height, 800 - 156 - 68);
    }

    #[test]
    fn the_profile_sizes_the_bars() {
        let ui = ferrox_config::UiConfig {
            toolbar_height: 52,
            sidebar_width: 5000,
            ..Default::default()
        };
        let layout = Layout::from_ui(&ui);
        assert_eq!(layout.size(Component::Toolbar), 52);
        assert_eq!(layout.size(Component::Sidebar), 800);
    }

    #[test]
    fn a_window_smaller_than_the_chrome_leaves_an_empty_page() {
        let r = top_tabs().page_rect(200, 50, all);
        assert_eq!((r.width, r.height), (0, 0));
        assert!(r.y <= 50);
    }

    #[test]
    fn the_components_and_the_page_tile_the_window() {
        let mut layout = top_tabs();
        layout.top.retain(|&c| c != Component::Tabs);
        layout.left.push(Component::Tabs);
        layout.sizes.tabs = 220;
        let (w, h) = (1280, 800);
        let rects = layout.component_rects(w, h, all);
        let page = layout.page_rect(w, h, all);
        let area = |b: &Bounds| u64::from(b.width) * u64::from(b.height);
        let total: u64 = rects.iter().map(|(_, _, r)| area(r)).sum::<u64>() + area(&page);
        assert_eq!(total, u64::from(w) * u64::from(h));

        let at = |c| rects.iter().find(|(x, _, _)| *x == c).unwrap().2;
        // The toolbar and the find bar span the window; the side panels run
        // below them to the bottom; the bottom bars sit between them, the
        // status bar lowest.
        let toolbar = at(Component::Toolbar);
        assert_eq!(
            (toolbar.x, toolbar.y, toolbar.width, toolbar.height),
            (0, 0, 1280, 44)
        );
        let tabs = at(Component::Tabs);
        assert_eq!(
            (tabs.x, tabs.y, tabs.width, tabs.height),
            (0, 120, 220, 680)
        );
        let find = at(Component::Find);
        assert_eq!((find.x, find.y, find.width, find.height), (0, 44, 1280, 36));
        // A page's permission request sits under the find bar, across the
        // window, so it is read before the page.
        let permission = at(Component::Permission);
        assert_eq!(
            (
                permission.x,
                permission.y,
                permission.width,
                permission.height
            ),
            (0, 80, 1280, 40)
        );
        let sidebar = at(Component::Sidebar);
        assert_eq!((sidebar.x, sidebar.width), (960, 320));
        let status = at(Component::Status);
        assert_eq!(
            (status.x, status.y, status.width, status.height),
            (220, 778, 740, 22)
        );
        let approval = at(Component::Approval);
        assert_eq!(approval.y, page.y + page.height);
    }

    /// Find in page is a bar of its own, not drawn over the page, which would
    /// hide it: the page moves down while it is open.
    #[test]
    fn the_find_bar_sits_under_the_toolbar_and_moves_the_page_down() {
        let layout = Layout::default();
        let with = |c: Component| bars_only(c) || c == Component::Find;
        let r = layout.page_rect(1280, 800, with);
        assert_eq!((r.y, r.height), (44 + 36, 800 - 44 - 36 - 22));
        let find = layout
            .component_rects(1280, 800, with)
            .into_iter()
            .find(|(c, _, _)| *c == Component::Find)
            .unwrap()
            .2;
        assert_eq!((find.y, find.height), (44, 36));
    }

    #[test]
    fn the_inner_edge_counts_only_what_is_showing() {
        let layout = top_tabs();
        assert_eq!(layout.inner_edge(Component::Tabs, &all), Some(36));
        assert_eq!(layout.inner_edge(Component::Toolbar, &all), Some(80));
        assert_eq!(layout.inner_edge(Component::Approval, &bars_only), Some(22));
        assert_eq!(layout.inner_edge(Component::Approval, &all), Some(90));
    }
}
