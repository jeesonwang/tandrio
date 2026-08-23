use std::fs;
use std::path::{Path, PathBuf};

use ignore::gitignore::GitignoreBuilder;
use nanobuild_tools::{
    build_gitignore, format_agents_md_discovery_reminder, git_root,
    parse_agents_md_discovery_reminder, AgentsMdTracker,
};

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn test_gitignore(root: &Path, patterns: &[&str]) -> ignore::gitignore::Gitignore {
    let mut builder = GitignoreBuilder::new(root);
    for pattern in patterns {
        builder.add_line(None, pattern).unwrap();
    }
    builder.build().unwrap()
}

#[test]
fn check_path_finds_new_agents_md() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sub = root.join("sub");
    write(&sub.join("AGENTS.md"), "sub instructions");

    let mut tracker = AgentsMdTracker::new();
    tracker.seed(vec![], Some(root.to_path_buf()), vec![], None);

    let results = tracker.check_path(&sub.join("foo.rs"));
    assert_eq!(results.len(), 1);
    assert!(results[0].ends_with("AGENTS.md"));
}

#[test]
fn check_path_ignores_agent_md_and_claude_md() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sub = root.join("sub");
    write(&sub.join("AGENT.md"), "agent");
    write(&sub.join("Claude.md"), "claude");
    write(&sub.join("AGENTS.md"), "keep");

    let mut tracker = AgentsMdTracker::new();
    tracker.seed(vec![], Some(root.to_path_buf()), vec![], None);

    let results = tracker.check_path(&sub.join("foo.rs"));
    assert_eq!(results.len(), 1);
    assert!(results[0].ends_with("AGENTS.md"));
}

#[test]
fn check_path_skips_already_reminded() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sub = root.join("sub");
    write(&sub.join("AGENTS.md"), "instructions");

    let mut tracker = AgentsMdTracker::new();
    tracker.seed(vec![], Some(root.to_path_buf()), vec![], None);

    assert_eq!(tracker.check_path(&sub.join("foo.rs")).len(), 1);
    assert!(tracker.check_path(&sub.join("bar.rs")).is_empty());
}

#[test]
fn check_path_skips_initial_discovery() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(&root.join("AGENTS.md"), "root");

    let mut tracker = AgentsMdTracker::new();
    tracker.seed(
        vec![root.join("AGENTS.md")],
        Some(root.to_path_buf()),
        vec![root.to_path_buf()],
        None,
    );

    assert!(tracker.check_path(&root.join("foo.rs")).is_empty());
}

#[test]
fn check_path_stops_at_git_root() {
    let tmp = tempfile::tempdir().unwrap();
    let outer = tmp.path();
    let repo = outer.join("repo");
    let sub = repo.join("sub");
    fs::create_dir_all(&sub).unwrap();
    write(&outer.join("AGENTS.md"), "above root");

    let mut tracker = AgentsMdTracker::new();
    tracker.seed(vec![], Some(repo.clone()), vec![], None);

    assert!(tracker.check_path(&sub.join("foo.rs")).is_empty());
}

#[test]
fn check_path_returns_empty_when_no_git_root() {
    let mut tracker = AgentsMdTracker::new();
    tracker.seed(vec![], None, vec![], None);
    assert!(tracker
        .check_path(Path::new("/any/path/file.rs"))
        .is_empty());
}

#[test]
fn check_path_skips_gitignored_agents_md() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let build_dir = root.join("build");
    write(&build_dir.join("AGENTS.md"), "build instructions");

    let gi = test_gitignore(&root, &["build/"]);
    let mut tracker = AgentsMdTracker::new();
    tracker.seed(vec![], Some(root.clone()), vec![], Some(gi));

    assert!(tracker.check_path(&build_dir.join("output.o")).is_empty());
}

#[test]
fn check_path_does_not_skip_non_gitignored() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let src_dir = root.join("src");
    write(&src_dir.join("AGENTS.md"), "src instructions");

    let gi = test_gitignore(&root, &["build/"]);
    let mut tracker = AgentsMdTracker::new();
    tracker.seed(vec![], Some(root.clone()), vec![], Some(gi));

    assert_eq!(tracker.check_path(&src_dir.join("main.rs")).len(), 1);
}

#[test]
fn on_compaction_refires_without_clearing_initial() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sub = root.join("sub");
    write(&root.join("AGENTS.md"), "root");
    write(&sub.join("AGENTS.md"), "sub");

    let mut tracker = AgentsMdTracker::new();
    tracker.seed(
        vec![root.join("AGENTS.md")],
        Some(root.to_path_buf()),
        vec![root.to_path_buf()],
        None,
    );

    assert_eq!(tracker.check_path(&sub.join("file.rs")).len(), 1);
    assert!(tracker.check_path(&sub.join("file2.rs")).is_empty());

    tracker.on_compaction();
    assert_eq!(tracker.check_path(&sub.join("file3.rs")).len(), 1);
    assert!(tracker.check_path(&root.join("foo.rs")).is_empty());
}

#[test]
fn check_path_discovers_parent_root_to_leaf() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let frontend = root.join("frontend");
    let apps = frontend.join("apps");
    fs::create_dir_all(&apps).unwrap();
    write(&frontend.join("AGENTS.md"), "frontend");
    write(&apps.join("AGENTS.md"), "apps");

    let mut tracker = AgentsMdTracker::new();
    tracker.seed(vec![], Some(root.to_path_buf()), vec![], None);

    let results = tracker.check_path(&apps.join("foo.ts"));
    assert_eq!(results.len(), 2);
    let text: Vec<_> = results
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    assert!(
        text[0].contains("frontend") && !text[0].contains("apps"),
        "root-to-leaf: {text:?}"
    );
    assert!(text[1].contains("apps"), "{text:?}");
}

#[test]
fn reminder_roundtrip_is_path_only() {
    let paths = vec![
        PathBuf::from("/repo/frontend/AGENTS.md"),
        PathBuf::from("/repo/frontend/apps/AGENTS.md"),
    ];
    let reminder = format_agents_md_discovery_reminder(&paths);
    assert!(reminder.contains("/repo/frontend/AGENTS.md"));
    assert!(!reminder.contains("frontend rules"));
    let parsed = parse_agents_md_discovery_reminder(&reminder).unwrap();
    assert_eq!(parsed, paths);
}

#[test]
fn git_root_finds_dot_git_and_build_gitignore_reads_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let sub = root.join("pkg");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(&sub).unwrap();
    write(&root.join(".gitignore"), "build/\n");

    assert_eq!(git_root(&sub).as_deref(), Some(root.as_path()));
    let gi = build_gitignore(&root).unwrap();
    assert!(gi
        .matched_path_or_any_parents(Path::new("build/out"), false)
        .is_ignore());
}
