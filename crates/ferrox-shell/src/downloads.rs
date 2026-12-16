//! Downloads and the download shelf.

use crate::*;

/// One download on the shelf.
pub(crate) struct Download {
    pub(crate) id: u64,
    /// Where it is being saved.
    pub(crate) path: PathBuf,
    pub(crate) received: u64,
    pub(crate) total: Option<u64>,
    pub(crate) state: DownloadState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DownloadState {
    Running,
    Done,
    Cancelled,
    Failed(String),
}

impl Download {
    pub(crate) fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".into())
    }

    /// What the shelf says under the name.
    pub(crate) fn status(&self) -> String {
        match &self.state {
            DownloadState::Running => match self.total {
                Some(total) => format!(
                    "{}% · {} of {}",
                    (self.received * 100).checked_div(total).unwrap_or(0),
                    human_bytes(self.received),
                    human_bytes(total)
                ),
                None => human_bytes(self.received),
            },
            DownloadState::Done => human_bytes(self.total.unwrap_or(self.received)),
            DownloadState::Cancelled => "Cancelled".into(),
            DownloadState::Failed(why) => format!("Failed — {why}"),
        }
    }
}

/// A byte count the way a person reads one.
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// Open Explorer with `path` selected.
pub(crate) fn show_in_folder(path: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer parses its own command line: the path must be quoted
        // after the comma, which `arg` would not do.
        let result = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
        if let Err(e) = result {
            tracing::warn!("could not open Explorer: {e}");
        }
    }
    #[cfg(not(windows))]
    tracing::info!("show in folder is not implemented here: {}", path.display());
}

impl BrowserState {
    pub(crate) fn shelf_showing(&self) -> bool {
        self.shelf_open && !self.downloads.is_empty()
    }

    /// Show or hide the shelf, resizing the pages to make room.
    pub(crate) fn set_shelf_open(&mut self, open: bool) {
        if self.shelf_open != open {
            self.shelf_open = open;
            self.resize_webviews();
        }
    }

    /// Apply what the engine said about downloads. A new one opens the shelf.
    pub(crate) fn poll_downloads(&mut self) -> bool {
        let mut changed = false;
        while let Ok(event) = self.download_rx.try_recv() {
            changed = true;
            match event {
                DownloadEvent::Started {
                    id,
                    url,
                    path,
                    total,
                } => {
                    tracing::info!("download {id} started: {url} -> {}", path.display());
                    self.events.record(
                        None,
                        EventKind::DownloadStarted {
                            id,
                            url: url.clone(),
                            path: path.display().to_string(),
                        },
                    );
                    // An aborted navigation waiting on this was this download.
                    for tab in &mut self.tabs {
                        tab.settle_abort(true);
                    }
                    self.downloads.insert(
                        0,
                        Download {
                            id,
                            path,
                            received: 0,
                            total,
                            state: DownloadState::Running,
                        },
                    );
                    self.set_shelf_open(true);
                }
                DownloadEvent::Progress {
                    id,
                    received,
                    total,
                } => {
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        d.received = received;
                        d.total = total.or(d.total);
                    }
                }
                DownloadEvent::Finished { id, path, outcome } => {
                    tracing::info!("download {id} finished: {outcome:?}");
                    let shown = match self.downloads.iter().find(|d| d.id == id) {
                        Some(d) if path.as_os_str().is_empty() => d.path.display().to_string(),
                        _ => path.display().to_string(),
                    };
                    let (result, error) = match &outcome {
                        DownloadOutcome::Completed => (DownloadResult::Completed, None),
                        DownloadOutcome::Cancelled => (DownloadResult::Cancelled, None),
                        DownloadOutcome::Failed(why) => (DownloadResult::Failed, Some(why.clone())),
                    };
                    self.events.record(
                        None,
                        EventKind::DownloadFinished {
                            id,
                            path: shown,
                            outcome: result,
                            error,
                        },
                    );
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        if !path.as_os_str().is_empty() {
                            d.path = path;
                        }
                        d.state = match outcome {
                            DownloadOutcome::Completed => {
                                d.total = Some(d.total.unwrap_or(d.received).max(d.received));
                                DownloadState::Done
                            }
                            DownloadOutcome::Cancelled => DownloadState::Cancelled,
                            DownloadOutcome::Failed(why) => DownloadState::Failed(why),
                        };
                    }
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_counts_read_naturally() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(250 * 1024 * 1024), "250 MB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn a_download_says_how_far_along_it_is() {
        let mut d = Download {
            id: 1,
            path: PathBuf::from("C:/dl/report.pdf"),
            received: 512 * 1024,
            total: Some(1024 * 1024),
            state: DownloadState::Running,
        };
        assert_eq!(d.name(), "report.pdf");
        assert_eq!(d.status(), "50% · 512 KB of 1.0 MB");
        d.total = None;
        assert_eq!(d.status(), "512 KB");
        d.state = DownloadState::Failed("network error".into());
        assert_eq!(d.status(), "Failed — network error");
    }
}
