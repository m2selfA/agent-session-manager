use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};

use color_eyre::eyre::{Result, eyre};

use crate::config::RemoteTargetConfig;
use crate::models::{
    DeleteSessionOutcome, DeleteSessionRequest, ProviderId, SessionMessage, SessionMeta,
    SessionSource,
};
use crate::providers::{self, ScanContext};
use crate::remote::RemoteClient;
use crate::storage::Store;

#[derive(Debug, Clone)]
pub struct TargetRuntime {
    pub id: String,
    pub name: String,
    pub store: Store,
    pub enabled_providers: Vec<ProviderId>,
    pub path_overrides: Vec<(ProviderId, String)>,
}

impl TargetRuntime {
    pub fn local() -> Self {
        Self {
            id: "local".to_string(),
            name: "Local".to_string(),
            store: Store::local(),
            enabled_providers: ProviderId::ALL.to_vec(),
            path_overrides: Vec::new(),
        }
    }

    pub fn provider_roots(&self, provider_id: ProviderId) -> Vec<String> {
        let ctx = ScanContext {
            store: &self.store,
            target_id: &self.id,
            target_name: &self.name,
            path_overrides: &self.path_overrides,
        };
        ctx.provider_roots(provider_id)
    }
}

pub fn build_local_target() -> TargetRuntime {
    TargetRuntime::local()
}

pub fn build_remote_placeholder(remote: &RemoteTargetConfig, state: &str) -> TargetRuntime {
    build_remote_placeholder_parts(
        remote.id(),
        remote.name.clone(),
        &remote.path_overrides,
        state,
    )
}

pub fn build_remote_placeholder_parts(
    id: String,
    name: String,
    path_overrides: &BTreeMap<String, String>,
    state: &str,
) -> TargetRuntime {
    TargetRuntime {
        id,
        name: format!("{name} ({state})"),
        store: Store::local(),
        enabled_providers: Vec::new(),
        path_overrides: normalize_path_overrides(path_overrides),
    }
}

pub fn build_remote_target(remote: &RemoteTargetConfig) -> Result<TargetRuntime> {
    let client = RemoteClient::connect(remote.ssh_target.clone())?;
    let enabled = if remote.enabled_providers.is_empty() {
        ProviderId::ALL.to_vec()
    } else {
        remote.enabled_providers.clone()
    };
    Ok(TargetRuntime {
        id: remote.id(),
        name: remote.name.clone(),
        store: Store::remote(client),
        enabled_providers: enabled,
        path_overrides: normalize_path_overrides(&remote.path_overrides),
    })
}

pub fn scan_target(target: &TargetRuntime) -> Vec<SessionMeta> {
    let mut sessions = Vec::new();
    for provider_id in &target.enabled_providers {
        sessions.extend(scan_target_provider(target, *provider_id));
    }
    sessions
}

pub fn scan_target_provider(target: &TargetRuntime, provider_id: ProviderId) -> Vec<SessionMeta> {
    let ctx = ScanContext {
        store: &target.store,
        target_id: &target.id,
        target_name: &target.name,
        path_overrides: &target.path_overrides,
    };
    providers::scan_provider(&ctx, provider_id)
}

pub fn load_messages(
    targets: &[TargetRuntime],
    session: &SessionMeta,
) -> Result<Vec<SessionMessage>> {
    let target = find_target(targets, &session.target_id)?;
    providers::load_messages(&target.store, session.provider_id, &session.source)
}

#[derive(Debug, Default)]
pub struct CleanupLoadCache {
    sqlite: HashMap<SqliteCacheKey, SqliteCacheEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SqliteCacheKey {
    target_id: String,
    provider_id: ProviderId,
    db_path: String,
}

#[derive(Debug)]
enum SqliteCacheEntry {
    Ready(tempfile::NamedTempFile),
    Failed(String),
}

pub fn load_messages_for_cleanup(
    targets: &[TargetRuntime],
    session: &SessionMeta,
    cache: &mut CleanupLoadCache,
) -> Result<Vec<SessionMessage>> {
    let target = find_target(targets, &session.target_id)?;
    match &session.source {
        SessionSource::SQLite {
            db_path,
            session_id,
            ..
        } => cache.load_sqlite(
            &target.store,
            &target.id,
            session.provider_id,
            db_path,
            session_id,
        ),
        _ => providers::load_messages(&target.store, session.provider_id, &session.source),
    }
}

impl CleanupLoadCache {
    fn load_sqlite(
        &mut self,
        store: &Store,
        target_id: &str,
        provider_id: ProviderId,
        db_path: &str,
        session_id: &str,
    ) -> Result<Vec<SessionMessage>> {
        let key = SqliteCacheKey {
            target_id: target_id.to_string(),
            provider_id,
            db_path: db_path.to_string(),
        };
        if let Entry::Vacant(entry) = self.sqlite.entry(key.clone()) {
            let value = match store.download_to_temp(db_path) {
                Ok(temp) => SqliteCacheEntry::Ready(temp),
                Err(error) => SqliteCacheEntry::Failed(error.to_string()),
            };
            entry.insert(value);
        }
        let entry = self
            .sqlite
            .get(&key)
            .ok_or_else(|| eyre!("SQLite cache entry missing"))?;
        match entry {
            SqliteCacheEntry::Ready(temp) => {
                providers::load_sqlite_messages_from_path(provider_id, temp.path(), session_id)
            }
            SqliteCacheEntry::Failed(error) => Err(eyre!("{error}")),
        }
    }
}

pub fn delete_sessions(
    targets: &[TargetRuntime],
    requests: &[DeleteSessionRequest],
) -> Vec<DeleteSessionOutcome> {
    let by_id: HashMap<&str, &TargetRuntime> = targets
        .iter()
        .map(|target| (target.id.as_str(), target))
        .collect();
    requests
        .iter()
        .map(|request| {
            let result = by_id
                .get(request.target_id.as_str())
                .ok_or_else(|| color_eyre::eyre::eyre!("Target not found: {}", request.target_id))
                .and_then(|target| {
                    let roots = target.provider_roots(request.provider_id);
                    providers::delete_session(
                        &target.store,
                        &roots,
                        request.provider_id,
                        &request.session_id,
                        &request.source,
                    )
                });
            match result {
                Ok(true) => DeleteSessionOutcome {
                    target_id: request.target_id.clone(),
                    provider_id: request.provider_id,
                    session_id: request.session_id.clone(),
                    success: true,
                    error: None,
                },
                Ok(false) => DeleteSessionOutcome {
                    target_id: request.target_id.clone(),
                    provider_id: request.provider_id,
                    session_id: request.session_id.clone(),
                    success: false,
                    error: Some("Session was not deleted".to_string()),
                },
                Err(error) => DeleteSessionOutcome {
                    target_id: request.target_id.clone(),
                    provider_id: request.provider_id,
                    session_id: request.session_id.clone(),
                    success: false,
                    error: Some(error.to_string()),
                },
            }
        })
        .collect()
}

fn find_target<'a>(targets: &'a [TargetRuntime], id: &str) -> Result<&'a TargetRuntime> {
    targets
        .iter()
        .find(|target| target.id == id)
        .ok_or_else(|| eyre!("Target not found: {id}"))
}

fn normalize_path_overrides(
    path_overrides: &BTreeMap<String, String>,
) -> Vec<(ProviderId, String)> {
    path_overrides
        .iter()
        .filter_map(|(provider, path)| {
            let path = path.trim();
            if path.is_empty() {
                return None;
            }
            ProviderId::from_config_key(provider).map(|provider_id| (provider_id, path.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use tempfile::tempdir;

    use super::*;
    use crate::storage::LocalStore;

    fn sqlite_session(db_path: &str, session_id: &str) -> SessionMeta {
        SessionMeta {
            target_id: "local".to_string(),
            target_name: "Local".to_string(),
            provider_id: ProviderId::OpenCode,
            session_id: session_id.to_string(),
            title: None,
            summary: None,
            project_dir: None,
            created_at: None,
            last_active_at: None,
            source: SessionSource::SQLite {
                db_path: db_path.to_string(),
                session_id: session_id.to_string(),
                transcript_path: None,
            },
            resume_command: None,
        }
    }

    #[test]
    fn cleanup_loader_reuses_sqlite_database_by_target_provider_and_path() {
        let temp = tempdir().expect("tempdir");
        let db_path = temp.path().join("opencode.db");
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (id TEXT PRIMARY KEY, session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
            INSERT INTO message VALUES ('msg_1', 'ses_1', 1, '{"role":"user"}');
            INSERT INTO part VALUES ('prt_1', 'ses_1', 'msg_1', 1, '{"type":"text","text":"hello"}');
            INSERT INTO message VALUES ('msg_2', 'ses_2', 2, '{"role":"user"}');
            INSERT INTO part VALUES ('prt_2', 'ses_2', 'msg_2', 2, '{"type":"text","text":"thanks"}');
            "#,
        )
        .expect("schema");
        drop(conn);

        let db_path = db_path.display().to_string();
        let targets = vec![TargetRuntime {
            id: "local".to_string(),
            name: "Local".to_string(),
            store: Store::Local(LocalStore::new(temp.path().to_path_buf())),
            enabled_providers: ProviderId::ALL.to_vec(),
            path_overrides: Vec::new(),
        }];
        let mut cache = CleanupLoadCache::default();

        let first =
            load_messages_for_cleanup(&targets, &sqlite_session(&db_path, "ses_1"), &mut cache)
                .expect("first messages");
        let second =
            load_messages_for_cleanup(&targets, &sqlite_session(&db_path, "ses_2"), &mut cache)
                .expect("second messages");

        assert_eq!(cache.sqlite.len(), 1);
        assert_eq!(first[0].content, "hello");
        assert_eq!(second[0].content, "thanks");
    }
}
