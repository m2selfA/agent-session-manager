use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use color_eyre::eyre::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::models::ProviderId;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub remotes: Vec<RemoteTargetConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTargetConfig {
    pub name: String,
    pub ssh_target: String,
    #[serde(default = "default_enabled_providers")]
    pub enabled_providers: Vec<ProviderId>,
    #[serde(default)]
    pub path_overrides: BTreeMap<String, String>,
}

impl RemoteTargetConfig {
    pub fn id(&self) -> String {
        format!("remote:{}", self.name)
    }
}

fn default_enabled_providers() -> Vec<ProviderId> {
    ProviderId::ALL.to_vec()
}

pub fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    if let Some(dir) = dirs::config_dir() {
        return dir.join("agent-session-manager").join("config.toml");
    }
    home_dir()
        .join(".agent-session-manager")
        .join("config.toml")
}

pub fn load_config() -> Result<AppConfig> {
    let path = config_path();
    if !path.exists() {
        return Ok(AppConfig::default());
    }

    let data = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read config {}", path.display()))?;
    toml::from_str(&data).with_context(|| format!("Failed to parse config {}", path.display()))
}

pub fn save_config(config: &AppConfig) -> Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create config dir {}", parent.display()))?;
    }
    let data = toml::to_string_pretty(config).context("Failed to serialize config")?;
    fs::write(&path, data).with_context(|| format!("Failed to write config {}", path.display()))
}
