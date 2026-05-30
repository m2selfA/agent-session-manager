use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use color_eyre::eyre::{Context, Result, eyre};
use time::OffsetDateTime;
use tokio::sync::mpsc::{Sender, error::TrySendError};

use crate::cleanup;
use crate::config::{self, AppConfig, RemoteTargetConfig};
use crate::data::{DataCommand, DataEvent};
use crate::keymap::TextInput;
use crate::models::{
    DeletePreviewItem, DeleteSessionOutcome, DeleteSessionRequest, DeleteSurface, ProviderId,
    SessionMessage, SessionMeta, SessionSource,
};
use crate::scanner::{self, TargetRuntime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Sessions,
    Search,
    ConfirmDelete,
    Resume,
    Targets,
    TargetEdit,
}

#[derive(Debug, Clone)]
pub struct TargetForm {
    pub editing_index: Option<usize>,
    pub field: usize,
    pub name: TextInput,
    pub ssh_target: TextInput,
    pub path_overrides: Vec<(ProviderId, TextInput)>,
}

impl TargetForm {
    pub fn new() -> Self {
        Self {
            editing_index: None,
            field: 0,
            name: TextInput::new(),
            ssh_target: TextInput::new(),
            path_overrides: empty_path_overrides(),
        }
    }

    pub fn from_config(index: usize, target: &RemoteTargetConfig) -> Self {
        let mut path_overrides = empty_path_overrides();
        for (provider, input) in &mut path_overrides {
            if let Some(path) = target.path_overrides.iter().find_map(|(key, value)| {
                (ProviderId::from_config_key(key) == Some(*provider)).then(|| value.clone())
            }) {
                *input = TextInput::from_value(path);
            }
        }
        Self {
            editing_index: Some(index),
            field: 0,
            name: TextInput::from_value(target.name.clone()),
            ssh_target: TextInput::from_value(target.ssh_target.clone()),
            path_overrides,
        }
    }

    pub fn field_count(&self) -> usize {
        2 + self.path_overrides.len()
    }

    pub fn path_overrides_map(&self) -> BTreeMap<String, String> {
        self.path_overrides
            .iter()
            .filter_map(|(provider, input)| {
                let path = input.as_str().trim();
                (!path.is_empty()).then(|| (provider.as_str().to_string(), path.to_string()))
            })
            .collect()
    }
}

#[derive(Debug)]
pub struct App {
    pub config: AppConfig,
    pub targets: Vec<TargetRuntime>,
    pub sessions: Vec<SessionMeta>,
    pub messages: Vec<SessionMessage>,
    pub outcomes: Vec<DeleteSessionOutcome>,
    pub delete_preview: Vec<DeletePreviewItem>,
    pub resume_command: Option<String>,
    pub selected: usize,
    pub session_scroll: usize,
    pub target_selected: usize,
    pub target_filter: Option<String>,
    pub provider_filter: Option<ProviderId>,
    pub search: TextInput,
    pub details_scroll: usize,
    pub details_compact: bool,
    pub details_compact_wrap: bool,
    pub details_view_rows: usize,
    pub details_line_count: usize,
    pub details_message_offsets: Vec<usize>,
    pub selected_for_delete: HashSet<String>,
    pub mode: Mode,
    pub previous_mode: Mode,
    pub status: String,
    pub should_quit: bool,
    pub target_form: TargetForm,
    pub(crate) remote_scan: RemoteScanState,
    pub(crate) message_request: u64,
    pub(crate) message_load_in_flight: bool,
    pub(crate) message_reload_pending: bool,
    pub(crate) cleanup_request: u64,
    pub(crate) delete_request: u64,
    pub(crate) export_request: u64,
    pub(crate) config_request: u64,
    pub(crate) data_sender: Option<Sender<DataCommand>>,
}

#[derive(Debug, Default)]
pub struct RemoteScanState {
    generation: u64,
    receiver: Option<Receiver<RemoteScanEvent>>,
    total: usize,
    pending: usize,
    scanning: HashSet<String>,
    failed: BTreeMap<String, String>,
}

#[derive(Debug)]
pub(crate) enum RemoteScanEvent {
    Started {
        generation: u64,
        target_id: String,
        target_name: String,
    },
    Connected {
        generation: u64,
        target: TargetRuntime,
    },
    ProviderStarted {
        generation: u64,
        target_id: String,
        target_name: String,
        provider_id: ProviderId,
    },
    ProviderFinished {
        generation: u64,
        target_id: String,
        target_name: String,
        provider_id: ProviderId,
        sessions: Vec<SessionMeta>,
    },
    Failed {
        generation: u64,
        target_id: String,
        target_name: String,
        error: String,
        pending_count: usize,
    },
}

impl App {
    pub fn bootstrap(config: AppConfig) -> Self {
        Self {
            config,
            targets: vec![scanner::build_local_target()],
            sessions: Vec::new(),
            messages: Vec::new(),
            outcomes: Vec::new(),
            delete_preview: Vec::new(),
            resume_command: None,
            selected: 0,
            session_scroll: 0,
            target_selected: 0,
            target_filter: None,
            provider_filter: None,
            search: TextInput::new(),
            details_scroll: 0,
            details_compact: true,
            details_compact_wrap: false,
            details_view_rows: 1,
            details_line_count: 0,
            details_message_offsets: Vec::new(),
            selected_for_delete: HashSet::new(),
            mode: Mode::Sessions,
            previous_mode: Mode::Sessions,
            status: "Loading local sessions...".to_string(),
            should_quit: false,
            target_form: TargetForm::new(),
            remote_scan: RemoteScanState::default(),
            message_request: 0,
            message_load_in_flight: false,
            message_reload_pending: false,
            cleanup_request: 0,
            delete_request: 0,
            export_request: 0,
            config_request: 0,
            data_sender: None,
        }
    }

    pub fn attach_data_sender(&mut self, sender: Sender<DataCommand>) {
        self.data_sender = Some(sender);
    }

    pub fn start_async_refresh(&mut self) {
        if self.data_sender.is_none() {
            self.refresh();
            return;
        }
        self.queue_refresh("Loading local sessions...");
    }

    fn queue_refresh(&mut self, status: &str) {
        let generation = self.remote_scan.generation.saturating_add(1);
        if self.enqueue(DataCommand::Refresh {
            generation,
            config: self.config.clone(),
        }) {
            self.begin_refresh_state(status, generation);
        }
    }

    fn enqueue(&mut self, command: DataCommand) -> bool {
        if let Some(sender) = &self.data_sender {
            match sender.try_send(command) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    self.status = "Background queue is full; try again shortly".to_string();
                    false
                }
                Err(TrySendError::Closed(_)) => {
                    self.status = "Background worker stopped; restart the TUI".to_string();
                    false
                }
            }
        } else {
            false
        }
    }

    fn begin_refresh_state(&mut self, status: &str, generation: u64) {
        self.remote_scan.generation = generation;
        self.remote_scan.failed.clear();
        self.remote_scan.scanning.clear();
        self.remote_scan.total = self.config.remotes.iter().map(remote_provider_count).sum();
        self.remote_scan.pending = self.remote_scan.total.saturating_add(1);
        self.remote_scan.receiver = None;
        self.targets.clear();
        self.targets.push(scanner::build_local_target());
        for remote in &self.config.remotes {
            self.targets
                .push(scanner::build_remote_placeholder(remote, "pending"));
        }
        self.sessions.clear();
        self.messages.clear();
        self.message_load_in_flight = false;
        self.message_reload_pending = false;
        self.selected = 0;
        self.session_scroll = 0;
        self.selected_for_delete.clear();
        self.reset_details_scroll();
        self.status = status.to_string();
    }

    fn start_remote_scan(&mut self) {
        self.remote_scan.generation = self.remote_scan.generation.saturating_add(1);
        self.remote_scan.failed.clear();
        self.remote_scan.scanning.clear();
        self.remote_scan.total = self.config.remotes.iter().map(remote_provider_count).sum();
        self.remote_scan.pending = self.remote_scan.total;
        self.remote_scan.receiver = None;
        self.targets.retain(|target| target.id == "local");
        self.sessions
            .retain(|session| session.target_id.as_str() == "local");

        if self.config.remotes.is_empty() {
            return;
        }

        let generation = self.remote_scan.generation;
        let (sender, receiver) = mpsc::channel();
        self.remote_scan.receiver = Some(receiver);

        for remote in self.config.remotes.clone() {
            let sender = sender.clone();
            let target_id = remote.id();
            let target_name = remote.name.clone();
            let provider_count = remote_provider_count(&remote);
            self.targets
                .push(scanner::build_remote_placeholder(&remote, "pending"));
            thread::spawn(move || {
                let _ = sender.send(RemoteScanEvent::Started {
                    generation,
                    target_id: target_id.clone(),
                    target_name: target_name.clone(),
                });
                match scanner::build_remote_target(&remote) {
                    Ok(target) => {
                        let _ = sender.send(RemoteScanEvent::Connected {
                            generation,
                            target: target.clone(),
                        });
                        for provider_id in target.enabled_providers.clone() {
                            let _ = sender.send(RemoteScanEvent::ProviderStarted {
                                generation,
                                target_id: target.id.clone(),
                                target_name: target.name.clone(),
                                provider_id,
                            });
                            let sessions = scanner::scan_target_provider(&target, provider_id);
                            let _ = sender.send(RemoteScanEvent::ProviderFinished {
                                generation,
                                target_id: target.id.clone(),
                                target_name: target.name.clone(),
                                provider_id,
                                sessions,
                            });
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(RemoteScanEvent::Failed {
                            generation,
                            target_id,
                            target_name,
                            error: error.to_string(),
                            pending_count: provider_count,
                        });
                    }
                }
            });
        }
    }

    pub(crate) fn apply_scan_event(
        &mut self,
        event: RemoteScanEvent,
        last_status: &mut Option<String>,
    ) {
        match event {
            RemoteScanEvent::Started {
                generation,
                target_id,
                target_name,
            } => {
                if generation != self.remote_scan.generation {
                    return;
                }
                self.remote_scan.scanning.insert(target_id);
                *last_status = Some(format!("Connecting remote {target_name}..."));
            }
            RemoteScanEvent::Connected { generation, target } => {
                if generation != self.remote_scan.generation {
                    return;
                }
                let target_name = target.name.clone();
                self.replace_target(target);
                *last_status = Some(format!(
                    "Connected remote {target_name}; scanning providers..."
                ));
            }
            RemoteScanEvent::ProviderStarted {
                generation,
                target_id,
                target_name,
                provider_id,
            } => {
                if generation != self.remote_scan.generation {
                    return;
                }
                self.remote_scan.scanning.remove(&target_id);
                self.remote_scan
                    .scanning
                    .insert(provider_scan_key(&target_id, provider_id));
                *last_status = Some(format!(
                    "Scanning {} sessions from {target_name}...",
                    provider_id.label()
                ));
            }
            RemoteScanEvent::ProviderFinished {
                generation,
                target_id,
                target_name,
                provider_id,
                sessions,
            } => {
                if generation != self.remote_scan.generation {
                    return;
                }
                let session_count = sessions.len();
                self.replace_target_provider_sessions(&target_id, provider_id, sessions);
                let scan_key = provider_scan_key(&target_id, provider_id);
                self.remote_scan.scanning.remove(&scan_key);
                self.remote_scan.failed.remove(&scan_key);
                self.remote_scan.pending = self.remote_scan.pending.saturating_sub(1);
                *last_status = Some(format!(
                    "Loaded {session_count} {} sessions from {target_name} ({}/{})",
                    provider_id.label(),
                    self.completed_remote_count(),
                    self.remote_scan.total
                ));
            }
            RemoteScanEvent::Failed {
                generation,
                target_id,
                target_name,
                error,
                pending_count,
            } => {
                if generation != self.remote_scan.generation {
                    return;
                }
                self.remote_scan.scanning.remove(&target_id);
                self.remote_scan
                    .failed
                    .insert(target_id.clone(), error.clone());
                let path_overrides = self
                    .config
                    .remotes
                    .iter()
                    .find(|remote| remote.id() == target_id)
                    .map(|remote| &remote.path_overrides)
                    .cloned()
                    .unwrap_or_default();
                self.replace_target(scanner::build_remote_placeholder_parts(
                    target_id.clone(),
                    target_name.clone(),
                    &path_overrides,
                    "failed",
                ));
                self.remote_scan.pending = self.remote_scan.pending.saturating_sub(pending_count);
                *last_status = Some(format!("Remote {target_name} failed: {error}"));
            }
        }
    }

    fn replace_target(&mut self, target: TargetRuntime) {
        if let Some(slot) = self
            .targets
            .iter_mut()
            .find(|existing| existing.id == target.id)
        {
            *slot = target;
        } else {
            self.targets.push(target);
        }
    }

    fn replace_target_provider_sessions(
        &mut self,
        target_id: &str,
        provider_id: ProviderId,
        sessions: Vec<SessionMeta>,
    ) {
        self.sessions.retain(|session| {
            session.target_id.as_str() != target_id || session.provider_id != provider_id
        });
        self.sessions.extend(sessions);
    }

    pub(crate) fn sort_and_clamp_after_scan(&mut self) {
        self.sessions.sort_by_key(|session| {
            std::cmp::Reverse((session.sort_key(), session.target_id.clone()))
        });
        let len = self.filtered_sessions().len();
        self.selected = self.selected.min(len.saturating_sub(1));
        self.clamp_session_scroll(1);
    }

    fn completed_remote_count(&self) -> usize {
        let remote_pending = self.remote_scan.pending.min(self.remote_scan.total);
        self.remote_scan.total.saturating_sub(remote_pending)
    }

    #[allow(dead_code)]
    fn initial_status(&self) -> String {
        if self.remote_scan.total == 0 {
            format!("Loaded {} local sessions", self.sessions.len())
        } else {
            format!(
                "Loaded {} local sessions; scanning {} remote target(s)",
                self.sessions.len(),
                self.remote_scan.total
            )
        }
    }

    fn refresh_status(&self) -> String {
        if self.remote_scan.total == 0 {
            format!("Loaded {} sessions", self.sessions.len())
        } else {
            format!(
                "Loaded {} local sessions; refreshing {} remote target(s)",
                self.sessions.len(),
                self.remote_scan.total
            )
        }
    }

    fn remote_scan_status(&self) -> String {
        if self.remote_scan.pending == 0 {
            let failed = self.remote_scan.failed.len();
            if failed == 0 {
                format!("Loaded {} sessions", self.sessions.len())
            } else {
                format!(
                    "Loaded {} sessions; {} remote target(s) failed",
                    self.sessions.len(),
                    failed
                )
            }
        } else {
            format!(
                "Loaded {} sessions; scanning remote {}/{}",
                self.sessions.len(),
                self.completed_remote_count(),
                self.remote_scan.total
            )
        }
    }

    #[allow(dead_code)]
    pub fn load() -> Result<Self> {
        let config = config::load_config()?;
        let local_target = scanner::build_local_target();
        let sessions = scanner::scan_target(&local_target);
        let mut app = Self {
            config,
            targets: vec![local_target],
            sessions,
            messages: Vec::new(),
            outcomes: Vec::new(),
            delete_preview: Vec::new(),
            resume_command: None,
            selected: 0,
            session_scroll: 0,
            target_selected: 0,
            target_filter: None,
            provider_filter: None,
            search: TextInput::new(),
            details_scroll: 0,
            details_compact: true,
            details_compact_wrap: false,
            details_view_rows: 1,
            details_line_count: 0,
            details_message_offsets: Vec::new(),
            selected_for_delete: HashSet::new(),
            mode: Mode::Sessions,
            previous_mode: Mode::Sessions,
            status: "Ready".to_string(),
            should_quit: false,
            target_form: TargetForm::new(),
            remote_scan: RemoteScanState::default(),
            message_request: 0,
            message_load_in_flight: false,
            message_reload_pending: false,
            cleanup_request: 0,
            delete_request: 0,
            export_request: 0,
            config_request: 0,
            data_sender: None,
        };
        app.sort_and_clamp_after_scan();
        app.load_selected_messages();
        app.start_remote_scan();
        app.status = app.initial_status();
        Ok(app)
    }

    pub fn refresh(&mut self) {
        let local_target = scanner::build_local_target();
        self.targets = vec![local_target.clone()];
        self.sessions = scanner::scan_target(&local_target);
        self.selected_for_delete.clear();
        self.sort_and_clamp_after_scan();
        self.load_selected_messages();
        self.start_remote_scan();
        self.status = self.refresh_status();
    }

    pub fn refresh_async(&mut self) {
        if self.data_sender.is_none() {
            self.refresh();
            return;
        }
        self.queue_refresh("Refreshing sessions...");
    }

    #[allow(dead_code)]
    pub fn drain_scan_events(&mut self) {
        let Some(receiver) = self.remote_scan.receiver.take() else {
            return;
        };
        let mut changed = false;
        let mut last_status = None;
        while let Ok(event) = receiver.try_recv() {
            changed = true;
            self.apply_scan_event(event, &mut last_status);
        }
        if self.remote_scan.pending > 0 {
            self.remote_scan.receiver = Some(receiver);
        }
        if changed {
            self.sort_and_clamp_after_scan();
            self.load_selected_messages();
            self.status = last_status.unwrap_or_else(|| self.remote_scan_status());
        }
    }

    pub fn filtered_sessions(&self) -> Vec<&SessionMeta> {
        let search = self.search.as_str().to_ascii_lowercase();
        self.sessions
            .iter()
            .filter(|session| {
                self.target_filter
                    .as_ref()
                    .is_none_or(|target_id| &session.target_id == target_id)
            })
            .filter(|session| {
                self.provider_filter
                    .is_none_or(|provider| session.provider_id == provider)
            })
            .filter(|session| {
                if search.is_empty() {
                    return true;
                }
                let haystack = format!(
                    "{} {} {} {} {} {}",
                    session.target_name,
                    session.provider_id,
                    session.session_id,
                    session.title.as_deref().unwrap_or_default(),
                    session.summary.as_deref().unwrap_or_default(),
                    session.project_dir.as_deref().unwrap_or_default()
                )
                .to_ascii_lowercase();
                haystack.contains(&search)
            })
            .collect()
    }

    pub fn selected_session(&self) -> Option<&SessionMeta> {
        self.filtered_sessions().get(self.selected).copied()
    }

    pub fn selected_key(&self) -> Option<String> {
        self.selected_session().map(session_key)
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.filtered_sessions().len();
        if len == 0 {
            self.selected = 0;
            self.session_scroll = 0;
            self.messages.clear();
            self.reset_details_scroll();
            return;
        }
        if delta < 0 {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            self.selected = (self.selected + delta as usize).min(len - 1);
        }
        self.load_selected_messages();
    }

    pub fn move_selection_async(&mut self, delta: isize) {
        if self.data_sender.is_none() {
            self.move_selection(delta);
            return;
        }
        let len = self.filtered_sessions().len();
        if len == 0 {
            self.selected = 0;
            self.session_scroll = 0;
            self.messages.clear();
            self.reset_details_scroll();
            return;
        }
        if delta < 0 {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            self.selected = (self.selected + delta as usize).min(len - 1);
        }
        self.request_selected_messages_async();
    }

    pub fn ensure_selected_session_visible(&mut self, visible_items: usize) {
        self.clamp_session_scroll(visible_items.max(1));
    }

    pub fn set_details_viewport(
        &mut self,
        rows: usize,
        line_count: usize,
        message_offsets: Vec<usize>,
    ) {
        self.details_view_rows = rows.max(1);
        self.details_line_count = line_count;
        self.details_message_offsets = message_offsets;
        self.clamp_details_scroll();
    }

    pub fn page_details_down(&mut self) {
        let rows = self.details_view_rows.saturating_sub(1).max(1);
        self.scroll_details(rows as isize);
    }

    pub fn page_details_up(&mut self) {
        let rows = self.details_view_rows.saturating_sub(1).max(1);
        self.scroll_details(-(rows as isize));
    }

    pub fn scroll_details(&mut self, delta: isize) {
        if delta < 0 {
            self.details_scroll = self.details_scroll.saturating_sub(delta.unsigned_abs());
        } else {
            self.details_scroll = self.details_scroll.saturating_add(delta as usize);
        }
        self.clamp_details_scroll();
    }

    pub fn jump_details_message(&mut self, delta: isize) {
        if self.details_message_offsets.is_empty() {
            return;
        }
        if delta > 0 {
            self.details_scroll = self
                .details_message_offsets
                .iter()
                .copied()
                .find(|offset| *offset > self.details_scroll)
                .unwrap_or_else(|| self.details_max_scroll());
        } else {
            let before = self.details_scroll.saturating_sub(1);
            self.details_scroll = self
                .details_message_offsets
                .iter()
                .rev()
                .copied()
                .find(|offset| *offset <= before)
                .unwrap_or(0);
        }
        self.clamp_details_scroll();
    }

    pub fn details_to_top(&mut self) {
        self.details_scroll = 0;
    }

    pub fn details_to_bottom(&mut self) {
        self.details_scroll = self.details_max_scroll();
    }

    pub fn toggle_details_compact(&mut self) {
        self.details_compact = !self.details_compact;
        self.reset_details_scroll();
    }

    pub fn toggle_details_compact_wrap(&mut self) {
        self.details_compact_wrap = !self.details_compact_wrap;
        self.reset_details_scroll();
        self.status = if self.details_compact_wrap {
            "Compact details wrap enabled".to_string()
        } else {
            "Compact details wrap disabled".to_string()
        };
    }

    pub fn cycle_provider(&mut self) {
        self.provider_filter = match self.provider_filter {
            None => Some(ProviderId::Codex),
            Some(current) => {
                let index = ProviderId::ALL
                    .iter()
                    .position(|provider| *provider == current)
                    .unwrap_or(0);
                ProviderId::ALL.get(index + 1).copied()
            }
        };
        self.selected = 0;
        self.session_scroll = 0;
        self.load_selected_messages();
    }

    pub fn cycle_provider_async(&mut self) {
        if self.data_sender.is_none() {
            self.cycle_provider();
            return;
        }
        self.provider_filter = match self.provider_filter {
            None => Some(ProviderId::Codex),
            Some(current) => {
                let index = ProviderId::ALL
                    .iter()
                    .position(|provider| *provider == current)
                    .unwrap_or(0);
                ProviderId::ALL.get(index + 1).copied()
            }
        };
        self.selected = 0;
        self.session_scroll = 0;
        self.request_selected_messages_async();
    }

    pub fn cycle_target(&mut self) {
        let mut ids = vec![None];
        ids.extend(self.targets.iter().map(|target| Some(target.id.clone())));
        let current = ids
            .iter()
            .position(|id| *id == self.target_filter)
            .unwrap_or(0);
        self.target_filter = ids[(current + 1) % ids.len()].clone();
        self.selected = 0;
        self.session_scroll = 0;
        self.load_selected_messages();
    }

    pub fn cycle_target_async(&mut self) {
        if self.data_sender.is_none() {
            self.cycle_target();
            return;
        }
        let mut ids = vec![None];
        ids.extend(self.targets.iter().map(|target| Some(target.id.clone())));
        let current = ids
            .iter()
            .position(|id| *id == self.target_filter)
            .unwrap_or(0);
        self.target_filter = ids[(current + 1) % ids.len()].clone();
        self.selected = 0;
        self.session_scroll = 0;
        self.request_selected_messages_async();
    }

    pub fn toggle_selected_for_delete(&mut self) {
        if let Some(key) = self.selected_key()
            && !self.selected_for_delete.insert(key.clone())
        {
            self.selected_for_delete.remove(&key);
        }
    }

    pub fn begin_delete(&mut self) {
        if self.selected_for_delete.is_empty()
            && let Some(key) = self.selected_key()
        {
            self.selected_for_delete.insert(key);
        }
        if !self.selected_for_delete.is_empty() {
            self.delete_preview = self
                .sessions
                .iter()
                .filter(|session| self.selected_for_delete.contains(&session_key(session)))
                .map(delete_preview_item)
                .collect();
            self.previous_mode = self.mode;
            self.mode = Mode::ConfirmDelete;
        }
    }

    pub fn begin_small_session_cleanup(&mut self) {
        let mut candidates = Vec::new();
        let mut load_errors = 0usize;
        let mut load_cache = scanner::CleanupLoadCache::default();

        for session in &self.sessions {
            let messages =
                match scanner::load_messages_for_cleanup(&self.targets, session, &mut load_cache) {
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

        if candidates.is_empty() {
            self.status = if load_errors == 0 {
                "No small sessions found".to_string()
            } else {
                format!("No small sessions found; skipped {load_errors} unreadable")
            };
            return;
        }

        let count = candidates.len();
        self.selected_for_delete.clear();
        self.delete_preview.clear();
        for (key, preview) in candidates {
            self.selected_for_delete.insert(key);
            self.delete_preview.push(preview);
        }
        self.previous_mode = self.mode;
        self.mode = Mode::ConfirmDelete;
        self.status = if load_errors == 0 {
            format!("Marked {count} small sessions")
        } else {
            format!("Marked {count} small sessions; skipped {load_errors} unreadable")
        };
    }

    pub fn begin_small_session_cleanup_async(&mut self) {
        if self.data_sender.is_none() {
            self.begin_small_session_cleanup();
            return;
        }
        self.cleanup_request = self.cleanup_request.saturating_add(1);
        if self.enqueue(DataCommand::Cleanup {
            request_id: self.cleanup_request,
            targets: self.targets.clone(),
            sessions: self.sessions.clone(),
        }) {
            self.status = "Scanning small sessions...".to_string();
        }
    }

    pub fn cancel_delete(&mut self) {
        self.delete_preview.clear();
        self.mode = Mode::Sessions;
    }

    pub fn confirm_delete(&mut self) {
        let requests: Vec<DeleteSessionRequest> = self
            .sessions
            .iter()
            .filter(|session| self.selected_for_delete.contains(&session_key(session)))
            .map(|session| DeleteSessionRequest {
                target_id: session.target_id.clone(),
                provider_id: session.provider_id,
                session_id: session.session_id.clone(),
                source: session.source.clone(),
            })
            .collect();
        self.outcomes = scanner::delete_sessions(&self.targets, &requests);
        let successful_keys = self
            .outcomes
            .iter()
            .filter(|outcome| outcome.success)
            .map(outcome_key)
            .collect::<HashSet<_>>();
        let successes = self
            .outcomes
            .iter()
            .filter(|outcome| outcome.success)
            .count();
        let failures = self.outcomes.len().saturating_sub(successes);
        let failure_details = self
            .outcomes
            .iter()
            .filter_map(|outcome| {
                outcome.error.as_ref().map(|error| {
                    format!(
                        "{}:{}:{} {error}",
                        outcome.target_id, outcome.provider_id, outcome.session_id
                    )
                })
            })
            .take(2)
            .collect::<Vec<_>>()
            .join(" | ");
        self.selected_for_delete.clear();
        self.delete_preview.clear();
        self.mode = Mode::Sessions;
        self.refresh();
        let remaining = self
            .sessions
            .iter()
            .filter(|session| successful_keys.contains(&session_key(session)))
            .map(|session| format!("{}:{}", session.provider_id, session.session_id))
            .collect::<Vec<_>>();
        let verified = successes.saturating_sub(remaining.len());
        self.status = if failure_details.is_empty() && remaining.is_empty() {
            format!("Deleted {successes}; verified {verified}; failed {failures}")
        } else {
            let remaining_details = remaining
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" | ");
            let mut details = Vec::new();
            if !failure_details.is_empty() {
                details.push(format!("failures: {failure_details}"));
            }
            if !remaining_details.is_empty() {
                details.push(format!("remaining: {remaining_details}"));
            }
            format!(
                "Deleted {successes}; verified {verified}; failed {failures}; remaining {}: {}",
                remaining.len(),
                details.join(" | ")
            )
        };
    }

    pub fn confirm_delete_async(&mut self) {
        if self.data_sender.is_none() {
            self.confirm_delete();
            return;
        }
        self.delete_request = self.delete_request.saturating_add(1);
        let requests = self.delete_requests();
        let request_count = requests.len();
        if self.enqueue(DataCommand::Delete {
            request_id: self.delete_request,
            targets: self.targets.clone(),
            requests,
        }) {
            self.status = format!("Deleting {request_count} session(s)...");
            self.mode = Mode::Sessions;
            self.delete_preview.clear();
        }
    }

    fn delete_requests(&self) -> Vec<DeleteSessionRequest> {
        self.sessions
            .iter()
            .filter(|session| self.selected_for_delete.contains(&session_key(session)))
            .map(|session| DeleteSessionRequest {
                target_id: session.target_id.clone(),
                provider_id: session.provider_id,
                session_id: session.session_id.clone(),
                source: session.source.clone(),
            })
            .collect()
    }

    fn apply_delete_result(&mut self, outcomes: Vec<DeleteSessionOutcome>) {
        self.outcomes = outcomes;
        let successful_keys = self
            .outcomes
            .iter()
            .filter(|outcome| outcome.success)
            .map(outcome_key)
            .collect::<HashSet<_>>();
        let successes = self
            .outcomes
            .iter()
            .filter(|outcome| outcome.success)
            .count();
        let failures = self.outcomes.len().saturating_sub(successes);
        let failure_details = self
            .outcomes
            .iter()
            .filter_map(|outcome| {
                outcome.error.as_ref().map(|error| {
                    format!(
                        "{}:{}:{} {error}",
                        outcome.target_id, outcome.provider_id, outcome.session_id
                    )
                })
            })
            .take(2)
            .collect::<Vec<_>>()
            .join(" | ");
        self.selected_for_delete.clear();
        self.delete_preview.clear();
        self.sessions
            .retain(|session| !successful_keys.contains(&session_key(session)));
        self.sort_and_clamp_after_scan();
        self.request_selected_messages_async();
        let remaining = self
            .sessions
            .iter()
            .filter(|session| successful_keys.contains(&session_key(session)))
            .map(|session| format!("{}:{}", session.provider_id, session.session_id))
            .collect::<Vec<_>>();
        let verified = successes.saturating_sub(remaining.len());
        self.status = if failure_details.is_empty() && remaining.is_empty() {
            format!("Deleted {successes}; verified {verified}; failed {failures}")
        } else {
            let remaining_details = remaining
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" | ");
            let mut details = Vec::new();
            if !failure_details.is_empty() {
                details.push(format!("failures: {failure_details}"));
            }
            if !remaining_details.is_empty() {
                details.push(format!("remaining: {remaining_details}"));
            }
            format!(
                "Deleted {successes}; verified {verified}; failed {failures}; remaining {}: {}",
                remaining.len(),
                details.join(" | ")
            )
        };
        self.refresh_async();
    }

    fn apply_cleanup_result(
        &mut self,
        candidates: Vec<(String, DeletePreviewItem)>,
        load_errors: usize,
    ) {
        if candidates.is_empty() {
            self.status = if load_errors == 0 {
                "No small sessions found".to_string()
            } else {
                format!("No small sessions found; skipped {load_errors} unreadable")
            };
            return;
        }

        let count = candidates.len();
        self.selected_for_delete.clear();
        self.delete_preview.clear();
        for (key, preview) in candidates {
            self.selected_for_delete.insert(key);
            self.delete_preview.push(preview);
        }
        self.previous_mode = self.mode;
        self.mode = Mode::ConfirmDelete;
        self.status = if load_errors == 0 {
            format!("Marked {count} small sessions")
        } else {
            format!("Marked {count} small sessions; skipped {load_errors} unreadable")
        };
    }

    pub fn open_resume(&mut self) {
        let Some(session) = self.selected_session() else {
            self.status = "No session selected".to_string();
            return;
        };
        let Some(command) = session.resume_command.as_deref() else {
            self.status = "Selected provider does not expose a resume command".to_string();
            return;
        };
        let target_id = session.target_id.clone();
        let command = command.to_string();

        self.resume_command = Some(if target_id == "local" {
            command
        } else if let Some(remote) = self
            .config
            .remotes
            .iter()
            .find(|remote| remote.id() == target_id)
        {
            format!("ssh {} {}", remote.ssh_target, quote_shell_arg(&command))
        } else {
            command
        });
        self.previous_mode = self.mode;
        self.mode = Mode::Resume;
    }

    pub fn close_resume(&mut self) {
        self.resume_command = None;
        self.mode = Mode::Sessions;
    }

    pub fn export_selected_markdown(&mut self) -> Result<()> {
        let session = self
            .selected_session()
            .cloned()
            .ok_or_else(|| eyre!("No session selected"))?;
        let messages = scanner::load_messages(&self.targets, &session)?;
        let dir = export_dir();
        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create export dir {}", dir.display()))?;
        let file_name = format!(
            "{}-{}-{}.md",
            OffsetDateTime::now_utc().unix_timestamp(),
            session.provider_id.as_str(),
            sanitize_file_stem(&session.session_id)
        );
        let path = dir.join(file_name);
        let markdown = render_markdown_export(&session, &messages);
        fs::write(&path, markdown)
            .with_context(|| format!("Failed to write export {}", path.display()))?;
        self.status = format!("Exported {}", path.display());
        Ok(())
    }

    pub fn export_selected_markdown_async(&mut self) {
        if self.data_sender.is_none() {
            if let Err(error) = self.export_selected_markdown() {
                self.status = format!("Export failed: {error}");
            }
            return;
        }
        let Some(session) = self.selected_session().cloned() else {
            self.status = "No session selected".to_string();
            return;
        };
        self.export_request = self.export_request.saturating_add(1);
        if self.enqueue(DataCommand::Export {
            request_id: self.export_request,
            targets: self.targets.clone(),
            session,
        }) {
            self.status = "Exporting selected session...".to_string();
        }
    }

    pub fn load_selected_messages(&mut self) {
        let Some(session) = self.selected_session().cloned() else {
            self.messages.clear();
            self.reset_details_scroll();
            return;
        };
        match scanner::load_messages(&self.targets, &session) {
            Ok(messages) => {
                self.messages = messages;
                self.reset_details_scroll();
                self.status = "Messages loaded".to_string();
            }
            Err(error) => {
                self.messages.clear();
                self.reset_details_scroll();
                self.status = format!("Failed to load messages: {error}");
            }
        }
    }

    pub fn request_selected_messages_async(&mut self) {
        if self.data_sender.is_none() {
            self.load_selected_messages();
            return;
        }
        let Some(session) = self.selected_session().cloned() else {
            self.messages.clear();
            self.reset_details_scroll();
            return;
        };
        let key = session_key(&session);
        self.messages.clear();
        self.reset_details_scroll();
        if self.message_load_in_flight {
            self.message_reload_pending = true;
            self.status = format!("Loading messages for {key}...");
            return;
        }
        self.enqueue_message_load(session, key);
    }

    fn enqueue_message_load(&mut self, session: SessionMeta, key: String) {
        self.message_request = self.message_request.saturating_add(1);
        if self.enqueue(DataCommand::LoadMessages {
            request_id: self.message_request,
            targets: self.targets.clone(),
            session,
        }) {
            self.message_load_in_flight = true;
            self.status = format!("Loading messages for {key}...");
        }
    }

    pub fn open_targets(&mut self) {
        self.mode = Mode::Targets;
        self.target_selected = self
            .target_selected
            .min(self.config.remotes.len().saturating_sub(1));
    }

    pub fn new_target(&mut self) {
        self.target_form = TargetForm::new();
        self.mode = Mode::TargetEdit;
    }

    pub fn edit_target(&mut self) {
        if let Some(target) = self.config.remotes.get(self.target_selected) {
            self.target_form = TargetForm::from_config(self.target_selected, target);
            self.mode = Mode::TargetEdit;
        }
    }

    pub fn delete_target(&mut self) -> Result<()> {
        if self.target_selected < self.config.remotes.len() {
            self.config.remotes.remove(self.target_selected);
            config::save_config(&self.config)?;
            self.target_selected = self
                .target_selected
                .min(self.config.remotes.len().saturating_sub(1));
            self.refresh();
        }
        Ok(())
    }

    pub fn delete_target_async(&mut self) {
        if self.data_sender.is_none() {
            if let Err(error) = self.delete_target() {
                self.status = format!("Failed to delete target: {error}");
            }
            return;
        }
        if self.target_selected < self.config.remotes.len() {
            self.config.remotes.remove(self.target_selected);
            self.target_selected = self
                .target_selected
                .min(self.config.remotes.len().saturating_sub(1));
            self.config_request = self.config_request.saturating_add(1);
            if self.enqueue(DataCommand::SaveConfig {
                request_id: self.config_request,
                config: self.config.clone(),
            }) {
                self.status = "Saving target configuration...".to_string();
            } else {
                match config::save_config(&self.config) {
                    Ok(()) => {
                        self.status = "Target configuration saved".to_string();
                        self.refresh_async();
                    }
                    Err(error) => {
                        self.status = format!("Failed to save target configuration: {error}");
                    }
                }
            }
        }
    }

    pub fn save_target_form(&mut self) -> Result<()> {
        if self.target_form.name.as_str().trim().is_empty()
            || self.target_form.ssh_target.as_str().trim().is_empty()
        {
            self.status = "Target name and SSH target are required".to_string();
            return Ok(());
        }
        let target = RemoteTargetConfig {
            name: self.target_form.name.as_str().trim().to_string(),
            ssh_target: self.target_form.ssh_target.as_str().trim().to_string(),
            enabled_providers: ProviderId::ALL.to_vec(),
            path_overrides: self.target_form.path_overrides_map(),
        };
        if let Some(index) = self.target_form.editing_index {
            if let Some(slot) = self.config.remotes.get_mut(index) {
                *slot = target;
            }
        } else {
            self.config.remotes.push(target);
        }
        config::save_config(&self.config)?;
        self.mode = Mode::Targets;
        self.refresh();
        Ok(())
    }

    pub fn save_target_form_async(&mut self) {
        if self.data_sender.is_none() {
            if let Err(error) = self.save_target_form() {
                self.status = format!("Failed to save target: {error}");
            }
            return;
        }
        if self.target_form.name.as_str().trim().is_empty()
            || self.target_form.ssh_target.as_str().trim().is_empty()
        {
            self.status = "Target name and SSH target are required".to_string();
            return;
        }
        let target = RemoteTargetConfig {
            name: self.target_form.name.as_str().trim().to_string(),
            ssh_target: self.target_form.ssh_target.as_str().trim().to_string(),
            enabled_providers: ProviderId::ALL.to_vec(),
            path_overrides: self.target_form.path_overrides_map(),
        };
        if let Some(index) = self.target_form.editing_index {
            if let Some(slot) = self.config.remotes.get_mut(index) {
                *slot = target;
            }
        } else {
            self.config.remotes.push(target);
        }
        self.mode = Mode::Targets;
        self.config_request = self.config_request.saturating_add(1);
        if self.enqueue(DataCommand::SaveConfig {
            request_id: self.config_request,
            config: self.config.clone(),
        }) {
            self.status = "Saving target configuration...".to_string();
        } else {
            match config::save_config(&self.config) {
                Ok(()) => {
                    self.status = "Target configuration saved".to_string();
                    self.refresh_async();
                }
                Err(error) => {
                    self.status = format!("Failed to save target configuration: {error}");
                }
            }
        }
    }

    pub fn apply_data_event(&mut self, event: DataEvent) {
        match event {
            DataEvent::LocalScanFinished {
                generation,
                target,
                sessions,
            } => {
                if generation != self.remote_scan.generation {
                    return;
                }
                self.replace_target(target);
                self.sessions
                    .retain(|session| session.target_id.as_str() != "local");
                self.sessions.extend(sessions);
                self.remote_scan.pending = self.remote_scan.pending.saturating_sub(1);
                self.sort_and_clamp_after_scan();
                self.request_selected_messages_async();
                self.status = self.remote_scan_status();
            }
            DataEvent::RemoteScan(event) => {
                if remote_scan_event_generation(&event) != self.remote_scan.generation {
                    return;
                }
                let mut status = None;
                self.apply_scan_event(event, &mut status);
                self.sort_and_clamp_after_scan();
                self.status = status.unwrap_or_else(|| self.remote_scan_status());
                if self.messages.is_empty() {
                    self.request_selected_messages_async();
                }
            }
            DataEvent::MessagesLoaded {
                request_id,
                key,
                result,
            } => {
                if request_id != self.message_request {
                    return;
                }
                self.message_load_in_flight = false;
                if self.selected_key().as_deref() == Some(&key) {
                    match result {
                        Ok(messages) => {
                            self.messages = messages;
                            self.reset_details_scroll();
                            self.status = "Messages loaded".to_string();
                        }
                        Err(error) => {
                            self.messages.clear();
                            self.reset_details_scroll();
                            self.status = format!("Failed to load messages: {error}");
                        }
                    }
                }
                if self.message_reload_pending {
                    self.message_reload_pending = false;
                    self.request_selected_messages_async();
                }
            }
            DataEvent::CleanupFinished {
                request_id,
                candidates,
                load_errors,
            } => {
                if request_id != self.cleanup_request {
                    return;
                }
                self.apply_cleanup_result(candidates, load_errors);
            }
            DataEvent::DeleteFinished {
                request_id,
                outcomes,
            } => {
                if request_id != self.delete_request {
                    return;
                }
                self.apply_delete_result(outcomes);
            }
            DataEvent::ExportFinished { request_id, result } => {
                if request_id != self.export_request {
                    return;
                }
                self.status = match result {
                    Ok(path) => format!("Exported {path}"),
                    Err(error) => format!("Export failed: {error}"),
                };
            }
            DataEvent::ConfigSaved { request_id, result } => {
                if request_id != self.config_request {
                    return;
                }
                match result {
                    Ok(()) => {
                        self.status = "Target configuration saved".to_string();
                        self.refresh_async();
                    }
                    Err(error) => {
                        self.status = format!("Failed to save target configuration: {error}");
                    }
                }
            }
        }
    }
}

impl App {
    fn clamp_session_scroll(&mut self, visible_items: usize) {
        let len = self.filtered_sessions().len();
        if len == 0 {
            self.session_scroll = 0;
            return;
        }
        let visible_items = visible_items.max(1);
        if self.selected < self.session_scroll {
            self.session_scroll = self.selected;
        }
        if self.selected >= self.session_scroll.saturating_add(visible_items) {
            self.session_scroll = self
                .selected
                .saturating_add(1)
                .saturating_sub(visible_items);
        }
        self.session_scroll = self.session_scroll.min(len.saturating_sub(visible_items));
    }

    fn reset_details_scroll(&mut self) {
        self.details_scroll = 0;
        self.details_line_count = 0;
        self.details_message_offsets.clear();
    }

    fn clamp_details_scroll(&mut self) {
        self.details_scroll = self.details_scroll.min(self.details_max_scroll());
    }

    fn details_max_scroll(&self) -> usize {
        self.details_line_count
            .saturating_sub(self.details_view_rows.max(1))
    }
}

pub fn session_key(session: &SessionMeta) -> String {
    format!(
        "{}:{}:{}",
        session.target_id,
        session.provider_id.as_str(),
        session.session_id
    )
}

fn outcome_key(outcome: &DeleteSessionOutcome) -> String {
    format!(
        "{}:{}:{}",
        outcome.target_id,
        outcome.provider_id.as_str(),
        outcome.session_id
    )
}

fn delete_preview_item(session: &SessionMeta) -> DeletePreviewItem {
    delete_preview_item_with_reason(session, None)
}

pub(crate) fn delete_preview_item_with_reason(
    session: &SessionMeta,
    reason: Option<String>,
) -> DeletePreviewItem {
    let surface = match &session.source {
        SessionSource::File { .. } => DeleteSurface::File,
        SessionSource::Directory { .. } => DeleteSurface::Directory,
        SessionSource::SQLite { .. } => DeleteSurface::SQLite,
    };
    DeletePreviewItem {
        target_name: session.target_name.clone(),
        provider_id: session.provider_id,
        session_id: session.session_id.clone(),
        title: session.title.clone(),
        source_path: session.source.display_path().to_string(),
        surface,
        reason,
    }
}

fn empty_path_overrides() -> Vec<(ProviderId, TextInput)> {
    ProviderId::ALL
        .into_iter()
        .map(|provider| (provider, TextInput::new()))
        .collect()
}

fn quote_shell_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub(crate) fn export_dir() -> PathBuf {
    dirs::download_dir()
        .unwrap_or_else(|| {
            config::config_path()
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        })
        .join("agent-session-manager")
}

pub(crate) fn sanitize_file_stem(value: &str) -> String {
    let mut sanitized = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    sanitized.truncate(80);
    if sanitized.is_empty() {
        "session".to_string()
    } else {
        sanitized
    }
}

pub(crate) fn render_markdown_export(session: &SessionMeta, messages: &[SessionMessage]) -> String {
    let title = session
        .title
        .as_deref()
        .unwrap_or(session.session_id.as_str());
    let mut output = String::new();
    output.push_str(&format!("# {title}\n\n"));
    output.push_str(&format!("- Target: {}\n", session.target_name));
    output.push_str(&format!("- Provider: {}\n", session.provider_id.label()));
    output.push_str(&format!("- Session ID: `{}`\n", session.session_id));
    output.push_str(&format!("- Source: `{}`\n", session.source.display_path()));
    if let Some(project_dir) = &session.project_dir {
        output.push_str(&format!("- Project: `{project_dir}`\n"));
    }
    if let Some(created_at) = session.created_at {
        output.push_str(&format!("- Created: `{created_at}`\n"));
    }
    if let Some(last_active_at) = session.last_active_at {
        output.push_str(&format!("- Last active: `{last_active_at}`\n"));
    }
    output.push_str("\n## Messages\n\n");
    for message in messages {
        output.push_str(&format!("### {}\n\n", message.role));
        if let Some(ts) = message.ts {
            output.push_str(&format!("`{ts}`\n\n"));
        }
        output.push_str(message.content.trim());
        output.push_str("\n\n");
    }
    output
}

fn remote_provider_count(remote: &RemoteTargetConfig) -> usize {
    if remote.enabled_providers.is_empty() {
        ProviderId::ALL.len()
    } else {
        remote.enabled_providers.len()
    }
}

fn remote_scan_event_generation(event: &RemoteScanEvent) -> u64 {
    match event {
        RemoteScanEvent::Started { generation, .. }
        | RemoteScanEvent::Connected { generation, .. }
        | RemoteScanEvent::ProviderStarted { generation, .. }
        | RemoteScanEvent::ProviderFinished { generation, .. }
        | RemoteScanEvent::Failed { generation, .. } => *generation,
    }
}

fn provider_scan_key(target_id: &str, provider_id: ProviderId) -> String {
    format!("{}:{}", target_id, provider_id.as_str())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::storage::{LocalStore, Store};

    fn remote_with_overrides() -> RemoteTargetConfig {
        let mut path_overrides = BTreeMap::new();
        path_overrides.insert("open-code".to_string(), "/data/opencode".to_string());
        path_overrides.insert("claude".to_string(), "/data/claude".to_string());
        RemoteTargetConfig {
            name: "box".to_string(),
            ssh_target: "box".to_string(),
            enabled_providers: ProviderId::ALL.to_vec(),
            path_overrides,
        }
    }

    fn session(source: SessionSource) -> SessionMeta {
        SessionMeta {
            target_id: "local".to_string(),
            target_name: "Local".to_string(),
            provider_id: ProviderId::Codex,
            session_id: "session-1".to_string(),
            title: Some("Title".to_string()),
            summary: None,
            project_dir: Some("/work".to_string()),
            created_at: Some(1),
            last_active_at: Some(2),
            source,
            resume_command: Some("codex resume session-1".to_string()),
        }
    }

    fn cleanup_test_app(session: SessionMeta, store: Store) -> App {
        App {
            config: AppConfig::default(),
            targets: vec![TargetRuntime {
                id: "local".to_string(),
                name: "Local".to_string(),
                store,
                enabled_providers: ProviderId::ALL.to_vec(),
                path_overrides: Vec::new(),
            }],
            sessions: vec![session],
            messages: Vec::new(),
            outcomes: Vec::new(),
            delete_preview: Vec::new(),
            resume_command: None,
            selected: 0,
            session_scroll: 0,
            target_selected: 0,
            target_filter: None,
            provider_filter: None,
            search: TextInput::new(),
            details_scroll: 0,
            details_compact: true,
            details_compact_wrap: false,
            details_view_rows: 1,
            details_line_count: 0,
            details_message_offsets: Vec::new(),
            selected_for_delete: HashSet::new(),
            mode: Mode::Sessions,
            previous_mode: Mode::Sessions,
            status: String::new(),
            should_quit: false,
            target_form: TargetForm::new(),
            remote_scan: RemoteScanState::default(),
            message_request: 0,
            message_load_in_flight: false,
            message_reload_pending: false,
            cleanup_request: 0,
            delete_request: 0,
            export_request: 0,
            config_request: 0,
            data_sender: None,
        }
    }

    #[test]
    fn target_form_round_trips_path_overrides() {
        let form = TargetForm::from_config(0, &remote_with_overrides());
        let overrides = form.path_overrides_map();

        assert_eq!(
            overrides.get("opencode"),
            Some(&"/data/opencode".to_string())
        );
        assert_eq!(overrides.get("claude"), Some(&"/data/claude".to_string()));
        assert!(!overrides.contains_key("codex"));
    }

    #[test]
    fn markdown_export_contains_metadata_and_messages() {
        let markdown = render_markdown_export(
            &session(SessionSource::File {
                path: "/tmp/session.jsonl".to_string(),
            }),
            &[SessionMessage {
                role: "user".to_string(),
                content: "hello".to_string(),
                ts: Some(3),
            }],
        );

        assert!(markdown.contains("# Title"));
        assert!(markdown.contains("- Provider: Codex"));
        assert!(markdown.contains("### user"));
        assert!(markdown.contains("hello"));
    }

    #[test]
    fn small_session_cleanup_marks_candidates_and_opens_preview() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("tiny.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"timestamp\":\"2026-03-06T21:50:12Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Hello\"}}\n",
                "{\"timestamp\":\"2026-03-06T21:50:13Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"Hi\"}}\n"
            ),
        )
        .expect("write tiny session");
        let mut session = session(SessionSource::File {
            path: path.display().to_string(),
        });
        session.session_id = "tiny".to_string();
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(session, store);

        app.begin_small_session_cleanup();

        assert_eq!(app.mode, Mode::ConfirmDelete);
        assert_eq!(app.delete_preview.len(), 1);
        assert_eq!(
            app.delete_preview[0].reason.as_deref(),
            Some("1 prompt, 2 messages, 7 chars")
        );
        assert!(app.selected_for_delete.contains("local:codex:tiny"));
        assert!(app.status.contains("Marked 1 small sessions"));
    }

    #[test]
    fn small_session_cleanup_skips_unreadable_sessions() {
        let temp = tempdir().expect("tempdir");
        let mut session = session(SessionSource::File {
            path: temp.path().join("missing.jsonl").display().to_string(),
        });
        session.session_id = "missing".to_string();
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(session, store);

        app.begin_small_session_cleanup();

        assert_eq!(app.mode, Mode::Sessions);
        assert!(app.delete_preview.is_empty());
        assert!(app.selected_for_delete.is_empty());
        assert_eq!(app.status, "No small sessions found; skipped 1 unreadable");
    }

    #[test]
    fn session_scroll_tracks_visible_window() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "missing-0.jsonl".to_string(),
            }),
            store,
        );
        app.sessions = (0..6)
            .map(|index| {
                let mut session = session(SessionSource::File {
                    path: format!("missing-{index}.jsonl"),
                });
                session.session_id = format!("session-{index}");
                session.title = Some(format!("Session {index}"));
                session
            })
            .collect();

        app.selected = 0;
        app.ensure_selected_session_visible(2);
        assert_eq!(app.session_scroll, 0);

        app.selected = 4;
        app.ensure_selected_session_visible(2);
        assert_eq!(app.session_scroll, 3);

        app.selected = 5;
        app.ensure_selected_session_visible(2);
        assert_eq!(app.session_scroll, 4);
    }

    #[test]
    fn details_paging_and_message_jumps_follow_viewport() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "missing-0.jsonl".to_string(),
            }),
            store,
        );
        app.details_scroll = 7;
        app.details_view_rows = 5;
        app.details_line_count = 30;
        app.details_message_offsets = vec![0, 4, 11, 18];

        app.page_details_down();
        assert_eq!(app.details_scroll, 11);

        app.page_details_up();
        assert_eq!(app.details_scroll, 7);

        app.jump_details_message(1);
        assert_eq!(app.details_scroll, 11);

        app.jump_details_message(-1);
        assert_eq!(app.details_scroll, 4);

        app.details_to_top();
        assert_eq!(app.details_scroll, 0);

        app.details_to_bottom();
        assert_eq!(app.details_scroll, 25);
    }

    #[test]
    fn compact_details_toggle_resets_scroll_and_clears_offsets() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "missing-0.jsonl".to_string(),
            }),
            store,
        );
        app.details_scroll = 9;
        app.details_line_count = 18;
        app.details_message_offsets = vec![0, 5];

        app.toggle_details_compact();

        assert!(!app.details_compact);
        assert_eq!(app.details_scroll, 0);
        assert_eq!(app.details_line_count, 0);
        assert!(app.details_message_offsets.is_empty());
    }

    #[test]
    fn remote_scan_provider_finished_merges_target_sessions_and_sorts() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "local.jsonl".to_string(),
            }),
            store,
        );
        app.config.remotes = vec![remote_with_overrides()];
        app.remote_scan.generation = 7;
        app.remote_scan.total = 1;
        app.remote_scan.pending = 1;
        app.targets.push(scanner::build_remote_placeholder(
            &app.config.remotes[0],
            "pending",
        ));

        let mut remote_session = session(SessionSource::File {
            path: "/data/remote.jsonl".to_string(),
        });
        remote_session.target_id = "remote:box".to_string();
        remote_session.target_name = "box".to_string();
        remote_session.session_id = "remote-session".to_string();
        remote_session.last_active_at = Some(99);

        let target = TargetRuntime {
            id: "remote:box".to_string(),
            name: "box".to_string(),
            store: Store::Local(LocalStore::new(temp.path().to_path_buf())),
            enabled_providers: ProviderId::ALL.to_vec(),
            path_overrides: Vec::new(),
        };
        let mut status = None;
        app.apply_scan_event(
            RemoteScanEvent::Connected {
                generation: 7,
                target,
            },
            &mut status,
        );
        app.apply_scan_event(
            RemoteScanEvent::ProviderFinished {
                generation: 7,
                target_id: "remote:box".to_string(),
                target_name: "box".to_string(),
                provider_id: ProviderId::Codex,
                sessions: vec![remote_session],
            },
            &mut status,
        );
        app.sort_and_clamp_after_scan();

        assert_eq!(app.remote_scan.pending, 0);
        assert_eq!(app.targets[1].name, "box");
        assert_eq!(app.sessions[0].session_id, "remote-session");
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(
            status.as_deref(),
            Some("Loaded 1 Codex sessions from box (1/1)")
        );
    }

    #[test]
    fn remote_scan_provider_finished_replaces_only_that_provider() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "local.jsonl".to_string(),
            }),
            store,
        );
        app.remote_scan.generation = 8;
        app.remote_scan.total = 2;
        app.remote_scan.pending = 2;

        let mut codex_session = session(SessionSource::File {
            path: "/data/codex.jsonl".to_string(),
        });
        codex_session.target_id = "remote:box".to_string();
        codex_session.target_name = "box".to_string();
        codex_session.provider_id = ProviderId::Codex;
        codex_session.session_id = "codex-old".to_string();

        let mut claude_session = codex_session.clone();
        claude_session.provider_id = ProviderId::Claude;
        claude_session.session_id = "claude-old".to_string();
        app.sessions.extend([codex_session, claude_session]);

        let mut replacement = session(SessionSource::File {
            path: "/data/codex-new.jsonl".to_string(),
        });
        replacement.target_id = "remote:box".to_string();
        replacement.target_name = "box".to_string();
        replacement.provider_id = ProviderId::Codex;
        replacement.session_id = "codex-new".to_string();

        let mut status = None;
        app.apply_scan_event(
            RemoteScanEvent::ProviderFinished {
                generation: 8,
                target_id: "remote:box".to_string(),
                target_name: "box".to_string(),
                provider_id: ProviderId::Codex,
                sessions: vec![replacement],
            },
            &mut status,
        );

        assert_eq!(app.remote_scan.pending, 1);
        assert!(app.sessions.iter().any(|s| s.session_id == "codex-new"));
        assert!(!app.sessions.iter().any(|s| s.session_id == "codex-old"));
        assert!(app.sessions.iter().any(|s| s.session_id == "claude-old"));
    }

    #[test]
    fn remote_scan_ignores_stale_generation() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "local.jsonl".to_string(),
            }),
            store,
        );
        app.remote_scan.generation = 3;
        app.remote_scan.total = 1;
        app.remote_scan.pending = 1;
        let target = TargetRuntime {
            id: "remote:old".to_string(),
            name: "old".to_string(),
            store: Store::Local(LocalStore::new(temp.path().to_path_buf())),
            enabled_providers: ProviderId::ALL.to_vec(),
            path_overrides: Vec::new(),
        };
        let mut status = None;

        app.apply_scan_event(
            RemoteScanEvent::Connected {
                generation: 2,
                target,
            },
            &mut status,
        );

        assert_eq!(app.remote_scan.pending, 1);
        assert_eq!(app.targets.len(), 1);
        assert!(status.is_none());
    }

    #[test]
    fn remote_scan_failure_preserves_local_sessions() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "local.jsonl".to_string(),
            }),
            store,
        );
        app.config.remotes = vec![remote_with_overrides()];
        app.remote_scan.generation = 4;
        app.remote_scan.total = 1;
        app.remote_scan.pending = 1;
        app.targets.push(scanner::build_remote_placeholder(
            &app.config.remotes[0],
            "pending",
        ));
        let mut status = None;

        app.apply_scan_event(
            RemoteScanEvent::Failed {
                generation: 4,
                target_id: "remote:box".to_string(),
                target_name: "box".to_string(),
                error: "timeout".to_string(),
                pending_count: 1,
            },
            &mut status,
        );

        assert_eq!(app.remote_scan.pending, 0);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.targets[1].id, "remote:box");
        assert_eq!(app.targets[1].name, "box (failed)");
        assert_eq!(status.as_deref(), Some("Remote box failed: timeout"));
    }

    #[test]
    fn async_message_result_ignores_stale_request() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "missing-0.jsonl".to_string(),
            }),
            store,
        );
        app.message_request = 2;

        app.apply_data_event(DataEvent::MessagesLoaded {
            request_id: 1,
            key: "local:codex:session-1".to_string(),
            result: Ok(vec![SessionMessage {
                role: "user".to_string(),
                content: "stale".to_string(),
                ts: None,
            }]),
        });

        assert!(app.messages.is_empty());
    }

    #[test]
    fn async_message_loads_coalesce_while_request_is_in_flight() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut first = session(SessionSource::File {
            path: "first.jsonl".to_string(),
        });
        first.session_id = "first".to_string();
        let mut second = first.clone();
        second.session_id = "second".to_string();
        second.title = Some("Second".to_string());
        second.source = SessionSource::File {
            path: "second.jsonl".to_string(),
        };
        let mut app = cleanup_test_app(first, store);
        app.sessions.push(second);
        let first_key = session_key(&app.sessions[0]);
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        app.data_sender = Some(sender);

        app.request_selected_messages_async();
        app.move_selection_async(1);

        assert!(app.message_load_in_flight);
        assert!(app.message_reload_pending);
        match receiver.try_recv().expect("first load command") {
            DataCommand::LoadMessages {
                request_id,
                session,
                ..
            } => {
                assert_eq!(request_id, 1);
                assert_eq!(session.session_id, "first");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(receiver.try_recv().is_err());

        app.apply_data_event(DataEvent::MessagesLoaded {
            request_id: 1,
            key: first_key,
            result: Ok(vec![SessionMessage {
                role: "user".to_string(),
                content: "stale selection".to_string(),
                ts: None,
            }]),
        });

        assert!(app.messages.is_empty());
        assert!(app.message_load_in_flight);
        assert!(!app.message_reload_pending);
        match receiver.try_recv().expect("coalesced load command") {
            DataCommand::LoadMessages {
                request_id,
                session,
                ..
            } => {
                assert_eq!(request_id, 2);
                assert_eq!(session.session_id, "second");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn async_local_scan_ignores_stale_generation() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "local.jsonl".to_string(),
            }),
            store,
        );
        app.remote_scan.generation = 9;
        app.remote_scan.pending = 1;

        let mut stale_session = session(SessionSource::File {
            path: "stale.jsonl".to_string(),
        });
        stale_session.session_id = "stale".to_string();

        app.apply_data_event(DataEvent::LocalScanFinished {
            generation: 8,
            target: TargetRuntime::local(),
            sessions: vec![stale_session],
        });

        assert_eq!(app.remote_scan.pending, 1);
        assert!(
            !app.sessions
                .iter()
                .any(|session| session.session_id == "stale")
        );
    }

    #[test]
    fn async_remote_scan_ignores_stale_generation_without_side_effects() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "local.jsonl".to_string(),
            }),
            store,
        );
        app.remote_scan.generation = 3;
        app.remote_scan.pending = 1;
        app.message_request = 7;
        app.status = "current status".to_string();

        app.apply_data_event(DataEvent::RemoteScan(RemoteScanEvent::Started {
            generation: 2,
            target_id: "remote:old".to_string(),
            target_name: "old".to_string(),
        }));

        assert_eq!(app.remote_scan.pending, 1);
        assert!(app.remote_scan.scanning.is_empty());
        assert_eq!(app.message_request, 7);
        assert_eq!(app.status, "current status");
    }

    #[test]
    fn enqueue_reports_full_background_queue() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "local.jsonl".to_string(),
            }),
            store,
        );
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        sender
            .try_send(DataCommand::Shutdown)
            .expect("seed full channel");
        app.data_sender = Some(sender);

        assert!(!app.enqueue(DataCommand::Shutdown));
        assert_eq!(app.status, "Background queue is full; try again shortly");
    }

    #[test]
    fn start_async_refresh_enqueues_single_generation() {
        let mut app = App::bootstrap(AppConfig::default());
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        app.attach_data_sender(sender);

        app.start_async_refresh();

        assert_eq!(app.remote_scan.generation, 1);
        match receiver.try_recv().expect("refresh command") {
            DataCommand::Refresh { generation, .. } => assert_eq!(generation, 1),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn confirm_delete_async_keeps_preview_when_queue_is_full() {
        let temp = tempdir().expect("tempdir");
        let store = Store::Local(LocalStore::new(temp.path().to_path_buf()));
        let mut app = cleanup_test_app(
            session(SessionSource::File {
                path: "local.jsonl".to_string(),
            }),
            store,
        );
        let key = session_key(&app.sessions[0]);
        app.selected_for_delete.insert(key);
        app.delete_preview
            .push(delete_preview_item(&app.sessions[0]));
        app.mode = Mode::ConfirmDelete;
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        sender
            .try_send(DataCommand::Shutdown)
            .expect("seed full channel");
        app.data_sender = Some(sender);

        app.confirm_delete_async();

        assert_eq!(app.mode, Mode::ConfirmDelete);
        assert_eq!(app.delete_preview.len(), 1);
        assert_eq!(app.status, "Background queue is full; try again shortly");
    }
}
