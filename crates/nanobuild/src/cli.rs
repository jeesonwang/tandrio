use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Clone, Parser)]
#[command(name = "nanobuild")]
pub struct Cli {
    /// First session prompt, or the prompt used with -p.
    pub prompt: Option<String>,
    #[arg(long, short = 'p')]
    pub print: bool,
    #[arg(long)]
    pub yes: bool,
    /// Maximum tool-follow-up model samples in one Prompt. Default: unlimited.
    #[arg(long = "max-turns", value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_turns: Option<u32>,
    #[arg(long)]
    pub r#continue: bool,
    /// chat_completions | responses | messages
    #[arg(long)]
    pub api: Option<String>,
    #[arg(long = "base-url")]
    pub base_url: Option<String>,
    #[arg(long)]
    pub model: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ResumeError {
    #[error("no session to continue in this directory")]
    NotFound,
}

/// `want == false` → `Ok(None)`。`want == true` 且 `latest` 为空 → `Err(NotFound)`。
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub print: bool,
    pub resume_path: Option<PathBuf>,
}

/// Shared by `-p` and the session UI: resolve resume once, then branch on print.
pub fn launch_plan(cli: &Cli, latest: Option<PathBuf>) -> Result<LaunchPlan, ResumeError> {
    Ok(LaunchPlan {
        print: cli.print,
        resume_path: resolve_resume_path(cli.r#continue, latest)?,
    })
}
