//! The sidebar's panes, used as a user would: switching between them, asking
//! about the page, and opening and removing bookmarks.

use crate::testing::Browser;
use ferrox_api::{BrowserCommand, BrowserResponse};
use ferrox_store::{AuditEntry, AuditOutcome};

fn with_sidebar() -> Browser {
    let mut b = Browser::new(1000, 640, |_| {});
    b.click("AI sidebar");
    b
}

/// Bookmarks for `one.example` and `two.example`, in the store.
fn two_bookmarks(b: &mut Browser) {
    let store = b.state.store.as_ref().unwrap();
    store
        .add_bookmark("https://one.example/", Some("One"))
        .unwrap();
    store
        .add_bookmark("https://two.example/", Some("Two"))
        .unwrap();
    b.state.bookmarks_dirty = true;
    b.settle();
}

fn bookmarked(b: &Browser) -> Vec<String> {
    let store = b.state.store.as_ref().unwrap();
    let mut urls: Vec<String> = store
        .bookmarks()
        .unwrap()
        .into_iter()
        .map(|b| b.url)
        .collect();
    urls.sort();
    urls
}

#[test]
fn each_tab_keeps_the_sidebar_pane_chosen_in_it() {
    let mut b = with_sidebar();
    b.state.audit.recent = [AuditEntry {
        id: 1,
        started_at_ms: 0,
        tool: "browser_click".into(),
        args: "ref=e12".into(),
        outcome: AuditOutcome::Ok,
        detail: None,
        duration_ms: None,
    }]
    .into();
    b.click("Activity");
    assert!(b.shows("ref=e12"), "the model's activity is listed");
    assert!(!b.shows("Ask about this page"));

    b.click("New tab");
    b.click("AI sidebar");
    assert!(b.shows("Ask about this page"), "a new tab starts on AI");
    b.click("Bookmarks");
    assert!(b.shows("No bookmarks yet. Press the star, or Ctrl+D, to add one."));

    b.state.switch_tab(0);
    b.settle();
    assert!(b.shows("ref=e12"), "the first tab is still on Activity");
}

#[test]
fn a_question_entered_in_the_ai_pane_reads_the_page_and_new_chat_forgets_it() {
    let mut b = with_sidebar();
    b.click("Ask about this page");
    b.type_and_enter("What is this?");
    let tab = b.state.tab();
    assert_eq!(tab.ai_chat.len(), 1);
    assert_eq!(tab.ai_chat[0].question, "What is this?");
    assert!(tab.ai_input.is_empty());
    assert_eq!(b.view(0).scripts.borrow().len(), 1, "the page was read");

    // While an answer is coming, the conversation cannot be thrown away and
    // a second question is not sent.
    b.click("Ask about this page");
    b.type_and_enter("And this?");
    assert_eq!(b.state.tab().ai_chat.len(), 1);

    b.state.tab_mut().ai_loading = false;
    b.settle();
    b.click("New chat");
    assert!(b.state.tab().ai_chat.is_empty());
}

#[test]
fn a_model_picked_in_the_ai_pane_is_used_and_saved_to_the_profile() {
    let mut b = with_sidebar();
    let (id, name) = *ferrox_ai::MODELS
        .iter()
        .find(|(id, _)| *id != ferrox_ai::DEFAULT_MODEL)
        .unwrap();
    b.click(ferrox_ai::model_name(ferrox_ai::DEFAULT_MODEL));
    b.click(name);
    assert_eq!(b.state.ai_model(), id);
    let written = b.saves.written.borrow();
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].ai.model.as_deref(), Some(id));
}

#[test]
fn an_api_key_entered_in_the_ai_pane_is_stored_without_its_spaces() {
    // The field is not offered when the environment supplies a key.
    if std::env::var_os("ANTHROPIC_API_KEY").is_some() {
        return;
    }
    let mut b = Browser::new(1000, 640, |_| {});
    b.state.store = Some(ferrox_store::Store::open_in_memory().unwrap());
    b.click("AI sidebar");
    b.click("sk-ant-…");
    b.frame(vec![egui::Event::Text("  sk-ant-test  ".into())]);
    b.settle();
    b.click("Save key");
    let stored = b.state.store.as_ref().unwrap().get_api_key().unwrap();
    assert_eq!(stored.as_deref(), Some("sk-ant-test"));
    assert!(b.state.tab().api_key_input.is_empty());
    assert!(!b.shows("Save key"), "the field goes once there is a key");
}

#[test]
fn a_bookmark_in_the_sidebar_opens_in_the_current_tab() {
    let mut b = with_sidebar();
    two_bookmarks(&mut b);
    b.click("Bookmarks");
    b.click("Two");
    assert_eq!(*b.view(0).loaded.borrow(), ["https://two.example/"]);
    assert_eq!(b.state.tabs.len(), 1);
}

#[test]
fn removing_a_sidebar_bookmark_removes_that_one_and_every_tabs_star_for_it() {
    let mut b = with_sidebar();
    two_bookmarks(&mut b);
    // Two tabs on the page whose bookmark goes, one on the other.
    for (i, url) in [
        "https://one.example/",
        "https://two.example/",
        "https://one.example/",
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 {
            b.state.new_tab(None);
        }
        b.state.tab_mut().current_url = url.into();
        b.state.tab_mut().is_bookmarked = true;
    }
    b.state.switch_tab(0);
    b.settle();
    b.click("Bookmarks");
    b.click_beside("Remove bookmark", "One");
    assert_eq!(bookmarked(&b), ["https://two.example/"]);
    assert!(!b.shows("One"), "the row goes");
    let stars: Vec<bool> = b.state.tabs.iter().map(|t| t.is_bookmarked).collect();
    assert_eq!(stars, [false, true, false]);
}

#[test]
fn the_star_is_the_same_in_every_tab_on_a_page() {
    let mut b = Browser::new(1000, 640, |_| {});
    b.state.tab_mut().current_url = "https://one.example/".into();
    b.state.new_tab(None);
    b.state.tab_mut().current_url = "https://one.example/".into();
    b.state.toggle_bookmark();
    assert!(b.state.tabs.iter().all(|t| t.is_bookmarked));
    b.state.toggle_bookmark();
    assert!(b.state.tabs.iter().all(|t| !t.is_bookmarked));
    assert!(bookmarked(&b).is_empty());
}

#[test]
fn a_bookmark_the_model_adds_fills_the_star_in_every_tab_on_that_page() {
    let mut b = Browser::new(1000, 640, |_| {});
    for (i, url) in ["https://one.example/", "https://two.example/"]
        .into_iter()
        .enumerate()
    {
        if i > 0 {
            b.state.new_tab(None);
        }
        b.state.tab_mut().current_url = url.into();
    }
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    b.state.dispatch_command(
        BrowserCommand::AddBookmark {
            url: "https://one.example/".into(),
            title: "One".into(),
        },
        tx,
    );
    assert!(matches!(rx.try_recv(), Ok(BrowserResponse::Ok)));
    let stars: Vec<bool> = b.state.tabs.iter().map(|t| t.is_bookmarked).collect();
    assert_eq!(stars, [true, false]);
}
