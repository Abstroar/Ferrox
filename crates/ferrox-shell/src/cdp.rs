//! One DevTools protocol call on a WebView2 page, for whatever needs one.

use crate::engine::DevtoolsDone;

/// Call `method` with `params` (a JSON object). `done` is called once, later,
/// on the main thread, with the JSON reply or why there is none.
#[cfg(windows)]
pub(crate) fn call(webview: &wry::WebView, method: &str, params: &str, done: DevtoolsDone) {
    use std::cell::RefCell;
    use std::rc::Rc;
    use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
    use windows::core::{HSTRING, PCWSTR};
    use wry::WebViewExtWindows;

    // Either the handler answers, or the refusal below does.
    let done = Rc::new(RefCell::new(Some(done)));
    let answer = done.clone();
    let send = move |result| {
        if let Some(done) = answer.borrow_mut().take() {
            done(result);
        }
    };
    let core = match unsafe { webview.controller().CoreWebView2() } {
        Ok(core) => core,
        Err(e) => return send(Err(format!("WebView2 is unavailable: {e}"))),
    };
    let failed = send.clone();
    let name = method.to_string();
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
        move |outcome, reply: String| {
            failed(match outcome {
                Ok(()) => Ok(reply),
                Err(e) => Err(format!("{name} failed: {e} {reply}")),
            });
            Ok(())
        },
    ));
    let (method, params) = (HSTRING::from(method), HSTRING::from(params));
    if let Err(e) = unsafe {
        core.CallDevToolsProtocolMethod(PCWSTR(method.as_ptr()), PCWSTR(params.as_ptr()), &handler)
    } {
        send(Err(format!("could not call the page: {e}")));
    }
}

#[cfg(not(windows))]
pub(crate) fn call(_webview: &wry::WebView, _method: &str, _params: &str, done: DevtoolsDone) {
    done(Err("reading a PDF requires WebView2 (Windows)".to_string()));
}
