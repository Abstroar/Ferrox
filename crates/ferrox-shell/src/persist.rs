//! Saving and restoring the session, and keeping track of storage failures.

use crate::*;

/// The profile's storage failures, so a failed write is not mistaken for a
/// successful one. Each failure is logged; the latest is kept and shown in the
/// status bar until the user dismisses it.
#[derive(Debug, Default)]
pub(crate) struct StorageHealth {
    pub(crate) error: Option<String>,
}

impl StorageHealth {
    /// `result`'s value, or `None` after logging and recording the failure.
    /// `what` completes "Could not …", e.g. "save history".
    pub(crate) fn check<T>(&mut self, what: &str, result: anyhow::Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(e) => {
                tracing::warn!("storage: could not {what}: {e:#}");
                self.error = Some(format!("Could not {what}: {e:#}"));
                None
            }
        }
    }
}

/// The MCP reply to a history or bookmark command when the profile's database
/// could not be opened.
pub(crate) const STORE_UNAVAILABLE: &str =
    "this profile's storage could not be opened, so history and bookmarks are unavailable";

/// Open the profile's database, creating its directory if need be.
pub(crate) fn open_store_for_profile(profile_name: &str) -> anyhow::Result<ferrox_store::Store> {
    use anyhow::Context as _;
    let path = ferrox_config::db_path(profile_name)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let store = ferrox_store::Store::open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    tracing::info!("store opened at {}", path.display());
    Ok(store)
}

impl BrowserState {
    /// Reopen the profile's last session: its tabs in order, its groups, and
    /// the tab that was showing. Only that tab loads now; the others load when
    /// first shown (`pending_url`). The first tab reuses the initial blank one.
    pub(crate) fn restore_session(&mut self) {
        if !self.keeps_session {
            return;
        }
        let session = match ferrox_config::load_session(&self.profile.name) {
            Ok(Some(s)) if !s.tabs.is_empty() => s,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!("session: could not be read: {e:#}");
                return;
            }
        };
        for g in &session.groups {
            self.groups.push(TabGroup {
                id: g.id,
                name: g.name.clone(),
                color: g.color,
                collapsed: g.collapsed,
            });
            self.next_group_id = self.next_group_id.max(g.id + 1);
        }
        let active = session.active.min(session.tabs.len() - 1);
        for (i, saved) in session.tabs.iter().enumerate() {
            if i > 0 {
                let bounds = self.page_bounds_with(false);
                let (view, event_rx) = match new_view(self.engine.as_mut(), &self.window, bounds) {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::error!("session: a tab could not be reopened: {e:#}");
                        continue;
                    }
                };
                view.set_visible(false);
                let tab_id = format!("tab-{}", self.next_tab_id);
                self.next_tab_id += 1;
                self.tabs.push(TabState::new(view, event_rx, tab_id));
            }
            let Some(tab) = self.tabs.last_mut() else {
                continue;
            };
            tab.page_title = saved.title.clone();
            tab.url_input = saved.url.clone();
            tab.group_id = saved
                .group
                .filter(|id| session.groups.iter().any(|g| g.id == *id));
            tab.pending_url = Some(saved.url.clone());
        }
        // Show the tab that was showing, which loads it. Tab 0 is the visible
        // one now, so switching to it would be a no-op: load it directly.
        let active = active.min(self.tabs.len() - 1);
        if active == 0 {
            if let Some(url) = self.tabs[0].pending_url.take() {
                self.tabs[0].navigate(url);
            }
        } else {
            self.switch_tab(active);
        }
        self.saved_session = Some(self.session_snapshot());
        tracing::info!("session: {} tab(s) restored", self.tabs.len());
    }

    /// The session as it stands: every tab with somewhere to go back to (a
    /// blank tab is left out), the groups they are in, and which is showing.
    fn session_snapshot(&self) -> ferrox_config::Session {
        let mut session = ferrox_config::Session::default();
        for (i, tab) in self.tabs.iter().enumerate() {
            let url = tab
                .pending_url
                .clone()
                .unwrap_or_else(|| tab.current_url.clone());
            if url.is_empty() || url == "about:blank" {
                continue;
            }
            if i == self.active_tab {
                session.active = session.tabs.len();
            }
            session.tabs.push(ferrox_config::SessionTab {
                url,
                title: tab.page_title.clone(),
                group: tab.group_id,
            });
        }
        session.groups = self
            .groups
            .iter()
            .filter(|g| session.tabs.iter().any(|t| t.group == Some(g.id)))
            .map(|g| ferrox_config::SessionGroup {
                id: g.id,
                name: g.name.clone(),
                color: g.color,
                collapsed: g.collapsed,
            })
            .collect();
        session
    }

    /// Write the session if it changed since it was last written. Called every
    /// `SESSION_SAVE_INTERVAL` from `poll` — so a crash loses at most that
    /// much — and once more when the window closes. Comparing snapshots means
    /// nothing that changes a tab has to remember to say so.
    pub(crate) fn save_session(&mut self) {
        if !self.keeps_session {
            return;
        }
        let now = self.session_snapshot();
        if self.saved_session.as_ref() == Some(&now) {
            return;
        }
        let written = self.storage.check(
            "save the open tabs",
            ferrox_config::save_session(&self.profile.name, &now),
        );
        if written.is_some() {
            self.saved_session = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_storage_failure_is_kept_for_the_status_bar() {
        let mut health = StorageHealth::default();
        assert_eq!(health.check("save history", Ok(3)), Some(3));
        assert!(health.error.is_none());

        let failed: anyhow::Result<()> = Err(anyhow::anyhow!("disk full"));
        assert_eq!(health.check("save history", failed), None);
        assert_eq!(
            health.error.as_deref(),
            Some("Could not save history: disk full")
        );

        // A later success does not hide the failure; only dismissing does.
        assert_eq!(health.check("read bookmarks", Ok(())), Some(()));
        assert!(health.error.is_some());
    }
}
