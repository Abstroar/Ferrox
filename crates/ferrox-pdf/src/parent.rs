//! The browser's side: start the worker, feed it, read it, and stop it.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::{
    looks_like_pdf, Line, PdfError, PdfText, Stopped, DEADLINE, MAX_BYTES, MAX_CHARS, MAX_PAGES,
};

/// The most output taken from a worker, whatever it sends: a hostile PDF may
/// have taken it over. All the text an honest one may send, each character at
/// its longest in JSON (`\u0000`), and room for the lines around it.
const MAX_OUTPUT: u64 = MAX_CHARS as u64 * 6 + (MAX_PAGES as u64 + 8) * 128;
/// The most of a worker's reason for failing that is passed on.
const MAX_REASON: usize = 300;
/// How often a wait for the worker looks whether it is still wanted.
const CANCEL_CHECK: Duration = Duration::from_millis(50);

/// Read `pdf` with the worker at `worker_exe`. Blocks for up to [`DEADLINE`]:
/// call it off the main thread and off the async workers.
///
/// A worker that crashes or is stopped after some pages gives those pages,
/// with [`Stopped::Early`]. Setting `cancel` stops the worker and ends the call
/// within a moment.
pub fn extract(worker_exe: &Path, pdf: &[u8], cancel: &AtomicBool) -> Result<PdfText, PdfError> {
    if pdf.len() > MAX_BYTES {
        return Err(PdfError::TooLarge);
    }
    if !looks_like_pdf(pdf) {
        return Err(PdfError::NotPdf);
    }
    if !worker_exe.is_file() {
        return Err(PdfError::NoWorker(worker_exe.to_path_buf()));
    }
    run(Command::new(worker_exe), pdf, cancel, DEADLINE)
}

fn run(
    mut command: Command,
    pdf: &[u8],
    cancel: &AtomicBool,
    deadline: Duration,
) -> Result<PdfText, PdfError> {
    // All three set: an inherited stdout is the MCP transport.
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let end = Instant::now() + deadline;
    let mut child = command.spawn()?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());

    std::thread::scope(|scope| {
        // Written on its own thread: the worker may answer, or stop reading,
        // before it has taken everything, and either would deadlock here.
        scope.spawn(move || {
            if let Some(mut stdin) = stdin {
                // A worker that died takes the rest with it; its output says.
                let _ = stdin.write_all(pdf);
            }
        });
        let (tx, rx) = mpsc::channel();
        scope.spawn(move || {
            let Some(stdout) = stdout else { return };
            for line in BufReader::new(stdout.take(MAX_OUTPUT)).split(b'\n') {
                let Ok(line) = line else { break };
                if let Ok(line) = serde_json::from_slice::<Line>(&line) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        });
        let result = collect(&rx, cancel, end);
        // Whatever it is still doing, it is done: this also closes the pipes,
        // which ends the two threads.
        let _ = child.kill();
        let _ = child.wait();
        result
    })
}

/// The worker's lines until its last, its exit, `cancel`, or `end`.
fn collect(
    rx: &mpsc::Receiver<Line>,
    cancel: &AtomicBool,
    end: Instant,
) -> Result<PdfText, PdfError> {
    let mut text = PdfText::default();
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if cancel.load(Ordering::Relaxed) {
            return Err(PdfError::Stopped);
        }
        match rx.recv_timeout(left.min(CANCEL_CHECK)) {
            Err(mpsc::RecvTimeoutError::Timeout) if left > CANCEL_CHECK => {}
            Ok(Line::Total { pages }) => text.total_pages = pages,
            Ok(Line::Page { text: page }) => text.pages.push(page),
            Ok(Line::Encrypted) => return Err(PdfError::Encrypted),
            Ok(Line::Damaged { reason }) => {
                return Err(PdfError::Damaged(reason.chars().take(MAX_REASON).collect()))
            }
            Ok(Line::End { stopped }) => {
                text.stopped = stopped;
                break;
            }
            // It exited without finishing, or the time is up.
            Err(_) if text.pages.is_empty() => return Err(PdfError::Stopped),
            Err(_) => {
                text.stopped = Some(Stopped::Early);
                break;
            }
        }
    }
    if text.pages.iter().all(|p| p.trim().is_empty()) {
        return Err(PdfError::NoText);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Not a test of anything: run by the tests below as a worker that answers
    /// one page, or none, and then hangs.
    #[test]
    fn stand_in_worker() {
        let Ok(mode) = std::env::var("FERROX_PDF_STAND_IN") else {
            return;
        };
        if mode == "one page" {
            println!();
            println!(r#"{{"kind":"total","pages":3}}"#);
            println!(r#"{{"kind":"page","text":"first"}}"#);
        }
        if mode == "flood" {
            // One line that never ends.
            let mut out = std::io::stdout().lock();
            out.write_all(b"\n{\"kind\":\"total\",\"pages\":1}\n")
                .unwrap();
            while out.write_all(&[b'x'; 1 << 16]).is_ok() {}
            return;
        }
        std::thread::sleep(Duration::from_secs(60));
    }

    fn stand_in(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "parent::tests::stand_in_worker",
                "--nocapture",
                "-q",
            ])
            .env("FERROX_PDF_STAND_IN", mode);
        command
    }

    #[test]
    fn a_hung_worker_is_killed_at_the_deadline() {
        let started = Instant::now();
        let got = run(
            stand_in("nothing"),
            b"%PDF-1.4",
            &AtomicBool::new(false),
            Duration::from_secs(1),
        );
        assert!(matches!(got, Err(PdfError::Stopped)), "{got:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn pages_read_before_the_worker_is_stopped_are_kept() {
        // A large input the stand-in never reads must not block the deadline.
        let mut pdf = b"%PDF-1.4".to_vec();
        pdf.resize(4 << 20, b' ');
        let got = run(
            stand_in("one page"),
            &pdf,
            &AtomicBool::new(false),
            Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(got.pages, ["first"]);
        assert_eq!((got.total_pages, got.stopped), (3, Some(Stopped::Early)));
    }

    #[test]
    fn a_worker_that_never_stops_writing_is_cut_off_before_the_deadline() {
        let started = Instant::now();
        let got = run(
            stand_in("flood"),
            b"%PDF-1.4",
            &AtomicBool::new(false),
            Duration::from_secs(30),
        );
        assert!(matches!(got, Err(PdfError::Stopped)), "{got:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_cancelled_read_ends_at_once() {
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                cancel.store(true, Ordering::Relaxed);
            });
            let got = run(
                stand_in("nothing"),
                b"%PDF-1.4",
                &cancel,
                Duration::from_secs(30),
            );
            assert!(matches!(got, Err(PdfError::Stopped)), "{got:?}");
        });
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_missing_worker_is_reported_by_name() {
        let got = extract(
            Path::new("no-such-dir/ferrox-pdf-worker.exe"),
            b"%PDF-1.4",
            &AtomicBool::new(false),
        );
        let why = got.unwrap_err().to_string();
        assert!(why.contains("ferrox-pdf-worker.exe is missing"), "{why}");
    }

    #[test]
    fn what_is_too_large_or_not_a_pdf_never_reaches_a_worker() {
        let none = Path::new("no-such-worker");
        let go = AtomicBool::new(false);
        let big = vec![0u8; MAX_BYTES + 1];
        assert!(matches!(extract(none, &big, &go), Err(PdfError::TooLarge)));
        assert!(matches!(
            extract(none, b"<!DOCTYPE html>", &go),
            Err(PdfError::NotPdf)
        ));
    }
}
