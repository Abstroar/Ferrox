//! The browser's own pages (`ferrox://settings`, history, bookmarks) and the
//! profile picker: what their buttons do to the profile, the store and the
//! page underneath.

use crate::testing::Browser;
use crate::*;

/// Tall enough that the whole settings page is on the window.
fn on(page: InternalPage) -> Browser {
    let mut b = Browser::new(1000, 1400, |_| {});
    b.state.open_internal(page);
    b.settle();
    b
}

// ── Settings ──────────────────────────────────────────────────────────────────

const HOME: &str = "blank";

#[test]
fn an_address_of_a_browser_page_opens_it_and_hides_the_web_page() {
    let mut b = Browser::new(1000, 640, |_| {});
    b.click("Search or enter an address");
    b.type_and_enter("ferrox://settings");
    assert_eq!(b.state.tab().internal, Some(InternalPage::Settings));
    assert!(!b.view(0).visible.get());
    assert!(b.view(0).loaded.borrow().is_empty());
}

#[test]
fn settings_change_nothing_until_saved_and_revert_drops_them() {
    let mut b = on(InternalPage::Settings);
    assert!(!b.can_press("Save"), "nothing to save");

    b.click(HOME);
    b.type_and_enter("home.example");
    assert!(b.state.profile.startup.homepage.is_empty());
    assert!(b.saves.written.borrow().is_empty());

    b.click("Revert");
    assert!(!b.shows("home.example"), "the field is empty again");
    assert!(!b.can_press("Save"));
}

#[test]
fn saved_settings_are_written_and_apply_at_once() {
    let mut b = on(InternalPage::Settings);
    b.click(HOME);
    b.type_and_enter("home.example");
    b.click("DuckDuckGo");
    b.click("Google");
    b.click("your Downloads folder");
    b.type_and_enter("no-such-folder");
    b.click("Save");

    {
        let written = b.saves.written.borrow();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].startup.homepage, "home.example");
        assert_eq!(written[0].search.engine, "google");
        assert_eq!(written[0].downloads.dir, "no-such-folder");
    }
    assert!(b.shows("Saved."));
    assert_eq!(b.download_dirs(), [Some(PathBuf::from("no-such-folder"))]);

    // A new tab opens the new home page, and words are searched with Google.
    b.click("New tab");
    assert_eq!(*b.view(1).loaded.borrow(), ["https://home.example"]);
    b.state.tab_mut().url_input.clear();
    b.settle();
    b.click("Search or enter an address");
    b.type_and_enter("borrow checker");
    let loaded = b.view(1).loaded.borrow().clone();
    assert!(loaded[1].contains("google.com/search"), "{loaded:?}");
}

#[test]
fn settings_that_cannot_be_written_are_not_applied() {
    let mut b = on(InternalPage::Settings);
    b.saves.fail.replace(Some("disk full"));
    b.click(HOME);
    b.type_and_enter("home.example");
    b.click("Save");
    assert!(b.state.profile.startup.homepage.is_empty());
    assert!(b.shows("Not saved: disk full"));
    assert!(b.shows("home.example"), "what was typed is kept");

    b.saves.fail.replace(None);
    b.click("Save");
    assert_eq!(b.state.profile.startup.homepage, "home.example");
}

#[test]
fn a_colour_typed_in_settings_restyles_the_chrome_once_saved() {
    let mut b = on(InternalPage::Settings);
    let before = b.state.theme.bg;
    b.click("#f1f3f4");
    b.retype_and_enter("#102030");
    assert_eq!(b.state.theme.bg, before);
    b.click("Save");
    assert_eq!(b.state.theme.bg, egui::Color32::from_rgb(0x10, 0x20, 0x30));
}

#[test]
fn turning_session_restore_on_is_saved_but_an_mcp_browser_still_keeps_none() {
    let mut b = Browser::new(1000, 1400, |p| p.startup.restore_session = false);
    b.state.open_internal(InternalPage::Settings);
    b.settle();
    b.click("Reopen the tabs and groups from last time");
    b.click("Save");
    assert!(b.saves.written.borrow()[0].startup.restore_session);
    assert!(!b.state.keeps_session, "never under --mcp");
}

#[test]
fn saving_open_settings_keeps_a_model_picked_meanwhile_and_the_other_edits() {
    let mut b = on(InternalPage::Settings);
    b.click(HOME);
    b.type_and_enter("home.example");
    b.state.set_ai_model("another-model");
    b.settle();
    b.click("Save");
    assert_eq!(b.state.ai_model(), "another-model");
    let written = b.saves.written.borrow();
    let last = written.last().unwrap();
    assert_eq!(last.ai.model.as_deref(), Some("another-model"));
    assert_eq!(last.startup.homepage, "home.example");
}

// ── History ───────────────────────────────────────────────────────────────────

const ONE: &str = "https://one.example/";
const TWO: &str = "https://two.example/";

/// The history page over visits to "One" (twice) and "Two".
fn history() -> Browser {
    let mut b = Browser::new(1000, 640, |_| {});
    let store = b.state.store.as_ref().unwrap();
    store.add_history(ONE, Some("One")).unwrap();
    store.add_history(ONE, Some("One")).unwrap();
    store.add_history(TWO, Some("Two")).unwrap();
    store.add_bookmark(TWO, Some("Two")).unwrap();
    b.state.open_internal(InternalPage::History);
    b.settle();
    // One row for each address makes the rows easy to tell apart.
    b.click("Search history");
    b.type_and_enter("example");
    b
}

fn visits(b: &Browser) -> Vec<String> {
    let store = b.state.store.as_ref().unwrap();
    let mut urls: Vec<String> = store
        .recent_history(100)
        .unwrap()
        .into_iter()
        .map(|e| e.url)
        .collect();
    urls.sort();
    urls
}

#[test]
fn removing_a_history_row_deletes_every_visit_to_that_address_only() {
    let mut b = history();
    b.click_beside("×", "One");
    assert_eq!(visits(&b), [TWO]);
    assert!(!b.shows("One") && b.shows("Two"), "the list is reread");
}

#[test]
fn searching_history_shows_only_what_matches_and_a_row_opens_its_page() {
    let mut b = history();
    b.click("Search history");
    b.retype_and_enter("two");
    assert!(b.shows("Two") && !b.shows("One"));
    b.click("Two");
    assert_eq!(*b.view(0).loaded.borrow(), [TWO]);
    assert_eq!(b.state.tab().internal, None);
    assert!(b.view(0).visible.get());
}

#[test]
fn clearing_history_asks_first_and_keeps_bookmarks() {
    let mut b = history();
    b.click("Clear all history…");
    assert_eq!(visits(&b).len(), 3, "not yet");
    b.click("Cancel");
    assert_eq!(visits(&b).len(), 3);
    assert!(!b.shows("Delete all"));

    b.click("Clear all history…");
    b.click("Delete all");
    assert!(visits(&b).is_empty());
    let store = b.state.store.as_ref().unwrap();
    assert!(store.is_bookmarked(TWO).unwrap());
}

// ── Bookmarks ─────────────────────────────────────────────────────────────────

/// The bookmarks page over "One" and "Two", each open in a tab behind it.
fn bookmarks() -> Browser {
    let mut b = Browser::new(1000, 640, |_| {});
    for (i, (url, title)) in [(ONE, "One"), (TWO, "Two")].into_iter().enumerate() {
        let store = b.state.store.as_ref().unwrap();
        store.add_bookmark(url, Some(title)).unwrap();
        if i > 0 {
            b.state.new_tab(None);
        }
        b.state.tab_mut().current_url = url.into();
        b.state.tab_mut().is_bookmarked = true;
    }
    b.state.new_tab(None);
    b.state.open_internal(InternalPage::Bookmarks);
    b.settle();
    b
}

fn titles(b: &Browser) -> Vec<(String, Option<String>)> {
    let store = b.state.store.as_ref().unwrap();
    let mut all: Vec<_> = store
        .bookmarks()
        .unwrap()
        .into_iter()
        .map(|b| (b.url, b.title))
        .collect();
    all.sort();
    all
}

#[test]
fn removing_a_bookmark_on_its_page_removes_that_one_and_its_tabs_star() {
    let mut b = bookmarks();
    b.click_beside("×", "One");
    assert_eq!(titles(&b), [(TWO.to_string(), Some("Two".into()))]);
    assert!(!b.state.tabs[0].is_bookmarked);
    assert!(b.state.tabs[1].is_bookmarked);
}

#[test]
fn renaming_a_bookmark_changes_that_one_and_cancel_changes_nothing() {
    let mut b = bookmarks();
    b.click_beside("Rename", "One");
    b.click("no title");
    b.retype_and_enter("First");
    assert_eq!(
        titles(&b),
        [
            (ONE.to_string(), Some("First".into())),
            (TWO.to_string(), Some("Two".into())),
        ]
    );
    assert!(b.shows("First"));

    b.click_beside("Rename", "Two");
    b.click("no title");
    b.frame(vec![egui::Event::Text("xx".into())]);
    b.click("Cancel");
    assert_eq!(titles(&b)[1].1.as_deref(), Some("Two"));
    assert!(b.state.pages.bookmark_edit.is_none());
}

#[test]
fn the_bookmark_filter_narrows_the_list_and_a_link_opens_the_page() {
    let mut b = bookmarks();
    b.click("Filter bookmarks");
    b.type_and_enter("two.ex");
    assert!(b.shows("Two") && !b.shows("One"));
    b.click("Two");
    assert_eq!(*b.view(2).loaded.borrow(), [TWO]);
    assert_eq!(b.state.tab().internal, None);
}

// ── Profile picker ────────────────────────────────────────────────────────────

fn picker() -> Browser {
    let mut b = Browser::new(1000, 640, |_| {});
    b.picker = Some(ProfilePickerState {
        profiles: ["home", "work", "school", "play"].map(String::from).into(),
        new_name: String::new(),
        error: None,
        pending_selection: None,
    });
    b.settle();
    b
}

fn chosen(b: &Browser) -> Option<&str> {
    b.picker.as_ref().unwrap().pending_selection.as_deref()
}

#[test]
fn pressing_a_profile_chooses_that_one() {
    for name in ["work", "play"] {
        let mut b = picker();
        b.click(name);
        assert_eq!(chosen(&b), Some(name));
    }
}

#[test]
fn a_blank_profile_name_is_refused_and_a_typed_one_is_trimmed() {
    let mut b = picker();
    b.click("Create");
    assert_eq!(chosen(&b), None);
    assert!(b.shows("Profile name cannot be empty."));

    // The name field has no hint and no label: it goes by what it holds.
    b.click("");
    b.type_and_enter("  research  ");
    assert_eq!(chosen(&b), Some("research"));
    assert!(!b.shows("Profile name cannot be empty."));
}
