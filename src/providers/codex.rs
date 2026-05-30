#![allow(clippy::collapsible_if)]

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::LazyLock;

use color_eyre::eyre::{Context, Result, bail, eyre};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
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
    let mut sessions = Vec::new();
    for root in ctx.provider_roots(ProviderId::Codex) {
        let paths = codex_paths_from_root(ctx.store, &root);
        let mut sqlite_sessions = Vec::new();
        for db_path in paths.state_dbs {
            sqlite_sessions.extend(scan_sessions_sqlite(ctx, &db_path));
        }
        let sqlite_ids = sqlite_sessions
            .iter()
            .map(|session| session.session_id.clone())
            .collect::<HashSet<_>>();

        let mut files = Vec::new();
        for json_root in paths.json_roots {
            collect_files(ctx.store, &json_root, "jsonl", &mut files);
        }
        let json_sessions = files
            .iter()
            .filter(|path| {
                infer_session_id_from_filename(path)
                    .map(|session_id| !sqlite_ids.contains(&session_id))
                    .unwrap_or(true)
            })
            .filter_map(|path| parse_session(ctx, path));
        sessions.extend(merge_sqlite_precedence(sqlite_sessions, json_sessions));
    }
    sessions
}

pub fn load_messages(store: &Store, source: &SessionSource) -> Result<Vec<SessionMessage>> {
    match source {
        SessionSource::SQLite {
            db_path,
            session_id,
            transcript_path,
        } => {
            let mut transcript_error = None;
            if let Some(path) = transcript_path.as_deref() {
                match load_messages_jsonl_path(store, path) {
                    Ok(messages) if !messages.is_empty() => return Ok(messages),
                    Ok(_) => {
                        transcript_error = Some(format!("No displayable messages in {path}"));
                    }
                    Err(error) => {
                        transcript_error = Some(error.to_string());
                    }
                }
            }

            let temp = store.download_to_temp(db_path)?;
            let mut messages = load_messages_sqlite_path(temp.path(), session_id)?;
            if let Some(error) = transcript_error {
                messages.push(SessionMessage {
                    role: "note".to_string(),
                    content: format!("Full transcript rollout JSONL could not be loaded: {error}"),
                    ts: None,
                });
            }
            Ok(messages)
        }
        _ => load_messages_jsonl(store, source),
    }
}

pub(crate) fn load_messages_sqlite_path(
    db_path: &Path,
    session_id: &str,
) -> Result<Vec<SessionMessage>> {
    let conn = open_readonly_sqlite(db_path).context("Failed to open Codex state database")?;
    let columns = table_columns(&conn, "threads");
    let first_user_message_expr = column_or_empty(&columns, "first_user_message");
    let preview_expr = column_or_empty(&columns, "preview");
    let created_at_ms_expr = column_or_ms_fallback(&columns, "created_at_ms", "created_at");
    let query = format!(
        "SELECT title, {first_user_message_expr}, {preview_expr}, {created_at_ms_expr}, created_at
         FROM threads
         WHERE id = ?1"
    );
    let mut stmt = conn.prepare(&query)?;
    let mut rows = stmt.query([session_id])?;
    let Some(row) = rows.next()? else {
        return Ok(Vec::new());
    };

    let title: String = row.get(0)?;
    let first_user_message: String = row.get(1)?;
    let preview: String = row.get(2)?;
    let created_at_ms: Option<i64> = row.get(3)?;
    let created_at: i64 = row.get(4)?;
    let mut messages = Vec::new();
    let first_user_message = first_user_message.trim();
    if !first_user_message.is_empty() {
        messages.push(SessionMessage {
            role: "user".to_string(),
            content: first_user_message.to_string(),
            ts: created_at_ms.or(Some(created_at.saturating_mul(1000))),
        });
    }

    let preview = preview.trim();
    if !preview.is_empty() && preview != first_user_message && preview != title.trim() {
        messages.push(SessionMessage {
            role: "summary".to_string(),
            content: preview.to_string(),
            ts: None,
        });
    }

    if messages.is_empty() && !title.trim().is_empty() {
        messages.push(SessionMessage {
            role: "summary".to_string(),
            content: title.trim().to_string(),
            ts: created_at_ms.or(Some(created_at.saturating_mul(1000))),
        });
    }

    if !messages.is_empty() {
        messages.push(SessionMessage {
            role: "note".to_string(),
            content: "Only Codex SQLite metadata is available for this session.".to_string(),
            ts: None,
        });
    }

    Ok(messages)
}

fn load_messages_jsonl(store: &Store, source: &SessionSource) -> Result<Vec<SessionMessage>> {
    let path = expect_file_source(source)?;
    load_messages_jsonl_path(store, path)
}

fn load_messages_jsonl_path(store: &Store, path: &str) -> Result<Vec<SessionMessage>> {
    store.with_transcript_path(path, parse_messages_jsonl_path)
}

fn parse_messages_jsonl_path(path: &Path) -> Result<Vec<SessionMessage>> {
    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut messages = Vec::new();

    for line in reader.lines() {
        let line = line.with_context(|| format!("Failed to read {}", path.display()))?;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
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
            "function_call" | "custom_tool_call" => (
                "assistant".to_string(),
                format!("[Tool: {}]", tool_call_name(payload)),
            ),
            "function_call_output" => (
                "tool".to_string(),
                payload.get("output").map(extract_text).unwrap_or_default(),
            ),
            "custom_tool_call_output" => (
                "tool".to_string(),
                payload
                    .get("output")
                    .or_else(|| payload.get("content"))
                    .map(extract_text)
                    .unwrap_or_default(),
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

fn tool_call_name(payload: &Value) -> String {
    payload
        .get("name")
        .or_else(|| payload.get("tool_name"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string()
}

pub fn delete_session(store: &Store, source: &SessionSource, session_id: &str) -> Result<bool> {
    match source {
        SessionSource::SQLite {
            db_path,
            session_id: source_session_id,
            ..
        } => {
            if source_session_id != session_id {
                bail!(
                    "Codex SQLite session ID mismatch: expected {}, found {}",
                    session_id,
                    source_session_id
                );
            }
            store.mutate_sqlite(db_path, |path| delete_sqlite_path(path, session_id))
        }
        _ => delete_jsonl_session(store, source, session_id),
    }
}

fn delete_jsonl_session(store: &Store, source: &SessionSource, session_id: &str) -> Result<bool> {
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

#[derive(Debug)]
struct CodexPaths {
    json_roots: Vec<String>,
    state_dbs: Vec<String>,
}

fn codex_paths_from_root(store: &Store, root: &str) -> CodexPaths {
    let normalized = root
        .trim_end_matches(['/', '\\'])
        .replace('\\', "/")
        .to_ascii_lowercase();
    if normalized.ends_with("/sessions") || normalized.ends_with("/archived_sessions") {
        return CodexPaths {
            json_roots: vec![root.to_string()],
            state_dbs: Vec::new(),
        };
    }
    if normalized.ends_with(".sqlite") {
        return CodexPaths {
            json_roots: Vec::new(),
            state_dbs: vec![root.to_string()],
        };
    }

    let json_roots = if normalized.ends_with("/.codex") || normalized == ".codex" {
        vec![
            store.join_path(root, "sessions"),
            store.join_path(root, "archived_sessions"),
        ]
    } else {
        vec![
            root.to_string(),
            store.join_path(root, "sessions"),
            store.join_path(root, "archived_sessions"),
        ]
    };

    CodexPaths {
        json_roots,
        state_dbs: find_state_databases(store, root),
    }
}

fn merge_sqlite_precedence(
    sqlite_sessions: Vec<SessionMeta>,
    json_sessions: impl IntoIterator<Item = SessionMeta>,
) -> Vec<SessionMeta> {
    let mut merged = sqlite_sessions;
    let sqlite_ids = merged
        .iter()
        .map(|session| session.session_id.clone())
        .collect::<HashSet<_>>();
    for session in json_sessions {
        if !sqlite_ids.contains(&session.session_id) {
            merged.push(session);
        }
    }
    merged
}

fn find_state_databases(store: &Store, root: &str) -> Vec<String> {
    let Ok(names) = store.list_dir(root) else {
        return Vec::new();
    };
    names
        .into_iter()
        .filter(|name| name.starts_with("state_") && name.ends_with(".sqlite"))
        .map(|name| store.join_path(root, &name))
        .collect()
}

fn scan_sessions_sqlite(ctx: &ScanContext<'_>, db_path: &str) -> Vec<SessionMeta> {
    if !ctx.store.exists(db_path) {
        return Vec::new();
    }
    let Ok(temp) = ctx.store.download_to_temp(db_path) else {
        return Vec::new();
    };
    let Ok(conn) = open_readonly_sqlite(temp.path()) else {
        return Vec::new();
    };
    let columns = table_columns(&conn, "threads");
    let rollout_path_expr = column_or_empty(&columns, "rollout_path");
    let first_user_message_expr = column_or_empty(&columns, "first_user_message");
    let preview_expr = column_or_empty(&columns, "preview");
    let created_at_ms_expr = column_or_ms_fallback(&columns, "created_at_ms", "created_at");
    let updated_at_ms_expr = column_or_ms_fallback(&columns, "updated_at_ms", "updated_at");
    let order_expr = if columns.iter().any(|column| column == "updated_at_ms") {
        "COALESCE(updated_at_ms, updated_at * 1000)"
    } else {
        "updated_at * 1000"
    };
    let query = format!(
        "SELECT id, {rollout_path_expr}, created_at, updated_at, cwd, title, {first_user_message_expr}, {preview_expr},
                {created_at_ms_expr}, {updated_at_ms_expr}
         FROM threads
         ORDER BY {order_expr} DESC"
    );
    let Ok(mut stmt) = conn.prepare(&query) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        let session_id: String = row.get(0)?;
        let rollout_path: String = row.get(1)?;
        let created_at: i64 = row.get(2)?;
        let updated_at: i64 = row.get(3)?;
        let cwd: String = row.get(4)?;
        let title: String = row.get(5)?;
        let first_user_message: String = row.get(6)?;
        let preview: String = row.get(7)?;
        let created_at_ms: Option<i64> = row.get(8)?;
        let updated_at_ms: Option<i64> = row.get(9)?;
        Ok((
            session_id,
            rollout_path,
            created_at,
            updated_at,
            cwd,
            title,
            first_user_message,
            preview,
            created_at_ms,
            updated_at_ms,
        ))
    }) else {
        return Vec::new();
    };

    rows.flatten()
        .map(
            |(
                session_id,
                rollout_path,
                created_at,
                updated_at,
                cwd,
                title,
                first_user_message,
                preview,
                created_at_ms,
                updated_at_ms,
            )| {
                let title = first_non_empty(&[&title, &first_user_message, &preview])
                    .map(|text| truncate_summary(text, TITLE_MAX_CHARS))
                    .or_else(|| path_basename(&cwd));
                let summary = first_non_empty(&[&first_user_message, &preview])
                    .map(|text| truncate_summary(text, 160));
                SessionMeta {
                    target_id: ctx.target_id.to_string(),
                    target_name: ctx.target_name.to_string(),
                    provider_id: ProviderId::Codex,
                    session_id: session_id.clone(),
                    title,
                    summary,
                    project_dir: (!cwd.trim().is_empty()).then_some(cwd),
                    created_at: created_at_ms.or(Some(created_at.saturating_mul(1000))),
                    last_active_at: updated_at_ms.or(Some(updated_at.saturating_mul(1000))),
                    source: SessionSource::SQLite {
                        db_path: db_path.to_string(),
                        session_id: session_id.clone(),
                        transcript_path: resolve_rollout_path(ctx.store, db_path, &rollout_path),
                    },
                    resume_command: Some(format!("codex resume {session_id}")),
                }
            },
        )
        .collect()
}

fn first_non_empty<'a>(values: &[&'a str]) -> Option<&'a str> {
    values
        .iter()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
}

fn resolve_rollout_path(store: &Store, db_path: &str, rollout_path: &str) -> Option<String> {
    let rollout_path = rollout_path.trim();
    if rollout_path.is_empty() {
        return None;
    }
    if is_absolute_or_home_path(rollout_path) {
        return Some(rollout_path.to_string());
    }

    let db_dir = parent_path(db_path)?;
    if rollout_path.contains('/') || rollout_path.contains('\\') {
        return Some(store.join_path(&db_dir, rollout_path));
    }
    Some(store.join_path(&store.join_path(&db_dir, "sessions"), rollout_path))
}

fn is_absolute_or_home_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with('~')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/'))
}

fn parent_path(path: &str) -> Option<String> {
    let path = path.trim_end_matches(['/', '\\']);
    let index = path.rfind(['/', '\\'])?;
    (index > 0).then(|| path[..index].to_string())
}

fn delete_sqlite_path(db_path: &Path, session_id: &str) -> Result<bool> {
    let conn = Connection::open(db_path).context("Failed to open Codex state database")?;
    let tx = conn.unchecked_transaction()?;
    let _ = tx.execute(
        "DELETE FROM stage1_outputs WHERE thread_id = ?1",
        [session_id],
    );
    let _ = tx.execute(
        "DELETE FROM thread_dynamic_tools WHERE thread_id = ?1",
        [session_id],
    );
    let _ = tx.execute(
        "DELETE FROM thread_spawn_edges WHERE parent_thread_id = ?1 OR child_thread_id = ?1",
        [session_id],
    );
    let deleted = tx.execute("DELETE FROM threads WHERE id = ?1", [session_id])?;
    tx.commit()?;
    Ok(deleted > 0)
}

fn open_readonly_sqlite(db_path: &Path) -> Result<Connection> {
    Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(Into::into)
}

fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let query = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&query) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        let name: String = row.get(1)?;
        Ok(name)
    }) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn column_or_empty(columns: &[String], column: &str) -> String {
    if columns.iter().any(|value| value == column) {
        column.to_string()
    } else {
        "''".to_string()
    }
}

fn column_or_ms_fallback(
    columns: &[String],
    column: &str,
    fallback_seconds_column: &str,
) -> String {
    if columns.iter().any(|value| value == column) {
        format!("COALESCE({column}, {fallback_seconds_column} * 1000)")
    } else {
        format!("{fallback_seconds_column} * 1000")
    }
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
    if let Ok(Some(found)) = store.find_files_with_extension(root, ext) {
        files.extend(found);
        return;
    }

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
            path_overrides: &[],
        };
        let ids = scan_sessions(&ctx)
            .into_iter()
            .map(|session| session.session_id)
            .collect::<Vec<_>>();

        assert!(ids.contains(&"active-id".to_string()));
        assert!(ids.contains(&"archived-id".to_string()));
        assert!(!ids.contains(&"subagent-id".to_string()));
    }

    #[test]
    fn scan_reads_codex_state_sqlite_threads() {
        let temp = tempdir().expect("tempdir");
        let codex = temp.path().join(".codex");
        fs::create_dir_all(&codex).expect("codex dir");
        let db_path = codex.join("state_5.sqlite");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                source TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                title TEXT NOT NULL,
                sandbox_policy TEXT NOT NULL,
                approval_mode TEXT NOT NULL,
                tokens_used INTEGER NOT NULL DEFAULT 0,
                has_user_event INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0,
                archived_at INTEGER,
                first_user_message TEXT NOT NULL DEFAULT '',
                created_at_ms INTEGER,
                updated_at_ms INTEGER,
                preview TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO threads (
                id, rollout_path, created_at, updated_at, source, model_provider, cwd, title,
                sandbox_policy, approval_mode, first_user_message, created_at_ms, updated_at_ms,
                preview
            )
            VALUES (
                'thread-1', 'missing.jsonl', 10, 20, 'cli', 'openai', '/work/project',
                'SQLite title', 'danger-full-access', 'never', 'Hello from sqlite', 10000,
                20000, 'Preview text'
            );
            "#,
        )
        .expect("schema");
        drop(conn);

        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
            path_overrides: &[],
        };
        let sessions = scan_sessions(&ctx);

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "thread-1");
        assert_eq!(sessions[0].title.as_deref(), Some("SQLite title"));
        assert_eq!(sessions[0].summary.as_deref(), Some("Hello from sqlite"));
        assert_eq!(sessions[0].last_active_at, Some(20000));
        match &sessions[0].source {
            SessionSource::SQLite {
                transcript_path, ..
            } => {
                assert!(transcript_path.as_deref().is_some_and(|path| {
                    path.replace('\\', "/")
                        .ends_with(".codex/sessions/missing.jsonl")
                }));
            }
            source => panic!("expected sqlite source, got {source:?}"),
        }
    }

    #[test]
    fn scan_reads_codex_state_sqlite_without_preview_column() {
        let temp = tempdir().expect("tempdir");
        let codex = temp.path().join(".codex");
        fs::create_dir_all(&codex).expect("codex dir");
        let db_path = codex.join("state_5.sqlite");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                source TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                title TEXT NOT NULL,
                sandbox_policy TEXT NOT NULL,
                approval_mode TEXT NOT NULL,
                first_user_message TEXT NOT NULL DEFAULT '',
                created_at_ms INTEGER,
                updated_at_ms INTEGER
            );
            INSERT INTO threads VALUES (
                'thread-1', 'missing.jsonl', 10, 20, 'cli', 'openai', '/work/project',
                'SQLite title', 'danger-full-access', 'never', 'Hello from old sqlite', 10000,
                20000
            );
            "#,
        )
        .expect("schema");
        drop(conn);

        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
            path_overrides: &[],
        };
        let sessions = scan_sessions(&ctx);

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "thread-1");
        assert_eq!(
            sessions[0].summary.as_deref(),
            Some("Hello from old sqlite")
        );
    }

    #[test]
    fn scan_uses_sqlite_rollout_path_when_state_sqlite_exists() {
        let temp = tempdir().expect("tempdir");
        let codex = temp.path().join(".codex");
        let sessions_dir = codex.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir");
        fs::write(
            sessions_dir.join("thread-1.jsonl"),
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"thread-1\",\"cwd\":\"/tmp/json\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"JSON transcript\"}}\n"
            ),
        )
        .expect("write jsonl");
        let db_path = codex.join("state_5.sqlite");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                source TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                title TEXT NOT NULL,
                sandbox_policy TEXT NOT NULL,
                approval_mode TEXT NOT NULL,
                first_user_message TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO threads VALUES (
                'thread-1', 'thread-1.jsonl', 10, 20, 'cli', 'openai', '/tmp/sqlite',
                'SQLite duplicate', 'danger-full-access', 'never', 'SQLite duplicate prompt', ''
            );
            INSERT INTO threads VALUES (
                'sqlite-only', 'missing.jsonl', 11, 21, 'cli', 'openai', '/tmp/sqlite',
                'SQLite only', 'danger-full-access', 'never', 'SQLite only prompt', ''
            );
            "#,
        )
        .expect("schema");
        drop(conn);

        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
            path_overrides: &[],
        };
        let sessions = scan_sessions(&ctx);

        assert_eq!(sessions.len(), 2);
        let duplicate = sessions
            .iter()
            .find(|session| session.session_id == "thread-1")
            .expect("duplicate session");
        assert_eq!(
            duplicate.summary.as_deref(),
            Some("SQLite duplicate prompt")
        );
        match &duplicate.source {
            SessionSource::SQLite {
                transcript_path, ..
            } => {
                assert!(transcript_path.as_deref().is_some_and(|path| {
                    path.replace('\\', "/")
                        .ends_with(".codex/sessions/thread-1.jsonl")
                }));
            }
            source => panic!("expected sqlite source, got {source:?}"),
        }
        assert!(sessions.iter().any(|session| {
            session.session_id == "sqlite-only"
                && matches!(session.source, SessionSource::SQLite { .. })
        }));
    }

    #[test]
    fn sqlite_source_loads_full_rollout_transcript_when_available() {
        let temp = tempdir().expect("tempdir");
        let codex = temp.path().join(".codex");
        let sessions_dir = codex.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir");
        fs::write(
            sessions_dir.join("thread-1.jsonl"),
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"thread-1\",\"cwd\":\"/tmp/json\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"JSON transcript\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:14Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"JSON answer\"}}\n"
            ),
        )
        .expect("write jsonl");
        let db_path = codex.join("state_5.sqlite");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                source TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                title TEXT NOT NULL,
                sandbox_policy TEXT NOT NULL,
                approval_mode TEXT NOT NULL,
                first_user_message TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO threads VALUES (
                'thread-1', 'thread-1.jsonl', 10, 20, 'cli', 'openai', '/tmp/sqlite',
                'SQLite title', 'danger-full-access', 'never', 'SQLite prompt', ''
            );
            "#,
        )
        .expect("schema");
        drop(conn);

        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
            path_overrides: &[],
        };
        let session = scan_sessions(&ctx)
            .into_iter()
            .find(|session| session.session_id == "thread-1")
            .expect("session");

        let messages = load_messages(&store, &session.source).expect("messages");

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "JSON transcript");
        assert_eq!(messages[1].content, "JSON answer");
    }

    #[test]
    fn sqlite_source_falls_back_to_metadata_when_rollout_is_missing() {
        let temp = tempdir().expect("tempdir");
        let codex = temp.path().join(".codex");
        fs::create_dir_all(&codex).expect("codex dir");
        let db_path = codex.join("state_5.sqlite");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                source TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                title TEXT NOT NULL,
                sandbox_policy TEXT NOT NULL,
                approval_mode TEXT NOT NULL,
                first_user_message TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO threads VALUES (
                'thread-1', 'missing.jsonl', 10, 20, 'cli', 'openai', '/tmp/sqlite',
                'SQLite title', 'danger-full-access', 'never', 'SQLite prompt', ''
            );
            "#,
        )
        .expect("schema");
        drop(conn);

        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
            path_overrides: &[],
        };
        let session = scan_sessions(&ctx)
            .into_iter()
            .find(|session| session.session_id == "thread-1")
            .expect("session");

        let messages = load_messages(&store, &session.source).expect("messages");

        assert_eq!(messages[0].content, "SQLite prompt");
        assert!(messages.iter().any(|message| {
            message.role == "note" && message.content.contains("could not be loaded")
        }));
    }

    #[test]
    fn jsonl_loader_includes_custom_tool_calls() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("thread.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call\",\"name\":\"apply_patch\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:14Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call_output\",\"output\":\"ok\"}}\n"
            ),
        )
        .expect("write jsonl");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));

        let messages =
            load_messages_jsonl_path(&store, path.to_str().expect("utf-8 path")).expect("messages");

        assert_eq!(messages[0].content, "[Tool: apply_patch]");
        assert_eq!(messages[1].role, "tool");
        assert_eq!(messages[1].content, "ok");
    }

    #[test]
    fn codex_sqlite_message_loader_exposes_metadata_without_full_transcript() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join("state_5.sqlite");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                first_user_message TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL,
                created_at_ms INTEGER
            );
            INSERT INTO threads VALUES (
                'thread-1', 'Title', 'Hello from sqlite', 'Preview text', 10, 10000
            );
            "#,
        )
        .expect("schema");
        drop(conn);

        let messages = load_messages_sqlite_path(&db_path, "thread-1").expect("messages");

        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "Hello from sqlite");
        assert_eq!(messages[1].role, "summary");
        assert_eq!(messages[1].content, "Preview text");
        assert_eq!(messages[2].role, "note");
    }

    #[test]
    fn codex_sqlite_message_loader_handles_missing_preview_column() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join("state_5.sqlite");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                first_user_message TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL,
                created_at_ms INTEGER
            );
            INSERT INTO threads VALUES (
                'thread-1', 'Title', 'Hello from old sqlite', 10, 10000
            );
            "#,
        )
        .expect("schema");
        drop(conn);

        let messages = load_messages_sqlite_path(&db_path, "thread-1").expect("messages");

        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "Hello from old sqlite");
        assert_eq!(messages[1].role, "note");
    }

    #[test]
    fn scan_uses_path_overrides_instead_of_default_roots() {
        let temp = tempdir().expect("tempdir");
        let home = temp.path();
        let default_root = home.join(".codex").join("sessions");
        let override_root = home.join("custom-codex");
        fs::create_dir_all(&default_root).expect("default root");
        fs::create_dir_all(&override_root).expect("override root");
        fs::write(
            default_root.join("default.jsonl"),
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"default-id\",\"cwd\":\"/tmp/default\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Default session\"}}\n"
            ),
        )
        .expect("write default");
        fs::write(
            override_root.join("override.jsonl"),
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"override-id\",\"cwd\":\"/tmp/custom\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Override session\"}}\n"
            ),
        )
        .expect("write override");

        let store = Store::Local(LocalStore::new(home.to_path_buf()));
        let override_path = override_root.display().to_string();
        let path_overrides = vec![(ProviderId::Codex, override_path)];
        let ctx = ScanContext {
            store: &store,
            target_id: "local",
            target_name: "Local",
            path_overrides: &path_overrides,
        };
        let ids = scan_sessions(&ctx)
            .into_iter()
            .map(|session| session.session_id)
            .collect::<Vec<_>>();

        assert_eq!(ids, vec!["override-id".to_string()]);
    }
}
