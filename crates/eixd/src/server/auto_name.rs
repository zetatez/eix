use super::*;

/// Recent exchanges a periodic re-name reads. The first name reads the opening
/// turns; a re-name reads the tail, which is where the stale title's subject
/// has usually moved to.
const PERIODIC_TRANSCRIPT_EXCHANGES: usize = 3;

/// Placeholder text for an image-only user message in the naming transcript:
/// one `[image N]` tag per attached image, in attachment order.
pub(super) fn image_placeholder(images: &[ImageAttachment]) -> String {
    if images.is_empty() {
        "[image 1]".to_string()
    } else {
        (1..=images.len())
            .map(|number| format!("[image {number}]"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl Daemon {
    /// Name the session, or re-name it once the configured gap has passed.
    ///
    /// The first name is unconditional: an unnamed session is useless in the
    /// picker, and the interval only governs the periodic re-names that keep a
    /// stale title in step with the work. A hand-typed name stops both paths
    /// until the user renames again with `source = "auto"`.
    pub(super) async fn maybe_auto_name_session(&self, session_id: &str) {
        let Ok(session) = self.require_session(session_id) else {
            return;
        };
        let config = self.config.load_full();
        if session.origin == SessionOrigin::Agent
            || session.name_source == eix_core::NameSource::Manual
        {
            return;
        }
        // Count this turn before judging, so the interval is measured in
        // completed turns and survives a restart.
        let completed = self.store.bump_auto_name_turns(session_id).unwrap_or(1);
        let unnamed = needs_auto_name(&session);
        if !naming_due(&session, &config.session, completed) {
            return;
        }
        let Ok(events) = self.store.events(session_id) else {
            return;
        };
        // One flat list of exchanges: the first name reads the opening turns,
        // a periodic re-name reads the recent ones that made the title stale.
        let mut messages: Vec<(bool, String)> = Vec::new();
        for event in &events {
            match event.kind {
                EventKind::UserMessage => {
                    let Ok(message) = UserMessagePayload::deserialize(&event.payload) else {
                        continue;
                    };
                    let text = if message.text.trim().is_empty() {
                        image_placeholder(&message.images)
                    } else {
                        cap_text(message.text.trim(), 1_500)
                    };
                    messages.push((true, text));
                }
                EventKind::AssistantMessage => {
                    let Ok(message) =
                        eix_core::AssistantMessagePayload::deserialize(&event.payload)
                    else {
                        continue;
                    };
                    if message.text.trim().is_empty() {
                        continue;
                    }
                    messages.push((false, cap_text(message.text.trim(), 1_500)));
                }
                _ => {}
            }
        }
        if !messages.iter().any(|(user, _)| *user) {
            return;
        }
        let first_user = messages
            .iter()
            .find(|(user, _)| *user)
            .map(|(_, text)| text.clone())
            .unwrap_or_default();
        let chosen: Vec<&(bool, String)> = if unnamed {
            messages.iter().take(4).collect()
        } else {
            let start = messages
                .len()
                .saturating_sub(PERIODIC_TRANSCRIPT_EXCHANGES * 2);
            messages[start..].iter().collect()
        };
        let mut transcript = String::new();
        for (user, text) in chosen {
            transcript.push_str(if *user { "User: " } else { "Assistant: " });
            transcript.push_str(text);
            transcript.push_str("\n\n");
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
        // The first name must exist even when the provider call fails; a
        // periodic re-name is skipped instead, because the old title still
        // works and a stale fallback would be worse than none.
        let name = match generated {
            Some(name) => name,
            None if unnamed => fallback,
            None => {
                // Leave the counter alone: it counts the session's turns, so a
                // failed attempt simply waits for the next fixed turn number
                // instead of pulling the schedule forward.
                crate::log_info!(
                    "eixd: session {session_id} produced no session name; retrying at the next interval"
                );
                return;
            }
        };
        let name = if name.is_empty() {
            "session".to_string()
        } else {
            name
        };
        // Re-read after the provider call: a manual rename wins.
        let Ok(latest) = self.require_session(session_id) else {
            return;
        };
        if latest.name_source == eix_core::NameSource::Manual {
            return;
        }
        // The same title is not a change: write nothing and emit nothing. The
        // counter keeps running, so the next attempt is still the next fixed
        // turn number rather than every turn from here on.
        if latest.name.trim() == name.trim() {
            return;
        }
        if let Ok(Some(renamed)) =
            self.store
                .rename_session_from(session_id, &name, eix_core::NameSource::Auto)
        {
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
                "You name coding-agent sessions. Read the conversation and reply with only a short session title. Requirements: 2-6 words, at most 32 characters including spaces, always in English even when the conversation is in another language, separate words with single spaces, no punctuation, no quotes, no markdown, no emoji.",
            ),
            ChatMessage::user(format!(
                "Conversation:\n\n{}\nReturn only the session title.",
                cap_text(transcript.trim(), 8_000)
            )),
        ];
        let cancel = crate::cancel::Cancel::default();
        let provider = self.provider.load_full();
        let completion = provider
            .stream_chat(&messages, &route, &[], &cancel, |_| {}, |_| {})
            .await
            .ok()?;
        Some(completion.text)
    }
}

/// Whether a completed turn should (re-)name this session.
///
/// Split out from the daemon so the three rules that decide it are testable
/// without a provider: an agent is never named, a hand-typed name is never
/// overwritten, and the first name is unconditional while later ones follow the
/// configured interval.
pub(super) fn naming_due(
    session: &Session,
    config: &eix_core::SessionNamingConfig,
    completed: i64,
) -> bool {
    if session.origin == SessionOrigin::Agent {
        return false;
    }
    if session.name_source == eix_core::NameSource::Manual {
        return false;
    }
    if needs_auto_name(session) {
        // First conversation: forced, whatever the config says.
        return true;
    }
    // Already named by the namer, so only the periodic path applies. A row from
    // before the feature carries `initial` and is left alone: it may hold a name
    // the user typed.
    session.name_source == eix_core::NameSource::Auto && config.due(completed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_only_messages_get_numbered_placeholders() {
        let image = |path: &str| ImageAttachment {
            path: path.to_string(),
            mime: "image/png".into(),
            data: String::new(),
            blob: None,
            bytes: Some(3),
        };
        assert_eq!(image_placeholder(&[]), "[image 1]");
        assert_eq!(image_placeholder(&[image("a.png")]), "[image 1]");
        assert_eq!(
            image_placeholder(&[image("a.png"), image("b.png")]),
            "[image 1] [image 2]"
        );
        assert!(!image_placeholder(&[image("a.png")]).contains("[image]"));
    }
}
