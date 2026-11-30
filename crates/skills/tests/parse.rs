use std::path::Path;

use skills::{normalize_skill_name, parse_skill, SkillError, MAX_SKILL_DESCRIPTION_CHARS};

#[test]
fn parses_multiline_frontmatter_and_flags() {
    let parsed = skills::parse_skill(
        std::path::Path::new("/skills/review/SKILL.md"),
        "---\nname: review\ndescription: |\n  Review code.\n  Check tests.\nuser-invocable: false\n---\nDo review.\n",
    )
    .unwrap();
    assert_eq!(parsed.name, "review");
    assert!(!parsed.user_invocable);
    assert!(parsed.description.contains("Check tests."));
}

#[test]
fn parses_bom_and_crlf_frontmatter() {
    let mut text = String::from("\u{feff}");
    text.push_str("---\r\nname: review\r\ndescription: |\r\n  Review code.\r\n  Check tests.\r\nargument-hint: files\r\ndisable-model-invocation: true\r\n---\r\nDo review.\r\n");
    let parsed = parse_skill(Path::new("/skills/review/SKILL.md"), &text).unwrap();
    assert_eq!(parsed.name, "review");
    assert!(parsed.user_invocable);
    assert!(parsed.disable_model_invocation);
    assert_eq!(parsed.argument_hint.as_deref(), Some("files"));
    assert!(parsed.description.contains("Check tests."));
}

#[test]
fn no_frontmatter_uses_dirname_and_first_paragraph() {
    let parsed = parse_skill(
        Path::new("/skills/review/SKILL.md"),
        "# Title\n\nFirst paragraph continues\nhere.\n\nSecond paragraph.\n",
    )
    .unwrap();
    assert_eq!(parsed.name, "review");
    assert_eq!(parsed.description, "First paragraph continues\nhere.");
    assert!(parsed.user_invocable);
    assert!(!parsed.disable_model_invocation);
}

#[test]
fn invalid_yaml_does_not_fallback_to_body() {
    let err = parse_skill(
        Path::new("/skills/review/SKILL.md"),
        "---\nname: [unterminated\n---\nA valid looking body.\n",
    )
    .unwrap_err();
    assert!(matches!(err, SkillError::InvalidMetadata(_)));
}

#[test]
fn non_mapping_frontmatter_is_invalid() {
    let err = parse_skill(
        Path::new("/skills/review/SKILL.md"),
        "---\n- just\n- a list\n---\nBody.\n",
    )
    .unwrap_err();
    assert!(matches!(err, SkillError::InvalidMetadata(_)));
}

#[test]
fn empty_description_is_invalid() {
    let err = parse_skill(
        Path::new("/skills/review/SKILL.md"),
        "---\nname: review\ndescription: \"   \"\n---\n\n",
    )
    .unwrap_err();
    assert!(matches!(err, SkillError::InvalidMetadata(_)));
}

#[test]
fn missing_description_and_empty_body_is_invalid() {
    let err = parse_skill(
        Path::new("/skills/review/SKILL.md"),
        "---\nname: review\n---\n# Only a heading\n",
    )
    .unwrap_err();
    assert!(matches!(err, SkillError::InvalidMetadata(_)));
}

fn parse_named(path: &str, name: &str) -> Result<skills::SkillInfo, SkillError> {
    parse_skill(
        Path::new(path),
        &format!("---\nname: \"{name}\"\ndescription: ok\n---\nBody.\n"),
    )
}

#[test]
fn title_case_and_underscores_become_slugs() {
    assert_eq!(
        parse_named("/skills/presentations/SKILL.md", "Presentations")
            .unwrap()
            .name,
        "presentations"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "Review")
            .unwrap()
            .name,
        "review"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "re_view")
            .unwrap()
            .name,
        "re-view"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "my cool skill")
            .unwrap()
            .name,
        "my-cool-skill"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "tool-v1.2")
            .unwrap()
            .name,
        "tool-v1-2"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "-review-")
            .unwrap()
            .name,
        "review"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "").unwrap().name,
        "review"
    );
}

#[test]
fn invalid_frontmatter_name_falls_back_to_directory() {
    assert_eq!(
        parse_named("/skills/validdir/SKILL.md", "日本語")
            .unwrap()
            .name,
        "validdir"
    );
    assert_eq!(
        parse_named("/skills/validdir/SKILL.md", &"a".repeat(65))
            .unwrap()
            .name,
        "validdir"
    );
}

#[test]
fn missing_name_normalizes_directory() {
    let parsed = parse_skill(
        Path::new("/skills/My_Skill/SKILL.md"),
        "---\ndescription: Review code.\n---\nBody.\n",
    )
    .unwrap();
    assert_eq!(parsed.name, "my-skill");
}

#[test]
fn both_candidates_invalid_keeps_raw_in_error() {
    let err = parse_named("/skills/スライド/SKILL.md", "日本語").unwrap_err();
    let message = err.to_string();
    assert!(matches!(err, SkillError::InvalidName(_)), "{err:?}");
    assert!(message.contains("日本語"), "{message}");
    assert!(!message.contains("invalid skill name ''"), "{message}");
}

#[test]
fn too_long_name_and_invalid_directory_is_rejected() {
    let too_long = "a".repeat(65);
    let err = parse_named("/skills/スライド/SKILL.md", &too_long).unwrap_err();
    assert!(matches!(err, SkillError::InvalidName(_)), "{err:?}");
    assert!(err.to_string().contains(&too_long), "{err}");
}

#[test]
fn missing_name_uses_parent_directory() {
    let parsed = parse_skill(
        Path::new("/skills/code-review/SKILL.md"),
        "---\ndescription: Review code.\n---\nBody.\n",
    )
    .unwrap();
    assert_eq!(parsed.name, "code-review");
}

#[test]
fn unclosed_frontmatter_is_invalid() {
    let err = parse_skill(
        Path::new("/skills/review/SKILL.md"),
        "---\nname: review\ndescription: ok\nBody without closing fence.\n",
    )
    .unwrap_err();
    assert!(matches!(err, SkillError::InvalidMetadata(_)));
}

#[test]
fn description_is_capped_at_512_unicode_chars() {
    let long: String = "审".repeat(MAX_SKILL_DESCRIPTION_CHARS + 8);
    let text = format!("---\nname: review\ndescription: {long}\n---\nBody.\n");
    let parsed = parse_skill(Path::new("/skills/review/SKILL.md"), &text).unwrap();
    assert_eq!(
        parsed.description.chars().count(),
        MAX_SKILL_DESCRIPTION_CHARS
    );
}

#[test]
fn normalize_skill_name_normalizes_separators_and_case() {
    assert_eq!(normalize_skill_name("Presentations"), "presentations");
    assert_eq!(normalize_skill_name("my cool skill"), "my-cool-skill");
    assert_eq!(normalize_skill_name("My  Cool  Skill"), "my-cool-skill");
    assert_eq!(normalize_skill_name("re_view"), "re-view");
    assert_eq!(
        normalize_skill_name("narrate_crash_video"),
        "narrate-crash-video"
    );
    assert_eq!(normalize_skill_name("no__double"), "no-double");
    assert_eq!(normalize_skill_name("_leading"), "leading");
    assert_eq!(normalize_skill_name("trailing_"), "trailing");
    assert_eq!(normalize_skill_name("tool-v1.2"), "tool-v1-2");
    assert_eq!(normalize_skill_name(" -my-skill- "), "my-skill");
    assert_eq!(normalize_skill_name("-review-"), "review");
    assert_eq!(normalize_skill_name("日本語"), "");
    assert_eq!(normalize_skill_name("***"), "");
    assert_eq!(normalize_skill_name("---"), "");
    assert_eq!(normalize_skill_name(""), "");
    assert_eq!(normalize_skill_name("review"), "review");
    assert_eq!(normalize_skill_name(&"A".repeat(65)).len(), 65);
}
