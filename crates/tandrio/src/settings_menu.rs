use crate::config::{catalog_is_implicit_only, ProviderCatalog};
use crate::{FollowUpBehavior, RunEditCards, ShowTimestamps, ThemePreference, WorktreePreference};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingId {
    Permission,
    FollowUp,
    StartupModel,
    Threshold,
    RunEdit,
    Timestamps,
    Theme,
    WorktreeMode,
    WorktreeCloneDeps,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsSnapshot {
    pub permission_bypass: bool,
    pub permission_accept_edits: bool,
    pub permission_auto: bool,
    pub workspace_trust: shell::WorkspaceTrust,
    pub follow_up: FollowUpBehavior,
    pub startup_model: StartupWrite,
    pub startup_choices: Vec<StartupWrite>,
    pub threshold: u8,
    pub run_edit: RunEditCards,
    pub show_timestamps: ShowTimestamps,
    pub theme: ThemePreference,
    pub worktree_mode: WorktreePreference,
    pub worktree_clone_deps: bool,
}

impl SettingsSnapshot {
    pub(crate) fn permission_mode(&self) -> shell::PermissionMode {
        shell::PermissionMode::from_flags(
            self.permission_bypass,
            self.permission_accept_edits,
            self.permission_auto,
        )
    }

    pub(crate) fn permission_limited(&self) -> bool {
        let requested = self.permission_mode();
        requested != requested.effective_for_trust(self.workspace_trust)
    }
}

pub fn rows() -> &'static [(&'static str, SettingId)] {
    &[
        ("Permission mode", SettingId::Permission),
        ("Follow-up behavior", SettingId::FollowUp),
        ("Startup model", SettingId::StartupModel),
        ("Auto-compact threshold", SettingId::Threshold),
        ("Run and Edit cards", SettingId::RunEdit),
        ("Timestamps", SettingId::Timestamps),
        ("Theme", SettingId::Theme),
        ("Worktree mode", SettingId::WorktreeMode),
        ("Worktree CoW clone", SettingId::WorktreeCloneDeps),
    ]
}

pub fn group_of(id: SettingId) -> &'static str {
    match id {
        SettingId::Permission | SettingId::FollowUp => "Agent",
        SettingId::StartupModel => "Models",
        SettingId::Threshold => "Compaction",
        SettingId::RunEdit | SettingId::Timestamps | SettingId::Theme => "Appearance",
        SettingId::WorktreeMode | SettingId::WorktreeCloneDeps => "Worktree",
    }
}

pub fn description(id: SettingId) -> &'static str {
    match id {
        SettingId::Permission => "This session only. Shift+Tab cycles modes. See /status for workspace trust and the active mode.",
        SettingId::FollowUp => "Where the next message goes while a turn is running.",
        SettingId::StartupModel => "Saved for the next launch. Does not change this session.",
        SettingId::Threshold => "Context percent that starts the next auto-compact.",
        SettingId::RunEdit => "How new and restored Run and Edit cards start.",
        SettingId::Timestamps => "Clock on each user message. Off hides every timestamp.",
        SettingId::Theme => "oscura (dark), terminal (native), paper (light), neon-pink (dark), kitty-pink (light).",
        SettingId::WorktreeMode => "How /new and /fork behave inside a Git repository (ask, always, never).",
        SettingId::WorktreeCloneDeps => "Copy-on-write clone gitignored dependency directories (target, node_modules) into new worktrees.",
    }
}

/// A concrete choice is carried across the UI boundary so a refresh cannot
/// redirect an index to a different model or cycle through intermediate values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingChoice {
    Permission(shell::PermissionMode),
    FollowUp(FollowUpBehavior),
    StartupModel(StartupWrite),
    Threshold(u8),
    RunEdit(RunEditCards),
    Theme(ThemePreference),
    WorktreeMode(WorktreePreference),
}

impl SettingChoice {
    pub fn options(id: SettingId, snapshot: &SettingsSnapshot) -> Vec<Self> {
        use SettingId as Id;
        match id {
            Id::Permission => crate::tui::PERMISSION_CHOICES
                .iter()
                .map(|(mode, _, _)| Self::Permission(*mode))
                .collect(),
            Id::FollowUp => [FollowUpBehavior::Steer, FollowUpBehavior::Queue]
                .map(Self::FollowUp)
                .into(),
            Id::StartupModel => snapshot
                .startup_choices
                .iter()
                .cloned()
                .map(Self::StartupModel)
                .collect(),
            Id::Threshold => {
                let mut values = THRESHOLDS.to_vec();
                if let Err(at) = values.binary_search(&snapshot.threshold) {
                    values.insert(at, snapshot.threshold);
                }
                values.into_iter().map(Self::Threshold).collect()
            }
            Id::RunEdit => [RunEditCards::Expanded, RunEditCards::Collapsed]
                .map(Self::RunEdit)
                .into(),
            Id::Theme => [
                ThemePreference::Oscura,
                ThemePreference::Terminal,
                ThemePreference::Paper,
                ThemePreference::NeonPink,
                ThemePreference::KittyPink,
            ]
            .map(Self::Theme)
            .into(),
            Id::WorktreeMode => [
                WorktreePreference::Ask,
                WorktreePreference::Always,
                WorktreePreference::Never,
            ]
            .map(Self::WorktreeMode)
            .into(),
            Id::Timestamps | Id::WorktreeCloneDeps => Vec::new(),
        }
    }

    pub fn current(id: SettingId, snapshot: &SettingsSnapshot) -> Option<Self> {
        use SettingId as Id;
        Some(match id {
            Id::Permission => Self::Permission(snapshot.permission_mode()),
            Id::FollowUp => Self::FollowUp(snapshot.follow_up),
            Id::StartupModel => Self::StartupModel(snapshot.startup_model.clone()),
            Id::Threshold => Self::Threshold(snapshot.threshold),
            Id::RunEdit => Self::RunEdit(snapshot.run_edit),
            Id::Theme => Self::Theme(snapshot.theme),
            Id::WorktreeMode => Self::WorktreeMode(snapshot.worktree_mode),
            Id::Timestamps | Id::WorktreeCloneDeps => return None,
        })
    }

    pub fn apply(&self, next: &mut SettingsSnapshot) -> SettingId {
        match self {
            Self::Permission(mode) => {
                (
                    next.permission_bypass,
                    next.permission_accept_edits,
                    next.permission_auto,
                ) = mode.flags();
                SettingId::Permission
            }
            Self::FollowUp(value) => {
                next.follow_up = *value;
                SettingId::FollowUp
            }
            Self::StartupModel(value) => {
                next.startup_model.clone_from(value);
                SettingId::StartupModel
            }
            Self::Threshold(value) => {
                next.threshold = *value;
                SettingId::Threshold
            }
            Self::RunEdit(value) => {
                next.run_edit = *value;
                SettingId::RunEdit
            }
            Self::Theme(value) => {
                next.theme = *value;
                SettingId::Theme
            }
            Self::WorktreeMode(value) => {
                next.worktree_mode = *value;
                SettingId::WorktreeMode
            }
        }
    }
}

pub fn cycle(snapshot: &SettingsSnapshot, id: SettingId) -> SettingsSnapshot {
    let mut next = snapshot.clone();
    match id {
        SettingId::Timestamps => {
            next.show_timestamps = match snapshot.show_timestamps {
                ShowTimestamps::On => ShowTimestamps::Off,
                ShowTimestamps::Off => ShowTimestamps::On,
            }
        }
        SettingId::WorktreeCloneDeps => next.worktree_clone_deps = !snapshot.worktree_clone_deps,
        _ => {
            let choices = SettingChoice::options(id, snapshot);
            let current = SettingChoice::current(id, snapshot);
            if let Some(index) = choices.iter().position(|c| Some(c) == current.as_ref()) {
                choices[(index + 1) % choices.len()].apply(&mut next);
            }
        }
    }
    next
}

const THRESHOLDS: [u8; 5] = [70, 80, 85, 90, 95];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupWrite {
    pub model_id: String,
    pub provider: Option<String>,
    pub clear_provider: bool,
}

impl From<&str> for StartupWrite {
    fn from(model_id: &str) -> Self {
        Self {
            model_id: model_id.to_owned(),
            provider: None,
            clear_provider: true,
        }
    }
}

impl StartupWrite {
    /// A bare ID with a slash can be parsed as a route, even when the named
    /// provider was skipped. An explicit provider keeps the entire ID literal.
    pub(crate) fn file_provider(&self) -> Option<&str> {
        self.provider
            .as_deref()
            .or_else(|| (self.clear_provider && self.model_id.contains('/')).then_some("default"))
    }

    pub(crate) fn listed_in(&self, catalog: &ProviderCatalog) -> bool {
        let implicit = catalog_is_implicit_only(catalog);
        self.clear_provider == implicit
            && catalog.providers.iter().any(|route| {
                (!implicit).then_some(route.route_name.as_str()) == self.provider.as_deref()
                    && route.models.iter().any(|model| model.id == self.model_id)
            })
    }

    /// A label is presentation only. A literal model ID can include a provider suffix.
    pub fn label(&self) -> String {
        match &self.provider {
            Some(provider) => format!("{} [{provider}]", self.model_id),
            None => self.model_id.clone(),
        }
    }
}

pub fn startup_selection(
    file_model: &str,
    file_provider: Option<&str>,
    catalog: &ProviderCatalog,
) -> (StartupWrite, Vec<StartupWrite>) {
    let implicit = catalog_is_implicit_only(catalog);
    let mut choices = Vec::new();
    for provider in &catalog.providers {
        for model in &provider.models {
            choices.push(StartupWrite {
                model_id: model.id.clone(),
                provider: (!implicit).then(|| provider.route_name.clone()),
                clear_provider: implicit,
            });
        }
    }
    let mut current = StartupWrite {
        model_id: file_model.to_owned(),
        provider: None,
        clear_provider: implicit,
    };
    if !implicit {
        if let Some(provider) = file_provider.map(str::trim).filter(|id| !id.is_empty()) {
            current.provider = Some(provider.to_owned());
        } else {
            let mut matches = choices
                .iter()
                .filter(|choice| choice.model_id == file_model);
            if let (Some(unique), None) = (matches.next(), matches.next()) {
                current = unique.clone();
            }
        }
    }
    ensure_startup_choice(&mut choices, &current);
    (current, choices)
}

pub fn ensure_startup_choice(choices: &mut Vec<StartupWrite>, current: &StartupWrite) {
    if !choices.contains(current) {
        choices.insert(0, current.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_modal_lists_rows_in_group_order() {
        let rows = rows();
        assert_eq!(
            rows.iter().map(|(label, _)| *label).collect::<Vec<_>>(),
            vec![
                "Permission mode",
                "Follow-up behavior",
                "Startup model",
                "Auto-compact threshold",
                "Run and Edit cards",
                "Timestamps",
                "Theme",
                "Worktree mode",
                "Worktree CoW clone",
            ]
        );
        assert_eq!(group_of(SettingId::Permission), "Agent");
        assert_eq!(group_of(SettingId::FollowUp), "Agent");
        assert_eq!(group_of(SettingId::StartupModel), "Models");
        assert_eq!(group_of(SettingId::Threshold), "Compaction");
        assert_eq!(group_of(SettingId::RunEdit), "Appearance");
        assert_eq!(group_of(SettingId::Timestamps), "Appearance");
        assert_eq!(group_of(SettingId::Theme), "Appearance");
        assert_eq!(group_of(SettingId::WorktreeMode), "Worktree");
        assert_eq!(group_of(SettingId::WorktreeCloneDeps), "Worktree");
    }

    #[test]
    fn settings_cycles_each_row() {
        let mut snap = SettingsSnapshot {
            permission_bypass: false,
            permission_accept_edits: false,
            permission_auto: false,
            workspace_trust: shell::WorkspaceTrust::Trusted,
            follow_up: FollowUpBehavior::Queue,
            startup_model: "gpt-5".into(),
            startup_choices: vec!["gpt-5".into(), "gpt-5-mini".into()],
            threshold: 85,
            run_edit: RunEditCards::Expanded,
            show_timestamps: ShowTimestamps::On,
            theme: ThemePreference::Oscura,
            worktree_mode: WorktreePreference::Ask,
            worktree_clone_deps: true,
        };
        snap = cycle(&snap, SettingId::Permission);
        assert!(snap.permission_accept_edits && !snap.permission_bypass && !snap.permission_auto);
        snap = cycle(&snap, SettingId::Permission);
        assert!(snap.permission_auto && !snap.permission_bypass && !snap.permission_accept_edits);
        snap = cycle(&snap, SettingId::Permission);
        assert!(snap.permission_bypass && !snap.permission_accept_edits && !snap.permission_auto);
        snap = cycle(&snap, SettingId::Permission);
        assert!(!snap.permission_bypass && !snap.permission_accept_edits && !snap.permission_auto);

        snap = cycle(&snap, SettingId::FollowUp);
        assert_eq!(snap.follow_up, FollowUpBehavior::Steer);
        snap = cycle(&snap, SettingId::StartupModel);
        assert_eq!(snap.startup_model.model_id, "gpt-5-mini");
        snap = cycle(&snap, SettingId::Threshold);
        assert_eq!(snap.threshold, 90);
        snap = cycle(&snap, SettingId::RunEdit);
        assert_eq!(snap.run_edit, RunEditCards::Collapsed);
        snap = cycle(&snap, SettingId::Timestamps);
        assert_eq!(snap.show_timestamps, ShowTimestamps::Off);
        snap = cycle(&snap, SettingId::Timestamps);
        assert_eq!(snap.show_timestamps, ShowTimestamps::On);
        for theme in [
            ThemePreference::Terminal,
            ThemePreference::Paper,
            ThemePreference::NeonPink,
            ThemePreference::KittyPink,
            ThemePreference::Oscura,
        ] {
            snap = cycle(&snap, SettingId::Theme);
            assert_eq!(snap.theme, theme);
        }
        snap = cycle(&snap, SettingId::WorktreeMode);
        assert_eq!(snap.worktree_mode, WorktreePreference::Always);
        snap = cycle(&snap, SettingId::WorktreeMode);
        assert_eq!(snap.worktree_mode, WorktreePreference::Never);
        snap = cycle(&snap, SettingId::WorktreeMode);
        assert_eq!(snap.worktree_mode, WorktreePreference::Ask);
        snap = cycle(&snap, SettingId::WorktreeCloneDeps);
        assert!(!snap.worktree_clone_deps);
        snap = cycle(&snap, SettingId::WorktreeCloneDeps);
        assert!(snap.worktree_clone_deps);
    }

    #[test]
    fn settings_threshold_outside_steps_jumps_forward() {
        let mut snapshot = crate::tui::sample_settings_snapshot();
        for (value, expected) in [(73, 80), (95, 70), (96, 70), (85, 90)] {
            snapshot.threshold = value;
            assert_eq!(cycle(&snapshot, SettingId::Threshold).threshold, expected);
        }
    }

    #[test]
    fn settings_startup_choices_keep_unknown_file_model_first() {
        let mut choices = vec!["gpt-5".into(), "gpt-5-mini".into()];
        ensure_startup_choice(&mut choices, &"custom".into());
        assert_eq!(
            choices,
            ["custom", "gpt-5", "gpt-5-mini"].map(StartupWrite::from)
        );
    }

    #[test]
    fn startup_model_unique_bare_id_selects_provider_route() {
        let catalog = ProviderCatalog {
            prompt_cache_enabled: true,
            providers: vec![
                startup_provider("default", "other"),
                startup_provider("openai", "gpt-5"),
            ],
            warnings: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            implicit_context_window: None,
            implicit_max_completion_tokens: None,
        };
        let (selected, choices) = startup_selection("gpt-5", None, &catalog);
        assert_eq!(selected.label(), "gpt-5 [openai]");
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[1], selected);
        assert_eq!(selected.provider.as_deref(), Some("openai"));
        assert_eq!(selected.model_id, "gpt-5");
        assert!(!selected.clear_provider);

        let ambiguous = ProviderCatalog {
            prompt_cache_enabled: true,
            providers: vec![
                startup_provider("anthropic", "gpt-5"),
                startup_provider("openai", "gpt-5"),
            ],
            warnings: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            implicit_context_window: None,
            implicit_max_completion_tokens: None,
        };
        let (selected, choices) = startup_selection("gpt-5", None, &ambiguous);
        assert_eq!(selected.label(), "gpt-5");
        assert_eq!(choices[0], selected);
    }

    #[test]
    fn startup_model_file_provider_missing_pair_stays_ahead_of_unique_bare_id() {
        let catalog = ProviderCatalog {
            prompt_cache_enabled: true,
            providers: vec![
                startup_provider("anthropic", "other"),
                startup_provider("openai", "gpt-5"),
            ],
            warnings: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            implicit_context_window: None,
            implicit_max_completion_tokens: None,
        };
        let (selected, writes) = startup_selection("gpt-5", Some("anthropic"), &catalog);
        assert_eq!(selected.label(), "gpt-5 [anthropic]");
        assert_eq!(writes[0], selected);
        assert_eq!(writes[0].provider.as_deref(), Some("anthropic"));
        assert_eq!(writes[0].model_id, "gpt-5");
        assert!(!writes[0].clear_provider);
        assert_ne!(selected.label(), "gpt-5 [openai]");
    }

    fn startup_provider(route: &str, model_id: &str) -> crate::config::ProviderDefinition {
        use crate::config::ModelCapabilities;
        use protocol::{ApiBackend, AuthScheme};
        crate::config::ProviderDefinition {
            prompt_cache_overrides: Default::default(),
            route_name: route.to_string(),
            api: ApiBackend::ChatCompletions,
            base_url: format!("https://{route}.example/v1"),
            auth: AuthScheme::Bearer,
            api_key: Some("k".to_string()),
            headers: Vec::new(),
            query_params: Vec::new(),
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            include_stream_options: true,
            models: vec![ModelCapabilities {
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                id: model_id.to_string(),
                name: model_id.to_string(),
                headers: Vec::new(),
                context_window: None,
                max_completion_tokens: None,
                parallel_tool_calls: None,
                accepts_images: true,
                reasoning: false,
                startup_thinking: None,
                thinking_map: std::collections::BTreeMap::new(),
            }],
        }
    }
}
