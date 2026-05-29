use color_eyre::eyre::{Result, bail};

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
}

pub fn provider_roots(store: &Store, provider_id: ProviderId) -> Vec<String> {
    match provider_id {
        ProviderId::Codex => vec![
            store.root_for(&[".codex", "sessions"]),
            store.root_for(&[".codex", "archived_sessions"]),
        ],
        ProviderId::Claude => vec![store.root_for(&[".claude", "projects"])],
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

pub fn delete_session(
    store: &Store,
    provider_id: ProviderId,
    session_id: &str,
    source: &SessionSource,
) -> Result<bool> {
    if !matches!(source, SessionSource::SQLite { .. }) {
        store.validate_under_roots(source.display_path(), &provider_roots(store, provider_id))?;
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
