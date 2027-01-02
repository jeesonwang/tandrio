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

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskOutputArgs {
    #[serde(
        default,
        alias = "task_id",
        deserialize_with = "crate::serde_lenient::deserialize_lenient_string_list"
    )]
    #[schemars(
        description = "Array of 1 to 20 Bash task IDs. On suspected_stall, other running tasks without alerts report peer_stalled."
    )]
    pub task_ids: Vec<String>,
    #[serde(
        default,
        alias = "timeout_ms",
        deserialize_with = "super::bash::deserialize_timeout_ms"
    )]
    #[schemars(
        with = "IntegerSchema",
        description = "Query wait in ms, capped at 300000. Omit or pass 0 for a snapshot."
    )]
    pub timeout: Option<u64>,
}

pub struct TaskOutputTool {
    pub tasks: Arc<TaskRegistry>,
}

fn task_output_file(
    tasks: &TaskRegistry,
    id: &str,
    rec: Option<&crate::tasks::TaskRecordSnapshot>,
) -> Option<std::path::PathBuf> {
    if rec.is_some_and(|r| {
        matches!(
            r.log_availability,
            crate::tasks::LogAvailability::Evicted | crate::tasks::LogAvailability::Unavailable
        )
    }) {
        return None;
    }
    tasks.log_path(id).filter(|p| p.is_file())
}

fn trim_output_tail_for_budget(output: &str, budget: usize) -> &str {
    if output.len() <= budget {
        return output;
    }
    let start = crate::paths::ceil_char_boundary(output, output.len().saturating_sub(budget));
    let tail = &output[start..];
    if let Some(nl) = tail.find('\n') {
        if nl <= tail.len() / 4 {
            return &tail[nl + 1..];
        }
    }
    tail
}

fn snapshot_text(
    tasks: &TaskRegistry,
    id: &str,
    snap: &TaskSnapshot,
    rec: Option<&crate::TaskRecordSnapshot>,
    max_bytes: usize,
) -> (String, bool) {
    let output_file = task_output_file(tasks, id, rec);
    let has_persistent_store = tasks.log_store().is_some_and(|store| store.is_persistent());
    let effective_avail = rec.map(|r| {
        if !has_persistent_store && r.log_availability == crate::tasks::LogAvailability::Available {
            crate::tasks::LogAvailability::Unavailable
        } else {
            r.log_availability.clone()
        }
    });

    let mut meta = match rec {
        Some(r) if r.phase == crate::TaskPhase::Draining => "draining".to_owned(),
        Some(r) if r.phase == crate::TaskPhase::Terminal && r.confirmed_termination().is_none() => {
            "unconfirmed".to_owned()
        }
        _ => snap.status.as_line(),
    };
    if let Some(r) = rec {
        let log_avail_str = match effective_avail.as_ref().unwrap_or(&r.log_availability) {
            crate::tasks::LogAvailability::Available => "available",
            crate::tasks::LogAvailability::Unavailable => "unavailable",
            crate::tasks::LogAvailability::Incomplete(reason) => reason.as_str(),
            crate::tasks::LogAvailability::Evicted => "evicted",
        };
        meta.push_str(&format!("\nlog_availability: {log_avail_str}"));
    }
    if let Some(ref path) = output_file {
        meta.push_str(&format!("\noutput_file: {}", path.display()));
    }

    let already_truncated = rec.is_some_and(|r| r.output_bytes > snap.output.len() as u64)
        || snap.output.contains("\n\n[truncated ");

    let plain = if snap.output.is_empty() {
        meta.clone()
    } else if snap.output.ends_with('\n') {
        format!("{}\n{meta}", snap.output)
    } else {
        format!("{}\n\n{meta}", snap.output)
    };

    if !already_truncated && plain.len() <= max_bytes {
        return (plain, true);
    }

    let notice = match (effective_avail.as_ref(), output_file.is_some()) {
        (Some(crate::tasks::LogAvailability::Available) | None, true) => {
            "[truncated - use read_file on output_file for full content]".to_string()
        }
        (Some(crate::tasks::LogAvailability::Incomplete(reason)), true) => format!(
            "[truncated - partial log saved ({reason}); use read_file on output_file to inspect captured content]"
        ),
        (Some(crate::tasks::LogAvailability::Incomplete(reason)), false) => format!(
            "[truncated - full output unavailable ({reason}). Only rerun with narrower output if safe to repeat]"
        ),
        (Some(crate::tasks::LogAvailability::Evicted), _) => {
            "[truncated - full output unavailable (log evicted). Only rerun with narrower output if safe to repeat]"
                .to_string()
        }
        (Some(crate::tasks::LogAvailability::Unavailable), _) | (None, false) => {
            "[truncated - full output unavailable (no persistent log). Only rerun with narrower output if safe to repeat]"
                .to_string()
        }
        (Some(crate::tasks::LogAvailability::Available), false) => {
            "[truncated - full output unavailable (log file missing). Only rerun with narrower output if safe to repeat]"
                .to_string()
        }
    };
    let footer = format!("{notice}\n\n{meta}");
    if footer.len() >= max_bytes {
        return (
            footer[..crate::paths::floor_char_boundary(&footer, max_bytes)].to_string(),
            footer.len() == max_bytes && output_file.is_some(),
        );
    }
    let content_budget = max_bytes.saturating_sub(footer.len() + 1);
    let trimmed = trim_output_tail_for_budget(&snap.output, content_budget);
    let mut out = if trimmed.is_empty() {
        footer
    } else if trimmed.ends_with('\n') {
        format!("{trimmed}{footer}")
    } else {
        format!("{trimmed}\n{footer}")
    };
    if out.len() > max_bytes {
        let end = crate::paths::floor_char_boundary(&out, max_bytes);
        out.truncate(end);
    }
    (out, !trimmed.is_empty() || output_file.is_some())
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
        "Check background bash tasks. peer_stalled means another task in this query raised an alert, ending the wait. This task still runs without its own alert.\n\
         Pass at most 20 ids in task_ids (does not wait on subagents). A snapshot (default timeout 0) preserves pending alerts. \
         Positive waits (cap 300000 ms) end when all of those bash tasks complete, an alert arrives or the query expires. Expiry never kills tasks. \
         On suspected_stall inspect logs, output or code. Direct child IDs (/root/worker:b-42) are read-only with timeout 0. \
         Beyond 16KB (16384 bytes), check log_availability and use read_file on output_file if available."
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "task output log poll wait background bash status"
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let ids = resolve_task_ids(&args.task_ids);
        if ids.is_empty() {
            return ToolRunResult::new(
                false,
                "invalid arguments: Provide a non-empty task_ids list.",
                "invalid arguments",
            );
        }
        if ids.len() > MAX_MULTI_WAIT_IDS {
            return ToolRunResult::new(
                false,
                format!(
                    "invalid arguments: task_ids exceeds maximum of {MAX_MULTI_WAIT_IDS} entries."
                ),
                "invalid arguments",
            );
        }

        let waits = args.timeout.is_some_and(|ms| ms > 0);
        let timeout = args.timeout.unwrap_or(0).min(super::bash::MAX_TIMEOUT_MS);
        let child = if ids.iter().any(|id| id.starts_with("/root/")) {
            if waits || ids.len() != 1 {
                return ToolRunResult::new(
                    false,
                    "Use one direct child task ID with timeout 0.",
                    "invalid child task query",
                );
            }
            let Some(target) = self.tasks.child_task(&ids[0]) else {
                return ToolRunResult::new(
                    false,
                    "Direct child task not found.",
                    "unknown child task",
                );
            };
            Some(target)
        } else {
            None
        };
        let (registry, selected) = match &child {
            Some((owner, id)) => (owner, vec![id.to_string()]),
            None => (&self.tasks, ids.clone()),
        };
        let results = registry
            .wait_for_output(
                &selected,
                timeout,
                &ctx.cancel,
                ctx.sampling_request_id.is_some(),
            )
            .await
            .items;

        if let Some(store) = registry.log_store() {
            if store.is_persistent() {
                let _ = tokio::time::timeout(std::time::Duration::from_millis(500), store.flush())
                    .await;
            }
        }

        let total = results.len();
        let completed = results
            .iter()
            .filter(|item| {
                item.record
                    .as_ref()
                    .is_some_and(|r| r.phase == crate::TaskPhase::Terminal)
            })
            .count();
        let mode = if waits { "wait_all" } else { "poll" };
        let summary_line = format!("{completed}/{total} tasks completed ({mode})");
        let mut text = String::new();
        let mut observations = Vec::with_capacity(total);
        let mut stalls = Vec::new();
        let mut tasks = Vec::with_capacity(results.len());
        // Reserve room for headers, separators, and summary so every task fits in 16 KiB.
        let fixed_overhead = total * 80 + summary_line.len() + 32;
        let per_task_budget = MAX_DISPLAY_BYTES
            .saturating_sub(fixed_overhead)
            .checked_div(total.max(1))
            .unwrap_or(0)
            .max(256);
        let mut suggested_ids = false;
        let mut ok = true;
        let mut summary = summary_line;
        for item in results {
            let id = &item.task_id;
            let mut observation = crate::TaskObservation::new(
                ctx,
                crate::TaskOperation::GetTaskOutput,
                id,
                timeout,
                item.reason,
                item.record.as_ref(),
            );
            let label = clamp_display_text(id, 80);
            if total > 1 {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&format!("=== {label} ===\n"));
            }
            match item.snapshot {
                Some(snap) => {
                    let budget = if total == 1 {
                        summary = format!("get_task_output {id}");
                        MAX_DISPLAY_BYTES
                    } else {
                        per_task_budget
                    };
                    let start = text.len();
                    crate::presentation::append_terminal_line(
                        &mut text,
                        &mut observation,
                        item.record.as_ref(),
                        budget,
                    );
                    let mut diagnostic = None;
                    if let Some(progress) = item.progress {
                        let mut info = format!(
                            "background_ms: {} output_bytes: {} stall_count: {} stalled: {}\n",
                            progress.elapsed_ms,
                            progress.output_bytes,
                            progress.stall_count,
                            progress.stalled
                        );
                        if !progress.progress_known {
                            info.push_str("progress_unknown: live output unavailable. Do not infer a stall.\n");
                        } else {
                            info.push_str(&format!("idle_ms: {}\n", progress.idle_ms));
                        }
                        if progress.stalled && child.is_none() {
                            info.push_str("No new output for 120s. Inspect output and relevant code. Silence alone does not prove a hang. For a confirmed hang or normal service shutdown, use kill_task with only task_id and verify final status and cleanup.\n");
                        }
                        let available = budget.saturating_sub(text.len() - start);
                        let alert =
                            child.is_none() && item.reason == crate::WaitReason::SuspectedStall;
                        let id_line = alert.then(|| crate::TaskVisibleProof {
                            offset: text.len(),
                            line: format!("task_id: {id}\n"),
                        });
                        if let Some(label) = &id_line {
                            info.insert_str(0, &label.line);
                        }
                        text.push_str(&clamp_display_text(&info, available));
                        if let Some(label) = id_line {
                            // Use the wait snapshot even if activity changed during log
                            // flush. The session needs the original range to retract it.
                            if let Some(owner) = item
                                .record
                                .as_ref()
                                .and_then(|r| r.owner_session_id.clone())
                            {
                                let evidence = crate::StallEvidence {
                                    task_id: id.clone(),
                                    owner_session_id: owner,
                                    stall_count: progress.stall_count,
                                    progress_version: progress.progress_version,
                                };
                                diagnostic = Some((evidence, label, info.len() <= available));
                            }
                        }
                    }
                    let remaining = budget.saturating_sub(text.len() - start);
                    let (snapshot, complete) =
                        snapshot_text(registry, id, &snap, item.record.as_ref(), remaining);
                    if let Some((e, label, full_header)) = diagnostic {
                        let alert = crate::TaskVisibleProof {
                            offset: start,
                            line: text[start..].into(),
                        };
                        let material = (complete && full_header).then(|| crate::TaskVisibleProof {
                            offset: text.len(),
                            line: snapshot.clone(),
                        });
                        stalls.push((
                            e,
                            crate::StallDiagnostic {
                                task_id_line: Some(label),
                                alert,
                                material,
                            },
                        ));
                    }
                    text.push_str(&snapshot);
                    tasks.push(task_item(id, Some(&snap), String::new()));
                }
                None => {
                    if total == 1 {
                        ok = false;
                        summary = "unknown task".into();
                    }
                    let message = if suggested_ids {
                        "Task not found.".to_owned()
                    } else {
                        suggested_ids = true;
                        self.tasks.not_found_message(id, false)
                    };
                    text.push_str(&message);
                    tasks.push(task_item(&label, None, message));
                }
            }
            // A read-only child snapshot cannot discharge the owner's delivery obligation.
            if child.is_none() {
                observations.push(observation);
            }
        }
        if total > 1 {
            text.push_str("\n\n");
            text.push_str(&summary);
        }
        let mut result = with_task_display(ToolRunResult::new(ok, text, summary), tasks);
        result.task_observations = observations;
        result.stalls = stalls;
        result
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

    #[tokio::test(start_paused = true)]
    async fn bg_p0_clock_task_output_clamps_only_the_query() {
        use std::time::Duration;
        use tokio::time::{sleep, Instant};

        let tasks = Arc::new(TaskRegistry::new());
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "compile".into(),
            1,
            Default::default(),
            None,
        );
        let tool = TaskOutputTool {
            tasks: tasks.clone(),
        };
        let context = ctx();
        for timeout in [None, Some(0), Some(300_001), Some(u64::MAX)] {
            let mut raw = serde_json::json!({"task_ids": [&id]});
            if let Some(ms) = timeout {
                raw["timeout"] = serde_json::json!(ms);
            }
            let args: TaskOutputArgs = serde_json::from_value(raw).unwrap();
            let start = Instant::now();
            let waiting = timeout.is_some_and(|ms| ms > 0);
            let result = if waiting {
                // Real output prevents a stall from ending the wait before the cap.
                let (result, ()) = tokio::join!(tool.run(&context, args), async {
                    for _ in 0..5 {
                        sleep(Duration::from_secs(50)).await;
                        tasks.append_log_chunk(&id, b"progress");
                    }
                });
                result
            } else {
                tool.run(&context, args).await
            };
            assert!(result.ok && result.stalls.is_empty());
            let observation = &result.task_observations[0];
            let elapsed = if waiting { 300_000 } else { 0 };
            assert_eq!(start.elapsed(), Duration::from_millis(elapsed));
            assert_eq!(observation.timeout_ms, elapsed);
            assert_eq!(observation.wait_timed_out, waiting);
            assert_eq!(
                observation.reason,
                if waiting {
                    crate::WaitReason::DeadlineWithOutput
                } else {
                    crate::WaitReason::Snapshot
                }
            );
            assert!(observation.terminal.is_none());
            assert_eq!(
                tasks.snapshot(&id).unwrap().status,
                crate::TaskStatus::Running
            );
        }
        tasks.commit_terminal(&id, crate::TerminationReason::Exited(7), false, false, None);
        let result = tool
            .run(
                &context,
                TaskOutputArgs {
                    task_ids: vec![id],
                    timeout: None,
                },
            )
            .await;
        assert_eq!(result.task_observations[0].exit_code, Some(7));
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_clock_snapshots_preserve_alert_and_peer_stalled_is_not_an_alert() {
        use std::time::Duration;
        use tokio::time::{sleep, Instant};

        let tasks = Arc::new(TaskRegistry::new());
        tasks.set_owner_session_id("s");
        let ids = ["quiet", "active", "done"].map(|name| {
            tasks.register_reserved(
                tasks.reserve_capacity().unwrap(),
                name.into(),
                1,
                Default::default(),
                None,
            )
        });
        tasks.commit_terminal(
            &ids[2],
            crate::TerminationReason::Exited(7),
            false,
            false,
            None,
        );
        let tool = TaskOutputTool {
            tasks: tasks.clone(),
        };
        let mut host = ctx();
        host.sampling_request_id = Some("sample".into());
        let args = |timeout| TaskOutputArgs {
            task_ids: ids.to_vec(),
            timeout,
        };
        sleep(Duration::from_secs(90)).await;
        tasks.append_log_chunk(&ids[1], b"progress");
        sleep(Duration::from_secs(31)).await;
        for timeout in [None, Some(0)] {
            let snapshot = tool.run(&host, args(timeout)).await;
            assert!(snapshot.prompt_text.contains("stalled: true"));
            assert!(snapshot.stalls.is_empty());
            assert_eq!(
                snapshot.task_observations[0].reason,
                crate::WaitReason::Snapshot
            );
            assert!(tasks.stall(&ids[0]).unwrap().2);
        }
        let start = Instant::now();
        let result = tool.run(&host, args(Some(15_000))).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        for line in [
            "wait_reason: suspected_stall",
            "wait_reason: peer_stalled",
            "background_ms: ",
            "output_bytes: 0 stall_count: 1 stalled: true",
            "output_bytes: 8 stall_count: 0 stalled: false",
            "idle_ms: ",
        ] {
            assert!(result.prompt_text.contains(line), "{}", result.prompt_text);
        }
        assert_eq!(
            result.task_observations[0].reason,
            crate::WaitReason::SuspectedStall
        );
        assert_eq!(
            result.task_observations[1].reason,
            crate::WaitReason::PeerStalled
        );
        assert_eq!(
            result.task_observations[2].reason,
            crate::WaitReason::Completed
        );
        assert_eq!(result.task_observations[2].exit_code, Some(7));
        assert!(result
            .task_observations
            .iter()
            .all(|obs| !obs.wait_timed_out));
        assert_eq!(result.stalls.len(), 1);
        let (event, diagnostic) = &result.stalls[0];
        assert_eq!(event.task_id, ids[0]);
        assert!(diagnostic.visible_in(&result.prompt_text));
        assert!(tasks.confirm_stall(event));
        assert!(!tasks.stall(&ids[0]).unwrap().2);
        assert!(tasks.stall(&ids[1]).is_none());
        let repeat = tool.run(&host, args(Some(15_000))).await;
        assert_eq!(start.elapsed(), Duration::from_secs(15));
        assert!(repeat.stalls.is_empty());
        assert_eq!(
            repeat.task_observations[0].reason,
            crate::WaitReason::Deadline
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_stall_id_query_single_and_mixed() {
        let tasks = Arc::new(TaskRegistry::new());
        tasks.set_owner_session_id("s");
        let ids: Vec<_> = (0..2)
            .map(|_| {
                tasks.register_reserved(
                    tasks.reserve_capacity().unwrap(),
                    "build".into(),
                    1,
                    Default::default(),
                    None,
                )
            })
            .collect();
        let tool = TaskOutputTool {
            tasks: tasks.clone(),
        };
        let mut host = ctx();
        host.sampling_request_id = Some("sample".into());
        tokio::time::sleep(std::time::Duration::from_secs(121)).await;
        for count in [1, 2] {
            let result = tool
                .run(
                    &host,
                    TaskOutputArgs {
                        task_ids: ids[..count].to_vec(),
                        timeout: Some(15000),
                    },
                )
                .await;
            assert_eq!(result.stalls.len(), count);
            let mut cropped = result.prompt_text;
            for (e, proof) in &result.stalls {
                let label = proof.task_id_line.as_ref().unwrap();
                assert_eq!(label.line, format!("task_id: {}\n", e.task_id));
                assert!(label.visible_in(&cropped));
                assert!(proof.visible_in(&cropped));
            }
            let line = format!("task_id: {}\n", ids[0]);
            let start = cropped.find(&line).unwrap();
            cropped.replace_range(start..start + line.len(), &" ".repeat(line.len()));
            for (e, proof) in &result.stalls {
                assert_eq!(proof.visible_in(&cropped), e.task_id != ids[0]);
            }
            assert!(tasks.stall(&ids[0]).unwrap().2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_stall_diagnostic_tail_required() {
        let tasks = Arc::new(TaskRegistry::new());
        tasks.set_owner_session_id("s");
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "build".into(),
            1,
            Arc::new(std::sync::Mutex::new("worker blocked here".into())),
            None,
        );
        let tool = TaskOutputTool {
            tasks: tasks.clone(),
        };
        let mut host = ctx();
        host.sampling_request_id = Some("sample".into());
        let args = |timeout| TaskOutputArgs {
            task_ids: vec![id.clone()],
            timeout: Some(timeout),
        };
        let first = tool.run(&host, args(150000)).await;
        let (e, p) = &first.stalls[0];
        let trimmed = &first.prompt_text[..first.prompt_text.rfind("worker blocked here").unwrap()];
        if p.visible_in(trimmed) {
            tasks.confirm_stall(e);
        }
        let retry = tool.run(&host, args(15000)).await;
        assert_eq!(
            retry.task_observations[0].reason,
            crate::WaitReason::SuspectedStall
        );
        assert!(retry.stalls[0]
            .1
            .material
            .as_ref()
            .unwrap()
            .line
            .contains("worker blocked here"));
    }

    #[tokio::test(start_paused = true)]
    async fn bg_p0_stall_delivery_query_retry() {
        let tasks = Arc::new(TaskRegistry::new());
        tasks.set_owner_session_id("s");
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "build".into(),
            1,
            Default::default(),
            None,
        );
        let tool = TaskOutputTool {
            tasks: tasks.clone(),
        };
        let args = |timeout| TaskOutputArgs {
            task_ids: vec![id.clone()],
            timeout: Some(timeout),
        };
        let mut host = ctx();
        host.sampling_request_id = Some("req".into());
        let first = tool.run(&host, args(300_000)).await;
        let o = &first.task_observations[0];
        assert_eq!(o.reason, crate::WaitReason::SuspectedStall);
        assert!(!o.wait_timed_out && o.terminal.is_none());
        assert_eq!(
            tasks.snapshot(&id).unwrap().status,
            crate::TaskStatus::Running
        );
        // No submission (cropped or rejected). Polling cannot consume it either.
        assert_eq!(
            tool.run(&host, args(0)).await.task_observations[0].reason,
            crate::WaitReason::Snapshot
        );
        let retry = tool.run(&host, args(15_000)).await;
        assert_eq!(
            retry.task_observations[0].reason,
            crate::WaitReason::SuspectedStall
        );
        assert!(tasks.confirm_stall(&retry.stalls[0].0));
        assert_eq!(
            tool.run(&host, args(15000)).await.task_observations[0].reason,
            crate::WaitReason::Deadline
        );
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_task_interrupts_long_wait_without_terminal_proof() {
        let tasks = Arc::new(TaskRegistry::new());
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "test".into(),
            1,
            Default::default(),
            None,
        );
        let tool = TaskOutputTool {
            tasks: tasks.clone(),
        };
        let args = |timeout| TaskOutputArgs {
            task_ids: vec![id.clone()],
            timeout: Some(timeout),
        };
        let start = tokio::time::Instant::now();
        let result = tool.run(&ctx(), args(300_000)).await;
        assert!(
            result.prompt_text.contains("suspected_stall"),
            "{}",
            result.prompt_text
        );
        assert!(!result.prompt_text.contains("progress_version"));
        assert!(!tool
            .run(&ctx(), args(0))
            .await
            .prompt_text
            .contains("progress_version"));
        assert_eq!(start.elapsed().as_secs(), 120);
        assert!(result.task_observations[0].terminal.is_none());
        assert_eq!(tasks.undelivered_count(), 1);
        let next = tool.run(&ctx(), args(300_000)).await;
        assert_eq!(start.elapsed().as_secs(), 240);
        assert!(next.prompt_text.contains("stall_count: 2"));
        tasks.commit_terminal(&id, crate::TerminationReason::Exited(7), false, false, None);
        let done = tool.run(&ctx(), args(0)).await;
        assert_eq!(done.task_observations[0].exit_code, Some(7));
    }

    #[test]
    fn task_output_schema_omits_aliases_and_uses_integer_timeout() {
        let schema = crate::generate_schema::<TaskOutputArgs>();
        let props = schema["properties"].as_object().expect("properties");
        assert!(props.contains_key("task_ids"), "{schema}");
        assert!(props.contains_key("timeout"), "{schema}");
        assert!(!props.contains_key("timeout_ms"), "{schema}");
        assert!(!props.contains_key("task_id"), "{schema}");
        assert!(!props.contains_key("offset"), "{schema}");
        assert!(!props.contains_key("length"), "{schema}");
        let timeout = &props["timeout"];
        assert_eq!(timeout["type"], "integer", "{schema}");
        assert!(timeout.get("format").is_none(), "{schema}");
        assert!(timeout.get("minimum").is_none(), "{schema}");
        let desc = timeout["description"].as_str().unwrap_or_default();
        assert!(
            !desc.contains("timeout_ms"),
            "schema description must not advertise parse-only aliases: {desc}"
        );
        assert!(
            serde_json::from_value::<TaskOutputArgs>(serde_json::json!({
                "task_ids": ["b-1"],
                "offset": 0
            }))
            .is_err(),
            "offset must be rejected as an unknown field"
        );
        assert!(
            serde_json::from_value::<TaskOutputArgs>(serde_json::json!({
                "task_ids": ["b-1"],
                "length": 100
            }))
            .is_err(),
            "length must be rejected as an unknown field"
        );
    }

    #[test]
    fn task_output_description_and_truncation_notice_stay_consistent() {
        let tool = TaskOutputTool {
            tasks: Arc::new(TaskRegistry::new()),
        };
        let desc = tool.description();
        assert!(desc.contains("16KB (16384 bytes)"), "{desc}");
        assert!(desc.contains("read_file"), "{desc}");
        assert!(desc.contains("output_file"), "{desc}");
        assert!(
            !desc.contains("offset/length") && !desc.contains("offset and length"),
            "{desc}"
        );
    }

    fn ctx() -> ToolContext {
        ToolContext::new(
            std::env::temp_dir(),
            tokio_util::sync::CancellationToken::new(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn bg_contract_late_exit_shows_snapshot_without_wait_proof() {
        use std::future::Future;
        use std::task::{Context, Waker};

        for (cancel, exit, wait) in [(false, 0, "deadline"), (true, 7, "cancelled")] {
            let tasks = Arc::new(TaskRegistry::new());
            let id = tasks.register_reserved(
                tasks.reserve_capacity().unwrap(),
                "test".into(),
                0,
                Default::default(),
                None,
            );
            let tool = TaskOutputTool {
                tasks: tasks.clone(),
            };
            let context = ctx();
            let args = |ms| TaskOutputArgs {
                task_ids: vec![id.clone()],
                timeout: Some(ms),
            };
            let mut query = std::pin::pin!(tool.run(&context, args(10)));
            assert!(query
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
            tokio::time::advance(std::time::Duration::from_millis(11)).await;
            if cancel {
                context.cancel.cancel();
            }
            tasks
                .commit_terminal(
                    &id,
                    crate::TerminationReason::Exited(exit),
                    false,
                    false,
                    None,
                )
                .unwrap();
            let result = query.await;
            let obs = &result.task_observations[0];
            assert!(result.prompt_text.contains(&format!("wait_reason: {wait}")));
            assert!(result
                .prompt_text
                .contains(&format!("termination_reason: exited ({exit})")));
            assert!(result.prompt_text.contains("timeout:0"));
            assert!(obs.terminal.is_none() && obs.visible_proof.is_none());
            assert_eq!(obs.wait_timed_out, !cancel);
            let poll = tool.run(&ctx(), args(0)).await;
            assert_eq!(poll.task_observations[0].exit_code, Some(exit));
            assert!(poll.task_observations[0].visible_proof.is_some());
        }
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
    async fn missing_ids_share_one_bounded_hint() {
        let tasks = Arc::new(TaskRegistry::new());
        for _ in 0..16 {
            tasks.insert_test_task(
                "done",
                Arc::new(std::sync::Mutex::new(String::new())),
                crate::TaskStatus::Exited(0),
            );
        }
        let out = TaskOutputTool { tasks }
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: (0..MAX_MULTI_WAIT_IDS)
                        .map(|n| format!("missing-{n}"))
                        .collect(),
                    timeout: None,
                },
            )
            .await;
        assert_eq!(out.prompt_text.matches("Known task IDs").count(), 1);
        assert!(out.prompt_text.contains("8 more"));
        assert!(out.prompt_text.contains("missing-19"));
        assert!(out.prompt_text.len() < 2048);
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

    #[tokio::test]
    async fn single_and_multi_task_snapshots_report_output_file_and_unavailable_fallback() {
        use crate::{TaskLogConfig, TaskLogStore, TaskStatus, TerminationReason};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            TaskLogStore::new_persistent(dir.path().join("sess.jsonl"), TaskLogConfig::default())
                .unwrap(),
        );
        let tasks = Arc::new(TaskRegistry::new().with_log_store(Arc::clone(&store)));
        tasks.set_owner_session_id("s");
        let large_a = (1..=600)
            .map(|i| format!("line-{i:04}-payload-0123456789"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let large_b = "b".repeat(20_000);
        let id_a = tasks.insert_test_task(
            "gen a",
            Arc::new(std::sync::Mutex::new(large_a.clone())),
            TaskStatus::Exited(0),
        );
        let id_b = tasks.insert_test_task(
            "gen b",
            Arc::new(std::sync::Mutex::new(large_b.clone())),
            TaskStatus::Exited(0),
        );
        store.append_chunk(&id_a, large_a.as_bytes());
        store.append_chunk(&id_b, large_b.as_bytes());
        store.flush().await.unwrap();
        let _ = tasks.commit_terminal(&id_a, TerminationReason::Exited(0), false, false, None);
        let _ = tasks.commit_terminal(&id_b, TerminationReason::Exited(0), false, false, None);

        let tool = TaskOutputTool {
            tasks: Arc::clone(&tasks),
        };
        let single = tool
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: vec![id_a.clone()],
                    timeout: None,
                },
            )
            .await;
        assert!(single.ok);
        assert!(single.prompt_text.len() <= MAX_DISPLAY_BYTES);
        assert!(
            single
                .prompt_text
                .contains("[truncated - use read_file on output_file for full content]"),
            "{}",
            single.prompt_text
        );
        let expected_path_a = store.log_path_for(&id_a).unwrap();
        assert!(
            single
                .prompt_text
                .contains(&format!("output_file: {}", expected_path_a.display())),
            "{}",
            single.prompt_text
        );

        let multi = tool
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: vec![id_a.clone(), id_b.clone()],
                    timeout: None,
                },
            )
            .await;
        assert!(multi.ok);
        assert!(
            multi.prompt_text.len() <= MAX_DISPLAY_BYTES,
            "len={}",
            multi.prompt_text.len()
        );
        assert!(multi
            .prompt_text
            .contains(&format!("output_file: {}", expected_path_a.display())));
        let expected_path_b = store.log_path_for(&id_b).unwrap();
        assert!(multi
            .prompt_text
            .contains(&format!("output_file: {}", expected_path_b.display())));

        // Without persistent store (in-memory / unavailable log), snapshot warns file unavailable.
        let mem_tasks = Arc::new(TaskRegistry::new());
        let id_mem = mem_tasks.insert_test_task(
            "mem",
            Arc::new(std::sync::Mutex::new(large_b)),
            TaskStatus::Exited(0),
        );
        let mem_tool = TaskOutputTool { tasks: mem_tasks };
        let mem_out = mem_tool
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: vec![id_mem],
                    timeout: None,
                },
            )
            .await;
        assert!(mem_out.prompt_text.len() <= MAX_DISPLAY_BYTES);
        assert!(
            mem_out
                .prompt_text
                .contains("[truncated - full output unavailable (no persistent log). Only rerun with narrower output if safe to repeat]"),
            "{}",
            mem_out.prompt_text
        );
        assert!(!mem_out.prompt_text.contains("output_file:"));

        // Incomplete log keeps output_file but accurately labels the saved log as partial.
        store.mark_pre_promotion_loss(&id_a, 512);
        let incomplete = tool
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: vec![id_a.clone()],
                    timeout: None,
                },
            )
            .await;
        assert!(
            incomplete.prompt_text.contains(
                "[truncated - partial log saved (pre_promotion_limit); use read_file on output_file to inspect captured content]"
            ),
            "{}",
            incomplete.prompt_text
        );
        assert!(
            !incomplete.prompt_text.contains("for full content"),
            "{}",
            incomplete.prompt_text
        );
        assert!(
            incomplete
                .prompt_text
                .contains(&format!("output_file: {}", expected_path_a.display())),
            "{}",
            incomplete.prompt_text
        );

        // Evicted log omits output_file and explains eviction.
        tasks.mark_delivered(&id_b);
        assert!(!store.evict_delivered_log(&id_b));
        tasks.confirm_delivery(crate::TerminalDelivery::for_test(&id_b));
        assert!(store.evict_delivered_log(&id_b));
        let evicted = tool
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: vec![id_b.clone()],
                    timeout: None,
                },
            )
            .await;
        assert!(
            evicted.prompt_text.contains(
                "[truncated - full output unavailable (log evicted). Only rerun with narrower output if safe to repeat]"
            ),
            "{}",
            evicted.prompt_text
        );
        assert!(!evicted.prompt_text.contains("output_file:"));

        // Missing file while metadata still claims Available reports log file missing cleanly.
        let id_missing = tasks.insert_test_task(
            "gen c",
            Arc::new(std::sync::Mutex::new("c".repeat(20_000))),
            TaskStatus::Exited(0),
        );
        store.append_chunk(&id_missing, &"c".repeat(20_000).into_bytes());
        store.flush().await.unwrap();
        let _ = tasks.commit_terminal(
            &id_missing,
            TerminationReason::Exited(0),
            false,
            false,
            None,
        );
        let path_missing = store.log_path_for(&id_missing).unwrap();
        std::fs::remove_file(&path_missing).unwrap();
        let missing_out = tool
            .run(
                &ctx(),
                TaskOutputArgs {
                    task_ids: vec![id_missing],
                    timeout: None,
                },
            )
            .await;
        assert!(
            missing_out.prompt_text.contains(
                "[truncated - full output unavailable (log file missing). Only rerun with narrower output if safe to repeat]"
            ),
            "{}",
            missing_out.prompt_text
        );
        assert!(!missing_out.prompt_text.contains("output_file:"));

        store.quiesce_for_delete().await;
    }
}
