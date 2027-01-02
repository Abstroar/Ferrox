//! The PDF job on a stand-in page: what DevTools is asked and answers is
//! played by the test, and so is the worker.

use super::*;
use crate::testing::Browser;
use ferrox_pdf::Stopped;
use std::sync::Mutex;

const URL: &str = "https://docs.test/a.pdf";

/// A browser on a tab showing `url`, whose worker returns one page per line
/// of the file, and the bytes it was given each time.
fn browser(url: &str) -> (Browser, Arc<Mutex<Vec<Vec<u8>>>>) {
    let mut b = Browser::new(900, 600, |_| {});
    b.state.navigate_push(url.to_string());
    b.state.tab_mut().nav_loading = false;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    b.state.pdfs.extract = Arc::new(move |bytes, _| {
        log.lock().unwrap().push(bytes.to_vec());
        let pages: Vec<String> = String::from_utf8_lossy(bytes)
            .lines()
            .map(str::to_string)
            .collect();
        Ok(PdfText {
            total_pages: pages.len() as u32,
            pages,
            stopped: None::<Stopped>,
        })
    });
    (b, seen)
}

fn ask(b: &mut Browser, from_page: Option<u32>) -> oneshot::Receiver<BrowserResponse> {
    let (tx, rx) = oneshot::channel();
    let cmd = BrowserCommand::GetPageText {
        scope: TextScope::Page,
        from_page,
    };
    b.state.dispatch_audited(cmd, tx);
    rx
}

/// Answer the oldest script still waiting, as `content.js` would.
fn page_says(b: &mut Browser, url: &str, content_type: &str) {
    let done = b.view(0).script_done.borrow_mut().remove(0);
    done(
        json!({ "title": "t", "url": url, "scope": "page", "text": "the wrapper",
                "contentType": content_type })
        .to_string(),
    );
    b.state.poll();
}

/// The methods called so far.
fn calls(b: &Browser) -> Vec<String> {
    b.view(0)
        .devtools
        .borrow()
        .iter()
        .map(|c| c.0.clone())
        .collect()
}

/// Answer the oldest DevTools call still waiting, which must be `method`.
fn devtools_says(b: &mut Browser, method: &str, reply: Value) {
    let view = b.view(0);
    loop {
        let waiting = view.devtools_done.borrow().len();
        let oldest = view.devtools.borrow().len() - waiting;
        let called = view.devtools.borrow()[oldest].0.clone();
        let done = view.devtools_done.borrow_mut().remove(0);
        // Closing a stream needs no answer.
        if called != "IO.close" {
            assert_eq!(called, method);
            done(Ok(reply.to_string()));
            break;
        }
    }
    b.state.poll();
}

fn frame(url: &str, mime: &str) -> Value {
    json!({ "frameTree": { "frame": { "id": "F", "url": url, "mimeType": mime } } })
}

fn loaded_ok() -> Value {
    json!({ "resource": { "success": true, "httpStatusCode": 200, "stream": "7",
                          "headers": { "Content-Length": "8" } } })
}

fn chunk(data: &[u8], eof: bool) -> Value {
    let data = base64::engine::general_purpose::STANDARD.encode(data);
    json!({ "base64Encoded": true, "data": data, "eof": eof })
}

/// Poll until the reply comes, which the worker's thread brings.
fn answer(b: &mut Browser, mut rx: oneshot::Receiver<BrowserResponse>) -> Result<String, String> {
    for _ in 0..500 {
        b.state.poll();
        match rx.try_recv() {
            Ok(BrowserResponse::Text(t)) => return Ok(t),
            Ok(BrowserResponse::Error(e)) => return Err(e),
            Ok(other) => panic!("unexpected {other:?}"),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    panic!("no answer");
}

/// From the page saying it is a PDF to the whole of it read.
fn serve(b: &mut Browser, url: &str, body: &[u8]) {
    devtools_says(b, "Page.getFrameTree", frame(url, PDF_MIME));
    devtools_says(b, "Network.loadNetworkResource", loaded_ok());
    devtools_says(b, "IO.read", chunk(body, true));
}

#[test]
fn a_pdf_is_read_in_chunks_and_its_stream_closed() {
    let (mut b, seen) = browser(URL);
    assert!(!b.state.needs_ticks());
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    // The model's tab marker keeps the loop ticking too: not what is tested.
    b.state.tab_mut().model_at = None;
    assert!(b.state.needs_ticks());
    devtools_says(&mut b, "Page.getFrameTree", frame(URL, PDF_MIME));
    devtools_says(&mut b, "Network.loadNetworkResource", loaded_ok());
    devtools_says(&mut b, "IO.read", chunk(b"one\n", false));
    devtools_says(&mut b, "IO.read", chunk(b"two\n", true));
    assert_eq!(calls(&b).last().unwrap(), "IO.close");
    let text = answer(&mut b, rx).unwrap();
    assert!(text.starts_with("[Read by asking the server"), "{text}");
    assert!(text.contains("--- page 2 ---\ntwo"), "{text}");
    assert_eq!(seen.lock().unwrap().as_slice(), [b"one\ntwo\n".to_vec()]);
    assert!(!b.state.needs_ticks(), "ticking with no job");
}

#[test]
fn a_page_that_only_calls_itself_a_pdf_is_answered_as_an_ordinary_page() {
    let (mut b, seen) = browser(URL);
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    devtools_says(&mut b, "Page.getFrameTree", frame(URL, "text/html"));
    assert_eq!(answer(&mut b, rx).unwrap(), "the wrapper");
    assert_eq!(calls(&b), ["Page.getFrameTree"]);
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_navigation_or_reload_during_a_job_ends_it_and_closes_what_it_opened() {
    for reload in [false, true] {
        let (mut b, seen) = browser(URL);
        let rx = ask(&mut b, None);
        page_says(&mut b, URL, PDF_MIME);
        devtools_says(&mut b, "Page.getFrameTree", frame(URL, PDF_MIME));
        // The same address after a reload: only the count tells them apart.
        let next = if reload { URL } else { "https://docs.test/b" };
        if reload {
            b.state.reload();
        } else {
            b.state.navigate_push(next.to_string());
        }
        let events = b.view(0).events.borrow().clone().unwrap();
        assert!(events.send(PageEvent::NavStarted(next.to_string())).is_ok());
        let why = answer(&mut b, rx).unwrap_err();
        assert!(why.contains("the page changed"), "{why}");
        // The server's answer arrives after the job has gone.
        devtools_says(&mut b, "Network.loadNetworkResource", loaded_ok());
        assert_eq!(calls(&b).last().unwrap(), "IO.close");
        assert!(seen.lock().unwrap().is_empty());
        assert!(b.state.tab().pdf.is_none());
    }
}

#[test]
fn closing_the_tab_during_a_job_ends_it() {
    let (mut b, _) = browser(URL);
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    b.state.close_tab();
    let why = answer(&mut b, rx).unwrap_err();
    assert!(why.contains("the tab was closed"), "{why}");
    assert!(!b.state.pdfs.busy());
}

#[test]
fn a_second_asker_joins_the_running_job_and_both_are_answered() {
    let (mut b, seen) = browser(URL);
    let first = ask(&mut b, None);
    let second = ask(&mut b, Some(2));
    page_says(&mut b, URL, PDF_MIME);
    page_says(&mut b, URL, PDF_MIME);
    serve(&mut b, URL, b"one\ntwo\n");
    assert!(answer(&mut b, first).unwrap().contains("--- page 1 ---"));
    let second = answer(&mut b, second).unwrap();
    assert!(!second.contains("--- page 1 ---"), "{second}");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_later_question_about_the_same_document_fetches_nothing() {
    let (mut b, seen) = browser(URL);
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    serve(&mut b, URL, b"one\ntwo\n");
    answer(&mut b, rx).unwrap();
    let made = calls(&b).len();
    let rx = ask(&mut b, Some(2));
    // A `#page=2` in the address is the same document.
    page_says(&mut b, &format!("{URL}#page=2"), PDF_MIME);
    assert!(answer(&mut b, rx).unwrap().contains("--- page 2 ---\ntwo"));
    assert_eq!(calls(&b).len(), made);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_site_the_model_may_not_use_is_refused_by_the_url_actually_read() {
    let (mut b, seen) = browser(URL);
    b.state.tool_policy = mcp::ToolPolicy::from_config(&ferrox_config::McpConfig {
        deny_sites: vec!["secret.test".into()],
        ..Default::default()
    });
    // The tab's address passes the gate; the document turns out to be
    // another site's.
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    devtools_says(
        &mut b,
        "Page.getFrameTree",
        frame("https://secret.test/x.pdf", PDF_MIME),
    );
    let why = answer(&mut b, rx).unwrap_err();
    assert!(why.contains("secret.test is closed to the model"), "{why}");
    assert_eq!(calls(&b), ["Page.getFrameTree"]);
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_file_is_read_from_disk_and_not_through_devtools() {
    let path = std::env::temp_dir().join(format!("ferrox pdf test {}.pdf", std::process::id()));
    std::fs::write(&path, b"from disk\n").unwrap();
    let url = url::Url::from_file_path(&path).unwrap().to_string();
    let (mut b, _) = browser(&url);
    let rx = ask(&mut b, None);
    page_says(&mut b, &url, PDF_MIME);
    devtools_says(&mut b, "Page.getFrameTree", frame(&url, PDF_MIME));
    let text = answer(&mut b, rx);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(text.unwrap(), "[PDF, 1 page]\n--- page 1 ---\nfrom disk\n");
    assert_eq!(calls(&b), ["Page.getFrameTree"]);
}

#[test]
fn a_file_is_refused_when_only_named_sites_are_open_to_the_model() {
    let url = "file:///C:/private.pdf";
    let (mut b, seen) = browser(URL);
    b.state.tool_policy = mcp::ToolPolicy::from_config(&ferrox_config::McpConfig {
        allow_sites: Some(vec!["docs.test".into()]),
        ..Default::default()
    });
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    devtools_says(&mut b, "Page.getFrameTree", frame(url, PDF_MIME));
    let why = answer(&mut b, rx).unwrap_err();
    assert!(why.contains("allow_sites"), "{why}");
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_server_that_will_not_send_it_again_is_named_by_its_status() {
    let (mut b, _) = browser(URL);
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    devtools_says(&mut b, "Page.getFrameTree", frame(URL, PDF_MIME));
    devtools_says(
        &mut b,
        "Network.loadNetworkResource",
        json!({ "resource": { "success": false, "httpStatusCode": 410, "stream": "7" } }),
    );
    let why = answer(&mut b, rx).unwrap_err();
    assert!(why.contains("HTTP 410"), "{why}");
    assert_eq!(calls(&b).last().unwrap(), "IO.close");
}

#[test]
fn a_missing_worker_is_said_and_nothing_else_is_harmed() {
    let (mut b, _) = browser(URL);
    b.state.pdfs.extract = extract_with(PathBuf::from("no-dir/ferrox-pdf-worker.exe"));
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    serve(&mut b, URL, b"%PDF-1.4");
    let why = answer(&mut b, rx).unwrap_err();
    assert!(why.contains("ferrox-pdf-worker.exe is missing"), "{why}");
    // An ordinary page is read as ever.
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, "text/html");
    assert_eq!(answer(&mut b, rx).unwrap(), "the wrapper");
}

#[test]
fn the_sidebar_is_given_the_text_or_why_there_is_none_and_stops_waiting() {
    let (mut b, _) = browser(URL);
    b.state.ask_ai("what is it?".into());
    page_says(&mut b, URL, PDF_MIME);
    serve(&mut b, URL, b"the contents\n");
    // Stop before the tab takes the question, to see what Claude would.
    for _ in 0..500 {
        b.state.poll_pdf();
        if !b.state.pdfs.busy() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let (page, question) = b.state.tab_mut().take_question().unwrap();
    assert_eq!(question, "what is it?");
    assert!(page.text.contains("the contents"), "{}", page.text);

    // Again, on a new document the server will not send.
    b.state.tab_mut().pdf = None;
    b.state.ask_ai("and now?".into());
    page_says(&mut b, URL, PDF_MIME);
    devtools_says(&mut b, "Page.getFrameTree", frame(URL, PDF_MIME));
    devtools_says(
        &mut b,
        "Network.loadNetworkResource",
        json!({ "resource": { "success": false, "netErrorName": "net::ERR_FAILED" } }),
    );
    let (page, _) = b.state.tab_mut().take_question().unwrap();
    assert!(page.text.contains("ERR_FAILED"), "{}", page.text);
}

#[test]
fn the_sidebar_stops_waiting_when_the_pdf_cannot_be_read() {
    let (mut b, _) = browser(URL);
    // Nothing listens there, so the question to Claude fails at once.
    b.state.profile.network.proxy = Some("http://127.0.0.1:9".into());
    b.state.ask_ai("what is it?".into());
    page_says(&mut b, URL, PDF_MIME);
    devtools_says(&mut b, "Page.getFrameTree", frame(URL, PDF_MIME));
    let events = b.view(0).events.borrow().clone().unwrap();
    assert!(events.send(PageEvent::NavStarted(URL.into())).is_ok());
    for _ in 0..1000 {
        b.state.poll();
        if !b.state.tab().ai_loading {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the sidebar is still waiting");
}

#[test]
fn with_site_rules_a_web_pdf_is_not_fetched_for_the_model_but_a_file_is_read() {
    let path = std::env::temp_dir().join(format!("ferrox pdf rules {}.pdf", std::process::id()));
    std::fs::write(&path, b"local\n").unwrap();
    let file = url::Url::from_file_path(&path).unwrap().to_string();
    let (mut b, _) = browser(URL);
    b.state.tool_policy = mcp::ToolPolicy::from_config(&ferrox_config::McpConfig {
        deny_sites: vec!["secret.test".into()],
        ..Default::default()
    });
    // An allowed site, but a second request could be redirected to another.
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    devtools_says(&mut b, "Page.getFrameTree", frame(URL, PDF_MIME));
    let why = answer(&mut b, rx).unwrap_err();
    assert!(why.contains("redirected"), "{why}");
    assert_eq!(calls(&b), ["Page.getFrameTree"]);

    let rx = ask(&mut b, None);
    page_says(&mut b, &file, PDF_MIME);
    devtools_says(&mut b, "Page.getFrameTree", frame(&file, PDF_MIME));
    let text = answer(&mut b, rx);
    std::fs::remove_file(&path).unwrap();
    assert!(text.unwrap().contains("local"));
}

/// An extraction that runs until it is stopped, and whether it was.
fn endless(b: &mut Browser) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    let (begun, done) = (started.clone(), stopped.clone());
    b.state.pdfs.extract = Arc::new(move |_, cancel| {
        begun.store(true, Ordering::Relaxed);
        let end = Instant::now() + Duration::from_secs(20);
        while !cancel.load(Ordering::Relaxed) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        done.store(cancel.load(Ordering::Relaxed), Ordering::Relaxed);
        Err("stopped".into())
    });
    (started, stopped)
}

fn wait_for(flag: &AtomicBool) {
    for _ in 0..1000 {
        if flag.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("it never happened");
}

#[test]
fn closing_ferrox_stops_the_worker_instead_of_waiting_for_it() {
    let (mut b, _) = browser(URL);
    let (started, stopped) = endless(&mut b);
    let _rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    serve(&mut b, URL, b"%PDF-1.4");
    wait_for(&started);
    let closing = Instant::now();
    drop(b);
    assert!(closing.elapsed() < Duration::from_secs(5));
    assert!(stopped.load(Ordering::Relaxed));
}

#[test]
fn a_navigation_stops_the_worker() {
    let (mut b, _) = browser(URL);
    let (started, stopped) = endless(&mut b);
    let rx = ask(&mut b, None);
    page_says(&mut b, URL, PDF_MIME);
    serve(&mut b, URL, b"%PDF-1.4");
    wait_for(&started);
    let events = b.view(0).events.borrow().clone().unwrap();
    assert!(events.send(PageEvent::NavStarted(URL.into())).is_ok());
    assert!(answer(&mut b, rx).is_err());
    wait_for(&stopped);
}
