use std::fs;
use std::thread;

use tokio::sync::mpsc as tokio_mpsc;

use crate::app::{
    RemoteScanEvent, delete_preview_item_with_reason, export_dir, render_markdown_export,
    sanitize_file_stem, session_key,
};
use crate::cleanup;
use crate::config::{self, AppConfig, RemoteTargetConfig};
use crate::models::{
    DeletePreviewItem, DeleteSessionOutcome, DeleteSessionRequest, ProviderId, SessionMessage,
    SessionMeta,
};
use crate::scanner::{self, TargetRuntime};

#[derive(Debug)]
pub enum DataCommand {
    Refresh {
        generation: u64,
        config: AppConfig,
    },
    LoadMessages {
        request_id: u64,
        targets: Vec<TargetRuntime>,
        session: SessionMeta,
    },
    Cleanup {
        request_id: u64,
        targets: Vec<TargetRuntime>,
        sessions: Vec<SessionMeta>,
    },
    Delete {
        request_id: u64,
        targets: Vec<TargetRuntime>,
        requests: Vec<DeleteSessionRequest>,
    },
    Export {
        request_id: u64,
        targets: Vec<TargetRuntime>,
        session: SessionMeta,
    },
    SaveConfig {
        request_id: u64,
        config: AppConfig,
    },
    Shutdown,
}

#[derive(Debug)]
pub enum DataEvent {
    LocalScanFinished {
        generation: u64,
        target: TargetRuntime,
        sessions: Vec<SessionMeta>,
    },
    RemoteScan(RemoteScanEvent),
    MessagesLoaded {
        request_id: u64,
        key: String,
        result: Result<Vec<SessionMessage>, String>,
    },
    CleanupFinished {
        request_id: u64,
        candidates: Vec<(String, DeletePreviewItem)>,
        load_errors: usize,
    },
    DeleteFinished {
        request_id: u64,
        outcomes: Vec<DeleteSessionOutcome>,
    },
    ExportFinished {
        request_id: u64,
        result: Result<String, String>,
    },
    ConfigSaved {
        request_id: u64,
        result: Result<(), String>,
    },
}

pub fn spawn_worker() -> (
    tokio_mpsc::Sender<DataCommand>,
    tokio_mpsc::UnboundedReceiver<DataEvent>,
) {
    let (command_sender, command_receiver) = tokio_mpsc::channel(64);
    let (event_sender, event_receiver) = tokio_mpsc::unbounded_channel();
    tokio::spawn(run_worker(command_receiver, event_sender));
    (command_sender, event_receiver)
}

async fn run_worker(
    mut command_receiver: tokio_mpsc::Receiver<DataCommand>,
    event_sender: tokio_mpsc::UnboundedSender<DataEvent>,
) {
    while let Some(command) = command_receiver.recv().await {
        match command {
            DataCommand::Shutdown => break,
            command => dispatch_command(command, event_sender.clone()),
        }
    }
}

fn dispatch_command(command: DataCommand, event_sender: tokio_mpsc::UnboundedSender<DataEvent>) {
    match command {
        DataCommand::Refresh { generation, config } => {
            let _handle =
                tokio::task::spawn_blocking(move || run_refresh(generation, config, event_sender));
        }
        DataCommand::LoadMessages {
            request_id,
            targets,
            session,
        } => {
            let _handle = tokio::task::spawn_blocking(move || {
                let key = session_key(&session);
                let result =
                    scanner::load_messages(&targets, &session).map_err(|error| error.to_string());
                let _ = event_sender.send(DataEvent::MessagesLoaded {
                    request_id,
                    key,
                    result,
                });
            });
        }
        DataCommand::Cleanup {
            request_id,
            targets,
            sessions,
        } => {
            let _handle = tokio::task::spawn_blocking(move || {
                let (candidates, load_errors) = run_cleanup(&targets, &sessions);
                let _ = event_sender.send(DataEvent::CleanupFinished {
                    request_id,
                    candidates,
                    load_errors,
                });
            });
        }
        DataCommand::Delete {
            request_id,
            targets,
            requests,
        } => {
            let _handle = tokio::task::spawn_blocking(move || {
                let outcomes = scanner::delete_sessions(&targets, &requests);
                let _ = event_sender.send(DataEvent::DeleteFinished {
                    request_id,
                    outcomes,
                });
            });
        }
        DataCommand::Export {
            request_id,
            targets,
            session,
        } => {
            let _handle = tokio::task::spawn_blocking(move || {
                let result = export_session(&targets, &session).map_err(|error| error.to_string());
                let _ = event_sender.send(DataEvent::ExportFinished { request_id, result });
            });
        }
        DataCommand::SaveConfig { request_id, config } => {
            let _handle = tokio::task::spawn_blocking(move || {
                let result = config::save_config(&config).map_err(|error| error.to_string());
                let _ = event_sender.send(DataEvent::ConfigSaved { request_id, result });
            });
        }
        DataCommand::Shutdown => {}
    }
}

fn run_refresh(
    generation: u64,
    config: AppConfig,
    event_sender: tokio_mpsc::UnboundedSender<DataEvent>,
) {
    let local_target = scanner::build_local_target();
    let local_sessions = scanner::scan_target(&local_target);
    let _ = event_sender.send(DataEvent::LocalScanFinished {
        generation,
        target: local_target,
        sessions: local_sessions,
    });

    for remote in config.remotes {
        let sender = event_sender.clone();
        thread::spawn(move || scan_remote(generation, remote, sender));
    }
}

fn scan_remote(
    generation: u64,
    remote: RemoteTargetConfig,
    event_sender: tokio_mpsc::UnboundedSender<DataEvent>,
) {
    let target_id = remote.id();
    let target_name = remote.name.clone();
    let provider_count = remote_provider_count(&remote);
    let _ = event_sender.send(DataEvent::RemoteScan(RemoteScanEvent::Started {
        generation,
        target_id: target_id.clone(),
        target_name: target_name.clone(),
    }));
    match scanner::build_remote_target(&remote) {
        Ok(target) => {
            let _ = event_sender.send(DataEvent::RemoteScan(RemoteScanEvent::Connected {
                generation,
                target: target.clone(),
            }));
            for provider_id in target.enabled_providers.clone() {
                let _ =
                    event_sender.send(DataEvent::RemoteScan(RemoteScanEvent::ProviderStarted {
                        generation,
                        target_id: target.id.clone(),
                        target_name: target.name.clone(),
                        provider_id,
                    }));
                let sessions = scanner::scan_target_provider(&target, provider_id);
                let _ =
                    event_sender.send(DataEvent::RemoteScan(RemoteScanEvent::ProviderFinished {
                        generation,
                        target_id: target.id.clone(),
                        target_name: target.name.clone(),
                        provider_id,
                        sessions,
                    }));
            }
        }
        Err(error) => {
            let _ = event_sender.send(DataEvent::RemoteScan(RemoteScanEvent::Failed {
                generation,
                target_id,
                target_name,
                error: error.to_string(),
                pending_count: provider_count,
            }));
        }
    }
}

fn run_cleanup(
    targets: &[TargetRuntime],
    sessions: &[SessionMeta],
) -> (Vec<(String, DeletePreviewItem)>, usize) {
    let mut candidates = Vec::new();
    let mut load_errors = 0usize;
    let mut load_cache = scanner::CleanupLoadCache::default();
    for session in sessions {
        let messages = match scanner::load_messages_for_cleanup(targets, session, &mut load_cache) {
            Ok(messages) => messages,
            Err(_) => {
                load_errors += 1;
                continue;
            }
        };
        let decision = cleanup::classify_session(session, &messages);
        if decision.candidate {
            candidates.push((
                session_key(session),
                delete_preview_item_with_reason(session, Some(decision.reason)),
            ));
        }
    }
    (candidates, load_errors)
}

fn export_session(
    targets: &[TargetRuntime],
    session: &SessionMeta,
) -> color_eyre::eyre::Result<String> {
    let messages = scanner::load_messages(targets, session)?;
    let dir = export_dir();
    fs::create_dir_all(&dir)?;
    let file_name = format!(
        "{}-{}-{}.md",
        time::OffsetDateTime::now_utc().unix_timestamp(),
        session.provider_id.as_str(),
        sanitize_file_stem(&session.session_id)
    );
    let path = dir.join(file_name);
    let markdown = render_markdown_export(session, &messages);
    fs::write(&path, markdown)?;
    Ok(path.display().to_string())
}

fn remote_provider_count(remote: &RemoteTargetConfig) -> usize {
    if remote.enabled_providers.is_empty() {
        ProviderId::ALL.len()
    } else {
        remote.enabled_providers.len()
    }
}
