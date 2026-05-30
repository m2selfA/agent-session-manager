use color_eyre::eyre::{Result, bail};
use std::path::Path;

use crate::models::{ProviderId, SessionMessage, SessionMeta, SessionSource};
use crate::storage::Store;

pub mod claude;
pub mod codex;
pub mod gemini;
pub mod hermes;
pub mod openclaw;
pub mod opencode;

#[derive(Debug, Clone)]
pub struct ScanContext<'a> {
    pub store: &'a Store,
    pub target_id: &'a str,
    pub target_name: &'a str,
    pub path_overrides: &'a [(ProviderId, String)],
}

impl ScanContext<'_> {
    pub fn provider_roots(&self, provider_id: ProviderId) -> Vec<String> {
        let overrides = self
            .path_overrides
            .iter()
            .filter_map(|(provider, path)| {
                if *provider == provider_id && !path.trim().is_empty() {
                    Some(path.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        let roots = if overrides.is_empty() {
            default_provider_roots(self.store, provider_id)
        } else {
            overrides
        };
        if provider_id == ProviderId::Claude {
            claude::expand_roots(self.store, &roots)
        } else {
            roots
        }
    }
}

pub fn default_provider_roots(store: &Store, provider_id: ProviderId) -> Vec<String> {
    match provider_id {
        ProviderId::Codex => vec![store.root_for(&[".codex"])],
        ProviderId::Claude => vec![
            store.root_for(&[".claude", "projects"]),
            store.root_for(&[".claude", "transcripts"]),
            store.root_for(&[".claude", "sessions"]),
        ],
        ProviderId::Gemini => vec![store.root_for(&[".gemini", "tmp"])],
        ProviderId::OpenCode => vec![opencode::opencode_storage_dir(store)],
        ProviderId::OpenClaw => vec![store.root_for(&[".openclaw", "agents"])],
        ProviderId::Hermes => vec![store.root_for(&[".hermes", "sessions"])],
    }
}

pub fn scan_provider(ctx: &ScanContext<'_>, provider_id: ProviderId) -> Vec<SessionMeta> {
    match provider_id {
        ProviderId::Codex => codex::scan_sessions(ctx),
        ProviderId::Claude => claude::scan_sessions(ctx),
        ProviderId::Gemini => gemini::scan_sessions(ctx),
        ProviderId::OpenCode => opencode::scan_sessions(ctx),
        ProviderId::OpenClaw => openclaw::scan_sessions(ctx),
        ProviderId::Hermes => hermes::scan_sessions(ctx),
    }
}

pub fn load_messages(
    store: &Store,
    provider_id: ProviderId,
    source: &SessionSource,
) -> Result<Vec<SessionMessage>> {
    match provider_id {
        ProviderId::Codex => codex::load_messages(store, source),
        ProviderId::Claude => claude::load_messages(store, source),
        ProviderId::Gemini => gemini::load_messages(store, source),
        ProviderId::OpenCode => opencode::load_messages(store, source),
        ProviderId::OpenClaw => openclaw::load_messages(store, source),
        ProviderId::Hermes => hermes::load_messages(store, source),
    }
}

pub(crate) fn load_sqlite_messages_from_path(
    provider_id: ProviderId,
    db_path: &Path,
    session_id: &str,
) -> Result<Vec<SessionMessage>> {
    match provider_id {
        ProviderId::Codex => codex::load_messages_sqlite_path(db_path, session_id),
        ProviderId::OpenCode => opencode::load_messages_sqlite_path(db_path, session_id),
        ProviderId::Hermes => hermes::load_messages_sqlite_path(db_path, session_id),
        _ => bail!("Provider does not support SQLite message loading: {provider_id}"),
    }
}

pub fn delete_session(
    store: &Store,
    roots: &[String],
    provider_id: ProviderId,
    session_id: &str,
    source: &SessionSource,
) -> Result<bool> {
    if !matches!(source, SessionSource::SQLite { .. }) {
        store.validate_under_roots(source.display_path(), roots)?;
    }

    match provider_id {
        ProviderId::Codex => codex::delete_session(store, source, session_id),
        ProviderId::Claude => claude::delete_session(store, source, session_id),
        ProviderId::Gemini => gemini::delete_session(store, source, session_id),
        ProviderId::OpenCode => opencode::delete_session(store, source, session_id),
        ProviderId::OpenClaw => openclaw::delete_session(store, source, session_id),
        ProviderId::Hermes => hermes::delete_session(store, source, session_id),
    }
}

fn expect_file_source(source: &SessionSource) -> Result<&str> {
    match source {
        SessionSource::File { path } | SessionSource::Directory { path } => Ok(path),
        SessionSource::SQLite { .. } => bail!("Expected file source"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{RemoteInfo, RemoteOs};
    use crate::storage::remote_store_for_test;

    #[test]
    fn windows_remote_default_provider_roots_are_sftp_native() {
        let store = remote_store_for_test(RemoteInfo {
            os: RemoteOs::Windows,
            home: "/C:/Users/inter".to_string(),
            find_available: false,
        });

        assert_eq!(
            default_provider_roots(&store, ProviderId::Claude),
            vec![
                "/C:/Users/inter/.claude/projects",
                "/C:/Users/inter/.claude/transcripts",
                "/C:/Users/inter/.claude/sessions",
            ]
        );
        assert_eq!(
            default_provider_roots(&store, ProviderId::Codex),
            vec!["/C:/Users/inter/.codex"]
        );
    }
}
