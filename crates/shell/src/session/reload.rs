use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use agent::{AgentCapabilities, RoleCatalog};
use chrono::Local;
use skills::{DiscoverySource, SkillCatalog};
use tokio_util::sync::CancellationToken;

use super::{CancelDiscovery, SessionEvent, TurnCtx};
use crate::discovery_backend::try_read_agents_markdown;

#[derive(Debug, Clone)]
pub struct AgentsAndRolesCandidate {
    pub(crate) new_system: Option<String>,
    pub(crate) new_roles: RoleCatalog,
    pub(crate) new_seed: Option<(Vec<PathBuf>, Option<PathBuf>, Vec<PathBuf>)>,
    pub(crate) git_root: Option<PathBuf>,
    pub(crate) agents_rendered: String,
    pub(crate) agents_count: usize,
    pub(crate) roles_count: usize,
    pub(crate) scanned_agents_epoch: u64,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ResourcesReloadReport {
    pub(crate) agents_changed: bool,
    pub(crate) agents_count: usize,
    pub(crate) roles_changed: bool,
    pub(crate) roles_count: usize,
    pub(crate) skills_changed: bool,
    pub(crate) skills_count: usize,
    pub(crate) errors: Vec<String>,
}

impl ResourcesReloadReport {
    pub(crate) fn format_outcome(&self) -> Result<String, String> {
        if !self.errors.is_empty()
            && !self.agents_changed
            && !self.roles_changed
            && !self.skills_changed
        {
            return Err(self.errors.join("; "));
        }
        let mut updated = Vec::new();
        if self.agents_changed {
            updated.push(format!("AGENTS.md ({})", self.agents_count));
        }
        if self.skills_changed {
            updated.push(format!("skills ({})", self.skills_count));
        }
        if self.roles_changed {
            updated.push(format!("roles ({})", self.roles_count));
        }
        let summary = if updated.is_empty() {
            "Nothing changed".to_string()
        } else {
            format!("Reloaded: {}", updated.join(", "))
        };
        if self.errors.is_empty() {
            Ok(summary)
        } else {
            Ok(format!(
                "{summary} (partial errors: {})",
                self.errors.join("; ")
            ))
        }
    }
}

pub(crate) fn path_in_startup_agents_scope(ctx: &TurnCtx, path: &std::path::Path) -> bool {
    if !ctx.agents_md_enabled {
        return false;
    }
    let remote = super::compact::uses_remote_agents_paths(ctx);
    let norm = |p: &std::path::Path| {
        if remote {
            protocol::workspace::normalize_lexically(p)
        } else {
            tools::normalize_path(p.to_path_buf())
        }
    };
    let key = norm(path);
    if key.file_name().and_then(|n| n.to_str()) != Some(tools::AGENTS_MD_FILENAME) {
        return false;
    }
    let roots = ctx.extensions.discovery_roots();
    if roots
        .user_dir
        .as_deref()
        .is_some_and(|u| norm(&u.join(tools::AGENTS_MD_FILENAME)) == key)
    {
        return true;
    }
    if let Some(parent) = key.parent() {
        let cwd_norm = norm(&ctx.cwd);
        let git_root_norm = ctx
            .bridge
            .agents_md_git_root()
            .or_else(|| roots.git_root.clone())
            .or_else(|| {
                if remote {
                    None
                } else {
                    tools::git_root(&ctx.cwd)
                }
            })
            .map(|r| norm(&r));
        if cwd_norm.starts_with(parent)
            && git_root_norm
                .as_ref()
                .map_or(parent == cwd_norm, |root| parent.starts_with(root))
        {
            return true;
        }
    }
    false
}

pub(crate) fn path_in_skills_scope(ctx: &TurnCtx, path: &std::path::Path) -> bool {
    if !ctx.extensions.skills_config().enabled {
        return false;
    }
    if path.file_name().and_then(|n| n.to_str()) != Some("SKILL.md") {
        return false;
    }
    let remote = super::compact::uses_remote_agents_paths(ctx);
    let norm = |p: &std::path::Path| {
        if remote {
            protocol::workspace::normalize_lexically(p)
        } else {
            tools::normalize_path(p.to_path_buf())
        }
    };
    let key = norm(path);
    let roots = ctx.extensions.discovery_roots();
    skills::discovery_root_paths(&roots, &ctx.extensions.skills_config(), remote)
        .into_iter()
        .any(|dir| key.starts_with(norm(&dir)))
}

struct AgentsSourceScan {
    rendered: String,
    initial_paths: Vec<PathBuf>,
    git_root: Option<PathBuf>,
    chain: Vec<PathBuf>,
    is_git_repo: bool,
}

async fn scan_agents_for_reload(
    ctx: &TurnCtx,
    spec: &super::SystemPromptRebuildSpec,
    cancel: &CancellationToken,
) -> Result<Option<AgentsSourceScan>, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    if !ctx.agents_md_enabled {
        let git_root = if spec.remote_workspace || ctx.discovery_files.is_some() {
            match (&ctx.discovery_files, &ctx.workspace) {
                (Some(files), Some(ws)) => {
                    crate::discovery_backend::try_workspace_git_root(
                        Arc::clone(files),
                        ws,
                        &ctx.cwd,
                        cancel.clone(),
                    )
                    .await?
                }
                _ => spec.workspace_git_root.clone(),
            }
        } else {
            let cwd = ctx.cwd.clone();
            let join = tokio::task::spawn_blocking(move || tools::git_root(&cwd));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("cancelled".into()),
                res = join => res.map_err(|err| format!("git root scan task failed: {err}"))?,
            }
        };
        return Ok(Some(AgentsSourceScan {
            rendered: String::new(),
            initial_paths: Vec::new(),
            git_root: git_root.clone(),
            chain: Vec::new(),
            is_git_repo: git_root.is_some(),
        }));
    }
    let roots = ctx.extensions.discovery_roots();
    if spec.remote_workspace || ctx.discovery_files.is_some() {
        let (Some(files), Some(ws)) = (&ctx.discovery_files, &ctx.workspace) else {
            return Err("remote AGENTS.md discovery backend unavailable".into());
        };
        let git_root = crate::discovery_backend::try_workspace_git_root(
            Arc::clone(files),
            ws,
            &ctx.cwd,
            cancel.clone(),
        )
        .await?;
        let scan_roots = crate::discovery_backend::filter_remote_discovery_roots(
            skills::DiscoveryRoots {
                cwd: ctx.cwd.clone(),
                git_root: git_root.clone(),
                user_dir: roots.user_dir.clone(),
                home: roots.home.clone(),
                config_dir: roots.config_dir.clone(),
            },
            ws,
        );
        let remote =
            try_read_agents_markdown(Arc::clone(files), ws, &scan_roots, cancel.clone()).await?;
        let mut initial_paths = remote.inlined_paths;
        initial_paths.extend(remote.overflow_paths);
        return Ok(Some(AgentsSourceScan {
            rendered: remote.rendered,
            initial_paths,
            git_root: git_root.clone(),
            chain: remote.allowed_dirs,
            is_git_repo: git_root.is_some(),
        }));
    }

    let cwd = ctx.cwd.clone();
    let user_dir = roots.user_dir.clone();
    let home = roots.home.clone();
    let join = tokio::task::spawn_blocking(move || {
        agent::try_collect_startup_agents_md_with_roots(&cwd, user_dir.as_deref(), home.as_deref())
    });
    let (formatted, git_root, chain) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("cancelled".into()),
        res = join => res.map_err(|err| format!("AGENTS.md scan task failed: {err}"))??,
    };
    let mut initial_paths = formatted.inlined_paths;
    initial_paths.extend(formatted.overflow_paths);
    Ok(Some(AgentsSourceScan {
        rendered: formatted.rendered,
        initial_paths,
        git_root: git_root.clone(),
        chain,
        is_git_repo: git_root.is_some(),
    }))
}

async fn scan_roles_for_reload(
    ctx: &TurnCtx,
    spec: &super::SystemPromptRebuildSpec,
    agents_git_root: Option<&std::path::Path>,
    cancel: &CancellationToken,
) -> Result<RoleCatalog, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let mut catalog = RoleCatalog::builtin();
    for role in &spec.explicit_config_roles {
        catalog
            .upsert_custom(role.clone())
            .map_err(|err| format!("invalid agent role '{}': {err}", role.name))?;
    }
    let mut roots = ctx.extensions.discovery_roots();
    roots.git_root = agents_git_root.map(std::path::Path::to_path_buf);
    let explicit_source: Option<Arc<dyn DiscoverySource>> =
        ctx.extensions.discovery_source().or_else(|| {
            ctx.discovery_files.as_ref().map(|files| {
                Arc::new(crate::discovery_backend::BackendDiscoverySource::new(
                    Arc::clone(files),
                    cancel.clone(),
                    crate::discovery_backend::startup_owner(),
                )) as Arc<dyn DiscoverySource>
            })
        });
    if spec.remote_workspace && explicit_source.is_none() {
        return Err("remote role discovery backend unavailable".into());
    }
    let outcome = if let Some(source) = explicit_source {
        let roots = match ctx.workspace.as_ref() {
            Some(ws) => crate::discovery_backend::filter_remote_discovery_roots(roots, ws),
            None if spec.remote_workspace => skills::DiscoveryRoots {
                cwd: roots.cwd,
                git_root: roots.git_root,
                user_dir: None,
                home: None,
                config_dir: None,
            },
            None => roots,
        };
        let bound = CancelDiscovery {
            inner: source,
            cancel: cancel.clone(),
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".into()),
            res = agent::discover_custom_roles_with(&bound as &dyn DiscoverySource, &roots, &mut catalog) => {
                res.map_err(|err| format!("custom role discovery failed: {}", err.message))?
            }
        }
    } else {
        let toml_roles = spec.explicit_config_roles.clone();
        let scan_roots = roots.clone();
        let join = tokio::task::spawn_blocking(move || {
            agent::discover_roles_with_precedence(&toml_roles, &scan_roots)
        });
        let (local_catalog, out) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".into()),
            res = join => res.map_err(|err| format!("role scan task failed: {err}"))??,
        };
        catalog = local_catalog;
        out
    };
    for notice in &outcome.user_notices {
        let _ = ctx.events.send(SessionEvent::Notice {
            text: notice.clone(),
        });
    }
    if outcome.had_io_error {
        let msg = if outcome.diagnostics.is_empty() {
            "incomplete role discovery I/O error".to_string()
        } else {
            outcome.diagnostics.join("; ")
        };
        return Err(msg);
    }
    Ok(catalog)
}

pub(crate) async fn scan_agents_and_roles_candidate(
    ctx: &TurnCtx,
    reload_roles: bool,
    cancel: &CancellationToken,
) -> Result<Option<AgentsAndRolesCandidate>, String> {
    let Some(spec) = &ctx.system_prompt_spec else {
        return Ok(None);
    };
    let scanned_agents_epoch = ctx.agents_md_dirty_epoch.load(Ordering::Acquire);
    let Some(agents_scan) = scan_agents_for_reload(ctx, spec, cancel).await? else {
        return Ok(None);
    };
    let new_roles = if reload_roles {
        scan_roles_for_reload(ctx, spec, agents_scan.git_root.as_deref(), cancel).await?
    } else {
        ctx.role_catalog
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    };
    let can_spawn = spec
        .base_capabilities
        .registered_tools
        .contains("spawn_agent")
        && spec.base_capabilities.max_resident_subagents > 0;
    let mut caps: AgentCapabilities = spec.base_capabilities.clone();
    caps.available_roles = if can_spawn {
        new_roles.roles().into_iter().cloned().collect()
    } else {
        Vec::new()
    };
    let agents_override = if ctx.agents_md_enabled {
        Some(agents_scan.rendered.as_str())
    } else {
        None
    };
    let new_system = if spec.freeze_inherited_prompt {
        None
    } else {
        Some(
            agent::render_system_prompt_with_capabilities_and_agents_and_git(
                &ctx.cwd,
                &spec.definition,
                Local::now().date_naive(),
                Some(&caps),
                agents_override,
                agents_scan.is_git_repo,
            ),
        )
    };
    let agents_count = agents_scan.initial_paths.len();
    let roles_count = new_roles.roles().len();
    let git_root_for_candidate = agents_scan.git_root.clone();
    let new_seed = ctx.agents_md_enabled.then_some((
        agents_scan.initial_paths,
        agents_scan.git_root,
        agents_scan.chain,
    ));
    Ok(Some(AgentsAndRolesCandidate {
        new_system,
        new_roles,
        new_seed,
        git_root: git_root_for_candidate,
        agents_rendered: agents_scan.rendered,
        agents_count,
        roles_count,
        scanned_agents_epoch,
    }))
}

pub(crate) async fn commit_agents_and_roles(
    ctx: &TurnCtx,
    candidate: AgentsAndRolesCandidate,
) -> Result<(bool, bool, usize, usize), String> {
    let old_had_agents = ctx
        .bridge
        .initial_agents_md_paths()
        .is_some_and(|paths| !paths.is_empty());
    let system_changed = if let Some(new_system) = candidate.new_system {
        ctx.chat
            .update_system_prompt(new_system)
            .await
            .map_err(|err| format!("failed to persist updated system prompt: {err}"))?
    } else {
        false
    };

    let roles_changed = {
        let mut guard = ctx.role_catalog.write().unwrap_or_else(|p| p.into_inner());
        let old_roles: Vec<_> = guard.roles().into_iter().cloned().collect();
        let new_roles_vec: Vec<_> = candidate.new_roles.roles().into_iter().cloned().collect();
        let changed = old_roles != new_roles_vec;
        if changed {
            *guard = candidate.new_roles;
        }
        changed
    };

    ctx.extensions.set_discovery_git_root(candidate.git_root);

    if ctx.agents_md_enabled {
        if let Some((paths, git_root, chain)) = candidate.new_seed {
            let remote = super::compact::uses_remote_agents_paths(ctx);
            let gitignore = if remote {
                None
            } else {
                git_root.as_deref().and_then(tools::build_gitignore)
            };
            ctx.bridge
                .replace_agents_md_seed(paths, git_root, chain, gitignore);
        }
        if ctx.agents_md_dirty_epoch.load(Ordering::Acquire) == candidate.scanned_agents_epoch {
            ctx.agents_md_dirty.store(false, Ordering::Release);
        }
    }

    let agents_changed = if !ctx.agents_md_enabled {
        false
    } else if let Some(spec) = &ctx.system_prompt_spec {
        let mut guard = spec
            .last_agents_rendered
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let changed = guard
            .as_deref()
            .is_some_and(|prev| prev != candidate.agents_rendered)
            || (guard.is_none() && (!candidate.agents_rendered.is_empty() || old_had_agents));
        if changed || guard.is_none() {
            *guard = Some(candidate.agents_rendered);
        }
        changed
    } else if !roles_changed {
        system_changed
    } else {
        system_changed && (old_had_agents || candidate.agents_count > 0)
    };

    Ok((
        agents_changed,
        roles_changed,
        candidate.agents_count,
        candidate.roles_count,
    ))
}

pub(crate) fn prepare_commands_change_event(
    ctx: &TurnCtx,
    catalog: &SkillCatalog,
    change: Option<(&str, bool)>,
) -> Result<super::events::PreparedSessionEvent, String> {
    use crate::slash_commands::{command_catalog_bytes, command_fields, AvailableCommand};
    let bytes = std::mem::size_of::<SessionEvent>().saturating_add(command_catalog_bytes(
        command_fields(catalog.skills(), change),
    ));
    let reservation = ctx
        .events
        .reserve_content(1, bytes)
        .map_err(|_| "content budget exceeded".to_owned())?;
    let count = command_fields(catalog.skills(), change).count();
    let mut commands = Vec::with_capacity(count);
    commands.extend(command_fields(catalog.skills(), change).map(AvailableCommand::from_fields));
    let mut failure = None;
    ctx.events
        .prepare_event_reserved(
            SessionEvent::CommandsChanged { commands },
            reservation,
            &mut failure,
        )
        .map_err(|error| match error {
            error if error.is_budget() => "content budget exceeded".to_owned(),
            _ => "session event channel closed".to_owned(),
        })
}

pub(crate) fn publish_skills_catalog_and_commands(
    ctx: &TurnCtx,
    catalog: Arc<SkillCatalog>,
    change: Option<(&str, bool)>,
) -> Result<(bool, usize), String> {
    let applied = ctx.extensions.apply_disabled_config(&catalog);
    let old = ctx.extensions.skills();
    let old_list: Vec<_> = old.skills().cloned().collect();
    let new_list: Vec<_> = applied.skills().cloned().collect();
    let changed = old_list != new_list || old.diagnostics() != applied.diagnostics();
    let count = new_list.len();
    let notification = prepare_commands_change_event(ctx, &applied, change)?;
    ctx.extensions.replace_skills(applied);
    ctx.extensions.publish_skills(&ctx.bridge);
    let mut failure = None;
    notification
        .send(&mut failure)
        .map_err(|_| "command catalog delivery failed".to_owned())?;
    Ok((changed, count))
}
