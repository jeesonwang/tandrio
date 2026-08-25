use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::schema::IntegerSchema;
use crate::serde_lenient::resolve_task_ids;
use crate::tasks::{TaskRegistry, TaskSnapshot};
use crate::tool::{Tool, ToolContext, ToolRunResult};

pub const MAX_MULTI_WAIT_IDS: usize = 20;
const MAX_WAIT_MS: u64 = 300_000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskOutputArgs {
    #[serde(
        default,
        alias = "task_id",
        deserialize_with = "crate::serde_lenient::deserialize_lenient_string_list"
    )]
    #[schemars(
        description = "Task IDs to get output from. Pass one or more; for a single task use a one-element array. With a positive timeout, multiple ids wait until all complete. Omit timeout or pass 0 for a non-blocking snapshot."
    )]
    pub task_ids: Vec<String>,
    #[serde(
        default,
        alias = "timeout_ms",
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "Max wait time in milliseconds, up to 300000. A positive value waits for completion; omit or pass 0 for a non-blocking status poll."
    )]
    pub timeout: Option<u64>,
}

pub struct TaskOutputTool {
    pub tasks: Arc<TaskRegistry>,
}

fn snapshot_text(snap: &TaskSnapshot) -> String {
    let mut body = snap.output.clone();
    if !body.is_empty() {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push('\n');
    }
    body.push_str(&snap.status.as_line());
    body
}

fn is_finished(snap: &TaskSnapshot) -> bool {
    !snap.status.is_running()
}

#[async_trait]
impl Tool for TaskOutputTool {
    type Args = TaskOutputArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "get_task_output"
    }

    fn description(&self) -> &'static str {
        "Get output and status from a background task.\n\n\
         Usage notes:\n\
         - Pass task_ids with one or more ids from background=true commands; for a single task use a one-element array. Multiple ids with a positive timeout wait until all complete\n\
         - Omit timeout or pass 0 for a non-blocking status snapshot; set a positive timeout to wait up to that many milliseconds, capped at 300000. timeout_ms is accepted as an alias.\n\
         - Returns current output, status, and exit code if completed"
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let ids = resolve_task_ids(&args.task_ids);
        if ids.is_empty() {
            return ToolRunResult {
                ok: false,
                prompt_text: "Provide a non-empty task_ids list.".into(),
                summary: "invalid arguments".into(),
            };
        }
        if ids.len() > MAX_MULTI_WAIT_IDS {
            return ToolRunResult {
                ok: false,
                prompt_text: format!("task_ids exceeds maximum of {MAX_MULTI_WAIT_IDS} entries."),
                summary: "invalid arguments".into(),
            };
        }
        let waits = args.timeout.is_some_and(|ms| ms > 0);
        let timeout = args.timeout.unwrap_or(0).min(MAX_WAIT_MS);
        let results = if waits {
            self.tasks.wait_all(&ids, timeout).await
        } else {
            ids.iter()
                .map(|id| (id.clone(), self.tasks.snapshot(id)))
                .collect()
        };

        if ids.len() == 1 {
            let id = &ids[0];
            return match results.into_iter().next().and_then(|(_, snap)| snap) {
                Some(snap) => ToolRunResult {
                    ok: true,
                    prompt_text: snapshot_text(&snap),
                    summary: format!("get_task_output {id}"),
                },
                None => ToolRunResult {
                    ok: false,
                    prompt_text: self.tasks.not_found_message(id, false),
                    summary: "unknown task".into(),
                },
            };
        }

        let total = results.len();
        let completed = results
            .iter()
            .filter(|(_, snap)| snap.as_ref().is_some_and(is_finished))
            .count();
        let mode = if waits { "wait_all" } else { "poll" };
        let mut sections = Vec::new();
        for (id, snap) in &results {
            match snap {
                Some(snap) => sections.push(format!("=== {id} ===\n{}", snapshot_text(snap))),
                None => sections.push(format!(
                    "=== {id} ===\n{}",
                    self.tasks.not_found_message(id, false)
                )),
            }
        }
        sections.push(format!("{completed}/{total} tasks completed ({mode})"));
        ToolRunResult {
            ok: true,
            prompt_text: sections.join("\n\n"),
            summary: format!("{completed}/{total} tasks completed ({mode})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_output_schema_omits_aliases_and_uses_integer_timeout() {
        let schema = crate::generate_schema::<TaskOutputArgs>();
        let props = schema["properties"].as_object().expect("properties");
        assert!(props.contains_key("task_ids"), "{schema}");
        assert!(props.contains_key("timeout"), "{schema}");
        assert!(!props.contains_key("timeout_ms"), "{schema}");
        assert!(!props.contains_key("task_id"), "{schema}");
        let timeout = &props["timeout"];
        assert_eq!(timeout["type"], "integer", "{schema}");
        assert!(timeout.get("format").is_none(), "{schema}");
        assert!(timeout.get("minimum").is_none(), "{schema}");
        let desc = timeout["description"].as_str().unwrap_or_default();
        assert!(
            !desc.contains("timeout_ms"),
            "schema description must not advertise parse-only aliases: {desc}"
        );
    }

    fn ctx() -> ToolContext {
        ToolContext::new(
            std::env::temp_dir(),
            tokio_util::sync::CancellationToken::new(),
        )
    }

    #[tokio::test]
    async fn empty_task_ids_is_error() {
        let tool = TaskOutputTool {
            tasks: Arc::new(TaskRegistry::new()),
        };
        let out = tool
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: vec![],
                    timeout: None,
                },
            )
            .await;
        assert!(!out.ok);
        assert!(out.prompt_text.contains("non-empty"), "{}", out.prompt_text);
    }

    #[tokio::test]
    async fn more_than_max_task_ids_is_error() {
        let tool = TaskOutputTool {
            tasks: Arc::new(TaskRegistry::new()),
        };
        let ids = (0..=MAX_MULTI_WAIT_IDS)
            .map(|i| format!("id-{i}"))
            .collect();
        let out = tool
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: ids,
                    timeout: None,
                },
            )
            .await;
        assert!(!out.ok);
        assert!(
            out.prompt_text.contains(&MAX_MULTI_WAIT_IDS.to_string()),
            "{}",
            out.prompt_text
        );
    }

    #[tokio::test]
    async fn multi_id_unknown_poll_reports_not_found() {
        let tool = TaskOutputTool {
            tasks: Arc::new(TaskRegistry::new()),
        };
        let out = tool
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: vec!["missing-a".into(), "missing-b".into()],
                    timeout: Some(0),
                },
            )
            .await;
        assert!(out.ok, "{}", out.prompt_text);
        assert!(out.prompt_text.contains("missing-a"), "{}", out.prompt_text);
        assert!(out.prompt_text.contains("not found"), "{}", out.prompt_text);
        assert!(
            out.prompt_text.contains("0/2 tasks completed (poll)"),
            "{}",
            out.prompt_text
        );
    }
}
