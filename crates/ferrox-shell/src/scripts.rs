//! The scripts ferrox runs in pages for the MCP tools, and how their results
//! become responses: each tool's body wrapped with `page.js`'s shared helpers
//! (`page_script`), and `JsTransformer`.

use crate::*;

/// Converts a raw JS callback string into the appropriate BrowserResponse variant.
///
/// WebView2 hands the script's result back *JSON-encoded*, so a string arrives
/// quoted with its newlines escaped. Text and HTML are decoded back to real
/// characters; `Exec` keeps the JSON shape, since the model asked for a value;
/// `Snapshot` and `Action` are parsed into the typed structures `snapshot.js`
/// and `action.js` promise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JsTransformer {
    Html,
    Exec,
    Snapshot,
    Action,
    /// `content.js`'s `{ title, url, scope, text }`, rendered for the model,
    /// with the scope that was asked for. The rest is for a PDF: which page
    /// of it to start from, and the document asked about — the tab, and its
    /// navigation count.
    Content {
        scope: TextScope,
        from_page: u32,
        tab_id: String,
        nav: u64,
    },
}

impl JsTransformer {
    pub(crate) fn apply(self, raw: String) -> BrowserResponse {
        match self {
            Self::Html => BrowserResponse::Html(decode_js_string(raw)),
            Self::Exec => {
                let val = serde_json::from_str(&raw).unwrap_or(serde_json::Value::String(raw));
                BrowserResponse::JsResult(val)
            }
            // A script that threw comes back as `null`; a page that replaced a
            // built-in the script relies on can come back as anything. Either
            // way the model is told, rather than handed an empty page.
            Self::Snapshot => match serde_json::from_str(&raw) {
                Ok(snapshot) => BrowserResponse::Snapshot(snapshot),
                Err(e) => BrowserResponse::Error(format!(
                    "the page did not return a usable snapshot ({e}); it answered: {}",
                    raw.chars().take(200).collect::<String>(),
                )),
            },
            Self::Content { scope, .. } => match serde_json::from_str::<PageText>(&raw) {
                Ok(page) => BrowserResponse::Text(page.render(scope)),
                Err(e) => BrowserResponse::Error(format!(
                    "the page did not return its text ({e}); it answered: {}",
                    raw.chars().take(200).collect::<String>(),
                )),
            },
            // `{ error }` is the page refusing, with a reason meant for the
            // model; anything else that is not a report is a script failure.
            Self::Action => {
                let value: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                if let Some(reason) = value["error"].as_str() {
                    return BrowserResponse::Error(reason.to_string());
                }
                match serde_json::from_value(value) {
                    Ok(report) => BrowserResponse::Action(report),
                    Err(e) => BrowserResponse::Error(format!(
                        "the page did not report what happened ({e}); it answered: {}",
                        raw.chars().take(200).collect::<String>(),
                    )),
                }
            }
        }
    }
}

/// Helpers every page-side tool script shares: the ref registry, visibility,
/// role and name. Spliced in ahead of each script's body by `page_script`.
const PAGE_JS: &str = include_str!("page.js");

/// The body of `browser_snapshot`'s page-side script.
const SNAPSHOT_JS: &str = include_str!("snapshot.js");

/// The body of the element-action tools' page-side script: click, hover,
/// type, select and press_key.
const ACTION_JS: &str = include_str!("action.js");

/// A page-side tool script: `body`, after the shared helpers, as the body of a
/// strict-mode function of `param` called with `arg`. The scripts are kept in
/// their own files so they read as JavaScript rather than escaped Rust
/// literals, and wrapping them here keeps their names out of the page's scope.
pub(crate) fn page_script(param: &str, arg: &str, body: &str) -> String {
    format!("(function ({param}) {{\n\"use strict\";\n{PAGE_JS}\n{body}\n}})({arg})")
}

/// The body of the page-text script: readable text, the whole body or only
/// the main content. Used by `browser_get_page_text` and the AI sidebar.
const CONTENT_JS: &str = include_str!("content.js");

/// The page-text script for `scope`.
pub(crate) fn content_script(scope: TextScope) -> String {
    let scope = match scope {
        TextScope::Page => "page",
        TextScope::Main => "main",
    };
    page_script(
        "args",
        &serde_json::json!({ "scope": scope }).to_string(),
        CONTENT_JS,
    )
}

/// What `content.js` returns. `scope` is what was actually serialised, which
/// is `"page"` when `"main"` was asked for and nothing stood out as the main
/// content.
#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct PageText {
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) scope: String,
    #[serde(default)]
    pub(crate) text: String,
    /// `document.contentType`. Only a hint: a page can redefine it.
    #[serde(default, rename = "contentType")]
    pub(crate) content_type: String,
}

impl PageText {
    /// Whether the text is the main content alone.
    fn main_only(&self) -> bool {
        self.scope == "main"
    }

    /// The tool result. The whole page is the text alone, as it always was;
    /// asking for the main content gets a first line saying what was left out,
    /// or that nothing stood out and this is the page with its chrome removed.
    pub(crate) fn render(&self, asked: TextScope) -> String {
        match (asked, self.main_only()) {
            (TextScope::Page, _) => self.text.clone(),
            (TextScope::Main, true) => format!(
                "[Main content only: navigation, headers, footers and sidebars left out.]\n\n{}",
                self.text
            ),
            (TextScope::Main, false) => format!(
                "[No element stood out as the main content, so this is the whole page \
                 with navigation, headers, footers and sidebars left out.]\n\n{}",
                self.text
            ),
        }
    }

    pub(crate) fn into_context(self) -> ferrox_ai::PageContext {
        ferrox_ai::PageContext {
            main_only: self.main_only(),
            title: self.title,
            url: self.url,
            text: self.text,
        }
    }
}

/// For a question whose page text was put together here, not by the script.
impl From<ferrox_ai::PageContext> for PageText {
    fn from(page: ferrox_ai::PageContext) -> Self {
        Self {
            scope: if page.main_only { "main" } else { "page" }.into(),
            title: page.title,
            url: page.url,
            text: page.text,
            content_type: String::new(),
        }
    }
}

/// The snapshot script, called with `limit`.
pub(crate) fn snapshot_script(limit: usize) -> String {
    page_script("limit", &limit.to_string(), SNAPSHOT_JS)
}

/// The action script for `op` on `target`, with the op's own arguments in
/// `extra` (an object, or `Value::Null` for none). Everything arrives as one
/// JSON literal, so a selector or typed text is only ever a string value in the
/// page — never code. Only a key press may go without a target.
pub(crate) fn action_script(
    op: &str,
    target: Option<&ElementTarget>,
    extra: serde_json::Value,
) -> String {
    let mut args = match extra {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    args.insert("op".into(), op.into());
    match target {
        Some(ElementTarget::Ref(r)) => {
            args.insert("ref".into(), r.as_str().into());
        }
        Some(ElementTarget::Selector(s)) => {
            args.insert("selector".into(), s.as_str().into());
        }
        None => {}
    }
    page_script(
        "args",
        &serde_json::Value::Object(args).to_string(),
        ACTION_JS,
    )
}

/// Decode a JSON-encoded string result from WebView2. Anything that is not a
/// JSON string — `null` from an undefined result, a number, malformed output —
/// is passed through unchanged rather than discarded.
fn decode_js_string(raw: String) -> String {
    serde_json::from_str::<String>(&raw).unwrap_or(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{gate::SUBMIT_JS, shots::ELEMENT_JS, waits::WAIT_JS};

    fn content(scope: TextScope) -> JsTransformer {
        JsTransformer::Content {
            scope,
            from_page: 1,
            tab_id: "tab-0".into(),
            nav: 0,
        }
    }

    /// What `content.js` returns, as WebView2 hands it back: JSON.
    fn page_text_raw(scope: &str, text: &str) -> String {
        serde_json::json!({ "title": "T", "url": "https://x.test/", "scope": scope, "text": text })
            .to_string()
    }

    #[test]
    fn page_text_for_the_whole_page_is_the_text_alone() {
        match content(TextScope::Page).apply(page_text_raw("page", "# A\n\nb")) {
            BrowserResponse::Text(t) => assert_eq!(t, "# A\n\nb"),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn page_text_for_the_main_content_says_what_it_left_out() {
        match content(TextScope::Main).apply(page_text_raw("main", "body")) {
            BrowserResponse::Text(t) => {
                assert!(t.starts_with("[Main content only"), "got {t:?}");
                assert!(t.ends_with("\n\nbody"));
            }
            other => panic!("expected Text, got {other:?}"),
        }
    }

    /// Asked for the main content, the page found none and sent the whole
    /// body; the model must not be told it got the main content.
    #[test]
    fn page_text_says_when_no_main_content_stood_out() {
        match content(TextScope::Main).apply(page_text_raw("page", "body")) {
            BrowserResponse::Text(t) => {
                assert!(t.starts_with("[No element stood out"), "got {t:?}")
            }
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn page_text_that_failed_in_the_page_is_an_error() {
        match content(TextScope::Page).apply("null".to_string()) {
            BrowserResponse::Error(e) => assert!(e.contains("null"), "got {e}"),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn page_text_becomes_sidebar_context_with_its_scope() {
        let page: PageText = serde_json::from_str(&page_text_raw("main", "body")).expect("parse");
        let ctx = page.into_context();
        assert!(ctx.main_only);
        assert_eq!(
            (ctx.title.as_str(), ctx.url.as_str(), ctx.text.as_str()),
            ("T", "https://x.test/", "body")
        );
    }

    #[test]
    fn content_script_carries_its_scope_as_a_json_literal() {
        let js = content_script(TextScope::Main);
        assert!(js.starts_with("(function (args) {"), "got {:?}", &js[..30]);
        assert!(js.ends_with(r#"})({"scope":"main"})"#));
        assert!(js.contains(CONTENT_JS));
    }

    #[test]
    fn js_html_is_decoded_from_its_json_encoding() {
        let raw = serde_json::to_string("<p class=\"x\">hi</p>").expect("encode");
        match JsTransformer::Html.apply(raw) {
            BrowserResponse::Html(h) => assert_eq!(h, "<p class=\"x\">hi</p>"),
            other => panic!("expected Html, got {other:?}"),
        }
    }

    #[test]
    fn js_html_passes_through_a_non_string_result() {
        match JsTransformer::Html.apply("null".to_string()) {
            BrowserResponse::Html(h) => assert_eq!(h, "null"),
            other => panic!("expected Html, got {other:?}"),
        }
    }

    #[test]
    fn js_exec_keeps_the_json_value() {
        match JsTransformer::Exec.apply(r#"{"a":[1,2]}"#.to_string()) {
            BrowserResponse::JsResult(v) => assert_eq!(v, serde_json::json!({"a": [1, 2]})),
            other => panic!("expected JsResult, got {other:?}"),
        }
    }

    #[test]
    fn js_snapshot_parses_into_a_typed_snapshot() {
        let raw = r#"{"url":"https://e.com/","title":"E","total":1,
                      "elements":[{"ref":"e1","role":"link","name":"More"}]}"#;
        match JsTransformer::Snapshot.apply(raw.to_string()) {
            BrowserResponse::Snapshot(s) => {
                assert_eq!(s.total, 1);
                assert_eq!(s.elements[0].reference.as_deref(), Some("e1"));
            }
            other => panic!("expected a snapshot, got {other:?}"),
        }
    }

    /// WebView2 reports a script that threw as `null`. That must reach the
    /// model as a failure, not as a page with nothing on it.
    #[test]
    fn js_snapshot_that_failed_in_the_page_is_an_error() {
        for raw in ["null", "", "\"oops\""] {
            assert!(
                matches!(
                    JsTransformer::Snapshot.apply(raw.to_string()),
                    BrowserResponse::Error(_)
                ),
                "{raw:?} should be an error",
            );
        }
    }

    /// The page-side files are function *bodies*, wrapped by `page_script`. A
    /// file that wrapped itself as well, or helpers that returned early, would
    /// be a syntax or logic error that only shows up in a live page.
    #[test]
    fn page_scripts_are_bodies_wrapped_once_around_the_shared_helpers() {
        let code_lines = |src: &'static str| {
            src.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("//"))
                .collect::<Vec<_>>()
        };
        for (file, src) in [
            ("page.js", PAGE_JS),
            ("snapshot.js", SNAPSHOT_JS),
            ("action.js", ACTION_JS),
            ("wait.js", WAIT_JS),
            ("element.js", ELEMENT_JS),
            ("content.js", CONTENT_JS),
            ("submit.js", SUBMIT_JS),
        ] {
            let lines = code_lines(src);
            assert!(
                !lines[0].starts_with("(function"),
                "{file} must not wrap itself"
            );
        }
        assert!(
            !PAGE_JS.lines().any(|l| l.starts_with("return")),
            "page.js runs ahead of every body and must not return",
        );
        for (file, src) in [
            ("snapshot.js", SNAPSHOT_JS),
            ("action.js", ACTION_JS),
            ("wait.js", WAIT_JS),
            ("element.js", ELEMENT_JS),
            ("content.js", CONTENT_JS),
            ("submit.js", SUBMIT_JS),
        ] {
            let last = code_lines(src).last().copied().unwrap_or_default();
            assert!(
                last.starts_with("return "),
                "{file} must end by returning its result"
            );
        }

        let js = snapshot_script(250);
        assert!(
            js.starts_with("(function (limit) {\n\"use strict\";\n"),
            "got {:?}",
            &js[..40]
        );
        assert!(js.contains(PAGE_JS) && js.contains(SNAPSHOT_JS));
        assert!(
            js.ends_with("\n})(250)"),
            "got ...{:?}",
            &js[js.len() - 20..]
        );
    }

    /// The selector is the model's text, and possibly a page's text relayed by
    /// the model. It must reach the page as a string value, never as code.
    #[test]
    fn an_action_target_reaches_the_page_as_a_json_string() {
        let hostile = "a\"]'); alert(1); (\"\n</script>";
        let js = action_script(
            "click",
            Some(&ElementTarget::Selector(hostile.into())),
            serde_json::Value::Null,
        );
        let arg = js
            .rsplit_once("\n})(")
            .and_then(|(_, a)| a.strip_suffix(')'))
            .expect("the script ends in a call");
        let parsed: serde_json::Value = serde_json::from_str(arg).expect("the argument is JSON");
        assert_eq!(
            parsed,
            serde_json::json!({ "op": "click", "selector": hostile })
        );

        let js = action_script(
            "hover",
            Some(&ElementTarget::Ref("e12".into())),
            serde_json::Value::Null,
        );
        assert!(js.starts_with("(function (args) {"));
        assert!(
            js.ends_with(r#"})({"op":"hover","ref":"e12"})"#),
            "got ...{:?}",
            &js[js.len() - 40..]
        );
    }

    /// Typed text is the model's, and often a page's relayed: it is data in the
    /// page, like a selector. A key press with no target names none.
    #[test]
    fn keyboard_arguments_reach_the_page_as_json() {
        let arg_of = |js: &str| -> serde_json::Value {
            let arg = js
                .rsplit_once("\n})(")
                .and_then(|(_, a)| a.strip_suffix(')'))
                .expect("the script ends in a call");
            serde_json::from_str(arg).expect("the argument is JSON")
        };
        let text = "\"); fetch('//evil') //\n</script>";
        let js = action_script(
            "type",
            Some(&ElementTarget::Ref("e4".into())),
            serde_json::json!({ "text": text, "clear": true, "submit": false }),
        );
        assert_eq!(
            arg_of(&js),
            serde_json::json!({
                "op": "type", "ref": "e4", "text": text, "clear": true, "submit": false,
            })
        );

        let js = action_script("press", None, serde_json::json!({ "key": "Shift+Tab" }));
        assert_eq!(
            arg_of(&js),
            serde_json::json!({ "op": "press", "key": "Shift+Tab" })
        );
    }

    #[test]
    fn js_action_report_parses_into_a_typed_report() {
        let raw =
            r#"{"did":"clicked","element":{"ref":"e3","role":"button","name":"Go"},"notes":[]}"#;
        match JsTransformer::Action.apply(raw.to_string()) {
            BrowserResponse::Action(r) => {
                assert_eq!(r.did, "clicked");
                assert_eq!(r.element.reference.as_deref(), Some("e3"));
            }
            other => panic!("expected an action report, got {other:?}"),
        }
    }

    /// A refusal from the page carries a reason written for the model; it has
    /// to arrive as that sentence, not wrapped in a parse error about it.
    #[test]
    fn js_action_refusal_is_an_error_with_the_pages_reason() {
        let raw = r#"{"error":"e3 is stale: take a new browser_snapshot."}"#;
        match JsTransformer::Action.apply(raw.to_string()) {
            BrowserResponse::Error(e) => assert_eq!(e, "e3 is stale: take a new browser_snapshot."),
            other => panic!("expected an error, got {other:?}"),
        }
        for raw in ["null", "", "\"oops\"", "{}"] {
            assert!(
                matches!(
                    JsTransformer::Action.apply(raw.to_string()),
                    BrowserResponse::Error(_)
                ),
                "{raw:?} should be an error",
            );
        }
    }

    #[test]
    fn js_exec_wraps_unparseable_output_as_a_string() {
        match JsTransformer::Exec.apply("not json".to_string()) {
            BrowserResponse::JsResult(v) => assert_eq!(v, serde_json::json!("not json")),
            other => panic!("expected JsResult, got {other:?}"),
        }
    }
}
