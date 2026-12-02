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
pub struct LoadSkillArgs {
    #[schemars(description = "Exact skill name from the published catalog.")]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "Optional arguments substituted for $ARGUMENTS. Defaults to empty.")]
    pub args: String,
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
        "Load a skill by exact catalog name and return its body.\n\
         Use this to read skill instructions into context. Loading does not execute scripts, \
         change models, or grant extra tool permissions. Follow-up work still uses the normal tools."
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
            Err(err) => skill_fail(err, ctx.home_dir.as_deref(), ctx.is_local_native_file_io()),
        }
    }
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
    let message =
        crate::paths::scrub_home_dir_text_with_mode(&err.to_string(), home_dir, allow_canonicalize);
    ToolRunResult::from_outcome(outcome, message.clone(), message)
}
