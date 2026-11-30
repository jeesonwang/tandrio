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

pub(crate) fn kind_str_for_name(name: &str) -> &'static str {
    match name {
        "read_file" | "list_dir" => "read",
        "grep" | "tool_search" => "search",
        "write_file" | "edit_file" | "search_replace" => "edit",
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
