use std::collections::HashSet;

use color_eyre::eyre::Result;

use crate::config::{self, AppConfig, RemoteTargetConfig};
use crate::models::{
    DeleteSessionOutcome, DeleteSessionRequest, ProviderId, SessionMessage, SessionMeta,
};
use crate::scanner::{self, TargetRuntime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Sessions,
    Search,
    ConfirmDelete,
    Targets,
    TargetEdit,
}

#[derive(Debug, Clone)]
pub struct TargetForm {
    pub editing_index: Option<usize>,
    pub field: usize,
    pub name: String,
    pub ssh_target: String,
}

impl TargetForm {
    pub fn new() -> Self {
        Self {
            editing_index: None,
            field: 0,
            name: String::new(),
            ssh_target: String::new(),
        }
    }

    pub fn from_config(index: usize, target: &RemoteTargetConfig) -> Self {
        Self {
            editing_index: Some(index),
            field: 0,
            name: target.name.clone(),
            ssh_target: target.ssh_target.clone(),
        }
    }
}

#[derive(Debug)]
pub struct App {
    pub config: AppConfig,
    pub targets: Vec<TargetRuntime>,
    pub sessions: Vec<SessionMeta>,
    pub messages: Vec<SessionMessage>,
    pub outcomes: Vec<DeleteSessionOutcome>,
    pub selected: usize,
    pub target_selected: usize,
    pub target_filter: Option<String>,
    pub provider_filter: Option<ProviderId>,
    pub search: String,
    pub selected_for_delete: HashSet<String>,
    pub mode: Mode,
    pub previous_mode: Mode,
    pub status: String,
    pub should_quit: bool,
    pub target_form: TargetForm,
}

impl App {
    pub fn load() -> Result<Self> {
        let config = config::load_config()?;
        let targets = scanner::build_targets(&config);
        let mut app = Self {
            config,
            targets,
            sessions: Vec::new(),
            messages: Vec::new(),
            outcomes: Vec::new(),
            selected: 0,
            target_selected: 0,
            target_filter: None,
            provider_filter: None,
            search: String::new(),
            selected_for_delete: HashSet::new(),
            mode: Mode::Sessions,
            previous_mode: Mode::Sessions,
            status: "Ready".to_string(),
            should_quit: false,
            target_form: TargetForm::new(),
        };
        app.refresh();
        Ok(app)
    }

    pub fn refresh(&mut self) {
        self.targets = scanner::build_targets(&self.config);
        self.sessions = scanner::scan_targets(&self.targets);
        self.selected = self
            .selected
            .min(self.filtered_sessions().len().saturating_sub(1));
        self.load_selected_messages();
        self.status = format!("Loaded {} sessions", self.sessions.len());
    }

    pub fn filtered_sessions(&self) -> Vec<&SessionMeta> {
        let search = self.search.to_ascii_lowercase();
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
            self.messages.clear();
            return;
        }
        if delta < 0 {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            self.selected = (self.selected + delta as usize).min(len - 1);
        }
        self.load_selected_messages();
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
        self.load_selected_messages();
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
        self.load_selected_messages();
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
            self.previous_mode = self.mode;
            self.mode = Mode::ConfirmDelete;
        }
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
        self.mode = Mode::Sessions;
        self.refresh();
        self.status = if failure_details.is_empty() {
            format!("Deleted {successes}; failed {failures}")
        } else {
            format!("Deleted {successes}; failed {failures}: {failure_details}")
        };
    }

    pub fn load_selected_messages(&mut self) {
        let Some(session) = self.selected_session().cloned() else {
            self.messages.clear();
            return;
        };
        match scanner::load_messages(&self.targets, &session) {
            Ok(messages) => {
                self.messages = messages;
                self.status = "Messages loaded".to_string();
            }
            Err(error) => {
                self.messages.clear();
                self.status = format!("Failed to load messages: {error}");
            }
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

    pub fn save_target_form(&mut self) -> Result<()> {
        if self.target_form.name.trim().is_empty() || self.target_form.ssh_target.trim().is_empty()
        {
            self.status = "Target name and SSH target are required".to_string();
            return Ok(());
        }
        let target = RemoteTargetConfig {
            name: self.target_form.name.trim().to_string(),
            ssh_target: self.target_form.ssh_target.trim().to_string(),
            enabled_providers: ProviderId::ALL.to_vec(),
            path_overrides: Default::default(),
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
}

pub fn session_key(session: &SessionMeta) -> String {
    format!(
        "{}:{}:{}",
        session.target_id,
        session.provider_id.as_str(),
        session.session_id
    )
}
