use std::path::Path;

use nanobuild_skills::{parse_skill, SkillError, MAX_SKILL_DESCRIPTION_CHARS};

#[test]
fn parses_multiline_frontmatter_and_flags() {
    let parsed = nanobuild_skills::parse_skill(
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

#[test]
fn invalid_name_is_rejected() {
    let too_long = "a".repeat(65);
    for name in [
        "-review",
        "review-",
        "Review",
        "re_view",
        "",
        too_long.as_str(),
    ] {
        let text = format!("---\nname: \"{name}\"\ndescription: ok\n---\nBody.\n");
        let err = parse_skill(Path::new("/skills/review/SKILL.md"), &text).unwrap_err();
        assert!(
            matches!(err, SkillError::InvalidName(_)),
            "expected InvalidName for {name:?}, got {err:?}"
        );
    }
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
