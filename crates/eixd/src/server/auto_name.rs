use super::*;

impl Daemon {
    /// After the first user turn, ask the model for a short title and update
    /// the session row. A manually renamed session is never overwritten.
    pub(super) async fn maybe_auto_name_session(&self, session_id: &str) {
        let Ok(session) = self.require_session(session_id) else {
            return;
        };
        if session.origin == SessionOrigin::Agent || !needs_auto_name(&session) {
            return;
        }
        let Ok(events) = self.store.events(session_id) else {
            return;
        };
        let mut user_count = 0usize;
        let mut first_user = String::new();
        let mut transcript = String::new();
        for event in &events {
            match event.kind {
                EventKind::UserMessage => {
                    let Ok(message) = UserMessagePayload::deserialize(&event.payload) else {
                        continue;
                    };
                    user_count += 1;
                    if user_count > 2 {
                        break;
                    }
                    if first_user.is_empty() {
                        first_user = message.text.clone();
                    }
                    let text = if message.text.trim().is_empty() {
                        "[image]".to_string()
                    } else {
                        cap_text(message.text.trim(), 1_500)
                    };
                    transcript.push_str(&format!("User: {text}\n\n"));
                }
                EventKind::AssistantMessage => {
                    if user_count == 0 || user_count > 2 {
                        continue;
                    }
                    let Ok(message) =
                        eix_core::AssistantMessagePayload::deserialize(&event.payload)
                    else {
                        continue;
                    };
                    if message.text.trim().is_empty() {
                        continue;
                    }
                    transcript.push_str(&format!(
                        "Assistant: {}\n\n",
                        cap_text(message.text.trim(), 1_500)
                    ));
                }
                _ => {}
            }
        }
        if user_count < 1 {
            return;
        }
        let fallback = sanitize_session_name(&auto_name(if first_user.trim().is_empty() {
            "session"
        } else {
            &first_user
        }));
        let generated = self
            .generate_session_name(&session, &transcript)
            .await
            .and_then(|raw| {
                let name = clean_generated_name(&raw);
                (!name.is_empty()).then_some(name)
            });
        let name = generated.unwrap_or(fallback);
        let name = if name.is_empty() {
            "session".to_string()
        } else {
            name
        };
        // Re-read after the provider call: a manual rename wins.
        let Ok(latest) = self.require_session(session_id) else {
            return;
        };
        if !needs_auto_name(&latest) {
            return;
        }
        if let Ok(Some(renamed)) = self.store.rename_session(session_id, &name) {
            self.emit_session(&renamed);
        }
    }

    pub(super) async fn generate_session_name(
        &self,
        session: &Session,
        transcript: &str,
    ) -> Option<String> {
        let config = self.config.load_full();
        let model = self.model_for_background(session);
        let route = config.route(&model);
        let messages = vec![
            ChatMessage::system(
                "You name coding-agent sessions. Read the conversation and reply with only a short session title. Requirements: 2-6 words, at most 32 characters including spaces, use the main language the conversation is written in, separate English words with single spaces, no punctuation, no quotes, no markdown.",
            ),
            ChatMessage::user(format!(
                "Conversation:\n\n{}\nReturn only the session title.",
                cap_text(transcript.trim(), 8_000)
            )),
        ];
        let cancel = AtomicBool::new(false);
        let provider = self.provider.load_full();
        let completion = provider
            .stream_chat(&messages, &route, &[], &cancel, |_| {}, |_| {})
            .await
            .ok()?;
        Some(completion.text)
    }
}
