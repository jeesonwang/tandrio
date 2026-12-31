mod activity_rail;
mod approval_layout;
mod cards;
mod chrome;
mod clipboard_state;
mod completion;
mod composer_keys;
mod composer_paint;
mod frame;
mod frame_commit;
mod input;
mod keyboard_modes;
mod mouse;
mod mouse_selection;
mod navigation;
mod notifications;
mod overlay_commands;
mod paint_line;
mod permission_navigation;
mod policy;
mod queue;
mod queue_edit;
mod selection;
mod session_view;
mod style;
mod subagent_transcript;
mod terminal_event;
mod viewport_render;

#[cfg(test)]
pub(crate) use self::composer_paint::layout_input;
use self::composer_paint::*;
pub(crate) use self::paint_line::truncate_cols;
use self::paint_line::*;
use self::selection::*;
pub(crate) use self::style::compose_style_with_theme;
use self::style::*;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, stdout, Stdout};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use chrono::Local;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use protocol::ConversationItem;
use ratatui::backend::CrosstermBackend;
#[cfg(test)]
use ratatui::backend::TestBackend;
use ratatui::layout::{Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::{Frame, Terminal};
use sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT;
#[cfg(test)]
use skills::{SkillDiagnostic, SkillInfo};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::activity::{scan_activity, ActivityState, ActivityUnit, InteractionTarget};
use super::card::{
    allocate_screen, layout_card, layout_card_with_max_body, layout_permission_card, mention_row,
    outer_hpad, outer_vpad, paint_overlay_scrollbar, permission_content_width, render_card,
    render_permission_card, scrollbar_thumb, CardLayout, LayoutMode, LayoutRequest,
    PermissionCardState, PermissionFocus, MAX_BODY_ROWS, MAX_QUESTION_BODY_ROWS,
};
use super::clipboard::{self, Clipboard, ClipboardError, CopyKind, CopyResult, SystemClipboard};
#[cfg(test)]
use super::file_mentions::MentionWorkerHooks;
use super::file_mentions::{
    mention_chip_parts, parse_mention_scope, ComposerTarget, MentionChipPart, MentionQuery,
    MentionSearchEngine, MentionSearchPhase, OwnedMentionHit,
};
use super::input_box::{image_paths_from_paste, input_cursor_stops, input_grapheme_width};
use super::modal_list::toggle_fold;
use super::overlays::{
    changes as changes_overlay, copy as copy_overlay, detail_list as detail_list_overlay,
    effort as effort_overlay, fork as fork_overlay, help as help_overlay, mcps as mcps_overlay,
    model as model_overlay, overlay_blocks_modified_char, permission as permission_overlay,
    permissions as permissions_overlay, prompt_history as prompt_history_overlay,
    question as question_overlay, queue as queue_overlay, rename as rename_overlay,
    resume as resume_overlay, rewind as rewind_overlay, session_confirm as session_confirm_overlay,
    settings as settings_overlay, skills as skills_overlay, subagents as subagents_overlay,
    tasks as tasks_overlay, OverlayCtx, OverlayHost, OverlayLayout, QueueState, RewindState,
};
use super::scrollback::ScrollbackCache;
use super::slash::SlashEntryView;
use super::slash_menu::{self, SlashLayout, SlashViewport};
use super::text_selection::{Edge, TextHit, TextPoint, TextSelection};
use super::todo_list::{
    clamp_todo_scroll, clamp_todo_scroll_in, render_todo_list_in, render_todo_summary,
    todo_list_rows, visible_todo_count,
};
use super::turn_status::TurnStatus;
use super::{
    compose_status_line, shorten_cwd, slash_argument_ghost_for_scope, slash_ghost,
    slash_matches_for_scope, AnchorPoint, BranchCache, BranchSegment, EntryId, Focus,
    HeaderPresentation, InputBox, LineStyle, PaintedLine, ScrollAnchor, SessionView,
    SkillSlashEntry, SpanRole, SpanStyle, StatusLineInput, SystemKind, TerminalColor, ToastKind,
    ToolFrame, ToolLineBg, ToolStatus, TranscriptEntry, TranscriptModel, WordStyle,
};
use super::{cue_palette, palette, queue_palette, theme_paint, todo_palette};
#[cfg(test)]
use super::{turn_status::ActivityKind, turn_status::STATUS_ANIMATION_INTERVAL, RETRYING};
#[cfg(test)]
use super::{
    ACCENT_ERROR, ACCENT_PRIMARY, ACCENT_SUCCESS, BACKGROUND, BG_RESET, BORDER, BORDER_FOCUS,
    BORDER_MUTED, DIFF_DELETE, DIFF_DELETE_BG, DIFF_HUNK, DIFF_INSERT, DIFF_INSERT_BG, DIFF_META,
    DIM, FAILED, FG, MUTED, OK, RUNNING, SELECT_BG, TOOL_NUMBER, TOOL_OUTPUT, TOOL_PATH, USER_BG,
    WRITING,
};
use crate::config::{FollowUpBehavior, RunEditCards, ShowTimestamps, ThemePreference};
use crate::extensions_ui::truncate_ellipsis;
use crate::ui::{
    ComposerDraft, InputEvent, OverlayAck, OverlayCommand, OverlayKind, OverlayOpen,
    OverlayRefresh, PromptQueueView, QueueEditThen, Submission, UiOperation,
};
use shell::{QueuedPromptView, SessionEvent};

const TOOL_ANIMATION_INTERVAL: Duration = Duration::from_millis(80);
const TOOL_ANIMATION_STEPS: u64 = 12;
#[cfg(test)]
const NEW_MESSAGES_CUE: &str = "↓ New messages";
#[cfg(test)]
const JUMP_TO_BOTTOM_CUE: &str = "↓ Jump to bottom";
const ESC_DOUBLE_PRESS_TTL: Duration = Duration::from_millis(800);
const ESC_CLEAR_HINT: &str = "press again to clear";
const ESC_REWIND_HINT: &str = "press again to rewind";

enum TuiTerminal {
    Crossterm(Terminal<CrosstermBackend<Stdout>>),
    #[cfg(test)]
    Test(Terminal<TestBackend>, bool),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VersionedDraft {
    pub(crate) generation: u64,
    pub(crate) draft: ComposerDraft,
}

#[derive(Debug)]
pub(crate) struct InputLayout {
    pub(crate) lines: Vec<Line<'static>>,
    cursor_row: u16,
    cursor_col: u16,
    // Visible (byte offset, row, column) stops relative to the input interior.
    stops: Vec<(usize, usize, usize)>,
}

pub(crate) struct Toast {
    source: notifications::NoticeSource,
    pub(crate) text: String,
    until: Instant,
    remaining: Duration,
    visible: bool,
    kind: ToastKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscArm {
    Clear,
    Rewind,
}

fn esc_arm_hint(arm: EscArm) -> Option<&'static str> {
    match arm {
        EscArm::Clear => Some(ESC_CLEAR_HINT),
        EscArm::Rewind => Some(ESC_REWIND_HINT),
    }
}

enum EscPolicy {
    NotEsc,
    Handled(Option<InputEvent>),
}

struct SuspendedQueueEdit {
    prompt_id: String,
    draft: ComposerDraft,
}

pub struct QueueEditSession {
    pub prompt_id: String,
    pub stash: Option<ComposerDraft>,
}

struct PendingEsc {
    arm: EscArm,
    until: Instant,
}

#[derive(Clone, Copy, Debug, Default)]
struct TextSelectionState {
    anchor: Option<TextHit>,
    selection: Option<TextSelection>,
    // Pinned prompts and the body may have hidden lines between them.
    pinned: Option<(usize, usize)>,
    generation: u64,
    held: bool,
    started_blank: bool,
    press_row: u16,
    pointer: Position,
    scroll: Option<(Position, Instant)>,
}

impl TextSelectionState {
    fn reconcile(state: &mut Option<Self>, cache: &ScrollbackCache) {
        let Some(drag) = state else { return };
        if drag.generation == cache.generation() {
            return;
        }
        if drag.generation.checked_add(1) == Some(cache.generation())
            && drag.anchor.is_some_and(|hit| cache.unchanged_hit(hit))
            && drag
                .selection
                .is_none_or(|range| cache.unchanged(range.ordered().1))
        {
            drag.generation = cache.generation();
        } else {
            *state = None;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClickTarget {
    Transcript(TextPoint, u64),
    Permission(TextPoint),
    Composer(usize),
}

#[derive(Clone, Copy)]
struct TextClick {
    at: Instant,
    position: Position,
    target: ClickTarget,
    count: u8,
}

impl TextClick {
    fn reconcile(click: &mut Option<Self>, cache: &ScrollbackCache) {
        let Some(last) = click else { return };
        let ClickTarget::Transcript(point, generation) = &mut last.target else {
            return;
        };
        if *generation == cache.generation() {
            return;
        }
        if generation.checked_add(1) == Some(cache.generation()) && cache.unchanged(*point) {
            *generation = cache.generation();
        } else {
            *click = None;
        }
    }
}

#[derive(Clone)]
struct InputHit {
    range: std::ops::Range<usize>,
    edge: Edge,
}

struct InputDrag {
    press: Position,
    cursor: usize,
    origin: InputHit,
    range: std::ops::Range<usize>,
}

#[derive(Default)]
pub(crate) struct FrameGeometry {
    header_hits: Vec<(InteractionTarget, Rect)>,
    body_hits: Vec<(InteractionTarget, Rect)>,
    transcript_area: Rect,
    input_area: Rect,
    input_stops: Vec<(usize, usize, usize)>,
    queue_list_area: Rect,
    queue_selection: Option<queue::PresentedSelection>,
    todo_list_area: Rect,
    row_hits: Vec<(usize, Rect)>,
    confirmation_area: Rect,
    cue_area: Rect,
    cue_button: Rect,
    /// Right rail from the last committed frame. Empty when the rail is closed.
    rail_area: Rect,
    rail_controls: Vec<(super::rail::RailControl, Rect)>,
    rail_lists: Vec<(super::rail::activity::RailGroupKind, Rect)>,
    rail_generation: u64,
    #[cfg(test)]
    footer_area: Rect,
    pub(crate) card_layout: Option<CardLayout>,
    modal_row_hits: Vec<(usize, Rect, Option<String>)>,
}

impl FrameGeometry {
    fn new(width: u16, height: u16) -> Self {
        Self {
            transcript_area: Rect::new(0, 1, width.max(1), height.saturating_sub(5).max(1)),
            ..Self::default()
        }
    }
}

impl TuiTerminal {
    fn size(&self) -> io::Result<ratatui::layout::Size> {
        match self {
            Self::Crossterm(t) => t.size(),
            #[cfg(test)]
            Self::Test(t, _) => t.size(),
        }
    }

    fn resize(&mut self, area: Rect) -> io::Result<()> {
        match self {
            Self::Crossterm(t) => t.resize(area),
            #[cfg(test)]
            Self::Test(t, _) => t.resize(area),
        }
    }

    fn try_draw<F>(&mut self, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut Frame<'_>) -> io::Result<()>,
    {
        match self {
            Self::Crossterm(t) => {
                t.try_draw(f)?;
                Ok(())
            }
            #[cfg(test)]
            Self::Test(t, fail_next_draw) => {
                if std::mem::take(fail_next_draw) {
                    return Err(io::Error::other("injected terminal draw failure"));
                }
                t.try_draw(f)?;
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PermissionModeBindingEntry {
    workspace: Option<protocol::WorkspaceIdentity>,
    flags: (bool, bool, bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangesTurnScope {
    CurrentTurn,
    LastCompletedTurn,
    None,
}

#[derive(Default)]
struct SlashViewportState {
    query: String,
    subagent: bool,
    entries: Vec<SlashEntryView>,
    offsets: SlashViewport,
}

impl SlashViewportState {
    fn matches(&self, query: &str, subagent: bool, entries: &[SlashEntryView]) -> bool {
        self.query == query && self.subagent == subagent && self.entries == entries
    }

    fn update(
        &mut self,
        query: &str,
        subagent: bool,
        entries: &[SlashEntryView],
        offsets: SlashViewport,
    ) {
        if !self.matches(query, subagent, entries) {
            query.clone_into(&mut self.query);
            self.subagent = subagent;
            entries.clone_into(&mut self.entries);
        }
        self.offsets = offsets;
    }
}

struct SlashSnapshot {
    presented_at: Instant,
    terminal_size: (u16, u16),
    query: String,
    subagent: bool,
    entries: Vec<SlashEntryView>,
    layout: SlashLayout,
}

pub struct TuiView {
    terminal: TuiTerminal,
    entered: bool,
    transcript: TranscriptModel,
    prompt_history_directory: Option<PathBuf>,
    pub(crate) input: InputBox,
    pub(crate) used_tokens: Option<u64>,
    context_window: Option<u64>,
    auto_compact_threshold_percent: u8,
    model: String,
    model_provider: String,
    model_provider_count: usize,
    thinking_level: Option<String>,
    branch_segment: Option<BranchSegment>,
    branch_cache: BranchCache,
    cwd: PathBuf,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) skill_user_dir: Option<PathBuf>,
    cwd_disp: String,
    bypass: bool,
    accept_edits: bool,
    auto_approve: bool,
    steer: bool,
    pub(super) theme: ThemePreference,
    run_edit: RunEditCards,
    queued: Vec<QueuedPromptView>,
    queue_interrupt: Option<queue_edit::QueueInterrupt>,
    pub(crate) editing_queue: Option<QueueEditSession>,
    suspended_queue_edit: Option<SuspendedQueueEdit>,
    pub(crate) permission: Option<PermissionCardState>,
    pub(crate) permission_frame_drawn: bool,
    approval_layout: Option<approval_layout::ApprovalLayout>,
    approval_navigation: permission_navigation::ApprovalNavigation,
    child_reading: HashMap<String, subagent_transcript::ChildReading>,
    pub(crate) question: Option<question_overlay::QuestionCardState>,
    last_question_shortcut: Option<(KeyCode, Instant)>,
    subagents: Vec<tools::AgentSnapshot>,
    changes: tools::TurnDiffSnapshot,
    bound_changes_session: String,
    pub(crate) bound_changes_parent_name: Option<String>,
    active_parent_turn_id: Option<String>,
    changes_generation: u64,
    running: Vec<tools::RunningTaskSnapshot>,
    // Task IDs are local to their owner. The right rail keeps its root-only scope.
    child_tasks: HashSet<(String, String)>,
    pub(crate) rail_task_snapshot: Option<crate::ui::RailTaskSnapshot>,
    pub(crate) rail_task_group: super::rail::activity::RailGroupState,
    rail_subagent_group: super::rail::activity::RailGroupState,
    rail_running_cells: Vec<Position>,
    rail_has_elapsed_rows: bool,
    last_rail_elapsed_sec: Option<i64>,
    /// Activation eligibility is revoked on a failed frame without losing geometry.
    rail_frame_valid: bool,
    /// Set only by successful-frame visibility integration; false until committed.
    pub(crate) rail_task_demand: bool,
    pub(crate) rail_task_refresh_requested: bool,
    rail_task_all_requested: bool,
    /// Rail body height from the last layout trial. Zero before the rail is measured.
    rail_budget_height: u16,
    /// Last layout kept the full width because the mode was not Normal.
    rail_layout_suppressed: bool,
    pub(crate) overlays: OverlayHost,
    skill_slash: Vec<SkillSlashEntry>,
    slash_viewport: SlashViewportState,
    painted_slash: Option<SlashSnapshot>,
    mention_engine: MentionSearchEngine,
    mention_query_id: u64,
    mention_walk_scope: Option<(PathBuf, String, ComposerTarget)>,
    mention_active_query: Option<(PathBuf, ComposerTarget, (usize, usize), String)>,
    mention_walk_generation: u64,
    pub(in crate::tui) mention_hits: Vec<OwnedMentionHit>,
    pub(in crate::tui) mention_searching: bool,
    mention_selected_path: Option<String>,
    recent_session_files: HashSet<String>,
    #[cfg(test)]
    mention_auto_drain_for_test: bool,
    #[cfg(test)]
    mention_stub_dir: Option<Arc<tempfile::TempDir>>,
    pub(crate) follow: bool,
    scroll: usize,
    focus: Focus,
    selection: Option<InteractionTarget>,
    activity_state: ActivityState,
    activity_units: Vec<ActivityUnit>,
    session_epoch: u64,
    anchor: Option<ScrollAnchor>,
    seen_revision: u64,
    pub(crate) new_output: bool,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) page: u16,
    pub(crate) last_total: usize,
    dirty: bool,
    animation_tick: u64,
    last_animation_frame: Instant,
    agent_animation_epoch: Instant,
    agent_frame: u64,
    visible_running_agent: bool,
    pub(crate) turn_status: TurnStatus,
    pub(crate) todos: Vec<tools::TodoItem>,
    todo_scroll: usize,
    todo_scroll_manual: bool,
    todo_generation: u64,
    todo_hidden: bool,
    /// A manual expansion overrides short-screen compaction for this reply only.
    todo_expanded_for_reply: Option<EntryId>,
    /// Rail summary, including a height concession, eats the wheel without scrolling.
    rail_todo_summary: bool,
    /// Left-stack columns used to wrap the transcript. `None` before the first frame.
    frame_stack_cols: Option<usize>,
    scrollback: ScrollbackCache,
    pub(crate) geometry: FrameGeometry,
    pub(crate) last_permission_click: Option<(Instant, usize)>,
    pub(crate) permission_press: Option<usize>,
    pub(crate) suppressed_permission_repeats: HashSet<KeyCode>,
    pub(crate) toast: Option<Toast>,
    notifications: VecDeque<(String, ToastKind)>,
    pending_esc: Option<PendingEsc>,
    replace_pending: bool,
    clipboard: Arc<dyn Clipboard>,
    copy_tx: tokio::sync::mpsc::UnboundedSender<CopyResult>,
    copy_rx: tokio::sync::mpsc::UnboundedReceiver<CopyResult>,
    copy_in_flight: usize,
    pending_copy: Option<(CopyKind, String)>,
    paste_tx: tokio::sync::mpsc::UnboundedSender<clipboard::ImagePasteResult>,
    paste_rx: tokio::sync::mpsc::UnboundedReceiver<clipboard::ImagePasteResult>,
    paste_in_flight: usize,
    paste_session_id: String,
    composer_generation: u64,
    history_notice: Option<crate::ui::HistoryNotice>,
    image_store: Option<Arc<chat::SessionImageStore>>,
    text_selection: Option<TextSelectionState>,
    pub(crate) permission_text_selection: Option<permission_overlay::PermissionTextSelectionState>,
    pub(crate) pointer_dragged: bool,
    input_drag: Option<InputDrag>,
    input_click_range: Option<std::ops::Range<usize>>,
    last_text_click: Option<TextClick>,
    /// Keep every rail-initiated gesture captured, even after its intent is canceled.
    rail_press: bool,
    rail_control_arm: Option<activity_rail::RailControlArm>,
    rail_completion_open: bool,
    /// Last mouse position, used to restyle interactive controls.
    pointer_position: Option<Position>,
    /// Header already selected in scrollback on mouse-down. Release toggles
    /// that header only; a click that merely selects does not.
    header_toggle_arm: Option<InteractionTarget>,
    /// Parent row or `/subagents` asked to open this agent. The next frame consumes it.
    subagent_open_request: Option<String>,
    subagent_open_from_list: bool,
    subagent_mirrors: HashMap<String, subagent_transcript::ChildMirror>,
    /// Agents this view has already observed as resident. A `resident: false`
    /// snapshot before that is the pre-commit row, not an unload.
    subagent_seen_resident: HashSet<String>,
    subagent_reloaded_needs_disk: HashSet<String>,
    pub(crate) root_session_id: String,
    permission_root_session_id: String,
    permission_session_bindings: HashMap<String, Option<protocol::WorkspaceIdentity>>,
    permission_session_effective_modes: HashMap<String, PermissionModeBindingEntry>,
    pub(crate) subagent_view_stack: Vec<subagent_transcript::SubagentTranscriptView>,
    subagent_reader: Option<Arc<dyn tools::AgentControl>>,
    pub(crate) session_drafts: HashMap<String, VersionedDraft>,
    active_draft_generation: u64,
    subagent_cancelling: HashSet<String>,
    subagent_cancelling_turns: HashMap<String, Option<String>>,
    modal_pointer_capture: bool,
    exit_warnings: Vec<String>,
    #[cfg(test)]
    draw_count: usize,
    #[cfg(test)]
    fail_next_frame_size: bool,
    #[cfg(test)]
    waiting_for_execution_calls: Vec<String>,
}

impl TuiView {
    fn reset_slash_viewport(&mut self) {
        self.slash_viewport = SlashViewportState::default();
        self.painted_slash = None;
    }

    fn slash_entries(&self) -> Vec<SlashEntryView> {
        slash_matches_for_scope(
            self.input.buffer(),
            &self.skill_slash,
            self.active_subagent_view().is_some(),
        )
    }

    // Keyboard and mouse actions must refer to the selection on the last
    // successful frame. The backend can resize before Resize is dispatched.
    fn painted_slash_selection(&self, entries: &[SlashEntryView]) -> Option<&SlashSnapshot> {
        let painted = self.painted_slash.as_ref()?;
        let card = self.geometry.card_layout.as_ref()?;
        let size = self.terminal.size().ok()?;
        if painted.terminal_size != (size.width, size.height)
            || painted.terminal_size != (self.width, self.height)
            || painted.query != self.input.buffer()
            || painted.subagent != self.active_subagent_view().is_some()
            || painted.entries != entries
            || painted.layout.outer != card.outer
            || painted.layout.selected != self.input.slash_index()
        {
            return None;
        }
        // Each nonempty hit rectangle starts with the command name, including
        // the pinned name on a later page of an oversized description.
        card.row_hits
            .iter()
            .any(|(idx, rect)| *idx == painted.layout.selected && !rect.is_empty())
            .then_some(painted)
    }

    fn slash_offsets(&self, entries: &[SlashEntryView]) -> SlashViewport {
        if self.slash_viewport.matches(
            self.input.buffer(),
            self.active_subagent_view().is_some(),
            entries,
        ) {
            self.slash_viewport.offsets
        } else {
            SlashViewport::default()
        }
    }

    pub fn enter() -> io::Result<Self> {
        let keyboard_plan = keyboard_modes::resolve_keyboard_enhancement();
        enable_raw_mode()?;
        let mut out = stdout();
        if let Err(err) = execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableFocusChange,
            EnableBracketedPaste
        ) {
            restore_terminal();
            return Err(err);
        }
        if let Err(err) = keyboard_modes::enable_keyboard_enhancement(&mut out, keyboard_plan) {
            restore_terminal();
            return Err(err);
        }
        install_panic_hook();
        let backend = CrosstermBackend::new(out);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                restore_terminal();
                return Err(err);
            }
        };
        let size = terminal.size().unwrap_or(ratatui::layout::Size {
            width: 80,
            height: 24,
        });
        Ok(Self::new(
            TuiTerminal::Crossterm(terminal),
            true,
            size.width,
            size.height,
        ))
    }

    #[cfg(test)]
    pub fn headless_for_test(width: u16, height: u16) -> Self {
        let backend = TestBackend::new(width, height);
        let terminal = Terminal::new(backend).expect("test terminal");
        let mut view = Self::new(TuiTerminal::Test(terminal, false), false, width, height);
        view.mention_auto_drain_for_test = true;
        view
    }

    fn new(terminal: TuiTerminal, entered: bool, width: u16, height: u16) -> Self {
        let (copy_tx, copy_rx) = tokio::sync::mpsc::unbounded_channel();
        let (paste_tx, paste_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            terminal,
            entered,
            transcript: TranscriptModel::default(),
            input: InputBox::default(),
            used_tokens: None,
            context_window: None,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model: String::new(),
            model_provider: String::new(),
            model_provider_count: 0,
            thinking_level: None,
            branch_segment: None,
            branch_cache: BranchCache::new(),
            cwd: PathBuf::new(),
            config_path: None,
            skill_user_dir: None,
            cwd_disp: String::new(),
            bypass: false,
            accept_edits: false,
            auto_approve: false,
            steer: true,
            theme: ThemePreference::Oscura,
            run_edit: RunEditCards::Expanded,
            queued: Vec::new(),
            queue_interrupt: None,
            editing_queue: None,
            suspended_queue_edit: None,
            permission: None,
            permission_frame_drawn: false,
            approval_layout: None,
            approval_navigation: Default::default(),
            child_reading: HashMap::new(),
            question: None,
            last_question_shortcut: None,
            subagents: Vec::new(),
            changes: empty_turn_diff(),
            bound_changes_session: String::new(),
            bound_changes_parent_name: None,
            active_parent_turn_id: None,
            changes_generation: 0,
            running: Vec::new(),
            child_tasks: HashSet::new(),
            rail_task_snapshot: None,
            rail_task_group: Default::default(),
            rail_subagent_group: Default::default(),
            rail_running_cells: Vec::new(),
            rail_has_elapsed_rows: false,
            last_rail_elapsed_sec: None,
            rail_frame_valid: false,
            rail_task_demand: false,
            rail_task_refresh_requested: false,
            rail_task_all_requested: false,
            rail_budget_height: 0,
            rail_layout_suppressed: false,
            overlays: OverlayHost::default(),
            skill_slash: Vec::new(),
            slash_viewport: SlashViewportState::default(),
            painted_slash: None,
            mention_engine: MentionSearchEngine::new(),
            mention_query_id: 0,
            mention_walk_scope: None,
            mention_active_query: None,
            mention_walk_generation: 0,
            mention_hits: Vec::new(),
            mention_searching: false,
            mention_selected_path: None,
            recent_session_files: HashSet::new(),
            #[cfg(test)]
            mention_auto_drain_for_test: false,
            #[cfg(test)]
            mention_stub_dir: None,
            follow: true,
            scroll: 0,
            focus: Focus::Input,
            selection: None,
            activity_state: ActivityState::default(),
            activity_units: Vec::new(),
            session_epoch: 0,
            anchor: None,
            seen_revision: 0,
            new_output: false,
            width,
            height,
            page: height.saturating_sub(5),
            last_total: 0,
            dirty: true,
            animation_tick: 0,
            last_animation_frame: Instant::now(),
            agent_animation_epoch: Instant::now(),
            agent_frame: 0,
            visible_running_agent: false,
            turn_status: TurnStatus::default(),
            todos: Vec::new(),
            todo_scroll: 0,
            todo_scroll_manual: false,
            todo_generation: 0,
            todo_hidden: false,
            todo_expanded_for_reply: None,
            rail_todo_summary: false,
            frame_stack_cols: None,
            scrollback: ScrollbackCache::new(),
            geometry: FrameGeometry::new(width, height),
            last_permission_click: None,
            permission_press: None,
            suppressed_permission_repeats: HashSet::new(),
            toast: None,
            notifications: VecDeque::new(),
            pending_esc: None,
            replace_pending: false,
            clipboard: Arc::new(SystemClipboard::new()),
            copy_tx,
            copy_rx,
            copy_in_flight: 0,
            pending_copy: None,
            paste_tx,
            paste_rx,
            paste_in_flight: 0,
            paste_session_id: String::new(),
            composer_generation: 0,
            history_notice: None,
            image_store: None,
            text_selection: None,
            permission_text_selection: None,
            pointer_dragged: false,
            input_drag: None,
            input_click_range: None,
            last_text_click: None,
            rail_press: false,
            rail_control_arm: None,
            rail_completion_open: false,
            pointer_position: None,
            header_toggle_arm: None,
            subagent_open_request: None,
            subagent_open_from_list: false,
            subagent_mirrors: HashMap::new(),
            subagent_seen_resident: HashSet::new(),
            subagent_reloaded_needs_disk: HashSet::new(),
            root_session_id: String::new(),
            permission_root_session_id: String::new(),
            permission_session_bindings: HashMap::new(),
            permission_session_effective_modes: HashMap::new(),
            prompt_history_directory: None,
            subagent_view_stack: Vec::new(),
            subagent_reader: None,
            session_drafts: HashMap::new(),
            active_draft_generation: 0,
            subagent_cancelling: HashSet::new(),
            subagent_cancelling_turns: HashMap::new(),
            modal_pointer_capture: false,
            exit_warnings: Vec::new(),
            #[cfg(test)]
            draw_count: 0,
            #[cfg(test)]
            fail_next_frame_size: false,
            #[cfg(test)]
            waiting_for_execution_calls: Vec::new(),
        }
    }

    #[cfg(test)]
    fn set_clipboard(&mut self, clipboard: Arc<dyn Clipboard>) {
        self.clipboard = clipboard;
    }

    pub(crate) fn install_session_image_store(
        &mut self,
        session_id: &str,
        store: Option<Arc<chat::SessionImageStore>>,
    ) {
        if !session_id.is_empty() {
            self.root_session_id = session_id.to_string();
        }
        if session_id != self.paste_session_id {
            self.paste_session_id = session_id.to_string();
            self.note_composer_replaced();
        }
        self.image_store = store;
    }

    fn note_composer_replaced(&mut self) {
        self.input_drag = None;
        self.input_click_range = None;
        self.last_text_click = None;
        self.geometry.input_stops.clear();
        self.composer_generation = self.composer_generation.wrapping_add(1);
    }

    fn begin_clipboard_image_paste(&mut self) {
        self.cancel_esc_arm();
        self.dismiss_slash();
        self.input.dismiss_mention();
        let store = match self.image_store.as_ref() {
            Some(store) => Arc::clone(store),
            None => {
                self.toast(
                    "image storage unavailable",
                    Duration::from_secs(2),
                    ToastKind::Danger,
                );
                return;
            }
        };
        let session_id = self.paste_session_id.clone();
        let generation = self.composer_generation;
        self.paste_in_flight = self.paste_in_flight.saturating_add(1);
        clipboard::spawn_image_paste(
            Arc::clone(&self.clipboard),
            store,
            session_id,
            generation,
            self.paste_tx.clone(),
        );
    }

    pub fn draw(&mut self) -> io::Result<()> {
        self.draw_at(Instant::now())
    }

    pub(crate) fn clear_todos(&mut self) {
        self.todos.clear();
        self.todo_scroll = 0;
        self.todo_scroll_manual = false;
        self.todo_generation = 0;
        self.todo_expanded_for_reply = None;
        self.dirty = true;
    }

    fn completed_reply_id(&self) -> Option<EntryId> {
        match self.transcript.entries() {
            [.., TranscriptEntry::Assistant { id, .. }, TranscriptEntry::Worked { .. }] => {
                Some(*id)
            }
            _ => None,
        }
    }

    fn toggle_todos(&mut self) {
        let reply = self.completed_reply_id();
        let auto_compact = self.geometry.rail_area.is_empty()
            && self.geometry.todo_list_area.height == 1
            && reply.is_some()
            && self.todo_expanded_for_reply != reply;
        if self.todo_hidden || auto_compact {
            // The previous hint must not consume the last row needed to
            // expand. Keep its original deadline if the list still won't fit.
            let hint = self.take_todo_expansion_hint();
            if !self.todos.is_empty()
                && self.geometry.rail_area.is_empty()
                && !self.stacked_todos_can_expand()
            {
                if let Some(hint) = hint {
                    self.toast = Some(hint);
                } else if self.toast.is_none() {
                    self.post_notice(
                        "Resize to expand todos",
                        Duration::from_secs(2),
                        ToastKind::Info,
                        notifications::NoticeSource::TodoExpansion,
                    );
                }
                return;
            }
            self.todo_hidden = false;
            self.todo_expanded_for_reply = reply;
        } else {
            self.todo_hidden = true;
            self.todo_expanded_for_reply = None;
        }
    }

    fn todo_list_row_budget(&self) -> u16 {
        if self.todo_hidden {
            if self.todos.is_empty() {
                0
            } else {
                1
            }
        } else {
            todo_list_rows(self.todos.as_slice())
        }
    }

    fn scroll_queue_at(&mut self, column: u16, row: u16, dir: i32) -> bool {
        if self.modal_card_open() {
            return false;
        }
        let pos = Position::new(column, row);
        if self.geometry.queue_list_area.height == 0 || !self.geometry.queue_list_area.contains(pos)
        {
            return false;
        }
        let next = queue_overlay::clamp_queue_scroll(
            self.queued.len(),
            self.overlays.queue_visible,
            self.overlays
                .queue_scroll
                .saturating_add_signed(dir as isize),
        );
        if next != self.overlays.queue_scroll {
            self.overlays.queue_scroll = next;
            self.dirty = true;
        }
        true
    }

    fn scroll_todos_at(&mut self, column: u16, row: u16, dir: i32) -> bool {
        if self.modal_card_open() {
            return false;
        }
        let pos = Position::new(column, row);
        if self.geometry.todo_list_area.height == 0 || !self.geometry.todo_list_area.contains(pos) {
            return false;
        }
        if self.todo_hidden || self.rail_todo_summary {
            return true;
        }
        self.todo_scroll_manual = true;
        let next = clamp_todo_scroll_in(
            self.todos.len(),
            visible_todo_count(self.geometry.todo_list_area.height),
            self.todo_scroll.saturating_add_signed(dir as isize),
        );
        if next != self.todo_scroll {
            self.todo_scroll = next;
            self.dirty = true;
        }
        true
    }

    pub(crate) fn draw_if_dirty(&mut self) {
        if self.dirty {
            let _ = self.draw();
        }
    }

    pub(crate) fn content_cols(&self) -> usize {
        let pad = outer_hpad(self.width);
        self.width.saturating_sub(pad.saturating_mul(2)).max(1) as usize
    }

    fn tool_animation_active(&self) -> bool {
        if self.permission.is_some()
            || self.overlays.session_confirm.is_some()
            || self.overlays.rewind.is_some()
            || self.overlays.resume.is_some()
            || self.overlays.prompt_history.is_some()
            || self.mcps_or_skills_open()
            || self.overlays.copy.is_some()
            || self.overlays.detail_list.is_some()
            || self.overlays.subagents.is_some()
            || self.overlays.agents.is_some()
            || self.overlays.model.is_some()
            || self.overlays.effort.is_some()
            || self.overlays.permissions.is_some()
            || self.overlays.fork.is_some()
            || self.overlays.rename.is_some()
            || self.overlays.tasks.is_some()
            || self.overlays.changes.is_some()
            || self.overlays.queue_painted()
        {
            return false;
        }
        let page = self.page.max(1) as usize;
        if let Some(view) = self.subagent_view_stack.last() {
            return view.tool_animation_active(page);
        }
        let visible_start = if self.follow {
            self.scrollback.follow_offset(page)
        } else {
            self.scroll
        };
        self.scrollback.running_tool_in_view(visible_start, page)
            || self.scrollback.live_thought_in_view(visible_start, page)
    }

    #[cfg(test)]
    pub(crate) fn test_backend(&self) -> &TestBackend {
        match &self.terminal {
            TuiTerminal::Test(t, _) => t.backend(),
            TuiTerminal::Crossterm(_) => panic!("expected TestBackend"),
        }
    }

    #[cfg(test)]
    fn test_backend_mut(&mut self) -> &mut TestBackend {
        match &mut self.terminal {
            TuiTerminal::Test(t, _) => t.backend_mut(),
            TuiTerminal::Crossterm(_) => panic!("expected TestBackend"),
        }
    }
}

fn empty_turn_diff() -> tools::TurnDiffSnapshot {
    tools::TurnDiffSnapshot {
        parent_session_id: String::new(),
        turn_id: None,
        revision: 0,
        availability: tools::ChangesAvailability::Ready,
        files: Vec::new(),
    }
}

fn newest_queued_index(previous: &[String], queued: &[QueuedPromptView]) -> usize {
    queued
        .iter()
        .enumerate()
        .rev()
        .find(|(_, row)| !previous.iter().any(|id| id == &row.prompt_id))
        .map(|(index, _)| index)
        .unwrap_or(queued.len().saturating_sub(1))
}

impl Drop for TuiView {
    fn drop(&mut self) {
        if self.entered {
            self.entered = false;
            restore_terminal();
        }
        for warning in self.exit_warnings.drain(..) {
            eprintln!("{warning}");
        }
    }
}

fn restore_terminal() {
    keyboard_modes::restore_keyboard_enhancement(&mut stdout());
    let _ = disable_raw_mode();
    let _ = execute!(
        stdout(),
        DisableBracketedPaste,
        DisableFocusChange,
        DisableMouseCapture,
        LeaveAlternateScreen
    );
}

fn install_panic_hook() {
    let prev = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev(info);
    }));
}

#[cfg(test)]
mod tests;
