use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};

const MAX_USER_PROMPTS: usize = 2;
const MAX_TOTAL_MESSAGES: usize = 4;
const MAX_TEXT_CHARS: usize = 600;
const MAX_EMPTY_META_CHARS: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmallSessionStats {
    pub user_prompts: usize,
    pub total_messages: usize,
    pub text_chars: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmallSessionClassification {
    pub candidate: bool,
    pub stats: SmallSessionStats,
    pub reason: String,
}

pub fn classify_session(
    session: &SessionMeta,
    messages: &[SessionMessage],
) -> SmallSessionClassification {
    let stats = SmallSessionStats {
        user_prompts: count_user_prompts(messages),
        total_messages: messages.len(),
        text_chars: count_text_chars(messages),
    };

    if matches!(
        (&session.provider_id, &session.source),
        (ProviderId::Codex, SessionSource::SQLite { .. })
    ) {
        return SmallSessionClassification {
            candidate: false,
            stats,
            reason: "Codex SQLite transcript is metadata-only".to_string(),
        };
    }

    if has_tool_or_attachment_marker(messages) {
        return SmallSessionClassification {
            candidate: false,
            stats,
            reason: "contains tool or attachment markers".to_string(),
        };
    }

    if stats.text_chars == 0 {
        let meta_chars = metadata_chars(session);
        let candidate = meta_chars <= MAX_EMPTY_META_CHARS;
        return SmallSessionClassification {
            candidate,
            stats,
            reason: if candidate {
                format!("empty messages, {meta_chars} title/summary chars")
            } else {
                format!("empty messages but {meta_chars} title/summary chars")
            },
        };
    }

    let candidate = stats.user_prompts <= MAX_USER_PROMPTS
        && stats.total_messages <= MAX_TOTAL_MESSAGES
        && stats.text_chars <= MAX_TEXT_CHARS;
    let reason = format!(
        "{} prompt{}, {} message{}, {} chars",
        stats.user_prompts,
        plural_suffix(stats.user_prompts),
        stats.total_messages,
        plural_suffix(stats.total_messages),
        stats.text_chars
    );
    SmallSessionClassification {
        candidate,
        stats,
        reason,
    }
}

fn count_user_prompts(messages: &[SessionMessage]) -> usize {
    messages
        .iter()
        .filter(|message| {
            message.role.eq_ignore_ascii_case("user") && !message.content.trim().is_empty()
        })
        .count()
}

fn count_text_chars(messages: &[SessionMessage]) -> usize {
    messages
        .iter()
        .map(|message| message.content.trim().chars().count())
        .sum()
}

fn metadata_chars(session: &SessionMeta) -> usize {
    [
        session.title.as_deref().unwrap_or_default(),
        session.summary.as_deref().unwrap_or_default(),
    ]
    .iter()
    .map(|value| value.trim().chars().count())
    .sum()
}

fn has_tool_or_attachment_marker(messages: &[SessionMessage]) -> bool {
    messages.iter().any(|message| {
        let role = message.role.to_ascii_lowercase();
        if role == "tool" || role.contains("tool") {
            return true;
        }

        let content = message.content.to_ascii_lowercase();
        [
            "[tool:",
            "tool_result",
            "function_call",
            "[file:",
            "[attachment:",
            "<attachment",
            "file://",
            "data:image/",
            "![",
        ]
        .iter()
        .any(|marker| content.contains(marker))
    })
}

fn plural_suffix(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ProviderId, SessionSource};

    fn session_with_meta(title: Option<&str>, summary: Option<&str>) -> SessionMeta {
        SessionMeta {
            target_id: "local".to_string(),
            target_name: "Local".to_string(),
            provider_id: ProviderId::Codex,
            session_id: "session-1".to_string(),
            title: title.map(str::to_string),
            summary: summary.map(str::to_string),
            project_dir: None,
            created_at: None,
            last_active_at: None,
            source: SessionSource::File {
                path: "session-1.jsonl".to_string(),
            },
            resume_command: None,
        }
    }

    fn message(role: &str, content: &str) -> SessionMessage {
        SessionMessage {
            role: role.to_string(),
            content: content.to_string(),
            ts: None,
        }
    }

    #[test]
    fn hello_style_session_is_candidate() {
        let session = session_with_meta(Some("Hello"), None);
        let decision = classify_session(
            &session,
            &[message("user", "Hello"), message("assistant", "Hi")],
        );

        assert!(decision.candidate);
        assert_eq!(decision.stats.user_prompts, 1);
        assert!(decision.reason.contains("1 prompt"));
    }

    #[test]
    fn two_short_prompts_are_candidate() {
        let session = session_with_meta(None, None);
        let decision = classify_session(
            &session,
            &[
                message("user", "Hello"),
                message("assistant", "Hi"),
                message("user", "Thanks"),
                message("assistant", "Anytime"),
            ],
        );

        assert!(decision.candidate);
        assert_eq!(decision.stats.user_prompts, 2);
        assert_eq!(decision.stats.total_messages, 4);
    }

    #[test]
    fn long_single_message_is_excluded() {
        let session = session_with_meta(None, None);
        let decision = classify_session(&session, &[message("user", &"x".repeat(601))]);

        assert!(!decision.candidate);
        assert_eq!(decision.stats.text_chars, 601);
    }

    #[test]
    fn tool_role_is_excluded() {
        let session = session_with_meta(None, None);
        let decision = classify_session(
            &session,
            &[message("user", "Hello"), message("tool", "result")],
        );

        assert!(!decision.candidate);
        assert_eq!(decision.reason, "contains tool or attachment markers");
    }

    #[test]
    fn tool_marker_is_excluded() {
        let session = session_with_meta(None, None);
        let decision = classify_session(
            &session,
            &[
                message("user", "search"),
                message("assistant", "[Tool: web_search]"),
            ],
        );

        assert!(!decision.candidate);
        assert_eq!(decision.reason, "contains tool or attachment markers");
    }

    #[test]
    fn more_than_four_messages_is_excluded() {
        let session = session_with_meta(None, None);
        let decision = classify_session(
            &session,
            &[
                message("user", "a"),
                message("assistant", "b"),
                message("user", "c"),
                message("assistant", "d"),
                message("assistant", "e"),
            ],
        );

        assert!(!decision.candidate);
        assert_eq!(decision.stats.total_messages, 5);
    }

    #[test]
    fn empty_short_session_is_candidate() {
        let session = session_with_meta(Some("Hi"), None);
        let decision = classify_session(&session, &[]);

        assert!(decision.candidate);
        assert!(decision.reason.contains("empty messages"));
    }

    #[test]
    fn empty_session_with_long_metadata_is_excluded() {
        let session = session_with_meta(Some(&"x".repeat(81)), None);
        let decision = classify_session(&session, &[]);

        assert!(!decision.candidate);
        assert!(decision.reason.contains("title/summary"));
    }
}
