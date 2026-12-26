use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub enum CliCommand {
    /// Inspect or prune managed Git worktrees under `~/.tandrio/worktrees`.
    Worktree(WorktreeCliArgs),
}

#[derive(Debug, Clone, Args, PartialEq, Eq)]
pub struct WorktreeCliArgs {
    #[command(subcommand)]
    pub command: WorktreeSubcommand,
}

#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub enum WorktreeSubcommand {
    /// List managed Git worktrees and reconcile owner sessions and Git status.
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Remove clean managed worktrees with no owner sessions whose HEAD is reachable from a branch or tag.
    Prune {
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "tandrio",
    version,
    about = "Interactive and headless AI coding harness",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<CliCommand>,
    /// First session prompt, or the prompt used with -p.
    pub prompt: Option<String>,
    #[arg(long, short = 'p')]
    pub print: bool,
    /// Start the session in a newly created managed Git worktree.
    #[arg(long)]
    pub worktree: bool,
    /// Skip write / replace / bash confirmation.
    #[arg(long, visible_aliases = ["yolo", "always-approve"])]
    pub bypass: bool,
    /// Run verified actions and use AI review for other eligible operations.
    #[arg(long)]
    pub auto: bool,
    /// Auto-approve write_file and edit_file; bash still asks.
    #[arg(long = "accept-edits")]
    pub accept_edits: bool,
    /// Maximum tool-follow-up model samples in one Prompt. Default: unlimited.
    #[arg(long = "max-turns", value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_turns: Option<u32>,
    /// Resume a session. Omit the id to pick the latest for this cwd.
    #[arg(long, value_name = "ID", num_args = 0..=1)]
    pub resume: Option<Option<String>>,
    /// chat_completions | responses | messages
    #[arg(long)]
    pub api: Option<String>,
    #[arg(long = "base-url")]
    pub base_url: Option<String>,
    #[arg(long)]
    pub model: Option<String>,
    /// Total model context window used for local budgeting and auto-compaction.
    #[arg(long = "context-window", value_name = "TOKENS", value_parser = clap::value_parser!(u64).range(1..))]
    pub context_window: Option<u64>,
    /// Maximum tokens requested for one model response.
    #[arg(long = "max-completion-tokens", value_name = "TOKENS", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_completion_tokens: Option<u32>,
    /// Auto-compact when estimated input reaches this percentage of the context window.
    #[arg(long = "auto-compact-threshold", value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(1..=100))]
    pub auto_compact_threshold_percent: Option<u8>,
    /// ACP transport. Mutually exclusive with `--acp-login`.
    #[arg(long)]
    pub acp: bool,
    /// Read one provider credential from the controlling terminal.
    #[arg(long = "acp-login")]
    pub acp_login: bool,
    /// Provider selected for `--acp-login`.
    #[arg(long)]
    pub provider: Option<String>,
    /// Explicit config file used by `--acp-login`. This does not read the home config.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Home used for ACP config and session storage. Does not change process `HOME`.
    #[arg(long = "acp-state-dir", value_name = "PATH")]
    pub acp_state_dir: Option<PathBuf>,
    /// Write redacted diagnostics to this file instead of the default rolling logs and stderr.
    #[arg(long = "log-file", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Reject `--config` outside `--acp-login`.
pub fn config_flag_conflict(cli: &Cli) -> Option<&'static str> {
    if cli.config.is_some() && !cli.acp_login {
        Some("`--config` requires --acp-login. Remove this flag for a normal session.")
    } else {
        None
    }
}

/// Reject `--provider` outside `--acp-login`.
pub fn provider_flag_conflict(cli: &Cli) -> Option<&'static str> {
    if cli.provider.is_some() && !cli.acp_login {
        Some("`--provider` requires --acp-login. Remove this flag for a normal session.")
    } else {
        None
    }
}

/// `--acp` is a third entry. It cannot take a prompt, print mode, or resume.
pub fn acp_conflict(cli: &Cli) -> Option<&'static str> {
    if cli.acp_state_dir.is_some() && !cli.acp {
        return Some(
            "`--acp-state-dir` requires --acp. Remove --acp-state-dir or start with --acp.",
        );
    }
    if !cli.acp {
        return None;
    }
    if cli.acp_login || cli.print || cli.prompt.is_some() || cli.resume.is_some() || cli.worktree {
        Some("`--acp` cannot be combined with --acp-login, --print, a prompt, --resume, or --worktree. Run this mode separately.")
    } else {
        None
    }
}

pub fn login_conflict(cli: &Cli) -> Option<&'static str> {
    if !cli.acp_login {
        return None;
    }
    if cli.acp || cli.print || cli.prompt.is_some() || cli.resume.is_some() || cli.worktree {
        Some("`--acp-login` cannot be combined with --acp, --print, a prompt, --resume, or --worktree. Run this mode separately.")
    } else if cli.acp_state_dir.is_some() {
        Some("`--acp-state-dir` requires --acp. Remove --acp-state-dir or start with --acp.")
    } else {
        None
    }
}

/// Reject combining `--worktree` with `--resume`.
pub fn worktree_conflict(cli: &Cli) -> Option<&'static str> {
    if cli.worktree && cli.resume.is_some() {
        Some(
            "`--worktree` cannot be combined with --resume. Omit --resume to start a new worktree.",
        )
    } else {
        None
    }
}

/// Reject combining `--auto`, `--bypass`, and `--accept-edits`.
pub fn permission_conflict(cli: &Cli) -> Option<&'static str> {
    let count = usize::from(cli.auto) + usize::from(cli.bypass) + usize::from(cli.accept_edits);
    if count > 1 {
        Some("`--auto`, `--bypass`, and `--accept-edits` are mutually exclusive. Choose only one permission mode.")
    } else {
        None
    }
}

/// Map validated CLI permission flags to `shell::PermissionMode`.
pub fn permission_mode_from_cli(cli: &Cli) -> shell::PermissionMode {
    if cli.bypass {
        shell::PermissionMode::Bypass
    } else if cli.auto {
        shell::PermissionMode::Auto
    } else if cli.accept_edits {
        shell::PermissionMode::AcceptEdits
    } else {
        shell::PermissionMode::Default
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ResumeError {
    #[error("no session to resume in this directory. Run without --resume or return to the original directory.")]
    NotFound,
    #[error("{0}")]
    Lookup(String),
}

/// Return `Ok(None)` unless the user requested a resume.
/// Return `Err(ResumeError::NotFound)` if there is no session to resume when requested.
pub fn resolve_resume_path(
    want: bool,
    latest: Option<PathBuf>,
) -> Result<Option<PathBuf>, ResumeError> {
    match (want, latest) {
        (false, _) => Ok(None),
        (true, Some(path)) => Ok(Some(path)),
        (true, None) => Err(ResumeError::NotFound),
    }
}

/// Match a session file in `dir` by exact stem, then unique prefix.
pub fn resolve_session_id(dir: &Path, id: &str) -> Result<PathBuf, String> {
    let id = id.strip_suffix(".jsonl").unwrap_or(id);
    if id.is_empty() {
        return Err(
            "missing session id. Pass a session ID or use --resume alone for the latest session."
                .into(),
        );
    }
    // The exit hint supplies a complete UUID. Only construct a path after
    // validating it, and leave partial IDs to the ambiguity checks below.
    if uuid::Uuid::parse_str(id).is_ok() {
        let exact = dir.join(format!("{id}.jsonl"));
        if exact.is_file() {
            return Ok(exact);
        }
    }
    let paths = chat::list_session_paths(dir).map_err(|err| err.to_string())?;
    let stem_of = |path: &Path| -> String {
        path.file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_string()
    };
    if let Some(exact) = paths.iter().find(|path| stem_of(path) == id) {
        return Ok(exact.clone());
    }
    let matches: Vec<_> = paths
        .into_iter()
        .filter(|path| stem_of(path).starts_with(id))
        .collect();
    match matches.as_slice() {
        [] => Err(format!(
            "no session to resume: {id}. Check the ID and the original working directory."
        )),
        [one] => Ok(one.clone()),
        many => {
            let ids = many
                .iter()
                .map(|path| stem_of(path))
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "ambiguous session id {id}: {ids}. Pass a longer prefix or a full ID to --resume."
            ))
        }
    }
}

/// Resolve `--resume` / `--resume <id>` against this cwd's session directory under `home/.tandrio`.
pub fn lookup_resume_path(
    home: Option<&Path>,
    cwd: &Path,
    resume: &Option<Option<String>>,
) -> Result<Option<PathBuf>, ResumeError> {
    let tandrio_dir = home.map(|dir| dir.join(".tandrio"));
    lookup_resume_path_in_tandrio_dir(tandrio_dir.as_deref(), cwd, resume)
}

/// Resolve `--resume` / `--resume <id>` against this cwd's session directory inside `tandrio_dir`.
pub fn lookup_resume_path_in_tandrio_dir(
    tandrio_dir: Option<&Path>,
    cwd: &Path,
    resume: &Option<Option<String>>,
) -> Result<Option<PathBuf>, ResumeError> {
    match resume {
        None => Ok(None),
        Some(None) => {
            let latest = match tandrio_dir {
                Some(tandrio_dir) => {
                    let dir = tandrio_dir.join("sessions").join(
                        chat::cwd_hash(cwd).map_err(|err| ResumeError::Lookup(err.to_string()))?,
                    );
                    chat::latest_interactive_session_path(&dir)
                        .map_err(|err| ResumeError::Lookup(err.to_string()))?
                }
                None => None,
            };
            resolve_resume_path(true, latest)
        }
        Some(Some(id)) => {
            let Some(tandrio_dir) = tandrio_dir else {
                return Err(ResumeError::NotFound);
            };
            let dir = tandrio_dir
                .join("sessions")
                .join(chat::cwd_hash(cwd).map_err(|err| ResumeError::Lookup(err.to_string()))?);
            resolve_session_id(&dir, id)
                .map(Some)
                .map_err(ResumeError::Lookup)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub print: bool,
    pub resume_path: Option<PathBuf>,
}

/// Shared by `-p` and the session UI: resolve resume once, then branch on print.
pub fn launch_plan(cli: &Cli, latest: Option<PathBuf>) -> Result<LaunchPlan, ResumeError> {
    Ok(LaunchPlan {
        print: cli.print,
        resume_path: resolve_resume_path(cli.resume.is_some(), latest)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_full_id_and_unique_or_ambiguous_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let id = "11223344-1111-4000-8000-000000000001";
        let path = dir.path().join(format!("{id}.jsonl"));
        std::fs::write(&path, "").unwrap();
        assert_eq!(resolve_session_id(dir.path(), "1122").unwrap(), path);
        let other = dir
            .path()
            .join("11223344-1111-4000-8000-000000000002.jsonl");
        std::fs::write(other, "").unwrap();
        assert!(resolve_session_id(dir.path(), "1122")
            .unwrap_err()
            .contains("ambiguous"));
        #[cfg(unix)]
        let original = {
            use std::os::unix::fs::PermissionsExt;
            let original = dir.path().metadata().unwrap().permissions();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o300)).unwrap();
            original
        };
        let exact = resolve_session_id(dir.path(), id);
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), original).unwrap();
        assert_eq!(exact.unwrap(), path);
        assert_eq!(
            resolve_session_id(dir.path(), &format!("{id}.jsonl")).unwrap(),
            path
        );
    }

    #[test]
    fn config_flag_conflict_rejects_entries_without_acp_login() {
        for argv in [
            vec!["tandrio", "--config", "c.toml"],
            vec!["tandrio", "-p", "hi", "--config", "c.toml"],
            vec!["tandrio", "--acp", "--config", "c.toml"],
            vec![
                "tandrio",
                "--acp-state-dir",
                "/tmp/state",
                "--config",
                "c.toml",
            ],
            vec![
                "tandrio",
                "--acp",
                "--acp-state-dir",
                "/tmp/state",
                "--config",
                "c.toml",
            ],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap();
            assert_eq!(
                config_flag_conflict(&cli),
                Some("`--config` requires --acp-login. Remove this flag for a normal session."),
                "{argv:?}"
            );
        }

        let allowed = Cli::try_parse_from([
            "tandrio",
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            "c.toml",
        ])
        .unwrap();
        assert_eq!(config_flag_conflict(&allowed), None);

        let absent = Cli::try_parse_from(["tandrio", "-p", "hi"]).unwrap();
        assert_eq!(config_flag_conflict(&absent), None);
    }

    #[test]
    fn provider_flag_conflict_and_login_state_dir_and_version_work() {
        for argv in [
            vec!["tandrio", "--provider", "openai"],
            vec!["tandrio", "-p", "hi", "--provider", "openai"],
            vec!["tandrio", "--acp", "--provider", "openai"],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap();
            assert_eq!(
                provider_flag_conflict(&cli),
                Some("`--provider` requires --acp-login. Remove this flag for a normal session."),
                "{argv:?}"
            );
        }

        let login_ok = Cli::try_parse_from([
            "tandrio",
            "--acp-login",
            "--provider",
            "openai",
            "--config",
            "c.toml",
        ])
        .unwrap();
        assert_eq!(provider_flag_conflict(&login_ok), None);

        let login_with_state = Cli::try_parse_from([
            "tandrio",
            "--acp-login",
            "--acp-state-dir",
            "/tmp/state",
            "--provider",
            "openai",
            "--config",
            "c.toml",
        ])
        .unwrap();
        assert_eq!(
            login_conflict(&login_with_state),
            Some("`--acp-state-dir` requires --acp. Remove --acp-state-dir or start with --acp.")
        );

        let version_err = Cli::try_parse_from(["tandrio", "--version"]).unwrap_err();
        assert_eq!(version_err.kind(), clap::error::ErrorKind::DisplayVersion);
    }

    #[test]
    fn cli_parses_worktree_flag_and_management_subcommands() {
        let wt_tui = Cli::try_parse_from(["tandrio", "--worktree"]).unwrap();
        assert!(wt_tui.worktree);
        assert!(wt_tui.command.is_none());
        assert_eq!(worktree_conflict(&wt_tui), None);

        let wt_headless = Cli::try_parse_from(["tandrio", "-p", "--worktree", "check"]).unwrap();
        assert!(wt_headless.print);
        assert!(wt_headless.worktree);
        assert_eq!(wt_headless.prompt.as_deref(), Some("check"));
        assert_eq!(worktree_conflict(&wt_headless), None);

        let wt_resume = Cli::try_parse_from(["tandrio", "--worktree", "--resume"]).unwrap();
        assert_eq!(
            worktree_conflict(&wt_resume),
            Some("`--worktree` cannot be combined with --resume. Omit --resume to start a new worktree.")
        );

        let wt_acp = Cli::try_parse_from(["tandrio", "--acp", "--worktree"]).unwrap();
        assert!(acp_conflict(&wt_acp).is_some());

        let wt_login = Cli::try_parse_from(["tandrio", "--acp-login", "--worktree"]).unwrap();
        assert!(login_conflict(&wt_login).is_some());

        let list_cmd = Cli::try_parse_from(["tandrio", "worktree", "list", "--json"]).unwrap();
        assert_eq!(
            list_cmd.command,
            Some(CliCommand::Worktree(WorktreeCliArgs {
                command: WorktreeSubcommand::List { json: true },
            }))
        );

        let prune_cmd =
            Cli::try_parse_from(["tandrio", "worktree", "prune", "--dry-run", "--json"]).unwrap();
        assert_eq!(
            prune_cmd.command,
            Some(CliCommand::Worktree(WorktreeCliArgs {
                command: WorktreeSubcommand::Prune {
                    dry_run: true,
                    json: true,
                },
            }))
        );

        let prompt_phrase = Cli::try_parse_from(["tandrio", "worktree explain"]).unwrap();
        assert!(prompt_phrase.command.is_none());
        assert_eq!(prompt_phrase.prompt.as_deref(), Some("worktree explain"));

        let prompt_dash = Cli::try_parse_from(["tandrio", "--", "worktree"]).unwrap();
        assert!(prompt_dash.command.is_none());
        assert_eq!(prompt_dash.prompt.as_deref(), Some("worktree"));

        assert!(Cli::try_parse_from(["tandrio", "-p", "worktree", "list"]).is_err());
    }
}
