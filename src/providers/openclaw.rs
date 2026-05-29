#![allow(clippy::collapsible_if)]

use std::collections::HashMap;

use color_eyre::eyre::{Context, Result, bail, eyre};
use serde_json::Value;

use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};
use crate::providers::{ScanContext, expect_file_source};
use crate::storage::Store;
use crate::utils::{
    TITLE_MAX_CHARS, extract_text, parse_timestamp_to_ms, path_basename, truncate_summary,
};

pub fn scan_sessions(ctx: &ScanContext<'_>) -> Vec<SessionMeta> {
    let mut sessions = Vec::new();
    for agents_dir in ctx.provider_roots(ProviderId::OpenClaw) {
        let Ok(agent_names) = ctx.store.list_dir(&agents_dir) else {
            continue;
        };
        for agent in agent_names {
            let sessions_dir = ctx
                .store
                .join_path(&ctx.store.join_path(&agents_dir, &agent), "sessions");
            let display_names = load_display_names(ctx.store, &sessions_dir);
            let Ok(files) = ctx.store.list_dir(&sessions_dir) else {
                continue;
            };
            for file in files {
                if !file.ends_with(".jsonl") {
                    continue;
                }
                let path = ctx.store.join_path(&sessions_dir, &file);
                if let Some(meta) = parse_session(
                    ctx.store,
                    ctx.target_id,
                    ctx.target_name,
                    &path,
                    Some(&display_names),
                ) {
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
    let mut messages = Vec::new();
    for line in data.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = value.get("message") else {
            continue;
        };
        let raw_role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let role = match raw_role {
            "toolResult" => "tool",
            other => other,
        }
        .to_string();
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
    let meta = parse_session(store, "local", "local", path, None)
        .ok_or_else(|| eyre!("Failed to parse OpenClaw session metadata: {path}"))?;
    if meta.session_id != session_id {
        bail!(
            "OpenClaw session ID mismatch: expected {}, found {}",
            session_id,
            meta.session_id
        );
    }
    let index_path = store.join_path(&parent_path(path).unwrap_or_default(), "sessions.json");
    prune_sessions_index(store, &index_path, session_id, path)?;
    store.remove_file(path)?;
    Ok(true)
}

fn load_display_names(store: &Store, sessions_dir: &str) -> HashMap<String, String> {
    let index_path = store.join_path(sessions_dir, "sessions.json");
    let Ok(content) = store.read_to_string(&index_path) else {
        return HashMap::new();
    };
    let Ok(index) = serde_json::from_str::<serde_json::Map<String, Value>>(&content) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for entry in index.values() {
        if let (Some(id), Some(name)) = (
            entry.get("sessionId").and_then(Value::as_str),
            entry.get("displayName").and_then(Value::as_str),
        ) {
            if !name.is_empty() {
                map.insert(id.to_string(), name.to_string());
            }
        }
    }
    map
}

fn parse_session(
    store: &Store,
    target_id: &str,
    target_name: &str,
    path: &str,
    display_names: Option<&HashMap<String, String>>,
) -> Option<SessionMeta> {
    let data = store.read_to_string(path).ok()?;
    let lines: Vec<&str> = data.lines().collect();
    let head = lines.iter().take(10).copied().collect::<Vec<_>>();
    let skip = lines.len().saturating_sub(30);
    let tail = lines.iter().skip(skip).copied().collect::<Vec<_>>();
    let mut session_id = None;
    let mut cwd = None;
    let mut created_at = None;
    let mut summary = None;
    let mut first_user_message = None;
    for line in head {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if created_at.is_none() {
            created_at = value.get("timestamp").and_then(parse_timestamp_to_ms);
        }
        let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        if event_type == "session" {
            if session_id.is_none() {
                session_id = value.get("id").and_then(Value::as_str).map(str::to_string);
            }
            if cwd.is_none() {
                cwd = value.get("cwd").and_then(Value::as_str).map(str::to_string);
            }
            continue;
        }
        if event_type == "message" {
            if let Some(message) = value.get("message") {
                let text = message.get("content").map(extract_text).unwrap_or_default();
                let cleaned = strip_message_id_suffix(&text);
                if !cleaned.trim().is_empty() {
                    if first_user_message.is_none()
                        && message.get("role").and_then(Value::as_str) == Some("user")
                    {
                        first_user_message = Some(cleaned.trim().to_string());
                    }
                    if summary.is_none() {
                        summary = Some(cleaned.trim().to_string());
                    }
                }
            }
        }
    }
    let mut last_active_at = None;
    for line in tail.iter().rev() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(ts) = value.get("timestamp").and_then(parse_timestamp_to_ms) {
            last_active_at = Some(ts);
            break;
        }
    }
    let session_id = session_id.or_else(|| file_stem(path))?;
    let title = display_names
        .and_then(|names| names.get(&session_id))
        .filter(|text| !text.is_empty())
        .map(|text| truncate_summary(text, TITLE_MAX_CHARS))
        .or_else(|| first_user_message.map(|text| truncate_summary(&text, TITLE_MAX_CHARS)))
        .or_else(|| cwd.as_deref().and_then(path_basename));
    let summary = summary.map(|text| truncate_summary(&text, 160));
    Some(SessionMeta {
        target_id: target_id.to_string(),
        target_name: target_name.to_string(),
        provider_id: ProviderId::OpenClaw,
        session_id,
        title,
        summary,
        project_dir: cwd,
        created_at,
        last_active_at,
        source: SessionSource::File {
            path: path.to_string(),
        },
        resume_command: None,
    })
}

fn prune_sessions_index(
    store: &Store,
    index_path: &str,
    session_id: &str,
    source_path: &str,
) -> Result<()> {
    if !store.exists(index_path) {
        return Ok(());
    }
    let content = store.read_to_string(index_path)?;
    let mut index: serde_json::Map<String, Value> =
        serde_json::from_str(&content).context("Failed to parse OpenClaw sessions index")?;
    index.retain(|_, entry| {
        let same_id = entry.get("sessionId").and_then(Value::as_str) == Some(session_id);
        let same_file = entry.get("sessionFile").and_then(Value::as_str) == Some(source_path);
        !(same_id || same_file)
    });
    store.write_json_pretty(index_path, &Value::Object(index))
}

fn strip_message_id_suffix(text: &str) -> &str {
    if let Some(pos) = text.rfind("\n[message_id:") {
        text[..pos].trim_end()
    } else {
        text
    }
}

fn file_stem(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next()?;
    Some(
        name.rsplit_once('.')
            .map(|(stem, _)| stem)
            .unwrap_or(name)
            .to_string(),
    )
}

fn parent_path(path: &str) -> Option<String> {
    path.rsplit_once(['/', '\\'])
        .map(|(parent, _)| parent.to_string())
}
