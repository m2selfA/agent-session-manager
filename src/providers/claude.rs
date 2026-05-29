#![allow(clippy::collapsible_if)]

use color_eyre::eyre::{Result, bail, eyre};
use serde_json::Value;

use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};
use crate::providers::codex::collect_files;
use crate::providers::{ScanContext, expect_file_source};
use crate::storage::Store;
use crate::utils::{
    TITLE_MAX_CHARS, extract_text, parse_timestamp_to_ms, path_basename, truncate_summary,
};

pub fn scan_sessions(ctx: &ScanContext<'_>) -> Vec<SessionMeta> {
    let mut files = Vec::new();
    for root in ctx.provider_roots(ProviderId::Claude) {
        collect_files(ctx.store, &root, "jsonl", &mut files);
    }
    files
        .iter()
        .filter_map(|path| parse_session(ctx.store, ctx.target_id, ctx.target_name, path))
        .collect()
}

pub fn load_messages(store: &Store, source: &SessionSource) -> Result<Vec<SessionMessage>> {
    let path = expect_file_source(source)?;
    let data = store.read_to_string(path)?;
    let mut messages = Vec::new();
    for line in data.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("isMeta").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(message) = value.get("message") else {
            continue;
        };
        let mut role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        if role == "user" {
            if let Some(Value::Array(items)) = message.get("content") {
                let all_tool_results = !items.is_empty()
                    && items.iter().all(|item| {
                        item.get("type").and_then(Value::as_str) == Some("tool_result")
                    });
                if all_tool_results {
                    role = "tool".to_string();
                }
            }
        }
        let content = message.get("content").map(extract_text).unwrap_or_default();
        if content.trim().is_empty() {
            continue;
        }
        let ts = value.get("timestamp").and_then(parse_timestamp_to_ms);
        messages.push(SessionMessage { role, content, ts });
    }
    Ok(messages)
}

pub fn delete_session(store: &Store, source: &SessionSource, session_id: &str) -> Result<bool> {
    let path = expect_file_source(source)?;
    let meta = parse_session(store, "local", "local", path)
        .ok_or_else(|| eyre!("Failed to parse Claude session metadata: {path}"))?;
    if meta.session_id != session_id {
        bail!(
            "Claude session ID mismatch: expected {}, found {}",
            session_id,
            meta.session_id
        );
    }
    if let Some(stem) = file_stem(path) {
        let parent = parent_path(path).unwrap_or_default();
        let sidecar = store.join_path(&parent, &stem);
        store.remove_dir_all(&sidecar)?;
    }
    store.remove_file(path)?;
    Ok(true)
}

fn parse_session(
    store: &Store,
    target_id: &str,
    target_name: &str,
    path: &str,
) -> Option<SessionMeta> {
    if file_name(path).is_some_and(|name| name.starts_with("agent-")) {
        return None;
    }
    let data = store.read_to_string(path).ok()?;
    let lines: Vec<&str> = data.lines().collect();
    let head = lines.iter().take(10).copied().collect::<Vec<_>>();
    let skip = lines.len().saturating_sub(30);
    let tail = lines.iter().skip(skip).copied().collect::<Vec<_>>();

    let mut session_id = None;
    let mut project_dir = None;
    let mut created_at = None;
    let mut first_user_message = None;

    for line in head {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if session_id.is_none() {
            session_id = value
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if project_dir.is_none() {
            project_dir = value.get("cwd").and_then(Value::as_str).map(str::to_string);
        }
        if created_at.is_none() {
            created_at = value.get("timestamp").and_then(parse_timestamp_to_ms);
        }
        if first_user_message.is_none() {
            let is_user = value.get("type").and_then(Value::as_str) == Some("user")
                || value
                    .get("message")
                    .and_then(|msg| msg.get("role"))
                    .and_then(Value::as_str)
                    == Some("user");
            if is_user {
                if let Some(message) = value.get("message") {
                    let text = message.get("content").map(extract_text).unwrap_or_default();
                    let trimmed = text.trim();
                    if !trimmed.is_empty()
                        && !trimmed.contains("<local-command-caveat>")
                        && !trimmed.starts_with("<command-name>")
                    {
                        first_user_message = Some(trimmed.to_string());
                    }
                }
            }
        }
    }

    let mut last_active_at = None;
    let mut summary = None;
    let mut custom_title = None;
    for line in tail.iter().rev() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if last_active_at.is_none() {
            last_active_at = value.get("timestamp").and_then(parse_timestamp_to_ms);
        }
        if custom_title.is_none()
            && value.get("type").and_then(Value::as_str) == Some("custom-title")
        {
            custom_title = value
                .get("customTitle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string);
        }
        if summary.is_none() {
            if value.get("isMeta").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(message) = value.get("message") {
                let text = message.get("content").map(extract_text).unwrap_or_default();
                if !text.trim().is_empty() {
                    summary = Some(text);
                }
            }
        }
    }

    let session_id = session_id.or_else(|| file_stem(path))?;
    let title = custom_title
        .map(|text| truncate_summary(&text, TITLE_MAX_CHARS))
        .or_else(|| first_user_message.map(|text| truncate_summary(&text, TITLE_MAX_CHARS)))
        .or_else(|| project_dir.as_deref().and_then(path_basename));
    let summary = summary.map(|text| truncate_summary(&text, 160));

    Some(SessionMeta {
        target_id: target_id.to_string(),
        target_name: target_name.to_string(),
        provider_id: ProviderId::Claude,
        session_id: session_id.clone(),
        title,
        summary,
        project_dir,
        created_at,
        last_active_at,
        source: SessionSource::File {
            path: path.to_string(),
        },
        resume_command: Some(format!("claude --resume {session_id}")),
    })
}

pub(crate) fn file_name(path: &str) -> Option<String> {
    path.rsplit(['/', '\\']).next().map(str::to_string)
}

pub(crate) fn file_stem(path: &str) -> Option<String> {
    let name = file_name(path)?;
    name.rsplit_once('.')
        .map(|(stem, _)| stem.to_string())
        .or(Some(name))
}

pub(crate) fn parent_path(path: &str) -> Option<String> {
    path.rsplit_once(['/', '\\'])
        .map(|(parent, _)| parent.to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::cleanup;
    use crate::storage::LocalStore;

    #[test]
    fn delete_removes_main_file_and_sidecar_directory() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session-123.jsonl");
        let sidecar = temp.path().join("session-123");
        fs::create_dir_all(sidecar.join("tool-results")).expect("sidecar");
        fs::write(sidecar.join("tool-results").join("1.txt"), "result").expect("tool result");
        fs::write(
            &path,
            concat!(
                "{\"sessionId\":\"session-123\",\"cwd\":\"/tmp/project\",\"timestamp\":\"2026-03-06T10:00:00Z\"}\n",
                "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"},\"sessionId\":\"session-123\",\"timestamp\":\"2026-03-06T10:01:00Z\"}\n"
            ),
        )
        .expect("session");

        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let source = SessionSource::File {
            path: path.display().to_string(),
        };

        delete_session(&store, &source, "session-123").expect("delete");

        assert!(!path.exists());
        assert!(!sidecar.exists());
    }

    #[test]
    fn image_only_message_keeps_attachment_marker_for_cleanup() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("session-image.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"sessionId\":\"session-image\",\"cwd\":\"/tmp/project\",\"timestamp\":\"2026-03-06T10:00:00Z\"}\n",
                "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"image\",\"source\":{\"type\":\"base64\",\"media_type\":\"image/png\",\"data\":\"...\"}}]},\"sessionId\":\"session-image\",\"timestamp\":\"2026-03-06T10:01:00Z\"}\n"
            ),
        )
        .expect("session");

        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let source = SessionSource::File {
            path: path.display().to_string(),
        };
        let messages = load_messages(&store, &source).expect("messages");
        let session = parse_session(&store, "local", "Local", &path.display().to_string())
            .expect("session meta");
        let decision = cleanup::classify_session(&session, &messages);

        assert_eq!(messages[0].content, "[attachment:image]");
        assert!(!decision.candidate);
        assert_eq!(decision.reason, "contains tool or attachment markers");
    }
}
