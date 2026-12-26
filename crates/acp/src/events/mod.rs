//! Session event translation.

mod v1;
mod v2;

pub(crate) use v1::V1Events;
pub(crate) use v2::V2Events;

pub(crate) use v1::display_parts as v1_display_parts;
pub(crate) use v2::display_parts as v2_display_parts;

pub(crate) use v1::v1_retained_growth;
pub(crate) use v2::is_terminal_tool;
pub(crate) use v2::retained_growth;

pub(crate) fn background_report(
    event: &shell::SessionEvent,
) -> Option<&protocol::BackgroundTaskReport> {
    match event {
        shell::SessionEvent::TurnEnded { report, .. } => report.as_deref(),
        shell::SessionEvent::AgentMessageReceived {
            is_result: true,
            background_tasks,
            ..
        } => background_tasks.as_ref(),
        _ => None,
    }
}

fn background_report_text(event: &shell::SessionEvent) -> Option<(String, String)> {
    let report = background_report(event)?;
    let lines = report.display_lines(false);
    if lines.is_empty() {
        return None;
    }
    let owner: String = report
        .owner_agent_path
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    Some((format!("Background tasks · {owner}"), lines.join("\n")))
}

pub(crate) fn kind_str_for_name(name: &str) -> &'static str {
    match name {
        "read_file" | "list_dir" => "read",
        "grep" | "tool_search" => "search",
        "write_file" | "edit_file" => "edit",
        "bash" | "get_task_output" | "kill_task" => "execute",
        "todo_write" => "think",
        _ => "other",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisplayStage {
    Preview,
    Result,
}

impl DisplayStage {
    fn unclassified_write(self, name: &str, edit: &tools::EditDisplay) -> bool {
        match self {
            Self::Preview => name == "write_file" && edit.kind == tools::EditKind::Create,
            Self::Result => {
                // An orphaned historical result has no paired tool name.
                (name.is_empty() || name == "write_file")
                    && edit.kind == tools::EditKind::Update
                    && edit.prior_existence_unknown
            }
        }
    }
}
