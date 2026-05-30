use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use color_eyre::eyre::{Context, Result, bail, eyre};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};
use crate::providers::codex::collect_files;
use crate::providers::{ScanContext, expect_file_source};
use crate::storage::Store;
use crate::utils::{extract_text, parse_timestamp_to_ms, path_basename, truncate_summary};

pub fn opencode_base_dir(store: &Store) -> String {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.is_empty()
        && matches!(store, Store::Local(_))
    {
        return PathBuf::from(xdg).join("opencode").display().to_string();
    }
    store.root_for(&[".local", "share", "opencode"])
}

pub fn opencode_storage_dir(store: &Store) -> String {
    store.join_path(&opencode_base_dir(store), "storage")
}

#[derive(Debug, Clone)]
struct OpenCodePaths {
    storage_dir: String,
    db_path: String,
}

pub fn scan_sessions(ctx: &ScanContext<'_>) -> Vec<SessionMeta> {
    let mut sessions = Vec::new();
    for root in ctx.provider_roots(ProviderId::OpenCode) {
        let paths = opencode_paths_from_root(ctx.store, &root);
        let sqlite_sessions = scan_sessions_sqlite(ctx, &paths.db_path);
        let json_sessions = scan_sessions_json(ctx, &paths.storage_dir);
        sessions.extend(merge_sqlite_precedence(sqlite_sessions, json_sessions));
    }
    sessions
}

pub fn load_messages(store: &Store, source: &SessionSource) -> Result<Vec<SessionMessage>> {
    match source {
        SessionSource::SQLite {
            db_path,
            session_id,
            ..
        } => {
            let temp = store.download_to_temp(db_path)?;
            load_messages_sqlite_path(temp.path(), session_id)
        }
        _ => load_messages_json(store, source),
    }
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
                    "OpenCode SQLite session ID mismatch: expected {}, found {}",
                    session_id,
                    source_session_id
                );
            }
            store.mutate_sqlite(db_path, |path| delete_sqlite_path(path, session_id))
        }
        _ => delete_json_session(store, source, session_id),
    }
}

fn opencode_paths_from_root(store: &Store, root: &str) -> OpenCodePaths {
    let normalized = root
        .trim_end_matches(['/', '\\'])
        .replace('\\', "/")
        .to_ascii_lowercase();
    if normalized.ends_with("/storage") {
        let base_dir = parent_path(root).unwrap_or_else(|| opencode_base_dir(store));
        return OpenCodePaths {
            storage_dir: root.to_string(),
            db_path: store.join_path(&base_dir, "opencode.db"),
        };
    }

    OpenCodePaths {
        storage_dir: store.join_path(root, "storage"),
        db_path: store.join_path(root, "opencode.db"),
    }
}

fn scan_sessions_json(ctx: &ScanContext<'_>, storage: &str) -> Vec<SessionMeta> {
    let session_dir = ctx.store.join_path(storage, "session");
    let mut files = Vec::new();
    collect_files(ctx.store, &session_dir, "json", &mut files);
    files
        .iter()
        .filter_map(|path| parse_json_session(ctx, storage, path))
        .collect()
}

fn scan_sessions_sqlite(ctx: &ScanContext<'_>, db_path: &str) -> Vec<SessionMeta> {
    if !ctx.store.exists(db_path) {
        return Vec::new();
    }
    let Ok(temp) = ctx.store.download_to_temp(db_path) else {
        return Vec::new();
    };
    let Ok(conn) = Connection::open_with_flags(
        temp.path(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, title, directory, time_created, time_updated FROM session ORDER BY time_updated DESC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        let session_id: String = row.get(0)?;
        let title: String = row.get(1)?;
        let directory: String = row.get(2)?;
        let created: i64 = row.get(3)?;
        let updated: i64 = row.get(4)?;
        Ok((session_id, title, directory, created, updated))
    }) else {
        return Vec::new();
    };

    rows.flatten()
        .map(|(session_id, title, directory, created, updated)| {
            let display_title = if title.is_empty() {
                path_basename(&directory)
            } else {
                Some(title)
            };
            SessionMeta {
                target_id: ctx.target_id.to_string(),
                target_name: ctx.target_name.to_string(),
                provider_id: ProviderId::OpenCode,
                session_id: session_id.clone(),
                title: display_title.clone(),
                summary: display_title,
                project_dir: if directory.is_empty() {
                    None
                } else {
                    Some(directory)
                },
                created_at: Some(created),
                last_active_at: Some(updated),
                source: SessionSource::SQLite {
                    db_path: db_path.to_string(),
                    session_id: session_id.clone(),
                    transcript_path: None,
                },
                resume_command: Some(format!("opencode session resume {session_id}")),
            }
        })
        .collect()
}

fn parse_json_session(ctx: &ScanContext<'_>, storage: &str, path: &str) -> Option<SessionMeta> {
    let data = ctx.store.read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&data).ok()?;
    let session_id = value.get("id").and_then(Value::as_str)?.to_string();
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let directory = value
        .get("directory")
        .and_then(Value::as_str)
        .map(str::to_string);
    let created_at = value
        .get("time")
        .and_then(|time| time.get("created"))
        .and_then(parse_timestamp_to_ms);
    let updated_at = value
        .get("time")
        .and_then(|time| time.get("updated"))
        .and_then(parse_timestamp_to_ms);
    let has_title = title.is_some();
    let display_title = title.or_else(|| directory.as_deref().and_then(path_basename));
    let message_dir = ctx
        .store
        .join_path(&ctx.store.join_path(storage, "message"), &session_id);
    let summary = if has_title {
        display_title.clone()
    } else {
        get_first_user_summary(ctx.store, storage, &session_id)
    };
    Some(SessionMeta {
        target_id: ctx.target_id.to_string(),
        target_name: ctx.target_name.to_string(),
        provider_id: ProviderId::OpenCode,
        session_id: session_id.clone(),
        title: display_title,
        summary,
        project_dir: directory,
        created_at,
        last_active_at: updated_at.or(created_at),
        source: SessionSource::Directory { path: message_dir },
        resume_command: Some(format!("opencode session resume {session_id}")),
    })
}

fn get_first_user_summary(store: &Store, storage: &str, session_id: &str) -> Option<String> {
    let msg_dir = store.join_path(&store.join_path(storage, "message"), session_id);
    let mut files = Vec::new();
    collect_files(store, &msg_dir, "json", &mut files);
    let mut user_msgs = Vec::new();
    for path in files {
        let data = store.read_to_string(&path).ok()?;
        let value: Value = serde_json::from_str(&data).ok()?;
        if value.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let msg_id = value.get("id").and_then(Value::as_str)?.to_string();
        let ts = value
            .get("time")
            .and_then(|time| time.get("created"))
            .and_then(parse_timestamp_to_ms)
            .unwrap_or(0);
        user_msgs.push((ts, msg_id));
    }
    user_msgs.sort_by_key(|(ts, _)| *ts);
    let (_, first_id) = user_msgs.first()?;
    let text = collect_parts_text(store, storage, first_id);
    if text.trim().is_empty() {
        None
    } else {
        Some(truncate_summary(&text, 160))
    }
}

fn load_messages_json(store: &Store, source: &SessionSource) -> Result<Vec<SessionMessage>> {
    let path = expect_file_source(source)?;
    let message_parent = parent_path(path).ok_or_else(|| eyre!("Cannot determine storage root"))?;
    let storage =
        parent_path(&message_parent).ok_or_else(|| eyre!("Cannot determine storage root"))?;
    let mut msg_files = Vec::new();
    collect_files(store, path, "json", &mut msg_files);
    let mut entries = Vec::new();
    for msg_path in msg_files {
        let data = match store.read_to_string(&msg_path) {
            Ok(data) => data,
            Err(_) => continue,
        };
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let Some(msg_id) = value.get("id").and_then(Value::as_str) else {
            continue;
        };
        let role = value
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let created_ts = value
            .get("time")
            .and_then(|time| time.get("created"))
            .and_then(parse_timestamp_to_ms)
            .unwrap_or(0);
        let text = collect_parts_text(store, &storage, msg_id);
        if !text.trim().is_empty() {
            entries.push((created_ts, role, text));
        }
    }
    entries.sort_by_key(|(ts, _, _)| *ts);
    Ok(entries
        .into_iter()
        .map(|(ts, role, content)| SessionMessage {
            role,
            content,
            ts: if ts > 0 { Some(ts) } else { None },
        })
        .collect())
}

pub(crate) fn load_messages_sqlite_path(
    db_path: &Path,
    session_id: &str,
) -> Result<Vec<SessionMessage>> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("Failed to open OpenCode database")?;
    let mut msg_stmt = conn.prepare(
        "SELECT id, time_created, data FROM message WHERE session_id = ?1 ORDER BY time_created ASC",
    )?;
    let msg_rows = msg_stmt.query_map([session_id], |row| {
        let id: String = row.get(0)?;
        let ts: i64 = row.get(1)?;
        let data: String = row.get(2)?;
        Ok((id, ts, data))
    })?;
    let mut part_stmt = conn.prepare(
        "SELECT message_id, data FROM part WHERE session_id = ?1 ORDER BY time_created ASC",
    )?;
    let part_rows = part_stmt.query_map([session_id], |row| {
        let message_id: String = row.get(0)?;
        let data: String = row.get(1)?;
        Ok((message_id, data))
    })?;
    let mut parts_map: HashMap<String, Vec<String>> = HashMap::new();
    for (message_id, data) in part_rows.flatten() {
        parts_map.entry(message_id).or_default().push(data);
    }
    let mut messages = Vec::new();
    for (msg_id, ts, data) in msg_rows.flatten() {
        let Ok(msg_value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let role = msg_value
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let mut texts = Vec::new();
        if let Some(parts) = parts_map.get(&msg_id) {
            for part_data in parts {
                let Ok(part_value) = serde_json::from_str::<Value>(part_data) else {
                    continue;
                };
                if let Some(text) = extract_part_text(&part_value) {
                    texts.push(text);
                }
            }
        }
        let content = texts.join("\n");
        if !content.trim().is_empty() {
            messages.push(SessionMessage {
                role,
                content,
                ts: Some(ts),
            });
        }
    }
    Ok(messages)
}

fn delete_json_session(store: &Store, source: &SessionSource, session_id: &str) -> Result<bool> {
    let path = expect_file_source(source)?;
    if !path_ends_with(path, session_id) {
        bail!("OpenCode session path does not match session ID: {path}");
    }
    let message_parent = parent_path(path).ok_or_else(|| eyre!("Cannot determine storage root"))?;
    let storage =
        parent_path(&message_parent).ok_or_else(|| eyre!("Cannot determine storage root"))?;
    let mut message_files = Vec::new();
    collect_files(store, path, "json", &mut message_files);
    let mut message_ids = Vec::new();
    for message_path in &message_files {
        let Ok(data) = store.read_to_string(message_path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if let Some(message_id) = value.get("id").and_then(Value::as_str) {
            message_ids.push(message_id.to_string());
        }
    }
    for message_id in message_ids {
        let part_dir = store.join_path(&store.join_path(&storage, "part"), &message_id);
        store.remove_dir_all(&part_dir)?;
    }
    let session_diff = store.join_path(
        &store.join_path(&storage, "session_diff"),
        &format!("{session_id}.json"),
    );
    store.remove_file(&session_diff)?;
    store.remove_dir_all(path)?;
    if let Some(session_file) = find_session_file(store, &storage, session_id) {
        store.remove_file(&session_file)?;
    }
    Ok(true)
}

fn delete_sqlite_path(db_path: &Path, session_id: &str) -> Result<bool> {
    let conn = Connection::open(db_path).context("Failed to open OpenCode database")?;
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM part WHERE session_id = ?1", [session_id])?;
    tx.execute("DELETE FROM message WHERE session_id = ?1", [session_id])?;
    let deleted = tx.execute("DELETE FROM session WHERE id = ?1", [session_id])?;
    tx.commit()?;
    Ok(deleted > 0)
}

fn collect_parts_text(store: &Store, storage: &str, message_id: &str) -> String {
    let part_dir = store.join_path(&store.join_path(storage, "part"), message_id);
    let mut parts = Vec::new();
    collect_files(store, &part_dir, "json", &mut parts);
    let mut texts = Vec::new();
    for path in parts {
        let Ok(data) = store.read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if let Some(text) = extract_part_text(&value) {
            texts.push(text);
        }
    }
    texts.join("\n")
}

fn extract_part_text(part_value: &Value) -> Option<String> {
    match part_value.get("type").and_then(Value::as_str) {
        Some("text") => part_value
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string),
        Some("tool") => {
            let tool = part_value
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Some(format!("[Tool: {tool}]"))
        }
        _ => {
            let text = extract_text(part_value);
            (!text.trim().is_empty()).then_some(text)
        }
    }
}

fn find_session_file(store: &Store, storage: &str, session_id: &str) -> Option<String> {
    let session_root = store.join_path(storage, "session");
    let mut files = Vec::new();
    collect_files(store, &session_root, "json", &mut files);
    let expected = format!("{session_id}.json");
    files
        .into_iter()
        .find(|path| path_ends_with(path, &expected))
}

fn merge_sqlite_precedence(
    sqlite_sessions: Vec<SessionMeta>,
    json_sessions: Vec<SessionMeta>,
) -> Vec<SessionMeta> {
    if sqlite_sessions.is_empty() {
        return json_sessions;
    }
    let sqlite_ids: HashSet<String> = sqlite_sessions
        .iter()
        .map(|session| session.session_id.clone())
        .collect();
    let mut merged = sqlite_sessions;
    for session in json_sessions {
        if !sqlite_ids.contains(&session.session_id) {
            merged.push(session);
        }
    }
    merged
}

fn parent_path(path: &str) -> Option<String> {
    path.rsplit_once(['/', '\\'])
        .map(|(parent, _)| parent.to_string())
}

fn path_ends_with(path: &str, suffix: &str) -> bool {
    path.rsplit(['/', '\\']).next() == Some(suffix)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rusqlite::Connection;
    use tempfile::tempdir;

    use super::*;
    use crate::storage::LocalStore;

    #[test]
    fn sqlite_delete_removes_session_messages_and_parts() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join("opencode.db");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            "
            CREATE TABLE session (id TEXT PRIMARY KEY, title TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER);
            CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (id TEXT PRIMARY KEY, session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
            ",
        )
        .expect("schema");
        conn.execute(
            "INSERT INTO session VALUES ('ses_1', 'Title', '/tmp/project', 1, 2)",
            [],
        )
        .expect("session");
        conn.execute(
            "INSERT INTO message VALUES ('msg_1', 'ses_1', 1, '{\"role\":\"user\"}')",
            [],
        )
        .expect("message");
        conn.execute(
            "INSERT INTO part VALUES ('prt_1', 'ses_1', 'msg_1', 1, '{\"type\":\"text\",\"text\":\"hi\"}')",
            [],
        )
        .expect("part");
        drop(conn);

        let deleted = delete_sqlite_path(&db_path, "ses_1").expect("delete");
        assert!(deleted);

        let conn = Connection::open(&db_path).expect("reopen");
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM session", [], |row| row.get(0))
            .expect("count");
        assert_eq!(remaining, 0);
    }

    #[test]
    fn scan_keeps_json_only_sessions_when_sqlite_exists() {
        let temp = tempdir().expect("tempdir");
        let base = temp.path().join(".local").join("share").join("opencode");
        let storage = base.join("storage");
        let session_dir = storage.join("session");
        fs::create_dir_all(&session_dir).expect("session dir");
        fs::write(
            session_dir.join("json-only.json"),
            r#"{"id":"json-only","title":"JSON only","directory":"/tmp/json","time":{"created":"2026-03-06T21:50:12Z","updated":"2026-03-06T21:50:13Z"}}"#,
        )
        .expect("write json session");
        let db_path = base.join("opencode.db");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            "
            CREATE TABLE session (id TEXT PRIMARY KEY, title TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER);
            INSERT INTO session VALUES ('sqlite-only', 'SQLite only', '/tmp/sqlite', 1, 2);
            ",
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
        assert!(sessions.iter().any(|session| {
            session.session_id == "sqlite-only"
                && matches!(session.source, SessionSource::SQLite { .. })
        }));
        assert!(sessions.iter().any(|session| {
            session.session_id == "json-only"
                && matches!(session.source, SessionSource::Directory { .. })
        }));
    }
}
