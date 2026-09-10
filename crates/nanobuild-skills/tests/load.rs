use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nanobuild_skills::{
    discover, expand_template, load_prepared, load_skill, prepare_skill_call, DiscoveryRoots,
    InvocationSource, SkillError, SkillsConfig, MAX_SKILL_ARGS_BYTES, MAX_SKILL_FILE_BYTES,
};

#[test]
fn substituted_arguments_are_not_expanded_again() {
    let text = nanobuild_skills::expand_template(
        "$ARGUMENTS at ${SKILL_DIR}",
        "${SKILL_DIR}",
        std::path::Path::new("/skills/review"),
    )
    .unwrap();
    assert_eq!(text, "${SKILL_DIR} at /skills/review");
}

fn write_skill(dir: &Path, name: &str, frontmatter: &str, body: &str) -> PathBuf {
    let skill_dir = dir.join(name);
    fs::create_dir_all(&skill_dir).unwrap();
    let path = skill_dir.join("SKILL.md");
    fs::write(&path, format!("---\n{frontmatter}\n---\n{body}")).unwrap();
    path
}

fn write_named(dir: &Path, name: &str, body: &str) -> PathBuf {
    write_skill(
        dir,
        name,
        &format!("name: {name}\ndescription: skill {name}"),
        body,
    )
}

fn catalog_at(cwd: &Path, config: SkillsConfig) -> nanobuild_skills::SkillCatalog {
    discover(
        &DiscoveryRoots {
            cwd: cwd.to_path_buf(),
            git_root: None,
            user_dir: None,
            home: None,
            config_dir: None,
        },
        &config,
    )
    .unwrap()
}

fn native_root(tmp: &Path) -> PathBuf {
    tmp.join(".nanobuild").join("skills")
}

fn chmod_file(path: &Path, mode: u32) {
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(mode);
    fs::set_permissions(path, perms).unwrap();
}

#[test]
fn expands_arguments_and_skill_dir_in_one_scan() {
    let text = expand_template(
        "dir=${SKILL_DIR}\nargs=$ARGUMENTS\nagain=$ARGUMENTS",
        "HEAD",
        Path::new("/skills/review"),
    )
    .unwrap();
    assert_eq!(text, "dir=/skills/review\nargs=HEAD\nagain=HEAD");
}

#[test]
fn missing_arguments_token_appends_args() {
    let text = expand_template("body only", "HEAD~1", Path::new("/skills/review")).unwrap();
    assert_eq!(text, "body only\nARGUMENTS: HEAD~1");
}

#[test]
fn empty_args_do_not_append() {
    let text = expand_template("body only", "", Path::new("/skills/review")).unwrap();
    assert_eq!(text, "body only");
}

#[test]
fn arguments_index_token_stays_literal() {
    let text = expand_template(
        "Run $ARGUMENTS[0] then $ARGUMENTS",
        "HEAD",
        Path::new("/skills/review"),
    )
    .unwrap();
    assert_eq!(text, "Run $ARGUMENTS[0] then HEAD");
}

#[test]
fn command_substitution_and_positional_tokens_stay_literal() {
    let text = expand_template(
        "run $(touch pwned) and $1 then ${FOO}",
        "safe",
        Path::new("/skills/review"),
    )
    .unwrap();
    assert!(text.contains("$(touch pwned)"));
    assert!(text.contains("$1"));
    assert!(text.contains("${FOO}"));
    assert!(text.contains("safe"));
}

#[test]
fn args_over_8kib_are_rejected() {
    let args = "x".repeat(MAX_SKILL_ARGS_BYTES + 1);
    let err = expand_template("$ARGUMENTS", &args, Path::new("/skills/review")).unwrap_err();
    assert!(matches!(err, SkillError::Limit(_)));
}

#[test]
fn expanded_content_over_256kib_is_rejected() {
    let body = format!("{} $ARGUMENTS", "x".repeat(MAX_SKILL_FILE_BYTES - 5));
    let err = expand_template(&body, "overflow", Path::new("/skills/review")).unwrap_err();
    assert!(matches!(err, SkillError::Limit(_)));
}

#[test]
fn s3_eligibility_covers_user_and_model() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    write_named(&root, "both", "both body $ARGUMENTS");
    write_skill(
        &root,
        "model-only",
        "name: model-only\ndescription: model only\nuser-invocable: false",
        "model body",
    );
    write_skill(
        &root,
        "user-only",
        "name: user-only\ndescription: user only\ndisable-model-invocation: true",
        "user body",
    );
    write_skill(
        &root,
        "neither",
        "name: neither\ndescription: neither\nuser-invocable: false\ndisable-model-invocation: true",
        "neither body",
    );
    write_named(&root, "off", "disabled body");
    let catalog = catalog_at(
        tmp.path(),
        SkillsConfig {
            disabled: vec!["off".into()],
            ..SkillsConfig::default()
        },
    );

    let cases = [
        ("off", InvocationSource::User, false),
        ("off", InvocationSource::Model, false),
        ("both", InvocationSource::User, true),
        ("both", InvocationSource::Model, true),
        ("model-only", InvocationSource::User, false),
        ("model-only", InvocationSource::Model, true),
        ("user-only", InvocationSource::User, true),
        ("user-only", InvocationSource::Model, false),
        ("neither", InvocationSource::User, false),
        ("neither", InvocationSource::Model, false),
    ];
    for (name, source, allowed) in cases {
        let result = load_skill(&catalog, name, "arg", source);
        if allowed {
            let loaded =
                result.unwrap_or_else(|err| panic!("{name}/{source:?} should load: {err}"));
            assert_eq!(loaded.name, name);
            assert!(
                loaded.content.contains("body") || loaded.content.contains("ARGUMENTS: arg"),
                "{name} content {}",
                loaded.content
            );
        } else {
            let err = result.expect_err(&format!("{name}/{source:?} should be denied"));
            if name == "off" {
                assert!(
                    matches!(err, SkillError::Disabled(ref got) if got == "off"),
                    "{name}/{source:?}: {err:?}"
                );
            } else {
                assert!(
                    matches!(err, SkillError::InvocationDenied(_)),
                    "{name}/{source:?}: {err:?}"
                );
            }
        }
    }
}

#[test]
fn unknown_skill_does_not_read_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    let path = write_named(&root, "review", "secret-body");
    let catalog = catalog_at(tmp.path(), SkillsConfig::default());
    chmod_file(&path, 0o000);
    let err = load_skill(&catalog, "missing", "", InvocationSource::Model).unwrap_err();
    chmod_file(&path, 0o644);
    assert!(matches!(err, SkillError::NotFound(name) if name == "missing"));
}

#[test]
fn disabled_skill_does_not_read_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    let path = write_named(&root, "review", "secret-body");
    let catalog = catalog_at(
        tmp.path(),
        SkillsConfig {
            disabled: vec!["review".into()],
            ..SkillsConfig::default()
        },
    );
    chmod_file(&path, 0o000);
    let err = load_skill(&catalog, "review", "", InvocationSource::Model).unwrap_err();
    chmod_file(&path, 0o644);
    assert!(matches!(err, SkillError::Disabled(name) if name == "review"));
}

#[test]
fn changed_file_is_rejected_without_new_body() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    let path = write_named(&root, "review", "original-body");
    let catalog = catalog_at(tmp.path(), SkillsConfig::default());
    fs::write(
        &path,
        "---\nname: review\ndescription: skill review\n---\nNEW-SECRET\n",
    )
    .unwrap();
    let err = load_skill(&catalog, "review", "", InvocationSource::Model).unwrap_err();
    assert!(matches!(err, SkillError::Changed(_)));
    assert!(!err.to_string().contains("NEW-SECRET"));
}

#[test]
fn deleted_file_fails_to_load() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    let path = write_named(&root, "review", "original-body");
    let catalog = catalog_at(tmp.path(), SkillsConfig::default());
    fs::remove_file(&path).unwrap();
    let err = load_skill(&catalog, "review", "", InvocationSource::Model).unwrap_err();
    assert!(matches!(err, SkillError::Io(_) | SkillError::Changed(_)));
}

#[test]
fn leaf_symlink_escape_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    let path = write_named(&root, "review", "original-body");
    let catalog = catalog_at(tmp.path(), SkillsConfig::default());
    let outside = tmp.path().join("outside.txt");
    fs::write(&outside, "ESCAPED-SECRET").unwrap();
    fs::remove_file(&path).unwrap();
    symlink(&outside, &path).unwrap();
    let err = load_skill(&catalog, "review", "", InvocationSource::Model).unwrap_err();
    assert!(
        matches!(err, SkillError::OutsideRoot(_) | SkillError::Io(_)),
        "{err:?}"
    );
    assert!(!err.to_string().contains("ESCAPED-SECRET"));
}

#[test]
fn parent_symlink_escape_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    write_named(&root, "review", "original-body");
    let catalog = catalog_at(tmp.path(), SkillsConfig::default());
    let skill_dir = root.join("review");
    let real = tmp.path().join("review.real");
    fs::rename(&skill_dir, &real).unwrap();
    let evil = tmp.path().join("evil");
    fs::create_dir_all(&evil).unwrap();
    fs::write(evil.join("SKILL.md"), "ESCAPED-SECRET").unwrap();
    symlink(&evil, &skill_dir).unwrap();
    let err = load_skill(&catalog, "review", "", InvocationSource::Model).unwrap_err();
    assert!(
        matches!(err, SkillError::OutsideRoot(_) | SkillError::Io(_)),
        "{err:?}"
    );
    assert!(!err.to_string().contains("ESCAPED-SECRET"));
}

#[test]
fn prepared_call_keeps_original_path_and_hash_after_catalog_swap() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    write_named(&root, "review", "first-body $ARGUMENTS");
    let first = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    let prepared =
        prepare_skill_call(Arc::clone(&first), "review", "one", InvocationSource::Model).unwrap();
    assert_eq!(prepared.source, InvocationSource::Model);

    fs::write(
        root.join("review").join("SKILL.md"),
        "---\nname: review\ndescription: skill review\n---\nsecond-body $ARGUMENTS\n",
    )
    .unwrap();
    let second = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    let err = load_prepared(&prepared).unwrap_err();
    assert!(matches!(err, SkillError::Changed(_)));

    let loaded = load_prepared(
        &prepare_skill_call(second, "review", "two", InvocationSource::Model).unwrap(),
    )
    .unwrap();
    assert!(loaded.content.contains("second-body"));
    assert!(loaded.content.contains("two"));
    assert!(!loaded.content.contains("first-body"));
}

#[test]
fn user_source_is_not_filtered_as_model() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    write_skill(
        &root,
        "user-only",
        "name: user-only\ndescription: user only\ndisable-model-invocation: true",
        "user body $ARGUMENTS",
    );
    let catalog = Arc::new(catalog_at(tmp.path(), SkillsConfig::default()));
    let prepared = prepare_skill_call(
        Arc::clone(&catalog),
        "user-only",
        "from-user",
        InvocationSource::User,
    )
    .unwrap();
    assert_eq!(prepared.source, InvocationSource::User);
    let loaded = load_prepared(&prepared).unwrap();
    assert!(loaded.content.contains("user body"));
    assert!(loaded.content.contains("from-user"));

    let err = prepare_skill_call(catalog, "user-only", "", InvocationSource::Model).unwrap_err();
    assert!(matches!(err, SkillError::InvocationDenied(_)));
}

#[test]
fn exact_name_lookup_rejects_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    let path = write_named(&root, "review", "body");
    let catalog = catalog_at(tmp.path(), SkillsConfig::default());
    let err = load_skill(
        &catalog,
        path.to_str().unwrap(),
        "",
        InvocationSource::Model,
    )
    .unwrap_err();
    assert!(matches!(err, SkillError::NotFound(_)));
}

#[test]
fn fenced_bash_is_not_executed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = native_root(tmp.path());
    let marker = tmp.path().join("pwned");
    write_named(
        &root,
        "review",
        &format!(
            "```bash\ntouch {}\n```\n$(touch {})\n",
            marker.display(),
            marker.display()
        ),
    );
    let catalog = catalog_at(tmp.path(), SkillsConfig::default());
    let loaded = load_skill(&catalog, "review", "", InvocationSource::Model).unwrap();
    assert!(loaded.content.contains("```bash"));
    assert!(loaded.content.contains("$(touch"));
    assert!(!marker.exists());
}
