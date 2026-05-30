use std::collections::HashSet;
use std::path::Path;

use color_eyre::eyre::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};
use crate::providers::codex::collect_files;
use crate::providers::{ScanContext, expect_file_source};
use crate::storage::Store;
use crate::utils::{TITLE_MAX_CHARS, extract_text, parse_timestamp_to_ms, truncate_summary};

pub fn scan_sessions(ctx: &ScanContext<'_>) -> Vec<SessionMeta> {
    let mut sessions = Vec::new();
    for root in ctx.provider_roots(ProviderId::Hermes) {
        let paths = hermes_paths_from_root(ctx.store, &root);
        let sqlite_sessions = scan_sessions_sqlite(ctx, &paths.db_path);
        let json_sessions = scan_sessions_jsonl(ctx, &paths.sessions_dir);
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
        _ => load_messages_jsonl(store, source),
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
                    "Hermes SQLite session ID mismatch: expected {}, found {}",
                    session_id,
                    source_session_id
                );
            }
            store.mutate_sqlite(db_path, |path| delete_sqlite_path(path, session_id))
        }
        _ => {
            let path = expect_file_source(source)?;
            store.remove_file(path)?;
            Ok(true)
        }
    }
}

#[derive(Debug, Clone)]
struct HermesPaths {
    sessions_dir: String,
    db_path: String,
}

fn hermes_paths_from_root(store: &Store, root: &str) -> HermesPaths {
    let normalized = root
        .trim_end_matches(['/', '\\'])
        .replace('\\', "/")
        .to_ascii_lowercase();
    if normalized.ends_with("/sessions") {
        let base_dir = parent_path(root).unwrap_or_else(|| store.root_for(&[".hermes"]));
        return HermesPaths {
            sessions_dir: root.to_string(),
            db_path: store.join_path(&base_dir, "state.db"),
        };
    }

    HermesPaths {
        sessions_dir: store.join_path(root, "sessions"),
        db_path: store.join_path(root, "state.db"),
    }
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
    let has_sessions = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='sessions'",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false);
    if !has_sessions {
        return Vec::new();
    }
    let columns = table_columns(&conn, "sessions");
    let Ok(mut stmt) = conn.prepare("SELECT * FROM sessions ORDER BY rowid DESC LIMIT 500") else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| Ok(row_to_json(row, &columns))) else {
        return Vec::new();
    };
    rows.flatten()
        .filter_map(|row| sqlite_row_to_session_meta(ctx, db_path, &row))
        .collect()
}

fn sqlite_row_to_session_meta(
    ctx: &ScanContext<'_>,
    db_path: &str,
    row: &Value,
) -> Option<SessionMeta> {
    let obj = row.as_object()?;
    let session_id = obj.get("id").and_then(Value::as_str)?.to_string();
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(|text| truncate_summary(text, TITLE_MAX_CHARS));
    let cwd = obj
        .get("cwd")
        .or_else(|| obj.get("directory"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let started_at = obj
        .get("started_at")
        .or_else(|| obj.get("created_at"))
        .and_then(parse_timestamp_to_ms);
    let ended_at = obj
        .get("ended_at")
        .or_else(|| obj.get("updated_at"))
        .and_then(parse_timestamp_to_ms);
    Some(SessionMeta {
        target_id: ctx.target_id.to_string(),
        target_name: ctx.target_name.to_string(),
        provider_id: ProviderId::Hermes,
        session_id: session_id.clone(),
        title,
        summary: None,
        project_dir: cwd,
        created_at: started_at,
        last_active_at: ended_at.or(started_at),
        source: SessionSource::SQLite {
            db_path: db_path.to_string(),
            session_id,
            transcript_path: None,
        },
        resume_command: None,
    })
}

fn scan_sessions_jsonl(ctx: &ScanContext<'_>, sessions_dir: &str) -> Vec<SessionMeta> {
    let mut files = Vec::new();
    collect_files(ctx.store, sessions_dir, "jsonl", &mut files);
    collect_files(ctx.store, sessions_dir, "json", &mut files);
    files
        .iter()
        .filter_map(|path| parse_jsonl_session(ctx.store, ctx.target_id, ctx.target_name, path))
        .collect()
}

fn parse_jsonl_session(
    store: &Store,
    target_id: &str,
    target_name: &str,
    path: &str,
) -> Option<SessionMeta> {
    let data = store.read_to_string(path).ok()?;
    let lines: Vec<&str> = data.lines().collect();
    let head = lines.iter().take(30).copied().collect::<Vec<_>>();
    let skip = lines.len().saturating_sub(10);
    let tail = lines.iter().skip(skip).copied().collect::<Vec<_>>();
    let mut first_user_msg = None;
    let mut first_ts = None;
    let mut last_ts = None;
    let mut session_id = None;
    let mut title = None;
    let mut cwd = None;
    for line in head {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let ts = value
            .get("timestamp")
            .or_else(|| value.get("ts"))
            .and_then(parse_timestamp_to_ms);
        if first_ts.is_none() {
            first_ts = ts;
        }
        last_ts = ts.or(last_ts);
        let line_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        if line_type == "session" || line_type == "init" {
            if session_id.is_none() {
                session_id = value
                    .get("id")
                    .or_else(|| value.get("sessionId"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if title.is_none() {
                title = value
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string);
            }
            if cwd.is_none() {
                cwd = value
                    .get("cwd")
                    .or_else(|| value.get("directory"))
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string);
            }
        }
        if first_user_msg.is_none() {
            let role = value
                .get("role")
                .or_else(|| value.get("message").and_then(|msg| msg.get("role")))
                .and_then(Value::as_str);
            if role == Some("user") {
                let content = value
                    .get("content")
                    .or_else(|| value.get("message").and_then(|msg| msg.get("content")));
                if let Some(content) = content {
                    let text = extract_text(content);
                    if !text.trim().is_empty() {
                        first_user_msg = Some(truncate_summary(&text, TITLE_MAX_CHARS));
                    }
                }
            }
        }
    }
    for line in tail.iter().rev() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(ts) = value
            .get("timestamp")
            .or_else(|| value.get("ts"))
            .and_then(parse_timestamp_to_ms)
        {
            last_ts = Some(ts);
            break;
        }
    }
    let session_id = session_id.unwrap_or_else(|| {
        path.rsplit(['/', '\\'])
            .next()
            .and_then(|name| name.rsplit_once('.').map(|(stem, _)| stem).or(Some(name)))
            .unwrap_or("unknown")
            .to_string()
    });
    Some(SessionMeta {
        target_id: target_id.to_string(),
        target_name: target_name.to_string(),
        provider_id: ProviderId::Hermes,
        session_id,
        title: title.or_else(|| first_user_msg.clone()),
        summary: first_user_msg,
        project_dir: cwd,
        created_at: first_ts,
        last_active_at: last_ts.or(first_ts),
        source: SessionSource::File {
            path: path.to_string(),
        },
        resume_command: None,
    })
}

fn load_messages_jsonl(store: &Store, source: &SessionSource) -> Result<Vec<SessionMessage>> {
    let path = expect_file_source(source)?;
    let data = store.read_to_string(path)?;
    let mut messages = Vec::new();
    for line in data.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let (role_val, content_val, ts_val) =
            if value.get("type").and_then(Value::as_str) == Some("message") {
                let Some(msg) = value.get("message") else {
                    continue;
                };
                (
                    msg.get("role"),
                    msg.get("content"),
                    value.get("timestamp").or_else(|| msg.get("ts")),
                )
            } else {
                (
                    value.get("role"),
                    value.get("content"),
                    value.get("timestamp").or_else(|| value.get("ts")),
                )
            };
        let Some(role) = role_val.and_then(Value::as_str) else {
            continue;
        };
        let content = content_val.map(extract_text).unwrap_or_default();
        if content.trim().is_empty() {
            continue;
        }
        let ts = ts_val.and_then(parse_timestamp_to_ms);
        messages.push(SessionMessage {
            role: role.to_string(),
            content,
            ts,
        });
    }
    Ok(messages)
}

pub(crate) fn load_messages_sqlite_path(
    db_path: &Path,
    session_id: &str,
) -> Result<Vec<SessionMessage>> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("Failed to open Hermes database")?;
    let mut stmt = conn.prepare(
        "SELECT role, content, created_at FROM messages WHERE session_id = ?1 ORDER BY created_at ASC",
    )?;
    let rows = stmt.query_map([session_id], |row| {
        let role: String = row.get(0)?;
        let content: String = row.get(1)?;
        let ts: Option<i64> = row.get(2).ok();
        Ok((role, content, ts))
    })?;
    let mut messages = Vec::new();
    for (role, content, ts) in rows.flatten() {
        if content.trim().is_empty() {
            continue;
        }
        let ts = ts.and_then(|value| parse_timestamp_to_ms(&Value::Number(value.into())));
        messages.push(SessionMessage { role, content, ts });
    }
    Ok(messages)
}

fn delete_sqlite_path(db_path: &Path, session_id: &str) -> Result<bool> {
    let conn = Connection::open(db_path).context("Failed to open Hermes database")?;
    let tx = conn.unchecked_transaction()?;
    let _ = tx.execute("DELETE FROM messages WHERE session_id = ?1", [session_id]);
    let deleted = tx.execute("DELETE FROM sessions WHERE id = ?1", [session_id])?;
    tx.commit()?;
    Ok(deleted > 0)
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

fn row_to_json(row: &rusqlite::Row<'_>, columns: &[String]) -> Value {
    let mut map = serde_json::Map::new();
    for (i, column) in columns.iter().enumerate() {
        if let Ok(value) = row.get::<_, String>(i) {
            map.insert(column.clone(), Value::String(value));
        } else if let Ok(value) = row.get::<_, i64>(i) {
            map.insert(column.clone(), Value::Number(value.into()));
        } else if let Ok(value) = row.get::<_, f64>(i) {
            if let Some(number) = serde_json::Number::from_f64(value) {
                map.insert(column.clone(), Value::Number(number));
            }
        } else {
            map.insert(column.clone(), Value::Null);
        }
    }
    Value::Object(map)
}

fn parent_path(path: &str) -> Option<String> {
    path.rsplit_once(['/', '\\'])
        .map(|(parent, _)| parent.to_string())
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

#[cfg(test)]
mod tests {
    use std::fs;

    use rusqlite::Connection;
    use tempfile::tempdir;

    use super::*;
    use crate::storage::LocalStore;

    #[test]
    fn sqlite_delete_removes_session_and_messages() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join("state.db");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            "
            CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT);
            CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, created_at INTEGER);
            INSERT INTO sessions VALUES ('s1', 'Title');
            INSERT INTO messages VALUES ('m1', 's1', 'user', 'hi', 1);
            ",
        )
        .expect("schema");
        drop(conn);

        let deleted = delete_sqlite_path(&db_path, "s1").expect("delete");
        assert!(deleted);

        let conn = Connection::open(&db_path).expect("reopen");
        let sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .expect("count sessions");
        let messages: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .expect("count messages");
        assert_eq!(sessions, 0);
        assert_eq!(messages, 0);
    }

    #[test]
    fn scan_keeps_json_only_sessions_when_sqlite_exists() {
        let temp = tempdir().expect("tempdir");
        let hermes = temp.path().join(".hermes");
        let sessions_dir = hermes.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir");
        fs::write(
            sessions_dir.join("json-only.jsonl"),
            concat!(
                "{\"type\":\"session\",\"id\":\"json-only\",\"title\":\"JSON only\",\"cwd\":\"/tmp/json\",\"timestamp\":\"2026-03-06T21:50:12Z\"}\n",
                "{\"role\":\"user\",\"content\":\"JSON only prompt\",\"timestamp\":\"2026-03-06T21:50:13Z\"}\n"
            ),
        )
        .expect("write json session");
        let db_path = hermes.join("state.db");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, cwd TEXT, started_at TEXT, updated_at TEXT);
            INSERT INTO sessions VALUES (
                'sqlite-only', 'SQLite only', '/tmp/sqlite', '2026-03-06T21:50:12Z',
                '2026-03-06T21:50:13Z'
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
        assert!(sessions.iter().any(|session| {
            session.session_id == "sqlite-only"
                && matches!(session.source, SessionSource::SQLite { .. })
        }));
        assert!(sessions.iter().any(|session| {
            session.session_id == "json-only"
                && matches!(session.source, SessionSource::File { .. })
        }));
    }
}
