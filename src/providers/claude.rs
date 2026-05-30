#![allow(clippy::collapsible_if)]

use std::collections::{HashMap, HashSet};

use color_eyre::eyre::{Result, bail, eyre};
use serde::Deserialize;
use serde_json::Value;

use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};
use crate::providers::codex::collect_files;
use crate::providers::{ScanContext, expect_file_source};
use crate::storage::Store;
use crate::utils::{
    TITLE_MAX_CHARS, extract_text, parse_timestamp_to_ms, path_basename, truncate_summary,
};

const CLAUDE_COMPAT_ROOT_NAMES: [&str; 3] = ["projects", "transcripts", "sessions"];

#[derive(Debug, Clone, Default)]
struct ClaudeHistoryEntry {
    first_prompt: Option<String>,
    project_path: Option<String>,
    last_active_at: Option<i64>,
}

#[derive(Debug, Clone, Default)]
struct ClaudeIndexEntry {
    session_id: String,
    full_path: String,
    first_prompt: Option<String>,
    project_path: Option<String>,
    created_at: Option<i64>,
    modified_at: Option<i64>,
    is_sidechain: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeSessionsIndex {
    #[serde(default)]
    entries: Vec<ClaudeSessionsIndexEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeSessionsIndexEntry {
    session_id: String,
    full_path: String,
    #[serde(default)]
    first_prompt: Option<String>,
    #[serde(default)]
    project_path: Option<String>,
    #[serde(default)]
    created: Option<String>,
    #[serde(default)]
    modified: Option<String>,
    #[serde(default)]
    file_mtime: Option<i64>,
    #[serde(default)]
    is_sidechain: bool,
}

pub(crate) fn expand_roots(store: &Store, roots: &[String]) -> Vec<String> {
    let mut expanded = Vec::new();
    for root in roots {
        if path_basename(root).as_deref() == Some(".claude") {
            for child in CLAUDE_COMPAT_ROOT_NAMES {
                push_unique_root(&mut expanded, store.join_path(root, child));
            }
        } else {
            push_unique_root(&mut expanded, root.clone());
        }
    }
    expanded
}

pub fn scan_sessions(ctx: &ScanContext<'_>) -> Vec<SessionMeta> {
    let roots = ctx.provider_roots(ProviderId::Claude);
    let mut sessions = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut seen_session_ids = HashSet::new();

    for root in &roots {
        collect_project_root_sessions(
            ctx,
            root,
            &mut sessions,
            &mut seen_paths,
            &mut seen_session_ids,
        );
    }
    for root in &roots {
        collect_compat_root_sessions(
            ctx,
            root,
            &mut sessions,
            &mut seen_paths,
            &mut seen_session_ids,
        );
    }

    sessions
}

pub fn load_messages(store: &Store, source: &SessionSource) -> Result<Vec<SessionMessage>> {
    let path = expect_file_source(source)?;
    let data = store.read_to_string(path)?;
    Ok(data
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|value| parse_message_entry(&value))
        .collect())
}

pub fn delete_session(store: &Store, source: &SessionSource, session_id: &str) -> Result<bool> {
    let path = expect_file_source(source)?;
    let meta = parse_session(
        store,
        "local",
        "local",
        path,
        None,
        history_entries_for_root(store, path).get(session_id),
    )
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

fn collect_project_root_sessions(
    ctx: &ScanContext<'_>,
    root: &str,
    sessions: &mut Vec<SessionMeta>,
    seen_paths: &mut HashSet<String>,
    seen_session_ids: &mut HashSet<String>,
) {
    if is_projects_root(root) {
        let Ok(names) = ctx.store.list_dir(root) else {
            return;
        };
        let history_entries = history_entries_for_root(ctx.store, root);
        for name in names {
            let project_root = ctx.store.join_path(root, &name);
            collect_project_dir_sessions(
                ctx,
                &project_root,
                &history_entries,
                sessions,
                seen_paths,
                seen_session_ids,
            );
        }
        return;
    }

    let Ok(names) = ctx.store.list_dir(root) else {
        return;
    };
    if looks_like_project_dir(&names) {
        let history_entries = history_entries_for_root(ctx.store, root);
        collect_project_dir_sessions(
            ctx,
            root,
            &history_entries,
            sessions,
            seen_paths,
            seen_session_ids,
        );
    }
}

fn collect_project_dir_sessions(
    ctx: &ScanContext<'_>,
    project_root: &str,
    history_entries: &HashMap<String, ClaudeHistoryEntry>,
    sessions: &mut Vec<SessionMeta>,
    seen_paths: &mut HashSet<String>,
    seen_session_ids: &mut HashSet<String>,
) {
    let Ok(names) = ctx.store.list_dir(project_root) else {
        return;
    };
    if !looks_like_project_dir(&names) {
        return;
    }

    let (index_by_path, index_by_session_id) =
        index_entries_for_project_root(ctx.store, project_root);
    let mut file_paths = Vec::new();
    for name in &names {
        if is_session_file_name(name) {
            push_unique_root(&mut file_paths, ctx.store.join_path(project_root, name));
        }
    }
    for entry in index_by_path.values() {
        if is_session_file_path(&entry.full_path) {
            push_unique_root(&mut file_paths, entry.full_path.clone());
        }
    }

    for path in file_paths {
        if should_skip_session_path(&path) {
            continue;
        }
        let file_session_id = file_stem(&path);
        let index_entry = index_by_path.get(&path).or_else(|| {
            file_session_id
                .as_deref()
                .and_then(|id| index_by_session_id.get(id))
        });
        if index_entry.is_some_and(|entry| entry.is_sidechain) {
            continue;
        }
        let history_entry = index_entry
            .map(|entry| entry.session_id.as_str())
            .or(file_session_id.as_deref())
            .and_then(|session_id| history_entries.get(session_id));
        let Some(session) = parse_session(
            ctx.store,
            ctx.target_id,
            ctx.target_name,
            &path,
            index_entry,
            history_entry,
        ) else {
            continue;
        };
        if !seen_paths.insert(path.clone()) {
            continue;
        }
        if !seen_session_ids.insert(session.session_id.clone()) {
            continue;
        }
        sessions.push(session);
    }
}

fn collect_compat_root_sessions(
    ctx: &ScanContext<'_>,
    root: &str,
    sessions: &mut Vec<SessionMeta>,
    seen_paths: &mut HashSet<String>,
    seen_session_ids: &mut HashSet<String>,
) {
    if !is_compat_root(root) {
        return;
    }

    let history_entries = history_entries_for_root(ctx.store, root);
    let mut files = Vec::new();
    collect_files(ctx.store, root, "jsonl", &mut files);
    for path in files {
        if should_skip_session_path(&path) || !seen_paths.insert(path.clone()) {
            continue;
        }
        let history_entry =
            file_stem(&path).and_then(|session_id| history_entries.get(&session_id));
        let Some(session) = parse_session(
            ctx.store,
            ctx.target_id,
            ctx.target_name,
            &path,
            None,
            history_entry,
        ) else {
            continue;
        };
        if !seen_session_ids.insert(session.session_id.clone()) {
            continue;
        }
        sessions.push(session);
    }
}

fn parse_session(
    store: &Store,
    target_id: &str,
    target_name: &str,
    path: &str,
    index_entry: Option<&ClaudeIndexEntry>,
    history_entry: Option<&ClaudeHistoryEntry>,
) -> Option<SessionMeta> {
    if should_skip_session_path(path) {
        return None;
    }
    let data = store.read_to_string(path).ok()?;
    let values = data
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect::<Vec<_>>();
    if values.is_empty() {
        return None;
    }

    let mut session_id = index_entry.map(|entry| entry.session_id.clone());
    let mut project_dir = index_entry.and_then(|entry| entry.project_path.clone());
    let mut created_at = index_entry.and_then(|entry| entry.created_at);
    let mut first_user_message = index_entry.and_then(|entry| entry.first_prompt.clone());

    for value in values.iter().take(10) {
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
            first_user_message = user_prompt_text(value);
        }
    }

    if project_dir.is_none() {
        project_dir = history_entry.and_then(|entry| entry.project_path.clone());
    }
    if first_user_message.is_none() {
        first_user_message = history_entry.and_then(|entry| entry.first_prompt.clone());
    }

    let mut last_active_at = index_entry.and_then(|entry| entry.modified_at);
    let mut summary = None;
    let mut custom_title = None;
    for value in values.iter().rev().take(30) {
        if last_active_at.is_none() {
            last_active_at = value.get("timestamp").and_then(parse_timestamp_to_ms);
        }
        if custom_title.is_none() {
            custom_title = title_from_entry(value);
        }
        if summary.is_none() {
            summary = summary_text_from_entry(value);
        }
    }

    if last_active_at.is_none() {
        last_active_at = history_entry.and_then(|entry| entry.last_active_at);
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

fn parse_message_entry(value: &Value) -> Option<SessionMessage> {
    if value.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }

    if let Some(message) = value.get("message") {
        return parse_nested_message(value, message);
    }

    let entry_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    let ts = value.get("timestamp").and_then(parse_timestamp_to_ms);
    match entry_type {
        "user" => {
            let content = value.get("content").map(extract_text).unwrap_or_default();
            let content = content.trim();
            (!content.is_empty()).then(|| SessionMessage {
                role: "user".to_string(),
                content: content.to_string(),
                ts,
            })
        }
        "tool_use" => Some(SessionMessage {
            role: "tool".to_string(),
            content: format!(
                "[Tool: {}]",
                value
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            ),
            ts,
        }),
        "tool_result" => Some(SessionMessage {
            role: "tool".to_string(),
            content: format!(
                "[Tool result: {}]",
                value
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            ),
            ts,
        }),
        "assistant" => {
            let content = value.get("content").map(extract_text).unwrap_or_default();
            let content = content.trim();
            (!content.is_empty()).then(|| SessionMessage {
                role: "assistant".to_string(),
                content: content.to_string(),
                ts,
            })
        }
        _ => None,
    }
}

fn parse_nested_message(value: &Value, message: &Value) -> Option<SessionMessage> {
    let mut role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    if role == "user" {
        if let Some(Value::Array(items)) = message.get("content") {
            let all_tool_results = !items.is_empty()
                && items
                    .iter()
                    .all(|item| item.get("type").and_then(Value::as_str) == Some("tool_result"));
            if all_tool_results {
                role = "tool".to_string();
            }
        }
    }
    let content = message.get("content").map(extract_text).unwrap_or_default();
    let content = content.trim();
    (!content.is_empty()).then(|| SessionMessage {
        role,
        content: content.to_string(),
        ts: value.get("timestamp").and_then(parse_timestamp_to_ms),
    })
}

fn user_prompt_text(value: &Value) -> Option<String> {
    let text = if let Some(message) = value.get("message") {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            return None;
        }
        message.get("content").map(extract_text).unwrap_or_default()
    } else if value.get("type").and_then(Value::as_str) == Some("user") {
        value.get("content").map(extract_text).unwrap_or_default()
    } else {
        return None;
    };

    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.contains("<local-command-caveat>")
        || trimmed.starts_with("<command-name>")
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn title_from_entry(value: &Value) -> Option<String> {
    match value.get("type").and_then(Value::as_str) {
        Some("custom-title") => value
            .get("customTitle")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        Some("ai-title") => value
            .get("aiTitle")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

fn summary_text_from_entry(value: &Value) -> Option<String> {
    if let Some(message) = value.get("message") {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            return None;
        }
        let text = message.get("content").map(extract_text).unwrap_or_default();
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }

    match value.get("type").and_then(Value::as_str) {
        Some("user") | Some("assistant") => {
            let text = value.get("content").map(extract_text).unwrap_or_default();
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        _ => None,
    }
}

fn history_entries_for_root(store: &Store, root: &str) -> HashMap<String, ClaudeHistoryEntry> {
    let Some(base_dir) = claude_base_dir(root) else {
        return HashMap::new();
    };
    let history_path = store.join_path(&base_dir, "history.jsonl");
    let Ok(data) = store.read_to_string(&history_path) else {
        return HashMap::new();
    };

    let mut entries = HashMap::new();
    for line in data.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(session_id) = value
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let last_active_at = value.get("timestamp").and_then(parse_timestamp_to_ms);
        let candidate = ClaudeHistoryEntry {
            first_prompt: value
                .get("display")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string),
            project_path: value
                .get("project")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string),
            last_active_at,
        };
        let should_replace = entries
            .get(&session_id)
            .and_then(|existing: &ClaudeHistoryEntry| existing.last_active_at)
            .unwrap_or(0)
            <= last_active_at.unwrap_or(0);
        if should_replace {
            entries.insert(session_id, candidate);
        }
    }
    entries
}

fn index_entries_for_project_root(
    store: &Store,
    project_root: &str,
) -> (
    HashMap<String, ClaudeIndexEntry>,
    HashMap<String, ClaudeIndexEntry>,
) {
    let index_path = store.join_path(project_root, "sessions-index.json");
    let Ok(data) = store.read_to_string(&index_path) else {
        return (HashMap::new(), HashMap::new());
    };
    let Ok(index) = serde_json::from_str::<ClaudeSessionsIndex>(&data) else {
        return (HashMap::new(), HashMap::new());
    };

    let mut by_path = HashMap::new();
    let mut by_session_id = HashMap::new();
    for entry in index.entries {
        let created_at = entry
            .created
            .as_deref()
            .and_then(|value| parse_timestamp_to_ms(&Value::String(value.to_string())));
        let modified_at = entry
            .modified
            .as_deref()
            .and_then(|value| parse_timestamp_to_ms(&Value::String(value.to_string())))
            .or(entry.file_mtime);
        let parsed = ClaudeIndexEntry {
            session_id: entry.session_id.clone(),
            full_path: entry.full_path.clone(),
            first_prompt: entry.first_prompt,
            project_path: entry.project_path,
            created_at,
            modified_at,
            is_sidechain: entry.is_sidechain,
        };
        by_path.insert(parsed.full_path.clone(), parsed.clone());
        by_session_id.insert(parsed.session_id.clone(), parsed);
    }

    (by_path, by_session_id)
}

fn claude_base_dir(path: &str) -> Option<String> {
    let (separator, parts) = split_path_parts(path)?;
    let mut collected = Vec::new();
    for part in parts {
        collected.push(part.to_string());
        if part == ".claude" {
            return Some(join_path_parts(&collected, separator));
        }
    }
    None
}

fn split_path_parts(path: &str) -> Option<(char, Vec<&str>)> {
    let separator = if path.contains('\\') { '\\' } else { '/' };
    let parts = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    (!parts.is_empty()).then_some((separator, parts))
}

fn join_path_parts(parts: &[String], separator: char) -> String {
    let prefix = if separator == '\\' { "" } else { "/" };
    format!("{prefix}{}", parts.join(&separator.to_string()))
}

fn is_projects_root(path: &str) -> bool {
    path_basename(path).as_deref() == Some("projects")
}

fn is_compat_root(path: &str) -> bool {
    matches!(
        path_basename(path).as_deref(),
        Some("transcripts") | Some("sessions")
    )
}

fn looks_like_project_dir(names: &[String]) -> bool {
    names
        .iter()
        .any(|name| name == "sessions-index.json" || is_session_file_name(name))
}

fn is_session_file_name(name: &str) -> bool {
    name.ends_with(".jsonl") && name != "sessions-index.json" && name != "history.jsonl"
}

fn is_session_file_path(path: &str) -> bool {
    file_name(path).is_some_and(|name| is_session_file_name(&name))
}

fn should_skip_session_path(path: &str) -> bool {
    if file_name(path).is_some_and(|name| name.starts_with("agent-")) {
        return true;
    }
    if !is_session_file_path(path) {
        return true;
    }
    path.split(['/', '\\'])
        .any(|segment| segment == "subagents")
}

fn push_unique_root(roots: &mut Vec<String>, value: String) {
    if !roots.iter().any(|existing| existing == &value) {
        roots.push(value);
    }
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
    use crate::providers::default_provider_roots;
    use crate::storage::LocalStore;

    #[test]
    fn expand_roots_expands_claude_base_override() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let base = temp.path().join(".claude").display().to_string();

        assert_eq!(
            expand_roots(&store, &[base]),
            vec![
                temp.path()
                    .join(".claude")
                    .join("projects")
                    .display()
                    .to_string(),
                temp.path()
                    .join(".claude")
                    .join("transcripts")
                    .display()
                    .to_string(),
                temp.path()
                    .join(".claude")
                    .join("sessions")
                    .display()
                    .to_string(),
            ]
        );
    }

    #[test]
    fn scan_sessions_prefers_projects_and_index_metadata() {
        let temp = tempdir().expect("tempdir");
        let home = temp.path();
        let project_root = home.join(".claude").join("projects").join("-tmp-project");
        fs::create_dir_all(&project_root).expect("project dir");
        let session_path = project_root.join("session-123.jsonl");
        let session_path_json = session_path.display().to_string().replace('\\', "\\\\");
        let sidechain_path_json = project_root
            .join("sidechain.jsonl")
            .display()
            .to_string()
            .replace('\\', "\\\\");
        fs::write(
            project_root.join("sessions-index.json"),
            r#"{
  "version": 1,
  "entries": [
    {
      "sessionId": "session-123",
      "fullPath": "__PATH__",
      "firstPrompt": "prompt from index",
      "projectPath": "/work/project",
      "created": "2026-05-01T00:00:00Z",
      "modified": "2026-05-02T00:00:00Z",
      "isSidechain": false
    },
    {
      "sessionId": "sidechain",
      "fullPath": "__SIDE__",
      "projectPath": "/work/project",
      "isSidechain": true
    }
  ]
}"#
            .replace("__PATH__", &session_path_json)
            .replace("__SIDE__", &sidechain_path_json),
        )
        .expect("index");
        fs::write(
            &session_path,
            concat!(
                "{\"type\":\"ai-title\",\"aiTitle\":\"Title from file\",\"sessionId\":\"session-123\"}\n",
                "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"prompt from file\"},\"cwd\":\"/work/project\",\"timestamp\":\"2026-05-01T01:00:00Z\",\"sessionId\":\"session-123\"}\n",
                "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":\"assistant summary\"},\"timestamp\":\"2026-05-02T01:00:00Z\",\"sessionId\":\"session-123\"}\n"
            ),
        )
        .expect("session");
        fs::write(
            project_root.join("sidechain.jsonl"),
            "{\"type\":\"user\",\"content\":\"skip\"}\n",
        )
        .expect("sidechain");
        let history_path = home.join(".claude").join("history.jsonl");
        fs::create_dir_all(history_path.parent().expect("history parent")).expect("history dir");
        fs::write(
            &history_path,
            "{\"display\":\"prompt from history\",\"project\":\"/work/project\",\"timestamp\":1770000000000,\"sessionId\":\"session-123\"}\n",
        )
        .expect("history");

        let store = Store::Local(LocalStore::new(home.to_path_buf()));
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
            path_overrides: &[],
        };

        let sessions = scan_sessions(&ctx);

        assert_eq!(
            sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["session-123"]
        );
        assert_eq!(sessions[0].project_dir.as_deref(), Some("/work/project"));
        assert_eq!(sessions[0].title.as_deref(), Some("Title from file"));
        assert_eq!(sessions[0].summary.as_deref(), Some("assistant summary"));
        assert_eq!(sessions[0].created_at, Some(1_777_593_600_000));
        assert_eq!(sessions[0].last_active_at, Some(1_777_680_000_000));
    }

    #[test]
    fn scan_sessions_includes_transcript_compat_root_and_history_enrichment() {
        let temp = tempdir().expect("tempdir");
        let home = temp.path();
        let transcript_root = home.join(".claude").join("transcripts");
        fs::create_dir_all(&transcript_root).expect("transcripts");
        let transcript = transcript_root.join("ses_abc.jsonl");
        fs::write(
            &transcript,
            concat!(
                "{\"type\":\"user\",\"timestamp\":\"2026-05-03T00:00:00Z\",\"content\":\"compat prompt\"}\n",
                "{\"type\":\"tool_use\",\"timestamp\":\"2026-05-03T00:00:01Z\",\"tool_name\":\"WebSearch\"}\n",
                "{\"type\":\"assistant\",\"timestamp\":\"2026-05-03T00:00:02Z\",\"content\":\"compat answer\"}\n",
                "{\"type\":\"ai-title\",\"aiTitle\":\"Compat Title\"}\n"
            ),
        )
        .expect("transcript");
        let history_path = home.join(".claude").join("history.jsonl");
        fs::create_dir_all(history_path.parent().expect("history parent")).expect("history dir");
        fs::write(
            &history_path,
            "{\"display\":\"history prompt\",\"project\":\"/tmp/project\",\"timestamp\":1770100000000,\"sessionId\":\"ses_abc\"}\n",
        )
        .expect("history");

        let store = Store::Local(LocalStore::new(home.to_path_buf()));
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
            path_overrides: &[],
        };

        let sessions = scan_sessions(&ctx);

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "ses_abc");
        assert_eq!(sessions[0].title.as_deref(), Some("Compat Title"));
        assert_eq!(sessions[0].project_dir.as_deref(), Some("/tmp/project"));
        assert_eq!(sessions[0].summary.as_deref(), Some("compat answer"));
    }

    #[test]
    fn load_messages_reads_transcript_tool_markers_without_large_payloads() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("transcript.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"user\",\"timestamp\":\"2026-05-03T00:00:00Z\",\"content\":\"compat prompt\"}\n",
                "{\"type\":\"tool_use\",\"timestamp\":\"2026-05-03T00:00:01Z\",\"tool_name\":\"WebSearch\",\"tool_input\":{\"query\":\"q\"}}\n",
                "{\"type\":\"tool_result\",\"timestamp\":\"2026-05-03T00:00:02Z\",\"tool_name\":\"WebSearch\",\"tool_output\":{\"huge\":\"payload\"}}\n",
                "{\"type\":\"assistant\",\"timestamp\":\"2026-05-03T00:00:03Z\",\"content\":\"compat answer\"}\n"
            ),
        )
        .expect("transcript");

        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let source = SessionSource::File {
            path: path.display().to_string(),
        };
        let messages = load_messages(&store, &source).expect("messages");

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[1].content, "[Tool: WebSearch]");
        assert_eq!(messages[2].content, "[Tool result: WebSearch]");
        assert_eq!(messages[3].content, "compat answer");
    }

    #[test]
    fn scan_sessions_skips_project_subagent_transcripts() {
        let temp = tempdir().expect("tempdir");
        let home = temp.path();
        let project_root = home.join(".claude").join("projects").join("-tmp-project");
        let subagents = project_root.join("session-123").join("subagents");
        fs::create_dir_all(&subagents).expect("subagents");
        fs::write(
            project_root.join("session-123.jsonl"),
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"real session\"},\"sessionId\":\"session-123\",\"cwd\":\"/tmp/project\",\"timestamp\":\"2026-05-01T00:00:00Z\"}\n",
        )
        .expect("session");
        fs::write(
            subagents.join("agent-123.jsonl"),
            "{\"type\":\"user\",\"content\":\"subagent session\"}\n",
        )
        .expect("subagent");

        let store = Store::Local(LocalStore::new(home.to_path_buf()));
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
            path_overrides: &[],
        };

        let sessions = scan_sessions(&ctx);

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "session-123");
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
        let session = parse_session(
            &store,
            "local",
            "Local",
            &path.display().to_string(),
            None,
            None,
        )
        .expect("session meta");
        let decision = cleanup::classify_session(&session, &messages);

        assert_eq!(messages[0].content, "[attachment:image]");
        assert!(!decision.candidate);
        assert_eq!(decision.reason, "contains tool or attachment markers");
    }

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
    fn default_claude_roots_include_compat_locations() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));

        assert_eq!(
            default_provider_roots(&store, ProviderId::Claude),
            vec![
                temp.path()
                    .join(".claude")
                    .join("projects")
                    .display()
                    .to_string(),
                temp.path()
                    .join(".claude")
                    .join("transcripts")
                    .display()
                    .to_string(),
                temp.path()
                    .join(".claude")
                    .join("sessions")
                    .display()
                    .to_string(),
            ]
        );
    }
}
