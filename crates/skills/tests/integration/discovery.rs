use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use skills::{
    discover, DiscoveryRoots, SkillDiagnosticKind, SkillError, SkillsConfig, MAX_SKILLS,
    MAX_SKILL_DEPTH, MAX_SKILL_ENTRIES_PER_ROOT, MAX_SKILL_FILE_BYTES,
};

fn write_skill(dir: &Path, name: &str, description: &str) -> PathBuf {
    let skill_dir = dir.join(name);
    fs::create_dir_all(&skill_dir).unwrap();
    let path = skill_dir.join("SKILL.md");
    fs::write(
        &path,
        format!("---\nname: {name}\ndescription: {description}\n---\nBody for {name}.\n"),
    )
    .unwrap();
    path
}

fn write_named_skill(dir: &Path, folder: &str, name: &str, description: &str) -> PathBuf {
    let skill_dir = dir.join(folder);
    fs::create_dir_all(&skill_dir).unwrap();
    let path = skill_dir.join("SKILL.md");
    fs::write(
        &path,
        format!("---\nname: {name}\ndescription: {description}\n---\nBody for {name}.\n"),
    )
    .unwrap();
    path
}

fn roots_for(
    cwd: &Path,
    git_root: Option<&Path>,
    user_dir: Option<&Path>,
    home: Option<&Path>,
) -> DiscoveryRoots {
    DiscoveryRoots {
        cwd: cwd.to_path_buf(),
        git_root: git_root.map(Path::to_path_buf),
        user_dir: user_dir.map(Path::to_path_buf),
        home: home.map(Path::to_path_buf),
        config_dir: None,
    }
}

fn fixture_tree() -> (
    tempfile::TempDir,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let cwd = repo.join("sub");
    let user_dir = tmp.path().join("user");
    let home = tmp.path().join("home");
    let extra = tmp.path().join("extra");
    fs::create_dir_all(cwd.join(".git")).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();

    write_skill(
        &repo.join(".tandrio").join("skills"),
        "review",
        "far-native",
    );
    write_skill(&repo.join(".agents").join("skills"), "review", "far-extra");
    write_skill(
        &cwd.join(".tandrio").join("skills"),
        "review",
        "near-native",
    );
    write_skill(&cwd.join(".agents").join("skills"), "review", "near-extra");
    write_skill(&user_dir.join("skills"), "review", "user");
    write_skill(&home.join(".agents").join("skills"), "review", "home");
    write_skill(&extra, "review", "explicit");
    (tmp, repo, cwd, user_dir, home, extra)
}

fn desc(catalog: &skills::SkillCatalog, name: &str) -> String {
    catalog.get(name).unwrap().description.clone()
}

#[test]
fn nearer_layer_wins_over_farther_and_user_home_extra() {
    let (_tmp, repo, cwd, user_dir, home, extra) = fixture_tree();
    let catalog = discover(
        &roots_for(&cwd, Some(&repo), Some(&user_dir), Some(&home)),
        &SkillsConfig {
            paths: vec![extra.to_string_lossy().into_owned()],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "near-native");
    let path = catalog.resolve("review").unwrap().path.clone();
    assert!(path.ends_with(Path::new(".tandrio/skills/review/SKILL.md")));
    assert!(path.components().any(|c| c.as_os_str() == "sub"));
}

#[test]
fn native_directory_wins_over_extra_at_same_layer() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_skill(
        &repo.join(".tandrio").join("skills"),
        "review",
        "root-native",
    );
    write_skill(&repo.join(".agents").join("skills"), "review", "root-extra");
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "root-native");
}

#[test]
fn nearer_extra_wins_over_farther_native() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let cwd = repo.join("sub");
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_skill(
        &repo.join(".tandrio").join("skills"),
        "review",
        "far-native",
    );
    write_skill(&cwd.join(".agents").join("skills"), "review", "near-extra");
    let catalog = discover(
        &roots_for(&cwd, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "near-extra");
}

#[test]
fn explicit_roots_are_lowest_priority() {
    let (_tmp, repo, cwd, user_dir, home, extra) = fixture_tree();
    fs::remove_dir_all(cwd.join(".tandrio")).unwrap();
    fs::remove_dir_all(cwd.join(".agents")).unwrap();
    fs::remove_dir_all(repo.join(".tandrio")).unwrap();
    fs::remove_dir_all(repo.join(".agents")).unwrap();
    fs::remove_dir_all(user_dir.join("skills")).unwrap();
    fs::remove_dir_all(home.join(".agents")).unwrap();
    write_skill(&cwd.join(".tandrio").join("skills"), "other", "cwd-other");
    let catalog = discover(
        &roots_for(&cwd, Some(&repo), Some(&user_dir), Some(&home)),
        &SkillsConfig {
            paths: vec![extra.to_string_lossy().into_owned()],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "explicit");
    assert_eq!(desc(&catalog, "other"), "cwd-other");
}

#[test]
fn ignore_allows_lower_priority_fallback() {
    let (_tmp, repo, cwd, user_dir, home, extra) = fixture_tree();
    let ignore = cwd
        .join(".tandrio")
        .join("skills")
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let catalog = discover(
        &roots_for(&cwd, Some(&repo), Some(&user_dir), Some(&home)),
        &SkillsConfig {
            paths: vec![extra.to_string_lossy().into_owned()],
            ignore: vec![ignore],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "near-extra");
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::Ignored));
}

#[test]
fn disabled_does_not_fallback() {
    let (_tmp, repo, cwd, user_dir, home, extra) = fixture_tree();
    let catalog = discover(
        &roots_for(&cwd, Some(&repo), Some(&user_dir), Some(&home)),
        &SkillsConfig {
            paths: vec![extra.to_string_lossy().into_owned()],
            disabled: vec!["review".into()],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "near-native");
    assert!(!catalog.get("review").unwrap().enabled);
    assert!(matches!(
        catalog.resolve("review"),
        Err(SkillError::Disabled(_))
    ));
}

#[test]
fn canonical_path_is_deduplicated() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skill = write_skill(&repo.join(".tandrio").join("skills"), "review", "only-once");
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig {
            paths: vec![skill.parent().unwrap().to_string_lossy().into_owned()],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(desc(&catalog, "review"), "only-once");
    assert!(!catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::Conflict));
}

#[test]
fn same_level_conflict_picks_lexicographic_path() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skills = repo.join(".tandrio").join("skills");
    write_named_skill(&skills, "zzz", "clash", "from-zzz");
    write_named_skill(&skills, "aaa", "clash", "from-aaa");
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert_eq!(desc(&catalog, "clash"), "from-aaa");
    assert!(catalog
        .resolve("clash")
        .unwrap()
        .path
        .ends_with("aaa/SKILL.md"));
    let winner = catalog.resolve("clash").unwrap().path.display().to_string();
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::Conflict && d.message.contains(&winner)));
}

#[test]
fn without_git_root_only_cwd_is_scanned() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let cwd = repo.join("sub");
    write_skill(
        &repo.join(".tandrio").join("skills"),
        "review",
        "parent-native",
    );
    write_skill(&cwd.join(".tandrio").join("skills"), "local", "cwd-only");
    let catalog = discover(&roots_for(&cwd, None, None, None), &SkillsConfig::default()).unwrap();
    assert!(catalog.get("review").is_none());
    assert_eq!(desc(&catalog, "local"), "cwd-only");
}

#[test]
fn does_not_follow_in_tree_directory_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skills = repo.join(".tandrio").join("skills");
    write_skill(&skills, "review", "real");
    let outside = tmp.path().join("outside");
    write_skill(&outside, "escaped", "from-outside");
    symlink(&outside, skills.join("link-out")).unwrap();
    symlink(skills.join("review"), skills.join("loop")).unwrap();
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert!(catalog.get("escaped").is_none());
    assert_eq!(catalog.len(), 1);
    assert_eq!(desc(&catalog, "review"), "real");
}

#[test]
fn file_symlink_outside_root_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skills = repo.join(".tandrio").join("skills").join("review");
    fs::create_dir_all(&skills).unwrap();
    let outside = tmp.path().join("outside.md");
    fs::write(
        &outside,
        "---\nname: review\ndescription: escaped\n---\nBody.\n",
    )
    .unwrap();
    symlink(&outside, skills.join("SKILL.md")).unwrap();
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert!(catalog.get("review").is_none());
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::OutsideRoot));
}

#[test]
fn depth_limit_fails_the_root_without_partial_success() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let mut dir = repo.join(".tandrio").join("skills");
    write_skill(&dir, "ok", "shallow");
    for i in 0..=MAX_SKILL_DEPTH {
        dir = dir.join(format!("d{i}"));
    }
    write_skill(&dir, "deep", "too-deep");
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .expect("other skills must not be wiped by a root limit");
    assert!(catalog.get("deep").is_none());
    assert!(
        catalog.get("ok").is_none(),
        "limited root must not partial-publish"
    );
    assert!(
        catalog
            .diagnostics()
            .iter()
            .any(|d| d.kind == SkillDiagnosticKind::Limit && d.message.contains("depth")),
        "{:?}",
        catalog.diagnostics()
    );
}

#[test]
fn sibling_root_survives_depth_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let mut dir = repo.join(".tandrio").join("skills");
    for i in 0..=MAX_SKILL_DEPTH {
        dir = dir.join(format!("d{i}"));
    }
    write_skill(&dir, "deep", "too-deep");
    write_skill(&repo.join(".agents").join("skills"), "review", "kept");
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .expect("sibling root must survive");
    assert_eq!(desc(&catalog, "review"), "kept");
    assert!(catalog.get("deep").is_none());
    assert!(
        catalog
            .diagnostics()
            .iter()
            .any(|d| d.kind == SkillDiagnosticKind::Limit),
        "{:?}",
        catalog.diagnostics()
    );
}

#[test]
fn skill_at_max_depth_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let mut dir = repo.join(".tandrio").join("skills");
    for i in 0..MAX_SKILL_DEPTH {
        dir = dir.join(format!("d{i}"));
    }
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: edge\ndescription: at-limit\n---\nBody.\n",
    )
    .unwrap();
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert_eq!(desc(&catalog, "edge"), "at-limit");
}

#[test]
fn entry_limit_fails_the_root() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skills = repo.join(".tandrio").join("skills");
    fs::create_dir_all(&skills).unwrap();
    for i in 0..=MAX_SKILL_ENTRIES_PER_ROOT {
        fs::write(skills.join(format!("f{i}.txt")), "x").unwrap();
    }
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .expect("entry limit is a root diagnostic");
    assert!(catalog.is_empty());
    assert!(
        catalog
            .diagnostics()
            .iter()
            .any(|d| d.kind == SkillDiagnosticKind::Limit && d.message.contains("entries")),
        "{:?}",
        catalog.diagnostics()
    );
}

#[test]
fn oversized_file_fails_the_root() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skill_dir = repo.join(".tandrio").join("skills").join("review");
    fs::create_dir_all(&skill_dir).unwrap();
    let mut body = String::from("---\nname: review\ndescription: big\n---\n");
    body.extend(std::iter::repeat_n('x', MAX_SKILL_FILE_BYTES));
    fs::write(skill_dir.join("SKILL.md"), body).unwrap();
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .expect("oversized file is a diagnostic");
    assert!(catalog.get("review").is_none());
    assert!(
        catalog.diagnostics().iter().any(|d| {
            d.kind == SkillDiagnosticKind::Limit
                && (d.message.contains("bytes") || d.message.contains("size"))
        }),
        "{:?}",
        catalog.diagnostics()
    );
}

#[test]
fn skill_count_limit_fails_without_truncating() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skills = repo.join(".tandrio").join("skills");
    for i in 0..=MAX_SKILLS {
        write_skill(&skills, &format!("s{i:03}"), "n");
    }
    let err = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap_err();
    match err {
        SkillError::Limit(message) => {
            assert!(
                message.contains("256") || message.to_lowercase().contains("skill"),
                "{message}"
            );
        }
        other => panic!("expected Limit, got {other:?}"),
    }
}

#[test]
fn non_utf8_and_bad_yaml_are_diagnostics_not_winners() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skills = repo.join(".tandrio").join("skills");
    write_skill(&skills, "ok", "good");
    let bad_yaml = skills.join("bad").join("SKILL.md");
    fs::create_dir_all(bad_yaml.parent().unwrap()).unwrap();
    fs::write(&bad_yaml, "---\nname: [broken\n---\nBody.\n").unwrap();
    let binary = skills.join("bin").join("SKILL.md");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::write(&binary, [0xff, 0xfe, b'-', b'-', b'-']).unwrap();
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(desc(&catalog, "ok"), "good");
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::InvalidMetadata));
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::NotUtf8));
}

#[test]
fn empty_description_and_illegal_name_are_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skills = repo.join(".tandrio").join("skills");
    let empty = skills.join("empty").join("SKILL.md");
    fs::create_dir_all(empty.parent().unwrap()).unwrap();
    fs::write(&empty, "---\nname: empty\n---\n# heading only\n").unwrap();
    let illegal = skills.join("日本語").join("SKILL.md");
    fs::create_dir_all(illegal.parent().unwrap()).unwrap();
    fs::write(&illegal, "Just a body with no name.\n").unwrap();
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert!(catalog.is_empty());
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::InvalidMetadata));
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::InvalidName));
}

#[test]
fn unknown_execution_fields_are_diagnosed() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let skill_dir = repo.join(".tandrio").join("skills").join("review");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: ok\nallowed-tools: [bash]\nmodel: gpt-5\neffort: high\ncontext: fork\nagent: helper\nhooks: {}\npaths: [src]\ncolor: blue\n---\nBody.\n",
    )
    .unwrap();
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "ok");
    let exec = catalog
        .diagnostics()
        .iter()
        .filter(|d| d.kind == SkillDiagnosticKind::UnsupportedExecution)
        .count();
    assert_eq!(exec, 7, "{:?}", catalog.diagnostics());
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::UnknownField && d.message.contains("color")));
}

#[test]
fn hash_uses_complete_bounded_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let path = write_skill(&repo.join(".tandrio").join("skills"), "review", "hashed");
    let bytes = fs::read(&path).unwrap();
    let expected = format!("{:x}", Sha256::digest(&bytes));
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert_eq!(catalog.resolve("review").unwrap().hash, expected);
}

#[test]
fn relative_paths_resolve_against_config_dir_not_user_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let user_dir = tmp.path().join("user");
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_skill(&user_dir.join("team-skills"), "wrong", "from-user-dir");
    write_skill(&config_dir.join("team-skills"), "review", "from-config-dir");
    let mut roots = roots_for(&repo, Some(&repo), Some(&user_dir), None);
    roots.config_dir = Some(config_dir);
    let catalog = discover(
        &roots,
        &SkillsConfig {
            paths: vec!["team-skills".into()],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "from-config-dir");
    assert!(catalog.get("wrong").is_none());
}

#[test]
fn home_tilde_paths_use_injected_home() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_skill(&home.join("team-skills"), "review", "from-tilde");
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, Some(&home)),
        &SkillsConfig {
            paths: vec!["~/team-skills".into()],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "from-tilde");
}

#[test]
fn disabled_config_does_not_scan() {
    let (_tmp, repo, cwd, user_dir, home, extra) = fixture_tree();
    let catalog = discover(
        &roots_for(&cwd, Some(&repo), Some(&user_dir), Some(&home)),
        &SkillsConfig {
            enabled: false,
            paths: vec![extra.to_string_lossy().into_owned()],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    assert!(catalog.is_empty());
}

#[test]
fn overridden_skill_is_diagnosed() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let cwd = repo.join("sub");
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_skill(
        &repo.join(".tandrio").join("skills"),
        "review",
        "far-native",
    );
    write_skill(
        &cwd.join(".tandrio").join("skills"),
        "review",
        "near-native",
    );
    let catalog = discover(
        &roots_for(&cwd, Some(&repo), None, None),
        &SkillsConfig::default(),
    )
    .unwrap();
    assert_eq!(desc(&catalog, "review"), "near-native");
    let winner = catalog
        .resolve("review")
        .unwrap()
        .path
        .display()
        .to_string();
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.kind == SkillDiagnosticKind::Overridden && d.message.contains(&winner)));
}

#[test]
fn title_case_name_is_cataloged_as_slug() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_named_skill(
        &repo.join(".tandrio").join("skills"),
        "presentations",
        "Presentations",
        "slides",
    );
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig {
            disabled: vec!["Presentations".into()],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    let skill = catalog.get("presentations").expect("slug in catalog");
    assert_eq!(skill.name, "presentations");
    assert!(!skill.enabled);
    assert!(matches!(
        catalog.resolve("Presentations"),
        Err(SkillError::Disabled(_))
    ));
    assert!(
        catalog.diagnostics().is_empty(),
        "{:?}",
        catalog.diagnostics()
    );
}

#[test]
fn only_explicit_missing_skill_paths_are_diagnosed() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let roots = roots_for(cwd, Some(cwd), None, None);
    let mut config = SkillsConfig::default();
    assert!(discover(&roots, &config).unwrap().diagnostics().is_empty());
    config.paths.push("missing".into());
    let catalog = discover(&roots, &config).unwrap();
    assert_eq!(catalog.diagnostics().len(), 1);
    let diagnostic = &catalog.diagnostics()[0];
    assert_eq!(diagnostic.kind, SkillDiagnosticKind::MissingPath);
    assert_eq!(diagnostic.path, cwd.join("missing"));
}

#[test]
fn startup_diagnostics_normalize_missing_ignored_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::create_dir(cwd.join("existing")).unwrap();
    let config = SkillsConfig {
        paths: vec!["existing/../missing".into(), "missing-other".into()],
        ignore: vec!["existing/../missing".into()],
        ..Default::default()
    };
    let catalog = discover(&roots_for(cwd, Some(cwd), None, None), &config).unwrap();
    let visible: Vec<_> = catalog.startup_diagnostics().collect();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].path, cwd.join("missing-other"));
    assert_eq!(catalog.diagnostics().len(), 2);
    assert!(catalog
        .diagnostics()
        .iter()
        .all(|d| d.kind == SkillDiagnosticKind::MissingPath));
}

#[test]
fn startup_diagnostics_filter_paths_and_resolved_names_without_losing_details() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let root = cwd.join(".agents/skills");
    for (folder, body) in [
        ("ignored/broken", "---\nname: [invalid\n---\nBody"),
        ("ignored/extra", "---\nunknown: true\n---\nBody"),
        (
            "custom",
            "---\nname: Disabled_Name\nunknown: true\n---\nBody",
        ),
        (
            "custom-invalid",
            "---\nname: disabled-name\ndescription: ''\n---\nBody",
        ),
        ("visible", "---\nname: visible\ndescription: ''\n---\nBody"),
    ] {
        let path = root.join(folder);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("SKILL.md"), body).unwrap();
    }
    let config = SkillsConfig {
        disabled: vec!["disabled-name".into()],
        ignore: vec![".agents/skills/ignored".into()],
        ..Default::default()
    };
    let catalog = discover(&roots_for(cwd, Some(cwd), None, None), &config).unwrap();
    let visible: Vec<_> = catalog.startup_diagnostics().collect();
    assert_eq!(visible.len(), 1);
    assert!(visible[0].path.ends_with("visible/SKILL.md"));
    assert_eq!(catalog.diagnostics().len(), 6);
    assert!(catalog
        .diagnostics()
        .iter()
        .any(|d| d.path.ends_with("ignored/broken/SKILL.md")));
    assert!(!catalog.get("disabled-name").unwrap().enabled);
}
