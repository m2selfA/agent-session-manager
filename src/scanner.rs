use std::cmp::Reverse;
use std::collections::HashMap;

use color_eyre::eyre::{Result, eyre};

use crate::config::{AppConfig, RemoteTargetConfig};
use crate::models::{
    DeleteSessionOutcome, DeleteSessionRequest, ProviderId, SessionMessage, SessionMeta,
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
}

impl TargetRuntime {
    pub fn local() -> Self {
        Self {
            id: "local".to_string(),
            name: "Local".to_string(),
            store: Store::local(),
            enabled_providers: ProviderId::ALL.to_vec(),
        }
    }
}

pub fn build_targets(config: &AppConfig) -> Vec<TargetRuntime> {
    let mut targets = vec![TargetRuntime::local()];
    for remote in &config.remotes {
        match build_remote_target(remote) {
            Ok(target) => targets.push(target),
            Err(_) => {
                targets.push(TargetRuntime {
                    id: remote.id(),
                    name: format!("{} (offline)", remote.name),
                    store: Store::local(),
                    enabled_providers: Vec::new(),
                });
            }
        }
    }
    targets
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
    })
}

pub fn scan_targets(targets: &[TargetRuntime]) -> Vec<SessionMeta> {
    let mut sessions = Vec::new();
    for target in targets {
        let ctx = ScanContext {
            store: &target.store,
            target_id: &target.id,
            target_name: &target.name,
        };
        for provider_id in &target.enabled_providers {
            sessions.extend(providers::scan_provider(&ctx, *provider_id));
        }
    }
    sessions.sort_by_key(|session| Reverse(session.sort_key()));
    sessions
}

pub fn load_messages(
    targets: &[TargetRuntime],
    session: &SessionMeta,
) -> Result<Vec<SessionMessage>> {
    let target = find_target(targets, &session.target_id)?;
    providers::load_messages(&target.store, session.provider_id, &session.source)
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
                    providers::delete_session(
                        &target.store,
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
