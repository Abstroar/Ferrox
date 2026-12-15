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
}

impl Default for Sizes {
    fn default() -> Self {
        Self {
            toolbar: 48,
            tabs: 28,
            sidebar: 300,
            approval: 34,
            shelf: 34,
            status: 20,
        }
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
        Self {
            sizes: Sizes::default(),
            top: vec![Component::Toolbar, Component::Tabs],
            left: vec![],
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

    fn all(_: Component) -> bool {
        true
    }

    fn bars_only(c: Component) -> bool {
        matches!(c, Component::Toolbar | Component::Tabs | Component::Status)
    }

    #[test]
    fn the_default_layout_leaves_the_page_what_the_old_constants_did() {
        // Toolbar 48 + tabs 28 above, the status bar's 20 below.
        let r = Layout::default().page_rect(1280, 800, bars_only);
        assert_eq!((r.x, r.y, r.width, r.height), (0, 76, 1280, 704));
    }

    #[test]
    fn each_showing_component_takes_its_edge() {
        let r = Layout::default().page_rect(1280, 800, all);
        // Sidebar 300 on the right; status, shelf and approval below.
        assert_eq!((r.x, r.y, r.width, r.height), (0, 76, 980, 800 - 76 - 88));
    }

    #[test]
    fn a_component_on_the_left_moves_the_page_right() {
        let mut layout = Layout::default();
        layout.top.retain(|&c| c != Component::Tabs);
        layout.left.push(Component::Tabs);
        layout.sizes.tabs = 220;
        let r = layout.page_rect(1280, 800, bars_only);
        assert_eq!((r.x, r.y, r.width, r.height), (220, 48, 1060, 732));
    }

    #[test]
    fn a_component_left_out_takes_nothing_and_has_no_panel() {
        let mut layout = Layout::default();
        layout.bottom.retain(|&c| c != Component::Status);
        assert_eq!(layout.slot_of(Component::Status), None);
        assert!(layout.panel(Component::Status, "statusbar").is_none());
        assert_eq!(layout.page_rect(1280, 800, all).height, 800 - 76 - 68);
    }

    #[test]
    fn a_window_smaller_than_the_chrome_leaves_an_empty_page() {
        let r = Layout::default().page_rect(200, 50, all);
        assert_eq!((r.width, r.height), (0, 0));
        assert!(r.y <= 50);
    }

    #[test]
    fn the_inner_edge_counts_only_what_is_showing() {
        let layout = Layout::default();
        assert_eq!(layout.inner_edge(Component::Toolbar, &all), Some(48));
        assert_eq!(layout.inner_edge(Component::Tabs, &all), Some(76));
        assert_eq!(layout.inner_edge(Component::Approval, &bars_only), Some(20));
        assert_eq!(layout.inner_edge(Component::Approval, &all), Some(88));
    }
}
