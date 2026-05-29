use color_eyre::eyre::{Context, Result, bail, eyre};
use serde_json::Value;

use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};
use crate::providers::{ScanContext, expect_file_source};
use crate::storage::Store;
use crate::utils::{extract_text, parse_timestamp_to_ms, truncate_summary};

pub fn scan_sessions(ctx: &ScanContext<'_>) -> Vec<SessionMeta> {
    let mut sessions = Vec::new();
    for tmp_dir in ctx.provider_roots(ProviderId::Gemini) {
        let Ok(project_dirs) = ctx.store.list_dir(&tmp_dir) else {
            continue;
        };
        for project in project_dirs {
            let project_dir = ctx.store.join_path(&tmp_dir, &project);
            let chats_dir = ctx.store.join_path(&project_dir, "chats");
            let project_root = ctx
                .store
                .read_to_string(&ctx.store.join_path(&project_dir, ".project_root"))
                .ok();
            let Ok(files) = ctx.store.list_dir(&chats_dir) else {
                continue;
            };
            for file in files {
                if !file.ends_with(".json") {
                    continue;
                }
                let path = ctx.store.join_path(&chats_dir, &file);
                if let Some(mut meta) =
                    parse_session(ctx.store, ctx.target_id, ctx.target_name, &path)
                {
                    meta.project_dir = project_root.clone();
                    sessions.push(meta);
                }
            }
        }
    }
    sessions
}

pub fn load_messages(store: &Store, source: &SessionSource) -> Result<Vec<SessionMessage>> {
    let path = expect_file_source(source)?;
    let data = store.read_to_string(path)?;
    let value: Value =
        serde_json::from_str(&data).context("Failed to parse Gemini session JSON")?;
    let messages = value
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| eyre!("No messages array found"))?;

    let mut result = Vec::new();
    for msg in messages {
        let role = match msg.get("type").and_then(Value::as_str) {
            Some("gemini") => "assistant",
            Some("user") => "user",
            Some("info") | Some("error") => continue,
            _ => continue,
        };
        let mut content = msg.get("content").map(extract_text).unwrap_or_default();
        if let Some(Value::Array(calls)) = msg.get("toolCalls") {
            for call in calls {
                if let Some(name) = call.get("name").and_then(Value::as_str) {
                    if !content.is_empty() {
                        content.push('\n');
                    }
                    content.push_str(&format!("[Tool: {name}]"));
                }
            }
        }
        if content.trim().is_empty() {
            continue;
        }
        let ts = msg.get("timestamp").and_then(parse_timestamp_to_ms);
        result.push(SessionMessage {
            role: role.to_string(),
            content,
            ts,
        });
    }
    Ok(result)
}

pub fn delete_session(store: &Store, source: &SessionSource, session_id: &str) -> Result<bool> {
    let path = expect_file_source(source)?;
    let meta = parse_session(store, "local", "local", path)
        .ok_or_else(|| eyre!("Failed to parse Gemini session metadata: {path}"))?;
    if meta.session_id != session_id {
        bail!(
            "Gemini session ID mismatch: expected {}, found {}",
            session_id,
            meta.session_id
        );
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
    let data = store.read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&data).ok()?;
    let session_id = value.get("sessionId").and_then(Value::as_str)?.to_string();
    let created_at = value.get("startTime").and_then(parse_timestamp_to_ms);
    let last_active_at = value.get("lastUpdated").and_then(parse_timestamp_to_ms);
    let title = value
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| {
            msgs.iter()
                .find(|msg| msg.get("type").and_then(Value::as_str) == Some("user"))
                .and_then(|msg| match msg.get("content") {
                    Some(Value::String(text)) => Some(text.as_str()),
                    _ => None,
                })
                .filter(|text| !text.trim().is_empty())
                .map(|text| truncate_summary(text, 160))
        });
    Some(SessionMeta {
        target_id: target_id.to_string(),
        target_name: target_name.to_string(),
        provider_id: ProviderId::Gemini,
        session_id: session_id.clone(),
        title: title.clone(),
        summary: title,
        project_dir: None,
        created_at,
        last_active_at: last_active_at.or(created_at),
        source: SessionSource::File {
            path: path.to_string(),
        },
        resume_command: Some(format!("gemini --resume {session_id}")),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::cleanup;
    use crate::storage::LocalStore;

    #[test]
    fn inline_data_message_keeps_attachment_marker_for_cleanup() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("gemini-session.json");
        fs::write(
            &path,
            concat!(
                "{",
                "\"sessionId\":\"gemini-session\",",
                "\"startTime\":\"2026-03-06T10:00:00Z\",",
                "\"lastUpdated\":\"2026-03-06T10:01:00Z\",",
                "\"messages\":[",
                "{\"type\":\"user\",\"timestamp\":\"2026-03-06T10:01:00Z\",\"content\":[{\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"...\"}}]}",
                "]",
                "}"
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
