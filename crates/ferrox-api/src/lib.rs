//! ferrox-api — internal command bus
//!
//! Typed message-passing layer between the MCP server and the winit event loop.
//! Leaf crate: no ferrox dependencies.

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

// ── Data types ────────────────────────────────────────────────────────────────

/// Snapshot of a single browser tab.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TabInfo {
    /// Stable per-session identifier for this tab (e.g. "tab-0", "tab-1").
    pub id:     String,
    pub url:    String,
    pub title:  String,
    pub active: bool,
}

/// A single history entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    pub url:        String,
    pub title:      Option<String>,
    /// Unix timestamp (seconds since epoch).
    pub visited_at: i64,
}

/// A single bookmark.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BookmarkEntry {
    pub url:   String,
    pub title: Option<String>,
}

/// Scroll direction for the `Scroll` command.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum ScrollDirection {
    Up,
    Down,
    Top,
    Bottom,
}

// ── Command ───────────────────────────────────────────────────────────────────

/// Every action an MCP tool can ask the browser to perform.
#[derive(Debug)]
pub enum BrowserCommand {
    Navigate       { url: String },
    GetUrl,
    GetPageText,
    GetPageHtml,
    ListTabs,
    NewTab         { url: Option<String> },
    CloseTab       { tab_id: String },
    SwitchTab      { tab_id: String },
    GoBack,
    GoForward,
    Reload,
    ExecuteJs      { code: String },
    Scroll         { direction: ScrollDirection, pixels: Option<u32> },
    FindText       { query: String },
    GetHistory     { limit: Option<usize> },
    GetBookmarks,
    AddBookmark    { url: String, title: String },
    TakeScreenshot,
}

// ── Response ──────────────────────────────────────────────────────────────────

/// Return value sent back over the oneshot channel after a `BrowserCommand`.
#[derive(Debug)]
pub enum BrowserResponse {
    Ok,
    Url(String),
    Text(String),
    Html(String),
    Tabs(Vec<TabInfo>),
    TabId(String),
    JsResult(serde_json::Value),
    History(Vec<HistoryEntry>),
    Bookmarks(Vec<BookmarkEntry>),
    Screenshot(Vec<u8>),
    Error(String),
}

// ── Channel bus ───────────────────────────────────────────────────────────────

/// A `(BrowserCommand, reply_channel)` pair sent through the bus.
pub type CommandRequest = (BrowserCommand, oneshot::Sender<BrowserResponse>);

/// Sending half of the command bus. `Send + Clone` — safe to move into tokio tasks.
#[derive(Clone)]
pub struct CommandSender(mpsc::Sender<CommandRequest>);

/// Receiving half of the command bus. Held by `ferrox-shell`'s winit event loop.
pub struct CommandReceiver(mpsc::Receiver<CommandRequest>);

impl CommandSender {
    /// Send a command and wait for the browser to respond.
    ///
    /// Returns `Err` only if the browser's event loop has shut down.
    pub async fn send(&self, cmd: BrowserCommand) -> Result<BrowserResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.0
            .send((cmd, tx))
            .await
            .map_err(|_| "browser closed".to_string())?;
        rx.await.map_err(|_| "browser did not respond".to_string())
    }
}

impl CommandReceiver {
    /// Non-blocking poll — used by the winit `AboutToWait` handler.
    pub fn try_recv(&mut self) -> Option<CommandRequest> {
        self.0.try_recv().ok()
    }

    /// Blocking async receive — for use in the ferrox-mcp server task.
    pub async fn recv(&mut self) -> Option<CommandRequest> {
        self.0.recv().await
    }
}

/// Create a new command bus. Returns `(sender, receiver)`.
///
/// The `CommandSender` goes to the MCP server; the `CommandReceiver` goes to
/// `ferrox-shell`'s winit event loop.
pub fn command_bus() -> (CommandSender, CommandReceiver) {
    let (tx, rx) = mpsc::channel(64);
    (CommandSender(tx), CommandReceiver(rx))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>(_: &T) {}
    fn assert_clone<T: Clone>(_: &T) {}

    #[test]
    fn sender_is_send_and_clone() {
        let (sender, _) = command_bus();
        assert_send(&sender);
        assert_clone(&sender);
        let _ = sender.clone();
    }

    #[test]
    fn try_recv_empty_on_fresh_bus() {
        let (_, mut rx) = command_bus();
        assert!(rx.try_recv().is_none());
    }

    #[tokio::test]
    async fn round_trip_navigate() {
        let (sender, mut rx) = command_bus();

        tokio::spawn(async move {
            sender
                .send(BrowserCommand::Navigate {
                    url: "https://example.com".into(),
                })
                .await
                .unwrap();
        });

        let (cmd, tx) = rx.recv().await.expect("command received");
        assert!(matches!(cmd, BrowserCommand::Navigate { url } if url == "https://example.com"));
        let _ = tx.send(BrowserResponse::Ok);
    }

    #[tokio::test]
    async fn round_trip_get_url() {
        let (sender, mut rx) = command_bus();

        let handle = tokio::spawn(async move { sender.send(BrowserCommand::GetUrl).await.unwrap() });

        let (cmd, tx) = rx.recv().await.unwrap();
        assert!(matches!(cmd, BrowserCommand::GetUrl));
        let _ = tx.send(BrowserResponse::Url("https://test.com".into()));

        let resp = handle.await.unwrap();
        assert!(matches!(resp, BrowserResponse::Url(u) if u == "https://test.com"));
    }

    #[tokio::test]
    async fn round_trip_list_tabs() {
        let (sender, mut rx) = command_bus();

        let tabs = vec![
            TabInfo { id: "tab-0".into(), url: "https://a.com".into(), title: "A".into(), active: true },
            TabInfo { id: "tab-1".into(), url: "https://b.com".into(), title: "B".into(), active: false },
        ];
        let expected = tabs.clone();

        let handle =
            tokio::spawn(async move { sender.send(BrowserCommand::ListTabs).await.unwrap() });

        let (_, tx) = rx.recv().await.unwrap();
        let _ = tx.send(BrowserResponse::Tabs(tabs));

        let resp = handle.await.unwrap();
        if let BrowserResponse::Tabs(t) = resp {
            assert_eq!(t, expected);
        } else {
            panic!("expected Tabs response");
        }
    }

    #[tokio::test]
    async fn round_trip_get_history() {
        let (sender, mut rx) = command_bus();

        let entries = vec![HistoryEntry {
            url:        "https://x.com".into(),
            title:      Some("X".into()),
            visited_at: 1_000_000,
        }];
        let expected = entries.clone();

        let handle = tokio::spawn(async move {
            sender.send(BrowserCommand::GetHistory { limit: Some(10) }).await.unwrap()
        });

        let (cmd, tx) = rx.recv().await.unwrap();
        assert!(matches!(cmd, BrowserCommand::GetHistory { limit: Some(10) }));
        let _ = tx.send(BrowserResponse::History(entries));

        let resp = handle.await.unwrap();
        if let BrowserResponse::History(h) = resp {
            assert_eq!(h, expected);
        } else {
            panic!("expected History response");
        }
    }

    #[tokio::test]
    async fn round_trip_error_response() {
        let (sender, mut rx) = command_bus();

        let handle =
            tokio::spawn(async move { sender.send(BrowserCommand::GetUrl).await.unwrap() });

        let (_, tx) = rx.recv().await.unwrap();
        let _ = tx.send(BrowserResponse::Error("not ready".into()));

        let resp = handle.await.unwrap();
        assert!(matches!(resp, BrowserResponse::Error(msg) if msg == "not ready"));
    }

    #[tokio::test]
    async fn multiple_commands_in_sequence() {
        let (sender, mut rx) = command_bus();
        let s2 = sender.clone();

        tokio::spawn(async move {
            let _ = sender.send(BrowserCommand::GoBack).await;
            let _ = s2.send(BrowserCommand::GoForward).await;
        });

        let (cmd1, tx1) = rx.recv().await.unwrap();
        assert!(matches!(cmd1, BrowserCommand::GoBack));
        let _ = tx1.send(BrowserResponse::Ok);

        let (cmd2, tx2) = rx.recv().await.unwrap();
        assert!(matches!(cmd2, BrowserCommand::GoForward));
        let _ = tx2.send(BrowserResponse::Ok);
    }

    #[test]
    fn tab_info_serializes() {
        let t = TabInfo {
            id:     "tab-0".into(),
            url:    "https://example.com".into(),
            title:  "Example".into(),
            active: true,
        };
        let json = serde_json::to_string(&t).unwrap();
        let back: TabInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(t, back);
    }

    #[test]
    fn history_entry_serializes() {
        let e = HistoryEntry {
            url:        "https://example.com".into(),
            title:      Some("Example".into()),
            visited_at: 1_700_000_000,
        };
        let json = serde_json::to_string(&e).unwrap();
        let back: HistoryEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(e, back);
    }

    #[test]
    fn bookmark_entry_serializes() {
        let b = BookmarkEntry { url: "https://example.com".into(), title: None };
        let json = serde_json::to_string(&b).unwrap();
        let back: BookmarkEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(b, back);
    }

    #[tokio::test]
    async fn send_after_receiver_drop_returns_error() {
        let (sender, rx) = command_bus();
        drop(rx);
        let result = sender.send(BrowserCommand::GetUrl).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn round_trip_new_tab() {
        let (sender, mut rx) = command_bus();

        let handle = tokio::spawn(async move {
            sender
                .send(BrowserCommand::NewTab { url: Some("https://rust-lang.org".into()) })
                .await
                .unwrap()
        });

        let (cmd, tx) = rx.recv().await.unwrap();
        assert!(
            matches!(cmd, BrowserCommand::NewTab { url: Some(u) } if u == "https://rust-lang.org")
        );
        let _ = tx.send(BrowserResponse::TabId("tab-1".into()));

        let resp = handle.await.unwrap();
        assert!(matches!(resp, BrowserResponse::TabId(id) if id == "tab-1"));
    }

    #[tokio::test]
    async fn round_trip_execute_js() {
        let (sender, mut rx) = command_bus();

        let handle = tokio::spawn(async move {
            sender
                .send(BrowserCommand::ExecuteJs { code: "1 + 1".into() })
                .await
                .unwrap()
        });

        let (cmd, tx) = rx.recv().await.unwrap();
        assert!(matches!(cmd, BrowserCommand::ExecuteJs { code } if code == "1 + 1"));
        let _ = tx.send(BrowserResponse::JsResult(serde_json::json!(2)));

        let resp = handle.await.unwrap();
        assert!(matches!(resp, BrowserResponse::JsResult(v) if v == serde_json::json!(2)));
    }
}
