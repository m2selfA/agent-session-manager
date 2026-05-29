#![allow(clippy::collapsible_if)]

use std::sync::LazyLock;

use color_eyre::eyre::{Result, bail, eyre};
use regex::Regex;
use serde_json::Value;

use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};
use crate::providers::{ScanContext, expect_file_source};
use crate::storage::Store;
use crate::utils::{
    TITLE_MAX_CHARS, extract_text, parse_timestamp_to_ms, path_basename, truncate_summary,
};

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
        .expect("valid Codex UUID regex")
});

pub fn scan_sessions(ctx: &ScanContext<'_>) -> Vec<SessionMeta> {
    let roots = [
        ctx.store.root_for(&[".codex", "sessions"]),
        ctx.store.root_for(&[".codex", "archived_sessions"]),
    ];
    let mut files = Vec::new();
    for root in &roots {
        collect_files(ctx.store, root, "jsonl", &mut files);
    }
    files
        .iter()
        .filter_map(|path| parse_session(ctx, path))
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
        if value.get("type").and_then(Value::as_str) != Some("response_item") {
            continue;
        }
        let Some(payload) = value.get("payload") else {
            continue;
        };

        let payload_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let (role, content) = match payload_type {
            "message" => {
                let role = payload
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let content = payload.get("content").map(extract_text).unwrap_or_default();
                (role, content)
            }
            "function_call" => {
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                ("assistant".to_string(), format!("[Tool: {name}]"))
            }
            "function_call_output" => (
                "tool".to_string(),
                payload
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
            _ => continue,
        };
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
    let meta = parse_session_for_path(store, "local", "local", path)
        .ok_or_else(|| eyre!("Failed to parse Codex session metadata: {path}"))?;
    if meta.session_id != session_id {
        bail!(
            "Codex session ID mismatch: expected {}, found {}",
            session_id,
            meta.session_id
        );
    }
    store.remove_file(path)?;
    Ok(true)
}

fn parse_session(ctx: &ScanContext<'_>, path: &str) -> Option<SessionMeta> {
    parse_session_for_path(ctx.store, ctx.target_id, ctx.target_name, path)
}

fn parse_session_for_path(
    store: &Store,
    target_id: &str,
    target_name: &str,
    path: &str,
) -> Option<SessionMeta> {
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
        if created_at.is_none() {
            created_at = value.get("timestamp").and_then(parse_timestamp_to_ms);
        }
        if value.get("type").and_then(Value::as_str) == Some("session_meta") {
            if let Some(payload) = value.get("payload") {
                if is_subagent_source(payload.get("source")) {
                    return None;
                }
                if session_id.is_none() {
                    session_id = payload
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                if project_dir.is_none() {
                    project_dir = payload
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                if let Some(ts) = payload.get("timestamp").and_then(parse_timestamp_to_ms) {
                    created_at.get_or_insert(ts);
                }
            }
        }
        if first_user_message.is_none()
            && value.get("type").and_then(Value::as_str) == Some("response_item")
        {
            if let Some(payload) = value.get("payload") {
                if payload.get("type").and_then(Value::as_str) == Some("message")
                    && payload.get("role").and_then(Value::as_str) == Some("user")
                {
                    let text = payload.get("content").map(extract_text).unwrap_or_default();
                    let trimmed = text.trim();
                    if !trimmed.is_empty()
                        && !trimmed.starts_with("# AGENTS.md")
                        && !trimmed.starts_with("<environment_context>")
                    {
                        first_user_message = Some(trimmed.to_string());
                    }
                }
            }
        }
    }

    let mut last_active_at = None;
    let mut summary = None;
    for line in tail.iter().rev() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if last_active_at.is_none() {
            last_active_at = value.get("timestamp").and_then(parse_timestamp_to_ms);
        }
        if summary.is_none() && value.get("type").and_then(Value::as_str) == Some("response_item") {
            if let Some(payload) = value.get("payload") {
                if payload.get("type").and_then(Value::as_str) == Some("message") {
                    let text = payload.get("content").map(extract_text).unwrap_or_default();
                    if !text.trim().is_empty() {
                        summary = Some(text);
                    }
                }
            }
        }
    }

    let session_id = session_id.or_else(|| infer_session_id_from_filename(path))?;
    let title = first_user_message
        .map(|text| truncate_summary(&text, TITLE_MAX_CHARS))
        .or_else(|| project_dir.as_deref().and_then(path_basename));
    let summary = summary.map(|text| truncate_summary(&text, 160));

    Some(SessionMeta {
        target_id: target_id.to_string(),
        target_name: target_name.to_string(),
        provider_id: ProviderId::Codex,
        session_id: session_id.clone(),
        title,
        summary,
        project_dir,
        created_at,
        last_active_at,
        source: SessionSource::File {
            path: path.to_string(),
        },
        resume_command: Some(format!("codex resume {session_id}")),
    })
}

fn is_subagent_source(source: Option<&Value>) -> bool {
    source
        .and_then(Value::as_object)
        .map(|source| source.contains_key("subagent"))
        .unwrap_or(false)
}

fn infer_session_id_from_filename(path: &str) -> Option<String> {
    let file_name = path.rsplit(['/', '\\']).next()?;
    UUID_RE.find(file_name).map(|mat| mat.as_str().to_string())
}

pub(crate) fn collect_files(store: &Store, root: &str, ext: &str, files: &mut Vec<String>) {
    let Ok(names) = store.list_dir(root) else {
        return;
    };
    for name in names {
        let path = store.join_path(root, &name);
        if name.ends_with(&format!(".{ext}")) {
            files.push(path);
        } else {
            collect_files(store, &path, ext, files);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::storage::LocalStore;

    #[test]
    fn scan_includes_active_and_archived_and_skips_subagents() {
        let temp = tempdir().expect("tempdir");
        let home = temp.path();
        let active = home.join(".codex").join("sessions");
        let archived = home.join(".codex").join("archived_sessions");
        fs::create_dir_all(&active).expect("active");
        fs::create_dir_all(&archived).expect("archived");
        fs::write(
            active.join("active.jsonl"),
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"active-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Active session\"}}\n"
            ),
        )
        .expect("write active");
        fs::write(
            archived.join("archived.jsonl"),
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"archived-id\",\"cwd\":\"/tmp/project\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Archived session\"}}\n"
            ),
        )
        .expect("write archived");
        fs::write(
            active.join("subagent.jsonl"),
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"subagent-id\",\"cwd\":\"/tmp/project\",\"source\":{\"subagent\":{\"thread_spawn\":{}}}}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Subagent\"}}\n"
            ),
        )
        .expect("write subagent");

        let store = Store::Local(LocalStore::new(home.to_path_buf()));
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
        };
        let ids = scan_sessions(&ctx)
            .into_iter()
            .map(|session| session.session_id)
            .collect::<Vec<_>>();

        assert!(ids.contains(&"active-id".to_string()));
        assert!(ids.contains(&"archived-id".to_string()));
        assert!(!ids.contains(&"subagent-id".to_string()));
    }
}
