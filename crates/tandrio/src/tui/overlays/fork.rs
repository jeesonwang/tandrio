use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

use super::{overlay_blocks_modified_char, OverlayCtx};
use crate::config::{ThemePreference, WorktreePreference};
use crate::tui::card::{
    borderless_card, layout_card, plain_selection_row, plain_selection_row_with_detail,
    truncate_width, CardLayout,
};
use crate::tui::render::truncate_middle;
use crate::ui::{InputEvent, WorktreeChoiceKind};

const CHOICES: [&str; 2] = ["Use current Git worktree", "Create new Git worktree"];
const SHORT_CHOICES: [&str; 2] = ["Current worktree", "New Git worktree"];
// Each choice can take two lines, followed by a gap and the shared preference.
pub(crate) const BODY_ROWS: usize = 2 * CHOICES.len() + 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkState {
    pub kind: WorktreeChoiceKind,
    pub title: Option<String>,
    pub dirty: bool,
    pub selected: usize,
    pub remember: bool,
}

impl ForkState {
    pub fn new(kind: WorktreeChoiceKind, title: Option<String>, dirty: bool) -> Self {
        Self {
            kind,
            title,
            dirty,
            selected: 0,
            remember: false,
        }
    }

    pub(crate) fn card_title(&self, width: usize) -> String {
        let (question, short, title) = match self.kind {
            WorktreeChoiceKind::New => (
                "Where should the new conversation run?",
                "New session",
                None,
            ),
            WorktreeChoiceKind::Fork => (
                "Where should the forked conversation run?",
                "Fork session",
                self.title
                    .as_deref()
                    .and_then(crate::input::sanitize_fork_title),
            ),
        };
        let suffix_width = title.as_deref().map_or(0, |s| 3 + s.width());
        let prefix = if question.len() + suffix_width <= width {
            question
        } else {
            short
        };
        let room = width.saturating_sub(prefix.len() + 3);
        match title {
            Some(title) if room > 0 => format!("{prefix} · {}", truncate_middle(&title, room)),
            _ => truncate_width(prefix, width),
        }
    }
}

pub(crate) fn handle_key(
    state: &mut ForkState,
    key: KeyEvent,
    _ctx: OverlayCtx<'_>,
) -> Option<InputEvent> {
    if overlay_blocks_modified_char(&key) {
        return None;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k' | 'K') => {
            move_selection(state, -1);
            None
        }
        KeyCode::Down | KeyCode::Char('j' | 'J') => {
            move_selection(state, 1);
            None
        }
        KeyCode::Esc => Some(InputEvent::ForkCancel),
        KeyCode::Char(' ') if key.kind == KeyEventKind::Press => {
            state.remember = !state.remember;
            None
        }
        KeyCode::Enter if key.kind == KeyEventKind::Press => {
            let worktree = state.selected == 1;
            let remember = state.remember.then_some(if worktree {
                WorktreePreference::Always
            } else {
                WorktreePreference::Never
            });
            Some(InputEvent::ForkConfirm {
                kind: state.kind,
                worktree,
                remember,
                title: state.title.clone(),
            })
        }
        _ => None,
    }
}

pub(crate) fn move_selection(state: &mut ForkState, delta: i32) {
    state.selected = (state.selected as i32)
        .saturating_add(delta)
        .clamp(0, (CHOICES.len() - 1) as i32) as usize;
}

pub(crate) fn click(state: &mut ForkState, row: usize) {
    if row < CHOICES.len() {
        state.selected = row;
    } else {
        // Only the checkbox and the two choices have hit targets.
        state.remember = !state.remember;
    }
}

fn descriptions(dirty: bool) -> [[&'static str; 3]; 2] {
    if dirty {
        [
            [
                "Keep working with uncommitted changes.",
                "Keep local changes.",
                "Keep changes",
            ],
            [
                "Start from HEAD without uncommitted changes.",
                "Exclude local changes.",
                "Clean HEAD",
            ],
        ]
    } else {
        [
            [
                "Keep using the current working directory.",
                "Use this directory.",
                "Same files",
            ],
            [
                "Start from HEAD in a separate directory.",
                "Start from HEAD.",
                "From HEAD",
            ],
        ]
    }
}

fn fitting_detail(variants: [&'static str; 3], width: usize) -> &'static str {
    variants
        .into_iter()
        .find(|text| text.len() <= width)
        .unwrap_or_default()
}

pub(crate) fn render(
    theme: ThemePreference,
    state: &ForkState,
    content_w: usize,
    mut area: Rect,
) -> (Vec<Line<'static>>, CardLayout, Option<usize>) {
    let checkbox = if state.remember { "☑" } else { "☐" };
    let details = descriptions(state.dirty);
    let labels = if content_w >= CHOICES[0].len() {
        CHOICES
    } else if content_w >= SHORT_CHOICES[0].len() {
        SHORT_CHOICES
    } else if content_w >= 8 {
        ["Here", "Worktree"]
    } else {
        ["Here", "WT"]
    };
    let label_width = labels[0].len().max(labels[1].len());
    let detail_width = content_w.saturating_sub(label_width + 2);
    // Two borders, two choices, a gap and the checkbox fit in six rows.
    const INLINE_HEIGHT: u16 = 6;
    let stacked = area.height > INLINE_HEIGHT && details.iter().any(|d| d[0].len() > detail_width);
    // Keep the card anchored above the composer when both details fit inline.
    if !stacked && area.height > INLINE_HEIGHT {
        area.y = area.bottom() - INLINE_HEIGHT;
        area.height = INLINE_HEIGHT;
    }
    let mut layout = if area.height <= 4 {
        borderless_card(area, BODY_ROWS, 0)
    } else {
        layout_card(area, 0, BODY_ROWS, 0, 0)
    };
    let rows = layout.visible_body.len();
    // Keep the composer and scrollback stationary even when only one line is free.
    if rows < 3 {
        let labels = match area.width {
            61.. => [CHOICES[0], CHOICES[1], " Remember"],
            46.. => [SHORT_CHOICES[0], SHORT_CHOICES[1], " Remember"],
            26.. => ["Here", "Worktree", " Remember"],
            22.. => ["Here", "Worktree", " Save"],
            17.. => ["Here", "Worktree", ""],
            _ => [".", "WT", ""],
        };
        let mut line = Line::default();
        layout.row_hits.clear();
        for (index, label) in labels.iter().enumerate() {
            let marker = if index == CHOICES.len() {
                checkbox
            } else if index == state.selected {
                "›"
            } else {
                " "
            };
            if index > 0 {
                line.push_span(" ");
            }
            let x = area.x + line.width() as u16;
            let width = (1 + label.len() as u16).min(area.right().saturating_sub(x));
            if width > 0 {
                layout
                    .row_hits
                    .push((index, Rect::new(x, area.y, width, 1)));
                line.push_span(format!("{marker}{label}"));
            }
        }
        let mut lines = vec![line];
        if rows == 2 {
            lines.push(Line::from(fitting_detail(
                details[state.selected],
                area.width as usize,
            )));
        }
        return (lines, layout, None);
    }
    let (r, g, b) = theme.colors().muted;
    let muted = Color::Rgb(r, g, b);
    let mut lines = Vec::with_capacity(rows);
    let inline = details.map(|d| fitting_detail(d, detail_width));
    let show_inline = inline.iter().all(|text| !text.is_empty());
    for (index, label) in labels.into_iter().enumerate() {
        if stacked {
            lines.push(plain_selection_row(theme, label, content_w));
            lines.push(Line::styled(
                fitting_detail(details[index], content_w),
                muted,
            ));
        } else {
            lines.push(plain_selection_row_with_detail(
                theme,
                &format!("{label:<label_width$} "),
                inline[index],
                content_w,
                show_inline,
            ));
        }
    }
    if rows > lines.len() + 1 {
        // On a short, narrow terminal the gap can still hold the selected warning.
        if !stacked && !show_inline {
            lines.push(Line::styled(
                fitting_detail(details[state.selected], content_w),
                muted,
            ));
        } else {
            lines.push(Line::default());
        }
    }
    let label = if content_w >= 29 {
        "Remember for /new and /fork"
    } else if content_w >= 17 {
        "Remember choice"
    } else if content_w >= 10 {
        "Remember"
    } else {
        "Save"
    };
    let text = format!("{checkbox} {label}");
    lines.push(Line::styled(truncate_width(&text, content_w), muted));
    // A stacked description is part of the same mouse target as its label.
    let stride = if stacked { 2 } else { 1 };
    layout.row_hits.retain_mut(|(row, hit)| {
        if *row == lines.len() - 1 {
            *row = CHOICES.len();
        } else if *row == 0 || *row == stride {
            *row /= stride;
            hit.height = stride as u16;
        } else {
            return false;
        }
        true
    });
    (lines, layout, Some(state.selected * stride))
}
