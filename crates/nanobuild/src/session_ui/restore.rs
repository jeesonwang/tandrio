use std::collections::HashSet;

use protocol::ImageSpan;
use shell::RestoredQueueItem;

use crate::ui::{ComposerDraft, SessionView};

const IMAGE_ATTACHMENT_INVALID: &str = "image attachment state invalid";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RestoreCapture {
    pub s0: ComposerDraft,
    pub editing_prompt_id: Option<String>,
    pub edit_stash: Option<ComposerDraft>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RestoreApply {
    Keep,
    Replace(ComposerDraft),
}

pub(crate) fn apply_planned_restore(view: &mut dyn SessionView, apply: RestoreApply) {
    match apply {
        RestoreApply::Keep => {}
        RestoreApply::Replace(draft) if draft.text.is_empty() => view.clear_input(),
        RestoreApply::Replace(draft) => view.set_input_draft(&draft),
    }
}

struct Segment {
    text: String,
    spans: Vec<ImageSpan>,
}

fn prepare_segment(text: &str, spans: &[ImageSpan]) -> Result<Option<Segment>, &'static str> {
    if protocol::validate_image_spans(text, spans).is_err() {
        return Err(IMAGE_ATTACHMENT_INVALID);
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let leading = match text.find(trimmed) {
        Some(index) => index,
        None => return Err(IMAGE_ATTACHMENT_INVALID),
    };
    let mut shifted = spans.to_vec();
    if shift_back(&mut shifted, leading).is_err() {
        return Err(IMAGE_ATTACHMENT_INVALID);
    }
    if protocol::validate_image_spans(trimmed, &shifted).is_err() {
        return Err(IMAGE_ATTACHMENT_INVALID);
    }
    Ok(Some(Segment {
        text: trimmed.to_string(),
        spans: shifted,
    }))
}

fn shift_back(spans: &mut [ImageSpan], leading: usize) -> Result<(), &'static str> {
    for span in spans.iter() {
        if span.start < leading || span.end < leading {
            return Err(IMAGE_ATTACHMENT_INVALID);
        }
    }
    for span in spans.iter_mut() {
        span.start -= leading;
        span.end -= leading;
    }
    Ok(())
}

fn push_segment(
    out: &mut Vec<Segment>,
    text: &str,
    spans: &[ImageSpan],
) -> Result<(), &'static str> {
    match prepare_segment(text, spans) {
        Ok(Some(segment)) => {
            out.push(segment);
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(err) => Err(err),
    }
}

fn joined(segments: Vec<Segment>) -> Result<ComposerDraft, &'static str> {
    let mut text = String::new();
    let mut spans = Vec::new();
    for segment in segments {
        let prefix = if text.is_empty() {
            0
        } else {
            match text.len().checked_add(1) {
                Some(prefix) => prefix,
                None => return Err(IMAGE_ATTACHMENT_INVALID),
            }
        };
        let mut segment_spans = segment.spans;
        if protocol::try_shift_image_spans(&mut segment_spans, prefix).is_err() {
            return Err(IMAGE_ATTACHMENT_INVALID);
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&segment.text);
        spans.extend(segment_spans);
    }
    if protocol::validate_image_spans(&text, &spans).is_err() {
        return Err(IMAGE_ATTACHMENT_INVALID);
    }
    Ok(ComposerDraft {
        text,
        image_spans: spans,
    })
}

fn push_rows(
    out: &mut Vec<Segment>,
    rows: &[RestoredQueueItem],
    editing: Option<&str>,
    skip_editing: bool,
    capture: &RestoreCapture,
) -> Result<(), &'static str> {
    let mut seen = HashSet::new();
    for row in rows {
        if !seen.insert(row.prompt_id.clone()) {
            continue;
        }
        if editing == Some(row.prompt_id.as_str()) {
            if skip_editing {
                continue;
            }
            if capture.s0.text.trim().is_empty() {
                push_segment(out, &row.text, &row.image_spans)?;
            } else {
                push_segment(out, &capture.s0.text, &capture.s0.image_spans)?;
            }
        } else {
            push_segment(out, &row.text, &row.image_spans)?;
        }
    }
    Ok(())
}

pub(crate) fn plan_restore(
    current: &ComposerDraft,
    capture: &RestoreCapture,
    rows: &[RestoredQueueItem],
) -> Result<RestoreApply, &'static str> {
    let editing = capture.editing_prompt_id.as_deref();
    if current != &capture.s0 {
        let mut extra = Vec::new();
        push_rows(&mut extra, rows, editing, true, capture)?;
        if let Some(stash) = capture.edit_stash.as_ref() {
            push_segment(&mut extra, &stash.text, &stash.image_spans)?;
        }
        if extra.is_empty() {
            return Ok(RestoreApply::Keep);
        }
        if protocol::validate_image_spans(&current.text, &current.image_spans).is_err() {
            return Err(IMAGE_ATTACHMENT_INVALID);
        }
        let mut segments = Vec::new();
        if !current.text.is_empty() {
            segments.push(Segment {
                text: current.text.clone(),
                spans: current.image_spans.clone(),
            });
        }
        segments.extend(extra);
        return Ok(RestoreApply::Replace(joined(segments)?));
    }

    let mut segments = Vec::new();
    push_rows(&mut segments, rows, editing, false, capture)?;
    if editing.is_some() {
        if let Some(stash) = capture.edit_stash.as_ref() {
            push_segment(&mut segments, &stash.text, &stash.image_spans)?;
        }
        return Ok(RestoreApply::Replace(joined(segments)?));
    }

    let mut seen = HashSet::new();
    for row in rows {
        seen.insert(row.prompt_id.clone());
    }
    if seen.is_empty() {
        return Ok(RestoreApply::Keep);
    }
    push_segment(&mut segments, &capture.s0.text, &capture.s0.image_spans)?;
    Ok(RestoreApply::Replace(joined(segments)?))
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

    fn draft(text: &str) -> ComposerDraft {
        ComposerDraft {
            text: text.into(),
            image_spans: Vec::new(),
        }
    }

    fn cap(s0: &str, editing: Option<&str>, stash: Option<&str>) -> RestoreCapture {
        RestoreCapture {
            s0: draft(s0),
            editing_prompt_id: editing.map(str::to_string),
            edit_stash: stash.map(draft),
        }
    }

    fn planned(
        current: &str,
        capture: &RestoreCapture,
        rows: &[RestoredQueueItem],
    ) -> RestoreApply {
        plan_restore(&draft(current), capture, rows).expect("text restore")
    }

    #[test]
    fn plan_restore_joins_queue_then_draft() {
        let apply = planned(
            "等等",
            &cap("等等", None, None),
            &[row("A", "继续"), row("S", "/skill review")],
        );
        assert_eq!(
            apply,
            RestoreApply::Replace(draft("继续\n/skill review\n等等"))
        );
    }

    #[test]
    fn plan_restore_keeps_full_text_and_internal_newlines() {
        let body = format!("{}\nsecond", "x".repeat(90));
        let apply = planned("", &cap("", None, None), &[row("A", &body)]);
        assert_eq!(apply, RestoreApply::Replace(draft(&body)));
    }

    #[test]
    fn plan_restore_keeps_unsaved_edit_then_stash() {
        let apply = planned(
            "A2",
            &cap("A2", Some("A"), Some("等等")),
            &[row("A", "saved-a"), row("B", "d")],
        );
        assert_eq!(apply, RestoreApply::Replace(draft("A2\nd\n等等")));
    }

    #[test]
    fn plan_restore_blank_s0_uses_returned_edit_text() {
        let apply = planned(
            "   ",
            &cap("   ", Some("A"), Some("D")),
            &[row("A", "saved-a")],
        );
        assert_eq!(apply, RestoreApply::Replace(draft("saved-a\nD")));
    }

    #[test]
    fn plan_restore_steered_edit_swaps_stash_and_drops_s0() {
        let apply = planned("A2", &cap("A2", Some("A"), Some("D")), &[row("B", "b")]);
        assert_eq!(apply, RestoreApply::Replace(draft("b\nD")));
    }

    #[test]
    fn plan_restore_steered_edit_without_stash_clears_when_no_other_rows() {
        let apply = planned("A2", &cap("A2", Some("A"), None), &[]);
        assert_eq!(apply, RestoreApply::Replace(draft("")));
    }

    #[test]
    fn plan_restore_empty_batch_keeps_existing_draft() {
        let apply = planned("D", &cap("D", None, None), &[]);
        assert_eq!(apply, RestoreApply::Keep);
    }

    #[test]
    fn plan_restore_typing_keeps_current_text_other_rows_and_stash() {
        let apply = planned(
            "A3",
            &cap("A2", Some("A"), Some("D")),
            &[row("A", "saved-a"), row("B", "B"), row("B", "duplicate")],
        );
        assert_eq!(apply, RestoreApply::Replace(draft("A3\nB\nD")));
    }

    #[test]
    fn plan_restore_typing_without_edit_appends_rows_only() {
        let apply = planned(
            "NEW",
            &cap("D", None, None),
            &[row("A", "a"), row("B", "b"), row("B", "again")],
        );
        assert_eq!(apply, RestoreApply::Replace(draft("NEW\na\nb")));
    }

    #[test]
    fn plan_restore_typing_with_nothing_else_keeps_new_text() {
        let apply = planned("NEW", &cap("D", None, None), &[]);
        assert_eq!(apply, RestoreApply::Keep);
    }

    #[test]
    fn plan_restore_skips_blank_segments() {
        let apply = planned(
            "D",
            &cap("D", None, None),
            &[row("A", "  \n"), row("B", "b")],
        );
        assert_eq!(apply, RestoreApply::Replace(draft("b\nD")));
    }
}
