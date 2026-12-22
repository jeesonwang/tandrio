use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use skills::{
    load_prepared, prepare_skill_call, InvocationSource, LoadedSkill, PreparedSkillCall,
    SkillCatalog, SkillError,
};

use crate::tool::{permission_denied, ClassifierProjection, Tool, ToolContext, ToolRunResult};
use crate::{
    bounded_display_text, sanitize_display_text, skill_header_summary, SkillDisplay,
    ToolDisplayData, TOOL_DISPLAY_VERSION,
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadSkillArgs {
    #[schemars(description = "Exact skill name from the published catalog.")]
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_optional_string_default")]
    #[schemars(description = "Optional arguments substituted for $ARGUMENTS. Defaults to empty.")]
    pub args: String,
}

fn deserialize_optional_string_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

pub struct LoadSkillTool {
    pub catalog: Arc<SkillCatalog>,
}

impl LoadSkillTool {
    pub fn new(catalog: Arc<SkillCatalog>) -> Self {
        Self { catalog }
    }

    pub async fn run_prepared(ctx: &ToolContext, prepared: PreparedSkillCall) -> ToolRunResult {
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&prepared.path, &ctx.read_phase))
        {
            return permission_denied("");
        }
        let args = prepared.args.clone();
        let allow_canonicalize = ctx.is_local_native_file_io();
        if let Some(source) = &ctx.discovery {
            return match skills::load_prepared_from(&prepared, source.as_ref()).await {
                Ok(loaded) => loaded_result(loaded, &args),
                Err(err) => skill_fail(err, ctx.home_dir.as_deref(), allow_canonicalize),
            };
        }
        let home_dir = ctx.home_dir.clone();
        match tokio::task::spawn_blocking(move || load_prepared(&prepared)).await {
            Ok(Ok(loaded)) => loaded_result(loaded, &args),
            Ok(Err(err)) => skill_fail(err, home_dir.as_deref(), allow_canonicalize),
            Err(err) => ToolRunResult::new(
                false,
                format!("skill load failed: {err}"),
                "skill load failed",
            ),
        }
    }
}

#[async_trait]
impl Tool for LoadSkillTool {
    type Args = LoadSkillArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "load_skill"
    }

    fn search_hint(&self) -> &'static str {
        "skill load instructions workflow"
    }

    fn description(&self) -> &'static str {
        "Load a requested or clearly applicable skill by exact catalog name before starting its workflow. \
         Reuse instructions already in context for the same arguments. \
         Follow the returned workflow within scope. Resolve relative resource paths against base_directory. \
         Loading does not execute scripts, change models or grant extra tool permissions."
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let name = crate::classifier_input::redact_and_bound(
            &args.name,
            crate::classifier_input::MAX_NAME_CHARS,
        );
        ClassifierProjection {
            text: serde_json::json!({ "name": name.text }).to_string(),
            truncated: name.truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        match prepare_skill_call(
            Arc::clone(&self.catalog),
            &args.name,
            &args.args,
            InvocationSource::Model,
        ) {
            Ok(prepared) => Self::run_prepared(ctx, prepared).await,
            Err(err) => skill_fail(
                enrich_model_skill_error(err, &args.name, &self.catalog),
                ctx.home_dir.as_deref(),
                ctx.is_local_native_file_io(),
            ),
        }
    }
}

const MAX_CLOSEST_SKILLS: usize = 20;
const WHOLE_NAME_MIN_SIMILARITY: f64 = 0.6;
const SEGMENT_MIN_SIMILARITY: f64 = 0.75;
const MAX_DISPLAY_SKILL_NAME_BYTES: usize = 128;
const MAX_FUZZY_RAW_NAME_BYTES: usize = 1024;
const MAX_FUZZY_SKILL_NAME_BYTES: usize = 256;
const MAX_FUZZY_SEGMENTS: usize = 32;
const MAX_FUZZY_SEG_BYTES: usize = 64;

pub(crate) fn enrich_model_skill_error(
    err: SkillError,
    raw_name: &str,
    catalog: &SkillCatalog,
) -> SkillError {
    match err {
        SkillError::NotFound(_) => {
            SkillError::NotFound(format_model_skill_not_found(raw_name, catalog))
        }
        other => other,
    }
}

pub(crate) fn render_model_skill_error(err: &SkillError) -> String {
    match err {
        SkillError::NotFound(detail) if detail.starts_with("Skill \"") => detail.clone(),
        other => other.to_string(),
    }
}

fn format_model_skill_not_found(raw_name: &str, catalog: &SkillCatalog) -> String {
    let cleaned = sanitize_display_text(raw_name.trim()).replace(['\n', '\t'], " ");
    let display_name = if cleaned.len() > MAX_DISPLAY_SKILL_NAME_BYTES {
        let end = crate::floor_char_boundary(&cleaned, MAX_DISPLAY_SKILL_NAME_BYTES);
        format!("{}...", &cleaned[..end])
    } else {
        cleaned
    };

    let available: Vec<&str> = catalog
        .skills()
        .filter(|skill| skill.enabled && !skill.disable_model_invocation)
        .map(|skill| skill.name.as_str())
        .collect();
    let total = available.len();
    if total == 0 {
        return format!("Skill \"{display_name}\" not found. No skills are currently available.");
    }

    let noun = if total == 1 { "skill" } else { "skills" };
    let closest = closest_skill_matches(raw_name, &available);
    if !closest.is_empty() {
        format!(
            "Skill \"{display_name}\" not found. Closest matches: {}. ({total} {noun} available)",
            closest.join(", ")
        )
    } else {
        format!(
            "Skill \"{display_name}\" not found. ({total} {noun} available; check <skill_catalog> for exact names.)"
        )
    }
}

fn closest_skill_matches<'a>(raw_name: &str, available: &[&'a str]) -> Vec<&'a str> {
    if raw_name.len() > MAX_FUZZY_RAW_NAME_BYTES {
        return Vec::new();
    }
    let norm_query = skills::normalize_skill_name(raw_name);
    if norm_query.is_empty() || norm_query.len() > MAX_FUZZY_SKILL_NAME_BYTES {
        return Vec::new();
    }
    let q_chars = norm_query.chars().count();
    let q_segs: Vec<&str> = norm_query
        .split('-')
        .filter(|s| !s.is_empty())
        .take(MAX_FUZZY_SEGMENTS)
        .collect();

    let mut ranked: Vec<(u8, usize, usize, &'a str)> = Vec::new();
    for &cand in available {
        let norm_cand = skills::normalize_skill_name(cand);
        if norm_cand.is_empty() || norm_cand.len() > MAX_FUZZY_SKILL_NAME_BYTES {
            continue;
        }
        let dist = strsim::damerau_levenshtein(&norm_query, &norm_cand);
        let max_chars = q_chars.max(norm_cand.chars().count()).max(1);
        let norm_sim = 1.0 - (dist as f64) / (max_chars as f64);
        if norm_sim >= WHOLE_NAME_MIN_SIMILARITY || is_kebab_containment(&norm_query, &norm_cand) {
            ranked.push((0, 0, dist, cand));
            continue;
        }

        let c_segs: Vec<&str> = norm_cand
            .split('-')
            .filter(|s| !s.is_empty())
            .take(MAX_FUZZY_SEGMENTS)
            .collect();
        let matched_segs = q_segs
            .iter()
            .filter(|&&q_seg| {
                c_segs.iter().any(|&c_seg| {
                    (q_seg == c_seg
                        && (q_seg.len() >= 3 || norm_query == q_seg || norm_cand == c_seg))
                        || (q_seg.len() >= 4
                            && c_seg.len() >= 4
                            && q_seg.len() <= MAX_FUZZY_SEG_BYTES
                            && c_seg.len() <= MAX_FUZZY_SEG_BYTES
                            && strsim::normalized_damerau_levenshtein(q_seg, c_seg)
                                >= SEGMENT_MIN_SIMILARITY)
                })
            })
            .count();
        if matched_segs > 0 {
            ranked.push((1, matched_segs, dist, cand));
        }
    }

    ranked.sort_by_key(|&(tier, seg_score, dist, name)| {
        (tier, std::cmp::Reverse(seg_score), dist, name)
    });
    ranked.truncate(MAX_CLOSEST_SKILLS);
    ranked.into_iter().map(|(_, _, _, name)| name).collect()
}

fn is_kebab_containment(q: &str, c: &str) -> bool {
    (q.len() >= 3 && (c.starts_with(q) || c.ends_with(q) || (q.len() >= 4 && c.contains(q))))
        || (c.len() >= 3 && (q.starts_with(c) || q.ends_with(c) || (c.len() >= 4 && q.contains(c))))
}

fn loaded_result(loaded: LoadedSkill, args: &str) -> ToolRunResult {
    let (args_preview, _) = bounded_display_text(args);
    let (body_preview, body_truncated) = bounded_display_text(&loaded.raw_markdown);
    let summary = skill_header_summary(&loaded.name, "");
    let name_attr = protocol::escape_xml_attr(&loaded.name);
    let source_attr = protocol::escape_xml_attr(&loaded.model_source);
    let base_dir_attr = protocol::escape_xml_attr(&loaded.model_base_directory);
    let body = protocol::escape_closing_tag(&loaded.content, "loaded_skill");
    let prompt_text = format!(
        "<loaded_skill name=\"{name_attr}\" source=\"{source_attr}\" base_directory=\"{base_dir_attr}\">\n{body}\n</loaded_skill>"
    );
    ToolRunResult::new(true, prompt_text, summary).with_display(ToolDisplayData::Skill(
        SkillDisplay {
            version: TOOL_DISPLAY_VERSION,
            name: sanitize_display_text(&loaded.name),
            source: sanitize_display_text(&loaded.source),
            base_directory: sanitize_display_text(&loaded.base_directory.to_string_lossy()),
            args_preview,
            body_preview,
            body_truncated,
        },
    ))
}

fn skill_fail(
    err: SkillError,
    home_dir: Option<&std::path::Path>,
    allow_canonicalize: bool,
) -> ToolRunResult {
    let outcome = if matches!(err, SkillError::Cancelled) {
        protocol::InvocationOutcome::Cancelled
    } else {
        protocol::InvocationOutcome::Failed
    };
    let rendered = render_model_skill_error(&err);
    let message =
        crate::paths::scrub_home_dir_text_with_mode(&rendered, home_dir, allow_canonicalize);
    ToolRunResult::from_outcome(outcome, message.clone(), message)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use skills::{discover, DiscoveryRoots, SkillCatalog, SkillError, SkillsConfig};

    use super::{enrich_model_skill_error, render_model_skill_error};

    fn seed_skill(dir: &Path, name: &str, disable_model_invocation: bool) {
        let skill_dir = dir.join(".tandrio").join("skills").join(name);
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: skill {name}\ndisable-model-invocation: {disable_model_invocation}\n---\nbody\n"
            ),
        )
        .unwrap();
    }

    fn build_catalog(
        names: &[(&str, bool)],
        disabled: &[&str],
    ) -> (tempfile::TempDir, SkillCatalog) {
        let tmp = tempfile::tempdir().unwrap();
        for &(name, disable_model) in names {
            seed_skill(tmp.path(), name, disable_model);
        }
        let catalog = discover(
            &DiscoveryRoots {
                cwd: tmp.path().to_path_buf(),
                git_root: None,
                user_dir: None,
                home: None,
                config_dir: None,
            },
            &SkillsConfig {
                disabled: disabled.iter().map(|s| (*s).to_string()).collect(),
                ..SkillsConfig::default()
            },
        )
        .unwrap();
        (tmp, catalog)
    }

    fn not_found_message(raw_name: &str, catalog: &SkillCatalog) -> String {
        let enriched = enrich_model_skill_error(
            SkillError::NotFound(raw_name.to_string()),
            raw_name,
            catalog,
        );
        render_model_skill_error(&enriched)
    }

    #[test]
    fn typo_and_transposition_rank_exact_closest_match_first() {
        let (_tmp, catalog) = build_catalog(
            &[
                ("review", false),
                ("code-review", false),
                ("lint", false),
                ("deploy", false),
            ],
            &[],
        );
        let msg = not_found_message("reivew", &catalog);
        assert_eq!(
            msg,
            "Skill \"reivew\" not found. Closest matches: review, code-review. (4 skills available)"
        );
    }

    #[test]
    fn missing_prefix_or_suffix_segment_matches_kebab_skills() {
        let (_tmp, catalog) = build_catalog(
            &[
                ("requesting-code-review", false),
                ("receiving-code-review", false),
                ("lint", false),
                ("deploy", false),
            ],
            &[],
        );
        let msg = not_found_message("code-review", &catalog);
        assert_eq!(
            msg,
            "Skill \"code-review\" not found. Closest matches: receiving-code-review, requesting-code-review. (4 skills available)"
        );
    }

    #[test]
    fn case_and_underscore_with_typo_preserves_raw_name_and_matches_normalized() {
        let (_tmp, catalog) = build_catalog(&[("rust-dev", false), ("lint", false)], &[]);
        let msg = not_found_message("Rust_Devs", &catalog);
        assert_eq!(
            msg,
            "Skill \"Rust_Devs\" not found. Closest matches: rust-dev. (2 skills available)"
        );
    }

    #[test]
    fn closest_matches_caps_at_twenty_while_reporting_total_count() {
        let names: Vec<String> = (1..=25).map(|i| format!("rust-tool-{i:02}")).collect();
        let pairs: Vec<(&str, bool)> = names.iter().map(|s| (s.as_str(), false)).collect();
        let (_tmp, catalog) = build_catalog(&pairs, &[]);
        let msg = not_found_message("rust-tool", &catalog);
        assert!(msg.starts_with("Skill \"rust-tool\" not found. Closest matches: "));
        assert!(msg.ends_with(". (25 skills available)"), "{msg}");
        let listed_part = msg
            .split("Closest matches: ")
            .nth(1)
            .unwrap()
            .split(". (25 skills available)")
            .next()
            .unwrap();
        let listed: Vec<&str> = listed_part.split(", ").collect();
        assert_eq!(listed.len(), 20, "{listed:?}");
        assert_eq!(listed[0], "rust-tool-01");
        assert_eq!(listed[19], "rust-tool-20");
    }

    #[test]
    fn unrelated_or_symbol_only_queries_do_not_pad_closest_matches() {
        let (_tmp, catalog) = build_catalog(
            &[("review", false), ("lint", false), ("rust-dev", false)],
            &[],
        );
        for query in ["zzzz-unrelated", "!!!"] {
            let msg = not_found_message(query, &catalog);
            assert_eq!(
                msg,
                format!(
                    "Skill \"{query}\" not found. (3 skills available; check <skill_catalog> for exact names.)"
                )
            );
            assert!(!msg.contains("Closest matches:"), "{msg}");
        }
    }

    #[test]
    fn empty_or_all_restricted_catalog_reports_no_skills_available() {
        let (_tmp_empty, empty_catalog) = build_catalog(&[], &[]);
        assert_eq!(
            not_found_message("review", &empty_catalog),
            "Skill \"review\" not found. No skills are currently available."
        );

        let (_tmp_restricted, restricted_catalog) =
            build_catalog(&[("review", false), ("user-only", true)], &["review"]);
        assert_eq!(
            not_found_message("review", &restricted_catalog),
            "Skill \"review\" not found. No skills are currently available."
        );
    }

    #[test]
    fn single_available_skill_uses_singular_noun() {
        let (_tmp, catalog) = build_catalog(&[("review", false)], &[]);
        assert_eq!(
            not_found_message("reivew", &catalog),
            "Skill \"reivew\" not found. Closest matches: review. (1 skill available)"
        );
        assert_eq!(
            not_found_message("zzzz-unrelated", &catalog),
            "Skill \"zzzz-unrelated\" not found. (1 skill available; check <skill_catalog> for exact names.)"
        );
    }
}
