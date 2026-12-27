//! What the chrome does when it is used: each test draws the real chrome over
//! a stand-in page (`testing.rs`), presses its buttons with the pointer, and
//! looks at what the browser and the page were told.

use crate::testing::{Browser, View, PAGE};
use crate::*;
use ferrox_config::TabPlacement;

fn browser() -> Browser {
    Browser::new(1000, 640, |_| {})
}

fn bounds(view: &View) -> Bounds {
    view.bounds.get().expect("the page has been placed")
}

/// Ask for a click on the page, as `[mcp] confirm` holds it; the answer
/// arrives on the receiver.
fn ask_approval(b: &mut Browser) -> oneshot::Receiver<BrowserResponse> {
    let (reply, answer) = oneshot::channel();
    let tab = b.state.tab();
    let url = tab.live_url();
    let pending = approval::Pending {
        cmd: BrowserCommand::Scroll {
            direction: ferrox_api::ScrollDirection::Top,
            pixels: None,
        },
        reply,
        tool: "browser_scroll",
        key: "browser_scroll".into(),
        summary: "scroll the page".into(),
        tab_id: tab.tab_id.clone(),
        site: page_origin(&url).unwrap_or(url),
        // Already due, so the countdown always reads 0: only `poll` refuses
        // it, and these tests do not run that.
        deadline: Instant::now(),
    };
    b.state.approvals.ask(pending);
    b.settle();
    answer
}

fn permission(id: u64, kind: i32) -> tabs::PermissionAsk {
    tabs::PermissionAsk {
        id,
        kind,
        site: "maps.example".into(),
    }
}

fn download(id: u64, name: &str, received: u64, state: DownloadState) -> Download {
    Download {
        id,
        path: PathBuf::from(name),
        received,
        total: Some(4 << 20),
        state,
    }
}

#[test]
fn new_tab_opens_a_tab_and_shows_only_its_page() {
    let mut b = browser();
    b.click("New tab");
    assert_eq!(b.state.tabs.len(), 2);
    assert_eq!(b.state.active_tab, 1);
    assert!(!b.view(0).visible.get());
    assert!(b.view(1).visible.get());
}

#[test]
fn an_address_typed_with_enter_is_opened_and_words_are_searched_for() {
    let mut b = browser();
    b.click("Search or enter an address");
    b.type_and_enter("example.com");
    assert_eq!(*b.view(0).loaded.borrow(), ["https://example.com"]);

    let mut b = browser();
    b.click("Search or enter an address");
    b.type_and_enter("borrow checker");
    let loaded = b.view(0).loaded.borrow().clone();
    assert_eq!(loaded.len(), 1);
    assert!(loaded[0].contains("duckduckgo.com"), "{loaded:?}");
}

#[test]
fn a_named_group_takes_the_active_tab() {
    for tabs in [TabPlacement::Side, TabPlacement::Top] {
        let mut b = Browser::new(1000, 640, |p| p.ui.tabs = tabs);
        b.click("New group");
        b.type_and_enter("Work");
        assert_eq!(b.state.groups.len(), 1);
        assert_eq!(b.state.groups[0].name, "Work");
        assert_eq!(b.state.tab().group_id, Some(b.state.groups[0].id));
        assert!(b.state.group_input.is_none());

        b.click("Group Work");
        assert!(b.state.groups[0].collapsed);
    }
}

#[test]
fn a_permission_is_answered_with_the_button_pressed_and_the_next_is_asked() {
    let mut b = browser();
    b.state.tab_mut().permissions = vec![permission(1, 7), permission(2, 3)];
    b.settle();
    b.click("Allow");
    assert_eq!(*b.view(0).answers.borrow(), [(1, true)]);
    b.click("Block");
    assert_eq!(*b.view(0).answers.borrow(), [(1, true), (2, false)]);
    assert!(!b.shows("Allow"), "the bar goes once nothing is asked");
}

#[test]
fn allow_runs_the_held_command_and_deny_refuses_it() {
    let mut b = browser();
    let mut answer = ask_approval(&mut b);
    b.click("Allow");
    assert_eq!(b.view(0).scripts.borrow().len(), 1);
    assert!(!matches!(answer.try_recv(), Ok(BrowserResponse::Error(_))));

    let mut b = browser();
    let mut answer = ask_approval(&mut b);
    b.click("Deny");
    assert!(b.view(0).scripts.borrow().is_empty());
    assert!(matches!(answer.try_recv(), Ok(BrowserResponse::Error(_))));
}

/// What the model asks and where must stay readable however narrow the bar.
#[test]
fn the_approval_bar_never_draws_its_texts_over_each_other() {
    for width in [1000, 1200, 1600] {
        let mut b = Browser::new(width, 640, |_| {});
        b.state.tab_mut().current_url = "https://a-rather-long-site-name.example/".into();
        b.state.tab_mut().show_sidebar = true;
        drop(ask_approval(&mut b));
        let ask = b.rect_where(|name| name.starts_with("The model wants to"));
        let note = b.rect_where(|name| name.ends_with("0 s"));
        let allow = b.rect_where(|name| name == "Allow");
        assert!(ask.width() > 60.0, "{width}: no room for the request");
        assert!(ask.max.x <= note.min.x, "{width}: {ask:?} over {note:?}");
        assert!(
            note.max.x <= allow.min.x,
            "{width}: {note:?} over {allow:?}"
        );
    }
}

#[test]
fn cancel_on_the_shelf_reaches_the_engine_and_clear_keeps_what_is_running() {
    let mut b = browser();
    b.state.downloads = vec![
        download(4, "big.iso", 1 << 20, DownloadState::Running),
        download(3, "notes.pdf", 4 << 20, DownloadState::Done),
    ];
    b.state.set_shelf_open(true);
    b.settle();
    b.click("Cancel download");
    assert_eq!(b.cancelled_downloads(), [4]);
    b.click("Clear finished downloads");
    let left: Vec<u64> = b.state.downloads.iter().map(|d| d.id).collect();
    assert_eq!(left, [4]);
}

/// Every bar that comes takes its room from the page, and gives it back.
#[test]
fn the_page_makes_room_for_each_bar_and_takes_it_back() {
    let mut b = browser();
    let whole = bounds(&b.view(0));

    b.click("AI sidebar");
    let beside = bounds(&b.view(0));
    assert_eq!(whole.width - beside.width, b.state.layout.sizes.sidebar);
    b.click("AI sidebar");
    assert_eq!(bounds(&b.view(0)), whole);

    b.state.tab_mut().find_bar_open = true;
    b.settle();
    assert_eq!(
        bounds(&b.view(0)).y - whole.y,
        b.state.layout.sizes.find,
        "the find bar pushes the page down"
    );
    b.click("Close find");
    assert_eq!(bounds(&b.view(0)), whole);

    b.state.storage.error = Some("Could not save history: disk full".into());
    b.settle();
    assert_eq!(
        whole.height - bounds(&b.view(0)).height,
        b.state.layout.sizes.status
    );
    b.click("Dismiss");
    assert_eq!(bounds(&b.view(0)), whole);
}

/// The page is a native window over whatever egui draws under it, so a pixel
/// of chrome there is chrome the user cannot see: how find in page was once
/// invisible. And an edge left bare would be a gap beside the page.
#[test]
fn the_chrome_draws_nothing_where_the_page_is_and_fills_the_rest() {
    for tabs in [TabPlacement::Side, TabPlacement::Top] {
        let mut b = everything_open(|p| p.ui.tabs = tabs);
        // Kept off the page's own colour, so a bare gap can be told apart.
        b.state.profile.theme.background = "#202124".into();
        b.settle();
        let page = bounds(&b.view(b.state.active_tab));
        let picture = b.picture();
        let inside = |x, y| {
            (page.x..page.x + page.width).contains(&x)
                && (page.y..page.y + page.height).contains(&y)
        };
        let drawn_over = picture
            .enumerate_pixels()
            .filter(|(x, y, p)| inside(*x, *y) && p.0 != PAGE)
            .count();
        assert_eq!(drawn_over, 0, "{tabs:?}: chrome under the page");
        // Just outside each edge of the page.
        let (right, bottom) = (page.x + page.width, page.y + page.height);
        let (cx, cy) = (page.x + page.width / 2, page.y + page.height / 2);
        let mut around = vec![(cx, page.y - 1), (right, cy), (cx, bottom)];
        if page.x > 0 {
            around.push((page.x - 1, cy));
        }
        for (x, y) in around {
            assert_ne!(picture.get_pixel(x, y).0, PAGE, "{tabs:?}: gap at {x},{y}");
        }
    }
}

/// A frame that changes nothing costs no drawing, and one that changes the
/// address does not repaint the whole window. That neither leaves anything
/// unpainted is checked by `Browser` on every frame of every test.
#[test]
fn a_still_window_paints_nothing_and_a_small_change_a_small_part() {
    let mut b = browser();
    // Only a page can be bookmarked.
    b.state.tab_mut().current_url = "https://example.com/".into();
    b.settle();
    assert_eq!(b.paint, paint::Paint::Nothing);
    b.state.tab_mut().is_bookmarked = true;
    b.frame(vec![]);
    let paint::Paint::Parts(areas) = &b.paint else {
        panic!("{:?}", b.paint);
    };
    let toolbar = b.state.layout.sizes.toolbar + 1;
    assert!(
        areas.iter().all(|a| a.y + a.height.get() <= toolbar),
        "only the toolbar: {areas:?}"
    );
}

/// Tabs in and out of a group, one the model works in, and every bar showing.
/// Nothing in it depends on the time or the machine. The snapshots draw it.
pub(super) fn everything_open(
    configure: impl FnOnce(&mut ferrox_config::ProfileConfig),
) -> Browser {
    let mut b = Browser::new(1000, 640, configure);
    let s = &mut b.state;
    for (i, (title, url)) in [
        (
            "The Rust Programming Language",
            "https://www.rust-lang.org/learn",
        ),
        ("Maps", "https://maps.example/"),
        (
            "A page with a long title that has to be cut",
            "http://127.0.0.1:8080/a",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 {
            s.new_tab(None);
        }
        let tab = s.tab_mut();
        tab.page_title = title.into();
        tab.current_url = url.into();
        tab.url_input = url.into();
    }
    // A plain square: how the icon is decoded is tested elsewhere.
    s.tabs[1].favicon_pixels = Some(([40, 130, 220, 255].repeat(16 * 16), 16, 16));
    let group = s.create_group("Work");
    s.assign_tab_to_group(1, Some(group));
    s.assign_tab_to_group(2, Some(group));
    s.switch_tab(0);

    let tab = s.tab_mut();
    tab.is_bookmarked = true;
    tab.find_bar_open = true;
    tab.find_query = "ownership".into();
    tab.permissions = vec![permission(1, 3), permission(2, 7)];
    tab.show_sidebar = true;
    tab.ai_chat = vec![ChatEntry {
        question: "What is this page about?".into(),
        answer: "Ways to learn Rust: the book, a course and examples.".into(),
        status: ChatStatus::Answered,
    }];
    s.downloads = vec![
        download(3, "big.iso", 1 << 20, DownloadState::Running),
        download(2, "notes.pdf", 4 << 20, DownloadState::Done),
        download(1, "lost.zip", 0, DownloadState::Failed("disk full".into())),
    ];
    s.set_shelf_open(true);
    s.storage.error = Some("Could not save history: disk full".into());
    drop(ask_approval(&mut b));
    b
}
