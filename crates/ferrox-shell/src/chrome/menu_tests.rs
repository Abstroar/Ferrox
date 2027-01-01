//! Right-clicking tabs and groups, and closing tabs: each menu item is
//! pressed, and what is left open and grouped is checked.

use crate::testing::Browser;
use egui::PointerButton::{Middle, Secondary};
use ferrox_config::TabPlacement;

/// Tabs titled "A", "B" and "C", with "B" showing, the tabs down the side or
/// along the top.
fn three_tabs(tabs: TabPlacement) -> Browser {
    let mut b = Browser::new(1200, 640, |p| p.ui.tabs = tabs);
    for (i, title) in ["A", "B", "C"].into_iter().enumerate() {
        if i > 0 {
            b.state.new_tab(None);
        }
        b.state.tab_mut().page_title = title.into();
    }
    b.state.switch_tab(1);
    b.settle();
    b
}

const BOTH: [TabPlacement; 2] = [TabPlacement::Side, TabPlacement::Top];

/// Put the tabs with these titles in a new group.
fn group(b: &mut Browser, name: &str, titles: &[&str]) {
    let id = b.state.create_group(name);
    for i in 0..b.state.tabs.len() {
        if titles.contains(&b.state.tabs[i].page_title.as_str()) {
            b.state.assign_tab_to_group(i, Some(id));
        }
    }
    b.settle();
}

/// Each tab's title and the name of the group it is in.
fn open(b: &Browser) -> Vec<(&str, Option<&str>)> {
    let state = &b.state;
    state
        .tabs
        .iter()
        .map(|t| {
            let group = state.groups.iter().find(|g| Some(g.id) == t.group_id);
            (t.page_title.as_str(), group.map(|g| g.name.as_str()))
        })
        .collect()
}

#[test]
fn the_tab_menu_moves_the_tab_that_was_right_clicked_between_groups() {
    for tabs in BOTH {
        let mut b = three_tabs(tabs);
        group(&mut b, "Work", &["A"]);
        group(&mut b, "Play", &["B"]);

        b.click_with("C", Secondary);
        b.click("Work");
        assert_eq!(
            open(&b),
            [
                ("A", Some("Work")),
                ("B", Some("Play")),
                ("C", Some("Work"))
            ],
            "{tabs:?}"
        );
        assert!(b.state.strip_menu.is_none());

        b.click_with("C", Secondary);
        b.click("No group");
        assert_eq!(open(&b)[2], ("C", None), "{tabs:?}");
        assert_eq!(b.state.active_tab, 1, "the tab showing stays");
    }
}

#[test]
fn new_group_in_a_tab_menu_takes_that_tab_and_not_the_one_showing() {
    for tabs in BOTH {
        let mut b = three_tabs(tabs);
        b.click_with("C", Secondary);
        b.click("New group…");
        b.type_and_enter("Later");
        assert_eq!(
            open(&b),
            [("A", None), ("B", None), ("C", Some("Later"))],
            "{tabs:?}"
        );
    }
}

#[test]
fn a_group_name_given_up_on_does_not_decide_the_next_groups_tab() {
    for tabs in BOTH {
        let mut b = three_tabs(tabs);
        b.click_with("C", Secondary);
        b.click("New group…");
        // Another menu instead of a name.
        b.click_with("A", Secondary);
        b.click("Cancel");
        b.click("New group");
        b.type_and_enter("Now");
        assert_eq!(
            open(&b),
            [("A", None), ("B", Some("Now")), ("C", None)],
            "{tabs:?}: New group takes the tab showing"
        );
    }
}

#[test]
fn cancel_closes_the_tab_menu_and_changes_nothing() {
    let mut b = three_tabs(TabPlacement::Side);
    group(&mut b, "Work", &["A"]);
    b.click_with("C", Secondary);
    b.click("Cancel");
    assert!(b.state.strip_menu.is_none());
    assert!(!b.shows("Cancel"));
    assert_eq!(open(&b), [("A", Some("Work")), ("B", None), ("C", None)]);
}

#[test]
fn ungroup_keeps_the_tabs_and_leaves_other_groups_alone() {
    for tabs in BOTH {
        let mut b = three_tabs(tabs);
        group(&mut b, "Work", &["A", "B"]);
        group(&mut b, "Play", &["C"]);
        b.click_with("Group Work", Secondary);
        b.click("Ungroup");
        assert_eq!(
            open(&b),
            [("A", None), ("B", None), ("C", Some("Play"))],
            "{tabs:?}"
        );
        assert_eq!(b.state.groups.len(), 1);
    }
}

#[test]
fn close_tabs_in_a_group_menu_closes_that_group_and_shows_a_tab_left() {
    for tabs in BOTH {
        let mut b = three_tabs(tabs);
        group(&mut b, "Work", &["A", "B"]);
        group(&mut b, "Play", &["C"]);
        b.click_with("Group Work", Secondary);
        b.click("Close tabs");
        assert_eq!(open(&b), [("C", Some("Play"))], "{tabs:?}");
        assert_eq!(b.state.groups.len(), 1);
        assert!(b.view(2).visible.get());
        assert!(!b.view(0).visible.get() && !b.view(1).visible.get());
    }
}

#[test]
fn closing_every_tab_through_a_group_leaves_one_new_tab() {
    let mut b = three_tabs(TabPlacement::Side);
    group(&mut b, "All", &["A", "B", "C"]);
    b.click_with("Group All", Secondary);
    b.click("Close tabs");
    assert_eq!(open(&b), [("", None)]);
    assert!(b.view(3).visible.get());
}

#[test]
fn closing_a_tab_in_the_background_leaves_the_one_showing() {
    for tabs in BOTH {
        let mut b = three_tabs(tabs);
        b.click_with("A", Middle);
        assert_eq!(open(&b), [("B", None), ("C", None)], "{tabs:?}");
        assert_eq!(b.state.tab().page_title, "B");
        assert!(b.view(1).visible.get() && !b.view(2).visible.get());
    }
}

#[test]
fn the_close_button_closes_the_tab_showing_and_shows_its_neighbour() {
    for tabs in BOTH {
        let mut b = three_tabs(tabs);
        b.click("Close tab");
        assert_eq!(open(&b), [("A", None), ("C", None)], "{tabs:?}");
        assert_eq!(b.state.tab().page_title, "C");
        assert!(b.view(2).visible.get() && !b.view(1).visible.get());
    }
}
