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
    pub permission_limited: bool,
    pub follow_up: FollowUpBehavior,
    pub startup_model: String,
    pub startup_choices: Vec<String>,
    pub threshold: u8,
    pub run_edit: RunEditCards,
    pub show_timestamps: ShowTimestamps,
    pub theme: ThemePreference,
    pub worktree_mode: WorktreePreference,
    pub worktree_clone_deps: bool,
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
    StartupModel(String),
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
            Id::Permission => Self::Permission(shell::PermissionMode::from_flags(
                snapshot.permission_bypass,
                snapshot.permission_accept_edits,
                snapshot.permission_auto,
            )),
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

fn startup_choice_label(route_name: &str, model_id: &str, implicit: bool) -> String {
    if implicit {
        model_id.to_string()
    } else {
        format!("{model_id} [{route_name}]")
    }
}

pub fn startup_selection(
    file_model: &str,
    file_provider: Option<&str>,
    catalog: &ProviderCatalog,
) -> (String, Vec<String>, Vec<StartupWrite>) {
    let implicit = catalog_is_implicit_only(catalog);
    let mut labels = Vec::new();
    let mut writes = Vec::new();
    for provider in &catalog.providers {
        for model in &provider.models {
            labels.push(startup_choice_label(
                &provider.route_name,
                &model.id,
                implicit,
            ));
            writes.push(StartupWrite {
                model_id: model.id.clone(),
                provider: if implicit {
                    None
                } else {
                    Some(provider.route_name.clone())
                },
                clear_provider: implicit,
            });
        }
    }
    if !implicit {
        if let Some(provider) = file_provider
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
        {
            let pair_in_catalog = catalog.providers.iter().any(|candidate| {
                candidate.route_name == provider
                    && candidate.models.iter().any(|model| model.id == file_model)
            });
            if !pair_in_catalog {
                let file_label = startup_choice_label(provider, file_model, false);
                if !labels.iter().any(|label| label == &file_label) {
                    labels.insert(0, file_label.clone());
                    writes.insert(
                        0,
                        StartupWrite {
                            model_id: file_model.to_string(),
                            provider: Some(provider.to_string()),
                            clear_provider: false,
                        },
                    );
                }
                return (file_label, labels, writes);
            }
            let selected = startup_choice_label(provider, file_model, false);
            return (selected, labels, writes);
        }
        let mut matched_routes = Vec::new();
        for provider in &catalog.providers {
            if provider.models.iter().any(|model| model.id == file_model) {
                matched_routes.push(provider.route_name.as_str());
            }
        }
        if matched_routes.len() == 1 {
            let selected = startup_choice_label(matched_routes[0], file_model, false);
            return (selected, labels, writes);
        }
    }
    let file_label = match file_provider {
        Some(provider) if !implicit && !provider.is_empty() => {
            startup_choice_label(provider, file_model, false)
        }
        _ => file_model.to_string(),
    };
    if !labels.iter().any(|label| label == &file_label) {
        labels.insert(0, file_label.clone());
        writes.insert(
            0,
            StartupWrite {
                model_id: file_model.to_string(),
                provider: None,
                clear_provider: implicit,
            },
        );
    }
    (file_label, labels, writes)
}

pub fn startup_choices(file_model: &str, catalog_ids: &[String]) -> Vec<String> {
    if catalog_ids.iter().any(|id| id == file_model) {
        catalog_ids.to_vec()
    } else {
        let mut choices = Vec::with_capacity(catalog_ids.len() + 1);
        choices.push(file_model.to_string());
        choices.extend_from_slice(catalog_ids);
        choices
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
            permission_limited: false,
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
        assert_eq!(snap.startup_model, "gpt-5-mini");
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
        let choices = startup_choices("custom", &["gpt-5".into(), "gpt-5-mini".into()]);
        assert_eq!(choices, vec!["custom", "gpt-5", "gpt-5-mini"]);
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
        let (selected, labels, writes) = startup_selection("gpt-5", None, &catalog);
        assert_eq!(selected, "gpt-5 [openai]");
        assert!(
            !labels.iter().any(|label| label == "gpt-5"),
            "unique bare id must not be inserted as a missing row: {labels:?}"
        );
        let index = labels
            .iter()
            .position(|label| label == "gpt-5 [openai]")
            .expect("qualified row");
        assert_eq!(writes[index].provider.as_deref(), Some("openai"));
        assert_eq!(writes[index].model_id, "gpt-5");
        assert!(!writes[index].clear_provider);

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
        let (selected, labels, _) = startup_selection("gpt-5", None, &ambiguous);
        assert_eq!(selected, "gpt-5");
        assert_eq!(labels[0], "gpt-5");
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
        let (selected, labels, writes) = startup_selection("gpt-5", Some("anthropic"), &catalog);
        assert_eq!(selected, "gpt-5 [anthropic]");
        assert_eq!(labels[0], "gpt-5 [anthropic]");
        assert_eq!(writes[0].provider.as_deref(), Some("anthropic"));
        assert_eq!(writes[0].model_id, "gpt-5");
        assert!(!writes[0].clear_provider);
        assert_ne!(selected, "gpt-5 [openai]");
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
