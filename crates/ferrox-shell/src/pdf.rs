//! The text of the PDF a tab shows, for `browser_get_page_text` and the
//! sidebar.
//!
//! A PDF's document has no text of its own — it is a wrapper round the
//! viewer — so the bytes are fetched again and read by the PDF worker
//! (`ferrox-pdf`). The job, advanced from `poll()`:
//!
//! 1. `Page.getFrameTree`: the engine's own word that this is a PDF, and its
//!    URL. A page can set `document.contentType` to anything.
//! 2. `http(s)`: `Network.loadNetworkResource`, then `IO.read` a chunk at a
//!    time, so no one reply is large enough to stall the window. `file:` is
//!    read from disk, off the main thread.
//! 3. The worker, in `spawn_blocking`.
//!
//! A job is for one document: a tab, and how many navigations it had started.
//! Anyone else asking for that document joins it, and what it read is kept on
//! the tab until the next navigation.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base64::Engine as _;
use ferrox_pdf::{PdfText, MAX_BYTES};
use serde_json::{json, Value};

use crate::scripts::PageText;
use crate::*;

/// The MIME type that makes a page a PDF.
pub(crate) const PDF_MIME: &str = "application/pdf";
/// How long a job has, from asking the page to the worker's answer.
const JOB_DEADLINE: Duration = Duration::from_secs(45);
/// How much of the file one `IO.read` asks for.
const CHUNK: usize = 1 << 20;
/// The most one reply costs, in estimated tokens (`ferrox_ai`'s estimate).
const REPLY_TOKENS: usize = 10_000;
/// Said before any text fetched over the network: the server was asked again,
/// and ferrox cannot tell whether it sent the same thing.
const SECOND_REQUEST: &str = "[Read by asking the server for the document again; it may differ \
                              from what is on screen.]\n";

/// Why a model is not given a web PDF in a profile with site rules.
const REDIRECT_UNSEEN: &str =
    "this profile limits which sites a model may use ([mcp] allow_sites or deny_sites), and \
     ferrox cannot see where a second request for a PDF is redirected to, so it does not make \
     one; use browser_screenshot to read the page on screen";

/// What turns a PDF's bytes into its text. Blocking, until the flag is set.
pub(crate) type Extract = Arc<dyn Fn(&[u8], &AtomicBool) -> Result<PdfText, String> + Send + Sync>;

/// Extraction by the worker program at `worker`.
pub(crate) fn extract_with(worker: PathBuf) -> Extract {
    Arc::new(move |bytes, cancel| {
        ferrox_pdf::extract(&worker, bytes, cancel).map_err(|e| e.to_string())
    })
}

/// The worker beside this executable.
fn worker_beside_us() -> PathBuf {
    std::env::current_exe()
        .map(|exe| exe.with_file_name(ferrox_pdf::WORKER_NAME))
        .unwrap_or_else(|_| PathBuf::from(ferrox_pdf::WORKER_NAME))
}

/// What a tab keeps of the PDF it read, until it navigates.
#[derive(Clone)]
pub(crate) struct Read {
    url: String,
    text: Arc<PdfText>,
    second_request: bool,
}

/// Who wants the text, and what the page said of itself: the answer if it
/// turns out not to be a PDF at all.
pub(crate) struct Asker {
    pub(crate) page: PageText,
    pub(crate) from: Who,
}

pub(crate) enum Who {
    Tool {
        reply: oneshot::Sender<BrowserResponse>,
        scope: TextScope,
        from_page: u32,
    },
    Sidebar {
        question: String,
    },
}

enum Step {
    FrameTree,
    Load,
    Read,
    Extract,
}

struct Job {
    id: u64,
    tab_id: String,
    nav: u64,
    /// The URL being read, once the engine has said.
    url: String,
    step: Step,
    askers: Vec<Asker>,
    /// The DevTools stream being read, to be closed however the job ends.
    stream: Option<String>,
    bytes: Vec<u8>,
    deadline: Instant,
    /// Set when the job goes, however it goes: stops the worker.
    cancel: Arc<AtomicBool>,
}

/// A worker nobody waits for is stopped. Closing ferrox depends on it: the
/// runtime waits for its blocking tasks, so a worker left running would hold
/// the process open until its deadline.
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

enum Event {
    Devtools(Result<String, String>),
    Extracted(Result<PdfText, String>),
}

/// The running jobs.
pub(crate) struct Pdfs {
    jobs: Vec<Job>,
    next_id: u64,
    /// `(job, its tab, what happened)`.
    tx: mpsc::UnboundedSender<(u64, String, Event)>,
    rx: mpsc::UnboundedReceiver<(u64, String, Event)>,
    pub(crate) extract: Extract,
}

impl Default for Pdfs {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            jobs: Vec::new(),
            next_id: 0,
            tx,
            rx,
            extract: extract_with(worker_beside_us()),
        }
    }
}

impl Pdfs {
    pub(crate) fn busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// The tabs with a job, which must not be suspended.
    pub(crate) fn tabs(&self) -> impl Iterator<Item = &str> {
        self.jobs.iter().map(|j| j.tab_id.as_str())
    }
}

/// A URL without its `#fragment`.
fn without_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// The whole of a `file:` URL's file, if it is no larger than the limit.
fn read_file(url: &str) -> Result<Vec<u8>, String> {
    let path = url::Url::parse(url)
        .ok()
        .and_then(|u| u.to_file_path().ok())
        .ok_or_else(|| format!("{url} does not name a file on this computer"))?;
    read_limited(&path)
}

fn read_limited(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let fail = |e: std::io::Error| format!("the PDF's file could not be read: {e}");
    let meta = std::fs::metadata(path).map_err(fail)?;
    if !meta.is_file() {
        return Err("the PDF's address does not name a file".into());
    }
    if meta.len() > MAX_BYTES as u64 {
        return Err(ferrox_pdf::PdfError::TooLarge.to_string());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    // Bounded again: the file may have grown since.
    std::fs::File::open(path)
        .map_err(fail)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(fail)?;
    Ok(bytes)
}

/// The value of `name` in a DevTools `headers` object, in any case.
fn header<'a>(headers: &'a Value, name: &str) -> Option<&'a str> {
    headers
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .and_then(|(_, v)| v.as_str())
}

/// Whether `Network.loadNetworkResource` got the document, and if so the
/// stream to read it from.
fn loaded(resource: &Value) -> Result<String, String> {
    let status = resource["httpStatusCode"].as_f64().map(|s| s as u32);
    if let Some(status) = status.filter(|s| !(200..300).contains(s)) {
        return Err(format!(
            "the server would not send the PDF again (HTTP {status}); download it instead"
        ));
    }
    if resource["success"].as_bool() != Some(true) {
        return Err(format!(
            "the PDF could not be fetched again: {}",
            resource["netErrorName"]
                .as_str()
                .unwrap_or("no reason given")
        ));
    }
    let length = header(&resource["headers"], "content-length").and_then(|v| v.parse().ok());
    if length.is_some_and(|n: u64| n > MAX_BYTES as u64) {
        return Err(ferrox_pdf::PdfError::TooLarge.to_string());
    }
    resource["stream"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| "the PDF could not be fetched again: no data came".to_string())
}

impl BrowserState {
    /// Whether a model may have the PDF at `url`. The site rules are about
    /// what is read, and a web PDF is read by asking for it again: DevTools
    /// follows a redirect of that request, with the profile's cookies, and
    /// reports neither it nor where it ended (no `Network` event, no
    /// `WebResourceResponseReceived`). So with rules set, only a file.
    fn pdf_site_check(&self, url: &str) -> Result<(), String> {
        let sites = &self.tool_policy.sites;
        sites.check(url)?;
        if sites.restricts() && !url.is_empty() && !url.starts_with("file:") {
            return Err(REDIRECT_UNSEEN.to_string());
        }
        Ok(())
    }

    /// `asker` wants the text of the PDF that tab `tab_id` showed after `nav`
    /// navigations.
    pub(crate) fn read_pdf(&mut self, tab_id: &str, nav: u64, asker: Asker) {
        let Some(idx) = self.tab_index(tab_id) else {
            return self.answer_pdf(tab_id, "", asker, Err("the tab was closed"));
        };
        let tab = &self.tabs[idx];
        if tab.nav_count != nav {
            let url = tab.live_url();
            return self.answer_pdf(
                tab_id,
                &url,
                asker,
                Err("the page changed while the PDF was being read"),
            );
        }
        let here = without_fragment(&asker.page.url).to_string();
        if let Some(read) = tab.pdf.clone().filter(|r| r.url == here) {
            return self.answer_pdf(tab_id, &read.url.clone(), asker, Ok(&read));
        }
        if let Some(job) = self
            .pdfs
            .jobs
            .iter_mut()
            .find(|j| j.tab_id == tab_id && j.nav == nav)
        {
            job.askers.push(asker);
            return;
        }
        let id = self.pdfs.next_id;
        self.pdfs.next_id += 1;
        self.pdfs.jobs.push(Job {
            id,
            tab_id: tab_id.to_string(),
            nav,
            url: here,
            step: Step::FrameTree,
            askers: vec![asker],
            stream: None,
            bytes: Vec::new(),
            deadline: Instant::now() + JOB_DEADLINE,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        self.pdf_devtools(idx, id, "Page.getFrameTree", &json!({}));
    }

    /// Call DevTools on tab `idx` for job `id`.
    fn pdf_devtools(&self, idx: usize, id: u64, method: &str, params: &Value) {
        let tab = &self.tabs[idx];
        let (tx, tab_id) = (self.pdfs.tx.clone(), tab.tab_id.clone());
        tab.view.devtools(
            method,
            &params.to_string(),
            Box::new(move |reply| {
                let _ = tx.send((id, tab_id, Event::Devtools(reply)));
            }),
        );
    }

    fn close_stream(&self, tab_id: &str, stream: &str) {
        if let Some(idx) = self.tab_index(tab_id) {
            self.tabs[idx].view.devtools(
                "IO.close",
                &json!({ "handle": stream }).to_string(),
                Box::new(|_| {}),
            );
        }
    }

    /// Move the jobs on: take the sidebar's new questions, handle what has
    /// come back, and end the jobs whose page is gone or whose time is up.
    pub(crate) fn poll_pdf(&mut self) {
        let mut asks = Vec::new();
        for tab in &mut self.tabs {
            for (nav, page, question) in tab.pdf_asks.drain(..) {
                asks.push((tab.tab_id.clone(), nav, page, question));
            }
        }
        for (tab_id, nav, page, question) in asks {
            let from = Who::Sidebar { question };
            self.read_pdf(&tab_id, nav, Asker { page, from });
        }

        // First, so nothing below acts on a job for a page that has gone.
        let now = Instant::now();
        let over: Vec<(u64, &str)> = self
            .pdfs
            .jobs
            .iter()
            .filter_map(|job| {
                let why = match self.tab_index(&job.tab_id) {
                    None => "the tab was closed while the PDF was being read",
                    Some(i) if self.tabs[i].nav_count != job.nav => {
                        "the page changed while the PDF was being read"
                    }
                    Some(_) if now >= job.deadline => "reading the PDF took too long",
                    Some(_) => return None,
                };
                Some((job.id, why))
            })
            .collect();
        for (id, why) in over {
            self.end_pdf_job(id, Err(why.to_string()));
        }

        while let Ok((id, tab_id, event)) = self.pdfs.rx.try_recv() {
            if self.pdfs.jobs.iter().any(|j| j.id == id) {
                if let Err(why) = self.advance_pdf(id, event) {
                    self.end_pdf_job(id, Err(why));
                }
            } else if let Event::Devtools(Ok(reply)) = event {
                // The job ended while the server was answering: what it
                // opened is still open.
                let reply: Value = serde_json::from_str(&reply).unwrap_or_default();
                if let Some(stream) = reply["resource"]["stream"].as_str() {
                    self.close_stream(&tab_id, stream);
                }
            }
        }
    }

    /// One step of job `id`. An error ends it.
    fn advance_pdf(&mut self, id: u64, event: Event) -> Result<(), String> {
        let Some(at) = self.pdfs.jobs.iter().position(|j| j.id == id) else {
            return Ok(());
        };
        let Some(idx) = self.tab_index(&self.pdfs.jobs[at].tab_id) else {
            return Err("the tab was closed while the PDF was being read".into());
        };
        let reply = match event {
            Event::Extracted(text) => {
                self.finish_pdf(id, idx, text?);
                return Ok(());
            }
            Event::Devtools(reply) => reply,
        };
        let parse = |r: String| -> Result<Value, String> {
            serde_json::from_str(&r).map_err(|e| format!("DevTools reply was not JSON: {e}"))
        };
        let job = &mut self.pdfs.jobs[at];
        match job.step {
            Step::FrameTree => {
                let reply = parse(reply?)?;
                self.check_frame(id, idx, &reply["frameTree"]["frame"])
            }
            Step::Load => {
                let reply = parse(reply?)?;
                let resource = &reply["resource"];
                // Kept first, so a refused response's stream is closed too.
                job.stream = resource["stream"].as_str().map(String::from);
                let stream = loaded(resource)?;
                job.step = Step::Read;
                self.pdf_devtools(
                    idx,
                    id,
                    "IO.read",
                    &json!({ "handle": stream, "size": CHUNK }),
                );
                Ok(())
            }
            Step::Read => {
                let reply = parse(reply?)?;
                let data = reply["data"].as_str().unwrap_or_default();
                if reply["base64Encoded"].as_bool() == Some(true) {
                    base64::engine::general_purpose::STANDARD
                        .decode_vec(data, &mut job.bytes)
                        .map_err(|e| format!("the PDF arrived garbled: {e}"))?;
                } else {
                    job.bytes.extend_from_slice(data.as_bytes());
                }
                if job.bytes.len() > MAX_BYTES {
                    return Err(ferrox_pdf::PdfError::TooLarge.to_string());
                }
                let stream = job.stream.clone().unwrap_or_default();
                if reply["eof"].as_bool() == Some(true) {
                    job.stream = None;
                    let bytes = std::mem::take(&mut job.bytes);
                    self.close_stream(&self.tabs[idx].tab_id, &stream);
                    self.extract_pdf(id, move || Ok(bytes));
                } else {
                    let params = json!({ "handle": stream, "size": CHUNK });
                    self.pdf_devtools(idx, id, "IO.read", &params);
                }
                Ok(())
            }
            // Nothing is asked of the page while the worker runs.
            Step::Extract => Ok(()),
        }
    }

    /// The engine has said what the tab's frame holds.
    fn check_frame(&mut self, id: u64, idx: usize, frame: &Value) -> Result<(), String> {
        let (Some(mime), Some(url), Some(frame_id)) = (
            frame["mimeType"].as_str(),
            frame["url"].as_str(),
            frame["id"].as_str(),
        ) else {
            return Err("the page did not say what it holds".into());
        };
        let Some(at) = self.pdfs.jobs.iter().position(|j| j.id == id) else {
            return Ok(());
        };
        if mime != PDF_MIME {
            // An ordinary page that calls itself a PDF: answered as one.
            let mut job = self.pdfs.jobs.remove(at);
            for asker in std::mem::take(&mut job.askers) {
                self.answer_ordinary(&job.tab_id, asker);
            }
            return Ok(());
        }
        let url = without_fragment(url).to_string();
        self.pdfs.jobs[at].url = url.clone();
        // Before anything is read: askers the site rules keep out are told
        // now, and with none left nothing is fetched.
        if let Err(why) = self.pdf_site_check(&url) {
            let job = &mut self.pdfs.jobs[at];
            let (denied, allowed) = std::mem::take(&mut job.askers)
                .into_iter()
                .partition::<Vec<_>, _>(|a| matches!(a.from, Who::Tool { .. }));
            job.askers = allowed;
            let tab_id = job.tab_id.clone();
            if job.askers.is_empty() {
                self.pdfs.jobs.remove(at);
            }
            for asker in denied {
                self.answer_pdf(&tab_id, &url, asker, Err(&why));
            }
            if self.pdfs.jobs.iter().all(|j| j.id != id) {
                return Ok(());
            }
        }
        let scheme = url
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let at = self.pdfs.jobs.iter().position(|j| j.id == id);
        let Some(job) = at.map(|at| &mut self.pdfs.jobs[at]) else {
            return Ok(());
        };
        match scheme.as_str() {
            "file" => self.extract_pdf(id, move || read_file(&url)),
            "http" | "https" => {
                job.step = Step::Load;
                let params = json!({
                    "frameId": frame_id,
                    "url": url,
                    "options": { "disableCache": false, "includeCredentials": true },
                });
                self.pdf_devtools(idx, id, "Network.loadNetworkResource", &params);
            }
            other => {
                return Err(format!(
                    "ferrox cannot read a PDF from a {other}: URL; download it instead"
                ))
            }
        }
        Ok(())
    }

    /// Get the bytes with `source` and read them, off the main thread and off
    /// the async workers.
    fn extract_pdf(
        &mut self,
        id: u64,
        source: impl FnOnce() -> Result<Vec<u8>, String> + Send + 'static,
    ) {
        let Some(job) = self.pdfs.jobs.iter_mut().find(|j| j.id == id) else {
            return;
        };
        job.step = Step::Extract;
        let (tx, tab_id) = (self.pdfs.tx.clone(), job.tab_id.clone());
        let (extract, cancel) = (self.pdfs.extract.clone(), job.cancel.clone());
        self.rt.spawn_blocking(move || {
            let text = source().and_then(|bytes| extract(&bytes, &cancel));
            let _ = tx.send((id, tab_id, Event::Extracted(text)));
            wake_loop();
        });
    }

    /// The worker has answered: keep the text on the tab and hand it out.
    fn finish_pdf(&mut self, id: u64, idx: usize, text: PdfText) {
        let Some(job) = self.pdfs.jobs.iter().find(|j| j.id == id) else {
            return;
        };
        let read = Read {
            second_request: !job.url.starts_with("file:"),
            url: job.url.clone(),
            text: Arc::new(text),
        };
        self.tabs[idx].pdf = Some(read.clone());
        self.end_pdf_job(id, Ok(read));
    }

    fn end_pdf_job(&mut self, id: u64, result: Result<Read, String>) {
        let Some(at) = self.pdfs.jobs.iter().position(|j| j.id == id) else {
            return;
        };
        let mut job = self.pdfs.jobs.remove(at);
        if let Some(stream) = &job.stream {
            self.close_stream(&job.tab_id, stream);
        }
        for asker in std::mem::take(&mut job.askers) {
            let result = result.as_ref().map_err(String::as_str);
            self.answer_pdf(&job.tab_id, &job.url, asker, result);
        }
    }

    fn answer_pdf(&mut self, tab_id: &str, url: &str, asker: Asker, result: Result<&Read, &str>) {
        let rendered = |read: &Read, from_page: u32| {
            let mut page = ferrox_pdf::render(
                &read.text,
                from_page,
                REPLY_TOKENS,
                ferrox_ai::estimate_tokens,
            );
            if read.second_request {
                page.text.insert_str(0, SECOND_REQUEST);
            }
            page
        };
        match asker.from {
            Who::Tool {
                reply, from_page, ..
            } => {
                // The site rules hold for the URL that was read, whoever
                // joined the job and whenever.
                let allowed = result
                    .map_err(str::to_string)
                    .and_then(|read| self.pdf_site_check(url).map(|()| read));
                let answer = match allowed {
                    Err(why) => BrowserResponse::Error(why),
                    Ok(read) => {
                        let mut page = rendered(read, from_page);
                        if let Some(next) = page.next_page {
                            page.text.push_str(&format!(
                                "[Call browser_get_page_text with from_page={next} for more.]\n"
                            ));
                        }
                        BrowserResponse::Text(page.text)
                    }
                };
                let _ = reply.send(answer);
            }
            Who::Sidebar { question } => {
                let mut context = asker.page.into_context();
                context.text = match result {
                    Ok(read) => rendered(read, 1).text,
                    Err(why) => format!(
                        "[This page is a PDF, and its text could not be read: {why}. Tell the \
                         user so.]"
                    ),
                };
                if let Some(idx) = self.tab_index(tab_id) {
                    self.tabs[idx].ask_with(context, question);
                }
            }
        }
    }

    /// Answer as for any web page, with what the page's own script read.
    fn answer_ordinary(&mut self, tab_id: &str, asker: Asker) {
        match asker.from {
            Who::Tool { reply, scope, .. } => {
                let _ = reply.send(BrowserResponse::Text(asker.page.render(scope)));
            }
            Who::Sidebar { question } => {
                if let Some(idx) = self.tab_index(tab_id) {
                    self.tabs[idx].ask_with(asker.page.into_context(), question);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "pdf_tests.rs"]
mod tests;
