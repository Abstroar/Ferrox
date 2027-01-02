//! Text out of a PDF, read by a separate program.
//!
//! A PDF from the web is hostile input to a large parser: it can overflow the
//! stack, loop for ever, or inflate to gigabytes, and none of those can be
//! stopped from inside the process doing the parsing. So the parsing is done
//! by `ferrox-pdf-worker.exe` ([`worker_main`]), which caps its own memory
//! and time, and the browser only talks to it ([`extract`]):
//!
//! - the PDF's bytes go to its stdin;
//! - it answers on stdout with one JSON line per page, so the pages read
//!   before a crash or a timeout are kept.

mod parent;
mod render;
mod worker;

pub use parent::extract;
pub use render::{render, Rendered};
pub use worker::{run_worker, worker_main};

use std::path::PathBuf;
use std::time::Duration;

/// The worker's file name. It is shipped beside `ferrox.exe`.
pub const WORKER_NAME: &str = if cfg!(windows) {
    "ferrox-pdf-worker.exe"
} else {
    "ferrox-pdf-worker"
};
/// The largest PDF read.
pub const MAX_BYTES: usize = 32 << 20;
/// The most pages read from one PDF.
pub const MAX_PAGES: u32 = 500;
/// The most characters of text kept from one PDF.
pub const MAX_CHARS: usize = 2_000_000;
/// How long the worker gets, from its start.
pub const DEADLINE: Duration = Duration::from_secs(20);
/// The most memory the worker may commit.
pub const MAX_MEMORY: usize = 512 << 20;

/// The text of a PDF.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PdfText {
    /// One string a page, from the first.
    pub pages: Vec<String>,
    /// How many pages the document has.
    pub total_pages: u32,
    /// Why `pages` ends before the document does, if it does.
    pub stopped: Option<Stopped>,
}

/// Why reading ended before the last page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Stopped {
    /// [`MAX_PAGES`] were read.
    PageLimit,
    /// [`MAX_CHARS`] were read.
    CharLimit,
    /// The worker ran out of time or memory, or crashed.
    Early,
}

/// Why there is no text. The messages are for the user and the model.
#[derive(Debug, thiserror::Error)]
pub enum PdfError {
    #[error("the PDF is larger than 32 MiB, the most ferrox reads; download it instead")]
    TooLarge,
    #[error("what was read is not a PDF")]
    NotPdf,
    #[error("the PDF is password protected")]
    Encrypted,
    #[error("the PDF could not be read: {0}")]
    Damaged(String),
    #[error(
        "the PDF has no text layer (it is probably scanned); \
         use browser_screenshot to see it"
    )]
    NoText,
    #[error("reading the PDF took too long or too much memory, and was stopped")]
    Stopped,
    #[error("PDF text is not available: {} is missing", .0.display())]
    NoWorker(PathBuf),
    #[error("could not run the PDF reader: {0}")]
    Io(#[from] std::io::Error),
}

/// One line of the worker's output.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Line {
    /// First: how many pages the document has.
    Total {
        pages: u32,
    },
    Page {
        text: String,
    },
    Encrypted,
    Damaged {
        reason: String,
    },
    /// Last: the worker finished.
    End {
        stopped: Option<Stopped>,
    },
}

/// Whether `bytes` begin as a PDF does: the header within the first 1024.
fn looks_like_pdf(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(1024)]
        .windows(5)
        .any(|w| w == b"%PDF-")
}
