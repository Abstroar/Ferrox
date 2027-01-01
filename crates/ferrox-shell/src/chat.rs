//! The AI sidebar's conversation.

use crate::*;

/// Incremental events from the AI streaming task, relayed to the main thread.
pub(crate) enum AiStreamEvent {
    /// A text delta arrived — append to the in-progress response.
    Chunk(String),
    /// The stream finished, complete or not.
    Done(ferrox_ai::Ending),
    /// The stream failed; the string replaces the response as an error message.
    Error(String),
}

/// One question and its answer in a tab's sidebar conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatEntry {
    pub(crate) question: String,
    pub(crate) answer: String,
    pub(crate) status: ChatStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChatStatus {
    /// The answer is still streaming in.
    Streaming,
    /// The answer is complete, or was cut off at the length limit.
    Answered,
    /// The request failed or the model declined; `answer` says which. Shown,
    /// but never sent back as history.
    Failed,
}

impl ChatEntry {
    /// Apply one streaming event to the entry it belongs to.
    pub(crate) fn apply(&mut self, event: AiStreamEvent) {
        match event {
            AiStreamEvent::Chunk(text) => self.answer.push_str(&text),
            AiStreamEvent::Done(ending) => {
                if let Some(notice) = ending.notice() {
                    if !self.answer.is_empty() {
                        self.answer.push_str("\n\n");
                    }
                    self.answer.push_str(notice);
                }
                self.status = if ending == ferrox_ai::Ending::Refused {
                    ChatStatus::Failed
                } else {
                    ChatStatus::Answered
                };
            }
            AiStreamEvent::Error(msg) => {
                self.answer = msg;
                self.status = ChatStatus::Failed;
            }
        }
    }
}

/// The model `profile`'s sidebar asks: its `ai.model`, or the default when
/// that is unset or blank.
pub(crate) fn ai_model(profile: &ferrox_config::ProfileConfig) -> &str {
    profile
        .ai
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(ferrox_ai::DEFAULT_MODEL)
}

/// The turns to send with the next question: every answered entry, in order.
/// Failed entries and the one still streaming are left out, so the model never
/// sees an error message as something it said.
pub(crate) fn chat_history(chat: &[ChatEntry]) -> Vec<ferrox_ai::Turn> {
    chat.iter()
        .filter(|e| e.status == ChatStatus::Answered)
        .map(|e| ferrox_ai::Turn {
            question: e.question.clone(),
            answer: e.answer.clone(),
        })
        .collect()
}

impl BrowserState {
    pub(crate) fn ask_ai(&mut self, question: String) {
        self.tabs[self.active_tab].ask_ai(question);
    }

    /// The model this profile's sidebar asks.
    pub(crate) fn ai_model(&self) -> &str {
        ai_model(&self.profile)
    }

    /// Switch this profile's sidebar model and save it to `config.toml`. The
    /// choice applies from the next question; one already streaming finishes
    /// on the model it started with.
    pub(crate) fn set_ai_model(&mut self, model: &str) {
        self.profile.ai.model = Some(model.to_string());
        // An open settings form holds the whole profile: saving it must not
        // bring the old model back.
        if let Some(form) = &mut self.pages.settings {
            form.ai.model = self.profile.ai.model.clone();
        }
        if let Err(e) = (self.save_profile)(&self.profile) {
            tracing::error!(
                "could not save the model choice for '{}': {e:#}",
                self.profile.name
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(q: &str, a: &str, status: ChatStatus) -> ChatEntry {
        ChatEntry {
            question: q.into(),
            answer: a.into(),
            status,
        }
    }

    #[test]
    fn a_streamed_answer_accumulates_then_is_answered() {
        let mut e = entry("q", "", ChatStatus::Streaming);
        e.apply(AiStreamEvent::Chunk("Hel".into()));
        e.apply(AiStreamEvent::Chunk("lo".into()));
        e.apply(AiStreamEvent::Done(ferrox_ai::Ending::Complete));
        assert_eq!(e, entry("q", "Hello", ChatStatus::Answered));
    }

    #[test]
    fn a_cut_off_answer_keeps_its_text_and_says_so() {
        let mut e = entry("q", "partial", ChatStatus::Streaming);
        e.apply(AiStreamEvent::Done(ferrox_ai::Ending::MaxTokens));
        assert_eq!(e.status, ChatStatus::Answered);
        assert!(e.answer.starts_with("partial\n\n["), "got {:?}", e.answer);
    }

    #[test]
    fn a_refusal_or_error_fails_the_entry() {
        let mut e = entry("q", "", ChatStatus::Streaming);
        e.apply(AiStreamEvent::Done(ferrox_ai::Ending::Refused));
        assert_eq!(e.status, ChatStatus::Failed);
        assert!(
            e.answer.starts_with('['),
            "the notice alone: {:?}",
            e.answer
        );

        let mut e = entry("q", "half", ChatStatus::Streaming);
        e.apply(AiStreamEvent::Error("Error: boom".into()));
        assert_eq!(e, entry("q", "Error: boom", ChatStatus::Failed));
    }

    #[test]
    fn only_answered_entries_become_history() {
        let chat = [
            entry("q1", "a1", ChatStatus::Answered),
            entry("q2", "Error: x", ChatStatus::Failed),
            entry("q3", "a3", ChatStatus::Answered),
            entry("q4", "", ChatStatus::Streaming),
        ];
        let turns: Vec<_> = chat_history(&chat)
            .into_iter()
            .map(|t| (t.question, t.answer))
            .collect();
        assert_eq!(
            turns,
            [
                ("q1".to_string(), "a1".to_string()),
                ("q3".into(), "a3".into())
            ]
        );
    }

    #[test]
    fn the_sidebar_model_falls_back_to_the_default() {
        let mut p = ferrox_config::ProfileConfig::new("t");
        assert_eq!(ai_model(&p), ferrox_ai::DEFAULT_MODEL);
        p.ai.model = Some("  ".into());
        assert_eq!(ai_model(&p), ferrox_ai::DEFAULT_MODEL);
        p.ai.model = Some(" claude-haiku-5-5 ".into());
        assert_eq!(ai_model(&p), "claude-haiku-5-5");
    }
}
