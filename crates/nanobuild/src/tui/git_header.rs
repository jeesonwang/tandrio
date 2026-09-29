// The probe stays unwired until the paint path calls BranchCache.
#![cfg_attr(not(test), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

pub fn shorten_cwd(cwd: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if let Ok(rest) = cwd.strip_prefix(home) {
            if rest.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rest.display());
        }
    }
    cwd.display().to_string()
}

pub fn git_branch(cwd: &Path) -> Option<String> {
    let cwd = cwd.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let output = Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        let _ = tx.send(output);
    });
    match rx.recv_timeout(Duration::from_millis(500)) {
        Ok(Ok(out)) if out.status.success() => {
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        }
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitProbe {
    pub in_progress: bool,
    pub conflicted: bool,
    pub unstaged: bool,
    pub staged: bool,
    pub untracked: bool,
    pub stashed: bool,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
}

impl GitProbe {
    pub(crate) fn clean() -> Self {
        Self {
            in_progress: false,
            conflicted: false,
            unstaged: false,
            staged: false,
            untracked: false,
            stashed: false,
            ahead: None,
            behind: None,
        }
    }
}

pub(crate) fn branch_glyphs(probe: &GitProbe) -> String {
    let mut glyphs = String::new();
    if probe.in_progress {
        glyphs.push('|');
    }
    if probe.conflicted {
        glyphs.push('!');
    }
    if probe.unstaged {
        glyphs.push('*');
    }
    if probe.staged {
        glyphs.push('+');
    }
    if probe.untracked {
        glyphs.push('?');
    }
    if probe.stashed {
        glyphs.push('$');
    }
    match (probe.ahead, probe.behind) {
        (Some(ahead), Some(behind)) if ahead > 0 && behind > 0 => glyphs.push('⇕'),
        (Some(ahead), _) if ahead > 0 => glyphs.push('⇡'),
        (_, Some(behind)) if behind > 0 => glyphs.push('⇣'),
        _ => {}
    }
    glyphs
}

pub(crate) fn branch_text(name: &str, glyphs: &str) -> String {
    format!("⎇ {name}{glyphs}")
}

pub(crate) fn parse_status_v2(bytes: &[u8]) -> Option<(String, GitProbe)> {
    let mut name = None;
    let mut probe = GitProbe::clean();
    let records: Vec<&[u8]> = bytes.split(|byte| *byte == 0).collect();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        index += 1;
        if record.is_empty() || record.starts_with(b"!") {
            continue;
        }
        if let Some(rest) = record.strip_prefix(b"# branch.head ") {
            let raw = String::from_utf8_lossy(rest).into_owned();
            name = Some(if raw == "(detached)" {
                "HEAD".to_string()
            } else {
                raw
            });
            continue;
        }
        if let Some(rest) = record.strip_prefix(b"# branch.ab ") {
            if let Some((ahead, behind)) = parse_ahead_behind(rest) {
                probe.ahead = Some(ahead);
                probe.behind = Some(behind);
            }
            continue;
        }
        // Rename/copy -z records are `path NUL orig-path NUL`.
        if record.starts_with(b"2 ") {
            index += 1;
            apply_ordinary_xy(&mut probe, record);
            continue;
        }
        if record.starts_with(b"1 ") {
            apply_ordinary_xy(&mut probe, record);
            continue;
        }
        if record.starts_with(b"u ") {
            probe.conflicted = true;
            continue;
        }
        if record.starts_with(b"? ") {
            probe.untracked = true;
        }
    }
    name.map(|branch| (branch, probe))
}

fn apply_ordinary_xy(probe: &mut GitProbe, record: &[u8]) {
    if record.len() < 4 {
        return;
    }
    if is_tracked_change(record[2]) {
        probe.staged = true;
    }
    if is_tracked_change(record[3]) {
        probe.unstaged = true;
    }
}

fn parse_ahead_behind(rest: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(rest).ok()?;
    let mut parts = text.split_whitespace();
    let ahead = parts.next()?.strip_prefix('+')?.parse().ok()?;
    let behind = parts.next()?.strip_prefix('-')?.parse().ok()?;
    Some((ahead, behind))
}

fn is_tracked_change(status: u8) -> bool {
    matches!(status, b'M' | b'A' | b'D' | b'R' | b'C' | b'T')
}

fn apply_stash(probe: &mut GitProbe, stash_exists: bool) {
    probe.stashed = stash_exists;
}

fn apply_in_progress(probe: &mut GitProbe, exists: bool) {
    probe.in_progress = exists;
}

pub(crate) const BRANCH_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
pub(crate) const BRANCH_REFRESH_INTERVAL: Duration = Duration::from_secs(3);

const IN_PROGRESS_GIT_PATHS: [&str; 5] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BranchSegment {
    pub(crate) name: String,
    pub(crate) glyphs: String,
}

impl BranchSegment {
    pub(crate) fn text(&self) -> String {
        branch_text(&self.name, &self.glyphs)
    }
}

struct ProbeMsg {
    generation: u64,
    result: Result<Option<(String, GitProbe)>, ()>,
}

struct Inflight {
    generation: u64,
    started: Instant,
}

#[cfg(test)]
enum ProbeUpdate {
    Pending,
    Finished(Result<Option<(String, GitProbe)>, ()>),
}

pub(crate) struct BranchCache {
    cwd: PathBuf,
    shown: Option<BranchSegment>,
    refresh_requested: bool,
    last_start: Option<Instant>,
    generation: u64,
    inflight: Option<Inflight>,
    tx: Sender<ProbeMsg>,
    rx: Receiver<ProbeMsg>,
}

impl BranchCache {
    pub(crate) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::new()),
            shown: None,
            refresh_requested: false,
            last_start: None,
            generation: 0,
            inflight: None,
            tx,
            rx,
        }
    }

    pub(crate) fn set_cwd(&mut self, cwd: &Path) {
        if self.cwd == cwd {
            return;
        }
        self.cwd = cwd.to_path_buf();
        self.shown = None;
        self.abandon_inflight();
    }

    pub(crate) fn request_refresh(&mut self) {
        self.refresh_requested = true;
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Option<&BranchSegment> {
        if self.probe_timed_out(now) {
            self.abandon_inflight();
        }
        self.drain_probe_messages();
        self.maybe_start(now);
        self.shown.as_ref()
    }

    pub(crate) fn shown(&self) -> Option<&BranchSegment> {
        self.shown.as_ref()
    }

    #[cfg(test)]
    fn poll_with(&mut self, now: Instant, incoming: ProbeUpdate) {
        let _ = now;
        match incoming {
            ProbeUpdate::Pending => {}
            ProbeUpdate::Finished(result) => self.apply_probe_result(result),
        }
    }

    #[cfg(test)]
    fn begin_for_test(&mut self, now: Instant) {
        self.inflight = Some(Inflight {
            generation: self.generation,
            started: now,
        });
        self.last_start = Some(now);
    }

    #[cfg(test)]
    fn inflight_is_none(&self) -> bool {
        self.inflight.is_none()
    }

    fn probe_timed_out(&self, now: Instant) -> bool {
        match self.inflight {
            Some(ref inflight) => {
                now.saturating_duration_since(inflight.started) > BRANCH_PROBE_TIMEOUT
            }
            None => false,
        }
    }

    fn abandon_inflight(&mut self) {
        if self.inflight.is_none() {
            return;
        }
        // A late send from this probe must not match the next one.
        self.generation = self.generation.wrapping_add(1);
        self.inflight = None;
    }

    fn drain_probe_messages(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            self.accept_probe_message(message);
        }
    }

    fn accept_probe_message(&mut self, message: ProbeMsg) {
        let current = match self.inflight {
            Some(ref inflight) => inflight.generation,
            None => return,
        };
        if message.generation != current {
            return;
        }
        self.apply_probe_result(message.result);
    }

    fn apply_probe_result(&mut self, result: Result<Option<(String, GitProbe)>, ()>) {
        self.inflight = None;
        match result {
            Ok(Some((name, probe))) => {
                self.shown = Some(BranchSegment {
                    name,
                    glyphs: branch_glyphs(&probe),
                });
            }
            Ok(None) => self.shown = None,
            Err(()) => {}
        }
    }

    fn maybe_start(&mut self, now: Instant) {
        if self.inflight.is_some() || !self.refresh_due(now) {
            return;
        }
        self.spawn_probe(now);
    }

    fn refresh_due(&self, now: Instant) -> bool {
        if self.refresh_requested {
            return true;
        }
        match self.last_start {
            Some(started) => now.saturating_duration_since(started) >= BRANCH_REFRESH_INTERVAL,
            None => false,
        }
    }

    fn spawn_probe(&mut self, now: Instant) {
        let generation = self.generation;
        let cwd = self.cwd.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = probe_git(&cwd);
            let _ = tx.send(ProbeMsg { generation, result });
        });
        self.refresh_requested = false;
        self.last_start = Some(now);
        self.inflight = Some(Inflight {
            generation,
            started: now,
        });
    }
}

pub(crate) fn probe_git(cwd: &Path) -> Result<Option<(String, GitProbe)>, ()> {
    let output = match run_git(
        cwd,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal",
            "--ignore-submodules=all",
            "-z",
        ],
        true,
    ) {
        Ok(output) => output,
        Err(_) => return Err(()),
    };
    if !output.status.success() {
        if not_a_git_repository(&output.stderr) || not_a_git_repository(&output.stdout) {
            return Ok(None);
        }
        return Err(());
    }
    let parsed = parse_status_v2(&output.stdout);
    let (name, probe) = match parsed {
        Some(parsed) => parsed,
        None => return Err(()),
    };
    Ok(Some((name, finish_probe(cwd, probe))))
}

fn finish_probe(cwd: &Path, mut probe: GitProbe) -> GitProbe {
    apply_stash(&mut probe, stash_exists(cwd));
    apply_in_progress(&mut probe, in_progress_exists(cwd));
    probe
}

fn stash_exists(cwd: &Path) -> bool {
    match run_git(
        cwd,
        &["rev-parse", "--verify", "--quiet", "refs/stash"],
        false,
    ) {
        Ok(output) => output.status.success(),
        Err(_) => false,
    }
}

fn in_progress_exists(cwd: &Path) -> bool {
    let mut args = Vec::with_capacity(1 + IN_PROGRESS_GIT_PATHS.len() * 2);
    args.push("rev-parse");
    for marker in IN_PROGRESS_GIT_PATHS {
        args.push("--git-path");
        args.push(marker);
    }
    let output = match run_git(cwd, &args, false) {
        Ok(output) => output,
        Err(_) => return false,
    };
    if !output.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if git_path_exists(cwd, line.trim()) {
            return true;
        }
    }
    false
}

fn git_path_exists(cwd: &Path, printed: &str) -> bool {
    if printed.is_empty() {
        return false;
    }
    let path = Path::new(printed);
    // `--git-path` is relative to `git -C` unless the git dir is outside it.
    if path.is_absolute() {
        path.exists()
    } else {
        cwd.join(path).exists()
    }
}

fn not_a_git_repository(bytes: &[u8]) -> bool {
    String::from_utf8_lossy(bytes).contains("not a git repository")
}

fn run_git(cwd: &Path, args: &[&str], capture_stderr: bool) -> std::io::Result<Output> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // Plumbing text must stay English so a missing repo can be classified.
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    // Piped only for `status`, so a missing repo is distinct from other failures.
    if capture_stderr {
        command.stderr(Stdio::piped());
    } else {
        command.stderr(Stdio::null());
    }
    command.output()
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn git_branch_none_outside_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(git_branch(dir.path()), None);
    }

    #[test]
    fn shorten_cwd_replaces_home_prefix() {
        let home = Path::new("/Users/me");
        assert_eq!(
            shorten_cwd(Path::new("/Users/me/work"), Some(home)),
            "~/work"
        );
        assert_eq!(shorten_cwd(Path::new("/Users/me"), Some(home)), "~");
        assert_eq!(shorten_cwd(Path::new("/tmp/x"), Some(home)), "/tmp/x");
        assert_eq!(shorten_cwd(Path::new("/tmp/x"), None), "/tmp/x");
    }

    #[test]
    fn branch_glyphs_follow_the_spec_order() {
        let mut probe = GitProbe::clean();
        assert_eq!(branch_glyphs(&probe), "");
        assert_eq!(branch_text("main", ""), "⎇ main");

        probe.in_progress = true;
        probe.conflicted = true;
        probe.unstaged = true;
        probe.staged = true;
        probe.untracked = true;
        probe.stashed = true;
        probe.ahead = Some(2);
        probe.behind = Some(1);
        assert_eq!(branch_glyphs(&probe), "|!*+?$⇕");
        assert_eq!(branch_text("main", &branch_glyphs(&probe)), "⎇ main|!*+?$⇕");

        probe.ahead = Some(0);
        probe.behind = Some(3);
        assert_eq!(branch_glyphs(&probe), "|!*+?$⇣");
        probe.ahead = Some(4);
        probe.behind = Some(0);
        assert_eq!(branch_glyphs(&probe), "|!*+?$⇡");
        probe.ahead = None;
        probe.behind = None;
        assert_eq!(branch_glyphs(&probe), "|!*+?$");
    }

    #[test]
    fn branch_glyphs_ignore_zero_counts_and_missing_upstream() {
        let probe = GitProbe {
            in_progress: false,
            conflicted: false,
            unstaged: false,
            staged: false,
            untracked: false,
            stashed: false,
            ahead: Some(0),
            behind: Some(0),
        };
        assert_eq!(branch_glyphs(&probe), "");
    }

    #[test]
    fn parse_status_v2_reads_name_flags_and_divergence() {
        let raw = b"\
# branch.oid abc\0\
# branch.head main\0\
# branch.upstream origin/main\0\
# branch.ab +2 -1\0\
1 M. N... 100644 100644 100644 abc def path/tracked\0\
1 .M N... 100644 100644 100644 abc def path/unstaged\0\
1 A. N... 100644 100644 100644 abc def path/added\0\
u UU N... 100644 100644 100644 100644 aaa bbb ccc ddd path/conflict\0\
? path/new\0";
        let (name, probe) = parse_status_v2(raw).expect("status");
        assert_eq!(name, "main");
        assert!(probe.staged && probe.unstaged && probe.conflicted && probe.untracked);
        assert_eq!(probe.ahead, Some(2));
        assert_eq!(probe.behind, Some(1));
        assert!(!probe.stashed && !probe.in_progress);
        assert_eq!(branch_glyphs(&probe), "!*+?⇕");
    }

    #[test]
    fn parse_status_v2_detached_is_head_and_skips_ignored() {
        let raw = b"# branch.oid abc\0# branch.head (detached)\0! ignored\0";
        let (name, probe) = parse_status_v2(raw).expect("status");
        assert_eq!(name, "HEAD");
        assert_eq!(branch_glyphs(&probe), "");
        assert!(probe.ahead.is_none() && probe.behind.is_none());
    }

    #[test]
    fn parse_status_v2_conflict_does_not_count_as_staged_or_unstaged() {
        let raw = b"# branch.head main\0u AA N... 1 2 3 4 a b c d only-conflict\0";
        let (_, probe) = parse_status_v2(raw).expect("status");
        assert!(probe.conflicted);
        assert!(!probe.staged && !probe.unstaged);
        assert_eq!(branch_glyphs(&probe), "!");
    }

    #[test]
    fn branch_cache_keeps_the_last_success_when_a_probe_fails() {
        let mut cache = BranchCache::new();
        let now = Instant::now();
        cache.poll_with(
            now,
            ProbeUpdate::Finished(Ok(Some((
                "main".into(),
                GitProbe {
                    unstaged: true,
                    ..GitProbe::clean()
                },
            )))),
        );
        assert_eq!(
            cache.shown().map(BranchSegment::text).as_deref(),
            Some("⎇ main*")
        );
        cache.poll_with(now, ProbeUpdate::Finished(Err(())));
        assert_eq!(
            cache.shown().map(BranchSegment::text).as_deref(),
            Some("⎇ main*")
        );
    }

    #[test]
    fn branch_cache_hides_the_segment_until_the_first_success() {
        let mut cache = BranchCache::new();
        let now = Instant::now();
        assert!(cache.shown().is_none());
        cache.poll_with(now, ProbeUpdate::Pending);
        assert!(cache.shown().is_none());
        cache.poll_with(now, ProbeUpdate::Finished(Ok(None)));
        assert!(cache.shown().is_none());
    }

    #[test]
    fn branch_cache_clears_the_segment_when_cwd_changes() {
        let mut cache = BranchCache::new();
        let now = Instant::now();
        cache.poll_with(
            now,
            ProbeUpdate::Finished(Ok(Some(("main".into(), GitProbe::clean())))),
        );
        cache.set_cwd(Path::new("/elsewhere"));
        assert!(cache.shown().is_none());
    }

    #[test]
    fn branch_cache_drops_a_timed_out_probe_and_keeps_the_snapshot() {
        let mut cache = BranchCache::new();
        let now = Instant::now();
        cache.poll_with(
            now,
            ProbeUpdate::Finished(Ok(Some(("main".into(), GitProbe::clean())))),
        );
        cache.begin_for_test(now);
        cache.poll(now + BRANCH_PROBE_TIMEOUT + Duration::from_millis(1));
        assert_eq!(
            cache.shown().map(BranchSegment::text).as_deref(),
            Some("⎇ main")
        );
        assert!(cache.inflight_is_none());
    }

    #[test]
    fn branch_cache_clears_shown_when_the_directory_is_not_a_repo() {
        let mut cache = BranchCache::new();
        let now = Instant::now();
        cache.poll_with(
            now,
            ProbeUpdate::Finished(Ok(Some(("main".into(), GitProbe::clean())))),
        );
        cache.poll_with(now, ProbeUpdate::Finished(Ok(None)));
        assert!(cache.shown().is_none());
    }

    #[test]
    fn parse_status_v2_missing_head_is_none_and_zero_ab_is_some() {
        assert!(parse_status_v2(b"# branch.oid abc\0? file\0").is_none());
        let (_, probe) = parse_status_v2(b"# branch.head main\0# branch.ab +0 -0\0").unwrap();
        assert_eq!((probe.ahead, probe.behind), (Some(0), Some(0)));
        assert_eq!(branch_glyphs(&probe), "");
    }

    #[test]
    fn branch_cache_does_not_drop_refresh_while_a_probe_is_in_flight() {
        let mut cache = BranchCache::new();
        let now = Instant::now();
        cache.begin_for_test(now);
        cache.request_refresh();
        cache.poll(now);
        assert!(cache.refresh_requested);
        assert!(!cache.inflight_is_none());
        cache.poll_with(
            now,
            ProbeUpdate::Finished(Ok(Some(("main".into(), GitProbe::clean())))),
        );
        assert!(cache.refresh_requested);
        assert!(cache.inflight_is_none());
    }

    #[test]
    fn parse_status_v2_xy_columns_are_index_then_worktree() {
        let (_, staged) = parse_status_v2(
            b"# branch.head main\0\
1 M. N... tracked\0",
        )
        .unwrap();
        assert!(staged.staged && !staged.unstaged);
        let (_, unstaged) = parse_status_v2(
            b"# branch.head main\0\
1 .M N... tracked\0",
        )
        .unwrap();
        assert!(unstaged.unstaged && !unstaged.staged);
        let (_, unknown) = parse_status_v2(
            b"# branch.head main\0\
1 U. N... conflict-like\0\
1 ?N N... weird\0",
        )
        .unwrap();
        assert!(!unknown.staged && !unknown.unstaged && !unknown.conflicted);
    }

    #[test]
    fn parse_status_v2_skips_rename_original_path() {
        let (_, probe) = parse_status_v2(
            b"# branch.head main\0\
2 R. N... 100644 100644 100644 abc def R100 new\0? not-untracked\0",
        )
        .unwrap();
        assert!(probe.staged);
        assert!(!probe.unstaged && !probe.untracked);
        let (_, both) = parse_status_v2(
            b"# branch.head main\0\
2 R. N... 100644 100644 100644 abc def R100 new\0old\0\
1 .M N... other\0",
        )
        .unwrap();
        assert!(both.staged && both.unstaged);
        assert!(!both.untracked);
    }

    #[test]
    fn branch_cache_timeout_ignores_a_ready_result() {
        let mut cache = BranchCache::new();
        let now = Instant::now();
        cache.poll_with(
            now,
            ProbeUpdate::Finished(Ok(Some(("main".into(), GitProbe::clean())))),
        );
        cache.begin_for_test(now);
        let generation = cache.generation;
        cache
            .tx
            .send(ProbeMsg {
                generation,
                result: Ok(Some((
                    "other".into(),
                    GitProbe {
                        unstaged: true,
                        ..GitProbe::clean()
                    },
                ))),
            })
            .unwrap();
        cache.poll(now + BRANCH_PROBE_TIMEOUT + Duration::from_millis(1));
        assert_eq!(
            cache.shown().map(BranchSegment::text).as_deref(),
            Some("⎇ main")
        );
        assert!(cache.inflight_is_none());
    }

    #[test]
    fn branch_cache_discards_a_late_message_from_an_abandoned_probe() {
        let mut cache = BranchCache::new();
        let now = Instant::now();
        cache.poll_with(
            now,
            ProbeUpdate::Finished(Ok(Some(("main".into(), GitProbe::clean())))),
        );
        cache.begin_for_test(now);
        let stale = cache.generation;
        cache.set_cwd(Path::new("/elsewhere"));
        assert!(cache.shown().is_none());
        cache.begin_for_test(now);
        cache
            .tx
            .send(ProbeMsg {
                generation: stale,
                result: Ok(Some(("other".into(), GitProbe::clean()))),
            })
            .unwrap();
        assert!(cache.poll(now).is_none());
        assert!(!cache.inflight_is_none());
    }

    #[test]
    fn probe_git_sees_unstaged_and_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        assert!(Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["init"])
            .status()
            .unwrap()
            .success());
        std::fs::write(path.join("tracked"), b"a").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["add", "tracked"])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .arg("-C")
            .arg(path)
            .args([
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "init",
            ])
            .status()
            .unwrap()
            .success());
        std::fs::write(path.join("tracked"), b"b").unwrap();
        std::fs::write(path.join("new"), b"c").unwrap();
        let (name, probe) = probe_git(path).unwrap().expect("repo");
        let head = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap();
        let head = String::from_utf8(head.stdout).unwrap();
        assert_eq!(name, head.trim());
        assert!(probe.unstaged && probe.untracked);
        assert!(!probe.staged && !probe.conflicted);
        assert_eq!(branch_glyphs(&probe), "*?");
    }

    #[test]
    fn probe_git_outside_a_repo_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(probe_git(dir.path()).ok(), Some(None));
    }

    #[test]
    fn probe_git_sees_stash_and_merge_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        assert!(Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["init"])
            .status()
            .unwrap()
            .success());
        std::fs::write(path.join("tracked"), b"a").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["add", "tracked"])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .arg("-C")
            .arg(path)
            .args([
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "init",
            ])
            .status()
            .unwrap()
            .success());
        std::fs::write(path.join("tracked"), b"b").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(path)
            .args([
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "stash",
                "push",
                "-m",
                "wip",
            ])
            .status()
            .unwrap()
            .success());
        let printed = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["rev-parse", "--git-path", "MERGE_HEAD"])
            .output()
            .unwrap();
        assert!(printed.status.success());
        let printed = String::from_utf8(printed.stdout).unwrap();
        let printed = printed.trim();
        let marker = if Path::new(printed).is_absolute() {
            PathBuf::from(printed)
        } else {
            path.join(printed)
        };
        std::fs::write(&marker, b"abc\n").unwrap();
        let (_, probe) = probe_git(path).unwrap().expect("repo");
        assert!(probe.stashed && probe.in_progress);
        assert!(!probe.unstaged && !probe.staged && !probe.untracked);
        assert_eq!(branch_glyphs(&probe), "|$");
    }

    #[test]
    fn probe_git_sees_in_progress_in_a_linked_worktree() {
        let repo = tempfile::tempdir().unwrap();
        let repo_path = repo.path();
        assert!(Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args(["init"])
            .status()
            .unwrap()
            .success());
        std::fs::write(repo_path.join("tracked"), b"a").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args(["add", "tracked"])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args([
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "-m",
                "init",
            ])
            .status()
            .unwrap()
            .success());
        let wt_root = tempfile::tempdir().unwrap();
        let wt = wt_root.path().join("wt");
        assert!(Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args(["worktree", "add", "--detach"])
            .arg(&wt)
            .status()
            .unwrap()
            .success());
        let printed = Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["rev-parse", "--git-path", "MERGE_HEAD"])
            .output()
            .unwrap();
        assert!(printed.status.success());
        let printed = String::from_utf8(printed.stdout).unwrap();
        let printed = printed.trim();
        assert!(
            Path::new(printed).is_absolute(),
            "linked worktree git-path should be absolute, got {printed}"
        );
        std::fs::write(printed, b"abc\n").unwrap();
        let (_, probe) = probe_git(&wt).unwrap().expect("worktree");
        assert!(probe.in_progress);
        assert_eq!(branch_glyphs(&probe), "|");
    }
}
