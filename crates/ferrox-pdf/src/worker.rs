//! The worker's side, and the only code that names the PDF library.

use std::io::{Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::ExitCode;

use pdf_oxide::document::PdfDocument;

use crate::{Line, Stopped, DEADLINE, MAX_BYTES, MAX_CHARS, MAX_MEMORY, MAX_PAGES};

/// `ferrox-pdf-worker`: limit this process, then read stdin and answer on
/// stdout.
pub fn worker_main() -> ExitCode {
    // First, before any input is read.
    if let Err(e) = limit_memory() {
        eprintln!("ferrox-pdf-worker: could not limit its memory: {e}");
        return ExitCode::FAILURE;
    }
    // The parent stops a slow worker, but a parent that has closed cannot.
    std::thread::spawn(|| {
        std::thread::sleep(DEADLINE);
        std::process::exit(3);
    });
    // Deeply nested documents need more than the main thread's stack.
    let done = std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(|| run_worker(std::io::stdin().lock(), std::io::stdout()))
        .and_then(|t| {
            t.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the worker panicked")))
        });
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ferrox-pdf-worker: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn limit_memory() -> windows::core::Result<()> {
    use windows::Win32::System::Diagnostics::Debug::{
        SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX,
    };
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    limits.ProcessMemoryLimit = MAX_MEMORY;
    // SAFETY: calls on this process and on a job handle made here, with a
    // structure of the size given. The handle is left open on purpose: the
    // job lasts as long as the process.
    unsafe {
        // No crash dialog: a worker that dies on a bad file just dies.
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
        let job = CreateJobObjectW(None, None)?;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )?;
        AssignProcessToJobObject(job, GetCurrentProcess())
    }
}

#[cfg(not(windows))]
fn limit_memory() -> std::io::Result<()> {
    Ok(())
}

/// Read a PDF from `input` to its end and write what is in it to `output`, a
/// JSON line at a time.
pub fn run_worker(input: impl Read, mut output: impl Write) -> std::io::Result<()> {
    let mut bytes = Vec::new();
    input.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    let mut send = |line: Line| -> std::io::Result<()> {
        serde_json::to_writer(&mut output, &line)?;
        output.write_all(b"\n")?;
        output.flush()
    };
    if bytes.len() > MAX_BYTES {
        return send(Line::Damaged {
            reason: "it is too large".into(),
        });
    }
    read_pages(bytes, &mut send)
}

/// The one function around the library.
fn read_pages(
    bytes: Vec<u8>,
    send: &mut dyn FnMut(Line) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let damaged = |e: pdf_oxide::error::Error| Line::Damaged {
        reason: e.to_string(),
    };
    let doc = match PdfDocument::from_bytes(bytes) {
        Ok(doc) => doc,
        Err(e) => return send(damaged(e)),
    };
    // Before anything is read: a locked file would otherwise look scanned.
    // An empty password opens a file that only restricts printing or copying.
    if doc.is_encrypted() && !matches!(doc.authenticate(b""), Ok(true)) {
        return send(Line::Encrypted);
    }
    let total = match doc.page_count() {
        Ok(n) => n,
        Err(e) => return send(damaged(e)),
    };
    send(Line::Total {
        pages: u32::try_from(total).unwrap_or(u32::MAX),
    })?;

    let mut left = MAX_CHARS;
    let mut stopped = None;
    for i in 0..total {
        if i >= MAX_PAGES as usize {
            stopped = Some(Stopped::PageLimit);
            break;
        }
        if left == 0 {
            stopped = Some(Stopped::CharLimit);
            break;
        }
        let mut text = match catch_unwind(AssertUnwindSafe(|| doc.extract_text(i))) {
            Ok(Ok(text)) => text,
            _ => format!("[page {} could not be read]", i + 1),
        };
        match text.char_indices().nth(left) {
            Some((cut, _)) => {
                text.truncate(cut);
                stopped = Some(Stopped::CharLimit);
                left = 0;
            }
            None => left -= text.chars().count(),
        }
        send(Line::Page { text })?;
        if stopped.is_some() {
            break;
        }
    }
    send(Line::End { stopped })
}

#[cfg(all(test, windows))]
mod tests {
    /// The limit cannot be lifted once set, so it is tried in a process of
    /// its own: this test, run again.
    #[test]
    fn the_worker_cannot_commit_more_than_its_limit() {
        if std::env::var_os("FERROX_PDF_LIMITED").is_some() {
            super::limit_memory().unwrap();
            let mut big = Vec::<u8>::new();
            assert!(big.try_reserve_exact(super::MAX_MEMORY).is_err());
            assert!(big.try_reserve_exact(1 << 20).is_ok());
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worker::tests::the_worker_cannot_commit_more_than_its_limit",
            ])
            .env("FERROX_PDF_LIMITED", "1")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
    }
}
