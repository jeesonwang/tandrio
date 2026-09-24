use shell::RestoredQueueItem;

use crate::ui::SessionView;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RestoreCapture {
    pub s0: String,
    pub editing_prompt_id: Option<String>,
    pub edit_stash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RestoreApply {
    Keep,
    Replace(String),
}

pub(crate) fn apply_planned_restore(view: &mut dyn SessionView, apply: RestoreApply) {
    match apply {
        RestoreApply::Keep => {}
        RestoreApply::Replace(text) if text.is_empty() => view.clear_input(),
        RestoreApply::Replace(text) => view.set_input(&text),
    }
}

fn trimmed_segment(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn push_segment(out: &mut Vec<String>, text: &str) {
    if let Some(segment) = trimmed_segment(text) {
        out.push(segment);
    }
}

fn joined(segments: Vec<String>) -> String {
    segments.join("\n")
}

pub(crate) fn plan_restore(
    current: &str,
    capture: &RestoreCapture,
    rows: &[RestoredQueueItem],
) -> RestoreApply {
    let editing = capture.editing_prompt_id.as_deref();
    if current != capture.s0 {
        let mut seen = std::collections::HashSet::new();
        let mut extra = Vec::new();
        for row in rows {
            if !seen.insert(row.prompt_id.clone()) {
                continue;
            }
            if editing == Some(row.prompt_id.as_str()) {
                continue;
            }
            push_segment(&mut extra, &row.text);
        }
        if let Some(stash) = capture.edit_stash.as_deref() {
            push_segment(&mut extra, stash);
        }
        if extra.is_empty() {
            return RestoreApply::Keep;
        }
        let tail = joined(extra);
        if current.is_empty() {
            return RestoreApply::Replace(tail);
        }
        return RestoreApply::Replace(format!("{current}\n{tail}"));
    }

    let mut seen = std::collections::HashSet::new();
    let mut saw_edit = false;
    let mut segments = Vec::new();
    for row in rows {
        if !seen.insert(row.prompt_id.clone()) {
            continue;
        }
        if editing == Some(row.prompt_id.as_str()) {
            saw_edit = true;
            if capture.s0.trim().is_empty() {
                push_segment(&mut segments, &row.text);
            } else {
                push_segment(&mut segments, &capture.s0);
            }
        } else {
            push_segment(&mut segments, &row.text);
        }
    }

    if editing.is_some() {
        if saw_edit {
            if let Some(stash) = &capture.edit_stash {
                push_segment(&mut segments, stash);
            }
        } else if let Some(stash) = &capture.edit_stash {
            push_segment(&mut segments, stash);
        }
        return RestoreApply::Replace(joined(segments));
    }

    if seen.is_empty() {
        return RestoreApply::Keep;
    }
    push_segment(&mut segments, &capture.s0);
    RestoreApply::Replace(joined(segments))
}

#[cfg(test)]
mod tests {
    use super::*;
    use shell::RestoredQueueItem;

    fn row(id: &str, text: &str) -> RestoredQueueItem {
        RestoredQueueItem {
            prompt_id: id.into(),
            text: text.into(),
            image_spans: Vec::new(),
        }
    }

    fn cap(s0: &str, editing: Option<&str>, stash: Option<&str>) -> RestoreCapture {
        RestoreCapture {
            s0: s0.into(),
            editing_prompt_id: editing.map(str::to_string),
            edit_stash: stash.map(str::to_string),
        }
    }

    #[test]
    fn plan_restore_joins_queue_then_draft() {
        let apply = plan_restore(
            "等等",
            &cap("等等", None, None),
            &[row("A", "继续"), row("S", "/skill review")],
        );
        assert_eq!(
            apply,
            RestoreApply::Replace("继续\n/skill review\n等等".into())
        );
    }

    #[test]
    fn plan_restore_keeps_full_text_and_internal_newlines() {
        let body = format!("{}\nsecond", "x".repeat(90));
        let apply = plan_restore("", &cap("", None, None), &[row("A", &body)]);
        assert_eq!(apply, RestoreApply::Replace(body));
    }

    #[test]
    fn plan_restore_keeps_unsaved_edit_then_stash() {
        let apply = plan_restore(
            "A2",
            &cap("A2", Some("A"), Some("等等")),
            &[row("A", "saved-a"), row("B", "d")],
        );
        assert_eq!(apply, RestoreApply::Replace("A2\nd\n等等".into()));
    }

    #[test]
    fn plan_restore_blank_s0_uses_returned_edit_text() {
        let apply = plan_restore(
            "   ",
            &cap("   ", Some("A"), Some("D")),
            &[row("A", "saved-a")],
        );
        assert_eq!(apply, RestoreApply::Replace("saved-a\nD".into()));
    }

    #[test]
    fn plan_restore_steered_edit_swaps_stash_and_drops_s0() {
        let apply = plan_restore("A2", &cap("A2", Some("A"), Some("D")), &[row("B", "b")]);
        assert_eq!(apply, RestoreApply::Replace("b\nD".into()));
    }

    #[test]
    fn plan_restore_steered_edit_without_stash_clears_when_no_other_rows() {
        let apply = plan_restore("A2", &cap("A2", Some("A"), None), &[]);
        assert_eq!(apply, RestoreApply::Replace(String::new()));
    }

    #[test]
    fn plan_restore_empty_batch_keeps_existing_draft() {
        let apply = plan_restore("D", &cap("D", None, None), &[]);
        assert_eq!(apply, RestoreApply::Keep);
    }

    #[test]
    fn plan_restore_typing_keeps_current_text_other_rows_and_stash() {
        let apply = plan_restore(
            "A3",
            &cap("A2", Some("A"), Some("D")),
            &[row("A", "saved-a"), row("B", "B"), row("B", "duplicate")],
        );
        assert_eq!(apply, RestoreApply::Replace("A3\nB\nD".into()));
    }

    #[test]
    fn plan_restore_typing_without_edit_appends_rows_only() {
        let apply = plan_restore(
            "NEW",
            &cap("D", None, None),
            &[row("A", "a"), row("B", "b"), row("B", "again")],
        );
        assert_eq!(apply, RestoreApply::Replace("NEW\na\nb".into()));
    }

    #[test]
    fn plan_restore_typing_with_nothing_else_keeps_new_text() {
        let apply = plan_restore("NEW", &cap("D", None, None), &[]);
        assert_eq!(apply, RestoreApply::Keep);
    }

    #[test]
    fn plan_restore_skips_blank_segments() {
        let apply = plan_restore(
            "D",
            &cap("D", None, None),
            &[row("A", "  \n"), row("B", "b")],
        );
        assert_eq!(apply, RestoreApply::Replace("b\nD".into()));
    }
}
