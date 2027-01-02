//! Running a command on the active tab, once `gate.rs` has let it through.

use crate::tabs::marks_tab;
use crate::*;

/// Whether a command reads or acts on the active tab's web page — which, on
/// a browser page, is hidden and not what the user sees.
pub(crate) fn acts_on_page(cmd: &BrowserCommand) -> bool {
    use BrowserCommand as C;
    matches!(
        cmd,
        C::GetPageText { .. }
            | C::GetPageHtml
            | C::ExecuteJs { .. }
            | C::Scroll { .. }
            | C::FindText { .. }
            | C::Screenshot { .. }
            | C::ScreenshotElement { .. }
            | C::Snapshot { .. }
            | C::Click { .. }
            | C::Hover { .. }
            | C::Type { .. }
            | C::Select { .. }
            | C::PressKey { .. }
            | C::WaitFor { .. }
            | C::Reload
            | C::GoForward
    )
}

impl BrowserState {
    pub(crate) fn dispatch_command(
        &mut self,
        cmd: BrowserCommand,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        if let Some(page) = self.tab().internal {
            if acts_on_page(&cmd) {
                let _ = tx.send(BrowserResponse::Error(format!(
                    "the active tab shows {}, a browser page rather than a web page: \
                     navigate it, go back, or switch to another tab",
                    page.url()
                )));
                return;
            }
        }
        // Before it runs, so the requests it starts are seen. Here, so that a
        // command held for approval is covered too. A new tab has no page yet.
        if marks_tab(&cmd) && !matches!(cmd, BrowserCommand::NewTab { .. }) {
            self.tab_mut().watch_network();
        }
        match cmd {
            BrowserCommand::Navigate { url } => {
                // Answered when the load ends: an error if it failed, so the
                // model is told rather than having to read an error page.
                self.navigate_push(url);
                if self.tab().nav_loading {
                    self.tab_mut().nav_waiters.push(NavWaiter {
                        reply: tx,
                        started: false,
                        deadline: Instant::now() + NAVIGATE_WAIT,
                    });
                } else {
                    let _ = tx.send(BrowserResponse::Ok);
                }
            }
            BrowserCommand::GetUrl => {
                let _ = tx.send(BrowserResponse::Url(self.tab().live_url()));
            }
            BrowserCommand::ListTabs => {
                let tabs: Vec<ferrox_api::TabInfo> = self
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| ferrox_api::TabInfo {
                        id: t.tab_id.clone(),
                        url: t.live_url(),
                        title: match t.internal {
                            Some(page) => page.title().to_string(),
                            None => t.page_title.clone(),
                        },
                        active: i == self.active_tab,
                    })
                    .collect();
                let _ = tx.send(BrowserResponse::Tabs(tabs));
            }
            BrowserCommand::NewTab { url } => {
                self.new_tab(url);
                // The load is under way, but its requests are still to come.
                self.tab_mut().watch_network();
                let _ = tx.send(BrowserResponse::TabId(self.tab().tab_id.clone()));
            }
            BrowserCommand::CloseTab { tab_id } => {
                if let Some(i) = self.tabs.iter().position(|t| t.tab_id == tab_id) {
                    self.close_tab_at(i);
                    let _ = tx.send(BrowserResponse::Ok);
                } else {
                    let _ = tx.send(BrowserResponse::Error(format!("tab not found: {tab_id}")));
                }
            }
            BrowserCommand::SwitchTab { tab_id } => {
                if let Some(i) = self.tabs.iter().position(|t| t.tab_id == tab_id) {
                    self.switch_tab(i);
                    let _ = tx.send(BrowserResponse::Ok);
                } else {
                    let _ = tx.send(BrowserResponse::Error(format!("tab not found: {tab_id}")));
                }
            }
            // Told plainly when there is nowhere to go, rather than an OK
            // for a press that did nothing.
            BrowserCommand::GoBack => {
                if self.tab().can_go_back() {
                    self.go_back();
                    let _ = tx.send(BrowserResponse::Ok);
                } else {
                    let _ = tx.send(BrowserResponse::Error(
                        "there is no page to go back to in this tab".into(),
                    ));
                }
            }
            BrowserCommand::GoForward => {
                if self.tab().can_go_forward() {
                    self.go_forward();
                    let _ = tx.send(BrowserResponse::Ok);
                } else {
                    let _ = tx.send(BrowserResponse::Error(
                        "there is no page to go forward to in this tab".into(),
                    ));
                }
            }
            BrowserCommand::Reload => {
                self.reload();
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::Scroll { direction, pixels } => {
                let px = pixels.unwrap_or(200);
                let js = match direction {
                    ferrox_api::ScrollDirection::Up => format!("window.scrollBy(0, -{})", px),
                    ferrox_api::ScrollDirection::Down => format!("window.scrollBy(0, {})", px),
                    ferrox_api::ScrollDirection::Top => "window.scrollTo(0, 0)".to_string(),
                    ferrox_api::ScrollDirection::Bottom => {
                        "window.scrollTo(0, document.body.scrollHeight)".to_string()
                    }
                };
                self.tabs[self.active_tab].view.run_script(&js);
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::FindText { query } => {
                let escaped =
                    serde_json::to_string(&query).unwrap_or_else(|_| format!("\"{}\"", query));
                let js = format!("window.find({})", escaped);
                self.tabs[self.active_tab].view.run_script(&js);
                let _ = tx.send(BrowserResponse::Ok);
            }
            // A read that fails is an error to the model, not an empty list it
            // would take for "no history".
            BrowserCommand::GetHistory { limit } => {
                let n = limit.unwrap_or(50) as u32;
                let reply = match &self.store {
                    None => BrowserResponse::Error(STORE_UNAVAILABLE.into()),
                    Some(store) => {
                        match self.storage.check("read history", store.recent_history(n)) {
                            None => BrowserResponse::Error(
                                self.storage.error.clone().unwrap_or_default(),
                            ),
                            Some(entries) => BrowserResponse::History(
                                entries
                                    .into_iter()
                                    .map(|e| ferrox_api::HistoryEntry {
                                        url: e.url,
                                        title: e.title,
                                        visited_at: e.visited_at,
                                    })
                                    .collect(),
                            ),
                        }
                    }
                };
                let _ = tx.send(reply);
            }
            BrowserCommand::GetBookmarks => {
                let reply = match &self.store {
                    None => BrowserResponse::Error(STORE_UNAVAILABLE.into()),
                    Some(store) => match self.storage.check("read bookmarks", store.bookmarks()) {
                        None => {
                            BrowserResponse::Error(self.storage.error.clone().unwrap_or_default())
                        }
                        Some(bookmarks) => BrowserResponse::Bookmarks(
                            bookmarks
                                .into_iter()
                                .map(|b| ferrox_api::BookmarkEntry {
                                    url: b.url,
                                    title: b.title,
                                })
                                .collect(),
                        ),
                    },
                };
                let _ = tx.send(reply);
            }
            BrowserCommand::AddBookmark { url, title } => {
                let reply = match &self.store {
                    None => BrowserResponse::Error(STORE_UNAVAILABLE.into()),
                    Some(store) => {
                        self.bookmarks_dirty = true;
                        match self
                            .storage
                            .check("save the bookmark", store.add_bookmark(&url, Some(&title)))
                        {
                            Some(()) => {
                                self.set_star(&url, true);
                                BrowserResponse::Ok
                            }
                            None => BrowserResponse::Error(
                                self.storage.error.clone().unwrap_or_default(),
                            ),
                        }
                    }
                };
                let _ = tx.send(reply);
            }
            BrowserCommand::GetPageText { scope, from_page } => {
                let transformer = JsTransformer::Content {
                    scope,
                    from_page: from_page.unwrap_or(1),
                    tab_id: self.tab().tab_id.clone(),
                    nav: self.tab().nav_count,
                };
                self.inject_js(&content_script(scope), transformer, tx);
            }
            BrowserCommand::GetPageHtml => {
                self.inject_js(
                    "document.documentElement.outerHTML",
                    JsTransformer::Html,
                    tx,
                );
            }
            BrowserCommand::ExecuteJs { code } => {
                self.inject_js(&code, JsTransformer::Exec, tx);
            }
            BrowserCommand::Screenshot { options } if options.full_page => {
                self.capture_full_page(options, tx);
            }
            BrowserCommand::Screenshot { options } => {
                self.capture_viewport(options, tx);
            }
            BrowserCommand::ScreenshotElement { target, options } => {
                self.capture_element(&target, options, tx);
            }
            BrowserCommand::Snapshot { limit } => {
                self.inject_js(&snapshot_script(limit), JsTransformer::Snapshot, tx);
            }
            BrowserCommand::Click { target } => {
                let js = action_script("click", Some(&target), serde_json::Value::Null);
                self.inject_js(&js, JsTransformer::Action, tx);
            }
            BrowserCommand::Hover { target } => {
                let js = action_script("hover", Some(&target), serde_json::Value::Null);
                self.inject_js(&js, JsTransformer::Action, tx);
            }
            BrowserCommand::Type {
                target,
                text,
                clear,
                submit,
            } => {
                let extra = serde_json::json!({ "text": text, "clear": clear, "submit": submit });
                self.inject_js(
                    &action_script("type", Some(&target), extra),
                    JsTransformer::Action,
                    tx,
                );
            }
            BrowserCommand::Select { target, values } => {
                let extra = serde_json::json!({ "values": values });
                self.inject_js(
                    &action_script("select", Some(&target), extra),
                    JsTransformer::Action,
                    tx,
                );
            }
            BrowserCommand::WaitFor { condition, timeout } => {
                self.start_wait(&condition, timeout, tx);
            }
            BrowserCommand::Events { query } => {
                // Whatever the previous commands changed is in the log first.
                self.record_tab_changes();
                self.events.start(query, tx);
            }
            BrowserCommand::PressKey { target, key } => {
                let extra = serde_json::json!({ "key": key });
                self.inject_js(
                    &action_script("press", target.as_ref(), extra),
                    JsTransformer::Action,
                    tx,
                );
            }
            // The window answers these: they need the chrome, not a page.
            #[cfg(feature = "dev-tools")]
            BrowserCommand::Dev(dev) => self.dev_queue.push((dev, tx)),
            #[cfg(not(feature = "dev-tools"))]
            BrowserCommand::Dev(_) => {
                let _ = tx.send(BrowserResponse::Error(
                    "development tools are not in this build".into(),
                ));
            }
        }
    }

    /// Run `js` in the active tab and answer `tx` when the callback comes back.
    ///
    /// The request id lives in the callback closure, so a result can only ever
    /// reach the command that asked for it, however WebView2 orders them.
    pub(crate) fn inject_js(
        &mut self,
        js: &str,
        transformer: JsTransformer,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        let id = self.mcp_pending_js.register(transformer, tx);
        let js_tx = self.mcp_js_result_tx.clone();
        if let Err(e) = self.tabs[self.active_tab].view.run_script_with_result(
            js,
            Box::new(move |raw| {
                let _ = js_tx.send((id, raw));
            }),
        ) {
            self.mcp_pending_js.fail(id, e);
        }
    }
}
