//! What stands between a model's command and the page: the tool and site
//! policy, the audit log, and asking the user first (`[mcp] confirm`,
//! `confirm_sites`, `confirm_submits`).

use crate::*;

/// The body of the would-it-submit-a-form check (`[mcp] confirm_submits`).
pub(crate) const SUBMIT_JS: &str = include_str!("submit.js");

/// Whether `cmd` needs the page asked if it submits a form: a click, or
/// Enter. `Type` with `submit` is known to without asking.
fn submit_check_script(cmd: &BrowserCommand) -> Option<String> {
    let (mode, target) = match cmd {
        BrowserCommand::Click { target } => ("click", Some(target)),
        BrowserCommand::PressKey { target, key } if key.trim().eq_ignore_ascii_case("enter") => {
            ("enter", target.as_ref())
        }
        _ => return None,
    };
    let mut args = serde_json::json!({ "mode": mode });
    match target {
        Some(ElementTarget::Ref(r)) => args["ref"] = r.as_str().into(),
        Some(ElementTarget::Selector(sel)) => args["selector"] = sel.as_str().into(),
        None => {}
    }
    Some(page_script("args", &args.to_string(), SUBMIT_JS))
}

/// What `submit.js` answered: `Some(where)` if the action submits a form
/// (`where` its action URL, when given), `None` if not. A result that cannot
/// be read counts as submitting, so the user is asked rather than skipped.
fn parse_submit_check(raw: &str) -> Option<Option<String>> {
    let v: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return Some(None),
    };
    match v.get("submits").and_then(serde_json::Value::as_bool) {
        Some(false) => None,
        Some(true) => Some(v.get("to").and_then(|t| t.as_str()).map(str::to_owned)),
        None => Some(None),
    }
}

/// Whether `cmd` changes the page: what `[mcp] confirm_sites` asks about.
/// Reading, scrolling and screenshots do not.
fn changes_page(cmd: &BrowserCommand) -> bool {
    matches!(
        cmd,
        BrowserCommand::Click { .. }
            | BrowserCommand::Type { .. }
            | BrowserCommand::Select { .. }
            | BrowserCommand::PressKey { .. }
            | BrowserCommand::ExecuteJs { .. }
    )
}

/// A command held while `submit.js` says whether it submits a form.
pub(crate) struct SubmitCheck {
    pub(crate) cmd: BrowserCommand,
    pub(crate) reply: oneshot::Sender<BrowserResponse>,
    pub(crate) tool: &'static str,
    /// The tab it was asked in: the answer is for that page only.
    pub(crate) tab_id: String,
    pub(crate) issued: Instant,
}

impl BrowserState {
    /// Dispatch a single MCP command on the main thread.
    /// Synchronous commands respond immediately via the oneshot sender.
    /// JS-injection commands queue a callback and complete via `poll()`.
    /// Run an MCP command, recorded in the audit log. The log takes the reply
    /// channel and passes the answer on once it is written down; a command
    /// answered at once is finished here rather than a tick later.
    pub(crate) fn dispatch_audited(
        &mut self,
        cmd: BrowserCommand,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        let tx = self
            .audit
            .start(self.store.as_ref(), &mut self.storage, &cmd, tx);
        let tool = audit::tool_name(&cmd);
        let _span = tracing::trace_span!("command", tool).entered();
        if !self.tool_policy.permits(tool) {
            let why = match &self.tool_policy.error {
                Some(e) => e.clone(),
                None => format!("{tool} is not allowed in this profile ([mcp] in its config.toml)"),
            };
            let _ = tx.send(BrowserResponse::Error(why));
        } else if let Err(why) = self.check_sites(&cmd) {
            let _ = tx.send(BrowserResponse::Error(why));
        } else if let Some(reason) = self.must_confirm(&cmd, tool) {
            self.ask_approval(cmd, tx, tool, reason);
        } else if let Some(js) = self.submit_check_needed(&cmd) {
            self.check_submit(cmd, tx, tool, &js);
        } else {
            self.run_marked(cmd, tx);
        }
        self.audit.poll(self.store.as_ref(), &mut self.storage);
    }

    /// Run a command the model sent, and mark the tab it worked in.
    fn run_marked(&mut self, cmd: BrowserCommand, tx: oneshot::Sender<BrowserResponse>) {
        let step = marks_tab(&cmd).then(|| step_words(&cmd));
        self.dispatch_command(cmd, tx);
        // After, so a new tab is the one marked.
        if let Some(step) = step {
            let tab = self.tab_mut();
            tab.model_at = Some(Instant::now());
            tab.model_step = step;
        }
    }

    /// Why `cmd` must ask the user before it runs, if it must: its tool is
    /// in `[mcp] confirm`, it changes a page on a `confirm_sites` site, or it
    /// types and submits with `confirm_submits` on. Anything allowed for the
    /// session is not asked again.
    fn must_confirm(&self, cmd: &BrowserCommand, tool: &str) -> Option<approval::Reason> {
        let url = self.tab().live_url();
        let reasons = [
            self.tool_policy
                .confirms(tool)
                .then_some(approval::Reason::Tool),
            changes_page(cmd)
                .then(|| self.tool_policy.sites.asks_on(&url))
                .flatten()
                .map(|site| approval::Reason::Site(site.to_string())),
            (self.tool_policy.confirm_submits
                && matches!(cmd, BrowserCommand::Type { submit: true, .. }))
            .then(|| approval::Reason::Submit {
                site: sites::url_host(&url).unwrap_or(url.clone()),
                to: None,
            }),
        ];
        reasons
            .into_iter()
            .flatten()
            .find(|r| self.approvals.must_ask(&r.key(tool)))
    }

    /// The `submit.js` check `cmd` needs before it runs, if any.
    fn submit_check_needed(&self, cmd: &BrowserCommand) -> Option<String> {
        if !self.tool_policy.confirm_submits || self.tab().internal.is_some() {
            return None;
        }
        submit_check_script(cmd)
    }

    /// Ask the page whether `cmd` submits a form, and hold it until it says.
    fn check_submit(
        &mut self,
        cmd: BrowserCommand,
        tx: oneshot::Sender<BrowserResponse>,
        tool: &'static str,
        js: &str,
    ) {
        let id = self.next_submit_check;
        self.next_submit_check += 1;
        let result_tx = self.submit_tx.clone();
        let sent = self.tab().view.run_script_with_result(
            js,
            Box::new(move |raw| {
                let _ = result_tx.send((id, raw));
            }),
        );
        if let Err(e) = sent {
            let _ = tx.send(BrowserResponse::Error(e));
            return;
        }
        self.submit_checks.insert(
            id,
            SubmitCheck {
                cmd,
                reply: tx,
                tool,
                tab_id: self.tab().tab_id.clone(),
                issued: Instant::now(),
            },
        );
    }

    /// Settle the submit checks the page has answered: ask the user about an
    /// action that submits a form, run the rest. One the page never answers
    /// is refused.
    pub(crate) fn poll_submit_checks(&mut self) {
        while let Ok((id, raw)) = self.submit_rx.try_recv() {
            let Some(check) = self.submit_checks.remove(&id) else {
                continue;
            };
            if self.tab().tab_id != check.tab_id {
                let _ = check.reply.send(BrowserResponse::Error(
                    "the active tab changed before the action ran; try again".to_string(),
                ));
                continue;
            }
            match parse_submit_check(&raw) {
                Some(to) => {
                    let url = self.tab().live_url();
                    let reason = approval::Reason::Submit {
                        site: sites::url_host(&url).unwrap_or(url),
                        to,
                    };
                    if self.approvals.must_ask(&reason.key(check.tool)) {
                        self.ask_approval(check.cmd, check.reply, check.tool, reason);
                    } else {
                        self.run_marked(check.cmd, check.reply);
                    }
                }
                None => self.run_marked(check.cmd, check.reply),
            }
        }
        let lost: Vec<u64> = self
            .submit_checks
            .iter()
            .filter(|(_, c)| c.issued.elapsed() >= JS_CALLBACK_TIMEOUT)
            .map(|(id, _)| *id)
            .collect();
        for id in lost {
            if let Some(check) = self.submit_checks.remove(&id) {
                let _ = check.reply.send(BrowserResponse::Error(
                    "the page did not say whether this submits a form, so it was not run"
                        .to_string(),
                ));
            }
        }
    }

    /// Whether the profile's site rules let the model run `cmd`: where a
    /// navigation would go, or the site the active tab is on for a command
    /// that reads or acts on the page.
    fn check_sites(&self, cmd: &BrowserCommand) -> Result<(), String> {
        match cmd {
            BrowserCommand::Navigate { url } | BrowserCommand::NewTab { url: Some(url), .. } => {
                sites::refuse_script_url(url)?
            }
            _ => {}
        }
        let sites = &self.tool_policy.sites;
        if !sites.restricts() {
            return Ok(());
        }
        match cmd {
            BrowserCommand::Navigate { url } => sites.check(url),
            // A browser page as the home page opens as one, not as an address.
            BrowserCommand::NewTab { url: None }
                if InternalPage::from_url(&self.profile.startup.homepage).is_some() =>
            {
                Ok(())
            }
            BrowserCommand::NewTab { url } => match url.clone().or_else(|| self.homepage_url()) {
                Some(url) => sites.check(&url),
                None => Ok(()),
            },
            cmd if acts_on_page(cmd) => sites
                .check(&self.tab().live_url())
                .map_err(|why| format!("the active tab is on a site the model may not use: {why}")),
            _ => Ok(()),
        }
    }

    /// Hold a command until the user answers the approval bar.
    fn ask_approval(
        &mut self,
        cmd: BrowserCommand,
        tx: oneshot::Sender<BrowserResponse>,
        tool: &'static str,
        reason: approval::Reason,
    ) {
        let url = self.tab().live_url();
        let site = page_origin(&url).unwrap_or(url);
        let showing = self.approvals.front().is_some();
        self.approvals.ask(approval::Pending {
            summary: approval::summarise(&cmd, tool) + &reason.note(),
            key: reason.key(tool),
            cmd,
            reply: tx,
            tool,
            tab_id: self.tab().tab_id.clone(),
            site,
            deadline: Instant::now() + approval::APPROVAL_WAIT,
        });
        if !showing {
            self.resize_webviews();
            self.window
                .request_user_attention(Some(winit::window::UserAttentionType::Informational));
        }
    }

    /// Refuse approval requests nobody answered, and tick the bar's countdown.
    pub(crate) fn poll_approvals(&mut self) -> bool {
        let showing = self.approvals.front().is_some();
        let mut changed = self.approvals.expire(Instant::now());
        if showing && self.approvals.front().is_none() {
            self.resize_webviews();
        }
        if let Some(p) = self.approvals.front() {
            let left = p
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs();
            if left != self.approval_second {
                self.approval_second = left;
                changed = true;
            }
        }
        changed
    }

    /// Apply the user's answer to the approval bar.
    pub(crate) fn decide_approval(&mut self, decision: approval::Decision) {
        let run = self.approvals.decide(decision);
        for p in run {
            // An approval is for what the user saw: the same tab, on the
            // same site.
            let url = self.tab().live_url();
            let site = page_origin(&url).unwrap_or(url);
            if self.tab().tab_id != p.tab_id || site != p.site {
                let _ = p.reply.send(BrowserResponse::Error(format!(
                    "{} was approved for {} in {}, but the active tab has changed since; \
                     ask again",
                    p.tool, p.site, p.tab_id
                )));
                continue;
            }
            self.dispatch_command(p.cmd, p.reply);
        }
        if self.approvals.front().is_none() {
            self.resize_webviews();
        }
        self.audit.poll(self.store.as_ref(), &mut self.storage);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_click_or_enter_is_checked_for_a_form_submission() {
        let click = BrowserCommand::Click {
            target: ElementTarget::Ref("e3".into()),
        };
        let js = submit_check_script(&click).unwrap();
        assert!(js.contains(r#""mode":"click""#) && js.contains(r#""ref":"e3""#));
        let enter = BrowserCommand::PressKey {
            target: None,
            key: "Enter".into(),
        };
        assert!(submit_check_script(&enter)
            .unwrap()
            .contains(r#""mode":"enter""#));
        let tab = BrowserCommand::PressKey {
            target: None,
            key: "Tab".into(),
        };
        assert!(submit_check_script(&tab).is_none());
        assert!(submit_check_script(&BrowserCommand::GetUrl).is_none());
    }

    #[test]
    fn a_submit_check_that_cannot_be_read_asks_rather_than_skips() {
        assert_eq!(parse_submit_check(r#"{"submits":false}"#), None);
        assert_eq!(
            parse_submit_check(r#"{"submits":true,"to":"https://a.example/pay"}"#),
            Some(Some("https://a.example/pay".into()))
        );
        assert_eq!(parse_submit_check("null"), Some(None));
        assert_eq!(parse_submit_check("not json"), Some(None));
    }

    #[test]
    fn reading_and_scrolling_do_not_change_the_page() {
        assert!(changes_page(&BrowserCommand::Click {
            target: ElementTarget::Ref("e1".into())
        }));
        assert!(changes_page(&BrowserCommand::ExecuteJs {
            code: "1".into()
        }));
        assert!(!changes_page(&BrowserCommand::GetPageHtml));
        assert!(!changes_page(&BrowserCommand::GetUrl));
    }
}
