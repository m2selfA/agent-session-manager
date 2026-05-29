use color_eyre::eyre::{Context, Result, bail, eyre};
use serde_json::Value;

use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};
use crate::providers::{ScanContext, expect_file_source};
use crate::storage::Store;
use crate::utils::{parse_timestamp_to_ms, truncate_summary};

pub fn scan_sessions(ctx: &ScanContext<'_>) -> Vec<SessionMeta> {
    let tmp_dir = ctx.store.root_for(&[".gemini", "tmp"]);
    let Ok(project_dirs) = ctx.store.list_dir(&tmp_dir) else {
        return Vec::new();
    };
    let mut sessions = Vec::new();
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
            if let Some(mut meta) = parse_session(ctx.store, ctx.target_id, ctx.target_name, &path)
            {
                meta.project_dir = project_root.clone();
                sessions.push(meta);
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
        let mut content = match msg.get("content") {
            Some(Value::String(text)) => text.to_string(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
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
