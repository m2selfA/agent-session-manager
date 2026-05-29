use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderId {
    Codex,
    Claude,
    Gemini,
    OpenCode,
    OpenClaw,
    Hermes,
}

impl ProviderId {
    pub const ALL: [ProviderId; 6] = [
        ProviderId::Codex,
        ProviderId::Claude,
        ProviderId::Gemini,
        ProviderId::OpenCode,
        ProviderId::OpenClaw,
        ProviderId::Hermes,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProviderId::Codex => "codex",
            ProviderId::Claude => "claude",
            ProviderId::Gemini => "gemini",
            ProviderId::OpenCode => "opencode",
            ProviderId::OpenClaw => "openclaw",
            ProviderId::Hermes => "hermes",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProviderId::Codex => "Codex",
            ProviderId::Claude => "Claude",
            ProviderId::Gemini => "Gemini",
            ProviderId::OpenCode => "OpenCode",
            ProviderId::OpenClaw => "OpenClaw",
            ProviderId::Hermes => "Hermes",
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMeta {
    pub target_id: String,
    pub target_name: String,
    pub provider_id: ProviderId,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_active_at: Option<i64>,
    pub source: SessionSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_command: Option<String>,
}

impl SessionMeta {
    pub fn sort_key(&self) -> i64 {
        self.last_active_at.or(self.created_at).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionSource {
    File { path: String },
    Directory { path: String },
    SQLite { db_path: String, session_id: String },
}

impl SessionSource {
    pub fn display_path(&self) -> &str {
        match self {
            SessionSource::File { path }
            | SessionSource::Directory { path }
            | SessionSource::SQLite { db_path: path, .. } => path,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeleteSessionRequest {
    pub target_id: String,
    pub provider_id: ProviderId,
    pub session_id: String,
    pub source: SessionSource,
}

#[derive(Debug, Clone)]
pub struct DeleteSessionOutcome {
    pub target_id: String,
    pub provider_id: ProviderId,
    pub session_id: String,
    pub success: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteOs {
    Unix,
    Windows,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteInfo {
    pub os: RemoteOs,
    pub home: String,
}
