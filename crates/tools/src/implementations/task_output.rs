use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::presentation::{
    clamp_display_text, TaskDisplay, TaskItem, ToolDisplayData, ToolDisplayStatus,
    MAX_DISPLAY_BYTES,
};
use crate::schema::IntegerSchema;
use crate::serde_lenient::resolve_task_ids;
use crate::tasks::{display_status, TaskRegistry, TaskSnapshot};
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
        description = "Bash task IDs to get output from, at most 20. This does not accept subagent ids. Pass one or more; for a single task use a one-element array. With a positive timeout, multiple ids wait until all of those bash tasks complete. Omit timeout or pass 0 for a non-blocking snapshot."
    )]
    pub task_ids: Vec<String>,
    #[serde(
        default,
        alias = "timeout_ms",
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "Max wait in milliseconds for those bash tasks, up to 300000. The default is 0. A positive value waits until the bash tasks finish; omit or pass 0 for a non-blocking status poll. This does not wait on subagents."
    )]
    pub timeout: Option<u64>,
    #[serde(default)]
    #[schemars(description = "Optional byte offset to start reading full logs for a single task.")]
    pub offset: Option<u64>,
    #[serde(default)]
    #[schemars(description = "Optional maximum bytes to read for a single task (up to 65536).")]
    pub length: Option<usize>,
}

pub struct TaskOutputTool {
    pub tasks: Arc<TaskRegistry>,
}

fn snapshot_text(tasks: &TaskRegistry, id: &str, snap: &TaskSnapshot) -> String {
    let mut body = snap.output.clone();
    if !body.is_empty() {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push('\n');
    }
    let rec = tasks.record_snapshot(id);
    let status_line = if let Some(ref r) = rec {
        if r.phase == crate::tasks::TaskPhase::Draining {
            "draining".to_string()
        } else {
            snap.status.as_line()
        }
    } else {
        snap.status.as_line()
    };
    body.push_str(&status_line);

    if let Some(r) = rec {
        if let Some(ref term) = r.termination {
            let term_str = match term {
                crate::tasks::TerminationReason::Exited(c) => format!("exited ({c})"),
                crate::tasks::TerminationReason::Signaled(s) => format!("signaled ({s})"),
                crate::tasks::TerminationReason::TimedOut => "timed_out".to_string(),
                crate::tasks::TerminationReason::UserStopped => "user_stopped".to_string(),
                crate::tasks::TerminationReason::ModelStopped => "model_stopped".to_string(),
                crate::tasks::TerminationReason::SessionClosed => "session_closed".to_string(),
                crate::tasks::TerminationReason::InterruptedOnRestart => {
                    "interrupted_on_restart".to_string()
                }
                crate::tasks::TerminationReason::WaitError(e) => format!("wait_error: {e}"),
                crate::tasks::TerminationReason::Unknown => "unknown".to_string(),
            };
            body.push_str(&format!("\ntermination_reason: {term_str}"));
        }
        if r.cleanup_unconfirmed {
            body.push_str("\ncleanup_unconfirmed: true");
        }
        if r.output_drain_incomplete {
            body.push_str("\noutput_drain_incomplete: true");
        }
        let log_avail_str = match &r.log_availability {
            crate::tasks::LogAvailability::Available => "available",
            crate::tasks::LogAvailability::Unavailable => "unavailable",
            crate::tasks::LogAvailability::Incomplete(reason) => reason.as_str(),
            crate::tasks::LogAvailability::Evicted => "evicted",
        };
        body.push_str(&format!("\nlog_availability: {log_avail_str}"));
    }
    body
}

fn is_finished(tasks: &TaskRegistry, id: &str, snap: &TaskSnapshot) -> bool {
    if let Some(rec) = tasks.record_snapshot(id) {
        rec.phase == crate::tasks::TaskPhase::Terminal
    } else {
        !snap.status.is_running()
    }
}

fn task_item(id: &str, snap: Option<&TaskSnapshot>, not_found: String) -> TaskItem {
    match snap {
        Some(snap) => TaskItem {
            id: clamp_display_text(&snap.id, MAX_DISPLAY_BYTES),
            status: display_status(snap.status),
            output: snap.output.clone(),
            output_truncated: false,
        },
        None => TaskItem {
            id: clamp_display_text(id, MAX_DISPLAY_BYTES),
            status: ToolDisplayStatus::NotFound,
            output: not_found,
            output_truncated: false,
        },
    }
}

fn bound_task_display(mut tasks: Vec<TaskItem>) -> TaskDisplay {
    // Reserve a share for every task so a noisy earlier task cannot consume
    // another task's diagnostic tail.
    let per_task = MAX_DISPLAY_BYTES / tasks.len().max(1);
    for task in &mut tasks {
        task.id = clamp_display_text(&task.id, MAX_DISPLAY_BYTES);
        if task.output.len() > per_task {
            let mut start = task.output.len() - per_task;
            while !task.output.is_char_boundary(start) {
                start += 1;
            }
            task.output.drain(..start);
            task.output_truncated = true;
        }
    }
    TaskDisplay { tasks }
}

fn with_task_display(result: ToolRunResult, tasks: Vec<TaskItem>) -> ToolRunResult {
    result.with_display(ToolDisplayData::Task(bound_task_display(tasks)))
}

#[async_trait]
impl Tool for TaskOutputTool {
    type Args = TaskOutputArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "get_task_output"
    }

    fn description(&self) -> &'static str {
        "Get output and status from background bash tasks.\n\n\
         Usage notes:\n\
         - Pass bash task_ids with one or more ids, at most 20 ids. For a single task use a one-element array. Multiple ids with a positive timeout wait until all of those bash tasks complete. This tool does not wait on subagents.\n\
         - The default timeout is 0. Omit timeout or pass 0 for a non-blocking snapshot. A positive timeout waits up to that many milliseconds, at most 300000. timeout_ms is accepted as an alias.\n\
         - Returns current output, status, and exit code if completed."
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "task output log poll wait background bash status"
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let ids = resolve_task_ids(&args.task_ids);
        if ids.is_empty() {
            return ToolRunResult::new(
                false,
                "Provide a non-empty task_ids list.",
                "invalid arguments",
            );
        }
        if ids.len() > MAX_MULTI_WAIT_IDS {
            return ToolRunResult::new(
                false,
                format!("task_ids exceeds maximum of {MAX_MULTI_WAIT_IDS} entries."),
                "invalid arguments",
            );
        }
        if ids.len() != 1 && (args.offset.is_some() || args.length.is_some()) {
            return ToolRunResult::new(
                false,
                "Pagination parameters (offset/length) are only supported for a single task ID.",
                "invalid arguments",
            );
        }

        if args.offset.is_some() || args.length.is_some() {
            let id = &ids[0];
            let Some(log_store) = self.tasks.log_store() else {
                return ToolRunResult::new(
                    false,
                    format!("Task log unavailable for {id} (no log storage configured)"),
                    "log unavailable",
                );
            };
            let offset = args.offset.unwrap_or(0);
            let length = args
                .length
                .unwrap_or(crate::task_logs::MAX_LOG_PAGE_BYTES)
                .min(crate::task_logs::MAX_LOG_PAGE_BYTES);
            return match log_store.read_log_page(id, offset, length) {
                Ok(page) => {
                    let snap = self.tasks.record_snapshot(id);
                    let termination_reason = snap.as_ref().and_then(|s| s.termination.clone());
                    let cleanup_unconfirmed = snap
                        .as_ref()
                        .map(|s| s.cleanup_unconfirmed)
                        .unwrap_or(false);

                    #[derive(Debug, serde::Serialize)]
                    struct PaginatedResponse {
                        task_id: String,
                        offset: u64,
                        next_offset: u64,
                        total_log_bytes: u64,
                        total_stream_bytes: u64,
                        content: String,
                        eof: bool,
                        completed: bool,
                        log_availability: crate::tasks::LogAvailability,
                        integrity_note: Option<String>,
                        termination_reason: Option<crate::tasks::TerminationReason>,
                        cleanup_unconfirmed: bool,
                    }

                    let resp = PaginatedResponse {
                        task_id: page.task_id.clone(),
                        offset: page.offset,
                        next_offset: page.next_offset,
                        total_log_bytes: page.total_log_bytes,
                        total_stream_bytes: page.total_stream_bytes,
                        content: page.content.clone(),
                        eof: page.eof,
                        completed: page.completed,
                        log_availability: page.log_availability,
                        integrity_note: page.integrity_note,
                        termination_reason,
                        cleanup_unconfirmed,
                    };

                    let prompt_text = serde_json::to_string_pretty(&resp).unwrap_or_default();
                    let result = ToolRunResult::new(
                        true,
                        prompt_text,
                        format!(
                            "get_task_output {id} (offset {offset}..{})",
                            page.next_offset
                        ),
                    );
                    with_task_display(
                        result,
                        vec![TaskItem {
                            id: clamp_display_text(id, MAX_DISPLAY_BYTES),
                            status: if page.completed {
                                ToolDisplayStatus::Completed { exit_code: None }
                            } else {
                                ToolDisplayStatus::Running
                            },
                            output: page.content,
                            output_truncated: false,
                        }],
                    )
                }
                Err(crate::task_logs::TaskLogError::NotFound(id)) => {
                    let message = self.tasks.not_found_message(&id, false);
                    with_task_display(
                        ToolRunResult::new(false, message.clone(), "unknown task"),
                        vec![task_item(&id, None, message)],
                    )
                }
                Err(crate::task_logs::TaskLogError::Unavailable) => ToolRunResult::new(
                    false,
                    format!("Task log unavailable for {id}"),
                    "log unavailable",
                ),
                Err(err) => ToolRunResult::new(
                    false,
                    format!("Failed to read task log for {id}: {err}"),
                    "io error",
                ),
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
                Some(snap) => with_task_display(
                    ToolRunResult::new(
                        true,
                        snapshot_text(&self.tasks, id, &snap),
                        format!("get_task_output {id}"),
                    ),
                    vec![task_item(id, Some(&snap), String::new())],
                ),
                None => {
                    let message = self.tasks.not_found_message(id, false);
                    with_task_display(
                        ToolRunResult::new(false, message.clone(), "unknown task"),
                        vec![task_item(id, None, message)],
                    )
                }
            };
        }

        let total = results.len();
        let completed = results
            .iter()
            .filter(|(id, snap)| {
                snap.as_ref()
                    .is_some_and(|s| is_finished(&self.tasks, id, s))
            })
            .count();
        let mode = if waits { "wait_all" } else { "poll" };
        let mut sections = Vec::new();
        let mut tasks = Vec::with_capacity(results.len());
        // Keep every task's identity and terminal status within the model's
        // result budget rather than letting one noisy task hide its peers.
        let output_budget = (MAX_DISPLAY_BYTES / total.max(1)).saturating_sub(512);
        for (id, snap) in &results {
            match snap {
                Some(snap) => {
                    let mut bounded = snap.clone();
                    bounded.output = crate::implementations::bash::truncate_head_tail(
                        &snap.output,
                        output_budget.saturating_sub(64),
                    );
                    sections.push(format!(
                        "=== {id} ===\n{}",
                        snapshot_text(&self.tasks, id, &bounded)
                    ));
                    tasks.push(task_item(id, Some(snap), String::new()));
                }
                None => {
                    let message = self.tasks.not_found_message(id, false);
                    sections.push(format!("=== {id} ===\n{message}"));
                    tasks.push(task_item(id, None, message));
                }
            }
        }
        sections.push(format!("{completed}/{total} tasks completed ({mode})"));
        with_task_display(
            ToolRunResult::new(
                true,
                sections.join("\n\n"),
                format!("{completed}/{total} tasks completed ({mode})"),
            ),
            tasks,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_task_outputs_keep_each_tail_and_utf8_boundaries() {
        let tasks = (0..2)
            .map(|i| {
                task_item(
                    "",
                    Some(&TaskSnapshot {
                        id: format!("task-{i}"),
                        command: String::new(),
                        status: crate::TaskStatus::Exited(1),
                        output: format!("{}FINAL_ERROR_{i}\n", "进度\n".repeat(4000)),
                    }),
                    String::new(),
                )
            })
            .collect();
        let display = bound_task_display(tasks);
        assert!(
            display
                .tasks
                .iter()
                .map(|task| task.output.len())
                .sum::<usize>()
                <= MAX_DISPLAY_BYTES
        );
        for (i, task) in display.tasks.iter().enumerate() {
            assert!(task.output_truncated);
            assert!(
                task.output.ends_with(&format!("FINAL_ERROR_{i}\n")),
                "lost task {i} tail"
            );
            assert!(!task.output.contains('\u{fffd}'));
        }
    }

    #[test]
    fn small_task_outputs_are_unchanged() {
        let task = task_item(
            "",
            Some(&TaskSnapshot {
                id: "task".into(),
                command: String::new(),
                status: crate::TaskStatus::Exited(0),
                output: "small\n".into(),
            }),
            String::new(),
        );
        let bounded = bound_task_display(vec![task]);
        assert_eq!(bounded.tasks[0].output, "small\n");
        assert!(!bounded.tasks[0].output_truncated);
    }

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
                    offset: None,
                    length: None,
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
                    offset: None,
                    length: None,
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
                    offset: None,
                    length: None,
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
