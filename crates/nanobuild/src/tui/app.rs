use std::collections::HashSet;
use std::io::{self, stdout, Stdout};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use chrono::Local;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use protocol::ConversationItem;
use ratatui::backend::CrosstermBackend;
#[cfg(test)]
use ratatui::backend::TestBackend;
use ratatui::layout::{Alignment, Margin, Position, Rect};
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
    allocate_screen, layout_card, layout_permission_card, mention_row, outer_hpad, outer_vpad,
    paint_overlay_scrollbar, permission_title, render_card, render_permission_card,
    scrollbar_thumb, slash_row, CardLayout, LayoutMode, LayoutRequest, PermissionCardState,
    MAX_BODY_ROWS, PERMISSION_CHOICES,
};
use super::clipboard::{self, Clipboard, ClipboardError, CopyKind, CopyResult, SystemClipboard};
use super::file_mentions::{
    filter_mention_files, list_mention_files, mention_chip_parts, rank_mention_files,
    MentionChipPart, MentionHit,
};
use super::input_box::{image_paths_from_paste, input_cursor_stops, input_grapheme_width};
use super::modal_list::toggle_fold;
use super::overlays::{
    copy as copy_overlay, delete as delete_overlay, help as help_overlay, mcps as mcps_overlay,
    model as model_overlay, overlay_blocks_modified_char, permission as permission_overlay,
    queue as queue_overlay, rename as rename_overlay, resume as resume_overlay,
    rewind as rewind_overlay, settings as settings_overlay, skills as skills_overlay,
    status as status_overlay, OverlayCtx, OverlayHost, OverlayLayout, QueueState, RewindState,
    QUEUE_FOOTER_COMPACT, QUEUE_FOOTER_HINT,
};
use super::scrollback::ScrollbackCache;
use super::text_selection::{TextPoint, TextSelection};
use super::todo_list::{clamp_todo_scroll, render_todo_list, todo_list_rows};
use super::turn_status::TurnStatus;
use super::{
    fmt_tokens, render_footer, render_header, shorten_cwd, slash_argument_ghost, slash_ghost,
    slash_matches_with, token_usage_style, tool_label, AnchorPoint, EntryId, Focus,
    HeaderPresentation, InputBox, LineStyle, PaintedLine, ScrollAnchor, SessionView,
    SkillSlashEntry, SpanRole, SpanStyle, SystemKind, TerminalColor, ToastKind, ToolFrame,
    ToolLineBg, ToolStatus, TranscriptEntry, TranscriptModel, WordStyle, ACCENT_BLEND_BG,
    ACCENT_ERROR, ACCENT_SUCCESS, BACKGROUND, BG_RESET, BRANCH, DIFF_DELETE, DIFF_DELETE_BG,
    DIFF_HUNK, DIFF_INSERT, DIFF_INSERT_BG, DIFF_META, DIM, FAILED, FG, FRAME, INPUT_BORDER,
    INPUT_FOCUS, MUTED, OK, RUNNING, SELECT_BG, TOOL_NUMBER, TOOL_OUTPUT, TOOL_PATH, USER_BG,
    WRITING,
};
use super::{queue_palette, todo_palette};
#[cfg(test)]
use super::{turn_status::ActivityKind, turn_status::STATUS_ANIMATION_INTERVAL, RETRYING};
use crate::config::{FollowUpBehavior, RunEditCards, ThemePreference};
use crate::extensions_ui::truncate_ellipsis;
use crate::ui::{
    ComposerDraft, InputEvent, OverlayAck, OverlayCommand, OverlayKind, OverlayOpen,
    OverlayRefresh, PromptQueueView, QueueEditThen, Submission, UiOperation,
};
use shell::{QueuedPromptView, SessionEvent};

const TOOL_ANIMATION_INTERVAL: Duration = Duration::from_millis(80);
const TOOL_ANIMATION_STEPS: u64 = 12;
const NEW_MESSAGES_CUE: &str = "↓ New messages";
const JUMP_TO_BOTTOM_CUE: &str = "↓ Jump to bottom";
const ESC_DOUBLE_PRESS_TTL: Duration = Duration::from_millis(800);
const ESC_CLEAR_HINT: &str = "press again to clear";
const ESC_REWIND_HINT: &str = "press again to rewind";

enum TuiTerminal {
    Crossterm(Terminal<CrosstermBackend<Stdout>>),
    #[cfg(test)]
    Test(Terminal<TestBackend>),
}

#[derive(Debug)]
pub(crate) struct InputLayout {
    pub(crate) lines: Vec<Line<'static>>,
    cursor_row: u16,
    cursor_col: u16,
}

pub(crate) struct Toast {
    text: String,
    until: Instant,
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

pub struct QueueEditSession {
    pub prompt_id: String,
    #[allow(dead_code)]
    pub original: String,
    pub stash: Option<ComposerDraft>,
}

struct PendingEsc {
    arm: EscArm,
    until: Instant,
}

#[derive(Clone, Copy, Debug)]
struct TextSelectionState {
    selection: TextSelection,
    dragging: bool,
    generation: u64,
}

impl TuiTerminal {
    fn size(&self) -> io::Result<ratatui::layout::Size> {
        match self {
            Self::Crossterm(t) => t.size(),
            #[cfg(test)]
            Self::Test(t) => t.size(),
        }
    }

    fn resize(&mut self, area: Rect) -> io::Result<()> {
        match self {
            Self::Crossterm(t) => t.resize(area),
            #[cfg(test)]
            Self::Test(t) => t.resize(area),
        }
    }

    fn draw<F>(&mut self, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut Frame<'_>),
    {
        match self {
            Self::Crossterm(t) => {
                t.draw(f)?;
                Ok(())
            }
            #[cfg(test)]
            Self::Test(t) => {
                t.draw(f)?;
                Ok(())
            }
        }
    }
}

pub struct TuiView {
    terminal: TuiTerminal,
    entered: bool,
    transcript: TranscriptModel,
    pub(crate) input: InputBox,
    pub(crate) used_tokens: Option<u64>,
    context_window: u64,
    auto_compact_threshold_percent: u8,
    model: String,
    branch: Option<String>,
    cwd: PathBuf,
    cwd_disp: String,
    bypass: bool,
    accept_edits: bool,
    steer: bool,
    theme: ThemePreference,
    run_edit: RunEditCards,
    queued: Vec<QueuedPromptView>,
    pub(crate) editing_queue: Option<QueueEditSession>,
    pub(crate) permission: Option<PermissionCardState>,
    pub(crate) overlays: OverlayHost,
    skill_slash: Vec<SkillSlashEntry>,
    mention_list: Option<Vec<String>>,
    mention_truncation_toasted: bool,
    #[cfg(test)]
    mention_list_stub: Option<(Vec<String>, bool)>,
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
    pub(crate) turn_status: TurnStatus,
    pub(crate) todos: Vec<tools::TodoItem>,
    todo_scroll: usize,
    todo_generation: u64,
    todo_hidden: bool,
    scrollback: ScrollbackCache,
    header_hits: Vec<(InteractionTarget, Rect)>,
    body_hits: Vec<(InteractionTarget, Rect)>,
    transcript_area: Rect,
    input_area: Rect,
    queue_list_area: Rect,
    todo_list_area: Rect,
    row_hits: Vec<(usize, Rect)>,
    confirmation_area: Rect,
    cue_area: Rect,
    pub(crate) card_layout: Option<CardLayout>,
    modal_row_hits: Vec<(usize, Rect, Option<String>)>,
    pub(crate) last_permission_click: Option<(Instant, usize)>,
    pub(crate) permission_press: Option<usize>,
    pub(crate) toast: Option<Toast>,
    pending_esc: Option<PendingEsc>,
    replace_pending: bool,
    clipboard: Arc<dyn Clipboard>,
    copy_tx: tokio::sync::mpsc::UnboundedSender<CopyResult>,
    copy_rx: tokio::sync::mpsc::UnboundedReceiver<CopyResult>,
    copy_in_flight: usize,
    paste_tx: tokio::sync::mpsc::UnboundedSender<clipboard::ImagePasteResult>,
    paste_rx: tokio::sync::mpsc::UnboundedReceiver<clipboard::ImagePasteResult>,
    paste_in_flight: usize,
    paste_session_id: String,
    composer_generation: u64,
    image_store: Option<Arc<chat::SessionImageStore>>,
    text_selection: Option<TextSelectionState>,
    pub(crate) permission_text_selection: Option<permission_overlay::PermissionTextSelectionState>,
    pointer_dragged: bool,
    /// Header already selected in scrollback on mouse-down. Release toggles
    /// that header only; a click that merely selects does not.
    header_toggle_arm: Option<InteractionTarget>,
    modal_pointer_capture: bool,
    #[cfg(test)]
    draw_count: usize,
}

impl TuiView {
    pub fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut out = stdout();
        if let Err(err) = execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            let _ = disable_raw_mode();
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
        Self::new(TuiTerminal::Test(terminal), false, width, height)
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
            context_window: 0,
            auto_compact_threshold_percent: DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
            model: String::new(),
            branch: None,
            cwd: PathBuf::new(),
            cwd_disp: String::new(),
            bypass: false,
            accept_edits: false,
            steer: false,
            theme: ThemePreference::Oscura,
            run_edit: RunEditCards::Expanded,
            queued: Vec::new(),
            editing_queue: None,
            permission: None,
            overlays: OverlayHost::default(),
            skill_slash: Vec::new(),
            mention_list: None,
            mention_truncation_toasted: false,
            #[cfg(test)]
            mention_list_stub: None,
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
            turn_status: TurnStatus::default(),
            todos: Vec::new(),
            todo_scroll: 0,
            todo_generation: 0,
            todo_hidden: false,
            scrollback: ScrollbackCache::new(),
            header_hits: Vec::new(),
            body_hits: Vec::new(),
            transcript_area: Rect::new(0, 1, width.max(1), height.saturating_sub(5).max(1)),
            input_area: Rect::default(),
            queue_list_area: Rect::default(),
            todo_list_area: Rect::default(),
            row_hits: Vec::new(),
            confirmation_area: Rect::default(),
            cue_area: Rect::default(),
            card_layout: None,
            modal_row_hits: Vec::new(),
            last_permission_click: None,
            permission_press: None,
            toast: None,
            pending_esc: None,
            replace_pending: false,
            clipboard: Arc::new(SystemClipboard::new()),
            copy_tx,
            copy_rx,
            copy_in_flight: 0,
            paste_tx,
            paste_rx,
            paste_in_flight: 0,
            paste_session_id: String::new(),
            composer_generation: 0,
            image_store: None,
            text_selection: None,
            permission_text_selection: None,
            pointer_dragged: false,
            header_toggle_arm: None,
            modal_pointer_capture: false,
            #[cfg(test)]
            draw_count: 0,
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
        if session_id != self.paste_session_id {
            self.paste_session_id = session_id.to_string();
            self.note_composer_replaced();
        }
        self.image_store = store;
    }

    fn note_composer_replaced(&mut self) {
        self.composer_generation = self.composer_generation.wrapping_add(1);
    }

    fn begin_clipboard_image_paste(&mut self) {
        self.cancel_esc_arm();
        self.input.dismiss_slash();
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

    pub fn handle_crossterm(&mut self, event: Event) -> Option<InputEvent> {
        if matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release) {
            return None;
        }
        if matches!(
            event,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                ..
            })
        ) && self.permission.is_none()
        {
            return None;
        }
        self.dirty = true;
        match event {
            Event::Key(key) if permission_overlay::copy_selection_if_requested(self, &key) => None,
            Event::Key(key) if ctrl_char(&key, 'f') && self.permission.is_some() => {
                if let Some(state) = self.permission.as_mut() {
                    state.expanded = !state.expanded;
                    state.body_scroll = 0;
                    self.permission_text_selection = None;
                }
                None
            }
            Event::Key(key) if ctrl_char(&key, 'c') => {
                let editing = self.editing_queue.take();
                let editing_prompt_id = editing.as_ref().map(|session| session.prompt_id.clone());
                let edit_stash = editing.and_then(|session| session.stash);
                let queue_edit_aborted = editing_prompt_id.is_some();
                self.cancel_esc_arm();
                self.close_modal();
                self.overlays.copy = None;
                self.overlays.status = None;
                self.overlays.model = None;
                self.overlays.rename = None;
                self.overlays.unfocus_queue();
                Some(InputEvent::CtrlC {
                    queue_edit_aborted,
                    editing_prompt_id,
                    edit_stash,
                })
            }
            Event::Key(key) if ctrl_char(&key, 'd') && self.input.is_empty() => {
                if self.modal_overlay_open() {
                    return None;
                }
                self.cancel_esc_arm();
                Some(InputEvent::Eof)
            }
            Event::Key(key) if ctrl_char(&key, 'r') => {
                if self.permission.is_some()
                    || self.overlays.delete.is_some()
                    || self.overlays.rewind.is_some()
                {
                    return None;
                }
                self.cancel_esc_arm();
                Some(InputEvent::Line("/resume".into()))
            }
            Event::Key(key) if ctrl_char(&key, 't') => {
                self.cancel_esc_arm();
                self.todo_hidden = !self.todo_hidden;
                None
            }
            Event::Key(key) if ctrl_char(&key, '.') => {
                if self.permission.is_some()
                    || self.overlays.delete.is_some()
                    || self.overlays.rewind.is_some()
                {
                    return None;
                }
                self.cancel_esc_arm();
                Some(InputEvent::Line("/help".into()))
            }
            Event::Key(key)
                if matches!(key.code, KeyCode::Char('?'))
                    && key.modifiers.is_empty()
                    && self.input.is_empty()
                    && !self.modal_overlay_open() =>
            {
                self.cancel_esc_arm();
                Some(InputEvent::Line("/help".into()))
            }
            Event::Resize(w, h) => {
                self.width = w;
                self.height = h;
                self.text_selection = None;
                self.permission_text_selection = None;
                let _ = self.terminal.resize(Rect::new(0, 0, w, h));
                None
            }
            Event::Paste(text)
                if self.overlays.resume.is_some()
                    || self.overlays.help.is_some()
                    || self.overlays.settings.is_some()
                    || self.overlays.skills.is_some()
                    || self.overlays.mcps.is_some() =>
            {
                let page_step = self.overlay_page_step();
                let ctx = OverlayCtx {
                    width: self.width,
                    height: self.height,
                    page_step,
                    queued: &self.queued,
                    cwd: &self.cwd,
                };
                self.overlays.push_query_chars(text.chars(), ctx);
                None
            }
            Event::Paste(text) if self.overlays.rename.is_some() => {
                self.cancel_esc_arm();
                if let Some(overlay) = self.overlays.rename.as_mut() {
                    overlay.insert_str(&text);
                }
                None
            }
            Event::Paste(_)
                if self.permission.is_some()
                    || self.overlays.delete.is_some()
                    || self.overlays.rewind.is_some()
                    || self.overlays.resume.is_some()
                    || self.overlays.copy.is_some()
                    || self.overlays.status.is_some()
                    || self.overlays.model.is_some()
                    || self.overlays.queue_focused() =>
            {
                None
            }
            Event::Paste(text) => {
                self.cancel_esc_arm();
                self.focus = Focus::Input;
                let home = dirs::home_dir();
                if let Some(paths) = image_paths_from_paste(&text, &self.cwd, home.as_deref()) {
                    for path in &paths {
                        let label = match path.file_name() {
                            Some(name) => name.to_string_lossy().into_owned(),
                            None => "image".to_string(),
                        };
                        let _ = self.input.insert_image(
                            &label,
                            protocol::ImageRef::path(path.display().to_string()),
                        );
                    }
                    self.input.dismiss_slash();
                    self.input.dismiss_mention();
                } else {
                    self.input.insert_str(&text);
                }
                self.sync_mention_list();
                self.sync_queue_card_slot();
                None
            }
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Key(key) => {
                let out = self.dispatch_key(key);
                self.sync_mention_list();
                self.sync_queue_card_slot();
                out
            }
            _ => None,
        }
    }

    fn slash_card_open(&self) -> bool {
        self.permission.is_none()
            && self.overlays.delete.is_none()
            && self.overlays.resume.is_none()
            && self.overlays.rewind.is_none()
            && self.overlays.help.is_none()
            && self.overlays.settings.is_none()
            && self.overlays.mcps.is_none()
            && self.overlays.skills.is_none()
            && self.overlays.copy.is_none()
            && self.overlays.status.is_none()
            && self.overlays.model.is_none()
            && self.overlays.rename.is_none()
            && !self.overlays.queue_focused()
            && self.input.overlay_open()
    }

    fn mention_card_open(&self) -> bool {
        !self.modal_overlay_open() && !self.slash_card_open() && self.input.mention_open()
    }

    fn list_files_for_mention(&self) -> (Vec<String>, bool) {
        #[cfg(test)]
        if let Some(stub) = &self.mention_list_stub {
            return stub.clone();
        }
        if self.cwd.as_os_str().is_empty() {
            return (Vec::new(), false);
        }
        list_mention_files(&self.cwd)
    }

    fn sync_mention_list(&mut self) {
        if !self.mention_card_open() {
            self.mention_list = None;
            self.mention_truncation_toasted = false;
            return;
        }
        if self.mention_list.is_some() {
            return;
        }
        self.input.reset_mention_index();
        let (files, truncated) = self.list_files_for_mention();
        if truncated && !self.mention_truncation_toasted {
            self.toast(
                "file list truncated",
                Duration::from_secs(2),
                ToastKind::Info,
            );
            self.mention_truncation_toasted = true;
        }
        self.mention_list = Some(files);
    }

    fn mention_needle(&self) -> &str {
        self.input
            .mention_token()
            .map(|(start, end)| &self.input.buffer()[start..end])
            .unwrap_or("")
    }

    fn filtered_mentions(&self) -> Vec<&str> {
        filter_mention_files(
            self.mention_list.as_deref().unwrap_or(&[]),
            self.mention_needle(),
        )
    }

    fn ranked_mentions(&self) -> Vec<MentionHit<'_>> {
        rank_mention_files(
            self.mention_list.as_deref().unwrap_or(&[]),
            self.mention_needle(),
        )
    }

    fn complete_selected_mention(&mut self) {
        self.sync_mention_list();
        let hits: Vec<String> = self
            .filtered_mentions()
            .into_iter()
            .map(str::to_string)
            .collect();
        if hits.is_empty() {
            return;
        }
        let idx = self.input.mention_index(hits.len());
        if let Some(path) = hits.get(idx) {
            self.input.complete_mention(path);
        }
        self.sync_mention_list();
    }

    fn move_mention_selection(&mut self, delta: i32) {
        self.sync_mention_list();
        let n = self.filtered_mentions().len();
        self.input.move_mention(delta, n);
    }

    #[cfg(test)]
    fn stub_mention_listing(&mut self, files: Vec<String>, truncated: bool) {
        self.mention_list_stub = Some((files, truncated));
    }

    fn modal_overlay_open(&self) -> bool {
        self.permission.is_some()
            || self.overlays.delete.is_some()
            || self.overlays.rewind.is_some()
            || self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.copy.is_some()
            || self.overlays.status.is_some()
            || self.overlays.model.is_some()
            || self.overlays.rename.is_some()
            || self.overlays.queue_focused()
    }

    fn card_slot_occupied(&self) -> bool {
        self.permission.is_some()
            || self.overlays.delete.is_some()
            || self.overlays.rewind.is_some()
            || self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.copy.is_some()
            || self.overlays.status.is_some()
            || self.overlays.model.is_some()
            || self.overlays.rename.is_some()
            || self.slash_card_open()
            || self.mention_card_open()
    }

    fn dropdown_needs_queue_slot(&self) -> bool {
        if !self.overlays.queue_painted() || self.overlays.queue_focused() {
            return false;
        }
        if self.permission.is_some()
            || self.overlays.delete.is_some()
            || self.overlays.rewind.is_some()
            || self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.copy.is_some()
            || self.overlays.status.is_some()
            || self.overlays.model.is_some()
            || self.overlays.rename.is_some()
        {
            return false;
        }
        self.input.overlay_open() || self.input.mention_open()
    }

    fn sync_queue_card_slot(&mut self) {
        if self.dropdown_needs_queue_slot() {
            self.overlays.yield_queue();
            return;
        }
        self.restore_queue_if_pending();
    }

    fn auto_show_unfocused_queue(&mut self) {
        let n = self.queued.len();
        if n == 0 {
            return;
        }
        self.overlays.queue = Some(QueueState {
            selected: n - 1,
            focused: false,
        });
        self.overlays.queue_yielded = false;
        self.overlays.queue_prev_len = n;
    }

    fn restore_queue_if_pending(&mut self) {
        if self.queued.is_empty() || self.card_slot_occupied() {
            return;
        }
        if self.overlays.queue.is_some() {
            self.overlays.restore_yielded_queue();
        } else if self.overlays.queue_prev_len > 0 {
            self.auto_show_unfocused_queue();
        }
    }

    fn overlay_page_step(&self) -> i32 {
        self.card_layout
            .as_ref()
            .map(|c| c.body.height as i32)
            .unwrap_or(MAX_BODY_ROWS as i32)
            .max(1)
    }

    fn footer_context_hint(&self, slash_open: bool) -> Option<&'static str> {
        if self.permission.is_some() {
            Some("y once · a session · w always · n/Esc cancel")
        } else if self.overlays.delete.is_some() {
            Some("y delete · n/Esc cancel")
        } else if matches!(self.overlays.rewind, Some(RewindState::Picker { .. })) {
            Some("↑/↓ · Enter · Esc")
        } else if matches!(self.overlays.rewind, Some(RewindState::Confirm { .. })) {
            Some("y rewind · n/Esc cancel")
        } else if self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
        {
            None
        } else if self.overlays.copy.is_some() {
            Some("↑/↓ · Enter · Esc")
        } else if self.overlays.status.is_some() {
            Some("↑/↓ · Enter copy value · Esc")
        } else if self.overlays.model.is_some() {
            Some("↑/↓ · Enter · Esc")
        } else if self.overlays.rename.is_some() {
            Some("Enter · Esc")
        } else if self.overlays.queue_focused() {
            Some(QUEUE_FOOTER_HINT)
        } else if self.mention_card_open() {
            Some("↑/↓ · Tab/Enter/→ insert · Esc")
        } else if slash_open {
            Some("↑/↓ · Tab complete · Enter submit · Esc")
        } else {
            None
        }
    }

    fn mcps_or_skills_open(&self) -> bool {
        self.overlays.mcps.is_some() || self.overlays.skills.is_some()
    }

    fn modal_is_open(&self) -> bool {
        self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.resume.is_some()
    }

    fn close_modal(&mut self) {
        self.overlays.close(OverlayKind::Help);
        self.overlays.close(OverlayKind::Settings);
        self.overlays.close(OverlayKind::Mcps);
        self.overlays.close(OverlayKind::Skills);
        self.overlays.close(OverlayKind::Resume);
        self.modal_row_hits.clear();
        self.sync_queue_card_slot();
        self.dirty = true;
    }

    fn cancel_esc_arm(&mut self) {
        if let Some(hint) = self
            .pending_esc
            .as_ref()
            .and_then(|pending| esc_arm_hint(pending.arm))
        {
            if self.toast.as_ref().is_some_and(|toast| toast.text == hint) {
                self.toast = None;
            }
        }
        self.pending_esc = None;
    }

    fn arm_esc(&mut self, arm: EscArm, now: Instant) {
        self.pending_esc = Some(PendingEsc {
            arm,
            until: now + ESC_DOUBLE_PRESS_TTL,
        });
        if let Some(hint) = esc_arm_hint(arm) {
            self.toast(hint, ESC_DOUBLE_PRESS_TTL, ToastKind::Info);
        }
    }

    fn try_handle_esc_policy(&mut self, key: &KeyEvent) -> EscPolicy {
        if key.code != KeyCode::Esc || !key.modifiers.is_empty() {
            self.cancel_esc_arm();
            return EscPolicy::NotEsc;
        }
        if self.editing_queue.is_some() && !self.overlays.queue_focused() {
            self.restore_queue_edit_stash();
            self.editing_queue = None;
            return EscPolicy::Handled(Some(InputEvent::QueueAbortEdit { drain: true }));
        }
        let now = Instant::now();
        if let Some(pending) = self.pending_esc.take() {
            if now <= pending.until {
                return EscPolicy::Handled(match pending.arm {
                    EscArm::Clear => {
                        self.input.clear();
                        self.note_composer_replaced();
                        self.toast = None;
                        None
                    }
                    EscArm::Rewind => {
                        self.toast = None;
                        Some(InputEvent::Line("/rewind".into()))
                    }
                });
            }
        }
        let has_draft = !self.input.is_empty();
        let has_user = self.transcript.has_user_entry();
        match (has_draft, self.focus, has_user) {
            (true, Focus::Input, _) => self.arm_esc(EscArm::Clear, now),
            (true, Focus::Scrollback, _) => self.focus = Focus::Input,
            (false, _, true) => self.arm_esc(EscArm::Rewind, now),
            (false, Focus::Scrollback, false) => self.focus = Focus::Input,
            (false, Focus::Input, false) => {}
        }
        EscPolicy::Handled(None)
    }

    fn is_shift_tab(key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::BackTab
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                true
            }
            KeyCode::Tab if key.modifiers == KeyModifiers::SHIFT => true,
            _ => false,
        }
    }

    fn dispatch_key(&mut self, mut key: KeyEvent) -> Option<InputEvent> {
        if self.permission.is_none() && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            let page = self
                .overlays
                .details_view_rows(self.width, self.height)
                .max(1) as i32;
            if self.scroll_modal_details(if key.code == KeyCode::PageUp {
                -page
            } else {
                page
            }) {
                return None;
            }
        }
        self.overlays.modal_list.detail_scroll = 0;
        if self.permission.is_some() {
            self.cancel_esc_arm();
            return permission_overlay::handle_key(self, key);
        }
        if self.overlays.delete.is_some() || self.overlays.rewind.is_some() {
            self.cancel_esc_arm();
            let page_step = self.overlay_page_step();
            let ctx = OverlayCtx {
                width: self.width,
                height: self.height,
                page_step,
                queued: &self.queued,
                cwd: &self.cwd,
            };
            return self.overlays.handle_key(key, ctx);
        }
        if self.modal_is_open() && (self.width < 20 || self.height < 6) {
            if key.code == KeyCode::Esc {
                self.close_modal();
            }
            return None;
        }
        if self.modal_is_open() && self.overlays.modal_list.search_active {
            match key.code {
                KeyCode::Char(ch) if !ch.is_control() && !overlay_blocks_modified_char(&key) => {
                    let page_step = self.overlay_page_step();
                    let ctx = OverlayCtx {
                        width: self.width,
                        height: self.height,
                        page_step,
                        queued: &self.queued,
                        cwd: &self.cwd,
                    };
                    self.overlays.push_query_chars(std::iter::once(ch), ctx);
                    return None;
                }
                KeyCode::Enter if self.overlays.settings.is_none() => key.code = KeyCode::Down,
                KeyCode::Left | KeyCode::Right => return None,
                _ => {}
            }
        }
        let queue_was_focused = self.overlays.queue_focused();
        if self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.copy.is_some()
            || self.overlays.status.is_some()
            || self.overlays.model.is_some()
            || self.overlays.rename.is_some()
            || queue_was_focused
        {
            self.cancel_esc_arm();
            let replace_pending = self.replace_pending;
            let page_step = if queue_was_focused {
                self.overlays.queue_page_step()
            } else {
                self.overlay_page_step()
            };
            let ctx = OverlayCtx {
                width: self.width,
                height: self.height,
                page_step,
                queued: &self.queued,
                cwd: &self.cwd,
            };
            let event = self.overlays.handle_key(key, ctx);
            if queue_was_focused
                && matches!(
                    key.code,
                    KeyCode::Up
                        | KeyCode::Down
                        | KeyCode::PageUp
                        | KeyCode::PageDown
                        | KeyCode::Char('j' | 'J' | 'k' | 'K')
                )
            {
                self.overlays.reveal_queue();
            }
            if let Some((kind, text)) = self.overlays.take_clipboard_copy() {
                self.spawn_copy(kind, text);
            }
            if let Some(InputEvent::QueueReorder { prompt_id, delta }) = &event {
                self.apply_local_queue_reorder(prompt_id, *delta);
            }
            if queue_was_focused && !self.overlays.queue_focused() {
                self.focus = Focus::Input;
            }
            return match event {
                Some(InputEvent::ResumeSession(_)) if replace_pending => {
                    self.toast(
                        "session operation in progress",
                        Duration::from_secs(2),
                        ToastKind::Danger,
                    );
                    None
                }
                Some(InputEvent::ResumeSession(_)) => {
                    self.overlays.close(OverlayKind::Resume);
                    event
                }
                Some(InputEvent::DeleteListedSession(_)) if replace_pending => {
                    self.toast(
                        "session operation in progress",
                        Duration::from_secs(2),
                        ToastKind::Danger,
                    );
                    None
                }
                Some(InputEvent::QueueBeginEdit(id)) => {
                    if self.editing_queue.as_ref().map(|s| s.prompt_id.as_str())
                        == Some(id.as_str())
                    {
                        None
                    } else if self.begin_queue_edit(id.clone()) {
                        Some(InputEvent::QueueBeginEdit(id))
                    } else if queue_was_focused {
                        if let Some(pane) = self.overlays.queue.as_mut() {
                            pane.focused = true;
                        }
                        None
                    } else {
                        None
                    }
                }
                Some(InputEvent::QueueSendNow(id)) => {
                    if self.editing_queue.as_ref().map(|s| s.prompt_id.as_str())
                        == Some(id.as_str())
                    {
                        self.finish_queue_edit(QueueEditThen::SendNow)
                    } else {
                        Some(InputEvent::QueueSendNow(id))
                    }
                }
                Some(InputEvent::QueueRemove(id)) => {
                    if self.editing_queue.as_ref().map(|s| s.prompt_id.as_str())
                        == Some(id.as_str())
                    {
                        self.restore_queue_edit_stash();
                        self.editing_queue = None;
                    }
                    Some(InputEvent::QueueRemove(id))
                }
                other => other,
            };
        }
        if self.slash_card_open() && key.code == KeyCode::Esc && key.modifiers.is_empty() {
            self.input.dismiss_slash();
            return None;
        }
        if self.mention_card_open() && key.code == KeyCode::Esc && key.modifiers.is_empty() {
            self.input.dismiss_mention();
            self.sync_mention_list();
            return None;
        }
        match self.try_handle_esc_policy(&key) {
            EscPolicy::Handled(outcome) => return outcome,
            EscPolicy::NotEsc => {}
        }
        if Self::is_shift_tab(&key) {
            if self.slash_card_open() || self.mention_card_open() {
                return None;
            }
            return Some(InputEvent::CyclePermission);
        }
        if self.slash_card_open() {
            return self.handle_slash_key(key);
        }
        if self.mention_card_open() {
            return self.handle_mention_key(key);
        }
        self.handle_key(key)
    }

    fn handle_slash_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        match key.code {
            KeyCode::PageUp => {
                self.input.move_slash(-self.overlay_page_step());
                None
            }
            KeyCode::PageDown => {
                self.input.move_slash(self.overlay_page_step());
                None
            }
            KeyCode::Up => {
                self.input.move_slash(-1);
                None
            }
            KeyCode::Down => {
                self.input.move_slash(1);
                None
            }
            KeyCode::Tab => {
                self.input.tab_complete();
                None
            }
            KeyCode::Esc => {
                self.input.dismiss_slash();
                None
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.input.insert('\n');
                None
            }
            KeyCode::Enter if self.replace_pending => {
                self.toast(
                    "session operation in progress",
                    Duration::from_secs(2),
                    ToastKind::Danger,
                );
                None
            }
            KeyCode::Enter => self.composer_submit_event(),
            _ => self.handle_key(key),
        }
    }

    fn handle_mention_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        self.sync_mention_list();
        let n = self.filtered_mentions().len();
        match key.code {
            KeyCode::PageUp => {
                self.input.move_mention(-self.overlay_page_step(), n);
                None
            }
            KeyCode::PageDown => {
                self.input.move_mention(self.overlay_page_step(), n);
                None
            }
            KeyCode::Up => {
                self.input.move_mention(-1, n);
                None
            }
            KeyCode::Down => {
                self.input.move_mention(1, n);
                None
            }
            KeyCode::Tab => {
                self.complete_selected_mention();
                None
            }
            KeyCode::Right if n > 0 => {
                self.complete_selected_mention();
                None
            }
            KeyCode::Esc => {
                self.input.dismiss_mention();
                self.sync_mention_list();
                None
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.input.insert('\n');
                None
            }
            KeyCode::Enter if self.replace_pending => {
                self.toast(
                    "session operation in progress",
                    Duration::from_secs(2),
                    ToastKind::Danger,
                );
                None
            }
            KeyCode::Enter if n > 0 => {
                self.complete_selected_mention();
                None
            }
            _ => self.handle_key(key),
        }
    }

    fn dismiss_peer_modals(&mut self, keep: OverlayKind) {
        self.overlays.dismiss_peers(keep);
        self.input.dismiss_slash();
        self.input.dismiss_mention();
        self.sync_mention_list();
    }

    fn dismiss_rewind_delete_card_peers(&mut self) {
        self.overlays.help = None;
        self.overlays.copy = None;
        self.overlays.status = None;
        self.overlays.model = None;
        self.overlays.rename = None;
        self.overlays.settings = None;
        self.overlays.yield_queue();
    }

    fn apply_local_queue_reorder(&mut self, prompt_id: &str, delta: i32) {
        let Some(selected) = self
            .queued
            .iter()
            .position(|item| item.prompt_id == prompt_id)
        else {
            return;
        };
        let target = selected as i32 + delta;
        if target < 0 || target >= self.queued.len() as i32 {
            return;
        }
        self.queued.swap(selected, target as usize);
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<InputEvent> {
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if !self.scroll_queue_at(mouse.column, mouse.row, -1)
                    && !self.scroll_todos_at(mouse.column, mouse.row, -1)
                {
                    self.handle_wheel(-1);
                }
                None
            }
            MouseEventKind::ScrollDown => {
                if !self.scroll_queue_at(mouse.column, mouse.row, 1)
                    && !self.scroll_todos_at(mouse.column, mouse.row, 1)
                {
                    self.handle_wheel(1);
                }
                None
            }
            MouseEventKind::Moved => {
                permission_overlay::handle_hover(self, mouse.column, mouse.row);
                None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.pointer_dragged = false;
                self.header_toggle_arm = None;
                self.modal_pointer_capture = false;
                self.text_selection = None;
                self.permission_text_selection = None;
                let pos = Position::new(mouse.column, mouse.row);
                if self.permission.is_some()
                    || self.overlays.delete.is_some()
                    || self.overlays.rewind.is_some()
                {
                    self.begin_text_selection(mouse.column, mouse.row);
                    return self.handle_click(mouse.column, mouse.row);
                }
                if self.modal_is_open() {
                    return self.handle_modal_click(mouse.column, mouse.row);
                }
                if self.todo_list_area.height > 0 && self.todo_list_area.contains(pos) {
                    return None;
                }
                if self.overlays.queue_focused() && self.input_area.contains(pos) {
                    self.overlays.unfocus_queue();
                    self.focus = Focus::Input;
                    self.dirty = true;
                    return None;
                }
                if self.overlays.queue_focused()
                    && !self.queue_list_area.contains(pos)
                    && !self.input_area.contains(pos)
                {
                    self.overlays.unfocus_queue();
                }
                if self.queue_list_area.contains(pos)
                    && !self.row_hits.iter().any(|(_, rect)| rect.contains(pos))
                {
                    return None;
                }
                self.begin_text_selection(mouse.column, mouse.row);
                self.handle_click(mouse.column, mouse.row)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.modal_pointer_capture
                    || (self.modal_is_open()
                        && self.permission.is_none()
                        && self.overlays.delete.is_none()
                        && self.overlays.rewind.is_none())
                {
                    return None;
                }
                self.pointer_dragged = true;
                self.header_toggle_arm = None;
                if self.permission.is_some() {
                    self.permission_press = None;
                    self.last_permission_click = None;
                }
                self.update_text_selection(mouse.column, mouse.row);
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.modal_pointer_capture {
                    self.modal_pointer_capture = false;
                    self.header_toggle_arm = None;
                    return None;
                }
                if self.modal_is_open()
                    && self.permission.is_none()
                    && self.overlays.delete.is_none()
                    && self.overlays.rewind.is_none()
                {
                    self.header_toggle_arm = None;
                    return None;
                }
                let transcript_dragged =
                    self.pointer_dragged || self.text_selection.is_some_and(|state| state.dragging);
                let permission_dragged = self
                    .permission_text_selection
                    .as_ref()
                    .is_some_and(|state| state.dragging);
                self.finish_text_selection(mouse.column, mouse.row);
                self.pointer_dragged = false;
                if transcript_dragged || permission_dragged {
                    self.header_toggle_arm = None;
                    if permission_dragged {
                        self.permission_press = None;
                        self.last_permission_click = None;
                    }
                    None
                } else {
                    let permission = permission_overlay::handle_release(
                        self,
                        Position::new(mouse.column, mouse.row),
                    );
                    if permission.is_some() {
                        self.header_toggle_arm = None;
                        permission
                    } else {
                        self.handle_header_release(mouse.column, mouse.row);
                        None
                    }
                }
            }
            _ => None,
        }
    }

    fn handle_modal_click(&mut self, col: u16, row: u16) -> Option<InputEvent> {
        self.overlays.modal_list.detail_scroll = 0;
        self.modal_pointer_capture = true;
        let pos = Position::new(col, row);
        if self
            .overlays
            .modal_chrome
            .close_button_rect
            .is_some_and(|rect| rect.contains(pos))
        {
            self.close_modal();
            return None;
        }
        if self
            .overlays
            .modal_chrome
            .search_bar_rect
            .is_some_and(|rect| rect.contains(pos))
        {
            self.overlays.modal_list.search_active = true;
            self.dirty = true;
            return None;
        }
        if self
            .overlays
            .modal_chrome
            .popup_area
            .is_some_and(|rect| rect.contains(pos))
        {
            if let Some((idx, _, group_id)) = self
                .modal_row_hits
                .iter()
                .find(|(_, rect, _)| rect.contains(pos))
                .cloned()
            {
                self.overlays.disarm_resume_delete();
                self.overlays.modal_list.search_active = false;
                let already_selected = self.overlays.modal_list.selected == idx;
                self.overlays.modal_list.selected = idx;
                self.overlays.modal_list.fresh = false;
                if already_selected {
                    if let Some(group_id) = group_id {
                        toggle_fold(&mut self.overlays.modal_list, &group_id);
                    }
                }
                self.dirty = true;
            }
            return None;
        }
        self.close_modal();
        None
    }

    fn begin_text_selection(&mut self, column: u16, row: u16) {
        if self.permission.is_some()
            && !(self.permission.as_ref().is_some_and(|s| s.edit_preview)
                && self
                    .card_layout
                    .as_ref()
                    .is_some_and(|layout| row < layout.outer.y))
        {
            permission_overlay::begin_text_selection(self, column, row);
            return;
        }
        if self.overlays.delete.is_some()
            || self.overlays.rewind.is_some()
            || self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.mcps_or_skills_open()
            || self.overlays.copy.is_some()
            || self.overlays.status.is_some()
            || self.overlays.model.is_some()
            || self.overlays.rename.is_some()
            || self.overlays.queue_focused()
            || self.slash_card_open()
        {
            return;
        }
        if self.cue_area.height > 0 && self.cue_area.contains(Position::new(column, row)) {
            return;
        }
        self.sync_scrollback();
        let Some(point) = self.text_point_at(column, row, true, None) else {
            return;
        };
        self.text_selection = Some(TextSelectionState {
            selection: TextSelection {
                anchor: point,
                head: point,
            },
            dragging: false,
            generation: self.scrollback.generation(),
        });
    }

    fn update_text_selection(&mut self, column: u16, row: u16) {
        if self.permission_text_selection.is_some() {
            permission_overlay::update_text_selection(self, column, row);
            return;
        }
        self.sync_scrollback();
        let Some(anchor) = self.text_selection.map(|state| state.selection.anchor) else {
            return;
        };
        let Some(point) = self.text_point_at(column, row, false, Some(anchor)) else {
            return;
        };
        if let Some(state) = self.text_selection.as_mut() {
            state.selection.head = point;
            state.dragging = !state.selection.is_empty();
        }
    }

    fn finish_text_selection(&mut self, column: u16, row: u16) {
        self.update_text_selection(column, row);
        if let Some(state) = self.permission_text_selection.as_ref() {
            if !state.dragging {
                self.permission_text_selection = None;
            }
            return;
        }
        let Some(state) = self.text_selection else {
            return;
        };
        if !state.dragging {
            self.text_selection = None;
            return;
        }
        let Some(text) = self.scrollback.selected_text(state.selection) else {
            self.text_selection = None;
            return;
        };
        if text.is_empty() {
            self.text_selection = None;
            return;
        }
        self.spawn_copy(CopyKind::Selection, text);
    }

    fn text_point_at(
        &self,
        column: u16,
        row: u16,
        exact: bool,
        anchor: Option<TextPoint>,
    ) -> Option<TextPoint> {
        let area = self.transcript_area;
        if area.width == 0 || area.height == 0 {
            return None;
        }
        if exact && !area.contains(Position::new(column, row)) {
            return None;
        }
        let row = row.clamp(area.y, area.bottom().saturating_sub(1));
        let column = column.clamp(area.x, area.right().saturating_sub(1));
        let offset = self
            .scroll
            .saturating_add(row.saturating_sub(area.y) as usize);
        let column = column.saturating_sub(area.x) as usize;
        if exact {
            self.scrollback.text_point(offset, column, true)
        } else {
            self.scrollback.nearest_text_point(offset, column, anchor?)
        }
    }

    fn scroll_modal_details(&mut self, delta: i32) -> bool {
        let page_step = self.overlay_page_step();
        let ctx = OverlayCtx {
            width: self.width,
            height: self.height,
            page_step,
            queued: &self.queued,
            cwd: &self.cwd,
        };
        self.overlays.scroll_details(delta, ctx)
    }

    fn handle_wheel(&mut self, dir: i32) {
        if self.modal_is_open() && (self.width < 20 || self.height < 6) {
            return;
        }
        if self.permission.as_ref().is_some_and(|s| s.edit_preview) {
            self.scroll_by(dir.saturating_mul(3));
            return;
        }
        if self.permission.is_some() {
            permission_overlay::scroll(self, dir.saturating_mul(3));
            return;
        }
        if let Some(state) = self.overlays.rewind.as_mut() {
            rewind_overlay::move_selection(state, dir);
            return;
        }
        if let Some(state) = self.overlays.delete.as_mut() {
            delete_overlay::move_selection(state, dir);
            return;
        }
        if self.slash_card_open() {
            self.input.move_slash(dir);
            return;
        }
        if self.mention_card_open() {
            self.move_mention_selection(dir);
            return;
        }
        if self.scroll_modal_details(dir.saturating_mul(3)) {
            return;
        }
        self.overlays.modal_list.detail_scroll = 0;
        if self.overlays.resume.is_some()
            || self.overlays.help.is_some()
            || self.overlays.settings.is_some()
            || self.overlays.mcps.is_some()
            || self.overlays.skills.is_some()
            || self.overlays.copy.is_some()
            || self.overlays.status.is_some()
            || self.overlays.model.is_some()
            || self.overlays.rename.is_some()
            || self.overlays.queue_focused()
        {
            let page_step = if self.overlays.queue_focused() {
                self.overlays.queue_page_step()
            } else {
                self.overlay_page_step()
            };
            let ctx = OverlayCtx {
                width: self.width,
                height: self.height,
                page_step,
                queued: &self.queued,
                cwd: &self.cwd,
            };
            self.overlays.move_selection(dir, ctx);
            if self.overlays.queue_focused() {
                self.overlays.reveal_queue();
            }
            return;
        }
        self.scroll_by(dir.saturating_mul(3));
    }

    pub fn draw(&mut self) -> io::Result<()> {
        self.draw_at(Instant::now())
    }

    pub(crate) fn clear_todos(&mut self) {
        self.todos.clear();
        self.todo_scroll = 0;
        self.todo_generation = 0;
        self.dirty = true;
    }

    fn todo_list_row_budget(&self) -> u16 {
        if self.todo_hidden {
            0
        } else {
            todo_list_rows(self.todos.as_slice())
        }
    }

    fn scroll_queue_at(&mut self, column: u16, row: u16, dir: i32) -> bool {
        if self.modal_is_open() || self.permission.is_some() {
            return false;
        }
        let pos = Position::new(column, row);
        if self.queue_list_area.height == 0 || !self.queue_list_area.contains(pos) {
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
        if self.modal_is_open() || self.permission.is_some() {
            return false;
        }
        let pos = Position::new(column, row);
        if self.todo_list_area.height == 0 || !self.todo_list_area.contains(pos) {
            return false;
        }
        let next = clamp_todo_scroll(
            self.todos.len(),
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

    fn draw_at(&mut self, now: Instant) -> io::Result<()> {
        if let Ok(size) = self.terminal.size() {
            self.width = size.width;
            self.height = size.height;
        }
        self.sync_queue_card_slot();
        let width = self.content_cols();
        self.sync_scrollback();
        if !self.follow {
            if let Some(anchor) = self.anchor {
                self.scroll = self.scrollback.resolve(&self.transcript, &anchor);
            }
        }
        let inner_w = width.saturating_sub(2);
        self.sync_mention_list();
        let slash_open = self.slash_card_open();
        let mention_open = self.mention_card_open();
        let slash_entries = if slash_open {
            slash_matches_with(self.input.buffer(), &self.skill_slash)
        } else {
            Vec::new()
        };
        let mention_hits: Vec<(String, Vec<usize>)> = if mention_open {
            self.ranked_mentions()
                .into_iter()
                .map(|hit| (hit.path.to_string(), hit.indices))
                .collect()
        } else {
            Vec::new()
        };
        let mention_rows = if mention_open {
            mention_hits.len().max(1)
        } else {
            0
        };
        let OverlayLayout {
            copy_rows,
            status_rows,
            model_rows,
            rename_rows,
            rewind_rows,
            delete_rows,
        } = self.overlays.layout();
        let permission_footer_lines = if self.permission.is_some() {
            PERMISSION_CHOICES.len() as u16
        } else {
            1
        };
        let permission_body_lines = self
            .permission
            .as_ref()
            .map(|state| permission_overlay::body_rows(state, width.saturating_sub(3)).len())
            .unwrap_or(0);
        let buffer = self.input.buffer().to_string();
        let cursor = self.input.cursor().min(buffer.len());
        let ghost = if slash_open {
            self.input
                .selected_slash()
                .map(|entry| slash_ghost(&buffer, entry.command(), entry.ghost()))
                .unwrap_or_default()
        } else {
            slash_argument_ghost(&buffer, cursor)
        };
        let estimated = layout_input(
            &buffer,
            cursor,
            width.saturating_sub(2),
            6,
            &ghost,
            &self.input.file_ref_ranges(),
            self.input.slash_paint_range(),
            &self.input.image_ranges(),
        );
        let status_line = self
            .turn_status
            .line_for_theme(now, width, self.used_tokens, self.theme);
        let cue_page = self.page.max(1) as usize;
        let visible_end = self.scroll.saturating_add(cue_page);
        let cue_active = !self.follow && self.scrollback.last_content_end() > visible_end;
        let mut screen = allocate_screen(LayoutRequest {
            width: self.width.max(1),
            height: self.height,
            permission: self.permission.is_some(),
            permission_body_lines,
            permission_footer_lines,
            slash_rows: slash_entries
                .len()
                .max(rewind_rows)
                .max(delete_rows)
                .max(copy_rows)
                .max(status_rows)
                .max(model_rows)
                .max(rename_rows)
                .max(mention_rows),
            confirmation: false,
            cue: cue_active && !self.overlays.queue_painted(),
            toast: self.toast.is_some(),
            status: status_line.is_some(),
            todo_list_rows: self.todo_list_row_budget(),
            queue_list_rows: self.overlays.queue_list_rows(self.queued.len()),
            input_content_rows: estimated.lines.len() as u16,
        });
        // Keep the pending diff in the uncovered transcript viewport.
        if self
            .permission
            .as_ref()
            .is_some_and(|state| state.edit_preview)
            && screen.card.y >= screen.transcript.y
        {
            screen.transcript.height = screen.card.y.saturating_sub(screen.transcript.y);
        }
        self.input_area = screen.input;
        self.queue_list_area = screen.queue_list;
        self.todo_list_area = screen.todo_list;
        let header = render_header(
            self.branch.as_deref(),
            &self.cwd_disp,
            self.used_tokens,
            self.context_window,
            width,
        );
        let mut footer = render_footer(
            &self.model,
            self.bypass,
            self.accept_edits,
            self.queued.len(),
            self.steer,
        );
        if let Some(hint) = self.footer_context_hint(slash_open) {
            footer = format!("{hint} · {footer}");
        } else if self.focus == Focus::Scrollback {
            footer = format!("↑/↓ select · ←/→ fold · Tab input · {footer}");
        }
        if UnicodeWidthStr::width(footer.as_str()) > width {
            let compact = if self.overlays.queue_focused() {
                QUEUE_FOOTER_COMPACT
            } else if self.permission.is_some() {
                "Esc cancel · y/a/w allow"
            } else if self.overlays.delete.is_some() {
                "Esc cancel · y delete"
            } else if matches!(self.overlays.rewind, Some(RewindState::Picker { .. })) {
                "Esc cancel · Enter select"
            } else if matches!(self.overlays.rewind, Some(RewindState::Confirm { .. })) {
                "Esc cancel · y rewind"
            } else if self.overlays.rename.is_some() {
                "Enter save · Esc close"
            } else if self.overlays.copy.is_some() {
                "Enter copy · Esc close"
            } else if self.overlays.status.is_some() {
                "Enter copy · Esc"
            } else if self.overlays.model.is_some() {
                "Enter select · Esc close"
            } else if mention_open {
                "Tab/Enter/→ insert · Esc"
            } else if slash_open {
                "Enter submit · Esc · Tab"
            } else {
                ""
            };
            if let Some(hint) = self
                .footer_context_hint(slash_open)
                .filter(|hint| UnicodeWidthStr::width(*hint) <= width)
            {
                footer = hint.to_string();
            } else if !compact.is_empty() {
                footer = if UnicodeWidthStr::width(compact) <= width {
                    compact.to_string()
                } else if self.permission.is_some()
                    || self.overlays.delete.is_some()
                    || matches!(self.overlays.rewind, Some(RewindState::Confirm { .. }))
                {
                    "y · Esc".to_string()
                } else {
                    "Enter · Esc".to_string()
                };
            }
        }
        let mode = super::permission_label(self.bypass, self.accept_edits);
        if UnicodeWidthStr::width(footer.as_str()) > width
            || ((self.bypass || self.accept_edits) && !footer.contains(mode))
        {
            let budget = width.saturating_sub(UnicodeWidthStr::width(mode) + 3);
            let prefix = footer.split(" · ").next().unwrap_or("");
            footer = if budget > 0 {
                format!("{} · {mode}", truncate_ellipsis(prefix, budget))
            } else {
                truncate_ellipsis(mode, width)
            };
        }
        let header_line = paint_header(
            &header,
            self.branch.as_deref(),
            self.used_tokens,
            self.context_window,
            self.auto_compact_threshold_percent,
        );
        let footer_line = paint_footer(&footer, self.bypass, self.accept_edits);
        let toast_line = self
            .toast
            .as_ref()
            .map(|toast| paint_toast(&truncate_cols(&toast.text, width), toast.kind));
        let cue_visible = screen.cue.height > 0
            && cue_active
            && self.permission.is_none()
            && self.overlays.delete.is_none()
            && self.overlays.resume.is_none()
            && self.overlays.rewind.is_none()
            && self.overlays.help.is_none()
            && self.overlays.settings.is_none()
            && self.overlays.mcps.is_none()
            && self.overlays.skills.is_none()
            && self.overlays.copy.is_none()
            && self.overlays.status.is_none()
            && self.overlays.model.is_none()
            && self.overlays.rename.is_none()
            && !self.overlays.queue_painted()
            && !slash_open
            && !mention_open;
        let cue_line = cue_visible.then(|| {
            centered_label_line(
                follow_cue_label(self.new_output),
                width,
                Style::default().fg(rgb(RUNNING)),
            )
        });
        let max_input_rows = screen.input.height.saturating_sub(2).clamp(1, 6) as usize;
        let input_inner = if screen.input.height >= 2 {
            screen.input.width.saturating_sub(2) as usize
        } else {
            screen.input.width.max(1) as usize
        };
        let input_layout = layout_input(
            &buffer,
            cursor,
            input_inner,
            max_input_rows,
            &ghost,
            &self.input.file_ref_ranges(),
            self.input.slash_paint_range(),
            &self.input.image_ranges(),
        );
        let follow = self.follow;
        let scroll = self.scroll;
        let page = screen.transcript.height;
        let total = self.scrollback.total_lines();
        let max_off = total.saturating_sub(page as usize);
        let follow_off = self.scrollback.follow_offset(page as usize);
        let offset = if follow {
            follow_off
        } else {
            scroll.min(max_off)
        };
        let mut transcript_lines = if page > 0 {
            self.visible_transcript_lines(offset, page as usize)
        } else {
            Vec::new()
        };
        while transcript_lines.len() < page as usize {
            transcript_lines.push(pad_line_to_width(Line::default(), width));
        }
        let selection_highlights = self.selection_highlights(offset, page as usize);
        let permission_selection_highlights = permission_overlay::selection_highlights(self);

        let mut card_layout = None;
        let mut card_title = String::new();
        let mut card_header_lines = Vec::new();
        let mut card_body_lines = Vec::new();
        let card_footer_lines = Vec::new();
        let mut card_selected = None;
        let mut card_hovered = None;
        let mut card_is_permission = false;
        let mut card_scrollbar = None;
        if self.permission.is_some() && screen.card.height > 0 {
            let perm_inner = screen.card.width.saturating_sub(3) as usize;
            let body_scroll = self
                .permission
                .as_ref()
                .map(|state| {
                    card_title = permission_title(screen.card.width).to_string();
                    card_header_lines = vec![tool_label(&state.tool_name).to_string()];
                    card_body_lines = permission_overlay::body_rows(state, perm_inner);
                    card_selected = Some(state.selected);
                    card_hovered = state.hovered;
                    state.body_scroll
                })
                .unwrap_or(0);
            let layout = layout_permission_card(
                screen.card,
                2,
                card_body_lines.len(),
                PERMISSION_CHOICES.len() as u16,
                body_scroll,
                card_selected.unwrap_or(0),
            );
            if let Some(state) = self.permission.as_mut() {
                let vis = layout.body.height as usize;
                let max = card_body_lines.len().saturating_sub(vis);
                state.body_scroll = state.body_scroll.min(max);
            }
            card_is_permission = true;
            card_layout = Some(layout);
        } else if let Some(overlay) = self
            .overlays
            .delete
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            card_title = delete_overlay::title().to_string();
            card_body_lines = delete_overlay::render(overlay, inner_w);
            let vis = layout_card(screen.card, 0, card_body_lines.len(), 0, 0)
                .body
                .height as usize;
            let scroll = selected.saturating_add(1).saturating_sub(vis.max(1));
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = Some(selected);
        } else if let Some(overlay) = self
            .overlays
            .rewind
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected();
            let n = overlay.row_count();
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = rewind_overlay::title(overlay, inner_w);
            card_body_lines = rewind_overlay::render(overlay, content_w);
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = Some(selected);
        } else if let Some(overlay) = self
            .overlays
            .copy
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            let n = overlay.items.len();
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Copy".to_string();
            card_body_lines = copy_overlay::render(overlay, content_w);
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = (!overlay.items.is_empty()).then_some(selected);
        } else if let Some(overlay) = self
            .overlays
            .status
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            let n = overlay.lines.len();
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Status".to_string();
            card_body_lines = status_overlay::render(overlay, content_w);
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = (!overlay.lines.is_empty()).then_some(selected);
        } else if let Some(overlay) = self
            .overlays
            .model
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let selected = overlay.selected;
            let n = overlay.entries.len();
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Model".to_string();
            card_body_lines = model_overlay::render(overlay, content_w);
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = (!overlay.entries.is_empty()).then_some(selected);
        } else if let Some(overlay) = self
            .overlays
            .rename
            .as_ref()
            .filter(|_| screen.card.height > 0)
        {
            let n = 1;
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Rename".to_string();
            card_body_lines = rename_overlay::render(overlay, content_w);
            card_layout = Some(layout_card(screen.card, 0, card_body_lines.len(), 0, 0));
            card_selected = Some(0);
        } else if slash_open && screen.card.height > 0 {
            let n = slash_entries.len();
            let selected = self.input.slash_index();
            let show_help = screen.mode != LayoutMode::SlashTiny;
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Commands".to_string();
            card_body_lines = slash_entries
                .iter()
                .enumerate()
                .map(|(i, entry)| {
                    slash_row(
                        entry.command(),
                        entry.help(),
                        i == selected,
                        content_w,
                        show_help,
                    )
                })
                .collect();
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = Some(selected);
        } else if mention_open && screen.card.height > 0 {
            let n = mention_hits.len();
            let selected = self.input.mention_index(n);
            let vis = layout_card(screen.card, 0, n, 0, 0).body.height as usize;
            let content_w = inner_w.saturating_sub(usize::from(n > vis));
            card_title = "Files".to_string();
            card_body_lines = if mention_hits.is_empty() {
                vec![Line::from(Span::styled(
                    "no files",
                    Style::default().fg(rgb(DIM)),
                ))]
            } else {
                mention_hits
                    .iter()
                    .enumerate()
                    .map(|(i, (path, indices))| {
                        mention_row(path, indices, i == selected, content_w)
                    })
                    .collect()
            };
            let probe = layout_card(screen.card, 0, card_body_lines.len(), 0, 0);
            let vis = probe.body.height as usize;
            let scroll = if vis > 0 && n > 0 && selected >= vis {
                selected.saturating_add(1).saturating_sub(vis)
            } else {
                0
            };
            card_scrollbar = scrollbar_thumb(scroll, n, vis);
            card_layout = Some(layout_card(
                screen.card,
                0,
                card_body_lines.len(),
                0,
                scroll,
            ));
            card_selected = (!mention_hits.is_empty()).then_some(selected);
        }

        let mut queue_list_lines = Vec::new();
        let mut queue_row_hits = Vec::new();
        if self.overlays.queue_painted() {
            let planned = self.queued.len().min(queue_overlay::QUEUE_WINDOW);
            let visible = queue_overlay::visible_item_count(planned, screen.queue_list.height);
            let prev = self.overlays.queue_visible;
            if screen.queue_list.height == 0 {
                self.overlays.queue_scroll = 0;
                self.overlays.queue_visible = 0;
            } else {
                let scroll = self.overlays.queue_scroll;
                let selected = self.overlays.queue.as_ref().map(|pane| pane.selected);
                let grew_from_zero = prev == 0 && visible > 0;
                // Shrink reveals only a row that was inside the previous window.
                let dropped = visible < prev
                    && selected.is_some_and(|idx| {
                        let in_prev = idx >= scroll && idx < scroll.saturating_add(prev);
                        let in_next = idx >= scroll && idx < scroll.saturating_add(visible);
                        in_prev && !in_next
                    });
                self.overlays.queue_visible = visible;
                if grew_from_zero || dropped {
                    self.overlays.reveal_queue();
                }
                self.overlays.queue_scroll = queue_overlay::clamp_queue_scroll(
                    self.queued.len(),
                    visible,
                    self.overlays.queue_scroll,
                );
            }
        }
        if self.overlays.queue_painted() && screen.queue_list.height > 0 {
            if let Some(overlay) = self.overlays.queue.as_ref() {
                let n = self.queued.len();
                let selected = if n == 0 {
                    0
                } else {
                    overlay.selected.min(n - 1)
                };
                let palette = queue_palette(self.theme);
                let scroll = self.overlays.queue_scroll;
                queue_list_lines = queue_overlay::render_list(
                    &self.queued,
                    screen.queue_list.width as usize,
                    overlay.focused,
                    selected,
                    scroll,
                    self.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
                    palette,
                );
                let height = screen.queue_list.height as usize;
                if queue_list_lines.len() > height {
                    queue_list_lines.truncate(height);
                }
                let mut item_ordinal = 0usize;
                for (line_index, line) in queue_list_lines.iter().enumerate() {
                    if !queue_line_is_item(line) {
                        continue;
                    }
                    let y = screen.queue_list.y.saturating_add(line_index as u16);
                    if y >= screen.queue_list.bottom() {
                        break;
                    }
                    queue_row_hits.push((
                        scroll.saturating_add(item_ordinal),
                        Rect {
                            x: screen.queue_list.x,
                            y,
                            width: screen.queue_list.width,
                            height: 1,
                        },
                    ));
                    item_ordinal += 1;
                }
            }
        }
        self.row_hits = queue_row_hits;

        let overlay: Vec<Line<'static>> = Vec::new();
        let input_focused = self.focus == Focus::Input
            && self.permission.is_none()
            && self.overlays.delete.is_none()
            && self.overlays.rewind.is_none()
            && self.overlays.resume.is_none()
            && self.overlays.help.is_none()
            && self.overlays.settings.is_none()
            && self.overlays.mcps.is_none()
            && self.overlays.skills.is_none()
            && self.overlays.copy.is_none()
            && self.overlays.status.is_none()
            && self.overlays.model.is_none()
            && self.overlays.rename.is_none()
            && !self.overlays.queue_focused();
        let input_lines = input_layout.lines;
        let cursor_row = input_layout.cursor_row;
        let cursor_col = input_layout.cursor_col;
        debug_assert!(screen.heights_sum() <= self.height);
        let permission_resize_needed =
            self.permission.is_some() && !permission_overlay::context_visible(self);
        let draw_card = card_layout.clone();
        let rename_cursor_col = self.overlays.rename.as_ref().map(|overlay| {
            let width = draw_card
                .as_ref()
                .map(|c| c.body.width as usize)
                .unwrap_or(0);
            rename_overlay::cursor_col(overlay, width)
        });
        let draw_scrollbar = card_scrollbar;
        let draw_status = if screen.status.height > 0 {
            status_line
        } else {
            None
        };
        let draw_toast = if screen.toast.height > 0 {
            toast_line
        } else {
            None
        };
        let box_cells = self.message_selection_box_cells(offset, page as usize, screen.transcript);
        let mut chrome = std::mem::take(&mut self.overlays.modal_chrome);
        let mut modal_list = std::mem::take(&mut self.overlays.modal_list);
        let mut modal_row_hits = Vec::new();
        let help_session = self
            .overlays
            .help
            .as_ref()
            .map(|state| state.session_id.clone());
        let draw_help = help_session.is_some() && self.permission.is_none();
        let settings_snapshot = self.overlays.settings.clone();
        let draw_settings = settings_snapshot.is_some() && self.permission.is_none();
        let skills_state = self.overlays.skills.clone();
        let draw_skills = skills_state.is_some() && self.permission.is_none();
        let skills_cwd = self.cwd.clone();
        let skills_home = dirs::home_dir();
        let mcps_state = self.overlays.mcps.clone();
        let draw_mcps = mcps_state.is_some() && self.permission.is_none();
        if let Some(picker) = self.overlays.resume.as_mut() {
            if let Some(path) = picker.expanded.clone() {
                picker.load_transcript(&path);
            }
        }
        let resume_state = self.overlays.resume.clone();
        let draw_resume = resume_state.is_some() && self.permission.is_none();
        let resume_cwd = self.cwd.clone();
        let resume_home = dirs::home_dir();
        let resume_now = SystemTime::now();
        let theme = self.theme;
        let todo_lines = if screen.todo_list.height > 0 {
            render_todo_list(
                &self.todos,
                screen.todo_list.width as usize,
                todo_palette(theme),
                self.todo_scroll,
            )
        } else {
            Vec::new()
        };

        let draw_result = self.terminal.draw({
            let chrome = &mut chrome;
            let modal_list = &mut modal_list;
            let modal_row_hits = &mut modal_row_hits;
            move |f| {
                let area = f.area();
                let clear_style = match theme {
                    ThemePreference::Terminal => Style::default().bg(Color::Reset).fg(Color::Reset),
                    ThemePreference::Oscura => Style::default().bg(reset_bg()).fg(rgb(FG)),
                };
                f.render_widget(Block::default().style(clear_style), area);
                let header_a = screen.header;
                let trans_a = screen.transcript;
                let overlay_a = screen.confirmation;
                let cue_a = screen.cue;
                let toast_a = screen.toast;
                let status_a = screen.status;
                let input_a = screen.input;
                let footer_a = screen.footer;

                if header_a.height > 0 {
                    f.render_widget(Paragraph::new(header_line), header_a);
                }
                if trans_a.height > 0 {
                    f.render_widget(Paragraph::new(transcript_lines), trans_a);
                    render_text_selection(f, trans_a, &selection_highlights);
                }
                if !box_cells.is_empty() {
                    let buf = f.buffer_mut();
                    for (x, y, ch) in &box_cells {
                        if buf.area().contains(Position::new(*x, *y)) {
                            let cell = &mut buf[(*x, *y)];
                            cell.set_symbol(*ch);
                            cell.set_fg(rgb(FRAME));
                            cell.modifier = Modifier::empty();
                        }
                    }
                }
                if overlay_a.height > 0 && !overlay.is_empty() {
                    f.render_widget(Paragraph::new(overlay), overlay_a);
                }
                if let Some(cue_line) = cue_line {
                    f.render_widget(Paragraph::new(cue_line), cue_a);
                }
                if let Some(status_line) = draw_status {
                    let status_row = Rect {
                        x: status_a.x,
                        y: status_a.bottom().saturating_sub(1),
                        width: status_a.width,
                        height: 1,
                    };
                    f.render_widget(Paragraph::new(status_line), status_row);
                }
                let todo_a = screen.todo_list;
                if todo_a.height > 0 {
                    f.render_widget(Paragraph::new(todo_lines), todo_a);
                }
                let queue_a = screen.queue_list;
                if queue_a.height > 0 && !queue_list_lines.is_empty() {
                    f.render_widget(Paragraph::new(queue_list_lines), queue_a);
                }
                if input_a.height > 0 {
                    let border = if input_focused {
                        rgb(INPUT_FOCUS)
                    } else {
                        rgb(INPUT_BORDER)
                    };
                    let mut block = Block::default().border_style(Style::default().fg(border));
                    if input_a.height >= 2 {
                        block = block.borders(Borders::ALL).border_type(BorderType::Rounded);
                    }
                    f.render_widget(
                        Paragraph::new(input_lines)
                            .style(Style::default().fg(rgb(FG)))
                            .block(block),
                        input_a,
                    );
                    if input_focused && input_a.height >= 2 {
                        let inner = input_a.inner(Margin::new(1, 1));
                        if inner.width > 0 && inner.height > 0 {
                            let x = inner
                                .x
                                .saturating_add(cursor_col)
                                .min(inner.x.saturating_add(inner.width.saturating_sub(1)));
                            let y = inner
                                .y
                                .saturating_add(cursor_row)
                                .min(inner.y.saturating_add(inner.height.saturating_sub(1)));
                            f.set_cursor_position(Position::new(x, y));
                        }
                    }
                }
                if footer_a.height > 0 {
                    f.render_widget(
                        Paragraph::new(footer_line).alignment(Alignment::Right),
                        footer_a,
                    );
                }
                if let Some(layout) = draw_card.as_ref() {
                    if card_is_permission {
                        render_permission_card(
                            f,
                            layout,
                            &card_title,
                            &card_header_lines,
                            &card_body_lines,
                            card_selected.unwrap_or(0),
                            card_hovered,
                        );
                        if permission_resize_needed {
                            f.render_widget(
                                Paragraph::new("Resize · Esc cancel").style(
                                    Style::default().fg(rgb(FG)).bg(rgb(super::PERMISSION_BG)),
                                ),
                                Rect::new(layout.outer.x, layout.outer.y, layout.outer.width, 1),
                            );
                        }
                    } else {
                        render_card(
                            f,
                            layout,
                            &card_title,
                            &card_header_lines,
                            &card_body_lines,
                            &card_footer_lines,
                            card_selected,
                        );
                        if let Some(thumb) = draw_scrollbar {
                            paint_overlay_scrollbar(f, layout.body, thumb);
                        }
                        if let Some(col) = rename_cursor_col {
                            if layout.body.height > 0 && layout.body.width > 0 {
                                let x = layout
                                    .body
                                    .x
                                    .saturating_add(col)
                                    .min(layout.body.right().saturating_sub(1));
                                f.set_cursor_position(Position::new(x, layout.body.y));
                            }
                        }
                    }
                }
                if let Some((area, highlights)) = permission_selection_highlights.as_ref() {
                    render_text_selection(f, *area, highlights);
                }
                if draw_help {
                    if let Some(session_id) = help_session.as_deref() {
                        help_overlay::render(f, chrome, modal_list, modal_row_hits, session_id);
                    }
                }
                if draw_settings {
                    if let Some(snapshot) = settings_snapshot.as_ref() {
                        settings_overlay::render(f, chrome, modal_list, modal_row_hits, snapshot);
                    }
                }
                if draw_skills {
                    if let Some(overlay) = skills_state.as_ref() {
                        skills_overlay::render(
                            f,
                            chrome,
                            modal_list,
                            modal_row_hits,
                            overlay,
                            &skills_cwd,
                            skills_home.as_deref(),
                        );
                    }
                }
                if draw_mcps {
                    if let Some(overlay) = mcps_state.as_ref() {
                        mcps_overlay::render(f, chrome, modal_list, modal_row_hits, overlay);
                    }
                }
                if draw_resume {
                    if let Some(state) = resume_state.as_ref() {
                        resume_overlay::render(
                            f,
                            chrome,
                            modal_list,
                            modal_row_hits,
                            state,
                            &resume_cwd,
                            resume_home.as_deref(),
                            resume_now,
                        );
                    }
                }
                if let Some(toast_line) = draw_toast {
                    f.render_widget(Paragraph::new(toast_line), toast_a);
                }
            }
        });
        self.overlays.modal_chrome = chrome;
        self.overlays.modal_list = modal_list;
        self.modal_row_hits = modal_row_hits;
        if self.permission.is_some() {
            self.overlays.modal_chrome.popup_area = None;
            self.overlays.modal_chrome.close_button_rect = None;
            self.modal_row_hits.clear();
        }
        draw_result?;
        #[cfg(test)]
        {
            self.draw_count = self.draw_count.saturating_add(1);
        }
        self.scroll = offset;
        self.page = page;
        self.last_total = total;
        self.transcript_area = screen.transcript;
        self.confirmation_area = screen.confirmation;
        self.cue_area = if cue_visible {
            screen.cue
        } else {
            Rect::default()
        };
        self.card_layout = card_layout;
        self.rebuild_hits(offset, page as usize);
        if page > 0 && self.scroll >= follow_off && (self.follow || self.selection.is_none()) {
            self.follow = true;
            self.new_output = false;
            self.anchor = None;
        } else if !self.follow {
            self.anchor = self.scrollback.anchor_at(self.scroll);
        }
        self.dirty = false;
        Ok(())
    }

    fn sync_scrollback(&mut self) {
        let width = self.content_cols();
        let keep_visible = if self.scrollback.session_epoch() == Some(self.session_epoch) {
            self.scrollback
                .keep_visible_members(self.selection, self.anchor.as_ref())
        } else {
            HashSet::new()
        };
        let old_targets = self.scrollback.interactive_targets();
        let units = scan_activity(self.transcript.entries());
        let mapping = self.activity_state.reconcile(
            &self.activity_units,
            &units,
            self.transcript.entries(),
            &keep_visible,
        );
        self.activity_units = units;
        if let Some(selected) = self.selection {
            self.selection = Some(mapping.get(&selected).copied().unwrap_or(selected));
        }
        if let Some(anchor) = &mut self.anchor {
            if let Some(mapped) = mapping.get(&anchor.target) {
                anchor.target = *mapped;
                anchor.visual = None;
            } else if let InteractionTarget::Member(id) = anchor.target {
                if let Some(group_id) = group_id_of(&self.activity_units, id) {
                    if !self.activity_state.expanded(group_id) {
                        anchor.target = InteractionTarget::GroupHeader(group_id);
                        anchor.point = AnchorPoint::Header;
                        anchor.visual = None;
                    }
                }
            }
        }
        self.scrollback.sync_activity(
            &self.transcript,
            width,
            Some(&self.cwd),
            &self.activity_units,
            &self.activity_state,
            self.session_epoch,
        );
        let new_targets = self.scrollback.interactive_targets();
        self.selection = resolved_selection(
            self.selection,
            &self.activity_units,
            &old_targets,
            &new_targets,
        );
        if let Some(anchor) = self.anchor {
            if !self.follow {
                let resolved = self.scrollback.resolve(&self.transcript, &anchor);
                let max = self
                    .scrollback
                    .total_lines()
                    .saturating_sub(self.page.max(1) as usize);
                self.scroll = resolved.min(max);
            }
        }
        if self
            .text_selection
            .is_some_and(|state| state.generation != self.scrollback.generation())
        {
            self.text_selection = None;
        }
        self.last_total = self.scrollback.total_lines();
    }

    fn visible_transcript_lines(&self, offset: usize, height: usize) -> Vec<Line<'static>> {
        let width = self.content_cols();
        let mut highlighted = false;
        self.scrollback
            .visible_painted(offset, height)
            .into_iter()
            .enumerate()
            .map(|(row, line)| {
                let selected = self.focus == Focus::Scrollback
                    && self.selection.is_some_and(|selected| {
                        self.scrollback
                            .line_hit(offset.saturating_add(row))
                            .is_some_and(|hit| hit.target == selected && hit.interactive_header)
                    });
                let rendered = paint_entry_line(
                    line.clone(),
                    width,
                    self.animation_tick,
                    self.turn_status.animation_tick(),
                    self.turn_status.streaming_reply_active(),
                    selected,
                    self.theme,
                );
                if selected && !highlighted {
                    highlighted = true;
                    highlight_selected_line(rendered, width)
                } else {
                    rendered
                }
            })
            .collect()
    }

    fn message_selection_box_cells(
        &self,
        offset: usize,
        height: usize,
        transcript: Rect,
    ) -> Vec<(u16, u16, &'static str)> {
        const V: &str = "│";
        const TL: &str = "┌";
        const TR: &str = "┐";
        const BL: &str = "└";
        const BR: &str = "┘";

        if self.focus != Focus::Scrollback {
            return Vec::new();
        }
        if outer_hpad(self.width) == 0 {
            return Vec::new();
        }
        let Some(InteractionTarget::Member(id)) = self.selection else {
            return Vec::new();
        };
        if !matches!(
            self.transcript.entry(id),
            Some(TranscriptEntry::User { .. } | TranscriptEntry::Assistant { .. })
        ) {
            return Vec::new();
        }
        let selection = InteractionTarget::Member(id);
        let rows: Vec<usize> = (0..height)
            .filter(|&row| {
                self.scrollback
                    .line_hit(offset.saturating_add(row))
                    .is_some_and(|hit| hit.target == selection)
            })
            .collect();
        let Some((first, last)) = rows.first().copied().zip(rows.last().copied()) else {
            return Vec::new();
        };

        let continues_above = first == 0
            && offset > 0
            && self
                .scrollback
                .line_hit(offset - 1)
                .is_some_and(|hit| hit.target == selection);
        let continues_below = last + 1 == height
            && self
                .scrollback
                .line_hit(offset.saturating_add(height))
                .is_some_and(|hit| hit.target == selection);

        let left_x = 0u16;
        let right_x = self.width.saturating_sub(1);
        let mut cells = Vec::new();
        for row in first..=last {
            let y = transcript.y.saturating_add(row as u16);
            cells.push((left_x, y, V));
            cells.push((right_x, y, V));
        }
        let first_y = transcript.y.saturating_add(first as u16);
        let last_y = transcript.y.saturating_add(last as u16);
        if !continues_above && first_y > 0 {
            let y = first_y - 1;
            cells.push((left_x, y, TL));
            cells.push((right_x, y, TR));
        }
        if !continues_below {
            let y = last_y.saturating_add(1);
            cells.push((left_x, y, BL));
            cells.push((right_x, y, BR));
        }
        cells
    }

    fn selection_highlights(
        &self,
        offset: usize,
        height: usize,
    ) -> Vec<(usize, std::ops::Range<usize>)> {
        let Some(state) = self.text_selection.filter(|state| state.dragging) else {
            return Vec::new();
        };
        (0..height)
            .filter_map(|row| {
                self.scrollback
                    .selected_cells(state.selection, offset.saturating_add(row))
                    .map(|cells| (row, cells))
            })
            .collect()
    }

    fn rebuild_hits(&mut self, offset: usize, height: usize) {
        self.header_hits.clear();
        self.body_hits.clear();
        let area = self.transcript_area;
        for row in 0..height {
            let Some(hit) = self.scrollback.line_hit(offset.saturating_add(row)) else {
                continue;
            };
            if !hit.interactive {
                continue;
            }
            let rect = Rect {
                x: 0,
                y: area.y.saturating_add(row as u16),
                width: self.width.max(1),
                height: 1,
            };
            if hit.interactive_header {
                self.header_hits.push((hit.target, rect));
            } else {
                self.body_hits.push((hit.target, rect));
            }
        }
        self.push_message_box_corner_hits(offset, height);
    }

    fn push_message_box_corner_hits(&mut self, offset: usize, height: usize) {
        let mut ordered = Vec::new();
        if let Some(target) = self.selection {
            if self.is_boxed_message(target) {
                ordered.push(target);
            }
        }
        for row in 0..height {
            let Some(hit) = self.scrollback.line_hit(offset.saturating_add(row)) else {
                continue;
            };
            if !hit.interactive || !self.is_boxed_message(hit.target) {
                continue;
            }
            if !ordered.contains(&hit.target) {
                ordered.push(hit.target);
            }
        }
        for target in ordered {
            self.push_corners_for_target(target, offset, height);
        }
    }

    fn is_boxed_message(&self, target: InteractionTarget) -> bool {
        let InteractionTarget::Member(id) = target else {
            return false;
        };
        matches!(
            self.transcript.entry(id),
            Some(TranscriptEntry::User { .. } | TranscriptEntry::Assistant { .. })
        )
    }

    fn push_corners_for_target(&mut self, target: InteractionTarget, offset: usize, height: usize) {
        let rows: Vec<usize> = (0..height)
            .filter(|&row| {
                self.scrollback
                    .line_hit(offset.saturating_add(row))
                    .is_some_and(|hit| hit.target == target)
            })
            .collect();
        let Some((first, last)) = rows.first().copied().zip(rows.last().copied()) else {
            return;
        };
        let area = self.transcript_area;
        if first > 0 {
            let above = first - 1;
            if self
                .scrollback
                .line_hit(offset.saturating_add(above))
                .is_none()
            {
                self.push_body_hit_row(area.y.saturating_add(above as u16), target);
            }
        } else if area.y > 0 {
            self.push_body_hit_row(area.y - 1, target);
        }
        if last + 1 < height {
            let below = last + 1;
            if self
                .scrollback
                .line_hit(offset.saturating_add(below))
                .is_none()
            {
                self.push_body_hit_row(area.y.saturating_add(below as u16), target);
            }
        }
    }

    fn push_body_hit_row(&mut self, y: u16, target: InteractionTarget) {
        if self.hit_row_blocked(y) {
            return;
        }
        self.body_hits.push((
            target,
            Rect {
                x: 0,
                y,
                width: self.width.max(1),
                height: 1,
            },
        ));
    }

    fn hit_row_blocked(&self, y: u16) -> bool {
        let pos = Position::new(0, y);
        if self.input_area.height > 0 && self.input_area.contains(pos) {
            return true;
        }
        if self.cue_area.height > 0 && self.cue_area.contains(pos) {
            return true;
        }
        if self.confirmation_area.height > 0 && self.confirmation_area.contains(pos) {
            return true;
        }
        let header_row = outer_vpad(self.height);
        y == header_row && self.transcript_area.y > header_row
    }

    fn handle_click(&mut self, col: u16, row: u16) -> Option<InputEvent> {
        let pos = Position::new(col, row);
        if self.overlays.queue_painted() {
            if let Some(&(idx, _)) = self.row_hits.iter().find(|(_, rect)| rect.contains(pos)) {
                if !self.queued.is_empty() && idx < self.queued.len() {
                    if let Some(overlay) = self.overlays.queue.as_mut() {
                        overlay.selected = idx;
                        overlay.focused = true;
                    }
                    self.overlays.reveal_queue();
                    self.cancel_esc_arm();
                    self.focus = Focus::Input;
                    self.dirty = true;
                    return None;
                }
            }
        }
        if let Some(layout) = &self.card_layout {
            if layout.outer.contains(pos) {
                if self.permission.is_some() {
                    return permission_overlay::handle_click(self, pos);
                }
                if let Some(overlay) = self.overlays.delete.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        overlay.selected = idx.min(1);
                        self.dirty = true;
                    }
                } else if let Some(overlay) = self.overlays.rewind.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        match overlay {
                            RewindState::Picker { points, selected } => {
                                *selected = idx.min(points.len().saturating_sub(1));
                            }
                            RewindState::Confirm { selected, .. } => {
                                *selected = idx.min(1);
                            }
                        }
                        self.dirty = true;
                    }
                } else if let Some(overlay) = self.overlays.copy.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        if !overlay.items.is_empty() && idx < overlay.items.len() {
                            overlay.selected = idx;
                            self.dirty = true;
                        }
                    }
                } else if let Some(overlay) = self.overlays.status.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        if !overlay.lines.is_empty() && idx < overlay.lines.len() {
                            overlay.selected = idx;
                            self.dirty = true;
                        }
                    }
                } else if let Some(overlay) = self.overlays.model.as_mut() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        if !overlay.entries.is_empty() && idx < overlay.entries.len() {
                            overlay.selected = idx;
                            self.dirty = true;
                        }
                    }
                } else if self.slash_card_open() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        self.input.select_slash(idx);
                        self.dirty = true;
                    }
                } else if self.mention_card_open() {
                    if let Some(&(idx, _)) =
                        layout.row_hits.iter().find(|(_, rect)| rect.contains(pos))
                    {
                        let n = self.filtered_mentions().len();
                        self.input.select_mention(idx, n);
                        self.complete_selected_mention();
                        self.dirty = true;
                    }
                }
                return None;
            }
        }
        if self.modal_overlay_open() || self.slash_card_open() {
            return None;
        }
        if self.confirmation_area.contains(pos) {
            return None;
        }
        if self.cue_area.height > 0 && self.cue_area.contains(pos) {
            self.return_to_bottom();
            self.dirty = true;
            return None;
        }
        if self.input_area.contains(pos) {
            self.focus = Focus::Input;
            return None;
        }
        if let Some(&(target, _)) = self.header_hits.iter().find(|(_, rect)| rect.contains(pos)) {
            self.header_toggle_arm = (self.focus == Focus::Scrollback
                && self.selection == Some(target))
            .then_some(target);
            self.select_transcript_target(target);
            return None;
        }
        if let Some(&(target, _)) = self.body_hits.iter().find(|(_, rect)| rect.contains(pos)) {
            self.select_transcript_target(target);
        }
        None
    }

    fn select_transcript_target(&mut self, target: InteractionTarget) {
        self.focus = Focus::Scrollback;
        self.selection = Some(target);
        self.leave_follow_for_selection();
        self.dirty = true;
    }

    fn handle_header_release(&mut self, col: u16, row: u16) {
        let armed = self.header_toggle_arm.take();
        let pos = Position::new(col, row);
        if self.modal_overlay_open()
            || self.slash_card_open()
            || self.confirmation_area.contains(pos)
            || (self.cue_area.height > 0 && self.cue_area.contains(pos))
            || self.input_area.contains(pos)
        {
            return;
        }
        let Some(&(target, _)) = self.header_hits.iter().find(|(_, rect)| rect.contains(pos))
        else {
            return;
        };
        self.focus = Focus::Scrollback;
        self.selection = Some(target);
        if armed == Some(target) {
            self.toggle_selected_collapsed();
        } else {
            self.leave_follow_for_selection();
            self.dirty = true;
        }
    }

    fn tool_animation_active(&self) -> bool {
        if self.permission.is_some()
            || self.overlays.delete.is_some()
            || self.overlays.rewind.is_some()
            || self.overlays.resume.is_some()
            || self.mcps_or_skills_open()
            || self.overlays.copy.is_some()
            || self.overlays.status.is_some()
            || self.overlays.model.is_some()
            || self.overlays.rename.is_some()
            || self.overlays.queue_painted()
        {
            return false;
        }
        let page = self.page.max(1) as usize;
        let visible_start = if self.follow {
            self.scrollback.follow_offset(page)
        } else {
            self.scroll
        };
        self.scrollback.running_tool_in_view(visible_start, page)
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        match key.code {
            KeyCode::PageUp => {
                self.scroll_by(-(self.page.max(1) as i32));
                None
            }
            KeyCode::PageDown => {
                self.scroll_by(self.page.max(1) as i32);
                None
            }
            _ => match self.focus {
                Focus::Scrollback => self.handle_scrollback_key(key),
                Focus::Input => self.handle_input_key(key),
            },
        }
    }

    fn handle_input_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        if self.apply_readline_key(&key) {
            return None;
        }
        if image_paste_key(&key) {
            self.begin_clipboard_image_paste();
            return None;
        }
        if ctrl_char(&key, 'o') {
            return self.steer_submit_from_composer();
        }
        match key.code {
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.input.insert('\n');
                None
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.steer_submit_from_composer()
            }
            KeyCode::Enter if self.replace_pending => {
                self.toast(
                    "session operation in progress",
                    Duration::from_secs(2),
                    ToastKind::Danger,
                );
                None
            }
            KeyCode::Enter => self.submit_composer_or_queue_edit(),
            KeyCode::Backspace => {
                self.input.backspace();
                None
            }
            KeyCode::Delete => {
                self.input.delete();
                None
            }
            KeyCode::Tab => {
                self.enter_scrollback();
                None
            }
            KeyCode::Up => {
                if self.input.is_empty() && !self.queued.is_empty() {
                    let _ = self.overlay(OverlayCommand::Open(OverlayOpen::Queue));
                    return None;
                }
                self.input_move_vertical(-1);
                None
            }
            KeyCode::Down => {
                self.input_move_vertical(1);
                None
            }
            KeyCode::Left => {
                self.input.move_left();
                None
            }
            KeyCode::Right => {
                self.input.move_right();
                None
            }
            KeyCode::Home => {
                self.input.move_home();
                None
            }
            KeyCode::End => {
                self.input.move_end();
                None
            }
            KeyCode::Char(c) if !c.is_control() && !has_edit_modifier(&key) => {
                self.input.insert(c);
                None
            }
            _ => None,
        }
    }

    fn steer_submit_from_composer(&mut self) -> Option<InputEvent> {
        if self.slash_card_open() || self.mention_card_open() {
            return None;
        }
        if self.replace_pending {
            self.toast(
                "session operation in progress",
                Duration::from_secs(2),
                ToastKind::Danger,
            );
            return None;
        }
        if self.editing_queue.is_some() {
            let then = if self.transcript.running_prompt_id().is_some() {
                QueueEditThen::Steer
            } else {
                QueueEditThen::None
            };
            return self.finish_queue_edit(then);
        }
        if self.input.buffer().trim().is_empty() && self.input.image_spans().is_empty() {
            if self.input.has_pending_continuation() {
                return None;
            }
            let head = self.running_queue_head();
            let _ = self.input.take_submission();
            self.note_composer_replaced();
            return head.map(InputEvent::QueueSendNow);
        }
        Some(InputEvent::SteerSubmit)
    }

    fn apply_readline_key(&mut self, key: &KeyEvent) -> bool {
        let mods = key.modifiers;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        let super_ = mods.intersects(KeyModifiers::SUPER | KeyModifiers::META);
        match key.code {
            KeyCode::Char('\u{0002}') if mods.is_empty() => self.input.move_left(),
            KeyCode::Char('\u{0006}') if mods.is_empty() => self.input.move_right(),
            KeyCode::Char('a' | 'A') if ctrl => self.input.move_home(),
            KeyCode::Char('e' | 'E') if ctrl => self.input.move_end(),
            KeyCode::Char('b' | 'B') if ctrl => self.input.move_left(),
            KeyCode::Char('f' | 'F') if ctrl => self.input.move_right(),
            KeyCode::Char('h' | 'H') if ctrl => self.input.backspace(),
            KeyCode::Char('d' | 'D') if ctrl => self.input.delete(),
            KeyCode::Char('w' | 'W') if ctrl => {
                self.input
                    .delete_word_backward(WordStyle::WhitespaceDelimited);
            }
            KeyCode::Char('u' | 'U') if ctrl => self.input.kill_to_line_start(),
            KeyCode::Char('k' | 'K') if ctrl => self.input.kill_to_line_end(),
            KeyCode::Char('b' | 'B') if alt => self.input.move_word_left(WordStyle::Small),
            KeyCode::Char('f' | 'F') if alt => self.input.move_word_right(WordStyle::Small),
            KeyCode::Char('d' | 'D') if alt || super_ => {
                self.input.delete_word_forward(WordStyle::Small);
            }
            KeyCode::Left if ctrl || alt => self.input.move_word_left(WordStyle::Small),
            KeyCode::Right if ctrl || alt => self.input.move_word_right(WordStyle::Small),
            KeyCode::Backspace if ctrl || alt => {
                self.input.delete_word_backward(WordStyle::Small);
            }
            KeyCode::Char('p' | 'P') if ctrl => self.input_move_vertical(-1),
            KeyCode::Char('n' | 'N') if ctrl => self.input_move_vertical(1),
            KeyCode::Char('Z') if ctrl || super_ => {
                if self.input.redo() {
                    self.note_composer_replaced();
                }
            }
            KeyCode::Char('z') if (ctrl || super_) && mods.contains(KeyModifiers::SHIFT) => {
                if self.input.redo() {
                    self.note_composer_replaced();
                }
            }
            KeyCode::Char('z') if ctrl || super_ => {
                if self.input.undo() {
                    self.note_composer_replaced();
                }
            }
            _ => return false,
        }
        true
    }

    fn input_move_vertical(&mut self, delta: i32) {
        if self.slash_card_open() {
            self.input.move_slash(delta);
        } else if self.mention_card_open() {
            self.move_mention_selection(delta);
        } else {
            let width = self.content_cols().saturating_sub(4).max(1);
            if !self.input.move_visual_vertical(delta, width) && self.input.history(delta) {
                self.note_composer_replaced();
            }
        }
    }

    fn handle_scrollback_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        match key.code {
            KeyCode::Tab => {
                self.focus = Focus::Input;
                None
            }
            KeyCode::Down => {
                self.move_selection(1);
                None
            }
            KeyCode::Up => {
                self.move_selection(-1);
                None
            }
            KeyCode::Enter => {
                self.toggle_selected_collapsed();
                None
            }
            KeyCode::Right => {
                self.handle_selected_right();
                None
            }
            KeyCode::Left => {
                self.handle_selected_left();
                None
            }
            KeyCode::Home => {
                self.scroll_to_top();
                None
            }
            KeyCode::End => {
                self.return_to_bottom();
                None
            }
            KeyCode::Char('[') => {
                self.jump_user(-1);
                None
            }
            KeyCode::Char(']') => {
                self.jump_user(1);
                None
            }
            KeyCode::Char(c)
                if !c.is_control()
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT) =>
            {
                self.focus = Focus::Input;
                self.handle_input_key(key)
            }
            _ => None,
        }
    }

    fn toggle_selected_collapsed(&mut self) {
        self.sync_scrollback();
        let Some(target) = self.selection else {
            return;
        };
        self.with_header_anchor(target, |view| match target {
            InteractionTarget::GroupHeader(group_id) => {
                let expanded = view.activity_state.expanded(group_id);
                view.activity_state.set_expanded(group_id, !expanded);
            }
            InteractionTarget::Member(id) => {
                view.transcript.toggle_collapsed(id);
            }
        });
    }

    fn handle_selected_right(&mut self) {
        self.sync_scrollback();
        let Some(target) = self.selection else {
            return;
        };
        match target {
            InteractionTarget::GroupHeader(group_id) => {
                if self.activity_state.expanded(group_id) {
                    if let Some(first) = first_member_of(&self.activity_units, group_id) {
                        self.select_target(InteractionTarget::Member(first));
                    }
                } else {
                    self.with_header_anchor(target, |view| {
                        view.activity_state.set_expanded(group_id, true);
                    });
                }
            }
            InteractionTarget::Member(id) => {
                if self.member_collapsed(id) == Some(true) {
                    self.with_header_anchor(target, |view| {
                        view.transcript.set_collapsed(id, false);
                    });
                }
            }
        }
    }

    fn handle_selected_left(&mut self) {
        self.sync_scrollback();
        let Some(target) = self.selection else {
            return;
        };
        match target {
            InteractionTarget::GroupHeader(group_id) => {
                if self.activity_state.expanded(group_id) {
                    self.with_header_anchor(target, |view| {
                        view.activity_state.set_expanded(group_id, false);
                    });
                }
            }
            InteractionTarget::Member(id) => {
                if self.member_collapsed(id) == Some(false) {
                    self.with_header_anchor(target, |view| {
                        view.transcript.set_collapsed(id, true);
                    });
                } else if let Some(group_id) = group_id_of(&self.activity_units, id) {
                    let header = InteractionTarget::GroupHeader(group_id);
                    self.with_header_anchor(header, |view| {
                        view.activity_state.set_expanded(group_id, false);
                        view.selection = Some(header);
                    });
                }
            }
        }
    }

    fn member_collapsed(&self, id: EntryId) -> Option<bool> {
        match self.transcript.entry(id) {
            Some(TranscriptEntry::Thought { collapsed, .. })
            | Some(TranscriptEntry::Tool { collapsed, .. }) => Some(*collapsed),
            _ => None,
        }
    }

    fn with_header_anchor(&mut self, target: InteractionTarget, action: impl FnOnce(&mut Self)) {
        let page = self.page.max(1) as usize;
        let visible = if self.follow {
            self.scrollback.follow_offset(page)
        } else {
            self.scroll
        };
        let screen_row = self.scrollback.target_span(target).and_then(|(start, _)| {
            (start >= visible && start < visible.saturating_add(page)).then(|| start - visible)
        });
        action(self);
        self.dirty = true;
        self.sync_scrollback();
        let restore = self.selection.unwrap_or(target);
        let scroll = match (screen_row, self.scrollback.target_span(restore)) {
            (Some(row), Some((start, _))) => start.saturating_sub(row),
            (_, Some((start, _))) => start.min(visible),
            _ => visible,
        };
        self.leave_follow_for_selection();
        let max = self.last_total.saturating_sub(self.page.max(1) as usize);
        self.scroll = scroll.min(max);
        self.anchor = self.scrollback.anchor_at(self.scroll);
    }

    pub(crate) fn spawn_copy(&mut self, kind: CopyKind, text: String) {
        self.copy_in_flight = self.copy_in_flight.saturating_add(1);
        clipboard::spawn_copy(
            Arc::clone(&self.clipboard),
            kind,
            text,
            self.copy_tx.clone(),
        );
    }

    fn drain_paste_results(&mut self) {
        while let Ok(result) = self.paste_rx.try_recv() {
            self.paste_in_flight = self.paste_in_flight.saturating_sub(1);
            if result.session_id != self.paste_session_id
                || result.generation != self.composer_generation
            {
                continue;
            }
            match result.outcome {
                Ok(path) => {
                    let _ = self.input.insert_image(
                        "clipboard",
                        protocol::ImageRef::path(path.display().to_string()),
                    );
                    self.dirty = true;
                }
                Err(message) => {
                    self.toast(&message, Duration::from_secs(2), ToastKind::Danger);
                }
            }
        }
    }

    fn drain_copy_results(&mut self) {
        while let Ok(result) = self.copy_rx.try_recv() {
            self.copy_in_flight = self.copy_in_flight.saturating_sub(1);
            match result.result {
                Ok(()) => {
                    let text = match result.kind {
                        CopyKind::Selection => "Copied selection",
                        CopyKind::AssistantReply => "Copied assistant reply",
                    };
                    self.toast(text, Duration::from_millis(1500), ToastKind::Info);
                }
                Err(ClipboardError::Unavailable) => {
                    self.toast(
                        "Clipboard unavailable",
                        Duration::from_secs(2),
                        ToastKind::Danger,
                    );
                }
                Err(ClipboardError::Timeout) => {
                    self.toast(
                        "Clipboard timeout",
                        Duration::from_secs(2),
                        ToastKind::Danger,
                    );
                }
                Err(
                    ClipboardError::NoImage
                    | ClipboardError::Unsupported
                    | ClipboardError::TooLarge,
                ) => {}
            }
        }
    }

    fn enter_scrollback(&mut self) {
        self.sync_scrollback();
        self.focus = Focus::Scrollback;
        let page = self.page.max(1) as usize;
        let start = if self.follow {
            self.scrollback.follow_offset(page)
        } else {
            self.scroll
        };
        let ids = self.scrollback.interactive_in_view(start, page);
        if let Some(target) = ids.last().copied() {
            self.select_target(target);
        } else {
            self.selection = None;
        }
    }

    fn move_selection(&mut self, dir: i32) {
        self.sync_scrollback();
        let ids = self.scrollback.interactive_targets();
        if ids.is_empty() {
            self.selection = None;
            return;
        }
        let next = match self
            .selection
            .and_then(|id| ids.iter().position(|item| *item == id))
        {
            Some(idx) => {
                let n = ids.len() as i32;
                ids[(idx as i32 + dir).clamp(0, n - 1) as usize]
            }
            None if dir >= 0 => ids[0],
            None => ids[ids.len() - 1],
        };
        self.select_target(next);
    }

    fn select_target(&mut self, target: InteractionTarget) {
        self.selection = Some(target);
        self.leave_follow_for_selection();
        self.reveal(target);
    }

    fn leave_follow_for_selection(&mut self) {
        self.sync_scrollback();
        let page = self.page.max(1) as usize;
        let visible = if self.follow {
            self.scrollback.follow_offset(page)
        } else {
            self.scroll
        };
        if self.follow {
            self.seen_revision = self.transcript.content_revision();
            self.new_output = false;
        }
        self.follow = false;
        let max = self.last_total.saturating_sub(self.page.max(1) as usize);
        self.scroll = visible.min(max);
        self.anchor = self.scrollback.anchor_at(self.scroll);
    }

    fn reveal(&mut self, target: InteractionTarget) {
        self.sync_scrollback();
        let Some((start, len)) = self.scrollback.target_span(target) else {
            return;
        };
        let page = self.page.max(1) as usize;
        let visible = if self.follow {
            self.scrollback.follow_offset(page)
        } else {
            self.scroll
        };
        let end = start.saturating_add(len);
        let visible_end = visible.saturating_add(page);
        let next = if start < visible {
            start
        } else if end > visible_end {
            if len <= page {
                end.saturating_sub(page)
            } else {
                start
            }
        } else {
            return;
        };
        // Selecting a block owns the viewport even when it sits at max scroll.
        self.follow = false;
        let max = self.scrollback.total_lines().saturating_sub(page);
        self.scroll = next.min(max);
        self.anchor = self.scrollback.anchor_at(self.scroll);
    }

    fn scroll_to_top(&mut self) {
        self.leave_bottom_at(0);
    }

    fn return_to_bottom(&mut self) {
        self.follow = true;
        self.new_output = false;
        self.anchor = None;
    }

    fn jump_user(&mut self, dir: i32) {
        self.sync_scrollback();
        let users = self.scrollback.user_line_starts();
        if users.is_empty() {
            return;
        }
        let current = self.scroll;
        let target = if dir < 0 {
            users
                .iter()
                .rev()
                .find(|(_, start)| *start < current)
                .or_else(|| users.first())
        } else {
            users
                .iter()
                .find(|(_, start)| *start > current)
                .or_else(|| users.last())
        };
        let Some((id, start)) = target else {
            return;
        };
        let id = *id;
        let max = self
            .scrollback
            .total_lines()
            .saturating_sub(self.page.max(1) as usize);
        if *start >= max {
            self.return_to_bottom();
        } else {
            self.leave_bottom_at(*start);
        }
        self.selection = Some(InteractionTarget::Member(id));
        if !self.follow {
            self.reveal(InteractionTarget::Member(id));
        }
    }

    fn leave_bottom_at(&mut self, scroll: usize) {
        self.sync_scrollback();
        if self.follow {
            self.seen_revision = self.transcript.content_revision();
            self.new_output = false;
        }
        self.follow = false;
        let max = self.last_total.saturating_sub(self.page.max(1) as usize);
        self.scroll = scroll.min(max);
        if self.page > 0 && self.scroll >= max {
            self.return_to_bottom();
        } else {
            self.anchor = self.scrollback.anchor_at(self.scroll);
        }
    }

    fn note_new_output(&mut self) {
        if !self.follow && self.transcript.content_revision() > self.seen_revision {
            self.new_output = true;
        }
    }

    pub(crate) fn scroll_by(&mut self, delta: i32) {
        self.sync_scrollback();
        let max = self.last_total.saturating_sub(self.page.max(1) as usize);
        if delta < 0 {
            if self.follow {
                self.seen_revision = self.transcript.content_revision();
                self.new_output = false;
                self.follow = false;
                self.scroll = max;
            }
            self.scroll = self.scroll.saturating_sub((-delta) as usize);
            self.anchor = self.scrollback.anchor_at(self.scroll);
        } else {
            if self.follow {
                return;
            }
            self.scroll = (self.scroll + delta as usize).min(max);
            if self.scroll >= max {
                self.return_to_bottom();
            } else {
                self.anchor = self.scrollback.anchor_at(self.scroll);
            }
        }
    }

    #[cfg(test)]
    fn test_backend(&self) -> &TestBackend {
        match &self.terminal {
            TuiTerminal::Test(t) => t.backend(),
            TuiTerminal::Crossterm(_) => panic!("expected TestBackend"),
        }
    }

    #[cfg(test)]
    fn test_backend_mut(&mut self) -> &mut TestBackend {
        match &mut self.terminal {
            TuiTerminal::Test(t) => t.backend_mut(),
            TuiTerminal::Crossterm(_) => panic!("expected TestBackend"),
        }
    }

    fn begin_queue_edit(&mut self, prompt_id: String) -> bool {
        let Some(row) = self.queued.iter().find(|row| row.prompt_id == prompt_id) else {
            return false;
        };
        if protocol::validate_image_spans(&row.text, &row.image_spans).is_err() {
            self.toast(
                "image attachment state invalid",
                Duration::from_secs(2),
                ToastKind::Danger,
            );
            return false;
        }
        let original = row.text.clone();
        let draft = ComposerDraft {
            text: row.text.clone(),
            image_spans: row.image_spans.clone(),
        };
        let stash = if let Some(session) = self.editing_queue.as_ref() {
            session.stash.clone()
        } else if self.input.is_empty() {
            None
        } else {
            Some(self.input_draft())
        };
        self.set_input_draft(&draft);
        self.editing_queue = Some(QueueEditSession {
            prompt_id,
            original,
            stash,
        });
        true
    }

    fn restore_queue_edit_stash(&mut self) {
        let Some(stash) = self
            .editing_queue
            .as_ref()
            .map(|session| session.stash.clone())
        else {
            return;
        };
        match stash {
            Some(draft) => self.set_input_draft(&draft),
            None => self.clear_input(),
        }
        self.cancel_esc_arm();
    }

    fn finish_queue_edit(&mut self, then: QueueEditThen) -> Option<InputEvent> {
        let draft = self.input_draft();
        if draft.text.trim().is_empty() {
            return None;
        }
        if protocol::validate_image_spans(&draft.text, &draft.image_spans).is_err() {
            self.toast(
                "image attachment state invalid",
                Duration::from_secs(2),
                ToastKind::Danger,
            );
            return None;
        }
        self.restore_queue_edit_stash();
        let session = self.editing_queue.take()?;
        Some(InputEvent::QueueEdit {
            prompt_id: session.prompt_id,
            text: draft.text,
            image_spans: draft.image_spans,
            then,
        })
    }

    fn running_queue_head(&self) -> Option<String> {
        if self.transcript.running_prompt_id().is_none() || self.queued.is_empty() {
            return None;
        }
        Some(self.queued[0].prompt_id.clone())
    }

    fn submit_composer_or_queue_edit(&mut self) -> Option<InputEvent> {
        if self.editing_queue.is_some() && !self.slash_card_open() && !self.mention_card_open() {
            return self.finish_queue_edit(QueueEditThen::None);
        }
        self.composer_submit_event()
    }

    fn composer_submit_event(&mut self) -> Option<InputEvent> {
        let head =
            if self.editing_queue.is_none() && !self.slash_card_open() && !self.mention_card_open()
            {
                self.running_queue_head()
            } else {
                None
            };
        let submission = self.input.take_submission();
        self.note_composer_replaced();
        let submission = submission?;
        if submission.text.trim().is_empty() && submission.image_spans.is_empty() {
            return head.map(InputEvent::QueueSendNow);
        }
        if is_new_command(&submission.text) {
            self.restore_queue_edit_stash();
            self.editing_queue = None;
        }
        if submission.image_spans.is_empty() {
            Some(InputEvent::Line(submission.text))
        } else {
            Some(InputEvent::ComposerSubmit(submission))
        }
    }
}

fn queue_line_is_item(line: &Line<'_>) -> bool {
    line.spans
        .iter()
        .find_map(|span| span.content.chars().next())
        == Some('│')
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

impl SessionView for TuiView {
    fn echo_user(&mut self, text: &str) {
        self.return_to_bottom();
        self.transcript.echo_user(text, Local::now());
        self.dirty = true;
    }

    fn echo_skill_user(&mut self, prompt_id: &str, name: &str, original_input: &str) {
        self.return_to_bottom();
        self.transcript
            .echo_skill_user(prompt_id, name, original_input, Local::now());
        self.dirty = true;
    }

    fn begin_turn(&mut self) {
        let now = Instant::now();
        self.transcript.begin_turn(now);
        self.turn_status.begin_turn(now);
        self.dirty = true;
    }

    fn apply_event(&mut self, event: &SessionEvent) {
        if let SessionEvent::Notice { text } = event {
            self.toast(text, Duration::from_secs(2), ToastKind::Info);
            return;
        }
        if let SessionEvent::TodosUpdated {
            items, generation, ..
        } = event
        {
            if *generation > self.todo_generation {
                self.todo_generation = *generation;
                self.todos = items.clone();
                self.todo_scroll = clamp_todo_scroll(self.todos.len(), self.todo_scroll);
            }
        }
        let now = Instant::now();
        if matches!(
            event,
            SessionEvent::Error { .. } | SessionEvent::TurnEnded { .. }
        ) && self.permission.is_some()
        {
            permission_overlay::clear_state(self);
            self.transcript.permission_resolved(false);
        }
        self.turn_status.apply_event(event, now);
        if let SessionEvent::Usage { used_tokens } = event {
            self.used_tokens = Some(*used_tokens);
        }
        self.transcript
            .apply_event(event, Local::now(), Instant::now());
        self.note_new_output();
        self.dirty = true;
    }

    fn system(&mut self, text: &str, kind: SystemKind) {
        self.transcript.system(text, kind);
        self.note_new_output();
        self.dirty = true;
    }

    fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
        self.cancel_esc_arm();
        if ask.is_some() {
            self.overlays.help = None;
            self.overlays.settings = None;
            self.overlays.copy = None;
            self.overlays.status = None;
            self.overlays.model = None;
            self.overlays.rename = None;
            self.overlays.yield_queue();
        }
        permission_overlay::clear_state(self);
        match ask {
            Some((name, summary)) => {
                self.transcript.set_permission_ask(name, summary);
                self.note_new_output();
                self.permission = Some(PermissionCardState::new(name, summary));
                self.last_permission_click = None;
                self.turn_status
                    .set_permission_waiting(true, Instant::now());
            }
            None => {
                self.turn_status
                    .set_permission_waiting(false, Instant::now());
                self.restore_queue_if_pending();
            }
        }
        self.dirty = true;
    }

    fn set_permission_preview(&mut self, name: &str, preview: &tools::PermissionPreview) {
        self.cancel_esc_arm();
        self.overlays.help = None;
        self.overlays.settings = None;
        self.overlays.copy = None;
        self.overlays.status = None;
        self.overlays.model = None;
        self.overlays.rename = None;
        self.overlays.yield_queue();
        permission_overlay::clear_state(self);
        self.transcript.set_permission_preview(name, preview);
        let mut state = PermissionCardState::new(name, &preview.summary);
        state.command = match &preview.display {
            Some(tools::ToolDisplayData::Execute(display)) => Some(display.command.clone()),
            Some(tools::ToolDisplayData::Mcp(mcp)) if !mcp.arguments_preview.is_empty() => {
                Some(mcp.arguments_preview.clone())
            }
            _ => None,
        };
        if let Some(tools::ToolDisplayData::Edit(edit)) = &preview.display {
            state.edit_preview = true;
            state.summary = format!(
                "Allow Edit to {}?\nWaiting for approval — changes have not been applied.",
                tools::workspace_display_path(&self.cwd, &edit.path)
            );
        }
        self.permission = Some(state);
        self.note_new_output();
        self.turn_status
            .set_permission_waiting(true, Instant::now());
        self.dirty = true;
    }

    fn permission_resolved(&mut self, allowed: bool) {
        self.transcript.permission_resolved(allowed);
        self.note_new_output();
        permission_overlay::clear_state(self);
        self.turn_status
            .set_permission_waiting(false, Instant::now());
        self.restore_queue_if_pending();
        self.dirty = true;
    }

    fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool) {
        self.bypass = bypass;
        self.accept_edits = accept_edits;
        self.dirty = true;
    }

    fn set_follow_up_behavior(&mut self, behavior: FollowUpBehavior) {
        self.steer = behavior == FollowUpBehavior::Steer;
        self.dirty = true;
    }

    fn set_theme(&mut self, theme: ThemePreference) {
        self.theme = theme;
        self.dirty = true;
    }

    fn set_run_edit_cards(&mut self, cards: RunEditCards) {
        self.run_edit = cards;
        self.transcript.set_run_edit_cards(cards);
        self.dirty = true;
    }

    fn set_cancelling(&mut self) {
        self.turn_status.set_cancelling(Instant::now());
        self.dirty = true;
    }

    fn set_queue(&mut self, queue: &PromptQueueView) {
        let previous_ids: Vec<String> = self
            .queued
            .iter()
            .map(|row| row.prompt_id.clone())
            .collect();
        let prev_selected = self.overlays.queue.as_ref().map(|pane| pane.selected);
        let prev_len = self.overlays.queue_prev_len;
        self.queued = queue.queued.clone();
        let new_len = self.queued.len();
        if new_len == 0 {
            self.overlays.hide_queue();
        } else if self.overlays.queue.is_some() {
            let prev_len = self.overlays.queue_prev_len;
            if let Some(pane) = self.overlays.queue.as_mut() {
                pane.selected = pane.selected.min(new_len - 1);
                if new_len > prev_len {
                    pane.selected = newest_queued_index(&previous_ids, &self.queued);
                }
            }
            self.overlays.queue_prev_len = new_len;
        } else if (self.overlays.queue_prev_len == 0 || new_len > self.overlays.queue_prev_len)
            && !self.card_slot_occupied()
        {
            self.auto_show_unfocused_queue();
        } else {
            self.overlays.queue_prev_len = new_len;
        }
        self.transcript
            .set_running_prompt_id(queue.running_prompt_id.clone());
        if let Some(session) = self.editing_queue.as_ref() {
            let id = session.prompt_id.as_str();
            if queue.queued.iter().any(|row| row.prompt_id == id) {
                if let Some(pane) = self.overlays.queue.as_mut() {
                    if let Some(idx) = queue.queued.iter().position(|row| row.prompt_id == id) {
                        pane.selected = idx;
                    }
                }
            } else if queue.running_prompt_id.as_deref() == Some(id) {
                self.restore_queue_edit_stash();
                self.editing_queue = None;
            } else {
                self.restore_queue_edit_stash();
                self.editing_queue = None;
                self.toast(
                    "queued prompt is no longer in the queue",
                    Duration::from_secs(2),
                    ToastKind::Info,
                );
            }
        }
        let selected_now = self.overlays.queue.as_ref().map(|pane| pane.selected);
        // A non-tail delete keeps the same index. Length is what says the row changed.
        if new_len > 0 && (new_len != prev_len || selected_now != prev_selected) {
            self.overlays.reveal_queue();
        }
        self.dirty = true;
    }

    fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
        self.dirty = true;
    }

    fn set_header(&mut self, branch: Option<&str>, cwd: &Path) {
        self.branch = branch.map(str::to_string);
        self.cwd = cwd.to_path_buf();
        self.transcript.set_cwd(cwd);
        self.cwd_disp = shorten_cwd(cwd, dirs::home_dir().as_deref());
        self.dirty = true;
    }

    fn set_context_window(&mut self, window: u64) {
        self.context_window = window;
        self.dirty = true;
    }

    fn set_auto_compact_threshold_percent(&mut self, percent: u8) {
        self.auto_compact_threshold_percent = percent;
        self.dirty = true;
    }

    fn clear_todos(&mut self) {
        TuiView::clear_todos(self);
    }

    fn replace_items(&mut self, items: &[ConversationItem]) {
        self.transcript.replace_items(items);
        self.activity_state.clear();
        self.activity_units.clear();
        self.session_epoch = self.session_epoch.saturating_add(1);
        self.return_to_bottom();
        self.selection = None;
        self.text_selection = None;
        self.header_hits.clear();
        self.body_hits.clear();
        self.anchor = None;
        self.dirty = true;
    }

    fn reset_usage(&mut self) {
        self.used_tokens = None;
        self.dirty = true;
    }

    fn frame_interval(&self) -> Duration {
        Duration::from_millis(16)
    }

    fn needs_frame(&self) -> bool {
        self.dirty
            || self.tool_animation_active()
            || self.turn_status.animation_active()
            || self.toast.is_some()
            || self.copy_in_flight > 0
            || self.paste_in_flight > 0
    }

    fn tick(&mut self, now: Instant) {
        self.drain_copy_results();
        self.drain_paste_results();
        if self.toast.as_ref().is_some_and(|toast| now >= toast.until) {
            self.toast = None;
            self.dirty = true;
        }
        let tool_animate = self.tool_animation_active()
            && now.saturating_duration_since(self.last_animation_frame) >= TOOL_ANIMATION_INTERVAL;
        if tool_animate {
            self.animation_tick = (self.animation_tick + 1) % TOOL_ANIMATION_STEPS;
            self.last_animation_frame = now;
        }
        let status_animate = self.turn_status.advance(now);
        if self.dirty || tool_animate || status_animate {
            let _ = self.draw_at(now);
        }
    }

    fn input_is_empty(&self) -> bool {
        self.input.is_empty()
    }

    fn input_text(&self) -> String {
        self.input.buffer().to_string()
    }

    fn clear_input(&mut self) {
        self.cancel_esc_arm();
        self.input.clear();
        self.note_composer_replaced();
        self.sync_mention_list();
        self.dirty = true;
    }

    fn set_input(&mut self, text: &str) {
        self.cancel_esc_arm();
        self.input.set_text(text);
        self.note_composer_replaced();
        self.focus = Focus::Input;
        self.sync_mention_list();
        self.dirty = true;
    }

    fn take_input(&mut self) -> Option<String> {
        self.cancel_esc_arm();
        if !self.input.image_spans().is_empty() {
            return None;
        }
        let text = self.input.submit();
        self.note_composer_replaced();
        self.sync_mention_list();
        self.dirty = true;
        text
    }

    fn input_draft(&self) -> ComposerDraft {
        let (text, image_spans) = self.input.materialized_draft();
        ComposerDraft { text, image_spans }
    }

    fn set_input_draft(&mut self, draft: &ComposerDraft) {
        self.cancel_esc_arm();
        self.input.restore_draft(&draft.text, &draft.image_spans);
        self.note_composer_replaced();
        self.focus = Focus::Input;
        self.sync_mention_list();
        self.dirty = true;
    }

    fn take_input_submission(&mut self) -> Option<Submission> {
        self.cancel_esc_arm();
        let composer_was_empty =
            self.input.buffer().is_empty() && self.input.image_spans().is_empty();
        let had_parked = self.input.has_pending_continuation();
        let submission = self.input.take_submission();
        let empty_noop = submission.is_none() && composer_was_empty && !had_parked;
        if !empty_noop {
            self.note_composer_replaced();
            self.sync_mention_list();
            self.dirty = true;
        }
        submission
    }

    fn set_ui_operation(&mut self, operation: Option<UiOperation>) {
        if operation.is_some() {
            self.turn_status.clear_cancelling();
        }
        self.turn_status.set_ui_operation(operation, Instant::now());
        self.dirty = true;
    }

    fn set_session_image_store(
        &mut self,
        session_id: &str,
        store: Option<Arc<chat::SessionImageStore>>,
    ) {
        self.install_session_image_store(session_id, store);
    }

    fn set_session_replace_pending(&mut self, pending: bool) {
        self.replace_pending = pending;
        self.dirty = true;
    }

    fn toast(&mut self, text: &str, duration: Duration, kind: ToastKind) {
        self.toast = Some(Toast {
            text: text.to_string(),
            until: Instant::now() + duration,
            kind,
        });
        self.dirty = true;
    }

    fn hosts_overlays(&self) -> bool {
        true
    }

    fn overlay_open(&self, kind: OverlayKind) -> bool {
        self.overlays.is_open(kind)
    }

    fn overlay(&mut self, cmd: OverlayCommand) -> OverlayAck {
        match cmd {
            OverlayCommand::Open(open) => match open {
                OverlayOpen::Help { session_id } => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Help { session_id });
                    self.dismiss_peer_modals(OverlayKind::Help);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Resume { entries } => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Resume { entries });
                    self.dismiss_peer_modals(OverlayKind::Resume);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Mcps { servers } => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Mcps { servers });
                    self.dismiss_peer_modals(OverlayKind::Mcps);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Skills { items } => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Skills { items });
                    self.dismiss_peer_modals(OverlayKind::Skills);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Copy { items } => {
                    self.cancel_esc_arm();
                    if items.is_empty() {
                        self.toast(
                            "no assistant reply to copy",
                            Duration::from_secs(2),
                            ToastKind::Info,
                        );
                        self.overlays.close(OverlayKind::Copy);
                        self.focus = Focus::Input;
                        self.dirty = true;
                        OverlayAck::Hosted
                    } else {
                        self.dismiss_peer_modals(OverlayKind::Copy);
                        let ack = self.overlays.open(OverlayOpen::Copy { items });
                        self.focus = Focus::Input;
                        self.dirty = true;
                        ack
                    }
                }
                OverlayOpen::Status { lines } => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Status);
                    let ack = self.overlays.open(OverlayOpen::Status { lines });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Model { current, entries } => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Model);
                    let ack = self.overlays.open(OverlayOpen::Model { current, entries });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Rename { initial } => {
                    self.cancel_esc_arm();
                    self.dismiss_peer_modals(OverlayKind::Rename);
                    let ack = self.overlays.open(OverlayOpen::Rename { initial });
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Queue => {
                    self.cancel_esc_arm();
                    if self.queued.is_empty() {
                        self.focus = Focus::Input;
                        self.dirty = true;
                        OverlayAck::Hosted
                    } else {
                        let creating = self.overlays.queue.is_none();
                        self.dismiss_peer_modals(OverlayKind::Queue);
                        let ack = self.overlays.open(OverlayOpen::Queue);
                        if creating {
                            if let Some(pane) = self.overlays.queue.as_mut() {
                                pane.selected = self.queued.len().saturating_sub(1);
                            }
                        }
                        self.focus = Focus::Input;
                        self.dirty = true;
                        ack
                    }
                }
                OverlayOpen::RewindPicker { points } => {
                    self.cancel_esc_arm();
                    if !points.is_empty() {
                        self.dismiss_rewind_delete_card_peers();
                    }
                    let ack = self.overlays.open(OverlayOpen::RewindPicker { points });
                    self.dirty = true;
                    ack
                }
                OverlayOpen::RewindConfirm { target, preview } => {
                    self.cancel_esc_arm();
                    self.dismiss_rewind_delete_card_peers();
                    let ack = self
                        .overlays
                        .open(OverlayOpen::RewindConfirm { target, preview });
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Delete => {
                    self.cancel_esc_arm();
                    self.dismiss_rewind_delete_card_peers();
                    let ack = self.overlays.open(OverlayOpen::Delete);
                    self.dirty = true;
                    ack
                }
                OverlayOpen::Settings { snapshot } => {
                    self.cancel_esc_arm();
                    let ack = self.overlays.open(OverlayOpen::Settings { snapshot });
                    self.dismiss_peer_modals(OverlayKind::Settings);
                    self.focus = Focus::Input;
                    self.dirty = true;
                    ack
                }
            },
            OverlayCommand::Refresh(refresh) => {
                let hosted = match &refresh {
                    OverlayRefresh::Mcps { .. } => self.overlays.mcps.is_some(),
                    OverlayRefresh::Skills { .. } => self.overlays.skills.is_some(),
                    OverlayRefresh::Resume { .. } => self.overlays.resume.is_some(),
                    OverlayRefresh::Settings { .. } => self.overlays.settings.is_some(),
                };
                if !hosted {
                    return OverlayAck::Hosted;
                }
                self.cancel_esc_arm();
                let page_step = self.overlay_page_step();
                let ctx = OverlayCtx {
                    width: self.width,
                    height: self.height,
                    page_step,
                    queued: &self.queued,
                    cwd: &self.cwd,
                };
                let ack = self.overlays.refresh(refresh, ctx);
                self.focus = Focus::Input;
                self.dirty = true;
                ack
            }
            OverlayCommand::Close(kind) => {
                match kind {
                    OverlayKind::Help => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Help);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Resume => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Resume);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Mcps => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Mcps);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Skills => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Skills);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Copy => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Copy);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Status => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Status);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Model => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Model);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Rename => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Rename);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Queue => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Queue);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                    OverlayKind::Rewind => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Rewind);
                        self.dirty = true;
                    }
                    OverlayKind::Delete => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Delete);
                        self.dirty = true;
                    }
                    OverlayKind::Settings => {
                        self.cancel_esc_arm();
                        self.overlays.close(OverlayKind::Settings);
                        self.focus = Focus::Input;
                        self.dirty = true;
                    }
                }
                if kind != OverlayKind::Queue {
                    self.sync_queue_card_slot();
                }
                OverlayAck::Hosted
            }
            OverlayCommand::CloseAll => {
                self.cancel_esc_arm();
                self.overlays.close_all();
                self.focus = Focus::Input;
                self.dirty = true;
                OverlayAck::Hosted
            }
        }
    }

    fn set_skill_slash_entries(&mut self, entries: &[SkillSlashEntry]) {
        self.skill_slash = entries.to_vec();
        self.input.set_skill_slash_entries(entries);
        self.dirty = true;
    }
}

impl Drop for TuiView {
    fn drop(&mut self) {
        if !self.entered {
            return;
        }
        self.entered = false;
        restore_terminal();
    }
}

fn mention_part_at(
    buffer: &str,
    chips: &[(usize, usize)],
    index: usize,
) -> Option<MentionChipPart> {
    let &(start, end) = chips.iter().find(|&&(s, e)| index >= s && index < e)?;
    let token = &buffer[start..end];
    let rel = index - start;
    let mut off = 0;
    for (piece, part) in mention_chip_parts(token) {
        let next = off + piece.len();
        if rel < next {
            return Some(part);
        }
        off = next;
    }
    None
}

fn mention_span_style(part: Option<MentionChipPart>) -> Style {
    match part {
        None => Style::default(),
        Some(MentionChipPart::At | MentionChipPart::RangeSep) => Style::default().fg(rgb(DIM)),
        Some(MentionChipPart::Path) => Style::default().fg(rgb(TOOL_PATH)),
        Some(MentionChipPart::Range) => Style::default().fg(rgb(TOOL_NUMBER)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputPaint {
    Plain,
    Mention(MentionChipPart),
    Slash,
    Image,
}

fn image_range_at(ranges: &[(usize, usize)], index: usize) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| index >= start && index < end)
}

fn input_paint_at(
    buffer: &str,
    chips: &[(usize, usize)],
    slash_cmd: Option<(usize, usize)>,
    image_ranges: &[(usize, usize)],
    index: usize,
) -> InputPaint {
    if image_range_at(image_ranges, index) {
        return InputPaint::Image;
    }
    if let Some(part) = mention_part_at(buffer, chips, index) {
        return InputPaint::Mention(part);
    }
    if slash_cmd.is_some_and(|(start, end)| index >= start && index < end) {
        return InputPaint::Slash;
    }
    InputPaint::Plain
}

fn input_paint_style(paint: InputPaint) -> Style {
    match paint {
        InputPaint::Plain => Style::default(),
        InputPaint::Mention(part) => mention_span_style(Some(part)),
        InputPaint::Slash => Style::default().fg(rgb(BRANCH)),
        InputPaint::Image => Style::default().fg(rgb(FG)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_input(
    buffer: &str,
    cursor: usize,
    inner_width: usize,
    max_rows: usize,
    ghost: &str,
    file_refs: &[(usize, usize)],
    slash_cmd: Option<(usize, usize)>,
    image_ranges: &[(usize, usize)],
) -> InputLayout {
    let inner_width = inner_width.max(1);
    let max_rows = max_rows.max(1);
    let prefix = if inner_width >= 2 { "› " } else { "" };
    let continuation = if inner_width >= 2 { "  " } else { "" };
    let prefix_width = UnicodeWidthStr::width(prefix);
    let content_width = inner_width.saturating_sub(prefix_width).max(1);
    let cursor = cursor.min(buffer.len());
    let chips = file_refs;

    let stops = input_cursor_stops(buffer, content_width);
    let &(.., row, _) = stops.last().expect("end cursor position");
    let mut rows: Vec<Vec<(String, InputPaint)>> = (0..=row)
        .map(|r| {
            vec![(
                if r == 0 { prefix } else { continuation }.to_string(),
                InputPaint::Plain,
            )]
        })
        .collect();
    for ((index, grapheme), &(_, row, col)) in buffer.grapheme_indices(true).zip(&stops) {
        if grapheme == "\n" {
            continue;
        }
        let text = if grapheme == "\t" {
            " ".repeat(input_grapheme_width(grapheme, col).min(content_width))
        } else if UnicodeWidthStr::width(grapheme) > content_width {
            "�".to_string()
        } else {
            grapheme.to_string()
        };
        push_input_span(
            &mut rows[row],
            text,
            input_paint_at(buffer, chips, slash_cmd, image_ranges, index),
        );
    }
    let (_, cursor_row, col) = stops
        .iter()
        .rev()
        .find(|(byte, _, _)| *byte <= cursor)
        .copied()
        .unwrap_or((0, 0, 0));
    let cursor_col = prefix_width + col;
    let start = cursor_row.saturating_sub(max_rows - 1);
    let end = (start + max_rows).min(rows.len());
    let show_ghost = !ghost.is_empty() && cursor == buffer.len();
    let last_row = row;
    let lines = rows[start..end]
        .iter()
        .enumerate()
        .map(|(index, spans)| {
            let abs_row = start + index;
            let mut line_spans: Vec<Span> = spans
                .iter()
                .filter(|(text, _)| !text.is_empty())
                .map(|(text, paint)| match paint {
                    InputPaint::Plain => Span::raw(text.clone()),
                    _ => Span::styled(text.clone(), input_paint_style(*paint)),
                })
                .collect();
            if show_ghost && abs_row == last_row {
                let used = spans
                    .iter()
                    .map(|(text, _)| UnicodeWidthStr::width(text.as_str()))
                    .sum::<usize>();
                let budget = inner_width.saturating_sub(used);
                if budget > 0 {
                    line_spans.push(Span::styled(
                        truncate_cols(ghost, budget),
                        Style::default().fg(rgb(DIM)),
                    ));
                }
            }
            if line_spans.is_empty() {
                Line::default()
            } else {
                Line::from(line_spans)
            }
        })
        .collect();

    InputLayout {
        lines,
        cursor_row: cursor_row.saturating_sub(start) as u16,
        cursor_col: cursor_col.min(inner_width.saturating_sub(1)) as u16,
    }
}

fn push_input_span(
    spans: &mut Vec<(String, InputPaint)>,
    text: impl Into<String>,
    paint: InputPaint,
) {
    let text = text.into();
    if text.is_empty() {
        return;
    }
    if let Some((existing, existing_paint)) = spans.last_mut() {
        if *existing_paint == paint {
            existing.push_str(&text);
            return;
        }
    }
    spans.push((text, paint));
}

fn is_new_command(line: &str) -> bool {
    let line = line.trim();
    line == "/new" || line.starts_with("/new ")
}

fn image_paste_key(key: &KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if !ctrl && !alt {
        return false;
    }
    matches!(key.code, KeyCode::Char('v' | 'V'))
}

fn ctrl_char(key: &KeyEvent, expected: char) -> bool {
    matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&expected))
        && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn has_edit_modifier(key: &KeyEvent) -> bool {
    key.modifiers.intersects(
        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
    )
}

fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

fn highlight_selected_line(mut line: Line<'static>, width: usize) -> Line<'static> {
    let used = line.width();
    if used < width {
        line.push_span(Span::raw(" ".repeat(width - used)));
    }
    line.patch_style(Style::default().bg(rgb(SELECT_BG)))
}

fn reset_bg() -> Color {
    match BG_RESET {
        None => Color::Reset,
        Some((r, g, b)) => Color::Rgb(r, g, b),
    }
}

fn paint_header(
    header: &str,
    branch: Option<&str>,
    used: Option<u64>,
    window: u64,
    threshold: u8,
) -> Line<'static> {
    let token_color = used.and_then(|used| token_usage_style(used, window, threshold));
    let token_text = used.map(|n| format!("{} / {}", fmt_tokens(n), fmt_tokens(window)));

    let mut spans = Vec::new();
    let mut rest = header;
    if let Some(name) = branch {
        let prefix = format!("[{name}]  ");
        if let Some(after) = rest.strip_prefix(&prefix) {
            spans.push(Span::styled(prefix, Style::default().fg(rgb(BRANCH))));
            rest = after;
        }
    }

    if let Some(tok) = token_text.as_deref() {
        if let Some(idx) = rest.rfind(tok) {
            let before = &rest[..idx];
            let token = &rest[idx..idx + tok.len()];
            let after = &rest[idx + tok.len()..];
            if !before.is_empty() {
                spans.push(Span::styled(
                    before.to_string(),
                    Style::default().fg(rgb(FG)),
                ));
            }
            spans.push(Span::styled(
                token.to_string(),
                Style::default().fg(rgb(token_color.unwrap_or(FG))),
            ));
            if !after.is_empty() {
                spans.push(Span::styled(
                    after.to_string(),
                    Style::default().fg(rgb(FG)),
                ));
            }
            return Line::from(spans);
        }
    }

    if !rest.is_empty() || spans.is_empty() {
        spans.push(Span::styled(rest.to_string(), Style::default().fg(rgb(FG))));
    }
    Line::from(spans)
}

fn permission_mode_range(footer: &str, mode: &str) -> Option<(usize, usize)> {
    if let Some(i) = footer.rfind(mode) {
        return Some((i, i + mode.len()));
    }
    let segment = footer.rsplit_once(" · ").map(|(_, s)| s).unwrap_or(footer);
    let stripped = segment.strip_suffix('\u{2026}')?;
    if stripped.is_empty() || !mode.starts_with(stripped) {
        return None;
    }
    let start = footer.len() - segment.len();
    Some((start, footer.len()))
}

fn paint_footer(footer: &str, bypass: bool, accept_edits: bool) -> Line<'static> {
    let dim = Style::default().fg(rgb(DIM));
    let accent = if bypass {
        Some(FAILED)
    } else if accept_edits {
        Some(WRITING)
    } else {
        None
    };
    let Some(accent) = accent else {
        return Line::from(Span::styled(footer.to_string(), dim));
    };
    let mode = super::permission_label(bypass, accept_edits);
    let Some((start, end)) = permission_mode_range(footer, mode) else {
        return Line::from(Span::styled(footer.to_string(), dim));
    };
    let mut spans = Vec::new();
    if start > 0 {
        spans.push(Span::styled(footer[..start].to_string(), dim));
    }
    spans.push(Span::styled(
        footer[start..end].to_string(),
        Style::default().fg(rgb(accent)),
    ));
    if end < footer.len() {
        spans.push(Span::styled(footer[end..].to_string(), dim));
    }
    Line::from(spans)
}

fn paint_toast(text: &str, kind: ToastKind) -> Line<'static> {
    let color = match kind {
        ToastKind::Info => BRANCH,
        ToastKind::Danger => FAILED,
        ToastKind::Permission => WRITING,
    };
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(rgb(color)),
    ))
}

pub(crate) fn compose_style(
    line: LineStyle,
    span: &SpanStyle,
    header: Option<HeaderPresentation>,
    selected: bool,
) -> Style {
    compose_style_with_theme(ThemePreference::Oscura, line, span, header, selected)
}

fn compose_style_with_theme(
    theme: ThemePreference,
    line: LineStyle,
    span: &SpanStyle,
    header: Option<HeaderPresentation>,
    selected: bool,
) -> Style {
    match header {
        Some(header) => compose_header_style(theme, line, span, header, selected),
        None => compose_body_style(theme, line, span),
    }
}

fn compose_header_style(
    theme: ThemePreference,
    line: LineStyle,
    span: &SpanStyle,
    header: HeaderPresentation,
    selected: bool,
) -> Style {
    if matches!(span.role, SpanRole::ToolFailed) {
        return compose_status_style(rgb(FAILED), span);
    }
    if matches!(span.role, SpanRole::ToolRunning) {
        return compose_status_style(rgb(RUNNING), span);
    }
    if header.status_diamond && span.role == SpanRole::ToolIndicator {
        if let LineStyle::ToolHeader(status) = line {
            let color = match status {
                ToolStatus::Ok if selected || header.expanded => rgb(ACCENT_SUCCESS),
                ToolStatus::Ok => dim_accent(theme, ACCENT_SUCCESS),
                ToolStatus::Failed if selected || header.expanded => rgb(ACCENT_ERROR),
                ToolStatus::Failed => dim_accent(theme, ACCENT_ERROR),
                ToolStatus::Running => rgb(RUNNING),
            };
            return compose_status_style(color, span);
        }
    }
    if !matches!(line, LineStyle::ToolHeader(_)) {
        let mut style = compose_body_style(theme, line, span);
        if span.role == SpanRole::ToolIndicator {
            style = style.fg(rgb(DIM));
        }
        return style;
    }
    let bright = selected
        || (header.expanded
            && (header.group || header.status_diamond || header.keep_expanded_bright));
    if !bright {
        let mut style = Style::default().fg(rgb(MUTED));
        if span.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        return style;
    }
    let mut style = compose_body_style(theme, line, span);
    if span.role == SpanRole::ToolIndicator || (header.group && span.role == SpanRole::Plain) {
        style = style.fg(rgb(FG)).add_modifier(Modifier::BOLD);
    } else if span.role == SpanRole::Plain {
        style = style.fg(rgb(FG));
        if span.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
    }
    style
}

fn compose_status_style(color: Color, span: &SpanStyle) -> Style {
    let mut style = Style::default().fg(color);
    if let Some(bg) = span.bg {
        style = style.bg(terminal_color(bg));
    }
    if span.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if span.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if span.underline {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if span.reverse {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style.remove_modifier(Modifier::DIM)
}

fn body_text_fg(theme: ThemePreference) -> Color {
    match theme {
        ThemePreference::Terminal => Color::Reset,
        ThemePreference::Oscura => rgb(FG),
    }
}

fn compose_body_style(theme: ThemePreference, line: LineStyle, span: &SpanStyle) -> Style {
    let text_fg = body_text_fg(theme);
    let mut style = match line {
        LineStyle::User => Style::default().fg(rgb(FG)).bg(rgb(USER_BG)),
        LineStyle::Heading => Style::default().fg(text_fg).add_modifier(Modifier::BOLD),
        LineStyle::ToolHeader(_) => Style::default().fg(rgb(FG)),
        LineStyle::ToolOutput => Style::default().fg(rgb(TOOL_OUTPUT)),
        LineStyle::System(SystemKind::Info) => Style::default().fg(rgb(DIM)),
        LineStyle::System(SystemKind::Error) => Style::default().fg(rgb(FAILED)),
        LineStyle::Plain => Style::default().fg(text_fg),
    };
    match span.role {
        SpanRole::InlineCode | SpanRole::CodeBlock => {
            style = style.fg(rgb(BRANCH));
        }
        SpanRole::ToolPath => {
            style = style.fg(rgb(TOOL_PATH));
        }
        SpanRole::ToolPrompt | SpanRole::ToolAuxiliary => {
            style = style.fg(rgb(DIM));
        }
        SpanRole::ToolDiffMeta => {
            style = style.fg(rgb(DIFF_META));
        }
        SpanRole::ToolDiffHunk => {
            style = style.fg(rgb(DIFF_HUNK));
        }
        SpanRole::ToolDiffInsert => {
            style = style.fg(rgb(DIFF_INSERT));
        }
        SpanRole::ToolDiffDelete => {
            style = style.fg(rgb(DIFF_DELETE));
        }
        SpanRole::ToolNumber | SpanRole::ToolMatch => {
            style = style.fg(rgb(TOOL_NUMBER));
        }
        SpanRole::ToolCommand => {
            style = style.fg(rgb(RUNNING));
        }
        SpanRole::ToolString => {
            style = style.fg(rgb(WRITING));
        }
        SpanRole::ToolVariable => {
            style = style.fg(rgb(BRANCH));
        }
        SpanRole::ToolRunning => {
            style = style.fg(rgb(RUNNING));
        }
        SpanRole::ToolFailed => {
            style = style.fg(rgb(FAILED));
        }
        SpanRole::ToolArgument
        | SpanRole::ToolOperator
        | SpanRole::Link
        | SpanRole::Plain
        | SpanRole::ToolIndicator
        | SpanRole::StreamingCursor
        | SpanRole::StreamingTail => {}
    }
    if let Some(fg) = span.fg {
        style = style.fg(terminal_color(fg));
    }
    if let Some(bg) = span.bg {
        style = style.bg(terminal_color(bg));
    }
    if span.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if span.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if span.underline || span.role == SpanRole::Link {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if span.reverse {
        style = style.add_modifier(Modifier::REVERSED);
    }
    if span.dim {
        style = style.add_modifier(Modifier::DIM);
    }
    style
}

fn terminal_color(color: TerminalColor) -> Color {
    match color {
        TerminalColor::Indexed(index) => Color::Indexed(index),
        TerminalColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn paint_entry_line(
    line: PaintedLine,
    width: usize,
    animation_tick: u64,
    status_tick: u64,
    streaming_reply: bool,
    selected: bool,
    theme: ThemePreference,
) -> Line<'static> {
    let frame = line.frame;
    let background = line.background;
    if matches!(line.style, LineStyle::User) {
        return paint_user_line(line, width);
    }
    let header = line.header;
    let line_style = line.style;
    let running_wave = matches!(line_style, LineStyle::ToolHeader(ToolStatus::Running))
        && header.is_some_and(|header| selected || header.status_diamond);
    let mut spans: Vec<Span> = line
        .spans
        .into_iter()
        .map(|span| {
            let text = if span.style.role == SpanRole::ToolIndicator {
                selection_indicator_glyph(header).to_string()
            } else {
                span.text
            };
            let mut style =
                compose_style_with_theme(theme, line_style, &span.style, header, selected);
            if streaming_reply && span.style.role == SpanRole::StreamingCursor {
                style = style.fg(rgb(FG)).bg(cursor_pulse_bg(theme, status_tick));
            } else if streaming_reply && span.style.role == SpanRole::StreamingTail {
                let num = cursor_pulse_intensity(status_tick);
                let peak = (
                    blend_channel(BACKGROUND.0, RUNNING.0, 55, 100),
                    blend_channel(BACKGROUND.1, RUNNING.1, 55, 100),
                    blend_channel(BACKGROUND.2, RUNNING.2, 55, 100),
                );
                style = style.fg(Color::Rgb(
                    blend_channel(FG.0, peak.0, num, 256),
                    blend_channel(FG.1, peak.1, num, 256),
                    blend_channel(FG.2, peak.2, num, 256),
                ));
            }
            if running_wave
                && span.style.role != SpanRole::ToolFailed
                && matches!(
                    span.style.role,
                    SpanRole::ToolRunning | SpanRole::ToolIndicator
                )
            {
                style = style.fg(running_wave_color(animation_tick));
            }
            Span::styled(text, style)
        })
        .collect();
    if let Some(ts) = line.timestamp {
        spans.push(Span::styled(ts, Style::default().fg(rgb(DIM))));
    }
    let mut painted = Line::from(spans);
    painted.spans = apply_tool_frame(painted.spans, frame, animation_tick);
    painted.spans = apply_line_background(painted.spans, background, frame, width);
    pad_line_to_width(painted, width)
}

fn selection_indicator_glyph(header: Option<HeaderPresentation>) -> &'static str {
    match header {
        Some(header) if header.group => {
            if header.expanded {
                "⌄"
            } else {
                "›"
            }
        }
        _ => "◆",
    }
}

fn pad_line_to_width(mut line: Line<'static>, width: usize) -> Line<'static> {
    let used = line.width();
    if used < width {
        line.push_span(Span::raw(" ".repeat(width - used)));
    }
    line
}

fn follow_cue_label(new_output: bool) -> &'static str {
    if new_output {
        NEW_MESSAGES_CUE
    } else {
        JUMP_TO_BOTTOM_CUE
    }
}

fn centered_label_line(label: &str, width: usize, style: Style) -> Line<'static> {
    let text = truncate_cols(label, width);
    let used = UnicodeWidthStr::width(text.as_str());
    let left = width.saturating_sub(used) / 2;
    let mut line = Line::default();
    if left > 0 {
        line.push_span(Span::raw(" ".repeat(left)));
    }
    if !text.is_empty() {
        line.push_span(Span::styled(text, style));
    }
    pad_line_to_width(line, width)
}

fn apply_tool_frame(
    spans: Vec<Span<'static>>,
    frame: ToolFrame,
    _animation_tick: u64,
) -> Vec<Span<'static>> {
    let ToolFrame::Rail { indent, .. } = frame else {
        return spans;
    };
    let mut out = Vec::with_capacity(spans.len() + 2);
    out.push(Span::styled(
        "│".to_string(),
        Style::default().fg(rgb(FRAME)),
    ));
    if indent > 0 {
        out.push(Span::raw(" ".repeat(indent as usize)));
    }
    out.extend(spans);
    out
}

fn apply_line_background(
    mut spans: Vec<Span<'static>>,
    background: Option<ToolLineBg>,
    frame: ToolFrame,
    width: usize,
) -> Vec<Span<'static>> {
    let Some(background) = background else {
        return spans;
    };
    let color = rgb(match background {
        ToolLineBg::DiffInsert => DIFF_INSERT_BG,
        ToolLineBg::DiffDelete => DIFF_DELETE_BG,
    });
    let skip_rail = !matches!(frame, ToolFrame::None);
    for (index, span) in spans.iter_mut().enumerate() {
        if skip_rail && index == 0 {
            continue;
        }
        span.style = span.style.bg(color);
    }
    let used = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum::<usize>();
    if used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            Style::default().bg(color),
        ));
    }
    spans
}

fn render_text_selection(
    frame: &mut Frame<'_>,
    area: Rect,
    highlights: &[(usize, std::ops::Range<usize>)],
) {
    let buffer = frame.buffer_mut();
    for (row, columns) in highlights {
        let Ok(row) = u16::try_from(*row) else {
            continue;
        };
        if row >= area.height {
            continue;
        }
        let y = area.y.saturating_add(row);
        let start = columns.start.min(area.width as usize) as u16;
        let end = columns.end.min(area.width as usize) as u16;
        for column in start..end {
            buffer[(area.x.saturating_add(column), y)]
                .modifier
                .insert(Modifier::REVERSED);
        }
    }
}

#[allow(dead_code)]
fn paint_running_tool(text: String, animation_tick: u64) -> Line<'static> {
    let color = running_wave_color(animation_tick);
    let (body, suffix) = text
        .strip_suffix(" running")
        .map_or((text.as_str(), ""), |body| (body, " running"));
    let (bullet, body) = body
        .strip_prefix('◆')
        .map_or(("", body), |rest| ("◆", rest));
    let mut spans = Vec::with_capacity(3);
    if !bullet.is_empty() {
        spans.push(Span::styled(
            bullet.to_string(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::styled(body.to_string(), Style::default().fg(rgb(FG))));
    if !suffix.is_empty() {
        spans.push(Span::styled(suffix.to_string(), Style::default().fg(color)));
    }
    Line::from(spans)
}

fn dim_accent(theme: ThemePreference, accent: (u8, u8, u8)) -> Color {
    let base = match theme {
        ThemePreference::Oscura => ACCENT_BLEND_BG,
        ThemePreference::Terminal => (0, 0, 0),
    };
    Color::Rgb(
        dim_channel(base.0, accent.0),
        dim_channel(base.1, accent.1),
        dim_channel(base.2, accent.2),
    )
}

fn dim_channel(base: u8, original: u8) -> u8 {
    (base as f32 * 0.5 + original as f32 * 0.5).round() as u8
}

fn running_wave_color(animation_tick: u64) -> Color {
    wave_color(animation_tick, RUNNING)
}

fn wave_color(animation_tick: u64, accent: (u8, u8, u8)) -> Color {
    let phase = animation_tick % TOOL_ANIMATION_STEPS;
    let half = TOOL_ANIMATION_STEPS / 2;
    let strength = if phase <= half {
        phase
    } else {
        TOOL_ANIMATION_STEPS - phase
    };
    Color::Rgb(
        blend_channel(DIM.0, accent.0, strength, half),
        blend_channel(DIM.1, accent.1, strength, half),
        blend_channel(DIM.2, accent.2, strength, half),
    )
}

fn blend_channel(from: u8, to: u8, numerator: u64, denominator: u64) -> u8 {
    let from = u64::from(from);
    let to = u64::from(to);
    ((from * (denominator - numerator) + to * numerator) / denominator) as u8
}

fn cursor_pulse_intensity(status_tick: u64) -> u64 {
    let t = (status_tick % 15) as f64 / 15.0;
    let intensity = 0.5 * (1.0 - (std::f64::consts::PI * 2.0 * t).cos());
    (intensity * 256.0).round().min(256.0) as u64
}

fn cursor_pulse_bg(theme: ThemePreference, status_tick: u64) -> Color {
    if theme == ThemePreference::Terminal {
        return Color::Reset;
    }
    let num = cursor_pulse_intensity(status_tick);
    let trough = (
        blend_channel(BACKGROUND.0, RUNNING.0, 15, 100),
        blend_channel(BACKGROUND.1, RUNNING.1, 15, 100),
        blend_channel(BACKGROUND.2, RUNNING.2, 15, 100),
    );
    let peak = (
        blend_channel(BACKGROUND.0, RUNNING.0, 55, 100),
        blend_channel(BACKGROUND.1, RUNNING.1, 55, 100),
        blend_channel(BACKGROUND.2, RUNNING.2, 55, 100),
    );
    Color::Rgb(
        blend_channel(trough.0, peak.0, num, 256),
        blend_channel(trough.1, peak.1, num, 256),
        blend_channel(trough.2, peak.2, num, 256),
    )
}

fn paint_user_line(line: PaintedLine, width: usize) -> Line<'static> {
    let dim = Style::default().fg(rgb(DIM)).bg(rgb(USER_BG));
    let mut used = 0usize;
    let mut spans = Vec::new();
    for span in line.spans {
        used += UnicodeWidthStr::width(span.text.as_str());
        let style = if span.style.role == SpanRole::ToolIndicator {
            Style::default()
                .fg(rgb(DIM))
                .bg(rgb(USER_BG))
                .add_modifier(Modifier::BOLD | Modifier::DIM)
        } else {
            compose_style(LineStyle::User, &span.style, None, false)
        };
        spans.push(Span::styled(span.text, style));
    }
    if let Some(ts) = line.timestamp {
        used += UnicodeWidthStr::width(ts.as_str());
        spans.push(Span::styled(ts, dim));
    }
    if used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            Style::default().bg(rgb(USER_BG)),
        ));
    }
    Line::from(spans)
}

#[allow(dead_code)]
fn paint_tool_status(text: String, suffix: &str, color: Color) -> Line<'static> {
    let (body, status) = text
        .strip_suffix(suffix)
        .map_or((text.as_str(), ""), |body| (body, suffix));
    let (label, summary) = body
        .split_once("  ")
        .map_or((body, ""), |(label, summary)| (label, summary));
    let mut spans = Vec::with_capacity(4);
    if color == rgb(OK) {
        let (marker, label) = label
            .strip_prefix('◆')
            .map_or(("", label), |label| ("◆", label));
        if !marker.is_empty() {
            spans.push(Span::styled(marker, Style::default().fg(rgb(DIM))));
        }
        if !label.is_empty() {
            spans.push(Span::styled(
                label.to_string(),
                Style::default().fg(rgb(FG)),
            ));
        }
    } else {
        spans.push(Span::styled(
            label.to_string(),
            Style::default().fg(rgb(FG)),
        ));
    }
    if !summary.is_empty() {
        spans.push(Span::styled(
            format!("  {summary}"),
            Style::default().fg(rgb(FG)),
        ));
    }
    if !status.is_empty() {
        spans.push(Span::styled(status.to_string(), Style::default().fg(color)));
    }
    Line::from(spans)
}

pub(crate) fn truncate_cols(text: &str, max_cols: usize) -> String {
    let mut out = String::new();
    let mut cols = 0usize;
    for c in text.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if cols.saturating_add(w) > max_cols {
            break;
        }
        out.push(c);
        cols = cols.saturating_add(w);
    }
    out
}

fn group_id_of(units: &[ActivityUnit], member: EntryId) -> Option<EntryId> {
    units.iter().find_map(|unit| match unit {
        ActivityUnit::Group(run) if run.members.contains(&member) => Some(run.group_id),
        _ => None,
    })
}

fn first_member_of(units: &[ActivityUnit], group_id: EntryId) -> Option<EntryId> {
    units.iter().find_map(|unit| match unit {
        ActivityUnit::Group(run) if run.group_id == group_id => run.members.first().copied(),
        _ => None,
    })
}

fn resolved_selection(
    selected: Option<InteractionTarget>,
    units: &[ActivityUnit],
    old_targets: &[InteractionTarget],
    new_targets: &[InteractionTarget],
) -> Option<InteractionTarget> {
    let target = selected?;
    if new_targets.contains(&target) {
        return Some(target);
    }
    if let InteractionTarget::Member(id) = target {
        if let Some(group_id) = group_id_of(units, id) {
            let header = InteractionTarget::GroupHeader(group_id);
            if new_targets.contains(&header) {
                return Some(header);
            }
        }
    }
    nearest_surviving_target(target, old_targets, new_targets)
}

fn nearest_surviving_target(
    lost: InteractionTarget,
    old_targets: &[InteractionTarget],
    new_targets: &[InteractionTarget],
) -> Option<InteractionTarget> {
    let old_idx = old_targets.iter().position(|target| *target == lost)?;
    let mut best: Option<(usize, bool, InteractionTarget)> = None;
    for (index, target) in old_targets.iter().enumerate() {
        if *target == lost || !new_targets.contains(target) {
            continue;
        }
        let dist = index.abs_diff(old_idx);
        let later = index > old_idx;
        let better = match best {
            None => true,
            Some((best_dist, best_later, _)) => {
                dist < best_dist || (dist == best_dist && later && !best_later)
            }
        };
        if better {
            best = Some((dist, later, *target));
        }
    }
    best.map(|(_, _, target)| target)
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        stdout(),
        DisableBracketedPaste,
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
mod tests {
    use super::super::clipboard::{
        Clipboard, FakeImageClipboard, GatedImageClipboard, MemoryClipboard, SlowClipboard,
    };
    use super::super::modal_window::MODAL_CHEVRON;
    use super::super::text_selection::SelectionJoiner;
    use super::*;
    use crate::config::ModelCatalogEntry;
    use crate::extensions_ui::SkillModalGroup;
    use crate::input::{parse_input, ParsedInput, SlashCommand};
    use crate::settings_menu::SettingId;
    use crate::tui::overlays::settings::sample_snapshot;
    use crate::tui::{can_start_interactive_tui, fmt_tokens, AnchorPoint};
    use crate::ui::{
        McpsOverlayRow, OverlayAck, OverlayCommand, OverlayKind, OverlayOpen, OverlayRefresh,
        RewindPick, SessionPickerEntry, SkillsOverlayItem,
    };
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use mcp::McpServerStatus;
    use protocol::InvocationOutcome;
    use ratatui::style::Modifier;
    use shell::QueuedKind;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::SystemTime;

    use crate::tui::test_support::{key, key_code, key_enter, key_mod};

    fn picker_entry(path: &str, title: &str, detail: &str) -> SessionPickerEntry {
        SessionPickerEntry {
            path: PathBuf::from(path),
            title: title.into(),
            detail: detail.into(),
            modified: std::time::SystemTime::UNIX_EPOCH,
            id: None,
            created_at: None,
            git_branch: None,
        }
    }

    #[test]
    fn tui_view_hosts_help_overlay_command() {
        use crate::ui::{OverlayAck, OverlayCommand, OverlayKind, OverlayOpen};

        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.hosts_overlays());
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "s".into()
            })),
            OverlayAck::Hosted
        );
        assert!(v.overlay_open(OverlayKind::Help));
        assert_eq!(
            v.overlay(OverlayCommand::Close(OverlayKind::Help)),
            OverlayAck::Hosted
        );
        assert!(!v.overlay_open(OverlayKind::Help));
    }

    #[test]
    fn edit_header_preserves_count_colors_in_terminal_paint() {
        let mut model = TranscriptModel::default();
        model.echo_user("edit", chrono::Local::now());
        let entry = TranscriptEntry::Tool {
            id: model.entries()[0].id(),
            call_id: Some("edit".into()),
            name: "search_replace".into(),
            summary: "/workspace/progress.md\n--- old\n+++ new".into(),
            output: String::new(),
            output_base_offset: 0,
            output_truncated: false,
            collapsed: true,
            status: ToolStatus::Ok,
            display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
                path: "/workspace/progress.md".into(),
                kind: tools::EditKind::Update,
                hunks: vec![],
                additions: 6,
                deletions: 1,
                line_count: None,
                preview: None,
            })),
        };
        let rows = crate::tui::render::render_entry_painted(&entry, 80);
        assert_eq!(rows.len(), 1);
        let line = paint_entry_line(
            rows.into_iter().next().unwrap(),
            80,
            0,
            0,
            false,
            true,
            ThemePreference::Oscura,
        );
        for (text, color) in [("+6", DIFF_INSERT), ("-1", DIFF_DELETE)] {
            let span = line
                .spans
                .iter()
                .find(|s| s.content == text)
                .expect("separate count span");
            assert_eq!(span.style.fg, Some(rgb(color)));
            assert!(span.style.bg.is_none());
        }
    }

    fn finish_view_tool(v: &mut TuiView, call_id: &str, name: &str, summary: &str) {
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: call_id.into(),
            name: name.into(),
            summary: summary.into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: call_id.into(),
            name: name.into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: summary.into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
    }

    fn view_read_display(path: &str, content: &str) -> tools::ToolDisplayData {
        tools::ToolDisplayData::Read(tools::ReadDisplay {
            path: path.into(),
            start_line: 1,
            total_lines: content.lines().count().max(1),
            content: content.into(),
            truncated: false,
        })
    }

    fn view_search_display(pattern: &str, hit: &str) -> tools::ToolDisplayData {
        tools::ToolDisplayData::Search(tools::SearchDisplay {
            pattern: pattern.into(),
            scope: "src".into(),
            truncated: false,
            groups: vec![tools::SearchGroup {
                path: "src/e2e.rs".into(),
                lines: vec![tools::SearchLine {
                    line_number: 1,
                    kind: tools::SearchLineKind::Match,
                    text: hit.into(),
                    matched_ranges: Vec::new(),
                }],
            }],
        })
    }

    fn view_edit_display(path: &str, inserted: &str) -> tools::ToolDisplayData {
        tools::ToolDisplayData::Edit(tools::EditDisplay {
            path: path.into(),
            kind: tools::EditKind::Update,
            hunks: vec![tools::DiffHunk {
                header: "@@ -1 +1 @@".into(),
                lines: vec![
                    tools::DiffLine {
                        old_line: Some(1),
                        new_line: None,
                        kind: tools::DiffLineKind::Delete,
                        text: "old-edit-body".into(),
                    },
                    tools::DiffLine {
                        old_line: None,
                        new_line: Some(1),
                        kind: tools::DiffLineKind::Insert,
                        text: inserted.into(),
                    },
                ],
            }],
            additions: 1,
            deletions: 1,
            line_count: None,
            preview: None,
        })
    }

    fn start_view_read(v: &mut TuiView, call_id: &str, path: &str, content: &str) {
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: call_id.into(),
            name: "read_file".into(),
            summary: path.into(),
            display: Some(view_read_display(path, content)),
        });
    }

    fn finish_view_read(v: &mut TuiView, call_id: &str, path: &str, content: &str) {
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: call_id.into(),
            name: "read_file".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: path.into(),
            preview: content.into(),
            preview_truncated: false,
            display: Some(view_read_display(path, content)),
        });
    }

    fn start_view_search(v: &mut TuiView, call_id: &str, pattern: &str, hit: &str) {
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: call_id.into(),
            name: "grep".into(),
            summary: pattern.into(),
            display: Some(view_search_display(pattern, hit)),
        });
    }

    fn finish_view_search(v: &mut TuiView, call_id: &str, pattern: &str, hit: &str) {
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: call_id.into(),
            name: "grep".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: pattern.into(),
            preview: String::new(),
            preview_truncated: false,
            display: Some(view_search_display(pattern, hit)),
        });
    }

    fn painted_texts(v: &TuiView) -> Vec<String> {
        v.scrollback
            .visible_painted(0, v.scrollback.total_lines())
            .into_iter()
            .map(|line| line.visual_text())
            .collect()
    }

    fn painted_has(v: &TuiView, needle: &str) -> bool {
        painted_texts(v).iter().any(|line| line.contains(needle))
    }

    fn tool_id(v: &TuiView, call_id: &str) -> EntryId {
        v.transcript
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::Tool {
                    id,
                    call_id: Some(id_text),
                    ..
                } if id_text == call_id => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing tool {call_id}"))
    }

    fn thought_id(v: &TuiView) -> EntryId {
        v.transcript
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::Thought { id, .. } => Some(*id),
                _ => None,
            })
            .expect("thought")
    }

    fn entry_id_of<F>(v: &TuiView, pred: F) -> EntryId
    where
        F: Fn(&TranscriptEntry) -> bool,
    {
        v.transcript
            .entries()
            .iter()
            .find(|e| pred(e))
            .map(TranscriptEntry::id)
            .expect("entry")
    }

    fn copy_painted_needle(v: &TuiView, needle: &str) -> String {
        let painted = v.scrollback.visible_painted(0, v.scrollback.total_lines());
        let index = painted
            .iter()
            .position(|line| line.visual_text().contains(needle))
            .unwrap_or_else(|| {
                let lines: Vec<_> = painted.iter().map(|line| line.visual_text()).collect();
                panic!("missing {needle:?} in {lines:?}")
            });
        let selectable = painted[index].selectable.as_ref().unwrap_or_else(|| {
            let lines: Vec<_> = painted
                .iter()
                .enumerate()
                .map(|(i, line)| {
                    format!(
                        "{i}: selectable={} {:?}",
                        line.selectable.is_some(),
                        line.visual_text()
                    )
                })
                .collect();
            panic!("line {index} is not copyable for {needle:?}: {lines:?}")
        });
        let start = v
            .scrollback
            .text_point(index, selectable.display_start, true)
            .expect("copy start");
        let end_col = selectable
            .display_start
            .saturating_add(UnicodeWidthStr::width(selectable.text.as_str()).saturating_sub(1));
        let end = v
            .scrollback
            .text_point(index, end_col, true)
            .expect("copy end");
        v.scrollback
            .selected_text(TextSelection {
                anchor: start,
                head: end,
            })
            .expect("selected text")
    }

    #[test]
    fn scrollback_navigation_skips_members_hidden_inside_read_group() {
        let mut v = TuiView::headless_for_test(80, 24);
        finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
        finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
        finish_view_tool(&mut v, "b1", "bash", "cargo test");
        v.sync_scrollback();
        let read_group = v.transcript.entries()[0].id();
        let bash = v.transcript.entries()[2].id();
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::GroupHeader(read_group));

        v.move_selection(1);

        assert_eq!(v.selection, Some(InteractionTarget::Member(bash)));
    }

    #[test]
    fn collapsing_group_header_does_not_collapse_members() {
        let mut v = TuiView::headless_for_test(80, 24);
        finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
        finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
        let first = v.transcript.entries()[0].id();
        let second = v.transcript.entries()[1].id();
        v.transcript.set_collapsed(second, false);
        v.sync_scrollback();
        v.activity_state.set_expanded(first, true);
        v.sync_scrollback();
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::GroupHeader(first));

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));

        assert!(!v.activity_state.expanded(first));
        assert!(matches!(
            v.transcript.entry(second),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn clicking_group_header_and_first_member_are_independent() {
        let clipboard = MemoryClipboard::new();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
        finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
        let first = v.transcript.entries()[0].id();
        let second = v.transcript.entries()[1].id();
        v.transcript.set_collapsed(first, false);
        v.transcript.set_collapsed(second, false);
        let _ = v.draw();
        assert!(
            v.activity_state.expanded(first),
            "expanded members keep the new group open"
        );

        let header_y = find_row(&v, "Read 2 files").expect("group header");
        let member_y = find_row(&v, "app.rs").expect("first member");
        assert_ne!(
            header_y, member_y,
            "header and first member are distinct rows"
        );

        let expanded = v.activity_state.expanded(first);
        assert!(v.handle_crossterm(mouse_down(2, header_y)).is_none());
        assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
        assert_eq!(
            v.activity_state.expanded(first),
            expanded,
            "mouse-down must not toggle the group"
        );
        assert!(v.handle_crossterm(mouse_up(2, header_y)).is_none());
        assert_eq!(
            v.activity_state.expanded(first),
            expanded,
            "first click on an unselected group header only selects"
        );
        assert!(v.handle_crossterm(mouse_down(2, header_y)).is_none());
        assert!(v.handle_crossterm(mouse_up(2, header_y)).is_none());
        assert!(!v.activity_state.expanded(first));
        assert!(matches!(
            v.transcript.entry(first),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ));
        assert!(matches!(
            v.transcript.entry(second),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ));

        let _ = v.draw();
        let header_y = find_row(&v, "Read 2 files").expect("collapsed group header");
        assert!(v.handle_crossterm(mouse_down(2, header_y)).is_none());
        assert!(v.handle_crossterm(mouse_up(2, header_y)).is_none());
        assert!(v.activity_state.expanded(first));

        let _ = v.draw();
        let member_y = find_row(&v, "app.rs").expect("first member after expand");
        assert!(v.handle_crossterm(mouse_down(2, member_y)).is_none());
        assert_eq!(v.selection, Some(InteractionTarget::Member(first)));
        assert!(v.activity_state.expanded(first));
        assert!(v.handle_crossterm(mouse_up(2, member_y)).is_none());
        assert!(
            v.activity_state.expanded(first),
            "member click must not fold the group"
        );
        assert!(
            matches!(
                v.transcript.entry(first),
                Some(TranscriptEntry::Tool {
                    collapsed: false,
                    ..
                })
            ),
            "first click on an unselected member header only selects"
        );
        assert!(v.handle_crossterm(mouse_down(2, member_y)).is_none());
        assert!(v.handle_crossterm(mouse_up(2, member_y)).is_none());
        assert!(
            v.activity_state.expanded(first),
            "folding a member must not fold the group"
        );
        assert!(matches!(
            v.transcript.entry(first),
            Some(TranscriptEntry::Tool {
                collapsed: true,
                ..
            })
        ));
        assert!(matches!(
            v.transcript.entry(second),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ));

        let _ = v.draw();
        let header_y = find_row(&v, "Read 2 files").expect("header after member click");
        assert!(v.handle_crossterm(mouse_down(2, header_y)).is_none());
        assert!(v.handle_crossterm(mouse_up(2, header_y)).is_none());
        assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
        assert!(
            v.activity_state.expanded(first),
            "selecting the group header must not toggle it"
        );
        let expanded = v.activity_state.expanded(first);
        let text_x = content_x(&v).saturating_add(2);
        assert!(v.handle_crossterm(mouse_down(text_x, header_y)).is_none());
        assert!(v
            .handle_crossterm(mouse_drag(text_x.saturating_add(16), header_y))
            .is_none());
        assert!(v
            .handle_crossterm(mouse_up(text_x.saturating_add(16), header_y))
            .is_none());
        assert_eq!(
            v.activity_state.expanded(first),
            expanded,
            "drag selection must not toggle the group"
        );
        wait_clipboard(&mut v, &clipboard, 1).await;
        let copied = clipboard.texts();
        assert_eq!(copied.len(), 1, "{copied:?}");
        assert!(
            copied[0].contains("Read 2 files"),
            "header copy should keep the visible label: {copied:?}"
        );
        assert!(
            !copied[0].contains('›') && !copied[0].contains('⌄') && !copied[0].contains('◆'),
            "header copy must omit the indicator: {copied:?}"
        );
    }

    #[test]
    fn activity_focus_from_read_to_search_restores_semantic_colors() {
        let mut v = TuiView::headless_for_test(80, 24);
        finish_view_tool(&mut v, "r1", "read_file", "unique-read.rs (1-3 of 3)");
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "s1".into(),
            name: "grep".into(),
            summary: r#""unique-pattern" in crates/src"#.into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "s1".into(),
            name: "grep".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: r#""unique-pattern" in crates/src (2 matches)"#.into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        let read_id = v.transcript.entries()[0].id();
        let search_id = v.transcript.entries()[1].id();
        v.sync_scrollback();
        v.activity_state.set_expanded(read_id, true);
        v.sync_scrollback();
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(read_id));
        v.draw().expect("draw selected read");
        let read_y = find_row(&v, "unique-read.rs").expect("read member");
        assert_eq!(
            fg_of_text(&v, read_y, "unique-read.rs"),
            rgb(TOOL_PATH),
            "selected Read path should use TOOL_PATH\n{}",
            v.test_backend()
        );

        v.selection = Some(InteractionTarget::Member(search_id));
        v.draw().expect("draw selected search");
        let search_y = find_row(&v, "unique-pattern").expect("search member");
        let read_y = find_row(&v, "unique-read.rs").expect("unselected read");
        assert_eq!(
            fg_of_text(&v, search_y, "unique-pattern"),
            rgb(WRITING),
            "selected Search pattern should use WRITING\n{}",
            v.test_backend()
        );
        assert_eq!(
            fg_of_text(&v, read_y, "unique-read.rs"),
            rgb(MUTED),
            "unselected Read path should mute to MUTED\n{}",
            v.test_backend()
        );
        let header_y = find_row(&v, "Read 1 file").expect("group header");
        assert_eq!(
            fg_of_text(&v, header_y, "Read"),
            rgb(FG),
            "expanded group header stays bright while a member is selected\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn expanded_run_card_keeps_bright_title_and_dim_output() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "echo body".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "echo body".into(),
            preview: "unique-bash-body\n".into(),
            preview_truncated: false,
            display: None,
        });
        v.draw().expect("draw bash");
        let title_y = find_row(&v, "Run").expect("bash title");
        let body_y = find_row(&v, "unique-bash-body").expect("bash body");
        assert_eq!(
            fg_of_text(&v, title_y, "Run"),
            rgb(FG),
            "default-expanded Run title stays primary\n{}",
            v.test_backend()
        );
        assert_eq!(
            fg_of_text(&v, body_y, "unique-bash-body"),
            rgb(TOOL_OUTPUT),
            "command output is secondary, like Codex\n{}",
            v.test_backend()
        );
    }

    fn row_keeps_diamond(v: &TuiView, needle: &str) {
        let y = find_row(v, needle).unwrap_or_else(|| panic!("missing {needle}"));
        let row = buffer_row(v, y);
        assert!(row.contains('◆'), "{needle} should keep diamond: {row:?}");
        assert!(
            !row.contains('›') && !row.contains('⌄'),
            "{needle} should not swap to a fold glyph: {row:?}"
        );
    }

    #[test]
    fn selected_tool_cards_keep_diamond() {
        let mut v = TuiView::headless_for_test(80, 24);
        start_view_read(&mut v, "r1", "solo.rs", "fn solo() {}");
        finish_view_read(&mut v, "r1", "solo.rs", "fn solo() {}");
        finish_view_tool(&mut v, "b1", "bash", "echo hi");
        v.draw().expect("unselected");
        row_keeps_diamond(&v, "solo.rs");
        row_keeps_diamond(&v, "echo hi");

        let read_id = tool_id(&v, "r1");
        let bash_id = tool_id(&v, "b1");
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(read_id));
        v.draw().expect("selected collapsed read");
        row_keeps_diamond(&v, "solo.rs");

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        v.draw().expect("selected expanded read");
        row_keeps_diamond(&v, "solo.rs");
        assert!(
            buffer_has(&v, "fn solo()"),
            "expanded read should show body\n{}",
            v.test_backend()
        );

        v.selection = Some(InteractionTarget::Member(bash_id));
        v.draw().expect("selected run");
        row_keeps_diamond(&v, "echo hi");
    }

    #[test]
    fn activity_group_header_keeps_fold_glyphs() {
        let mut v = TuiView::headless_for_test(80, 24);
        start_view_read(&mut v, "r1", "one.rs", "fn one() {}");
        finish_view_read(&mut v, "r1", "one.rs", "fn one() {}");
        start_view_read(&mut v, "r2", "two.rs", "fn two() {}");
        finish_view_read(&mut v, "r2", "two.rs", "fn two() {}");
        v.draw().expect("collapsed group");
        let header_y = find_row(&v, "Read 2 files").expect("group header");
        let collapsed = buffer_row(&v, header_y);
        assert!(collapsed.contains('›'), "{collapsed:?}");
        assert!(
            !collapsed.contains('◆') && !collapsed.contains('⌄'),
            "{collapsed:?}"
        );

        let group_id = tool_id(&v, "r1");
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::GroupHeader(group_id));
        v.draw().expect("selected collapsed group");
        let selected = buffer_row(&v, header_y);
        assert!(selected.contains('›'), "{selected:?}");
        assert!(!selected.contains('◆'), "{selected:?}");

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        v.draw().expect("expanded group");
        let expanded_y = find_row(&v, "Read 2 files").expect("expanded header");
        let expanded = buffer_row(&v, expanded_y);
        assert!(expanded.contains('⌄'), "{expanded:?}");
        assert!(!expanded.contains('◆'), "{expanded:?}");

        v.selection = Some(InteractionTarget::Member(group_id));
        v.draw().expect("selected member");
        row_keeps_diamond(&v, "one.rs");
    }

    #[test]
    fn activity_group_keyboard_navigates_header_and_members() {
        let mut v = TuiView::headless_for_test(80, 24);
        finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
        finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
        finish_view_tool(&mut v, "b1", "bash", "cargo test");
        let first = v.transcript.entries()[0].id();
        let second = v.transcript.entries()[1].id();
        let bash = v.transcript.entries()[2].id();
        v.sync_scrollback();
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::GroupHeader(first));

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(v.activity_state.expanded(first));
        assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
        assert!(matches!(
            v.transcript.entry(first),
            Some(TranscriptEntry::Tool {
                collapsed: true,
                ..
            })
        ));

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(v.selection, Some(InteractionTarget::Member(first)));

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert!(!v.activity_state.expanded(first));
        assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
        assert!(matches!(
            v.transcript.entry(first),
            Some(TranscriptEntry::Tool {
                collapsed: true,
                ..
            })
        ));

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(v.selection, Some(InteractionTarget::Member(bash)));

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(v.activity_state.expanded(first));
        assert_eq!(v.selection, Some(InteractionTarget::GroupHeader(first)));
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(v.selection, Some(InteractionTarget::Member(first)));
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(v.selection, Some(InteractionTarget::Member(second)));
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(v.selection, Some(InteractionTarget::Member(bash)));
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            v.selection,
            Some(InteractionTarget::Member(bash)),
            "down does not wrap"
        );
    }

    #[test]
    fn activity_e2e_session_events_keep_targets_body_revision_and_anchors() {
        let mut v = TuiView::headless_for_test(80, 24);
        let read_body = format!(
            "fn e2e_read_body() {{}}\n{}",
            (1..=40)
                .map(|n| format!("e2e-read-pad-{n}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        start_view_read(&mut v, "r1", "src/e2e.rs", &read_body);
        let _ = v.draw();
        let read_id = tool_id(&v, "r1");
        assert_eq!(
            v.scrollback.interactive_targets(),
            vec![InteractionTarget::Member(read_id)]
        );
        assert_eq!(v.activity_state.revision(), 0);
        assert!(!painted_has(&v, "fn e2e_read_body() {}"));

        assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(read_id)));
        assert!(!v.follow);
        assert!(v.handle_crossterm(key_enter()).is_none());
        let _ = v.draw();
        assert!(matches!(
            v.transcript.entry(read_id),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ));
        assert!(painted_has(&v, "fn e2e_read_body() {}"));
        assert!(!v.follow, "expanding Read must keep a manual viewport");
        assert_eq!(
            v.anchor.as_ref().map(|a| a.target),
            Some(InteractionTarget::Member(read_id))
        );
        let revision_after_read = v.activity_state.revision();

        start_view_search(&mut v, "s1", "e2e-search-needle", "e2e-search-hit");
        let _ = v.draw();
        let search_id = tool_id(&v, "s1");
        assert!(
            v.activity_state.expanded(read_id),
            "expanded Read must keep the upgraded group open"
        );
        assert_eq!(v.selection, Some(InteractionTarget::Member(read_id)));
        assert!(painted_has(&v, "fn e2e_read_body() {}"));
        assert!(!painted_has(&v, "e2e-search-hit"));
        assert_eq!(
            v.scrollback.interactive_targets(),
            vec![
                InteractionTarget::GroupHeader(read_id),
                InteractionTarget::Member(read_id),
                InteractionTarget::Member(search_id),
            ]
        );
        assert!(v.activity_state.revision() > revision_after_read);
        assert!(!v.follow, "Read→Grep merge must keep the manual viewport");
        assert_eq!(
            v.anchor.as_ref().map(|a| a.target),
            Some(InteractionTarget::Member(read_id))
        );
        let revision_grouped = v.activity_state.revision();

        v.apply_event(&SessionEvent::ReasoningDelta {
            text: format!(
                "e2e-thought-plan\n{}",
                (1..=40)
                    .map(|n| format!("e2e-thought-pad-{n}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        });
        let _ = v.draw();
        let thought = thought_id(&v);
        assert!(painted_has(&v, "Thinking"));
        assert!(v.activity_state.expanded(read_id));
        assert!(painted_has(&v, "fn e2e_read_body() {}"));
        assert_eq!(
            v.scrollback.interactive_targets(),
            vec![
                InteractionTarget::GroupHeader(read_id),
                InteractionTarget::Member(read_id),
                InteractionTarget::Member(search_id),
                InteractionTarget::Member(thought),
            ]
        );
        assert_eq!(v.activity_state.revision(), revision_grouped);

        let fill_body = (1..=40)
            .map(|n| format!("e2e-thought-fill-{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let fill_id = v.transcript.push_tool_entry(
            "fill1",
            "read_file",
            "src/fill.rs",
            Some(view_read_display("src/fill.rs", &fill_body)),
            false,
        );
        v.dirty = true;
        let _ = v.draw();

        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(thought));
        pin_viewport_to(&mut v, InteractionTarget::Member(thought));
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!v.follow, "opening Thought must keep a manual viewport");
        assert_eq!(
            v.anchor.as_ref().map(|a| a.target),
            Some(InteractionTarget::Member(thought))
        );
        let _ = v.draw();
        assert!(painted_has(&v, "e2e-thought-plan"));
        assert!(matches!(
            v.transcript.entry(thought),
            Some(TranscriptEntry::Thought {
                live: true,
                collapsed: false,
                ..
            })
        ));
        assert_eq!(v.activity_state.revision(), revision_grouped);
        assert!(!v.follow, "opening Thought must keep a manual viewport");
        assert_eq!(
            v.anchor.as_ref().map(|a| a.target),
            Some(InteractionTarget::Member(thought))
        );

        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "l1".into(),
            name: "list_dir".into(),
            summary: "src".into(),
            display: None,
        });
        let _ = v.draw();
        let list_id = tool_id(&v, "l1");
        assert!(
            v.activity_state.expanded(read_id),
            "completed Thought must merge into the open group"
        );
        assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
        assert!(painted_has(&v, "fn e2e_read_body() {}"));
        assert!(painted_has(&v, "e2e-thought-plan"));
        assert_eq!(
            v.scrollback.interactive_targets(),
            vec![
                InteractionTarget::GroupHeader(read_id),
                InteractionTarget::Member(read_id),
                InteractionTarget::Member(search_id),
                InteractionTarget::Member(thought),
                InteractionTarget::Member(fill_id),
                InteractionTarget::Member(list_id),
            ]
        );
        assert_eq!(
            group_id_of(&v.activity_units, thought),
            Some(read_id),
            "completed Thought must join the open group"
        );
        assert_eq!(
            group_id_of(&v.activity_units, list_id),
            Some(read_id),
            "next ToolStarted must merge into the open group"
        );
        assert!(matches!(
            v.transcript.entry(thought),
            Some(TranscriptEntry::Thought {
                live: false,
                collapsed: false,
                ..
            })
        ));
        assert_eq!(v.activity_state.revision(), revision_grouped);
        assert!(!v.follow, "Thought merge must keep the manual viewport");
        assert_eq!(
            v.anchor.as_ref().map(|a| a.target),
            Some(InteractionTarget::Member(thought))
        );

        for i in 0..40 {
            v.transcript
                .echo_user(&format!("e2e-tail {i}"), Local::now());
        }
        v.dirty = true;
        let tail_users: Vec<_> = v
            .transcript
            .entries()
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::User { id, text, .. } if text.starts_with("e2e-tail ") => {
                    Some(InteractionTarget::Member(*id))
                }
                _ => None,
            })
            .collect();
        v.selection = Some(InteractionTarget::GroupHeader(read_id));
        pin_viewport_to(&mut v, InteractionTarget::GroupHeader(read_id));
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let _ = v.draw();
        assert!(!v.activity_state.expanded(read_id));
        assert!(!painted_has(&v, "fn e2e_read_body() {}"));
        assert!(!painted_has(&v, "e2e-thought-plan"));
        let mut collapsed_targets = vec![InteractionTarget::GroupHeader(read_id)];
        collapsed_targets.extend(tail_users.iter().copied());
        assert_eq!(v.scrollback.interactive_targets(), collapsed_targets);
        assert!(matches!(
            v.transcript.entry(read_id),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ));
        assert!(matches!(
            v.transcript.entry(thought),
            Some(TranscriptEntry::Thought {
                collapsed: false,
                ..
            })
        ));
        let revision_collapsed = v.activity_state.revision();
        assert!(revision_collapsed > revision_grouped);
        assert!(
            !v.follow,
            "collapsing the group must keep a manual viewport"
        );
        assert_eq!(
            v.anchor.as_ref().map(|a| a.target),
            Some(InteractionTarget::GroupHeader(read_id))
        );

        finish_view_search(&mut v, "s1", "e2e-search-needle", "e2e-search-hit");
        let _ = v.draw();
        assert!(
            !v.activity_state.expanded(read_id),
            "output updates must not reopen a user-collapsed group"
        );
        assert_eq!(v.activity_state.revision(), revision_collapsed);
        assert_eq!(v.scrollback.interactive_targets(), collapsed_targets);
        assert!(!v.follow, "output updates must keep the manual viewport");
        assert_eq!(
            v.anchor.as_ref().map(|a| a.target),
            Some(InteractionTarget::GroupHeader(read_id))
        );

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let _ = v.draw();
        assert!(v.activity_state.expanded(read_id));
        assert!(v.activity_state.revision() > revision_collapsed);
        assert!(painted_has(&v, "fn e2e_read_body() {}"));
        assert!(painted_has(&v, "e2e-thought-plan"));
        assert!(!painted_has(&v, "e2e-search-hit"));
        let mut expanded_targets = vec![
            InteractionTarget::GroupHeader(read_id),
            InteractionTarget::Member(read_id),
            InteractionTarget::Member(search_id),
            InteractionTarget::Member(thought),
            InteractionTarget::Member(fill_id),
            InteractionTarget::Member(list_id),
        ];
        expanded_targets.extend(tail_users.iter().copied());
        assert_eq!(v.scrollback.interactive_targets(), expanded_targets);
        assert!(
            !v.follow,
            "re-expanding the group must keep a manual viewport"
        );
        assert_eq!(
            v.anchor.as_ref().map(|a| a.target),
            Some(InteractionTarget::GroupHeader(read_id))
        );
    }

    fn assert_default_cards_and_two_level(width: u16, height: u16) {
        let mut bash = TuiView::headless_for_test(width, height);
        bash.apply_event(&SessionEvent::ToolStarted {
            call_id: "b1".into(),
            name: "bash".into(),
            summary: "echo unique-bash-body".into(),
            display: None,
        });
        bash.apply_event(&SessionEvent::ToolFinished {
            call_id: "b1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "echo unique-bash-body".into(),
            preview: "unique-bash-body\n".into(),
            preview_truncated: false,
            display: None,
        });
        let _ = bash.draw();
        assert!(
            painted_has(&bash, "unique-bash-body"),
            "default Run must include body at {width}x{height}: {:?}",
            painted_texts(&bash)
        );

        let mut edit = TuiView::headless_for_test(width, height);
        let display = Some(view_edit_display("src/edit.rs", "unique-edit-body"));
        edit.apply_event(&SessionEvent::ToolStarted {
            call_id: "e1".into(),
            name: "search_replace".into(),
            summary: "src/edit.rs".into(),
            display: display.clone(),
        });
        edit.apply_event(&SessionEvent::ToolFinished {
            call_id: "e1".into(),
            name: "search_replace".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "src/edit.rs".into(),
            preview: String::new(),
            preview_truncated: false,
            display,
        });
        let _ = edit.draw();
        assert!(
            painted_has(&edit, "unique-edit-body"),
            "default Edit must include body at {width}x{height}: {:?}",
            painted_texts(&edit)
        );

        let mut group = TuiView::headless_for_test(width, height);
        start_view_read(&mut group, "r1", "unique-a.rs", "unique-a-body");
        finish_view_read(&mut group, "r1", "unique-a.rs", "unique-a-body");
        start_view_read(&mut group, "r2", "unique-b.rs", "unique-b-body");
        finish_view_read(&mut group, "r2", "unique-b.rs", "unique-b-body");
        let _ = group.draw();
        let first = tool_id(&group, "r1");
        let second = tool_id(&group, "r2");
        assert!(!group.activity_state.expanded(first));
        assert_eq!(
            group.scrollback.interactive_targets(),
            vec![InteractionTarget::GroupHeader(first)]
        );
        let collapsed = painted_texts(&group);
        assert!(
            collapsed.iter().any(|line| line.contains("Read 2 files")),
            "{collapsed:?}"
        );
        assert!(
            collapsed
                .iter()
                .filter(|line| !line.trim().is_empty())
                .count()
                == 1,
            "default readonly group is one line: {collapsed:?}"
        );
        assert!(collapsed.iter().all(|line| !line.contains("unique-a-body")));
        assert!(collapsed.iter().all(|line| !line.contains("unique-b.rs")));

        group.focus = Focus::Scrollback;
        group.selection = Some(InteractionTarget::GroupHeader(first));
        group.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let _ = group.draw();
        let members = painted_texts(&group);
        assert!(members.iter().any(|line| line.contains("unique-a.rs")));
        assert!(members.iter().any(|line| line.contains("unique-b.rs")));
        assert!(members.iter().all(|line| !line.contains("unique-a-body")));
        assert!(members.iter().all(|line| !line.contains("unique-b-body")));
        let member_lines = members.len();

        group.selection = Some(InteractionTarget::Member(first));
        group.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let _ = group.draw();
        let one_body = painted_texts(&group);
        assert!(one_body.iter().any(|line| line.contains("unique-a-body")));
        assert!(one_body.iter().all(|line| !line.contains("unique-b-body")));
        assert!(
            one_body.len() > member_lines,
            "opening one member should only add that body: {one_body:?}"
        );
        assert!(matches!(
            group.transcript.entry(second),
            Some(TranscriptEntry::Tool {
                collapsed: true,
                ..
            })
        ));
    }

    #[test]
    fn activity_default_cards_and_two_level_expand_draw_at_80x24_and_40x12() {
        assert_default_cards_and_two_level(80, 24);
        assert_default_cards_and_two_level(40, 12);
    }

    fn assert_middle_search_stays_selectable(width: u16, height: u16) {
        let mut v = TuiView::headless_for_test(width, height);
        let long_read = (1..=40)
            .map(|n| format!("unique-long-read-{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        start_view_read(&mut v, "r1", "src/long.rs", &long_read);
        finish_view_read(&mut v, "r1", "src/long.rs", &long_read);
        start_view_search(&mut v, "s1", "e2eMid", "e2eMidHit");
        finish_view_search(&mut v, "s1", "e2eMid", "e2eMidHit");
        start_view_read(&mut v, "r2", "src/tail.rs", "unique-tail-body");
        finish_view_read(&mut v, "r2", "src/tail.rs", "unique-tail-body");
        let group_id = tool_id(&v, "r1");
        let read_id = tool_id(&v, "r1");
        let search_id = tool_id(&v, "s1");
        v.transcript.set_collapsed(read_id, false);
        v.sync_scrollback();
        v.activity_state.set_expanded(group_id, true);
        v.follow = false;
        let _ = v.draw();

        let (search_start, _) = v
            .scrollback
            .target_span(InteractionTarget::Member(search_id))
            .expect("search span");
        v.scroll = search_start;
        v.anchor = v.scrollback.anchor_at(search_start);
        let _ = v.draw();

        let page = v.page.max(1) as usize;
        let in_view = v.scrollback.interactive_in_view(v.scroll, page);
        assert!(
            in_view.contains(&InteractionTarget::Member(search_id)),
            "visible Search must stay selectable at {width}x{height}: {in_view:?}"
        );
        assert!(
            !in_view.contains(&InteractionTarget::GroupHeader(group_id)),
            "scrolled-away group header must leave the view list at {width}x{height}: {in_view:?}"
        );
        assert_eq!(
            v.scrollback.line_hit(search_start).map(|hit| hit.target),
            Some(InteractionTarget::Member(search_id))
        );
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(search_id));
        v.sync_scrollback();
        assert_eq!(
            v.selection,
            Some(InteractionTarget::Member(search_id)),
            "ordinary sync must not remap a visible member to the group header at {width}x{height}"
        );
        assert!(
            buffer_has(&v, "e2eMid"),
            "Search title should remain visible at {width}x{height}\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "Read 2 files"),
            "group header should be offscreen at {width}x{height}\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn activity_middle_search_stays_selectable_when_group_header_scrolls_away() {
        assert_middle_search_stays_selectable(80, 24);
        assert_middle_search_stays_selectable(40, 12);
    }

    #[test]
    fn activity_copy_omits_gutter_and_keeps_error_reasons() {
        let mut v = TuiView::headless_for_test(80, 24);
        start_view_read(&mut v, "r1", "src/copy.rs", "fn unique_copy_body() {}");
        finish_view_read(&mut v, "r1", "src/copy.rs", "fn unique_copy_body() {}");
        start_view_read(&mut v, "r2", "src/other.rs", "fn other() {}");
        finish_view_read(&mut v, "r2", "src/other.rs", "fn other() {}");
        let group_id = tool_id(&v, "r1");
        let read_id = tool_id(&v, "r1");
        v.transcript.set_collapsed(read_id, false);
        v.sync_scrollback();
        v.activity_state.set_expanded(group_id, true);
        v.system("unique-e2e-error: boom", SystemKind::Error);
        let display = Some(view_edit_display("docs/CHANGELOG.md", "unused-preview"));
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "e1".into(),
            name: "search_replace".into(),
            summary: "docs/CHANGELOG.md".into(),
            display: display.clone(),
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "e1".into(),
            name: "search_replace".into(),
            ok: false,
            outcome: InvocationOutcome::Failed,
            summary: "docs/CHANGELOG.md".into(),
            preview: "cancelled by user".into(),
            preview_truncated: false,
            display,
        });
        let _ = v.draw();

        let header = copy_painted_needle(&v, "Read 2 files");
        assert!(header.contains("Read 2 files"), "{header:?}");
        assert!(
            !header.contains('›') && !header.contains('⌄') && !header.contains('◆'),
            "titles must omit indicators: {header:?}"
        );

        let body = copy_painted_needle(&v, "unique_copy_body");
        assert_eq!(body, "fn unique_copy_body() {}");
        assert!(!body.chars().any(|ch| ch.is_ascii_digit()));

        assert!(
            painted_has(&v, "unique-e2e-error: boom"),
            "system error must stay readable: {:?}",
            painted_texts(&v)
        );
        assert!(
            buffer_has(&v, "unique-e2e-error: boom"),
            "system error must remain on screen\n{}",
            v.test_backend()
        );

        let cancelled = copy_painted_needle(&v, "cancelled by user");
        assert!(cancelled.contains("cancelled by user"), "{cancelled:?}");
        assert!(
            !cancelled.contains('│'),
            "cancel copy must omit the rail: {cancelled:?}"
        );
    }

    #[test]
    fn tty_gate() {
        assert!(can_start_interactive_tui(true, true));
        assert!(!can_start_interactive_tui(true, false));
        assert!(!can_start_interactive_tui(false, true));
        assert!(!can_start_interactive_tui(false, false));
    }

    #[test]
    fn permission_keys_and_enter_ignored() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(v.handle_crossterm(key('y')), Some(InputEvent::Line(s)) if s == "y"));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(v.handle_crossterm(key_enter()), Some(InputEvent::Line(s)) if s == "y"));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(v.handle_crossterm(key('Y')), Some(InputEvent::Line(s)) if s == "y"));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(v.handle_crossterm(key('a')), Some(InputEvent::Line(s)) if s == "a"));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(v.handle_crossterm(key('w')), Some(InputEvent::Line(s)) if s == "w"));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(v.handle_crossterm(key('n')), Some(InputEvent::Line(s)) if s == "n"));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(v.handle_crossterm(key('h')).is_none());
        assert!(v.input_is_empty());
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::Line(s)) if s == "n"
        ));
    }

    #[test]
    fn permission_arrows_and_digits_select_options() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        let _ = v.draw();
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
        assert!(buffer_has(&v, "(●) 1. Allow"));
        assert!(buffer_has(&v, "Allow for this session"));
        assert!(buffer_has(&v, "Always allow"));
        assert!(buffer_has(&v, "Cancel"));
        assert!(
            (0..v.test_backend().buffer().area().height).any(|y| buffer_row(&v, y).contains('┃')),
            "permission card uses a left accent bar\n{}",
            v.test_backend()
        );
        let perm_origin = v
            .card_layout
            .as_ref()
            .map(|layout| (layout.outer.x, layout.outer.y))
            .expect("permission card");
        assert_eq!(
            v.test_backend().buffer()[perm_origin].symbol(),
            "┃",
            "permission card must keep the accent bar, not a rounded box\n{}",
            v.test_backend()
        );

        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
        assert!(v.handle_crossterm(key('j')).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(2));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(3));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(
            v.permission.as_ref().map(|state| state.selected),
            Some(3),
            "selection clamps at the last option"
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(2));
        assert!(v.handle_crossterm(key('k')).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
        assert!(matches!(
            v.handle_crossterm(key('2')),
            Some(InputEvent::Line(s)) if s == "a"
        ));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(s)) if s == "a"
        ));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(v.handle_crossterm(key('0')).is_none());
        assert!(matches!(
            v.handle_crossterm(key('4')),
            Some(InputEvent::Line(s)) if s == "n"
        ));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(v.handle_crossterm(key('5')).is_none());
    }

    #[test]
    fn tiny_permission_card_keeps_keyboard_selection_visible() {
        let mut v = TuiView::headless_for_test(20, 3);
        v.set_permission_ask(Some(("bash", "echo")));
        for _ in 0..3 {
            assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        }

        let _ = v.draw();
        assert!(
            buffer_has(&v, "(●) 4. Cancel"),
            "selected action must remain visible\n{}",
            v.test_backend()
        );
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(s)) if s == "n"
        ));
    }

    #[test]
    fn permission_mouse_selects_and_double_click_submits() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        let _ = v.draw();
        let session_y = find_row(&v, "Allow for this session").expect("session option");
        let cancel_y = find_row(&v, "Cancel").expect("cancel option");

        assert!(v.handle_crossterm(mouse_move(4, session_y)).is_none());
        assert_eq!(
            v.permission.as_ref().and_then(|state| state.hovered),
            Some(1)
        );
        let _ = v.draw();
        let hover_x = buffer_row(&v, session_y)
            .find("Allow for this session")
            .expect("session column") as u16;
        assert_eq!(
            v.test_backend().buffer()[(hover_x, session_y)].bg,
            rgb(super::super::PERMISSION_HOVER)
        );

        assert!(v.handle_crossterm(mouse_down(4, cancel_y)).is_none());
        assert!(v.handle_crossterm(mouse_up(4, cancel_y)).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(3));
        assert!(v.handle_crossterm(mouse_down(4, session_y)).is_none());
        assert!(v.handle_crossterm(mouse_up(4, session_y)).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
        assert!(v.handle_crossterm(mouse_down(4, session_y)).is_none());
        assert!(matches!(
            v.handle_crossterm(mouse_up(4, session_y)),
            Some(InputEvent::Line(s)) if s == "a"
        ));
    }

    async fn wait_clipboard(v: &mut TuiView, clipboard: &MemoryClipboard, n: usize) {
        for _ in 0..20 {
            v.tick(Instant::now());
            if clipboard.texts().len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn select_permission_body(v: &mut TuiView, start: u16, end: u16, row: u16) {
        assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
        assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(end, row)).is_none());
    }

    #[tokio::test]
    async fn mouse_drag_keeps_permission_selection_until_copy_key() {
        let clipboard = MemoryClipboard::new();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        v.set_permission_ask(Some(("bash", "echo alpha beta gamma")));
        v.draw().expect("initial draw");

        let body = v.card_layout.as_ref().expect("permission card").body;
        let row = body.y;
        assert!(buffer_row(&v, row).contains("echo alpha beta gamma"));
        let row_text = buffer_row(&v, row);
        let start =
            UnicodeWidthStr::width(&row_text[..row_text.find("alpha beta").unwrap()]) as u16;
        let end = start + "alpha beta".len() as u16 - 1;

        assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
        assert!(v.permission_text_selection.is_some());
        assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
        assert!(
            v.permission_text_selection
                .as_ref()
                .is_some_and(|state| state.dragging),
            "permission drag must create an active text selection"
        );
        v.draw().expect("selection draw");
        for col in start..=end {
            assert!(
                v.test_backend().buffer()[(col, row)]
                    .modifier
                    .contains(Modifier::REVERSED),
                "selected permission cell {col} must be highlighted\n{}",
                v.test_backend()
            );
        }

        assert!(v.handle_crossterm(mouse_up(end, row)).is_none());
        assert!(
            v.permission_text_selection
                .as_ref()
                .is_some_and(|state| state.dragging),
            "mouse-up must keep the card selection for Cmd/Ctrl+C"
        );
        v.tick(Instant::now());
        assert!(
            clipboard.texts().is_empty(),
            "selecting must not auto-copy: {:?}",
            clipboard.texts()
        );
        assert!(
            !buffer_has(&v, "Copied selection"),
            "selecting must not toast a copy\n{}",
            v.test_backend()
        );
        v.draw().expect("kept selection");
        for col in start..=end {
            assert!(
                v.test_backend().buffer()[(col, row)]
                    .modifier
                    .contains(Modifier::REVERSED),
                "kept permission cell {col} must stay highlighted\n{}",
                v.test_backend()
            );
        }

        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .is_none());
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), vec!["alpha beta".to_string()]);
        assert!(buffer_has(&v, "Copied selection"));
        assert!(
            v.permission_text_selection.is_some(),
            "copy must leave the selection in place"
        );

        v.draw().expect("option draw");
        let card = v.card_layout.as_ref().expect("permission card");
        let option_row = card
            .row_hits
            .iter()
            .find(|(idx, _)| *idx == 1)
            .expect("session option")
            .1
            .y;
        let option_start = card.footer.x + UnicodeWidthStr::width("(○) 2. ") as u16;
        let option_end = option_start + UnicodeWidthStr::width("Allow for this session") as u16 - 1;
        select_permission_body(&mut v, option_start, option_end, option_row);
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::SUPER))
            .is_none());
        wait_clipboard(&mut v, &clipboard, 2).await;
        assert_eq!(
            clipboard.texts(),
            vec![
                "alpha beta".to_string(),
                "Allow for this session".to_string()
            ]
        );
    }

    #[test]
    fn permission_selection_starts_from_row_padding() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo alpha")));
        v.draw().expect("initial draw");
        let body = v.card_layout.as_ref().expect("permission card").body;
        let padding = body.right().saturating_sub(1);
        let start = body.x;
        assert!(
            padding > start + UnicodeWidthStr::width("echo alpha") as u16,
            "test needs empty cells after the summary"
        );

        assert!(v.handle_crossterm(mouse_down(padding, body.y)).is_none());
        assert!(
            v.permission_text_selection.is_some(),
            "mousedown on row padding must start a card selection"
        );
        assert!(v.handle_crossterm(mouse_drag(start, body.y)).is_none());
        assert!(v.handle_crossterm(mouse_up(start, body.y)).is_none());
        assert!(
            v.permission_text_selection
                .as_ref()
                .is_some_and(|state| state.dragging && !state.selection.is_empty()),
            "dragging from padding onto the summary must keep the selection"
        );
    }

    #[tokio::test]
    async fn permission_drag_after_click_does_not_submit_as_double_click() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        v.draw().expect("initial draw");
        let row = find_row(&v, "Allow for this session").expect("session option");
        let start = v.card_layout.as_ref().expect("permission card").footer.x + 2;

        assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(start, row)).is_none());
        assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
        assert!(v.handle_crossterm(mouse_drag(start + 8, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(start + 8, row)).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
    }

    #[test]
    fn permission_drag_from_option_padding_does_not_submit_as_double_click() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        v.draw().expect("initial draw");
        let card = v.card_layout.as_ref().expect("permission card");
        let row = card
            .row_hits
            .iter()
            .find(|(idx, _)| *idx == 1)
            .expect("session option")
            .1
            .y;
        let padding = card.footer.right().saturating_sub(1);

        assert!(v.handle_crossterm(mouse_down(padding, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(padding, row)).is_none());
        assert!(v.handle_crossterm(mouse_down(padding, row)).is_none());
        assert!(v
            .handle_crossterm(mouse_drag(padding.saturating_sub(1), row))
            .is_none());
        assert!(v
            .handle_crossterm(mouse_up(padding.saturating_sub(1), row))
            .is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(1));
    }

    #[test]
    fn moving_permission_option_clears_active_card_text_selection() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo alpha beta")));
        v.draw().expect("initial draw");
        let body = v.card_layout.as_ref().expect("permission card").body;
        let start = body.x + UnicodeWidthStr::width("echo ") as u16;

        assert!(v.handle_crossterm(mouse_down(start, body.y)).is_none());
        assert!(v.handle_crossterm(mouse_drag(start + 4, body.y)).is_none());
        assert!(v.permission_text_selection.is_some());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.permission_text_selection.is_none());
    }

    #[test]
    fn turn_end_clears_active_permission_text_selection() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo alpha beta")));
        v.draw().expect("initial draw");
        let body = v.card_layout.as_ref().expect("permission card").body;
        let start = body.x + UnicodeWidthStr::width("echo ") as u16;

        assert!(v.handle_crossterm(mouse_down(start, body.y)).is_none());
        assert!(v.handle_crossterm(mouse_drag(start + 4, body.y)).is_none());
        assert!(v.permission_text_selection.is_some());

        v.apply_event(&SessionEvent::TurnEnded {
            prompt_id: "p1".into(),
            outcome: shell::TurnOutcome::Completed {
                final_text: String::new(),
            },
        });
        assert!(v.permission.is_none());
        assert!(v.permission_text_selection.is_none());
        assert!(v.permission_press.is_none());
        assert!(v.last_permission_click.is_none());
    }

    #[test]
    fn permission_bash_preserves_syntax_colors() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "printf '%s' \"hello\"")));
        v.draw().unwrap();
        let layout = v.card_layout.as_ref().unwrap();
        let buf = v.test_backend().buffer();
        let mut colors = std::collections::HashSet::new();
        for y in layout.body.y..layout.body.bottom() {
            for x in layout.body.x..layout.body.right() {
                let cell = &buf[(x, y)];
                if !cell.symbol().trim().is_empty() {
                    colors.insert(cell.fg);
                }
            }
        }
        assert!(
            colors.len() > 1,
            "command rendered in one color: {colors:?}"
        );
    }

    #[test]
    fn permission_long_command_can_expand() {
        let mut v = TuiView::headless_for_test(80, 32);
        let command = (0..16)
            .map(|i| format!("echo row{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        v.set_permission_ask(Some(("bash", &command)));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Ctrl-F"));
        let before = v.card_layout.as_ref().unwrap().body.height;
        v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL,
        )));
        v.draw().unwrap();
        assert!(v.card_layout.as_ref().unwrap().body.height > before);
        assert!(buffer_has(&v, "Allow for this session"));
    }

    #[test]
    fn permission_copy_does_not_add_newlines_at_soft_wraps() {
        let mut v = TuiView::headless_for_test(24, 30);
        v.set_permission_ask(Some(("bash", "echo abcdefghijklmnopqrstuvwxyz")));
        v.draw().unwrap();
        let layout = v.card_layout.as_ref().unwrap();
        let (area, lines) = permission_overlay::selectable_lines(&v).unwrap();
        let row = (layout.body.y + 1 - area.y) as usize;
        assert!(matches!(
            lines[row].as_ref().unwrap().joiner,
            SelectionJoiner::Space | SelectionJoiner::Empty
        ));
    }

    #[test]
    fn permission_edit_preview_is_visible_above_compact_card() {
        let mut v = TuiView::headless_for_test(100, 30);
        let mut preview = tools::PermissionPreview {
            call_id: "edit-ui".into(),
            summary: "src/main.rs".into(),
            display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
                path: "src/main.rs".into(),
                kind: tools::EditKind::Update,
                additions: 1,
                deletions: 1,
                line_count: None,
                preview: None,
                hunks: vec![tools::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![
                        tools::DiffLine {
                            old_line: Some(1),
                            new_line: None,
                            kind: tools::DiffLineKind::Delete,
                            text: "old_value".into(),
                        },
                        tools::DiffLine {
                            old_line: None,
                            new_line: Some(1),
                            kind: tools::DiffLineKind::Insert,
                            text: "new_value".into(),
                        },
                    ],
                }],
            })),
        };
        v.set_permission_preview("search_replace", &preview);
        v.draw().unwrap();
        let layout = v.card_layout.as_ref().unwrap();
        let preview_y = find_row(&v, "new_value").expect("pending diff visible");
        assert!(preview_y < layout.outer.y);
        assert!(buffer_has(&v, "Allow Edit to src/main.rs?"));
        assert!(!buffer_has(&v, "+++ src/main.rs"));
        let text = buffer_row(&v, preview_y);
        let x = UnicodeWidthStr::width(&text[..text.find("new_value").unwrap()]) as u16;
        v.begin_text_selection(x, preview_y);
        v.update_text_selection(x + 8, preview_y);
        assert!(v.text_selection.is_some_and(|s| s.dragging));
        if let Some(tools::ToolDisplayData::Edit(edit)) = &mut preview.display {
            edit.hunks[0].lines.extend((2..60).map(|i| tools::DiffLine {
                old_line: None,
                new_line: Some(i),
                kind: tools::DiffLineKind::Insert,
                text: format!("long_diff_{i}"),
            }));
        }
        let mut v = TuiView::headless_for_test(100, 30);
        v.set_permission_preview("search_replace", &preview);
        v.draw().unwrap();
        assert!(!buffer_has(&v, "old_value"));
        for _ in 0..10 {
            v.handle_crossterm(key_code(KeyCode::PageUp));
        }
        v.draw().unwrap();
        assert!(buffer_has(&v, "old_value"));
        assert!(
            !v.follow,
            "Edit permission must allow inspecting scrollback"
        );
        v.permission_resolved(false);
        assert!(v.transcript.entries().iter().any(|entry| matches!(
            entry,
            TranscriptEntry::Tool {
                status: ToolStatus::Failed,
                collapsed: false,
                ..
            }
        )));
    }

    fn edit_permission_preview(path: &str) -> tools::PermissionPreview {
        tools::PermissionPreview {
            call_id: "edit-cancel".into(),
            summary: path.into(),
            display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
                path: path.into(),
                kind: tools::EditKind::Update,
                additions: 1,
                deletions: 1,
                line_count: None,
                preview: None,
                hunks: vec![tools::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![
                        tools::DiffLine {
                            old_line: Some(1),
                            new_line: None,
                            kind: tools::DiffLineKind::Delete,
                            text: "old_value".into(),
                        },
                        tools::DiffLine {
                            old_line: None,
                            new_line: Some(1),
                            kind: tools::DiffLineKind::Insert,
                            text: "new_value".into(),
                        },
                    ],
                }],
            })),
        }
    }

    #[test]
    fn cancelled_edit_auto_collapses_and_toggle_hides_structured_diff() {
        let mut v = TuiView::headless_for_test(100, 24);
        v.set_header(None, Path::new("/workspace"));
        v.set_permission_preview(
            "search_replace",
            &edit_permission_preview("docs/CHANGELOG.md"),
        );
        v.draw().unwrap();
        assert!(
            buffer_has(&v, "new_value"),
            "permission preview shows hunks"
        );

        v.permission_resolved(false);
        v.draw().unwrap();
        let cancelled = buffer_text(&v);
        assert!(
            cancelled.contains("CHANGELOG.md") && cancelled.contains("failed"),
            "cancelled edit keeps the filename + failed:\n{cancelled}"
        );
        assert!(
            cancelled.contains("new_value") && cancelled.contains("old_value"),
            "denied Edit must keep the unused preview:\n{cancelled}"
        );

        v.handle_crossterm(key_code(KeyCode::Tab));
        v.handle_crossterm(key_enter());
        v.draw().unwrap();
        let collapsed = buffer_text(&v);
        assert!(
            !collapsed.contains("new_value") && collapsed.contains("failed"),
            "keyboard collapse must hide the body:\n{collapsed}"
        );

        v.handle_crossterm(key_enter());
        v.draw().unwrap();
        let expanded = buffer_text(&v);
        assert!(
            expanded.contains("docs/CHANGELOG.md"),
            "keyboard expand shows the relative path:\n{expanded}"
        );
        assert!(
            expanded.contains("cancelled") && expanded.contains("new_value"),
            "keyboard expand shows the cancel reason and structured diff:\n{expanded}"
        );
        assert!(
            !expanded.contains("+++ "),
            "expanded body must stay structured:\n{expanded}"
        );

        v.handle_crossterm(key_enter());
        v.draw().unwrap();
        let folded = buffer_text(&v);
        assert!(
            !folded.contains("new_value") && folded.contains("failed"),
            "keyboard collapse must hide the body again:\n{folded}"
        );

        let y = find_row(&v, "Edit").expect("collapsed header");
        v.handle_crossterm(mouse_down(2, y));
        v.handle_crossterm(mouse_up(2, y));
        v.draw().unwrap();
        let mouse_expanded = buffer_text(&v);
        assert!(
            mouse_expanded.contains("new_value"),
            "clicking the header must expand:\n{mouse_expanded}"
        );
        let y = find_row(&v, "Edit").expect("expanded header");
        v.handle_crossterm(mouse_down(2, y));
        v.handle_crossterm(mouse_up(2, y));
        v.draw().unwrap();
        let mouse_folded = buffer_text(&v);
        assert!(
            !mouse_folded.contains("new_value"),
            "clicking the header again must collapse:\n{mouse_folded}"
        );
    }

    #[test]
    fn permission_transcript_viewport_shrinks_only_for_edit_preview() {
        let mut bash = TuiView::headless_for_test(100, 30);
        bash.set_permission_ask(Some(("bash", "echo hi")));
        bash.draw().unwrap();
        let bash_card = bash.card_layout.as_ref().unwrap().outer;
        assert!(
            bash_card.y >= bash.transcript_area.y
                && bash_card.bottom() <= bash.transcript_area.bottom(),
            "bash permission overlays the transcript"
        );

        let mut plain = TuiView::headless_for_test(100, 30);
        plain.set_permission_ask(Some(("search_replace", "src/main.rs")));
        plain.draw().unwrap();
        let plain_card = plain.card_layout.as_ref().unwrap().outer;
        assert!(
            plain_card.y >= plain.transcript_area.y
                && plain_card.bottom() <= plain.transcript_area.bottom(),
            "search_replace without edit_preview must overlay, not shrink the transcript\n{}",
            plain.test_backend()
        );

        let preview = tools::PermissionPreview {
            call_id: "edit-ui".into(),
            summary: "src/main.rs".into(),
            display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
                path: "src/main.rs".into(),
                kind: tools::EditKind::Update,
                additions: 1,
                deletions: 1,
                line_count: None,
                preview: None,
                hunks: vec![tools::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![tools::DiffLine {
                        old_line: None,
                        new_line: Some(1),
                        kind: tools::DiffLineKind::Insert,
                        text: "new_value".into(),
                    }],
                }],
            })),
        };
        let mut edit = TuiView::headless_for_test(100, 30);
        edit.set_permission_preview("search_replace", &preview);
        edit.draw().unwrap();
        let card = edit.card_layout.as_ref().unwrap().outer;
        assert_eq!(
            edit.transcript_area.bottom(),
            card.y,
            "edit preview must leave the pending diff in an uncovered transcript viewport"
        );
    }

    #[test]
    fn permission_collapsed_bash_keeps_command_when_description_is_long() {
        let mut v = TuiView::headless_for_test(80, 32);
        v.set_permission_preview(
            "bash",
            &tools::PermissionPreview {
                call_id: "bash-1".into(),
                summary: (0..8)
                    .map(|i| format!("desc-line-{i}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                display: Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                    command: "unique-approved-command".into(),
                    task_id: None,
                })),
            },
        );
        v.draw().unwrap();
        let body = v.card_layout.as_ref().expect("permission card").body;
        let in_card_body = |v: &TuiView, needle: &str| {
            (body.y..body.y.saturating_add(body.height)).any(|y| buffer_row(v, y).contains(needle))
        };
        assert!(
            in_card_body(&v, "unique-approved-command"),
            "collapsed bash must keep the command being approved\n{}",
            v.test_backend()
        );
        assert!(buffer_has(&v, "Ctrl-F"));
    }

    #[test]
    fn permission_edit_preview_jk_scroll_transcript_not_options() {
        let mut preview = tools::PermissionPreview {
            call_id: "edit-ui".into(),
            summary: "src/main.rs".into(),
            display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
                path: "src/main.rs".into(),
                kind: tools::EditKind::Update,
                additions: 1,
                deletions: 1,
                line_count: None,
                preview: None,
                hunks: vec![tools::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![
                        tools::DiffLine {
                            old_line: Some(1),
                            new_line: None,
                            kind: tools::DiffLineKind::Delete,
                            text: "old_value".into(),
                        },
                        tools::DiffLine {
                            old_line: None,
                            new_line: Some(1),
                            kind: tools::DiffLineKind::Insert,
                            text: "new_value".into(),
                        },
                    ],
                }],
            })),
        };
        if let Some(tools::ToolDisplayData::Edit(edit)) = &mut preview.display {
            edit.hunks[0].lines.extend((2..60).map(|i| tools::DiffLine {
                old_line: None,
                new_line: Some(i),
                kind: tools::DiffLineKind::Insert,
                text: format!("long_diff_{i}"),
            }));
        }
        let mut v = TuiView::headless_for_test(100, 30);
        v.set_permission_preview("search_replace", &preview);
        v.draw().unwrap();
        for _ in 0..10 {
            v.handle_crossterm(key_code(KeyCode::PageUp));
        }
        v.draw().unwrap();
        let scroll_before = v.scroll;
        let page = v.page.max(1) as usize;
        assert!(
            page > 1,
            "edit preview transcript page must be large enough to distinguish line vs page scroll"
        );
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
        assert!(v.handle_crossterm(key('j')).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
        assert_eq!(
            v.scroll,
            scroll_before + 1,
            "j must scroll the pending diff by one line, not a full page ({page})"
        );
        let scroll_after_j = v.scroll;
        assert!(v.handle_crossterm(key('k')).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
        assert_eq!(v.scroll, scroll_before);
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
        assert_eq!(v.scroll, scroll_after_j);
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        assert_eq!(v.permission.as_ref().map(|state| state.selected), Some(0));
        assert_eq!(
            v.scroll,
            scroll_after_j + page,
            "PageDown must keep paging the transcript"
        );
    }

    #[test]
    fn rewind_confirm_accepts_only_yes_or_no() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
            target: 2,
            preview: "latest turn".into(),
        }));
        assert!(matches!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::RewindConfirm { target: 2 })
        ));
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
            target: 2,
            preview: "latest turn".into(),
        }));
        assert!(v.handle_crossterm(key('a')).is_none());
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
            target: 2,
            preview: "latest turn".into(),
        }));
        assert!(matches!(
            v.handle_crossterm(key('n')),
            Some(InputEvent::RewindCancel)
        ));
    }

    #[test]
    fn delete_confirm_accepts_only_yes_or_no() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
        assert!(matches!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::DeleteConfirm)
        ));
        v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
        assert!(v.handle_crossterm(key('a')).is_none());
        v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
        assert!(matches!(
            v.handle_crossterm(key('n')),
            Some(InputEvent::DeleteCancel)
        ));
    }

    #[test]
    fn delete_confirm_card_shows_permanent_delete_and_return_home_action() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
        let _ = v.draw();
        assert!(buffer_has(&v, "Delete this session permanently?"));
        assert!(buffer_has(&v, "Remove history and return to shell"));
        assert!(buffer_has(&v, "Cancel"));
    }

    #[test]
    fn page_up_scrolls_during_permission_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        for i in 0..40 {
            v.echo_user(&format!("line {i}"));
        }
        let _ = v.draw();
        assert!(v.follow);
        let summary = (0..20)
            .map(|i| format!("perm-body-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        v.set_permission_ask(Some(("search_replace", &summary)));
        let _ = v.draw();
        assert_eq!(
            v.permission.as_ref().map(|state| state.body_scroll),
            Some(0)
        );
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        assert!(
            v.follow,
            "permission card page keys must not hit the transcript"
        );
        let scrolled = v.permission.as_ref().map(|state| state.body_scroll);
        assert!(
            scrolled.unwrap_or(0) > 0,
            "PageDown should scroll card body"
        );
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert!(v.follow);
        assert_eq!(
            v.permission.as_ref().map(|state| state.body_scroll),
            Some(0)
        );
        assert!(matches!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::Line(s)) if s == "y"
        ));
    }

    #[test]
    fn paste_ignored_during_permission_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(v
            .handle_crossterm(Event::Paste("should not land\n".into()))
            .is_none());
        assert!(v.input_is_empty());
    }

    #[test]
    fn idle_ctrl_c_clears_draft() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key('i'));
        assert!(!v.input_is_empty());
        v.clear_input();
        assert!(v.input_is_empty());
    }

    #[test]
    fn set_input_restores_full_prompt_at_cursor_end() {
        let mut v = TuiView::headless_for_test(80, 24);

        v.set_input("line one\nline two");

        assert_eq!(v.input.buffer(), "line one\nline two");
        assert_eq!(v.input.cursor(), "line one\nline two".len());
        assert!(!v.input_is_empty());
    }

    #[test]
    fn ctrl_c_always_becomes_ctrl_c() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('x'));
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC { .. })
        ));
        assert_eq!(v.input.buffer(), "x");
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC { .. })
        ));
    }

    #[test]
    fn ctrl_d_is_eof_only_when_input_is_empty() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(InputEvent::Eof)
        ));
        v.handle_crossterm(key('x'));
        v.handle_crossterm(key_code(KeyCode::Home));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .is_none());
        assert_eq!(v.input.buffer(), "");
    }

    #[test]
    fn ctrl_d_is_ignored_while_modal_overlay_is_open() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([picker_entry(
                "/tmp/first.jsonl",
                "First conversation",
                "first",
            )])
            .to_vec(),
        }));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .is_none());
        assert!(v.overlays.resume.is_some());
        v.overlay(OverlayCommand::Close(OverlayKind::Resume));
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess".into(),
            })),
            OverlayAck::Hosted
        );
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .is_none());
        assert!(v.overlays.help.is_some());
    }

    #[test]
    fn ctrl_r_opens_resume_unless_permission_is_open() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            Some(InputEvent::Line(s)) if s == "/resume"
        ));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL))
            .is_none());
    }

    #[test]
    fn empty_input_question_mark_and_ctrl_dot_open_help() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(matches!(
            v.handle_crossterm(key('?')),
            Some(InputEvent::Line(s)) if s == "/help"
        ));
        v.handle_crossterm(key('x'));
        assert!(v.handle_crossterm(key('?')).is_none());
        assert_eq!(v.input.buffer(), "x?");
        v.clear_input();
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('.'), KeyModifiers::CONTROL)),
            Some(InputEvent::Line(s)) if s == "/help"
        ));
    }

    #[test]
    fn ctrl_a_e_w_edit_the_input_box() {
        let mut v = TuiView::headless_for_test(80, 24);
        for ch in "git hello-world".chars() {
            v.handle_crossterm(key(ch));
        }
        v.handle_crossterm(key_mod(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(v.input.cursor(), 0);
        v.handle_crossterm(key_mod(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(v.input.cursor(), "git hello-world".len());
        v.handle_crossterm(key_mod(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(v.input.buffer(), "git ");
    }

    #[test]
    fn permission_ctrl_f_still_toggles_expansion() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(!v.permission.as_ref().unwrap().expanded);
        v.handle_crossterm(key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(v.permission.as_ref().unwrap().expanded);
    }

    #[test]
    fn permission_ctrl_a_does_not_submit_accept() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .is_none());
        assert!(v.permission.is_some());
    }

    #[test]
    fn permission_ctrl_enter_does_not_confirm() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(
            v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL))
                .is_none(),
            "permission Ctrl+Enter must be a noop, not confirm"
        );
        assert!(v.permission.is_some());
    }

    #[test]
    fn ctrl_z_undoes_typed_text() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('a'));
        v.handle_crossterm(key('b'));
        v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(v.input.buffer(), "");
        v.handle_crossterm(key_mod(
            KeyCode::Char('Z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(v.input.buffer(), "ab");
        v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(v.input.buffer(), "");
        v.handle_crossterm(key_mod(
            KeyCode::Char('z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(v.input.buffer(), "ab");
        v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::SUPER));
        assert_eq!(v.input.buffer(), "");
    }

    #[test]
    fn unmapped_ctrl_char_is_not_inserted() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('x'));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('l'), KeyModifiers::CONTROL))
            .is_none());
        assert_eq!(v.input.buffer(), "x");
    }

    #[test]
    fn rewind_ctrl_n_does_not_confirm_no() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
            target: 2,
            preview: "latest turn".into(),
        }));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('n'), KeyModifiers::CONTROL))
            .is_none());
        assert!(v.overlays.rewind.is_some());
    }

    fn mention_temp_view(files: &[(&str, &str)]) -> (tempfile::TempDir, TuiView) {
        let dir = tempfile::tempdir().unwrap();
        for (rel, contents) in files {
            let path = dir.path().join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, contents).unwrap();
        }
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(None, dir.path());
        (dir, v)
    }

    fn type_chars(v: &mut TuiView, text: &str) {
        for ch in text.chars() {
            v.handle_crossterm(key(ch));
        }
    }

    #[test]
    fn at_src_opens_mention_file_list() {
        let (_dir, mut v) =
            mention_temp_view(&[("src/main.rs", "fn main() {}\n"), ("README.md", "hi\n")]);
        type_chars(&mut v, "@src");
        let _ = v.draw();
        assert!(v.input.mention_open());
        assert!(!v.input.overlay_open());
        assert!(!v.slash_card_open());
        assert!(
            buffer_has(&v, "src/main.rs"),
            "typing @src must open the file list\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "README.md"),
            "filter must hide files that do not match src\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn mention_tab_inserts_at_rel_path() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@src");
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.input.buffer(), "@src/main.rs ");
        assert!(!v.input.mention_open());
    }

    #[test]
    fn mention_tab_accepts_fuzzy_subsequence() {
        let (_dir, mut v) = mention_temp_view(&[("src/Main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@mn");
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.input.buffer(), "@src/Main.rs ");
        assert!(!v.input.mention_open());
    }

    #[test]
    fn mention_right_inserts_at_rel_path() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@src");
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        assert_eq!(v.input.buffer(), "@src/main.rs ");
        assert!(!v.input.mention_open());
    }

    #[test]
    fn mention_right_accepts_highlighted_row() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.stub_mention_listing(vec!["src/a.rs".into(), "src/b.rs".into()], false);
        type_chars(&mut v, "@");
        v.handle_crossterm(key_code(KeyCode::Down));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        assert_eq!(v.input.buffer(), "@src/b.rs ");
        assert!(!v.input.mention_open());
    }

    #[test]
    fn mention_backspace_deletes_whole_chip() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@src");
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.input.buffer(), "@src/main.rs ");
        v.handle_crossterm(key_code(KeyCode::Backspace));
        assert_eq!(v.input.buffer(), "@src/main.rs");
        v.handle_crossterm(key_code(KeyCode::Backspace));
        assert_eq!(v.input.buffer(), "");
    }

    #[test]
    fn mention_esc_leaves_typed_text() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@src");
        let _ = v.draw();
        assert!(buffer_has(&v, "src/main.rs"));
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert_eq!(v.input.buffer(), "@src");
        assert!(!v.input.mention_open());
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "src/main.rs"),
            "Esc must close the mention list and leave typed text\n{}",
            v.test_backend()
        );
        v.handle_crossterm(key_code(KeyCode::Backspace));
        assert_eq!(v.input.buffer(), "@sr");
    }

    #[test]
    fn empty_input_up_stays_input_history() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.input.remember("previous prompt".into());
        assert!(v.input.is_empty());
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.input.buffer(), "previous prompt");
        assert!(!v.input.mention_open());
    }

    #[test]
    fn mention_dropdown_highlights_fuzzy_matches() {
        let (_dir, mut v) = mention_temp_view(&[("src/Main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@mn");
        let _ = v.draw();
        let y = find_row(&v, "src/Main.rs").expect("fuzzy match row");
        let buf = v.test_backend().buffer();
        let mut saw_m = false;
        let mut saw_n = false;
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            match cell.symbol() {
                "M" => {
                    assert_eq!(
                        cell.fg,
                        rgb(TOOL_NUMBER),
                        "matched M should use TOOL_NUMBER\n{}",
                        v.test_backend()
                    );
                    saw_m = true;
                }
                "n" => {
                    assert_eq!(
                        cell.fg,
                        rgb(TOOL_NUMBER),
                        "matched n should use TOOL_NUMBER\n{}",
                        v.test_backend()
                    );
                    saw_n = true;
                }
                "a" | "i" => {
                    assert_eq!(
                        cell.fg,
                        rgb(TOOL_PATH),
                        "unmatched filename {ch} should stay TOOL_PATH\n{}",
                        v.test_backend(),
                        ch = cell.symbol()
                    );
                }
                _ => {}
            }
        }
        assert!(
            saw_m && saw_n,
            "expected highlighted M and n\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn mention_dropdown_paints_path_in_tool_path_not_branch() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@");
        let _ = v.draw();
        let y = find_row(&v, "src/main.rs").expect("mention row");
        let buf = v.test_backend().buffer();
        let mut saw_tool_path = false;
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            let ch = cell.symbol();
            if ch != " " && "src/main.rs".contains(ch) {
                assert_ne!(
                    cell.fg,
                    rgb(BRANCH),
                    "mention path {ch:?} must not use slash BRANCH\n{}",
                    v.test_backend()
                );
                if cell.fg == rgb(TOOL_PATH) {
                    saw_tool_path = true;
                }
            }
        }
        assert!(
            saw_tool_path,
            "filename should use TOOL_PATH\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn mention_no_files_shows_dim_row() {
        let (_dir, mut v) = mention_temp_view(&[]);
        type_chars(&mut v, "@");
        let _ = v.draw();
        assert!(
            buffer_has(&v, "no files"),
            "empty workspace must show a no files row\n{}",
            v.test_backend()
        );
        let y = find_row(&v, "no files").expect("no files row");
        let buf = v.test_backend().buffer();
        let mut saw_dim = false;
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            if cell.symbol() != " " && cell.fg == rgb(DIM) {
                saw_dim = true;
                break;
            }
        }
        assert!(saw_dim, "no files row must be DIM\n{}", v.test_backend());
    }

    #[test]
    fn slash_scrollbar_leaves_gutter_instead_of_overwriting_text() {
        let entries: Vec<SkillSlashEntry> = (0..9)
            .map(|i| SkillSlashEntry {
                command: format!("/zzzz{i:02}"),
                help: "x".into(),
                tab: format!("/zzzz{i:02}"),
            })
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_skill_slash_entries(&entries);
        type_chars(&mut v, "/zzzz");
        v.draw().unwrap();
        let body = v.card_layout.as_ref().expect("slash card").body;
        assert!(
            (body.height as usize) < entries.len(),
            "need n > vis so the thumb has a gutter\n{}",
            v.test_backend()
        );
        let marker_cmd = format!("› {}", entries[0].command);
        let used = UnicodeWidthStr::width(marker_cmd.as_str());
        let budget = (body.width as usize).saturating_sub(used.saturating_add(1));
        let help = format!("{}中", "A".repeat(budget.saturating_sub(2)));
        let entries: Vec<SkillSlashEntry> = (0..9)
            .map(|i| SkillSlashEntry {
                command: format!("/zzzz{i:02}"),
                help: help.clone(),
                tab: format!("/zzzz{i:02}"),
            })
            .collect();
        v.set_skill_slash_entries(&entries);
        v.draw().unwrap();
        let body = v.card_layout.as_ref().expect("slash card").body;
        let gutter = card_body_gutter_cells(&v);
        assert!(
            gutter.iter().all(|(sym, _)| sym == "█" || sym == "│"),
            "slash card must paint a scrollbar gutter when n > vis\n{}",
            v.test_backend()
        );
        let y = find_row(&v, "/zzzz00").expect("slash row");
        let buf = v.test_backend().buffer();
        assert_ne!(
            buf[(body.right() - 2, y)].symbol(),
            "中",
            "scrollbar must not overwrite the last content column\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn mention_scrollbar_when_more_than_eight_files() {
        let files: Vec<(String, String)> =
            (0..9).map(|i| (format!("f{i}.rs"), "x\n".into())).collect();
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(n, c)| (n.as_str(), c.as_str()))
            .collect();
        let (_dir, mut v) = mention_temp_view(&files);
        type_chars(&mut v, "@");
        let _ = v.draw();
        let gutter = card_body_gutter_cells(&v);
        assert_eq!(gutter.len(), MAX_BODY_ROWS);
        assert!(
            gutter.iter().all(|(sym, _)| !sym.trim().is_empty()),
            "mention card must paint a scrollbar when n > 8\n{}",
            v.test_backend()
        );
        assert_eq!(
            gutter[0].1,
            rgb(FG),
            "thumb starts at the top when selected=0\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn mention_list_rebuilds_on_open_not_keystroke() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(None, dir.path());
        type_chars(&mut v, "@src");
        let _ = v.draw();
        assert!(buffer_has(&v, "src/main.rs"));
        std::fs::write(dir.path().join("src/other.rs"), "other\n").unwrap();
        type_chars(&mut v, "/m");
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "src/other.rs"),
            "filtering must not rescan the workspace\n{}",
            v.test_backend()
        );
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.clear_input();
        type_chars(&mut v, "@src");
        let _ = v.draw();
        assert!(
            buffer_has(&v, "src/other.rs"),
            "reopening the overlay must rescan\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn mention_card_is_not_modal_overlay() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@src");
        let _ = v.draw();
        assert!(v.input.mention_open());
        assert!(!v.modal_overlay_open());
        assert!(!v.slash_card_open());
    }

    fn span_containing<'a>(line: &'a Line<'static>, needle: &str) -> &'a Span<'static> {
        line.spans
            .iter()
            .find(|span| span.content.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle:?} in {line:?}"))
    }

    fn assert_fg_only(span: &Span<'_>, color: (u8, u8, u8)) {
        assert_eq!(span.style.fg, Some(rgb(color)), "{span:?}");
        assert_eq!(span.style.bg, None, "{span:?}");
        assert!(
            !span.style.add_modifier.contains(Modifier::BOLD),
            "{span:?}"
        );
        assert!(!span.style.add_modifier.contains(Modifier::DIM), "{span:?}");
        assert!(
            !span.style.add_modifier.contains(Modifier::UNDERLINED),
            "{span:?}"
        );
    }

    fn assert_no_input_focus_bg(layout: &InputLayout) {
        for (i, line) in layout.lines.iter().enumerate() {
            for span in &line.spans {
                assert_ne!(span.style.bg, Some(rgb(INPUT_FOCUS)), "line {i} {span:?}");
            }
        }
    }

    fn layout_with_refs(
        buf: &str,
        inner: usize,
        rows: usize,
        refs: &[(usize, usize)],
    ) -> InputLayout {
        layout_input(buf, buf.len(), inner, rows, "", refs, None, &[])
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn input_layout_does_not_paint_unselected_at_tokens() {
        for buf in ["@对吧", "@src/main.rs", "see @src"] {
            let layout = layout_with_refs(buf, 40, 1, &[]);
            assert!(
                layout
                    .lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .all(|span| span.style.fg != Some(rgb(TOOL_PATH))),
                "{buf} {layout:?}"
            );
            assert_no_input_focus_bg(&layout);
        }
    }

    #[test]
    fn input_layout_paints_mention_tokens() {
        let buf = "@src/main.rs";
        let layout = layout_with_refs(buf, 40, 1, &[(0, buf.len())]);
        let line = &layout.lines[0];
        assert_fg_only(span_containing(line, "@"), DIM);
        assert_fg_only(span_containing(line, "src/main.rs"), TOOL_PATH);
        assert_no_input_focus_bg(&layout);
        let prefix = line
            .spans
            .iter()
            .find(|span| span.content.contains('›'))
            .expect("prefix");
        assert_ne!(prefix.style.fg, Some(rgb(TOOL_PATH)), "{prefix:?}");
    }

    #[test]
    fn input_layout_paints_mention_surrounded_by_plain_text() {
        let buf = "see @src/a.rs x";
        let refs = [(4, 4 + "@src/a.rs".len())];
        let layout = layout_with_refs(buf, 40, 1, &refs);
        let line = &layout.lines[0];
        let see = span_containing(line, "see");
        assert_ne!(see.style.fg, Some(rgb(TOOL_PATH)), "{see:?}");
        assert_ne!(see.style.fg, Some(rgb(DIM)), "{see:?}");
        assert_fg_only(span_containing(line, "@"), DIM);
        assert_fg_only(span_containing(line, "src/a.rs"), TOOL_PATH);
        let tail = span_containing(line, " x");
        assert_ne!(tail.style.fg, Some(rgb(TOOL_PATH)), "{tail:?}");
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_paints_two_mention_chips() {
        let buf = "@a.rs @b.rs";
        let layout = layout_with_refs(buf, 40, 1, &[(0, 5), (6, 11)]);
        let line = &layout.lines[0];
        assert_fg_only(span_containing(line, "a.rs"), TOOL_PATH);
        assert_fg_only(span_containing(line, "b.rs"), TOOL_PATH);
        let gap = line
            .spans
            .iter()
            .find(|span| span.content == " ")
            .expect("space between chips");
        assert_ne!(gap.style.fg, Some(rgb(TOOL_PATH)), "{gap:?}");
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_paints_mention_line_range() {
        let buf = "@src/main.rs:2-3";
        let layout = layout_with_refs(buf, 40, 1, &[(0, buf.len())]);
        let line = &layout.lines[0];
        assert_fg_only(span_containing(line, "@"), DIM);
        assert_fg_only(span_containing(line, "src/main.rs"), TOOL_PATH);
        assert_fg_only(span_containing(line, ":"), DIM);
        assert_fg_only(span_containing(line, "2-3"), TOOL_NUMBER);
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_keeps_partial_range_as_path() {
        let buf = "@src/main.rs:10-";
        let layout = layout_with_refs(buf, 40, 1, &[(0, buf.len())]);
        let line = &layout.lines[0];
        assert_fg_only(span_containing(line, "src/main.rs:10-"), TOOL_PATH);
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.fg != Some(rgb(TOOL_NUMBER))),
            "{line:?}"
        );
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_keeps_mention_path_color_when_wrapped() {
        let buf = "@src/main.rs";
        // Grapheme wrap reserves a caret row when the last content row is full,
        // so max_rows must be 3 to keep both wrapped lines in the viewport.
        let layout = layout_with_refs(buf, 8, 3, &[(0, buf.len())]);
        assert_eq!(line_text(&layout.lines[0]), "› @src/m");
        assert_eq!(line_text(&layout.lines[1]), "  ain.rs");
        assert_fg_only(span_containing(&layout.lines[0], "@"), DIM);
        assert_fg_only(span_containing(&layout.lines[0], "src/m"), TOOL_PATH);
        assert_fg_only(span_containing(&layout.lines[1], "ain.rs"), TOOL_PATH);
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_does_not_paint_embedded_at() {
        let buf = "foo@bar";
        let layout = layout_with_refs(buf, 40, 1, &[]);
        let line = &layout.lines[0];
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.fg != Some(rgb(TOOL_PATH))),
            "{line:?}"
        );
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_paints_completed_slash_command() {
        let mut box_ = InputBox::default();
        for c in "/res".chars() {
            box_.insert(c);
        }
        box_.tab_complete();
        let buf = box_.buffer().to_string();
        let layout = layout_input(
            &buf,
            box_.cursor(),
            40,
            1,
            "",
            &[],
            box_.slash_paint_range(),
            &[],
        );
        let line = &layout.lines[0];
        assert_fg_only(span_containing(line, "/resume"), BRANCH);
        let space = line
            .spans
            .iter()
            .find(|span| span.content == " ")
            .expect("trailing space after command");
        assert_ne!(space.style.fg, Some(rgb(BRANCH)), "{space:?}");
        assert_no_input_focus_bg(&layout);
    }

    #[test]
    fn input_layout_paints_completed_file_ref_from_input_box() {
        let mut box_ = InputBox::default();
        box_.insert_str("@src");
        box_.complete_mention("src/main.rs");
        let buf = box_.buffer().to_string();
        let refs = box_.file_ref_ranges();
        let layout = layout_input(&buf, buf.len(), 40, 1, "", &refs, None, &[]);
        assert_fg_only(span_containing(&layout.lines[0], "src/main.rs"), TOOL_PATH);
        box_.clear();
        box_.insert_str("@对吧");
        let buf = box_.buffer().to_string();
        let layout = layout_input(
            &buf,
            buf.len(),
            40,
            1,
            "",
            &box_.file_ref_ranges(),
            None,
            &[],
        );
        assert!(
            layout
                .lines
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg != Some(rgb(TOOL_PATH))),
            "{layout:?}"
        );
    }

    #[test]
    fn mention_enter_inserts_at_rel_path() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@src");
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert_eq!(v.input.buffer(), "@src/main.rs ");
    }

    #[test]
    fn mention_truncation_toasts_once_per_open() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.stub_mention_listing(vec!["src/main.rs".into()], true);
        type_chars(&mut v, "@");
        let _ = v.draw();
        assert!(
            buffer_has(&v, "file list truncated"),
            "truncated listing must toast once per open\n{}",
            v.test_backend()
        );
        type_chars(&mut v, "src");
        let _ = v.draw();
        let toast_rows = (0..v.test_backend().buffer().area().height)
            .filter(|&y| buffer_row(&v, y).contains("file list truncated"))
            .count();
        assert_eq!(toast_rows, 1, "must not re-toast on each keystroke");
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.clear_input();
        v.toast = None;
        type_chars(&mut v, "@");
        let _ = v.draw();
        assert!(
            buffer_has(&v, "file list truncated"),
            "reopening must toast truncation again\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn mention_outside_click_is_not_swallowed() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        seed_clickable_bash(&mut v);
        type_chars(&mut v, "@src");
        let _ = v.draw();
        assert!(v.input.mention_open());
        assert!(!v.modal_overlay_open());
        let card = v.card_layout.as_ref().expect("mention card").outer;
        let (col, row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        assert!(
            row < card.y,
            "click target must be above the mention card ({row} < {})",
            card.y
        );
        let y = find_row(&v, "help-click-target").expect("transcript target");
        let text = buffer_row(&v, y);
        let x = UnicodeWidthStr::width(&text[..text.find("help-click-target").unwrap()]) as u16;
        v.begin_text_selection(x, y);
        assert!(
            v.text_selection.is_some(),
            "transcript drag must work while mention is open\n{}",
            v.test_backend()
        );

        let id = v.transcript.entries()[0].id();
        assert!(matches!(
            v.transcript.entry(id),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ));
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert_eq!(v.focus, Focus::Scrollback);
        assert!(v.selection.is_some());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert!(
            matches!(
                v.transcript.entry(id),
                Some(TranscriptEntry::Tool {
                    collapsed: false,
                    ..
                })
            ),
            "unselected header click must not collapse while mention is open"
        );
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert!(
            matches!(
                v.transcript.entry(id),
                Some(TranscriptEntry::Tool {
                    collapsed: true,
                    ..
                })
            ),
            "second click on the selected header still toggles while mention is open"
        );

        let input = v.input_area;
        assert!(v.handle_crossterm(mouse_down(input.x, input.y)).is_none());
        assert_eq!(v.focus, Focus::Input);
        assert!(v.input.mention_open());
    }

    #[test]
    fn mention_in_card_click_accepts() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.stub_mention_listing(vec!["src/a.rs".into(), "src/b.rs".into()], false);
        type_chars(&mut v, "@");
        let _ = v.draw();
        assert!(v.input.mention_open());
        assert_eq!(v.input.mention_index(2), 0);
        let rect = v
            .card_layout
            .as_ref()
            .expect("mention card")
            .row_hits
            .get(1)
            .map(|(_, rect)| *rect)
            .expect("second mention row");
        assert!(v.handle_crossterm(mouse_down(rect.x, rect.y)).is_none());
        assert_eq!(v.input.buffer(), "@src/b.rs ");
        assert!(!v.input.mention_open());
    }

    #[test]
    fn mention_history_recall_does_not_steal_arrows() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        v.input.remember("first @src".into());
        v.input.remember("second".into());
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.input.buffer(), "second");
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.input.buffer(), "first @src");
        assert!(!v.input.mention_open());
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "src/main.rs"),
            "recalling history must not reopen the mention list\n{}",
            v.test_backend()
        );
        v.handle_crossterm(key_code(KeyCode::Down));
        assert_eq!(v.input.buffer(), "second");
    }

    #[test]
    fn mention_enter_with_no_matches_submits() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@someone");
        let _ = v.draw();
        assert!(v.input.mention_open());
        assert!(
            buffer_has(&v, "no files"),
            "unmatched filter must show no files\n{}",
            v.test_backend()
        );
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(ref line)) if line == "@someone"
        ));
    }

    #[test]
    fn mention_right_with_no_matches_does_not_complete() {
        let (_dir, mut v) = mention_temp_view(&[("src/main.rs", "fn main() {}\n")]);
        type_chars(&mut v, "@someone");
        let _ = v.draw();
        assert!(v.input.mention_open());
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        assert_eq!(v.input.buffer(), "@someone");
        assert!(v.input.mention_open());
    }

    #[test]
    fn slash_overlay_tab_and_enter() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('/'));
        let _ = v.draw();
        assert!(
            buffer_has(&v, "Commands"),
            "slash palette must render as a card\n{}",
            v.test_backend()
        );
        assert!(buffer_has(&v, "/help"));
        assert!(
            (0..v.test_backend().buffer().area().height)
                .any(|y| buffer_row(&v, y).contains('╭') || buffer_row(&v, y).contains('╮')),
            "slash card must use a rounded border\n{}",
            v.test_backend()
        );
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.input.buffer(), "/help ");
        assert!(!v.input.overlay_open());
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "Commands"),
            "Tab must close the slash card after completing the command with a trailing space\n{}",
            v.test_backend()
        );
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(s)) if s == "/help "
        ));
    }

    #[test]
    fn completed_slash_command_paints_branch_in_composer() {
        let mut v = TuiView::headless_for_test(80, 24);
        for ch in "/res".chars() {
            v.handle_crossterm(key(ch));
        }
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.input.buffer(), "/resume ");
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "Commands"),
            "completed command must close the slash card\n{}",
            v.test_backend()
        );
        let row = find_row(&v, "/resume").expect("completed /resume in composer");
        let text = buffer_row(&v, row);
        let command_x = text.find("/resume").expect("command column") as u16;
        let buffer = v.test_backend().buffer();
        assert_eq!(buffer[(command_x, row)].fg, rgb(BRANCH));
        assert_eq!(buffer[(command_x + 1, row)].fg, rgb(BRANCH));
        let space_x = command_x + "/resume".len() as u16;
        assert_ne!(
            buffer[(space_x, row)].fg,
            rgb(BRANCH),
            "trailing space must stay default: {:?}",
            buffer[(space_x, row)].fg
        );
    }

    #[test]
    fn slash_fuzzy_accept_edits_and_argument_ghost() {
        let mut v = TuiView::headless_for_test(80, 24);
        for ch in "/ae".chars() {
            v.handle_crossterm(key(ch));
        }
        let _ = v.draw();
        assert!(
            buffer_has(&v, "/always-approve") && buffer_has(&v, "/accept-edits"),
            "{}",
            v.test_backend()
        );
        v.clear_input();
        for ch in "/comp".chars() {
            v.handle_crossterm(key(ch));
        }
        let _ = v.draw();
        assert_eq!(v.input.buffer(), "/comp");
        assert!(
            (0..v.test_backend().buffer().area().height).any(|y| {
                let row = buffer_row(&v, y);
                row.contains("/compact compaction instructions") && !row.contains("conversation")
            }),
            "ghost missing\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn completed_compact_keeps_compaction_instructions_ghost() {
        let mut v = TuiView::headless_for_test(80, 24);
        for ch in "/comp".chars() {
            v.handle_crossterm(key(ch));
        }
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.input.buffer(), "/compact ");
        let _ = v.draw();
        let row = find_row(&v, "compaction instructions").expect("argument ghost");
        let text = buffer_row(&v, row);
        assert!(
            text.contains("/compact") && !text.contains("[focus]"),
            "{text}"
        );
        let command_x = text.find("/compact").expect("command column") as u16;
        let hint_x = text.find("compaction").expect("hint column") as u16;
        let buffer = v.test_backend().buffer();
        assert_eq!(buffer[(command_x, row)].fg, rgb(BRANCH));
        assert_eq!(buffer[(hint_x, row)].fg, rgb(DIM));
    }

    fn card_body_gutter_cells(v: &TuiView) -> Vec<(String, Color)> {
        let body = v.card_layout.as_ref().expect("card").body;
        assert!(
            body.width > 0 && body.height > 0,
            "card body must be visible\n{}",
            v.test_backend()
        );
        let x = body.x.saturating_add(body.width.saturating_sub(1));
        let buf = v.test_backend().buffer();
        (0..body.height)
            .map(|row| {
                let cell = &buf[(x, body.y.saturating_add(row))];
                (cell.symbol().to_string(), cell.fg)
            })
            .collect()
    }

    #[test]
    fn help_modal_is_centered_and_not_a_bottom_card() {
        let mut v = TuiView::headless_for_test(80, 26);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(v.card_layout.is_none(), "help must not use the 8-row card");
        assert!(buffer_has(&v, "Help"), "{}", v.test_backend());
        assert!(buffer_has(&v, "[X]"), "{}", v.test_backend());
        assert!(buffer_has(&v, "/ to search"), "{}", v.test_backend());
        assert!(buffer_has(&v, "session sess-1"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Keyboard"), "{}", v.test_backend());
        assert!(buffer_has(&v, "↑/↓ nav"), "{}", v.test_backend());
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        assert!(popup.x > 0, "centered, not full width");
        assert!(popup.y > 0, "not glued to the top");
        let search_y = find_row(&v, "/ to search").expect("search");
        let buf = v.test_backend().buffer();
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        let divider_y = search_y + 1;
        assert!(
            (popup.x + 1..popup.right().saturating_sub(1))
                .any(|x| buf[(x, divider_y)].symbol() == "─"),
            "search must sit on a divider\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn help_overlay_lists_shortcuts_and_esc_closes() {
        let mut v = TuiView::headless_for_test(80, 26);
        v.echo_user("hello");
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(buffer_has(&v, "Help"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Keyboard"), "{}", v.test_backend());
        assert!(buffer_has(&v, "session sess-1"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Esc"), "{}", v.test_backend());
        for _ in 0..20 {
            assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        }
        let _ = v.draw();
        assert!(
            buffer_has(&v, "/exit") || buffer_has(&v, "/resume") || buffer_has(&v, "Commands"),
            "{}",
            v.test_backend()
        );
        assert!(
            !v.transcript
                .entries()
                .iter()
                .any(|entry| matches!(entry, TranscriptEntry::System { text, .. } if text.contains("session sess-1"))),
            "help overlay must not dump into transcript"
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.overlays.help.is_none());
        let _ = v.draw();
        assert!(!buffer_has(&v, "Keyboard") || buffer_has(&v, "hello"));
    }

    #[test]
    fn help_overlay_unfocuses_input_box() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        let input = v.input_area;
        let cell = &v.test_backend().buffer()[(input.x, input.y)];
        assert_eq!(
            cell.fg,
            rgb(INPUT_BORDER),
            "help overlay must not keep the input box focused\n{}",
            v.test_backend()
        );
        assert_ne!(cell.fg, rgb(INPUT_FOCUS));
    }

    #[test]
    fn settings_right_expands_the_focused_row() {
        let mut v = TuiView::headless_for_test(100, 40);
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        }));
        let _ = v.draw();
        for _ in 0..3 {
            assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        }
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(
            popup_has(&v, "Does not change this session"),
            "right arrow must expand the focused setting\n{}",
            v.test_backend()
        );
        assert!(!popup_has(&v, "This session only"));
        v.handle_crossterm(key_code(KeyCode::Left));
        let _ = v.draw();
        assert!(!popup_has(&v, "Does not change this session"));
    }

    #[test]
    fn settings_tui_enter_cycles_and_does_not_submit() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_input("draft");
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        }));
        let event = v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(event, Some(InputEvent::CycleSetting(SettingId::Permission)));
        assert_eq!(v.input_text(), "draft");
    }

    #[test]
    fn settings_tui_search_space_paste_and_wheel_stay_in_the_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_input("draft");
        v.overlay(OverlayCommand::Open(OverlayOpen::Settings {
            snapshot: sample_snapshot(),
        }));
        v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Char('/'),
            KeyModifiers::NONE,
        )));
        let event = v.handle_crossterm(Event::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::NONE,
        )));
        assert_eq!(event, None);
        assert_eq!(v.overlays.modal_list.query, " ");
        v.handle_crossterm(Event::Paste("theme".into()));
        assert_eq!(v.overlays.modal_list.query, " theme");
        assert_eq!(v.input_text(), "draft");
        let before = v.overlays.modal_list.selected;
        v.handle_wheel(1);
        assert_ne!(v.overlays.modal_list.selected, before);
    }

    fn seed_clickable_bash(v: &mut TuiView) {
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "help-click".into(),
            name: "bash".into(),
            summary: "echo help-click-target".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "help-click".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "echo help-click-target".into(),
            preview: "help-click-target\n".into(),
            preview_truncated: false,
            display: None,
        });
    }

    #[test]
    fn help_modal_click_outside_closes_without_selecting_scrollback() {
        let mut v = TuiView::headless_for_test(80, 40);
        seed_clickable_bash(&mut v);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        let (col, row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        assert!(row < popup.y, "click must be above the modal");
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert!(v.overlays.help.is_none(), "click outside must close");
        assert_eq!(v.focus, Focus::Input);
        assert!(v.selection.is_none());
    }

    #[test]
    fn modal_group_header_click_selects_before_fold() {
        let mut project = overlay_skill(true, true);
        project.name = "proj-skill".into();
        let mut user_skill = overlay_skill(true, true);
        user_skill.name = "user-skill".into();
        let mut v = TuiView::headless_for_test(80, 40);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![
                    overlay_item(project, SkillModalGroup::Project),
                    overlay_item(user_skill, SkillModalGroup::User),
                ],
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        let project_header = v
            .modal_row_hits
            .iter()
            .find(|(_, _, id)| id.as_deref() == Some("project"))
            .cloned()
            .expect("project group header");
        let user_header = v
            .modal_row_hits
            .iter()
            .find(|(_, _, id)| id.as_deref() == Some("user"))
            .cloned()
            .expect("user group header");
        assert_ne!(v.overlays.modal_list.selected, project_header.0);
        assert!(v.overlays.modal_list.collapsed.is_empty());

        let click = |v: &mut TuiView, rect: ratatui::layout::Rect| {
            assert!(v.handle_crossterm(mouse_down(rect.x + 2, rect.y)).is_none());
            assert!(v.handle_crossterm(mouse_up(rect.x + 2, rect.y)).is_none());
        };
        click(&mut v, project_header.1);
        assert_eq!(v.overlays.modal_list.selected, project_header.0);
        assert!(
            !v.overlays.modal_list.collapsed.contains("project"),
            "first click on an unselected group header only selects"
        );

        click(&mut v, user_header.1);
        assert_eq!(v.overlays.modal_list.selected, user_header.0);
        assert!(
            v.overlays.modal_list.collapsed.is_empty(),
            "clicking another group header only selects"
        );

        click(&mut v, user_header.1);
        assert!(
            v.overlays.modal_list.collapsed.contains("user"),
            "second click on the selected group header folds it"
        );
        assert!(!v.overlays.modal_list.collapsed.contains("project"));
    }

    #[test]
    fn resume_modal_click_inside_padding_does_not_close() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        let _ = v.draw();
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        assert!(v
            .handle_crossterm(mouse_down(popup.x + 2, popup.y + 1))
            .is_none());
        assert!(v.overlays.resume.is_some());
    }

    #[test]
    fn skills_modal_click_outside_closes_even_while_searching() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::Project
                )]
            })),
            OverlayAck::Hosted
        );
        assert!(v.handle_crossterm(key('/')).is_none());
        let _ = v.draw();
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        assert!(
            popup.x > 0 && popup.y > 0,
            "need a cell outside the popup\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(mouse_down(0, 0)).is_none());
        assert!(!v.overlay_open(OverlayKind::Skills));
    }

    #[test]
    fn resume_modal_click_outside_closes_pending_delete() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('d')).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Delete this session?"));
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        assert!(popup.x > 0 && popup.y > 0, "{}", v.test_backend());
        assert!(v.handle_crossterm(mouse_down(0, 0)).is_none());
        assert!(v.overlays.resume.is_none());
    }

    #[test]
    fn modal_close_button_closes_help() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        let close = v.overlays.modal_chrome.close_button_rect.expect("close");
        let (col, row) = (close.x + 2, close.y);
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert!(v.overlays.help.is_none());
        assert_eq!(v.focus, Focus::Input);
    }

    #[test]
    fn modal_close_button_mouse_up_does_not_steal_focus() {
        let mut v = TuiView::headless_for_test(80, 40);
        seed_clickable_bash(&mut v);
        // Pack extra collapsed bash headers so one shares the modal top-border
        // row with [X]. rebuild_hits still records those rects under the popup.
        for i in 0..24 {
            finish_view_tool(
                &mut v,
                &format!("close-pad-{i}"),
                "bash",
                &format!("echo close-pad-{i}"),
            );
            let id = v.transcript.entries().last().expect("padded tool").id();
            v.transcript.set_collapsed(id, true);
        }
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        let close = v.overlays.modal_chrome.close_button_rect.expect("close");
        let (col, row) = (close.x + 2, close.y);
        let click = Position::new(col, row);
        let &(target, hit) = v
            .header_hits
            .iter()
            .find(|(_, rect)| rect.contains(click) || rect.intersects(close))
            .expect("tool header must overlap [X] so a leak would steal focus / toggle collapse");
        assert_eq!(hit.y, close.y, "header under [X] (y={})", close.y);
        let id = target.entry_id();
        let collapsed_before = v.member_collapsed(id);
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert!(v.overlays.help.is_none());
        assert_eq!(v.focus, Focus::Input);
        assert!(v.selection.is_none());
        assert_eq!(
            v.member_collapsed(id),
            collapsed_before,
            "closing [X] must not fold the overlapping tool header"
        );
    }

    #[test]
    fn permission_hides_skills_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![SkillsOverlayItem::Skill {
                    skill: overlay_skill(true, true),
                    group: SkillModalGroup::Project,
                }]
            })),
            OverlayAck::Hosted
        );
        v.set_permission_ask(Some(("bash", "echo")));
        let _ = v.draw();
        assert!(v.overlay_open(OverlayKind::Skills));
        assert!(v.overlays.modal_chrome.popup_area.is_none());
        assert!(buffer_has(&v, "Run"), "{}", v.test_backend());
    }

    #[test]
    fn open_skills_closes_session_picker() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([picker_entry(
                "/tmp/first.jsonl",
                "First conversation",
                "first",
            )])
            .to_vec(),
        }));
        assert!(v.overlays.resume.is_some());
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![SkillsOverlayItem::Skill {
                    skill: overlay_skill(true, true),
                    group: SkillModalGroup::Project,
                }]
            })),
            OverlayAck::Hosted
        );
        assert!(v.overlays.resume.is_none());
    }

    #[test]
    fn resume_picker_preserves_composer_draft() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.handle_crossterm(key('h')).is_none());
        assert!(v.handle_crossterm(key('i')).is_none());
        assert_eq!(v.input.buffer(), "hi");
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert_eq!(
            v.input.buffer(),
            "hi",
            "opening resume must not wipe a draft"
        );
        v.overlay(OverlayCommand::Close(OverlayKind::Resume));
        assert_eq!(
            v.input.buffer(),
            "hi",
            "closing resume must not wipe a draft"
        );
    }

    #[test]
    fn open_resume_closes_skills_mcps_and_help() {
        let mut v = TuiView::headless_for_test(80, 24);
        let entries = [picker_entry(
            "/tmp/first.jsonl",
            "First conversation",
            "first",
        )];
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![SkillsOverlayItem::Skill {
                    skill: overlay_skill(true, true),
                    group: SkillModalGroup::Project,
                }]
            })),
            OverlayAck::Hosted
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        assert!(v.overlays.skills.is_none());

        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] })),
            OverlayAck::Hosted
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        assert!(v.overlays.mcps.is_none());

        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        assert!(v.overlays.help.is_none());
        assert!(v.overlays.skills.is_none());
        assert!(v.overlays.mcps.is_none());
    }

    #[test]
    fn copy_overlay_no_assistant_toasts() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy { items: vec![] }));
        assert!(v.overlays.copy.is_none());
        let _ = v.draw();
        assert!(
            buffer_has(&v, "no assistant reply to copy"),
            "empty copy overlay must toast\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn copy_overlay_two_assistants_selects_newest() {
        let items = vec!["newest reply".to_string(), "older reply".to_string()];
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy { items }));
        assert_eq!(
            v.overlays.copy.as_ref().map(|overlay| overlay.selected),
            Some(0)
        );
        assert_eq!(
            v.overlays
                .copy
                .as_ref()
                .map(|overlay| overlay.items[0].as_str()),
            Some("newest reply")
        );
        let _ = v.draw();
        assert!(buffer_has(&v, "Copy"), "{}", v.test_backend());
        assert!(buffer_has(&v, "newest reply"), "{}", v.test_backend());
    }

    #[tokio::test]
    async fn copy_overlay_enter_copies_newest_full_content() {
        let clipboard = MemoryClipboard::new();
        let mut v = TuiView::headless_for_test(40, 24);
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        let newest =
            "newest assistant reply that overflows the copy card preview width\nand a second line";
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec![newest.into(), "older reply".into()],
        }));
        let _ = v.draw();
        assert!(buffer_has(&v, "newest assistant"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "second line"),
            "preview must not show later lines\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(v.overlays.copy.is_none(), "Enter closes the copy overlay");
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), vec![newest.to_string()]);
        tick_until_toast(&mut v, "Copied assistant reply").await;
    }

    #[test]
    fn copy_overlay_is_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_clickable_bash(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .is_none());
        assert!(
            v.overlays.copy.is_some(),
            "Ctrl+D must not EOF while copy is open"
        );

        let _ = v.draw();
        let (col, row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        let card = v.card_layout.as_ref().expect("copy card").outer;
        assert!(
            row < card.y,
            "click target must be above the copy card ({row} < {})",
            card.y
        );
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert_eq!(
            v.focus,
            Focus::Input,
            "click outside copy must not enter scrollback"
        );
        assert!(v.selection.is_none());
        assert!(v.overlays.copy.is_some());
        assert!(!v.slash_card_open());
    }

    #[test]
    fn set_permission_preview_closes_copy_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        assert!(v.overlays.copy.is_some());
        v.set_permission_preview("search_replace", &edit_permission_preview("src/main.rs"));
        assert!(
            v.overlays.copy.is_none(),
            "edit-permission preview must close the copy overlay"
        );
    }

    fn sample_status_lines() -> Vec<(String, String)> {
        vec![
            ("model".into(), "grok-4".into()),
            ("permission".into(), "default".into()),
            (
                "tokens".into(),
                format!("— / {} (compact 85%)", fmt_tokens(256_000)),
            ),
            ("session".into(), "sess-uuid".into()),
            ("cwd".into(), "~/work".into()),
            ("endpoint".into(), "api.example.com".into()),
        ]
    }

    #[test]
    fn status_overlay_six_labels_and_secret_stripping() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        let _ = v.draw();
        assert!(buffer_has(&v, "Status"), "{}", v.test_backend());
        assert!(buffer_has(&v, "api.example.com"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "secret"),
            "status must not leak URL userinfo\n{}",
            v.test_backend()
        );
        assert!(matches!(
            parse_input("/status extra"),
            ParsedInput::Slash(SlashCommand::InvalidUsage {
                command: "/status",
                usage: "/status"
            })
        ));
    }

    #[tokio::test]
    async fn status_overlay_enter_copies_without_closing() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_clipboard(MemoryClipboard::new());
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(
            v.overlays.status.is_some(),
            "Enter must not close the status overlay"
        );
        assert!(v.handle_crossterm(key('x')).is_none());
        assert!(
            v.overlays.status.is_some(),
            "printable keys must be swallowed"
        );
    }

    #[test]
    fn status_overlay_is_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_clickable_bash(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .is_none());
        assert!(
            v.overlays.status.is_some(),
            "Ctrl+D must not EOF while status is open"
        );

        let _ = v.draw();
        let (col, row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        let card = v.card_layout.as_ref().expect("status card").outer;
        assert!(
            row < card.y,
            "click target must be above the status card ({row} < {})",
            card.y
        );
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert_eq!(
            v.focus,
            Focus::Input,
            "click outside status must not enter scrollback"
        );
        assert!(v.selection.is_none());
        assert!(v.overlays.status.is_some());
        assert!(!v.slash_card_open());
    }

    #[test]
    fn open_status_closes_copy() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        assert!(v.overlays.copy.is_some());
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        assert!(v.overlays.status.is_some());
        assert!(v.overlays.copy.is_none(), "opening status must close copy");
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        assert!(v.overlays.copy.is_some());
        assert!(
            v.overlays.status.is_none(),
            "opening copy must close status"
        );
    }

    #[test]
    fn set_permission_preview_closes_status_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        assert!(v.overlays.status.is_some());
        v.set_permission_preview("search_replace", &edit_permission_preview("src/main.rs"));
        assert!(
            v.overlays.status.is_none(),
            "edit-permission preview must close the status overlay"
        );
    }

    #[test]
    fn set_permission_ask_closes_status_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        assert!(v.overlays.status.is_some());
        v.set_permission_ask(Some(("bash", "echo hi")));
        assert!(
            v.overlays.status.is_none(),
            "permission ask must close the status overlay"
        );
    }

    struct SampleModel {
        current: String,
        entries: Vec<ModelCatalogEntry>,
    }

    fn sample_model_overlay() -> SampleModel {
        SampleModel {
            current: "grok-4".into(),
            entries: vec![
                ModelCatalogEntry {
                    id: "grok-4".into(),
                    name: "Grok 4".into(),
                    context_window: Some(256_000),
                    max_completion_tokens: Some(8192),
                },
                ModelCatalogEntry {
                    id: "grok-3".into(),
                    name: "grok-3".into(),
                    context_window: None,
                    max_completion_tokens: None,
                },
            ],
        }
    }

    #[test]
    fn model_overlay_current_row_prefix() {
        let overlay = sample_model_overlay();
        assert_eq!(overlay.current, "grok-4");
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: overlay.current,
            entries: overlay.entries,
        }));
        let _ = v.draw();
        assert!(buffer_has(&v, "Model"), "{}", v.test_backend());
        assert!(buffer_has(&v, "› grok-4"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Grok 4"), "{}", v.test_backend());
        assert!(buffer_has(&v, "grok-3"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "› grok-3"),
            "only the current model gets the › prefix\n{}",
            v.test_backend()
        );
        assert!(!v.slash_card_open());
    }

    #[test]
    fn model_overlay_enter_on_current_closes() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: sample_model_overlay().current,
            entries: sample_model_overlay().entries,
        }));
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(
            v.overlays.model.is_none(),
            "Enter on the current model must close the card without SetModel"
        );
    }

    #[test]
    fn model_overlay_enter_on_other_emits_model_id() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: sample_model_overlay().current,
            entries: sample_model_overlay().entries,
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(
            v.overlays.model.as_ref().map(|overlay| overlay.selected),
            Some(1)
        );
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(ref line)) if line == "/model grok-3"
        ));
        assert!(
            v.overlays.model.is_some(),
            "Enter on another id leaves the card open until SetModel succeeds"
        );
    }

    #[test]
    fn model_overlay_is_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_clickable_bash(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: sample_model_overlay().current,
            entries: sample_model_overlay().entries,
        }));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .is_none());
        assert!(
            v.overlays.model.is_some(),
            "Ctrl+D must not EOF while model is open"
        );

        let _ = v.draw();
        let (col, row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        let card = v.card_layout.as_ref().expect("model card").outer;
        assert!(
            row < card.y,
            "click target must be above the model card ({row} < {})",
            card.y
        );
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert_eq!(
            v.focus,
            Focus::Input,
            "click outside model must not enter scrollback"
        );
        assert!(v.selection.is_none());
        assert!(v.overlays.model.is_some());
        assert!(!v.slash_card_open());
    }

    #[test]
    fn open_model_closes_copy_and_status() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: sample_model_overlay().current,
            entries: sample_model_overlay().entries,
        }));
        assert!(v.overlays.model.is_some());
        assert!(v.overlays.copy.is_none(), "opening model must close copy");
        assert!(
            v.overlays.status.is_none(),
            "opening model must close status"
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        assert!(
            v.overlays.model.is_none(),
            "opening status must close model"
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: sample_model_overlay().current,
            entries: sample_model_overlay().entries,
        }));
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        assert!(v.overlays.copy.is_some());
        assert!(v.overlays.model.is_none(), "opening copy must close model");
    }

    #[test]
    fn set_permission_preview_closes_model_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: sample_model_overlay().current,
            entries: sample_model_overlay().entries,
        }));
        assert!(v.overlays.model.is_some());
        v.set_permission_preview("search_replace", &edit_permission_preview("src/main.rs"));
        assert!(
            v.overlays.model.is_none(),
            "edit-permission preview must close the model overlay"
        );
    }

    #[test]
    fn set_permission_ask_closes_model_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: sample_model_overlay().current,
            entries: sample_model_overlay().entries,
        }));
        assert!(v.overlays.model.is_some());
        v.set_permission_ask(Some(("bash", "echo hi")));
        assert!(
            v.overlays.model.is_none(),
            "permission ask must close the model overlay"
        );
    }

    #[test]
    fn ctrl_m_is_enter_not_model_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key('i'));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('m'), KeyModifiers::CONTROL))
            .is_none());
        assert!(
            v.overlays.model.is_none(),
            "ctrl_char(..., 'm') must not bind /model (TTY maps Ctrl+M to Enter)"
        );
        assert_eq!(v.input.buffer(), "hi");
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(ref line)) if line == "hi"
        ));
        assert!(v.overlays.model.is_none());
    }

    #[test]
    fn ctrl_enter_while_running_is_steer_submit() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![],
        });
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key('i'));
        assert!(
            matches!(
                v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL)),
                Some(InputEvent::SteerSubmit)
            ),
            "composer Ctrl+Enter while a turn is running must emit SteerSubmit"
        );
    }

    #[test]
    fn ctrl_o_is_steer_submit() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key('i'));
        assert!(
            matches!(
                v.handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL)),
                Some(InputEvent::SteerSubmit)
            ),
            "composer Ctrl+O must emit SteerSubmit"
        );
    }

    #[test]
    fn rename_overlay_empty_enter_does_not_append() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: String::new(),
        }));
        assert!(v.overlays.rename.is_some());
        assert!(
            v.handle_crossterm(key_enter()).is_none(),
            "empty Enter must not emit /rename"
        );
        assert!(
            v.overlays.rename.is_none(),
            "empty Enter closes the rename overlay without writing"
        );

        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "   ".into(),
        }));
        assert!(
            v.handle_crossterm(key_enter()).is_none(),
            "whitespace Enter must not emit /rename"
        );
        assert!(
            v.overlays.rename.is_none(),
            "whitespace Enter closes without appending"
        );
    }

    #[test]
    fn rename_overlay_paste_is_not_swallowed() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "hello".into(),
        }));
        assert!(v.handle_crossterm(Event::Paste(" world".into())).is_none());
        assert_eq!(
            v.overlays
                .rename
                .as_ref()
                .map(|overlay| overlay.buffer.as_str()),
            Some("hello world")
        );
        assert!(
            v.input_is_empty(),
            "paste must write the title buffer, not the prompt"
        );

        let mut copy = TuiView::headless_for_test(80, 24);
        copy.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        assert!(copy
            .handle_crossterm(Event::Paste("stolen".into()))
            .is_none());
        assert!(
            copy.input_is_empty(),
            "copy overlay must swallow paste unlike rename"
        );
        assert_eq!(
            copy.overlays
                .copy
                .as_ref()
                .map(|overlay| overlay.items[0].as_str()),
            Some("hello from assistant")
        );
    }

    #[test]
    fn rename_overlay_enter_emits_rename_line() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "  Fix picker wrap  ".into(),
        }));
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(ref line)) if line == "/rename Fix picker wrap"
        ));
        assert!(
            v.overlays.rename.is_none(),
            "nonempty Enter closes after submit"
        );
    }

    #[test]
    fn rename_overlay_is_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_clickable_bash(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "hello".into(),
        }));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .is_none());
        assert!(
            v.overlays.rename.is_some(),
            "Ctrl+D must not EOF while rename is open"
        );

        let _ = v.draw();
        assert!(buffer_has(&v, "Rename"), "{}", v.test_backend());
        assert!(buffer_has(&v, "hello"), "{}", v.test_backend());
        let (col, row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        let card = v.card_layout.as_ref().expect("rename card").outer;
        assert!(
            row < card.y,
            "click target must be above the rename card ({row} < {})",
            card.y
        );
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert_eq!(
            v.focus,
            Focus::Input,
            "click outside rename must not enter scrollback"
        );
        assert!(v.selection.is_none());
        assert!(v.overlays.rename.is_some());
        assert!(!v.slash_card_open());
    }

    #[test]
    fn open_rename_closes_copy_status_model() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "hello".into(),
        }));
        assert!(v.overlays.rename.is_some());
        assert!(v.overlays.copy.is_none(), "opening rename must close copy");
        assert!(
            v.overlays.status.is_none(),
            "opening rename must close status"
        );
        assert!(
            v.overlays.model.is_none(),
            "opening rename must close model"
        );

        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        assert!(
            v.overlays.rename.is_none(),
            "opening status must close rename"
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "hello".into(),
        }));
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: sample_model_overlay().current,
            entries: sample_model_overlay().entries,
        }));
        assert!(
            v.overlays.rename.is_none(),
            "opening model must close rename"
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "hello".into(),
        }));
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        assert!(v.overlays.copy.is_some());
        assert!(
            v.overlays.rename.is_none(),
            "opening copy must close rename"
        );
    }

    #[test]
    fn set_permission_preview_closes_rename_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "hello".into(),
        }));
        assert!(v.overlays.rename.is_some());
        v.set_permission_preview("search_replace", &edit_permission_preview("src/main.rs"));
        assert!(
            v.overlays.rename.is_none(),
            "edit-permission preview must close the rename overlay"
        );
    }

    #[test]
    fn set_permission_ask_closes_rename_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "hello".into(),
        }));
        assert!(v.overlays.rename.is_some());
        v.set_permission_ask(Some(("bash", "echo hi")));
        assert!(
            v.overlays.rename.is_none(),
            "permission ask must close the rename overlay"
        );
    }

    #[test]
    fn model_overlay_scrollbar_when_more_than_eight() {
        let entries: Vec<ModelCatalogEntry> = (0..9)
            .map(|i| ModelCatalogEntry {
                id: format!("m{i}"),
                name: format!("m{i}"),
                context_window: None,
                max_completion_tokens: None,
            })
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: "m0".into(),
            entries,
        }));
        let _ = v.draw();
        let gutter = card_body_gutter_cells(&v);
        assert_eq!(gutter.len(), MAX_BODY_ROWS);
        assert!(
            gutter.iter().all(|(sym, _)| !sym.trim().is_empty()),
            "model card with n > 8 must paint a scrollbar gutter\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn overlay_page_keys_move_selection_by_page() {
        let points: Vec<RewindPick> = (0..10)
            .map(|i| RewindPick {
                prompt_index: i,
                preview: format!("turn {i}"),
            })
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker { points }));
        assert_eq!(
            v.overlays.rewind.as_ref().map(RewindState::selected),
            Some(9)
        );
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert_eq!(
            v.overlays.rewind.as_ref().map(RewindState::selected),
            Some(1)
        );
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert_eq!(
            v.overlays.rewind.as_ref().map(RewindState::selected),
            Some(0)
        );
    }

    #[test]
    fn set_queue_keeps_queued_prompt_views() {
        let mut v = TuiView::headless_for_test(80, 24);
        let item = QueuedPromptView {
            prompt_id: "q1".into(),
            preview: "hello".into(),
            text: "hello\nworld".into(),
            kind: QueuedKind::Prompt,
            inject: false,
            leased: false,
            image_spans: Vec::new(),
        };
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("r1".into()),
            queued: vec![item.clone()],
        });
        assert_eq!(v.queued, vec![item]);
    }

    fn queued_view(id: &str, text: &str) -> QueuedPromptView {
        QueuedPromptView {
            prompt_id: id.into(),
            preview: text.into(),
            text: text.into(),
            image_spans: Vec::new(),
            kind: QueuedKind::Prompt,
            inject: false,
            leased: false,
        }
    }

    fn seed_two_queued(v: &mut TuiView) {
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
        });
    }

    fn seed_queued_n(v: &mut TuiView, n: usize) {
        let queued = (0..n)
            .map(|i| queued_view(&format!("id-{i}"), &format!("queued-item-{i:02}")))
            .collect();
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued,
        });
    }

    fn focus_queue(v: &mut TuiView) {
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
    }

    #[test]
    fn set_queue_auto_shows_unfocused() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        let pane = v.overlays.queue.as_ref().expect("auto-show");
        assert!(!pane.focused, "auto-show must not steal focus");
        assert_eq!(pane.selected, 1, "select the last enqueued row");
        assert!(!v.modal_overlay_open());
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "Enter send now"),
            "unfocused footer must not use the queue hint\n{}",
            v.test_backend()
        );
        assert!(buffer_has(&v, "queued 2"), "{}", v.test_backend());
        assert!(buffer_has(&v, "≡ Queue 2 queued"), "{}", v.test_backend());
        assert!(buffer_has(&v, "↳"), "{}", v.test_backend());
        assert!(buffer_has(&v, "↑ to review"), "{}", v.test_backend());
    }

    #[test]
    fn painted_queue_does_not_take_the_slash_card_slot() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        let _ = v.draw();
        assert!(
            v.card_layout.is_none(),
            "unfocused queue must not allocate the Commands/Queue card\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn set_queue_growth_keeps_unfocused_and_selects_newest() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![queued_view("a", "alpha")],
        });
        v.overlays.queue.as_mut().expect("pane").focused = false;
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
        });
        let pane = v.overlays.queue.as_ref().expect("still visible");
        assert!(!pane.focused);
        assert_eq!(pane.selected, 1);
    }

    #[test]
    fn set_queue_empty_hides_pane() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![],
        });
        assert!(v.overlays.queue.is_none());
    }

    #[test]
    fn unfocused_queue_does_not_steal_composer_keys() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").focused = false;
        assert!(
            !v.modal_overlay_open(),
            "unfocused queue must not count as modal"
        );
        assert!(v.handle_crossterm(key('x')).is_none());
        assert_eq!(
            v.input.buffer(),
            "x",
            "unfocused queue must type into the composer"
        );
        assert!(
            matches!(
                v.handle_crossterm(key_enter()),
                Some(InputEvent::Line(s)) if s == "x"
            ),
            "unfocused queue Enter must submit composer, not Send now"
        );
    }

    #[test]
    fn focused_queue_still_steals_keys() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(v.modal_overlay_open());
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
            "Open(Queue) must focus"
        );
        assert!(matches!(
            v.handle_crossterm(key('j')),
            Some(InputEvent::QueueReorder { .. })
        ));
        assert!(
            v.input.is_empty(),
            "focused queue must not type into composer"
        );
    }

    #[test]
    fn empty_input_up_opens_queue_pane_when_queued() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.input.remember("previous prompt".into());
        seed_two_queued(&mut v);
        assert!(v.input.is_empty());
        assert_eq!(v.focus, Focus::Input);
        assert!(!v.modal_overlay_open());
        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
            "empty ↑ with queued prompts must focus the auto-shown queue pane"
        );
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(1));
        assert!(
            v.input.is_empty(),
            "opening the queue pane must not load input history"
        );
        let _ = v.draw();
        assert!(buffer_has(&v, "≡ Queue 2 queued"), "{}", v.test_backend());
        assert!(buffer_has(&v, "↳"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "↑ to review"),
            "focused list must drop the unfocused hint\n{}",
            v.test_backend()
        );
        assert!(
            buffer_has(
                &v,
                "↑/↓ · j/k reorder · e edit · d delete · Enter send now · Esc back"
            ),
            "{}",
            v.test_backend()
        );
        assert!(!buffer_has(&v, "Ctrl+Enter"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Esc back"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "Esc close"), "{}", v.test_backend());
    }

    #[test]
    fn empty_input_up_stays_history_when_queue_empty() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.input.remember("previous prompt".into());
        assert!(v.queued.is_empty());
        assert!(v.input.is_empty());
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.input.buffer(), "previous prompt");
        assert!(v.overlays.queue.is_none());
    }

    #[test]
    fn nonempty_input_up_does_not_open_queue_pane() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.handle_crossterm(key('x'));
        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "↑ with a nonempty draft must not focus the auto-shown pane"
        );
    }

    #[test]
    fn empty_up_focuses_auto_shown_queue() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| pane.focused));
        assert!(v.modal_overlay_open());
    }

    #[test]
    fn focused_esc_unfocuses_and_keeps_list() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        let pane = v.overlays.queue.as_ref().expect("list stays");
        assert!(!pane.focused);
        assert!(!v.modal_overlay_open());
        let _ = v.draw();
        assert!(buffer_has(&v, "≡ Queue 2 queued"), "{}", v.test_backend());
        assert!(buffer_has(&v, "↑ to review"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key('x')).is_none());
        assert_eq!(v.input.buffer(), "x");
    }

    #[test]
    fn focused_queue_footer_says_esc_back_not_close() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        let _ = v.draw();
        assert!(buffer_has(&v, "Esc back"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "Esc close"), "{}", v.test_backend());
    }

    #[test]
    fn unfocused_esc_does_not_hide_queue() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.overlays.queue.is_some());
    }

    #[test]
    fn empty_enter_send_now_unfocused_sends_head_not_selected() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        assert!(v.input.is_empty());
        assert!(v
            .overlays
            .queue
            .as_ref()
            .is_some_and(|pane| !pane.focused && pane.selected == 1));
        assert!(
            matches!(
                v.handle_crossterm(key_enter()),
                Some(InputEvent::QueueSendNow(ref id)) if id == "a"
            ),
            "unfocused empty Enter sends the queue head, not the selected row"
        );
        assert!(v
            .overlays
            .queue
            .as_ref()
            .is_some_and(|pane| !pane.focused && pane.selected == 1));
    }

    #[test]
    fn empty_enter_send_now_whitespace_sends_head() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.set_input("   ");
        assert!(v
            .overlays
            .queue
            .as_ref()
            .is_some_and(|pane| !pane.focused && pane.selected == 1));
        assert!(
            matches!(
                v.handle_crossterm(key_enter()),
                Some(InputEvent::QueueSendNow(ref id)) if id == "a"
            ),
            "trim-empty composer Enter sends the queue head, not the selected row"
        );
    }

    #[test]
    fn empty_ctrl_enter_send_now_unfocused_sends_head() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some(InputEvent::QueueSendNow(ref id)) if id == "a"
        ));
    }

    #[test]
    fn parked_image_continuation_survives_queue_edit_and_ctrl_c_draft() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        assert!(v
            .input
            .insert_image("shot.png", protocol::ImageRef::path("/tmp/shot.png")));
        v.handle_crossterm(key('\\'));
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert_eq!(v.input.buffer(), "");
        let draft = v.input_draft();
        assert!(
            draft.text.contains("[Image: shot.png]"),
            "Ctrl+C draft must include the parked continuation: {}",
            draft.text
        );
        assert_eq!(draft.image_spans.len(), 1);
        assert_eq!(
            draft.image_spans[0].image,
            protocol::ImageRef::path("/tmp/shot.png")
        );

        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(matches!(
            v.handle_crossterm(key('e')),
            Some(InputEvent::QueueBeginEdit(ref id)) if id == "a"
        ));
        assert_eq!(v.input.buffer(), "alpha");
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC {
                edit_stash: Some(stash),
                ..
            }) if stash.text.contains("[Image: shot.png]") && stash.image_spans.len() == 1
        ));

        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        assert!(v
            .input
            .insert_image("shot.png", protocol::ImageRef::path("/tmp/shot.png")));
        v.handle_crossterm(key('\\'));
        assert!(v.handle_crossterm(key_enter()).is_none());
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(v.handle_crossterm(key('e')).is_some());
        assert!(matches!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::QueueAbortEdit { drain: true })
        ));
        assert!(
            v.input.buffer().contains("[Image: shot.png]"),
            "cancelling the edit must restore the parked image: {}",
            v.input.buffer()
        );
        assert_eq!(v.input.image_spans().len(), 1);
        match v.handle_crossterm(key_enter()) {
            Some(InputEvent::ComposerSubmit(submission)) => {
                assert_eq!(submission.image_spans.len(), 1);
                assert_eq!(
                    submission.image_spans[0].image,
                    protocol::ImageRef::path("/tmp/shot.png")
                );
            }
            other => panic!("restored continuation must still submit: {other:?}"),
        }
    }

    #[test]
    fn empty_ctrl_enter_keeps_parked_image_continuation() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        assert!(v
            .input
            .insert_image("shot.png", protocol::ImageRef::path("/tmp/shot.png")));
        v.handle_crossterm(key('\\'));
        assert!(
            v.handle_crossterm(key_enter()).is_none(),
            "backslash Enter parks the continuation"
        );
        assert_eq!(v.input.buffer(), "");
        let event = v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(
            event.is_none(),
            "empty Ctrl+Enter must keep the parked continuation, not send the queue head: {event:?}"
        );
        let submitted = v.handle_crossterm(key_enter());
        match submitted {
            Some(InputEvent::ComposerSubmit(submission)) => {
                assert!(
                    submission.text.contains("[Image: shot.png]"),
                    "{}",
                    submission.text
                );
                assert_eq!(submission.image_spans.len(), 1);
                assert_eq!(
                    submission.image_spans[0].image,
                    protocol::ImageRef::path("/tmp/shot.png")
                );
            }
            other => panic!("plain Enter should submit the parked image continuation: {other:?}"),
        }
    }

    #[test]
    fn empty_ctrl_o_send_now_whitespace_sends_head() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.set_input("   ");
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            Some(InputEvent::QueueSendNow(ref id)) if id == "a"
        ));
    }

    #[test]
    fn empty_ctrl_enter_send_now_idle_is_none() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: None,
            queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
        });
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL))
            .is_none());
    }

    #[test]
    fn queue_growth_selects_inserted_row_not_the_old_tail() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![
                queued_view("a", "alpha"),
                queued_view("d", "delta"),
                queued_view("b", "beta"),
            ],
        });
        let pane = v.overlays.queue.as_ref().expect("list stays open");
        assert_eq!(pane.selected, 1);
        assert_eq!(v.queued[pane.selected].prompt_id, "d");
    }

    #[test]
    fn queue_growth_selects_appended_tail() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![
                queued_view("a", "alpha"),
                queued_view("b", "beta"),
                queued_view("c", "gamma"),
            ],
        });
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(2));
    }

    #[test]
    fn empty_enter_send_now_idle_is_none() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: None,
            queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
        });
        assert!(v.transcript.running_prompt_id().is_none());
        assert!(!v.queued.is_empty());
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
        assert!(
            v.handle_crossterm(key_enter()).is_none(),
            "idle empty Enter must not Send now"
        );
        v.set_input("   ");
        assert!(
            v.handle_crossterm(key_enter()).is_none(),
            "idle whitespace Enter must not emit Line"
        );
    }

    #[test]
    fn empty_enter_send_now_while_editing_is_none() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.set_input("");
        assert!(v.editing_queue.is_some());
        assert!(v.transcript.running_prompt_id().is_some());
        assert!(
            v.handle_crossterm(key_enter()).is_none(),
            "empty Enter while editing stays a noop"
        );
        assert!(v.editing_queue.is_some());
    }

    #[test]
    fn focused_down_on_last_row_returns_to_composer() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "Down off the last row must unfocus, not hide"
        );
        assert!(v.handle_crossterm(key('z')).is_none());
        assert_eq!(v.input.buffer(), "z");
    }

    #[test]
    fn queue_pane_j_swaps_local_rows_before_actor_ack() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![
                queued_view("a", "alpha"),
                queued_view("b", "beta"),
                queued_view("c", "gamma"),
            ],
        });
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(matches!(
            v.handle_crossterm(key('j')),
            Some(InputEvent::QueueReorder { ref prompt_id, delta })
                if prompt_id == "a" && delta == 1
        ));
        assert_eq!(
            v.queued
                .iter()
                .map(|item| item.prompt_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a", "c"],
            "j must swap local rows so a repeated key uses the same prompt_id"
        );
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(1));
        assert!(matches!(
            v.handle_crossterm(key('j')),
            Some(InputEvent::QueueReorder { ref prompt_id, delta })
                if prompt_id == "a" && delta == 1
        ));
        assert_eq!(
            v.queued
                .iter()
                .map(|item| item.prompt_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "c", "a"]
        );
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(2));
    }

    #[test]
    fn queue_pane_j_k_emit_reorder_and_move_selection() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(matches!(
            v.handle_crossterm(key('j')),
            Some(InputEvent::QueueReorder { ref prompt_id, delta })
                if prompt_id == "a" && delta == 1
        ));
        assert_eq!(
            v.overlays.queue.as_ref().map(|pane| pane.selected),
            Some(1),
            "j must move selection with the swapped row"
        );
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![queued_view("b", "beta"), queued_view("a", "alpha")],
        });
        assert!(matches!(
            v.handle_crossterm(key('k')),
            Some(InputEvent::QueueReorder { ref prompt_id, delta })
                if prompt_id == "a" && delta == -1
        ));
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(0));
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![queued_view("a", "alpha"), queued_view("b", "beta")],
        });
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        assert!(
            v.handle_crossterm(key('j')).is_none(),
            "j at the last row is a no-op"
        );
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(1));
    }

    #[test]
    fn queue_pane_d_emits_remove() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(matches!(
            v.handle_crossterm(key('d')),
            Some(InputEvent::QueueRemove(ref id)) if id == "a"
        ));
        assert!(v.overlays.queue.is_some());
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![queued_view("b", "beta")],
        });
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(0));
        assert!(matches!(
            v.handle_crossterm(key('d')),
            Some(InputEvent::QueueRemove(ref id)) if id == "b"
        ));
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![],
        });
        assert!(
            v.overlays.queue.is_none(),
            "removing the last queued item must close the pane"
        );
    }

    #[test]
    fn e_stashes_draft_and_loads_row_without_take() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        v.set_input("old draft");
        assert!(matches!(
            v.handle_crossterm(key('e')),
            Some(InputEvent::QueueBeginEdit(ref id)) if id == "a"
        ));
        assert_eq!(v.input.buffer(), "alpha");
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
        assert_eq!(v.queued.len(), 2);
    }

    #[test]
    fn queue_edit_image_span_invalid_leaves_row_and_composer() {
        let mut v = TuiView::headless_for_test(80, 24);
        let bad = protocol::ImageSpan {
            id: "bad".into(),
            start: 0,
            end: "alpha".len(),
            placeholder: "[Image: missing]".into(),
            image: protocol::ImageRef::path("/tmp/a.png"),
        };
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![QueuedPromptView {
                prompt_id: "a".into(),
                preview: "alpha".into(),
                text: "alpha".into(),
                image_spans: vec![bad],
                kind: QueuedKind::Prompt,
                inject: false,
                leased: false,
            }],
        });
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        v.set_input("old draft");
        let event = v.handle_crossterm(key('e'));
        assert!(
            event.is_none(),
            "invalid spans must not begin edit: {event:?}"
        );
        assert_eq!(v.input.buffer(), "old draft");
        assert!(v.input.image_spans().is_empty());
        assert!(v.editing_queue.is_none());
        assert_eq!(v.queued.len(), 1);
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
            "rejected edit must leave the queue row focused"
        );
        v.tick(Instant::now());
        assert!(
            buffer_has(&v, "image attachment state invalid"),
            "{}",
            v.test_backend()
        );
    }

    #[test]
    fn queue_edit_image_span_loads_chip_from_row() {
        let mut v = TuiView::headless_for_test(80, 24);
        let placeholder = "[Image: a.png]";
        let text = format!("{placeholder} look");
        let span = protocol::ImageSpan {
            id: "img".into(),
            start: 0,
            end: placeholder.len(),
            placeholder: placeholder.into(),
            image: protocol::ImageRef::path("/tmp/a.png"),
        };
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![QueuedPromptView {
                prompt_id: "a".into(),
                preview: text.clone(),
                text: text.clone(),
                image_spans: vec![span.clone()],
                kind: QueuedKind::Prompt,
                inject: false,
                leased: false,
            }],
        });
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let event = v.handle_crossterm(key('e'));
        assert!(matches!(
            event,
            Some(InputEvent::QueueBeginEdit(ref id)) if id == "a"
        ));
        assert_eq!(v.input.buffer(), text);
        assert_eq!(v.input.image_spans(), &[span]);
    }

    fn queue_row_with_span(text: &str, span: protocol::ImageSpan) -> QueuedPromptView {
        QueuedPromptView {
            prompt_id: "a".into(),
            preview: text.into(),
            text: text.into(),
            image_spans: vec![span],
            kind: QueuedKind::Prompt,
            inject: false,
            leased: false,
        }
    }

    fn open_row_for_edit(v: &mut TuiView, row: QueuedPromptView) {
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![row],
        });
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
    }

    #[test]
    fn queue_edit_image_span_save_keeps_loaded_chip() {
        let mut v = TuiView::headless_for_test(80, 24);
        let placeholder = "[Image: a.png]";
        let text = format!("{placeholder} look");
        let span = protocol::ImageSpan {
            id: "img".into(),
            start: 0,
            end: placeholder.len(),
            placeholder: placeholder.into(),
            image: protocol::ImageRef::path("/tmp/a.png"),
        };
        open_row_for_edit(&mut v, queue_row_with_span(&text, span.clone()));
        assert!(v.handle_crossterm(key('e')).is_some());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::QueueEdit {
                prompt_id,
                text: saved,
                image_spans,
                then: QueueEditThen::None,
            }) if prompt_id == "a" && saved == text && image_spans == vec![span]
        ));
    }

    #[test]
    fn queue_edit_image_span_delete_chip_saves_empty() {
        let mut v = TuiView::headless_for_test(80, 24);
        let placeholder = "[Image: a.png]";
        let text = format!("{placeholder} look");
        let span = protocol::ImageSpan {
            id: "img".into(),
            start: 0,
            end: placeholder.len(),
            placeholder: placeholder.into(),
            image: protocol::ImageRef::path("/tmp/a.png"),
        };
        open_row_for_edit(&mut v, queue_row_with_span(&text, span));
        assert!(v.handle_crossterm(key('e')).is_some());
        let tail = " look";
        for _ in 0..tail.len() {
            assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
        }
        assert!(v.handle_crossterm(key_code(KeyCode::Backspace)).is_none());
        assert_eq!(v.input.buffer(), tail);
        assert!(v.input.image_spans().is_empty());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::QueueEdit {
                prompt_id,
                text: saved,
                image_spans,
                then: QueueEditThen::None,
            }) if prompt_id == "a" && saved == tail && image_spans.is_empty()
        ));
    }

    #[test]
    fn queue_pane_enter_emits_send_now() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::QueueSendNow(ref id)) if id == "b"
        ));
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "Enter send-now unfocuses the list"
        );
    }

    #[test]
    fn edit_enter_saves_in_place_and_restores_stash() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        v.set_input("old draft");
        let _ = v.handle_crossterm(key('e'));
        v.set_input("edited-a");
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::QueueEdit { prompt_id, text, image_spans, then: QueueEditThen::None })
                if prompt_id == "a" && text == "edited-a" && image_spans.is_empty()
        ));
        assert_eq!(v.input.buffer(), "old draft");
        assert!(v.editing_queue.is_none());
    }

    #[test]
    fn edit_esc_aborts_and_restores_stash_without_rewind() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.set_input("old draft");
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.set_input("half-edited");
        assert!(matches!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::QueueAbortEdit { drain: true })
        ));
        assert_eq!(v.input.buffer(), "old draft");
        assert!(v.editing_queue.is_none());
    }

    #[test]
    fn edit_empty_enter_is_noop() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.set_input("   ");
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(v.editing_queue.is_some());
    }

    #[test]
    fn e_same_row_twice_is_noop() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        v.set_input("old draft");
        let _ = v.handle_crossterm(key('e'));
        v.set_input("half-edited");
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(v.handle_crossterm(key('e')).is_none());
        assert_eq!(v.input.buffer(), "half-edited");
    }

    #[test]
    fn e_other_row_keeps_outer_stash() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.set_input("old draft");
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        assert!(matches!(
            v.handle_crossterm(key('e')),
            Some(InputEvent::QueueBeginEdit(ref id)) if id == "b"
        ));
        let _ = v.handle_crossterm(key_code(KeyCode::Esc));
        assert_eq!(v.input.buffer(), "old draft");
    }

    #[test]
    fn edit_slash_enter_is_not_queue_edit() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.set_input("");
        v.handle_crossterm(key('/'));
        assert!(v.slash_card_open(), "typing / must open Commands");
        let event = v.handle_crossterm(key_enter());
        assert!(
            !matches!(event, Some(InputEvent::QueueEdit { .. })),
            "slash Enter must not QueueEdit: {event:?}"
        );
    }

    #[test]
    fn set_queue_drops_editing_row_restores_stash_and_toasts() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.set_input("old draft");
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        let _ = v.handle_crossterm(key('e'));
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![queued_view("a", "alpha")],
        });
        assert_eq!(v.input.buffer(), "old draft");
        assert!(v.editing_queue.is_none());
        let _ = v.draw();
        assert!(
            buffer_has(&v, "queued prompt is no longer in the queue"),
            "{}",
            v.test_backend()
        );
    }

    #[test]
    fn set_queue_running_edited_id_does_not_toast() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        v.set_input("old draft");
        let _ = v.handle_crossterm(key('e'));
        v.set_input("edited-a");
        let _ = v.handle_crossterm(key_enter());
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("a".into()),
            queued: vec![queued_view("b", "beta")],
        });
        assert_eq!(v.input.buffer(), "old draft");
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "queued prompt is no longer in the queue"),
            "{}",
            v.test_backend()
        );
    }

    #[test]
    fn send_now_editing_row_emits_edit_then_send_now() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.set_input("edited-a");
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::QueueEdit {
                ref prompt_id,
                ref text,
                ref image_spans,
                then: QueueEditThen::SendNow
            }) if prompt_id == "a" && text == "edited-a" && image_spans.is_empty()
        ));
    }

    #[test]
    fn edit_ctrl_enter_steers_when_busy() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.set_input("edited-a");
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some(InputEvent::QueueEdit {
                then: QueueEditThen::Steer,
                ..
            })
        ));
    }

    #[test]
    fn delete_editing_row_restores_stash() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.set_input("old draft");
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(matches!(
            v.handle_crossterm(key('d')),
            Some(InputEvent::QueueRemove(ref id)) if id == "a"
        ));
        assert_eq!(v.input.buffer(), "old draft");
        assert!(v.editing_queue.is_none());
    }

    #[test]
    fn send_now_other_row_keeps_edit_session() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.set_input("old draft");
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.set_input("half-edited");
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::QueueSendNow(ref id)) if id == "b"
        ));
        assert_eq!(v.input.buffer(), "half-edited");
        assert_eq!(
            v.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
            Some("a")
        );
    }

    #[test]
    fn delete_other_row_keeps_edit_session() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.set_input("old draft");
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.handle_crossterm(key('e'));
        v.set_input("half-edited");
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        assert!(matches!(
            v.handle_crossterm(key('d')),
            Some(InputEvent::QueueRemove(ref id)) if id == "b"
        ));
        assert_eq!(v.input.buffer(), "half-edited");
        assert_eq!(
            v.editing_queue.as_ref().map(|s| s.prompt_id.as_str()),
            Some("a")
        );
    }

    #[test]
    fn focused_send_now_unfocuses_without_hiding() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::QueueSendNow(_))
        ));
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    }

    #[test]
    fn queue_pane_ctrl_enter_is_queue_steer_not_send_now() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        let event = v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(
            event.is_none(),
            "focused queue Ctrl+Enter is a noop, not Send now or Steer: {event:?}"
        );
        assert!(
            !matches!(
                event,
                Some(InputEvent::QueueSendNow(_) | InputEvent::QueueSteer(_))
            ),
            "queue pane Ctrl+Enter must not emit Send now or Steer"
        );
        let pane = v.overlays.queue.as_ref().expect("pane stays open");
        assert!(pane.focused, "Ctrl+Enter noop must stay focused");
    }

    #[test]
    fn queue_pane_ctrl_o_is_queue_steer() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        let event = v.handle_crossterm(key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(
            event.is_none(),
            "focused queue Ctrl+O is a noop, not Send now or Steer: {event:?}"
        );
        assert!(
            !matches!(
                event,
                Some(InputEvent::QueueSendNow(_) | InputEvent::QueueSteer(_))
            ),
            "queue pane Ctrl+O must not emit Send now or Steer"
        );
        let pane = v.overlays.queue.as_ref().expect("pane stays open");
        assert!(pane.focused, "Ctrl+O noop must stay focused");
    }

    #[test]
    fn queue_pane_bare_enter_still_send_now() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::QueueSendNow(ref id)) if id == "b"
        ));
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "bare Enter remains Send now and unfocuses the list"
        );
    }

    #[test]
    fn queue_pane_is_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_clickable_bash(&mut v);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .is_none());
        assert!(
            v.overlays.queue.is_some(),
            "Ctrl+D must not EOF while the queue pane is open"
        );
        assert!(v.handle_crossterm(Event::Paste("stolen".into())).is_none());
        assert!(
            v.input_is_empty(),
            "queue pane must swallow paste; edit goes through e"
        );

        let _ = v.draw();
        assert!(
            v.queue_list_area.height > 0,
            "focused queue must occupy the stacked list slot"
        );
        let (col, row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        assert!(
            row < v.queue_list_area.y,
            "click target must be above the queue list ({row} < {})",
            v.queue_list_area.y
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "Esc unfocuses a non-empty list"
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(col, row)).is_none());
        assert_eq!(
            v.focus,
            Focus::Scrollback,
            "transcript click unfocuses then follows scrollback"
        );
        assert!(v.selection.is_some());
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
        assert!(!v.slash_card_open());
    }

    #[test]
    fn open_queue_closes_copy_status_model_rename() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        assert!(v.overlays.queue.is_some());
        assert!(v.overlays.copy.is_none(), "opening queue must close copy");
        assert!(
            v.overlays.status.is_none(),
            "opening queue must close status"
        );
        assert!(v.overlays.model.is_none(), "opening queue must close model");
        assert!(
            v.overlays.rename.is_none(),
            "opening queue must close rename"
        );

        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        assert!(v.overlays.queue.is_some());
        assert!(
            !v.overlays.queue_painted(),
            "opening status must yield the list"
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: sample_model_overlay().current,
            entries: sample_model_overlay().entries,
        }));
        assert!(v.overlays.queue.is_some());
        assert!(
            !v.overlays.queue_painted(),
            "opening model must yield the list"
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "hello".into(),
        }));
        assert!(v.overlays.queue.is_some());
        assert!(
            !v.overlays.queue_painted(),
            "opening rename must yield the list"
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlay(OverlayCommand::Open(OverlayOpen::Copy {
            items: vec!["hello from assistant".into()],
        }));
        assert!(v.overlays.copy.is_some());
        assert!(v.overlays.queue.is_some());
        assert!(
            !v.overlays.queue_painted(),
            "opening copy must yield the list"
        );
    }

    #[test]
    fn slash_yields_unfocused_queue_and_restores() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
        v.handle_crossterm(key('/'));
        assert!(
            v.slash_card_open(),
            "typing / must open Commands even with an unfocused queue"
        );
        assert!(
            v.overlays.queue.is_some() && !v.overlays.queue_painted(),
            "slash must yield the list"
        );
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(!v.slash_card_open());
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "dismissing slash must restore an unfocused queue"
        );
        let _ = v.draw();
        assert!(
            v.queue_list_area.height > 0,
            "restored queue must occupy the stacked list slot"
        );
    }

    #[test]
    fn closing_slash_auto_shows_queue_enqueued_while_hidden() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('/'));
        assert!(v.slash_card_open());
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued: vec![queued_view("a", "alpha")],
        });
        assert!(
            v.overlays.queue.is_none() || !v.overlays.queue_painted(),
            "slash must keep the list off-screen"
        );
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "closing slash must auto-show Unfocused even if queue was never Some"
        );
    }

    #[test]
    fn ctrl_c_keeps_queue_list_unfocused() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        assert!(v.overlays.queue_focused());
        assert_eq!(v.overlays.queue_prev_len, 2);
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC {
                queue_edit_aborted: false,
                editing_prompt_id: None,
                edit_stash: None,
            })
        ));
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "Ctrl+C unfocuses and keeps the list"
        );
        assert_eq!(
            v.overlays.queue_prev_len, 2,
            "must not reset auto-show edge"
        );
        assert!(!v.queued.is_empty());
        let _ = v.draw();
        assert!(buffer_has(&v, "≡ Queue 2 queued"), "{}", v.test_backend());
    }

    #[test]
    fn ctrl_c_keeps_queue_list_after_edit_restores_stash() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        v.set_input("old draft");
        let _ = v.handle_crossterm(key('e'));
        v.set_input("half-edited");
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC {
                queue_edit_aborted: true,
                editing_prompt_id: Some(id),
                edit_stash: Some(stash),
            }) if id == "a" && stash.text == "old draft" && stash.image_spans.is_empty()
        ));
        assert_eq!(v.input.buffer(), "half-edited");
        assert!(v.editing_queue.is_none());
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "Ctrl+C unfocuses and keeps the list"
        );
        assert_eq!(v.overlays.queue_prev_len, 2);
    }

    #[test]
    fn ctrl_c_keeps_queue_list_after_edit_with_empty_stash() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(v.input.buffer().is_empty());
        let _ = v.handle_crossterm(key('e'));
        v.set_input("half-edited");
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC {
                queue_edit_aborted: true,
                editing_prompt_id: Some(_),
                edit_stash: None,
            })
        ));
        assert_eq!(v.input.buffer(), "half-edited");
        assert!(v.editing_queue.is_none());
        assert!(v.overlays.queue.is_some());
    }

    #[test]
    fn hidden_open_queue_selects_last_row() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlays.hide_queue();
        assert!(v.overlays.queue.is_none());
        assert_eq!(v.queued.len(), 2);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        let pane = v.overlays.queue.as_ref().expect("opened");
        assert!(pane.focused);
        assert_eq!(pane.selected, 1, "Hidden /queue must focus the last row");
    }

    #[test]
    fn painted_queue_does_not_reserve_follow_cue_row() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::PageUp));
        seed_two_queued(&mut v);
        let _ = v.draw();
        assert!(v.overlays.queue_painted());
        assert!(
            !v.follow,
            "scrolled-up transcript must still be off the bottom"
        );
        let gap = v
            .queue_list_area
            .y
            .saturating_sub(v.transcript_area.bottom());
        assert!(
            gap <= 1,
            "at most turn status may sit between transcript and the list (gap {gap})\n{}",
            v.test_backend()
        );
        if gap == 1 {
            let chrome = buffer_row(&v, v.transcript_area.bottom());
            assert!(
                !chrome.trim().is_empty() && !chrome.contains("Jump"),
                "the chrome row must be status, not a blank follow-cue\n{chrome}\n{}",
                v.test_backend()
            );
        }
        assert_eq!(v.cue_area.height, 0);
        assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE), "{}", v.test_backend());
    }

    #[test]
    fn short_terminal_queue_window_reveals_the_tail() {
        let mut v = TuiView::headless_for_test(80, 12);
        let queued: Vec<_> = (0..9)
            .map(|i| queued_view(&format!("id-{i}"), &format!("queued-item-{i:02}")))
            .collect();
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued,
        });
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        let _ = v.draw();
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(8));
        assert!(buffer_has(&v, "queued-item-08"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "queued-item-00"),
            "first paint reveals the selected tail\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn queue_card_wheel_scrolls_without_changing_selection() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.draw();
        let selected = v.overlays.queue.as_ref().expect("pane").selected;
        let transcript = v.scroll;
        let col = v.queue_list_area.x;
        let row = v.queue_list_area.y + 1;
        assert!(v.queue_list_area.contains(Position::new(col, row)));
        assert!(v
            .handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, col, row))
            .is_none());
        assert_eq!(v.overlays.queue_scroll, 1);
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, selected);
        assert_eq!(v.scroll, transcript);

        let max = v.queued.len().saturating_sub(v.overlays.queue_visible);
        assert!(
            max > 1,
            "fixture must be able to sit at a max scroll above 1"
        );
        v.overlays.queue_scroll = max;
        let transcript = v.scroll;
        assert!(v
            .handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, col, row))
            .is_none());
        assert_eq!(v.overlays.queue_scroll, max);
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, selected);
        assert_eq!(v.scroll, transcript);
    }

    #[test]
    fn queue_card_modal_wheel_does_not_scroll_the_queue() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        let _ = v.draw();
        let col = v.queue_list_area.x;
        let row = v.queue_list_area.y + 1;
        assert_eq!(v.overlays.queue_scroll, 0);
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "s".into(),
        }));
        assert!(v
            .handle_crossterm(mouse_scroll(MouseEventKind::ScrollDown, col, row))
            .is_none());
        assert_eq!(v.overlays.queue_scroll, 0);
    }

    #[test]
    fn queue_card_outside_wheel_moves_selection_into_view() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        let _ = v.draw();
        v.overlays.queue_scroll = 0;
        v.overlays.queue.as_mut().expect("pane").selected = 4;
        let above = v.queue_list_area.y.saturating_sub(1);
        assert!(above < v.queue_list_area.y);
        assert!(v
            .handle_crossterm(mouse_scroll(
                MouseEventKind::ScrollDown,
                v.queue_list_area.x,
                above,
            ))
            .is_none());
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
        assert_eq!(v.overlays.queue_scroll, 1);
        let row = v.queue_list_area.y + 1;
        assert!(v
            .handle_crossterm(mouse_scroll(
                MouseEventKind::ScrollUp,
                v.queue_list_area.x,
                row
            ))
            .is_none());
        assert_eq!(v.overlays.queue_scroll, 0);
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
        let _ = v.draw();
        assert_eq!(v.overlays.queue_scroll, 0);
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
        assert!(buffer_has(&v, "queued-item-00"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "queued-item-05"),
            "draw must not pull the selected row back into the window\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn queue_card_page_down_uses_the_visible_window() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 10);
        focus_queue(&mut v);
        let _ = v.draw();
        v.overlays.queue_scroll = 0;
        v.overlays.queue.as_mut().expect("pane").selected = 4;
        assert_eq!(v.overlays.queue_page_step(), 5);
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 9);
        assert_eq!(v.overlays.queue_scroll, 5);
        let _ = v.draw();
        for i in 5..=8 {
            assert!(
                buffer_has(&v, &format!("queued-item-{i:02}")),
                "item {i} stays inside the window\n{}",
                v.test_backend()
            );
        }
        assert!(
            !buffer_has(&v, "queued-item-04"),
            "page step must not leave the previous row in the window\n{}",
            v.test_backend()
        );

        let mut v = TuiView::headless_for_test(80, 9);
        seed_queued_n(&mut v, 10);
        focus_queue(&mut v);
        let _ = v.draw();
        assert_eq!(v.queue_list_area.height, 3);
        v.overlays.queue_scroll = 0;
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 2);
    }

    #[test]
    fn queue_card_down_reveals_without_unfocus_until_the_end() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        let _ = v.draw();
        v.overlays.queue_scroll = 1;
        v.overlays.queue.as_mut().expect("pane").selected = 0;
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        let pane = v.overlays.queue.as_ref().expect("pane");
        assert!(pane.focused);
        assert_eq!(pane.selected, 1);
        assert!(v.overlays.queue_scroll <= 1);
        assert!(1 < v.overlays.queue_scroll + v.overlays.queue_visible);

        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        let _ = v.draw();
        v.overlays.queue_scroll = 0;
        v.overlays.queue.as_mut().expect("pane").selected = 6;
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(6));
        let _ = v.draw();
        let y = find_row(&v, "queued-item-06").expect("revealed tail");
        let buf = v.test_backend().buffer();
        let sel = rgb(super::super::SLASH_SEL);
        assert!(
            (0..buf.area().width).all(|x| buf[(x, y)].bg != sel),
            "unfocused revealed row must not paint selected_bg\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn queue_card_first_paint_and_resize_reveal_the_tail() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 9);
        focus_queue(&mut v);
        let _ = v.draw();
        assert!(buffer_has(&v, "queued-item-08"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "queued-item-00"), "{}", v.test_backend());
        for height in (1..24).rev() {
            v.test_backend_mut().resize(80, height);
            assert!(v.handle_crossterm(Event::Resize(80, height)).is_none());
            let _ = v.draw();
            if v.queue_list_area.height == 0 {
                break;
            }
        }
        assert_eq!(v.queue_list_area.height, 0);
        assert_eq!(v.overlays.queue_scroll, 0);
        v.test_backend_mut().resize(80, 24);
        assert!(v.handle_crossterm(Event::Resize(80, 24)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "queued-item-08"), "{}", v.test_backend());
    }

    #[test]
    fn queue_card_shrink_keeps_an_offscreen_row_outside() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        let _ = v.draw();
        assert_eq!(v.overlays.queue_visible, 5);
        v.overlays.queue_scroll = 0;
        v.overlays.queue.as_mut().expect("pane").selected = 4;
        let above = v.queue_list_area.y.saturating_sub(1);
        assert!(above < v.queue_list_area.y);
        assert!(v
            .handle_crossterm(mouse_scroll(
                MouseEventKind::ScrollDown,
                v.queue_list_area.x,
                above,
            ))
            .is_none());
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
        assert_eq!(v.overlays.queue_scroll, 1);
        let row = v.queue_list_area.y + 1;
        assert!(v
            .handle_crossterm(mouse_scroll(
                MouseEventKind::ScrollUp,
                v.queue_list_area.x,
                row
            ))
            .is_none());
        assert_eq!(v.overlays.queue_scroll, 0);
        assert_eq!(v.overlays.queue.as_ref().expect("pane").selected, 5);
        // 80×11 drops one visible row (5 → 4) without zeroing the list.
        v.test_backend_mut().resize(80, 11);
        assert!(v.handle_crossterm(Event::Resize(80, 11)).is_none());
        let _ = v.draw();
        assert_eq!(v.overlays.queue_visible, 4);
        assert_eq!(
            v.overlays.queue_scroll, 0,
            "a row the wheel already left outside stays outside"
        );
        assert!(
            !buffer_has(&v, "queued-item-05"),
            "shrink must not pull the off-screen row back\n{}",
            v.test_backend()
        );

        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        let _ = v.draw();
        let visible = v.overlays.queue_visible;
        let scroll = v.overlays.queue_scroll;
        let selected = v.overlays.queue.as_ref().expect("pane").selected;
        assert_eq!(visible, 5);
        assert_eq!(
            selected,
            scroll + visible - 1,
            "selected row sits on the last visible line"
        );
        v.test_backend_mut().resize(80, 11);
        assert!(v.handle_crossterm(Event::Resize(80, 11)).is_none());
        let _ = v.draw();
        assert_eq!(v.overlays.queue_visible, visible - 1);
        assert_eq!(v.overlays.queue_scroll, selected + 1 - (visible - 1));
        let scroll = v.overlays.queue_scroll;
        let visible = v.overlays.queue_visible;
        assert!(selected >= scroll && selected < scroll + visible);
        assert!(
            buffer_has(&v, &format!("queued-item-{selected:02}")),
            "the dropped last line is revealed back into the window\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn queue_card_delete_non_tail_reveals_the_selected_row() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        let _ = v.draw();
        assert_eq!(v.overlays.queue_visible, 5);
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        v.overlays.queue_scroll = 2;
        let _ = v.draw();
        assert_eq!(
            v.overlays.queue_scroll, 2,
            "draw must not pull a wheeled-away row"
        );
        let removed = v
            .handle_crossterm(key_code(KeyCode::Char('d')))
            .expect("d removes the selected row");
        assert_eq!(removed, InputEvent::QueueRemove("id-1".into()));

        let mut queued = v.queued.clone();
        queued.remove(1);
        v.set_queue(&PromptQueueView {
            unconfirmed: Vec::new(),
            running_prompt_id: Some("running".into()),
            queued,
        });
        let pane = v.overlays.queue.as_ref().expect("pane");
        assert_eq!(pane.selected, 1, "a non-tail delete keeps the index");
        assert!(
            pane.selected >= v.overlays.queue_scroll
                && pane.selected < v.overlays.queue_scroll + v.overlays.queue_visible,
            "the kept index must be inside the window, scroll {}",
            v.overlays.queue_scroll
        );
        let _ = v.draw();
        assert!(
            buffer_has(&v, "queued-item-02"),
            "the row now under the kept index is on screen\n{}",
            v.test_backend()
        );
        assert_eq!(
            v.handle_crossterm(key_code(KeyCode::Char('d'))),
            Some(InputEvent::QueueRemove("id-2".into()))
        );
    }

    #[test]
    fn queue_card_border_click_does_not_select() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_queued_n(&mut v, 7);
        focus_queue(&mut v);
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        let _ = v.draw();
        let area = v.queue_list_area;
        assert!(v.handle_crossterm(mouse_down(area.x, area.y)).is_none());
        let pane = v.overlays.queue.as_ref().expect("pane");
        assert!(pane.focused);
        assert_eq!(pane.selected, 1);
        assert!(v.text_selection.is_none());
        let (idx, hit) = v.row_hits.first().copied().expect("first item row");
        assert_eq!(hit.y, area.y + 1);
        assert!(v.handle_crossterm(mouse_down(hit.x, hit.y)).is_none());
        let pane = v.overlays.queue.as_ref().expect("pane");
        assert!(pane.focused);
        assert_eq!(pane.selected, idx);
    }

    #[test]
    fn open_status_yields_queue_and_restore_on_close() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: sample_status_lines(),
        }));
        assert!(v.overlays.status.is_some());
        assert!(!v.overlays.queue_painted(), "status takes the card slot");
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.overlays.status.is_none());
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "closing status restores unfocused queue"
        );
    }

    #[test]
    fn slash_open_queue_focuses_in_place() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlays.queue.as_mut().expect("pane").selected = 1;
        let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        let pane = v.overlays.queue.as_ref().expect("pane");
        assert!(pane.focused);
        assert_eq!(pane.selected, 1, "/queue must not reset selection");
    }

    #[test]
    fn click_queue_row_focuses() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        let _ = v.draw();
        assert!(
            v.queue_list_area.height > 0,
            "painted queue must occupy the stacked list slot"
        );
        assert!(
            v.card_layout.is_none(),
            "queue list must not allocate the Commands/Queue card"
        );
    }

    #[test]
    fn click_queue_item_focuses_that_row() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        let _ = v.draw();
        let (col, row) = v
            .row_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("item hit");
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        let pane = v.overlays.queue.as_ref().expect("list");
        assert!(pane.focused);
        assert_eq!(pane.selected, 0);
    }

    #[test]
    fn focused_click_composer_unfocuses() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_two_queued(&mut v);
        v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        let _ = v.draw();
        let input = v.input_area;
        assert!(v
            .handle_crossterm(mouse_down(input.x + 2, input.y + 1))
            .is_none());
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
        assert_eq!(v.focus, Focus::Input);
        assert!(v.input.is_empty(), "click must not insert");
    }

    #[test]
    fn click_queue_row_from_scrollback_returns_composer_after_down() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_clickable_bash(&mut v);
        seed_two_queued(&mut v);
        let _ = v.draw();
        let (header_col, header_row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        let list_y = v.queue_list_area.y;
        assert!(
            v.queue_list_area.height > 0,
            "painted queue must occupy the stacked list slot"
        );
        assert!(
            header_row < list_y,
            "transcript click must be above the queue list ({header_row} < {list_y})"
        );
        assert!(v
            .handle_crossterm(mouse_down(header_col, header_row))
            .is_none());
        assert_eq!(v.focus, Focus::Scrollback);
        let _ = v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| pane.focused),
            "Open(Queue) must focus the list"
        );
        assert_eq!(
            v.focus,
            Focus::Input,
            "focusing the queue list must return composer focus"
        );
        assert_eq!(v.overlays.queue.as_ref().map(|pane| pane.selected), Some(1));
        // Down-off-last must restore Input even if TuiView.focus was left on scrollback.
        v.focus = Focus::Scrollback;
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(
            v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused),
            "Down off the last row must unfocus, not hide"
        );
        assert_eq!(v.focus, Focus::Input);
        assert!(v.handle_crossterm(key('z')).is_none());
        assert_eq!(v.input.buffer(), "z");
    }

    #[test]
    fn unfocused_queue_outside_click_does_not_swallow() {
        let mut v = TuiView::headless_for_test(80, 24);
        seed_clickable_bash(&mut v);
        seed_two_queued(&mut v);
        let _ = v.draw();
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
        let (col, row) = v
            .header_hits
            .first()
            .map(|(_, rect)| (rect.x, rect.y))
            .expect("tool header hit");
        assert!(
            v.queue_list_area.height > 0,
            "painted queue must occupy the stacked list slot"
        );
        assert!(
            row < v.queue_list_area.y,
            "click target must be above the queue list ({row} < {})",
            v.queue_list_area.y
        );
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert_eq!(
            v.focus,
            Focus::Scrollback,
            "unfocused queue must not swallow transcript clicks"
        );
        assert!(v.overlays.queue.as_ref().is_some_and(|pane| !pane.focused));
    }

    #[test]
    fn permission_blocks_auto_show_then_restore_on_resolve() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "echo hi")));
        seed_two_queued(&mut v);
        assert!(
            v.overlays.queue.is_none(),
            "permission occupies the card slot and must block auto-show"
        );
        assert_eq!(v.overlays.queue_prev_len, 2);
        v.permission_resolved(false);
        let pane = v.overlays.queue.as_ref().expect("restore after permission");
        assert!(!pane.focused);
        assert_eq!(pane.selected, 1);
        assert!(v.overlays.queue_painted());
    }

    #[test]
    fn footer_shows_overlay_hints() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_model("grok-4");
        v.set_permission_ask(Some(("bash", "echo")));
        let _ = v.draw();
        assert!(
            buffer_has(&v, "w always") && buffer_has(&v, "n/Esc cancel"),
            "{}",
            v.test_backend()
        );
        v.permission_resolved(false);
        v.handle_crossterm(key('/'));
        let _ = v.draw();
        assert!(
            buffer_has(&v, "Tab") && buffer_has(&v, "grok-4"),
            "{}",
            v.test_backend()
        );
    }

    #[test]
    fn slash_footer_says_enter_submits() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_model("grok-4");
        v.handle_crossterm(key('/'));
        let _ = v.draw();
        assert!(
            buffer_has(&v, "Enter submit"),
            "slash Enter submits the command\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "insert"),
            "slash footer must not say insert\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn mention_footer_says_enter_inserts() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_model("grok-4");
        v.stub_mention_listing(vec!["src/a.rs".into()], false);
        type_chars(&mut v, "@a");
        let _ = v.draw();
        assert!(v.mention_card_open(), "fixture must open the mention card");
        assert!(
            buffer_has(&v, "insert"),
            "mention Enter/Tab/→ insert a file\n{}",
            v.test_backend()
        );
        assert!(
            buffer_has(&v, "→"),
            "mention footer must advertise Right/→\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "Enter submit"),
            "mention Enter must not look like submit\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn page_up_and_mouse_scroll_return_none() {
        let mut v = TuiView::headless_for_test(80, 24);
        for i in 0..40 {
            v.echo_user(&format!("line {i}"));
        }
        let _ = v.draw();
        assert!(v.follow);
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert!(!v.follow);
        assert!(v
            .handle_crossterm(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }))
            .is_none());
    }

    #[test]
    fn echo_user_pins_follow() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.follow = false;
        v.echo_user("hi");
        assert!(v.follow);
    }

    #[test]
    fn replace_items_keeps_usage_in_header() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_context_window(256_000);
        v.apply_event(&SessionEvent::Usage {
            used_tokens: 12_000,
        });
        v.replace_items(&[]);
        v.tick(Instant::now());
        let header = buffer_row(&v, header_y(&v));
        assert!(
            header.contains("12K") || header.contains(&fmt_tokens(12_000)),
            "rewind usage should survive replace_items: {header:?}"
        );
    }

    #[test]
    fn reset_usage_clears_header_tokens() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_context_window(256_000);
        v.apply_event(&SessionEvent::Usage {
            used_tokens: 12_000,
        });
        v.replace_items(&[]);
        v.reset_usage();
        v.tick(Instant::now());
        let header = buffer_row(&v, header_y(&v));
        assert!(
            !header.contains("12K"),
            "reset_usage should hide used tokens: {header:?}"
        );
        assert!(
            !header.contains("0 /"),
            "reset_usage should hide token pair: {header:?}"
        );
    }

    #[test]
    fn token_usage_style_warns_at_threshold() {
        assert_eq!(token_usage_style(85, 100, 85), Some(WRITING));
        assert_eq!(token_usage_style(84, 100, 85), None);
    }

    #[test]
    fn token_usage_style_errors_at_95_percent() {
        assert_eq!(token_usage_style(95, 100, 85), Some(ACCENT_ERROR));
    }

    #[test]
    fn token_usage_style_errors_when_reserve_exhausted_on_large_window() {
        let window = 256_000;
        let used = window - shell::SUMMARY_BUDGET_RESERVE_TOKENS + 1;
        assert_eq!(token_usage_style(used, window, 85), Some(ACCENT_ERROR));
    }

    #[test]
    fn token_usage_style_small_window_does_not_use_reserve() {
        assert_eq!(token_usage_style(1, 32_768, 85), None);
    }

    #[test]
    fn token_usage_style_uses_session_threshold() {
        assert_eq!(token_usage_style(80, 100, 80), Some(WRITING));
        assert_eq!(token_usage_style(80, 100, 85), None);
    }

    #[test]
    fn header_token_span_warns_at_threshold_not_cwd() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(None, Path::new("/tmp/token-color-cwd"));
        v.set_context_window(256_000);
        v.apply_event(&SessionEvent::Usage {
            used_tokens: 217_600,
        });
        v.tick(Instant::now());
        let y = header_y(&v);
        let header = buffer_row(&v, y);
        let token = format!("{} / {}", fmt_tokens(217_600), fmt_tokens(256_000));
        assert!(
            header.contains(&token),
            "header missing token span {token:?}: {header:?}"
        );
        assert_eq!(
            fg_of_text(&v, y, &token),
            rgb(WRITING),
            "used / window span should use WRITING\n{}",
            v.test_backend()
        );
        assert_eq!(
            fg_of_text(&v, y, "token-color-cwd"),
            rgb(FG),
            "cwd span should stay FG\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn header_token_span_uses_session_auto_compact_threshold() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(None, Path::new("/tmp/token-color-cwd"));
        v.set_context_window(100);
        v.set_auto_compact_threshold_percent(80);
        v.apply_event(&SessionEvent::Usage { used_tokens: 80 });
        v.tick(Instant::now());
        let y = header_y(&v);
        let token = format!("{} / {}", fmt_tokens(80), fmt_tokens(100));
        assert!(
            buffer_row(&v, y).contains(&token),
            "header missing token span {token:?}: {:?}",
            buffer_row(&v, y)
        );
        assert_eq!(
            fg_of_text(&v, y, &token),
            rgb(WRITING),
            "threshold 80 should warn at 80/100\n{}",
            v.test_backend()
        );

        v.set_auto_compact_threshold_percent(85);
        v.tick(Instant::now());
        assert_eq!(
            fg_of_text(&v, y, &token),
            rgb(FG),
            "threshold 85 should keep FG at 80/100\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn replace_pending_enter_toasts_and_keeps_draft() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_session_replace_pending(true);
        assert!(v.handle_crossterm(key('h')).is_none());
        assert!(v.handle_crossterm(key('i')).is_none());
        assert!(
            v.handle_crossterm(key_enter()).is_none(),
            "Enter during replace_pending must not submit"
        );
        assert!(!v.input_is_empty(), "draft must remain editable");
        v.tick(Instant::now());
        assert!(
            (0..v.test_backend().buffer().area().height)
                .any(|y| buffer_row(&v, y).contains("session operation in progress")),
            "Enter must toast while replacement is pending\n{}",
            v.test_backend()
        );
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::SHIFT))
            .is_none());
        assert!(!v.input_is_empty());
    }

    #[test]
    fn shift_enter_inserts_newline_and_plain_enter_submits() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.handle_crossterm(Event::Paste("hello".into())).is_none());
        assert!(!v.input_is_empty());
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::SHIFT))
            .is_none());
        assert!(v.handle_crossterm(Event::Paste("world".into())).is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(s)) if s == "hello\nworld"
        ));
    }

    #[test]
    fn paste_preserves_newlines() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v
            .handle_crossterm(Event::Paste("hello\nworld".into()))
            .is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(s)) if s == "hello\nworld"
        ));
    }

    #[test]
    fn headless_drop_is_noop() {
        let v = TuiView::headless_for_test(80, 24);
        assert!(!v.entered);
        drop(v);
    }

    fn fg_of_text(v: &TuiView, y: u16, needle: &str) -> Color {
        let buf = v.test_backend().buffer();
        let mut assembled = String::new();
        let mut starts = Vec::new();
        for x in 0..buf.area().width {
            let symbol = buf[(x, y)].symbol();
            if symbol.is_empty() {
                continue;
            }
            starts.push((assembled.len(), x));
            assembled.push_str(symbol);
        }
        let byte_at = assembled.find(needle).unwrap_or_else(|| {
            panic!("missing {needle:?} in {:?}", buffer_row(v, y));
        });
        let x = starts
            .iter()
            .rev()
            .find(|(start, _)| *start <= byte_at)
            .map(|(_, x)| *x)
            .expect("column for needle");
        buf[(x, y)].fg
    }

    fn buffer_row(v: &TuiView, y: u16) -> String {
        let buf = v.test_backend().buffer();
        let mut s = String::new();
        for x in 0..buf.area().width {
            s.push_str(buf[(x, y)].symbol());
        }
        s
    }

    fn content_x(v: &TuiView) -> u16 {
        if v.transcript_area.width > 0 {
            v.transcript_area.x
        } else {
            v.input_area.x
        }
    }

    fn header_y(v: &TuiView) -> u16 {
        super::super::card::outer_vpad(v.height)
    }

    fn row_above_input(v: &TuiView) -> (u16, String) {
        let input_y = v.input_area.y;
        assert!(
            input_y > 0 && v.input_area.height > 0,
            "input has no row above it\n{}",
            v.test_backend()
        );
        let y = input_y - 1;
        (y, buffer_row(v, y))
    }

    #[test]
    fn set_header_draws_branch_name() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(Some("nanobuild-mvp"), Path::new("/tmp"));
        v.tick(Instant::now());
        let y = header_y(&v);
        let header = buffer_row(&v, y);
        assert!(
            header.contains("nanobuild-mvp"),
            "header missing branch: {header:?}"
        );
        let buf = v.test_backend().buffer();
        let branch_fg = Color::Rgb(BRANCH.0, BRANCH.1, BRANCH.2);
        assert!(
            (0..buf.area().width).any(|x| buf[(x, y)].fg == branch_fg),
            "BRANCH color not painted: {header:?}"
        );
    }

    #[test]
    fn assistant_markdown_marks_are_visible() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TextDelta {
            text: "**bold**\n*em*\n`code`".into(),
        });
        v.tick(Instant::now());
        let buf = v.test_backend().buffer();
        let mut saw_bold = false;
        let mut saw_italic = false;
        let mut saw_code = false;
        for y in 0..buf.area().height {
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                let ch = cell.symbol();
                if cell.modifier.contains(Modifier::BOLD) && "bold".contains(ch) && ch != " " {
                    saw_bold = true;
                }
                if cell.modifier.contains(Modifier::ITALIC) && "em".contains(ch) && ch != " " {
                    saw_italic = true;
                }
                if cell.fg == rgb(BRANCH) && "code".contains(ch) && ch != " " {
                    saw_code = true;
                }
                assert!(
                    !(cell.modifier.contains(Modifier::UNDERLINED)
                        && "code".contains(ch)
                        && ch != " "),
                    "inline code must not be underlined"
                );
            }
        }
        assert!(saw_bold, "bold mark missing\n{}", v.test_backend());
        assert!(saw_italic, "italic mark missing\n{}", v.test_backend());
        assert!(saw_code, "code mark missing\n{}", v.test_backend());
    }

    #[test]
    fn fenced_code_block_is_not_underlined() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TextDelta {
            text: "```bash\nexport KEY=1\n```\n".into(),
        });
        v.tick(Instant::now());
        let buf = v.test_backend().buffer();
        let mut saw_export = false;
        let mut underlined = false;
        for y in 0..buf.area().height {
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                let ch = cell.symbol();
                if ch != " " && cell.modifier.contains(Modifier::UNDERLINED) {
                    underlined = true;
                }
                if "export".contains(ch) && ch != " " {
                    saw_export = true;
                }
            }
        }
        assert!(saw_export, "fence body missing\n{}", v.test_backend());
        assert!(
            !underlined,
            "fenced code must not be underlined\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn mixed_markdown_preserves_styles_on_one_row() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TextDelta {
            text: "plain **bold** and `code`".into(),
        });
        v.tick(Instant::now());
        let buf = v.test_backend().buffer();
        let mut saw_row = false;
        for y in 0..buf.area().height {
            let mut row = String::new();
            for x in 0..buf.area().width {
                row.push_str(buf[(x, y)].symbol());
            }
            if !row.contains("plain") || !row.contains("bold") || !row.contains("code") {
                continue;
            }
            saw_row = true;
            let mut saw_plain = false;
            let mut saw_bold = false;
            let mut saw_code = false;
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                let ch = cell.symbol();
                if ch == " " {
                    continue;
                }
                if "plain".contains(ch)
                    && !cell.modifier.contains(Modifier::BOLD)
                    && !cell.modifier.contains(Modifier::ITALIC)
                    && !cell.modifier.contains(Modifier::UNDERLINED)
                    && cell.fg == rgb(FG)
                {
                    saw_plain = true;
                }
                if cell.modifier.contains(Modifier::BOLD) && "bold".contains(ch) {
                    saw_bold = true;
                    assert!(
                        !cell.modifier.contains(Modifier::UNDERLINED),
                        "bold must not be underlined"
                    );
                }
                if cell.fg == rgb(BRANCH) && "code".contains(ch) {
                    saw_code = true;
                    assert!(
                        !cell.modifier.contains(Modifier::UNDERLINED),
                        "inline code must not be underlined"
                    );
                }
            }
            let ts_start = buf.area().width.saturating_sub(11);
            for x in ts_start..buf.area().width {
                let cell = &buf[(x, y)];
                if cell.symbol() == " " {
                    continue;
                }
                assert!(
                    !cell.modifier.contains(Modifier::BOLD)
                        && !cell.modifier.contains(Modifier::ITALIC)
                        && !cell.modifier.contains(Modifier::UNDERLINED),
                    "timestamp inherited markdown style at col {x}: {:?}",
                    cell.modifier
                );
            }
            assert!(saw_plain, "plain span missing on mixed row\n{row}");
            assert!(saw_bold, "bold span missing on mixed row\n{row}");
            assert!(saw_code, "code span missing on mixed row\n{row}");
        }
        assert!(
            saw_row,
            "mixed markdown did not stay on one row\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn only_links_are_underlined() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TextDelta {
            text: "see [docs](http://example.com) and `code`\n# [head](url)\n**[boldlink](url)**\n```\nexport KEY=1\n```\n".into(),
        });
        v.tick(Instant::now());
        let buf = v.test_backend().buffer();
        let mut underlined = String::new();
        let mut saw_code = false;
        let mut saw_export = false;
        for y in 0..buf.area().height {
            let mut row = String::new();
            for x in 0..buf.area().width {
                row.push_str(buf[(x, y)].symbol());
            }
            if row.contains("export KEY") {
                saw_export = true;
                for x in 0..buf.area().width {
                    assert!(
                        !buf[(x, y)].modifier.contains(Modifier::UNDERLINED),
                        "fenced code must not be underlined\n{row}"
                    );
                }
            }
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                let ch = cell.symbol();
                if ch != " " && cell.fg == rgb(BRANCH) && row.contains("code") {
                    saw_code = true;
                    assert!(
                        !cell.modifier.contains(Modifier::UNDERLINED),
                        "inline code underlined\n{row}"
                    );
                }
                if ch != " " && cell.modifier.contains(Modifier::UNDERLINED) {
                    underlined.push_str(ch);
                }
            }
        }
        assert!(saw_code, "code missing\n{}", v.test_backend());
        assert!(saw_export, "fence body missing\n{}", v.test_backend());
        assert!(
            underlined.contains("docs"),
            "link label not underlined: {underlined:?}\n{}",
            v.test_backend()
        );
        assert!(
            underlined.contains("head"),
            "heading link not underlined: {underlined:?}\n{}",
            v.test_backend()
        );
        assert!(
            underlined.contains("boldlink"),
            "bold link not underlined: {underlined:?}\n{}",
            v.test_backend()
        );
        for forbidden in ["see", "and", "code", "export", "http", "url", "KEY"] {
            assert!(
                !underlined.contains(forbidden),
                "{forbidden} should not be underlined: {underlined:?}"
            );
        }
    }

    #[test]
    fn styled_spans_survive_wrapping() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TextDelta {
            text: format!("start **{}** end", "boldword ".repeat(16)),
        });
        v.tick(Instant::now());
        let buf = v.test_backend().buffer();
        let mut bold_rows = 0usize;
        for y in 0..buf.area().height {
            let mut row_has_bold = false;
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                let ch = cell.symbol();
                if ch != " " && cell.modifier.contains(Modifier::BOLD) && "boldword".contains(ch) {
                    row_has_bold = true;
                }
            }
            if row_has_bold {
                bold_rows += 1;
            }
        }
        assert!(
            bold_rows >= 2,
            "bold style did not survive wrapping ({bold_rows} rows)\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn input_layout_wraps_multiline_text_and_keeps_cursor_visible() {
        let layout = layout_input(
            "abcd\n你efgh",
            "abcd\n你efgh".len(),
            6,
            2,
            "",
            &[],
            None,
            &[],
        );
        let lines: Vec<String> = layout
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<Vec<_>>()
                    .concat()
            })
            .collect();
        assert_eq!(lines, vec!["  你ef", "  gh"]);
        assert_eq!((layout.cursor_row, layout.cursor_col), (1, 4));
    }

    #[test]
    fn tick_redraws_dirty_state_once() {
        let mut v = TuiView::headless_for_test(40, 10);
        assert!(v.dirty);
        assert!(v.needs_frame());
        v.tick(Instant::now());
        assert!(!v.dirty);
        assert!(!v.needs_frame());
        v.tick(Instant::now());
        assert!(!v.dirty);
        v.handle_crossterm(key('x'));
        assert!(v.dirty);
        v.tick(Instant::now());
        assert!(!v.dirty);
    }

    #[test]
    fn unchanged_terminal_events_do_not_redraw_but_input_does() {
        let mut v = TuiView::headless_for_test(40, 10);
        v.draw().expect("initial draw");
        let baseline = v.draw_count;

        let release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert!(crate::session_ui::TerminalEvents::handle_terminal(&mut v, release).is_none());
        assert!(
            crate::session_ui::TerminalEvents::handle_terminal(&mut v, mouse_move(2, 2)).is_none()
        );
        assert_eq!(v.draw_count, baseline);

        assert!(crate::session_ui::TerminalEvents::handle_terminal(&mut v, key('x')).is_none());
        assert_eq!(v.draw_count, baseline + 1);
        assert_eq!(v.input.buffer(), "x");
    }

    #[test]
    fn replay_read_summary_hides_workspace_prefix() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(None, Path::new("/workspace/nanobuild"));
        v.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({
                        "target_file": "/workspace/nanobuild/src/main.rs"
                    })
                    .to_string(),
                }],
            ),
            ConversationItem::tool_result("c1", "1|fn main() {}"),
        ]);

        match &v.transcript.entries()[0] {
            TranscriptEntry::Tool { summary, .. } => assert_eq!(summary, "src/main.rs"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn replay_search_summary_hides_argument_json() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(None, Path::new("/workspace/nanobuild"));
        v.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "grep".into(),
                    arguments: serde_json::json!({
                        "pattern": "fn rgb",
                        "path": "/workspace/nanobuild/src/tui"
                    })
                    .to_string(),
                }],
            ),
            ConversationItem::tool_result("c1", "No matches found"),
        ]);

        match &v.transcript.entries()[0] {
            TranscriptEntry::Tool { summary, .. } => {
                assert_eq!(summary, r#""fn rgb" in src/tui (0 matches)"#)
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn long_search_title_fits_complete_tui_transcript_width() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "grep".into(),
            summary: r#""fn span_style|fn code_style|fn link_style|SpanRole::" in crates/nanobuild/src/tui/markdown.rs"#.into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "grep".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "19 matches".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });

        v.draw().expect("draw long search title");

        let row = find_row(&v, "Search").expect("search header");
        let header = buffer_row(&v, row);
        assert!(
            header.contains('…'),
            "pattern was not compacted: {header:?}"
        );
        assert!(
            header.contains("crates/nanobuild/src/tui/markdown.rs"),
            "search location was clipped: {header:?}"
        );
        assert!(
            header.trim_end().ends_with("(19 matches)"),
            "match count was clipped: {header:?}"
        );
        let next = buffer_row(&v, row.saturating_add(1));
        assert!(
            !next.contains("matches)"),
            "search header wrapped into a second row: {next:?}"
        );
    }

    #[test]
    fn expanded_search_uses_relative_paths_without_premature_truncation() {
        let mut v = TuiView::headless_for_test(100, 30);
        let cwd = Path::new("/workspace/nanobuild");
        v.set_header(None, cwd);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "grep".into(),
            summary: r#""fn rgb" in src/tui"#.into(),
            display: None,
        });
        let output = ["turn_status.rs", "card.rs", "app.rs"]
            .into_iter()
            .enumerate()
            .map(|(index, file)| {
                format!(
                    "{}/src/tui/{file}\n{}:fn rgb() {{}}",
                    cwd.display(),
                    index + 1
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        v.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "grep".into(),
            text: format!("Found 3 matching lines\n{output}"),
        });
        let id = v.transcript.interactive_ids()[0];
        v.transcript.set_collapsed(id, false);
        v.draw().expect("draw search output");

        let visible = (v.transcript_area.y..v.test_backend().buffer().area().height)
            .map(|y| buffer_row(&v, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(visible.contains("src/tui/turn_status.rs"), "{visible}");
        assert!(!visible.contains("/workspace/nanobuild"), "{visible}");
        assert!(!visible.contains("… +"), "{visible}");
        assert!(!visible.contains("output truncated"), "{visible}");
    }

    #[test]
    fn status_is_separated_from_transcript_by_a_blank_row() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        v.begin_turn();
        let now = Instant::now();
        let _ = v.draw_at(now);
        let (status_y, status) = row_above_input(&v);
        assert!(
            status.contains("Waiting for response…"),
            "missing status above input: {status:?}\n{}",
            v.test_backend()
        );
        assert!(status_y >= 2, "status row too close to the top: {status_y}");
        let gap = buffer_row(&v, status_y - 1);
        assert!(
            gap.trim().is_empty(),
            "expected a blank row between transcript and status\n{}",
            v.test_backend()
        );
        assert!(
            buffer_row(&v, status_y - 2).contains("line "),
            "history should sit just above the blank row\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn active_turn_shows_status_above_input_and_idle_hides_it() {
        let mut v = TuiView::headless_for_test(80, 12);
        let started = Instant::now();
        v.tick(started);

        v.begin_turn();
        v.tick(started);
        let (_, status) = row_above_input(&v);
        assert!(
            status.contains("Waiting for response…"),
            "missing active status above input: {status:?}\n{}",
            v.test_backend()
        );

        v.apply_event(&SessionEvent::TurnEnded {
            prompt_id: "p1".into(),
            outcome: shell::TurnOutcome::Completed {
                final_text: String::new(),
            },
        });
        v.tick(started);
        assert!(
            !(0..v.test_backend().buffer().area().height)
                .any(|y| buffer_row(&v, y).contains("Waiting for response…")),
            "idle view must hide the status row\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn reasoning_and_response_use_distinct_status_colors() {
        let mut v = TuiView::headless_for_test(80, 12);
        let started = Instant::now();
        v.begin_turn();
        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "considering".into(),
        });
        v.tick(started);
        let (thinking_y, thinking) = row_above_input(&v);
        assert!(thinking.contains("Thinking…"), "{thinking:?}");
        assert_eq!(
            v.test_backend().buffer()[(content_x(&v), thinking_y)].fg,
            Color::Rgb(0xC4, 0xB5, 0xFD),
            "thinking spinner should be purple"
        );

        v.apply_event(&SessionEvent::TextDelta { text: "Hi".into() });
        v.tick(started);
        let (responding_y, responding) = row_above_input(&v);
        assert!(responding.contains("Responding…"), "{responding:?}");
        assert_eq!(
            v.test_backend().buffer()[(content_x(&v), responding_y)].fg,
            Color::Rgb(0x79, 0xC0, 0xFF),
            "responding spinner should be blue"
        );
    }

    #[test]
    fn writing_and_running_tools_have_specific_status_labels_and_colors() {
        let mut v = TuiView::headless_for_test(80, 12);
        let started = Instant::now();
        v.begin_turn();
        v.apply_event(&SessionEvent::ToolCallWriting {
            tool_index: 0,
            name: Some("search_replace".into()),
        });
        v.apply_event(&SessionEvent::ToolCallWriting {
            tool_index: 0,
            name: None,
        });
        v.tick(started);
        let (writing_y, writing) = row_above_input(&v);
        assert!(writing.contains("Writing edit…"), "{writing:?}");
        assert_eq!(
            v.test_backend().buffer()[(content_x(&v), writing_y)].fg,
            rgb(WRITING)
        );

        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            display: None,
        });
        v.tick(started);
        let (running_y, running) = row_above_input(&v);
        assert!(running.contains("Running cargo test…"), "{running:?}");
        assert_eq!(
            v.test_backend().buffer()[(content_x(&v), running_y)].fg,
            rgb(OK)
        );
    }

    #[test]
    fn interleaved_tool_call_deltas_restore_each_index_name() {
        let mut v = TuiView::headless_for_test(80, 12);
        let now = Instant::now();
        v.begin_turn();
        v.apply_event(&SessionEvent::ToolCallWriting {
            tool_index: 0,
            name: Some("search_replace".into()),
        });
        v.apply_event(&SessionEvent::ToolCallWriting {
            tool_index: 1,
            name: Some("bash".into()),
        });
        v.apply_event(&SessionEvent::ToolCallWriting {
            tool_index: 0,
            name: None,
        });

        let status = v.turn_status.line(now, 80, None).expect("writing status");
        let text = status
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(text.contains("Writing edit…"), "{text:?}");
    }

    #[test]
    fn text_between_tool_deltas_preserves_the_tool_name() {
        let mut v = TuiView::headless_for_test(80, 12);
        let now = Instant::now();
        v.begin_turn();
        v.apply_event(&SessionEvent::ToolCallWriting {
            tool_index: 0,
            name: Some("search_replace".into()),
        });
        v.apply_event(&SessionEvent::TextDelta {
            text: "before tool".into(),
        });
        v.apply_event(&SessionEvent::ToolCallWriting {
            tool_index: 0,
            name: None,
        });

        let status = v.turn_status.line(now, 80, None).expect("writing status");
        let text = status
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(text.contains("Writing edit…"), "{text:?}");
    }

    #[test]
    fn finished_tool_returns_to_waiting_until_turn_ends() {
        let mut v = TuiView::headless_for_test(80, 12);
        let started = Instant::now();
        v.begin_turn();
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "exit 0".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        v.tick(started);
        let (_, status) = row_above_input(&v);
        assert!(status.contains("Waiting for response…"), "{status:?}");
    }

    #[test]
    fn concurrent_tools_keep_running_status_until_all_finish() {
        let mut v = TuiView::headless_for_test(80, 12);
        let now = Instant::now();
        v.begin_turn();
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "slow".into(),
            name: "bash".into(),
            summary: "slow command".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "fast".into(),
            name: "read_file".into(),
            summary: "fast file".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "fast".into(),
            name: "read_file".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "done".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });

        let status = v
            .turn_status
            .line(now, 80, None)
            .expect("remaining tool status");
        let text = status
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(text.contains("Running slow command…"), "{text:?}");

        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "slow".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "done".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        let status = v.turn_status.line(now, 80, None).expect("waiting status");
        let text = status
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(text.contains("Waiting for response…"), "{text:?}");
    }

    #[test]
    fn status_spinner_animates_and_phase_timer_uses_tenths() {
        let mut v = TuiView::headless_for_test(80, 12);
        let started = Instant::now();
        v.turn_status.set_activity(ActivityKind::Thinking, started);
        let first = v
            .turn_status
            .line(started, 80, None)
            .expect("thinking status");
        let first_text = first
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(first_text.contains("Thinking…"), "{first_text:?}");
        assert!(first_text.contains("0.0s"), "{first_text:?}");

        v.tick(started);
        let first_symbol = v.test_backend().buffer()[(content_x(&v), row_above_input(&v).0)]
            .symbol()
            .to_string();
        v.tick(started + STATUS_ANIMATION_INTERVAL);
        let second_symbol = v.test_backend().buffer()[(content_x(&v), row_above_input(&v).0)]
            .symbol()
            .to_string();
        assert_ne!(first_symbol, second_symbol, "Braille frame must advance");
        let later = v
            .turn_status
            .line(started + Duration::from_millis(2_740), 80, None)
            .expect("thinking status");
        let later_text = later
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(later_text.contains("2.7s"), "{later_text:?}");
    }

    #[test]
    fn cancelling_status_is_red() {
        let mut v = TuiView::headless_for_test(80, 12);
        let now = Instant::now();
        v.begin_turn();
        v.set_cancelling();
        v.tick(now);
        let (status_y, status) = row_above_input(&v);
        assert!(status.contains("Cancelling…"), "{status:?}");
        assert_eq!(
            v.test_backend().buffer()[(content_x(&v), status_y)].fg,
            rgb(FAILED)
        );
    }

    #[test]
    fn cancelling_ignores_late_activity_until_turn_ends() {
        let mut v = TuiView::headless_for_test(80, 12);
        let now = Instant::now();
        v.begin_turn();
        v.set_cancelling();
        v.apply_event(&SessionEvent::TextDelta {
            text: "late token".into(),
        });
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "late".into(),
            name: "bash".into(),
            summary: "late tool".into(),
            display: None,
        });

        let status = v
            .turn_status
            .line(now, 80, None)
            .expect("cancelling status");
        let text = status
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(text.contains("Cancelling…"), "{text:?}");

        v.apply_event(&SessionEvent::TurnEnded {
            prompt_id: "p1".into(),
            outcome: shell::TurnOutcome::Cancelled,
        });
        assert!(v.turn_status.line(now, 80, None).is_none());
    }

    #[test]
    fn running_tool_returns_to_waiting_animation_until_turn_ends() {
        let mut v = TuiView::headless_for_test(80, 12);
        let started = Instant::now();
        v.tick(started);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            display: None,
        });
        v.tick(started);
        assert!(v.needs_frame());
        assert!((0..12).any(|row| buffer_row(&v, row).contains("cargo test")));
        let first_tick = v.animation_tick;

        v.tick(started + TOOL_ANIMATION_INTERVAL);
        assert_ne!(v.animation_tick, first_tick);
        assert!(v.needs_frame());

        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "exit 0".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        v.tick(started + TOOL_ANIMATION_INTERVAL * 2);
        assert!(v.needs_frame());
        v.apply_event(&SessionEvent::TurnEnded {
            prompt_id: "p1".into(),
            outcome: shell::TurnOutcome::Completed {
                final_text: String::new(),
            },
        });
        v.tick(started + TOOL_ANIMATION_INTERVAL * 3);
        assert!(!v.needs_frame());
    }

    #[test]
    fn edit_headers_keep_running_and_failed_suffixes() {
        let mut running = TuiView::headless_for_test(80, 24);
        running.apply_event(&SessionEvent::ToolStarted {
            call_id: "e1".into(),
            name: "search_replace".into(),
            summary: "progress.md".into(),
            display: None,
        });
        running.draw().expect("draw running edit");
        let header = buffer_row(&running, find_row(&running, "Edit").expect("edit"));
        assert!(
            header.contains("running"),
            "non-bash tools keep the running suffix\n{}",
            running.test_backend()
        );

        let mut failed = TuiView::headless_for_test(80, 24);
        failed.apply_event(&SessionEvent::ToolStarted {
            call_id: "e1".into(),
            name: "search_replace".into(),
            summary: "secret.rs".into(),
            display: None,
        });
        failed.apply_event(&SessionEvent::ToolFinished {
            call_id: "e1".into(),
            name: "search_replace".into(),
            ok: false,
            outcome: InvocationOutcome::Failed,
            summary: "secret.rs".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        failed.draw().expect("draw failed edit");
        let header = buffer_row(&failed, find_row(&failed, "Edit").expect("edit"));
        assert!(
            header.contains("failed"),
            "non-bash tools keep the failed suffix\n{}",
            failed.test_backend()
        );
    }

    #[test]
    fn running_tool_animation_keeps_header_context_visible() {
        let mut v = TuiView::headless_for_test(32, 12);
        v.set_header(
            Some("nanobuild-mvp"),
            Path::new("/Users/wjs/work/ossp/nanobuild"),
        );
        v.set_context_window(256_000);
        v.apply_event(&SessionEvent::Usage {
            used_tokens: 12_000,
        });
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            display: None,
        });

        let started = Instant::now();
        for frame in 0..3 {
            v.tick(started + TOOL_ANIMATION_INTERVAL * frame);
            let header = buffer_row(&v, header_y(&v));
            assert!(
                header.contains("12K / 256K"),
                "context disappeared on animation frame {frame}: {header:?}"
            );
        }
    }

    #[test]
    fn running_wave_reaches_accent_and_cycles() {
        assert_eq!(running_wave_color(0), rgb(DIM));
        assert_eq!(running_wave_color(TOOL_ANIMATION_STEPS / 2), rgb(RUNNING));
        assert_eq!(running_wave_color(TOOL_ANIMATION_STEPS), rgb(DIM));
    }

    #[test]
    fn successful_read_dims_only_marker_and_keeps_label_and_summary_readable() {
        let line = paint_tool_status("◆ Read  tool.rs".into(), " ok", rgb(OK));

        assert_eq!(line.spans.len(), 3);
        assert_eq!(line.spans[0].content.as_ref(), "◆");
        assert_eq!(line.spans[0].style.fg, Some(rgb(DIM)));
        assert_eq!(line.spans[1].content.as_ref(), " Read");
        assert_eq!(line.spans[1].style.fg, Some(rgb(FG)));
        assert_eq!(line.spans[2].content.as_ref(), "  tool.rs");
        assert_eq!(line.spans[2].style.fg, Some(rgb(FG)));
    }

    #[test]
    fn activity_unselected_status_is_not_dimmed() {
        let header = Some(HeaderPresentation {
            expanded: false,
            group: false,
            status_diamond: false,
            keep_expanded_bright: false,
        });
        let path = SpanStyle {
            role: SpanRole::ToolPath,
            ..SpanStyle::default()
        };
        let failed = SpanStyle {
            role: SpanRole::ToolFailed,
            ..SpanStyle::default()
        };
        assert_eq!(
            compose_style(
                LineStyle::ToolHeader(ToolStatus::Failed),
                &path,
                header,
                false
            )
            .fg,
            Some(rgb(MUTED))
        );
        assert_eq!(
            compose_style(
                LineStyle::ToolHeader(ToolStatus::Failed),
                &failed,
                header,
                false
            )
            .fg,
            Some(rgb(FAILED))
        );
        assert_eq!(
            compose_style(LineStyle::ToolHeader(ToolStatus::Ok), &path, header, true).fg,
            Some(rgb(TOOL_PATH))
        );
    }

    #[test]
    fn activity_tool_output_body_keeps_semantic_color() {
        let path = SpanStyle {
            role: SpanRole::ToolPath,
            ..SpanStyle::default()
        };
        assert_eq!(
            compose_style(LineStyle::ToolOutput, &path, None, false).fg,
            Some(rgb(TOOL_PATH))
        );
        assert_eq!(
            compose_style(LineStyle::ToolOutput, &path, None, true).fg,
            Some(rgb(TOOL_PATH)),
            "body color must not follow title selection"
        );
    }

    #[test]
    fn skill_expanded_header_stays_bright_when_unselected() {
        let header = Some(HeaderPresentation {
            expanded: true,
            group: false,
            status_diamond: false,
            keep_expanded_bright: true,
        });
        let name = SpanStyle {
            role: SpanRole::ToolPath,
            ..SpanStyle::default()
        };
        let verb = SpanStyle {
            role: SpanRole::Plain,
            bold: true,
            ..SpanStyle::default()
        };
        assert_eq!(
            compose_style(LineStyle::ToolHeader(ToolStatus::Ok), &name, header, false).fg,
            Some(rgb(TOOL_PATH)),
            "expanded skill name stays path-colored when unselected"
        );
        let verb_style = compose_style(LineStyle::ToolHeader(ToolStatus::Ok), &verb, header, false);
        assert_eq!(verb_style.fg, Some(rgb(FG)));
        assert!(verb_style.add_modifier.contains(Modifier::BOLD));
        let collapsed = Some(HeaderPresentation {
            expanded: false,
            group: false,
            status_diamond: false,
            keep_expanded_bright: true,
        });
        assert_eq!(
            compose_style(
                LineStyle::ToolHeader(ToolStatus::Ok),
                &name,
                collapsed,
                false
            )
            .fg,
            Some(rgb(MUTED)),
            "collapsed unselected skill stays muted"
        );
        let collapsed_verb = compose_style(
            LineStyle::ToolHeader(ToolStatus::Ok),
            &verb,
            collapsed,
            false,
        );
        assert_eq!(collapsed_verb.fg, Some(rgb(MUTED)));
        assert!(collapsed_verb.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn activity_expanded_group_header_stays_bright_when_unselected() {
        let header = Some(HeaderPresentation {
            expanded: true,
            group: true,
            status_diamond: false,
            keep_expanded_bright: false,
        });
        let label = SpanStyle {
            role: SpanRole::Plain,
            ..SpanStyle::default()
        };
        let failed = SpanStyle {
            role: SpanRole::ToolFailed,
            ..SpanStyle::default()
        };
        let style = compose_style(LineStyle::ToolHeader(ToolStatus::Ok), &label, header, false);
        assert_eq!(style.fg, Some(rgb(FG)));
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            compose_style(
                LineStyle::ToolHeader(ToolStatus::Failed),
                &failed,
                header,
                false
            )
            .fg,
            Some(rgb(FAILED))
        );
    }

    #[test]
    fn activity_running_and_failed_keep_status_colors_together() {
        let header = Some(HeaderPresentation {
            expanded: false,
            group: true,
            status_diamond: false,
            keep_expanded_bright: false,
        });
        let running = SpanStyle {
            role: SpanRole::ToolRunning,
            ..SpanStyle::default()
        };
        let failed = SpanStyle {
            role: SpanRole::ToolFailed,
            dim: true,
            ..SpanStyle::default()
        };
        assert_eq!(
            compose_style(
                LineStyle::ToolHeader(ToolStatus::Failed),
                &running,
                header,
                false
            )
            .fg,
            Some(rgb(RUNNING))
        );
        let failed_style = compose_style(
            LineStyle::ToolHeader(ToolStatus::Failed),
            &failed,
            header,
            false,
        );
        assert_eq!(failed_style.fg, Some(rgb(FAILED)));
        assert!(
            !failed_style.add_modifier.contains(Modifier::DIM),
            "FAILED must not inherit dim"
        );
    }

    fn bash_status_header(expanded: bool) -> HeaderPresentation {
        HeaderPresentation {
            expanded,
            group: false,
            status_diamond: true,
            keep_expanded_bright: false,
        }
    }

    fn paint_bash_diamond(status: ToolStatus, selected: bool, tick: u64) -> Color {
        paint_bash_diamond_at(status, selected, tick, true)
    }

    fn paint_bash_diamond_at(
        status: ToolStatus,
        selected: bool,
        tick: u64,
        expanded: bool,
    ) -> Color {
        let line = PaintedLine {
            spans: vec![crate::tui::PaintedSpan {
                text: "◆".into(),
                style: SpanStyle {
                    role: SpanRole::ToolIndicator,
                    ..SpanStyle::default()
                },
                source_range: None,
            }],
            timestamp: None,
            style: LineStyle::ToolHeader(status),
            anchor: AnchorPoint::Header,
            anchor_entry_id: None,
            selectable: None,
            frame: ToolFrame::None,
            background: None,
            target: None,
            header: Some(bash_status_header(expanded)),
        };
        let painted = paint_entry_line(line, 8, tick, 0, false, selected, ThemePreference::Oscura);
        painted.spans[0].style.fg.expect("diamond fg")
    }

    #[test]
    fn bash_diamond_uses_status_color_when_unselected() {
        assert_eq!(
            paint_bash_diamond(ToolStatus::Ok, false, 0),
            Color::Rgb(0x50, 0xB4, 0x8C),
            "expanded unselected success diamond stays full Oscura teal"
        );
        assert_eq!(
            paint_bash_diamond_at(ToolStatus::Ok, false, 0, false),
            Color::Rgb(0x2A, 0x5C, 0x48),
            "collapsed unselected success diamond is 50% blended toward #030304"
        );
        assert_ne!(
            paint_bash_diamond_at(ToolStatus::Ok, false, 0, false),
            rgb(DIM),
            "dimmed success diamond must still read as green, not DIM"
        );
        assert_eq!(
            paint_bash_diamond(ToolStatus::Failed, false, 0),
            Color::Rgb(0xDC, 0x5A, 0x64),
            "expanded unselected failed diamond stays full Oscura rose"
        );
        assert_eq!(
            paint_bash_diamond_at(ToolStatus::Failed, false, 0, false),
            Color::Rgb(0x70, 0x2F, 0x34),
            "collapsed unselected failed diamond is 50% blended toward #030304"
        );
        assert_ne!(
            paint_bash_diamond_at(ToolStatus::Failed, false, 0, false),
            rgb(DIM),
            "dimmed failed diamond must still read as red, not DIM"
        );
        assert_eq!(
            paint_bash_diamond(ToolStatus::Running, false, 0),
            running_wave_color(0)
        );
        assert_eq!(
            paint_bash_diamond(ToolStatus::Running, false, TOOL_ANIMATION_STEPS / 2),
            running_wave_color(TOOL_ANIMATION_STEPS / 2)
        );
        assert_ne!(
            paint_bash_diamond(ToolStatus::Running, false, 0),
            paint_bash_diamond(ToolStatus::Running, false, TOOL_ANIMATION_STEPS / 2),
            "unselected running diamond must wave"
        );
    }

    #[test]
    fn bash_diamond_keeps_status_color_when_selected() {
        assert_eq!(
            paint_bash_diamond(ToolStatus::Ok, true, 0),
            Color::Rgb(0x50, 0xB4, 0x8C)
        );
        assert_eq!(
            paint_bash_diamond(ToolStatus::Failed, true, 0),
            Color::Rgb(0xDC, 0x5A, 0x64)
        );
        assert_eq!(
            paint_bash_diamond(ToolStatus::Running, true, TOOL_ANIMATION_STEPS / 2),
            running_wave_color(TOOL_ANIMATION_STEPS / 2)
        );
    }

    #[test]
    fn readonly_diamond_stays_dim_when_unselected() {
        let header = Some(HeaderPresentation {
            expanded: false,
            group: false,
            status_diamond: false,
            keep_expanded_bright: false,
        });
        let indicator = SpanStyle {
            role: SpanRole::ToolIndicator,
            ..SpanStyle::default()
        };
        assert_eq!(
            compose_style(
                LineStyle::ToolHeader(ToolStatus::Ok),
                &indicator,
                header,
                false
            )
            .fg,
            Some(rgb(MUTED))
        );
    }

    #[test]
    fn unselected_finished_bash_diamond_is_green() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "echo body".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "echo body".into(),
            preview: "unique-bash-body\n".into(),
            preview_truncated: false,
            display: None,
        });
        v.draw().expect("draw bash");
        let title_y = find_row(&v, "Run").expect("bash title");
        assert_eq!(
            fg_of_text(&v, title_y, "◆"),
            Color::Rgb(0x50, 0xB4, 0x8C),
            "default-expanded unselected bash diamond is full Oscura success teal\n{}",
            v.test_backend()
        );
        assert_eq!(
            fg_of_text(&v, title_y, "Run"),
            rgb(FG),
            "expanded unselected Run verb stays primary, not DIM\n{}",
            v.test_backend()
        );

        let id = v.transcript.interactive_ids()[0];
        v.transcript.set_collapsed(id, true);
        v.draw().expect("draw collapsed bash");
        let collapsed_y = find_row(&v, "Run").expect("collapsed bash title");
        assert_eq!(
            fg_of_text(&v, collapsed_y, "◆"),
            Color::Rgb(0x2A, 0x5C, 0x48),
            "collapsed unselected bash diamond is dimmed Oscura success teal\n{}",
            v.test_backend()
        );
        assert_eq!(
            fg_of_text(&v, collapsed_y, "Run"),
            rgb(MUTED),
            "collapsed unselected Run verb is muted\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn bash_body_plain_span_maps_to_tool_output() {
        let body = compose_style(LineStyle::ToolOutput, &SpanStyle::default(), None, false);
        assert_eq!(
            body.fg,
            Some(rgb(TOOL_OUTPUT)),
            "bash/generic body Plain spans use secondary TOOL_OUTPUT, not primary FG"
        );
        assert_ne!(body.fg, Some(rgb(FG)));

        let prompt = compose_style(
            LineStyle::ToolOutput,
            &SpanStyle {
                role: SpanRole::ToolPrompt,
                ..SpanStyle::default()
            },
            None,
            false,
        );
        assert_eq!(prompt.fg, Some(rgb(DIM)), "$ prompt stays ToolPrompt / DIM");
    }

    #[test]
    fn ansi_dim_does_not_repaint_foreground_as_theme_gray() {
        let span = SpanStyle {
            role: SpanRole::Plain,
            fg: Some(TerminalColor::Indexed(1)),
            dim: true,
            ..SpanStyle::default()
        };
        let style = compose_style(LineStyle::ToolOutput, &span, None, false);
        assert_eq!(style.fg, Some(Color::Indexed(1)));
        assert_ne!(style.fg, Some(ratatui::style::Color::Rgb(0x6A, 0x6A, 0x6A)));
        assert!(style.add_modifier.contains(ratatui::style::Modifier::DIM));
    }

    #[test]
    fn rgb_foreground_background_and_modifiers_map() {
        let span = SpanStyle {
            role: SpanRole::Plain,
            fg: Some(TerminalColor::Rgb(1, 2, 3)),
            bg: Some(TerminalColor::Rgb(4, 5, 6)),
            bold: true,
            italic: true,
            underline: true,
            reverse: true,
            ..SpanStyle::default()
        };
        let style = compose_style(LineStyle::ToolOutput, &span, None, false);
        assert_eq!(style.fg, Some(Color::Rgb(1, 2, 3)));
        assert_eq!(style.bg, Some(Color::Rgb(4, 5, 6)));
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert!(style.add_modifier.contains(Modifier::ITALIC));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(style.add_modifier.contains(Modifier::REVERSED));
        assert!(!style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn tool_auxiliary_maps_to_theme_dim_without_span_dim() {
        let span = SpanStyle {
            role: SpanRole::ToolAuxiliary,
            ..SpanStyle::default()
        };
        assert!(!span.dim);
        let style = compose_style(LineStyle::ToolOutput, &span, None, false);
        assert_eq!(style.fg, Some(rgb(DIM)));
        assert!(!style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn failed_tool_keeps_label_readable_and_red_suffix() {
        let line = paint_tool_status("◆ Read  secret.rs failed".into(), " failed", rgb(FAILED));

        assert_eq!(line.spans.len(), 3);
        assert_eq!(line.spans[0].content.as_ref(), "◆ Read");
        assert_eq!(line.spans[0].style.fg, Some(rgb(FG)));
        assert_eq!(line.spans[1].content.as_ref(), "  secret.rs");
        assert_eq!(line.spans[1].style.fg, Some(rgb(FG)));
        assert_eq!(line.spans[2].content.as_ref(), " failed");
        assert_eq!(line.spans[2].style.fg, Some(rgb(FAILED)));
    }

    fn expand_first_tool(v: &mut TuiView) {
        let id = v.transcript.interactive_ids()[0];
        v.transcript.set_collapsed(id, false);
    }

    fn tool_rail_colors(v: &TuiView) -> Vec<(u16, Color)> {
        let buf = v.test_backend().buffer();
        let start = find_row(v, "Run").expect("tool header");
        let mut colors = Vec::new();
        for y in start..buf.area().height {
            let row = buffer_row(v, y);
            if !row.contains('│') {
                if !colors.is_empty() && row.trim().is_empty() {
                    break;
                }
                continue;
            }
            let x = (0..buf.area().width)
                .find(|&x| buf[(x, y)].symbol() == "│")
                .expect("rail column");
            colors.push((y, buf[(x, y)].fg));
        }
        colors
    }

    #[test]
    fn tool_frame_status_colors() {
        let mut failed = TuiView::headless_for_test(80, 24);
        failed.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "失败\n$ false".into(),
            display: None,
        });
        failed.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: false,
            outcome: InvocationOutcome::Failed,
            summary: "失败\n$ false".into(),
            preview: "boom\n".into(),
            preview_truncated: false,
            display: None,
        });
        expand_first_tool(&mut failed);
        failed.draw().expect("draw failed tool");
        let failed_rails = tool_rail_colors(&failed);
        assert!(
            failed_rails.len() >= 3,
            "expected title, command, and output rails\n{}",
            failed.test_backend()
        );
        assert!(
            failed_rails.iter().all(|(_, color)| *color == rgb(FRAME)),
            "failed rails must stay faint: {failed_rails:?}"
        );

        let mut ok = TuiView::headless_for_test(80, 24);
        ok.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "成功\n$ true".into(),
            display: None,
        });
        ok.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "成功\n$ true".into(),
            preview: "done\n".into(),
            preview_truncated: false,
            display: None,
        });
        expand_first_tool(&mut ok);
        ok.draw().expect("draw ok tool");
        let header = buffer_row(&ok, find_row(&ok, "Run").expect("ok header"));
        assert!(
            !header.contains(" ok"),
            "successful tools must not show a green ok: {header:?}"
        );
        let ok_rails = tool_rail_colors(&ok);
        assert!(
            ok_rails.iter().all(|(_, color)| *color == rgb(FRAME)),
            "completed rails must stay faint: {ok_rails:?}"
        );

        let mut running = TuiView::headless_for_test(80, 24);
        running.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "运行\n$ cargo test".into(),
            display: None,
        });
        running.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "compiling\n".into(),
        });
        running.tick(Instant::now());
        let running_rails = tool_rail_colors(&running);
        assert!(
            running_rails.len() >= 3,
            "running frame should include title, command, and output\n{}",
            running.test_backend()
        );
        assert!(
            running_rails.iter().all(|(_, color)| *color == rgb(FRAME)),
            "running rails must stay faint, not wave: {running_rails:?}"
        );
    }

    #[test]
    fn expanded_edit_header_stays_bright_until_collapsed() {
        let mut edit = TuiView::headless_for_test(100, 24);
        edit.apply_event(&SessionEvent::ToolStarted {
            call_id: "e1".into(),
            name: "search_replace".into(),
            summary: "crates/nanobuild/src/tui/transcript.rs".into(),
            display: None,
        });
        edit.apply_event(&SessionEvent::ToolFinished {
            call_id: "e1".into(),
            name: "search_replace".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "crates/nanobuild/src/tui/transcript.rs".into(),
            preview: String::new(),
            preview_truncated: false,
            display: Some(tools::ToolDisplayData::Edit(tools::EditDisplay {
                path: "crates/nanobuild/src/tui/transcript.rs".into(),
                kind: tools::EditKind::Update,
                hunks: Vec::new(),
                additions: 1,
                deletions: 0,
                line_count: None,
                preview: None,
            })),
        });
        edit.draw().expect("draw expanded edit");
        let y = find_row(&edit, "transcript.rs").expect("expanded path");
        assert_eq!(fg_of_text(&edit, y, "Edit"), rgb(FG));
        assert_eq!(fg_of_text(&edit, y, "transcript.rs"), rgb(TOOL_PATH));

        let id = edit.transcript.interactive_ids()[0];
        edit.transcript.set_collapsed(id, true);
        edit.draw().expect("draw collapsed edit");
        let y = find_row(&edit, "transcript.rs").expect("collapsed path");
        assert_eq!(fg_of_text(&edit, y, "Edit"), rgb(MUTED));
        assert_eq!(fg_of_text(&edit, y, "transcript.rs"), rgb(MUTED));
    }

    #[test]
    fn expanded_read_header_stays_bright_and_uses_dim_rail() {
        let mut read = TuiView::headless_for_test(100, 24);
        start_view_read(
            &mut read,
            "r1",
            "crates/nanobuild/src/tui/render.rs",
            "fn attach() {}",
        );
        finish_view_read(
            &mut read,
            "r1",
            "crates/nanobuild/src/tui/render.rs",
            "fn attach() {}",
        );
        read.draw().expect("draw collapsed read");
        let y = find_row(&read, "render.rs").expect("collapsed path");
        assert_eq!(fg_of_text(&read, y, "Read"), rgb(MUTED));
        assert_eq!(fg_of_text(&read, y, "render.rs"), rgb(MUTED));
        assert!(
            !buffer_row(&read, y).contains('│'),
            "collapsed read has no rail\n{}",
            read.test_backend()
        );

        let id = read.transcript.interactive_ids()[0];
        read.transcript.set_collapsed(id, false);
        read.draw().expect("draw expanded read");
        let y = find_row(&read, "render.rs").expect("expanded path");
        assert_eq!(fg_of_text(&read, y, "Read"), rgb(FG));
        assert_eq!(fg_of_text(&read, y, "render.rs"), rgb(TOOL_PATH));
        assert_eq!(fg_of_text(&read, y, "│"), rgb(FRAME));
        let body = find_row(&read, "fn attach").expect("read body");
        let body_row = buffer_row(&read, body);
        let rail = body_row.find('│').expect("rail");
        let code = body_row.find("fn attach").expect("code");
        assert_eq!(
            rail,
            content_x(&read) as usize,
            "rail sits on the content column: {body_row:?}"
        );
        assert!(
            code > rail + 1,
            "code sits to the right of the rail: {body_row:?}"
        );
        assert_eq!(fg_of_text(&read, body, "│"), rgb(FRAME));
    }

    #[test]
    fn expanded_list_search_and_write_headers_stay_bright_until_collapsed() {
        let mut list = TuiView::headless_for_test(100, 24);
        list.apply_event(&SessionEvent::ToolFinished {
            call_id: "l1".into(),
            name: "list_dir".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "src (3 entries)".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        list.draw().expect("draw collapsed list");
        let y = find_row(&list, "src").expect("collapsed list");
        assert_eq!(fg_of_text(&list, y, "List"), rgb(MUTED));
        assert_eq!(fg_of_text(&list, y, "src"), rgb(MUTED));
        let id = list.transcript.interactive_ids()[0];
        list.transcript.set_collapsed(id, false);
        list.draw().expect("draw expanded list");
        let y = find_row(&list, "src").expect("expanded list");
        assert_eq!(fg_of_text(&list, y, "List"), rgb(FG));
        assert_eq!(fg_of_text(&list, y, "src"), rgb(TOOL_PATH));

        let mut search = TuiView::headless_for_test(100, 24);
        search.apply_event(&SessionEvent::ToolFinished {
            call_id: "s1".into(),
            name: "grep".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: r#""needle" in crates/src (2 matches)"#.into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        search.draw().expect("draw collapsed search");
        let y = find_row(&search, "needle").expect("collapsed search");
        assert_eq!(fg_of_text(&search, y, "Search"), rgb(MUTED));
        assert_eq!(fg_of_text(&search, y, "needle"), rgb(MUTED));
        let id = search.transcript.interactive_ids()[0];
        search.transcript.set_collapsed(id, false);
        search.draw().expect("draw expanded search");
        let y = find_row(&search, "needle").expect("expanded search");
        assert_eq!(fg_of_text(&search, y, "Search"), rgb(FG));
        assert_eq!(fg_of_text(&search, y, "needle"), rgb(WRITING));
        assert_eq!(fg_of_text(&search, y, "crates/src"), rgb(TOOL_PATH));

        let mut write = TuiView::headless_for_test(100, 24);
        write.apply_event(&SessionEvent::ToolFinished {
            call_id: "w1".into(),
            name: "write_file".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "src/a.rs (2 lines)".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        write.draw().expect("draw collapsed write");
        let y = find_row(&write, "a.rs").expect("collapsed write");
        assert_eq!(fg_of_text(&write, y, "Write"), rgb(MUTED));
        assert_eq!(fg_of_text(&write, y, "a.rs"), rgb(MUTED));
        let id = write.transcript.interactive_ids()[0];
        write.transcript.set_collapsed(id, false);
        write.draw().expect("draw expanded write");
        let y = find_row(&write, "a.rs").expect("expanded write");
        assert_eq!(fg_of_text(&write, y, "Write"), rgb(FG));
        assert_eq!(fg_of_text(&write, y, "a.rs"), rgb(TOOL_PATH));
    }

    #[test]
    fn expanded_grouped_tools_stay_bright_and_use_dim_rail() {
        let mut grouped = TuiView::headless_for_test(100, 24);
        let list_display = tools::ToolDisplayData::List(tools::ListDisplay {
            root: "src/tools".into(),
            rows: vec![tools::ListRow::File {
                path: "zeta.rs".into(),
                depth: 1,
            }],
            entry_count: 2,
            truncated: false,
        });
        grouped.apply_event(&SessionEvent::ToolStarted {
            call_id: "l1".into(),
            name: "list_dir".into(),
            summary: "src/tools (2 entries)".into(),
            display: Some(list_display.clone()),
        });
        grouped.apply_event(&SessionEvent::ToolFinished {
            call_id: "l1".into(),
            name: "list_dir".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "src/tools (2 entries)".into(),
            preview: String::new(),
            preview_truncated: false,
            display: Some(list_display),
        });
        start_view_read(&mut grouped, "r1", "src/one.rs", "fn grouped_attach() {}");
        finish_view_read(&mut grouped, "r1", "src/one.rs", "fn grouped_attach() {}");
        let list_id = grouped.transcript.entries()[0].id();
        let read_id = grouped.transcript.entries()[1].id();
        grouped.sync_scrollback();
        grouped.activity_state.set_expanded(list_id, true);
        grouped.draw().expect("draw collapsed members");
        let collapsed_list = find_row(&grouped, "src/tools").expect("collapsed list");
        assert_eq!(fg_of_text(&grouped, collapsed_list, "List"), rgb(MUTED));
        assert_eq!(
            fg_of_text(&grouped, collapsed_list, "src/tools"),
            rgb(MUTED)
        );
        assert!(
            !buffer_row(&grouped, collapsed_list).contains('│'),
            "collapsed member has no rail\n{}",
            grouped.test_backend()
        );

        grouped.transcript.set_collapsed(list_id, false);
        grouped.transcript.set_collapsed(read_id, false);
        grouped.draw().expect("draw expanded members");
        let list_header = find_row(&grouped, "src/tools").expect("list header");
        assert_eq!(fg_of_text(&grouped, list_header, "List"), rgb(FG));
        assert_eq!(
            fg_of_text(&grouped, list_header, "src/tools"),
            rgb(TOOL_PATH)
        );
        assert_eq!(fg_of_text(&grouped, list_header, "(2 entries)"), rgb(DIM));
        assert_eq!(fg_of_text(&grouped, list_header, "│"), rgb(FRAME));
        let list_root = find_row(&grouped, "- src/tools/").expect("list root");
        assert_eq!(list_root, list_header + 2, "blank row before list root");
        assert_eq!(
            fg_of_text(&grouped, list_root, "src/tools"),
            rgb(TOOL_OUTPUT)
        );
        let list_body = find_row(&grouped, "zeta.rs").expect("list body");
        assert_eq!(fg_of_text(&grouped, list_body, "zeta.rs"), rgb(TOOL_OUTPUT));
        let list_row = buffer_row(&grouped, list_body);
        let list_rail = list_row.find('│').expect("list rail");
        let file = list_row.find("zeta.rs").expect("file");
        assert_eq!(list_rail, content_x(&grouped) as usize, "{list_row:?}");
        assert!(file > list_rail + 1, "{list_row:?}");

        let read_header = find_row(&grouped, "one.rs").expect("read header");
        assert_eq!(fg_of_text(&grouped, read_header, "Read"), rgb(FG));
        assert_eq!(fg_of_text(&grouped, read_header, "one.rs"), rgb(TOOL_PATH));
        assert_eq!(fg_of_text(&grouped, read_header, "│"), rgb(FRAME));
        let read_body = find_row(&grouped, "fn grouped_attach").expect("read body");
        let read_row = buffer_row(&grouped, read_body);
        let read_rail = read_row.find('│').expect("read rail");
        let code = read_row.find("fn grouped_attach").expect("code");
        assert_eq!(read_rail, content_x(&grouped) as usize, "{read_row:?}");
        assert!(code > read_rail + 1, "{read_row:?}");
        let group_header = find_row(&grouped, "Listed 1 dir").expect("group header");
        assert!(
            !buffer_row(&grouped, group_header).contains('│'),
            "group header stays rail-less\n{}",
            grouped.test_backend()
        );

        grouped.transcript.set_collapsed(read_id, true);
        grouped.draw().expect("draw collapsed read member");
        let collapsed_read = find_row(&grouped, "one.rs").expect("collapsed read");
        assert_eq!(fg_of_text(&grouped, collapsed_read, "Read"), rgb(MUTED));
        assert_eq!(fg_of_text(&grouped, collapsed_read, "one.rs"), rgb(MUTED));
        assert!(
            !buffer_row(&grouped, collapsed_read).contains('│'),
            "collapsed member drops the rail\n{}",
            grouped.test_backend()
        );
    }

    #[test]
    fn expanded_edit_rail_is_dim_and_collapsed_bash_has_none() {
        let mut edit = TuiView::headless_for_test(80, 24);
        edit.apply_event(&SessionEvent::ToolStarted {
            call_id: "e1".into(),
            name: "search_replace".into(),
            summary: "card.rs".into(),
            display: None,
        });
        edit.apply_event(&SessionEvent::ToolFinished {
            call_id: "e1".into(),
            name: "search_replace".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "card.rs".into(),
            preview: "diff --git a/card.rs b/card.rs\n+ok\n".into(),
            preview_truncated: false,
            display: None,
        });
        expand_first_tool(&mut edit);
        edit.draw().expect("draw edit");
        let y = find_row(&edit, "Edit").expect("edit header");
        assert!(
            buffer_row(&edit, y).contains('│'),
            "expanded edit keeps a rail\n{}",
            edit.test_backend()
        );
        assert_eq!(fg_of_text(&edit, y, "│"), rgb(FRAME));

        let mut bash = TuiView::headless_for_test(80, 24);
        bash.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "echo hi".into(),
            display: None,
        });
        bash.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "echo hi".into(),
            preview: "hi\n".into(),
            preview_truncated: false,
            display: None,
        });
        let id = bash.transcript.interactive_ids()[0];
        bash.transcript.set_collapsed(id, true);
        bash.draw().expect("draw collapsed bash");
        let y = find_row(&bash, "Run").expect("bash title");
        assert!(
            !buffer_row(&bash, y).contains('│'),
            "collapsed bash has no rail\n{}",
            bash.test_backend()
        );
    }

    #[test]
    fn tool_output_line_fills_row_so_collapse_cannot_leave_glyphs() {
        let line = PaintedLine {
            spans: vec![crate::tui::PaintedSpan {
                text: "hello".into(),
                style: SpanStyle::default(),
                source_range: None,
            }],
            timestamp: None,
            style: LineStyle::ToolOutput,
            anchor: AnchorPoint::Header,
            anchor_entry_id: None,
            selectable: None,
            frame: ToolFrame::None,
            background: None,
            target: None,
            header: None,
        };
        let painted = paint_entry_line(line, 80, 0, 0, false, false, ThemePreference::Oscura);
        assert_eq!(
            painted.width(),
            80,
            "short tool rows must pad to the terminal width so a later collapse cannot leave stale glyphs"
        );
    }

    #[test]
    fn collapsing_expanded_bash_does_not_leave_orphaned_markdown_extensions() {
        let preview = "\
On branch nanobuild-mvp
Untracked files:
	docs/superpowers/plans/2026-09-03-tool-frame-rendering.md
	docs/superpowers/specs/2026-09-03-tool-frame-rendering-design.md
";
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("提交当前更改的代码");
        v.apply_event(&SessionEvent::TextDelta {
            text: "我来先查看当前仓库的 git 状态，了解有哪些更改需要提交。".into(),
        });
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "查看当前 git 状态，了解有哪些更改\n$ git status".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "查看当前 git 状态，了解有哪些更改\n$ git status".into(),
            preview: preview.into(),
            preview_truncated: false,
            display: None,
        });
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c2".into(),
            name: "bash".into(),
            summary: "查看修改的文件统计\n$ git diff --stat".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c2".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "查看修改的文件统计\n$ git diff --stat".into(),
            preview: " crates/nanobuild/src/tui/render.rs | 12 +++++++++++-\n".into(),
            preview_truncated: false,
            display: None,
        });
        v.draw().expect("draw expanded");
        assert!(
            buffer_has(&v, "tool-frame-rendering.md")
                || (0..v.test_backend().buffer().area().height)
                    .any(|y| buffer_row(&v, y).contains(".md")),
            "expanded git status should show the markdown paths\n{}",
            v.test_backend()
        );

        let ids = v.transcript.interactive_ids();
        for id in ids {
            v.transcript.set_collapsed(id, true);
        }
        v.draw().expect("draw collapsed");

        for y in 0..v.test_backend().buffer().area().height {
            let row = buffer_row(&v, y);
            let trimmed = row.trim();
            assert_ne!(
                trimmed,
                ".md",
                "collapsed view left a dangling .md on row {y}\n{}",
                v.test_backend()
            );
            if trimmed.ends_with(".md") {
                assert!(
                    trimmed.contains("Run") || trimmed.contains('/'),
                    "collapsed view left a path fragment on row {y}: {trimmed:?}\n{}",
                    v.test_backend()
                );
            }
        }
        assert!(
            !buffer_has(&v, "Untracked files"),
            "collapsed bash must hide git status output\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn diff_change_rows_paint_semantic_backgrounds() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "查看差异\n$ git diff".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true, outcome: InvocationOutcome::Succeeded,
            summary: "查看差异\n$ git diff".into(),
            preview: "diff --git a/card.rs b/card.rs\n--- a/card.rs\n+++ b/card.rs\n@@ -1 +1 @@\n-old\n+new\n context\n".into(),
            preview_truncated: false,
            display: None,
        });
        v.draw().expect("draw diff");
        let buf = v.test_backend().buffer();
        let insert_y = find_row(&v, "+new").expect("insert row");
        let delete_y = find_row(&v, "-old").expect("delete row");
        let meta_y = find_row(&v, "diff --git").expect("meta row");
        let hunk_y = find_row(&v, "@@ -1").expect("hunk row");
        let context_y = find_row(&v, " context").expect("context row");

        let insert_x = (0..buf.area().width)
            .find(|&x| buf[(x, insert_y)].symbol() == "+")
            .expect("insert plus");
        assert_eq!(buf[(insert_x, insert_y)].bg, reset_bg());
        assert_ne!(buf[(insert_x, insert_y)].bg, rgb(DIFF_INSERT_BG));
        assert_eq!(buf[(insert_x, insert_y)].fg, rgb(TOOL_OUTPUT));
        assert_ne!(buf[(insert_x, insert_y)].fg, rgb(DIFF_INSERT));
        let delete_x = (0..buf.area().width)
            .find(|&x| buf[(x, delete_y)].symbol() == "-")
            .expect("delete minus");
        assert_eq!(buf[(delete_x, delete_y)].bg, reset_bg());
        assert_ne!(buf[(delete_x, delete_y)].bg, rgb(DIFF_DELETE_BG));
        assert_eq!(buf[(delete_x, delete_y)].fg, rgb(TOOL_OUTPUT));
        assert_ne!(buf[(delete_x, delete_y)].fg, rgb(DIFF_DELETE));
        let meta_x = (0..buf.area().width)
            .find(|&x| buf[(x, meta_y)].symbol() == "d")
            .expect("diff meta");
        assert_eq!(buf[(meta_x, meta_y)].bg, reset_bg());
        assert_eq!(buf[(meta_x, meta_y)].fg, rgb(TOOL_OUTPUT));
        assert_ne!(buf[(meta_x, meta_y)].fg, rgb(DIFF_META));
        let hunk_x = (0..buf.area().width)
            .find(|&x| buf[(x, hunk_y)].symbol() == "@")
            .expect("hunk mark");
        assert_eq!(buf[(hunk_x, hunk_y)].bg, reset_bg());
        assert_eq!(buf[(hunk_x, hunk_y)].fg, rgb(TOOL_OUTPUT));
        assert_ne!(buf[(hunk_x, hunk_y)].fg, rgb(DIFF_HUNK));
        let context_x = (0..buf.area().width)
            .find(|&x| buf[(x, context_y)].symbol() == "c")
            .expect("context text");
        assert_eq!(buf[(context_x, context_y)].fg, rgb(TOOL_OUTPUT));
        assert_ne!(buf[(context_x, context_y)].bg, rgb(DIFF_INSERT_BG));
        assert_ne!(buf[(context_x, context_y)].bg, rgb(DIFF_DELETE_BG));
    }

    #[tokio::test]
    async fn tool_frame_chrome_is_not_selectable() {
        let clipboard = MemoryClipboard::new();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "检查\n$ git diff crates/nanobuild/src/tui/card.rs".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "检查\n$ git diff crates/nanobuild/src/tui/card.rs".into(),
            preview: "diff --git a/card.rs b/card.rs\n".into(),
            preview_truncated: false,
            display: None,
        });
        v.draw().expect("draw tool");

        let row = find_row(&v, "$ git diff").expect("command row");
        let origin = v.transcript_area.y;
        let offset = row.saturating_sub(origin) as usize;
        assert_eq!(
            v.scrollback.text_point(offset, 0, true),
            None,
            "the rail column must not be a selectable text point"
        );
        let buf = v.test_backend().buffer();
        let start = (0..buf.area().width)
            .find(|&x| buf[(x, row)].symbol() == "$")
            .expect("prompt");
        let end = (0..buf.area().width)
            .rev()
            .find(|&x| buf[(x, row)].symbol() != " ")
            .expect("command end");
        assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
        assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
        assert!(v.handle_crossterm(mouse_up(end, row)).is_none());
        wait_clipboard(&mut v, &clipboard, 1).await;
        let copied = clipboard.texts();
        assert_eq!(copied.len(), 1, "{copied:?}");
        assert!(
            copied[0].contains("$ git diff crates/nanobuild/src/tui/card.rs"),
            "{copied:?}"
        );
        assert!(
            !copied[0].contains('│'),
            "copied text must omit the rail: {copied:?}"
        );
    }

    #[test]
    fn tool_frame_selection_and_narrow_layout_regression() {
        let mut v = TuiView::headless_for_test(28, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "查看 card.rs 的更改\n$ git diff crates/nanobuild/src/tui/card.rs".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "查看 card.rs 的更改\n$ git diff crates/nanobuild/src/tui/card.rs".into(),
            preview: "diff --git a/card.rs b/card.rs\n+added line\n".into(),
            preview_truncated: false,
            display: None,
        });
        v.draw().expect("draw narrow tool");
        assert_no_horizontal_overflow(&v);
        let header = find_row(&v, "Run").unwrap_or_else(|| panic!("header\n{}", v.test_backend()));
        assert!(
            buffer_row(&v, header).contains('│'),
            "narrow titles must keep a rail column\n{}",
            v.test_backend()
        );
        let origin = v.transcript_area.y;
        assert_eq!(
            v.scrollback
                .line_hit(header.saturating_sub(origin) as usize)
                .map(|hit| hit.interactive_header),
            Some(true)
        );
        let body = find_row(&v, "+added").expect("output");
        assert_eq!(
            v.scrollback
                .line_hit(body.saturating_sub(origin) as usize)
                .map(|hit| hit.interactive_header),
            Some(false)
        );
    }

    #[test]
    fn permission_wait_freezes_braille_but_keeps_diamond_pulse() {
        let mut v = TuiView::headless_for_test(80, 12);
        let now = Instant::now();
        v.tick(now);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            display: None,
        });
        v.tick(now + TOOL_ANIMATION_INTERVAL);
        v.set_permission_ask(Some(("bash", "cargo test")));
        v.tick(now + TOOL_ANIMATION_INTERVAL);
        let tool_tick = v.animation_tick;
        let (status_y, status) = row_above_input(&v);
        let diamond_color = v.test_backend().buffer()[(content_x(&v), status_y)].fg;
        assert!(status.contains("◆ Waiting for approval…"), "{status:?}");
        assert!(v.needs_frame());

        v.tick(now + TOOL_ANIMATION_INTERVAL + STATUS_ANIMATION_INTERVAL);
        assert_eq!(
            v.animation_tick, tool_tick,
            "Braille tool animation must freeze"
        );
        assert_ne!(
            v.test_backend().buffer()[(content_x(&v), status_y)].fg,
            diamond_color,
            "approval diamond should keep pulsing"
        );
    }

    #[test]
    fn terminal_event_clears_permission_status_and_animation() {
        let mut v = TuiView::headless_for_test(80, 12);
        let now = Instant::now();
        v.begin_turn();
        v.set_permission_ask(Some(("bash", "cargo test")));
        assert!(v.turn_status.animation_active());

        v.apply_event(&SessionEvent::TurnEnded {
            prompt_id: "p1".into(),
            outcome: shell::TurnOutcome::Cancelled,
        });

        assert!(v.permission.is_none());
        assert!(v.turn_status.line(now, 80, None).is_none());
        assert!(!v.turn_status.animation_active());
    }

    fn status_line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn compacting_status_keeps_context_and_stop_hint() {
        let mut v = TuiView::headless_for_test(80, 12);
        v.set_header(Some("nanobuild-mvp"), Path::new("/tmp"));
        v.set_context_window(256_000);
        v.apply_event(&SessionEvent::Usage {
            used_tokens: 12_000,
        });
        v.begin_turn();
        v.apply_event(&SessionEvent::OperationStarted {
            operation: shell::SessionOperation::Compacting,
        });
        let now = Instant::now();
        v.tick(now);
        let header = buffer_row(&v, header_y(&v));
        assert!(
            header.contains("12K / 256K"),
            "header context must stay visible during compact: {header:?}"
        );
        let (status_y, status) = row_above_input(&v);
        assert!(status.contains("Compacting…"), "{status:?}");
        assert!(status.contains("Ctrl+C stop"), "{status:?}");
        assert!(status.contains("⇣12K"), "{status:?}");
        assert_eq!(
            v.test_backend().buffer()[(content_x(&v), status_y)].fg,
            rgb(BRANCH),
            "compacting spinner should reuse BRANCH"
        );
    }

    #[test]
    fn clearing_status_reuses_writing_color_and_omits_stop() {
        let mut v = TuiView::headless_for_test(80, 12);
        v.set_ui_operation(Some(UiOperation::ClearingSession));
        v.tick(Instant::now());
        let (status_y, status) = row_above_input(&v);
        assert!(status.contains("Clearing session…"), "{status:?}");
        assert!(
            !status.contains("Ctrl+C stop"),
            "clear must not show a stop hint: {status:?}"
        );
        assert_eq!(
            v.test_backend().buffer()[(content_x(&v), status_y)].fg,
            rgb(WRITING),
            "clearing spinner should reuse WRITING"
        );
    }

    #[test]
    fn rewind_status_omits_stop() {
        let mut v = TuiView::headless_for_test(80, 12);
        v.apply_event(&SessionEvent::OperationStarted {
            operation: shell::SessionOperation::Rewinding,
        });
        v.tick(Instant::now());
        let (status_y, status) = row_above_input(&v);
        assert!(status.contains("Rewinding…"), "{status:?}");
        assert!(
            !status.contains("Ctrl+C stop"),
            "rewind must not show a stop hint: {status:?}"
        );
        assert_eq!(
            v.test_backend().buffer()[(content_x(&v), status_y)].fg,
            rgb(RETRYING),
            "rewinding spinner should reuse RETRYING"
        );
    }

    #[test]
    fn narrow_status_drops_right_metadata_in_order() {
        let t0 = Instant::now();
        let mut status = TurnStatus::default();
        status.begin_turn(t0);
        status.apply_event(
            &SessionEvent::OperationStarted {
                operation: shell::SessionOperation::Compacting,
            },
            t0,
        );
        let now = t0 + Duration::from_secs(3);
        let used = Some(12_000);
        let wide = status_line_text(&status.line(now, 120, used).expect("wide status"));
        assert!(wide.contains("Ctrl+C stop"), "{wide:?}");
        assert!(wide.contains("⇣12K"), "{wide:?}");
        assert!(wide.contains("3.0s"), "{wide:?}");

        let mut saw_drop_stop = false;
        let mut saw_drop_token = false;
        let mut saw_drop_elapsed = false;
        let mut prev = wide;
        for width in (1..=120).rev() {
            let text = status_line_text(&status.line(now, width, used).expect("status"));
            if prev.contains("Ctrl+C stop") && !text.contains("Ctrl+C stop") {
                saw_drop_stop = true;
                assert!(
                    text.contains("⇣12K"),
                    "token must remain after dropping stop at width {width}: {text:?}"
                );
                assert!(
                    text.contains("3.0s"),
                    "elapsed must remain after dropping stop at width {width}: {text:?}"
                );
            }
            if prev.contains("⇣12K") && !text.contains("⇣12K") {
                saw_drop_token = true;
                assert!(
                    !text.contains("Ctrl+C stop"),
                    "stop must already be gone before dropping token at width {width}: {text:?}"
                );
                assert!(
                    text.contains("3.0s"),
                    "elapsed must remain after dropping token at width {width}: {text:?}"
                );
            }
            if prev.contains("3.0s") && !text.contains("3.0s") {
                saw_drop_elapsed = true;
                assert!(
                    !text.contains("Ctrl+C stop") && !text.contains("⇣12K"),
                    "stop and token must already be gone before dropping elapsed at width {width}: {text:?}"
                );
            }
            prev = text;
        }
        assert!(saw_drop_stop, "stop hint should drop first");
        assert!(saw_drop_token, "token should drop after stop");
        assert!(saw_drop_elapsed, "elapsed should drop last");

        let tiny = status.line(now, 1, used).expect("spinner remains");
        assert!(
            !tiny.spans.is_empty() && !tiny.spans[0].content.is_empty(),
            "left spinner must remain at width 1"
        );
    }

    #[test]
    fn notice_event_toasts_instead_of_transcript() {
        let mut v = TuiView::headless_for_test(80, 12);
        v.apply_event(&SessionEvent::Notice {
            text: "skipped binary: bin.dat".into(),
        });
        v.tick(Instant::now());
        assert!(
            buffer_has(&v, "skipped binary: bin.dat"),
            "Notice must toast for 2s\n{}",
            v.test_backend()
        );
        assert!(
            !v.transcript.entries().iter().any(|entry| {
                matches!(
                    entry,
                    TranscriptEntry::System { text, .. } if text.contains("skipped binary")
                )
            }),
            "Notice must not enter the transcript"
        );

        let mut err = TuiView::headless_for_test(80, 12);
        err.apply_event(&SessionEvent::Error {
            message: "boom".into(),
        });
        err.tick(Instant::now());
        assert!(
            err.transcript.entries().iter().any(|entry| {
                matches!(
                    entry,
                    TranscriptEntry::System {
                        text,
                        kind: SystemKind::Error,
                        ..
                    } if text == "boom"
                )
            }),
            "Error still goes to transcript"
        );
        assert!(
            err.toast.is_none(),
            "Error must not toast: {:?}",
            err.toast.as_ref().map(|toast| toast.text.as_str())
        );
    }

    #[test]
    fn toast_renders_when_idle_and_expires_on_tick() {
        let mut v = TuiView::headless_for_test(80, 12);
        let t0 = Instant::now();
        v.tick(t0);
        assert!(
            !(0..v.test_backend().buffer().area().height)
                .any(|y| buffer_row(&v, y).contains("rewind cannot be stopped")),
            "idle view must not show toast before it is set\n{}",
            v.test_backend()
        );

        v.toast(
            "rewind cannot be stopped",
            Duration::from_secs(2),
            ToastKind::Danger,
        );
        v.tick(t0);
        assert!(
            (0..v.test_backend().buffer().area().height)
                .any(|y| buffer_row(&v, y).contains("rewind cannot be stopped")),
            "idle toast must occupy the status area\n{}",
            v.test_backend()
        );
        assert!(
            v.needs_frame(),
            "active toast must keep the view ticking so it can expire"
        );

        v.tick(Instant::now() + Duration::from_secs(3));
        assert!(
            !(0..v.test_backend().buffer().area().height)
                .any(|y| buffer_row(&v, y).contains("rewind cannot be stopped")),
            "expired toast must leave the buffer\n{}",
            v.test_backend()
        );
    }

    fn fill_users(v: &mut TuiView, n: usize) {
        for i in 0..n {
            v.echo_user(&format!("line {i}"));
        }
    }

    fn pin_viewport_to(v: &mut TuiView, target: InteractionTarget) {
        v.sync_scrollback();
        let (start, _) = v
            .scrollback
            .target_span(target)
            .expect("pinned target span");
        v.follow = false;
        v.scroll = start;
        v.anchor = v.scrollback.anchor_at(start);
    }

    fn buffer_has(v: &TuiView, needle: &str) -> bool {
        (0..v.test_backend().buffer().area().height).any(|y| buffer_row(v, y).contains(needle))
    }

    fn popup_has(v: &TuiView, needle: &str) -> bool {
        let Some(popup) = v.overlays.modal_chrome.popup_area else {
            return false;
        };
        let buf = v.test_backend().buffer();
        (popup.y..popup.bottom()).any(|y| {
            let mut row = String::new();
            for x in popup.x..popup.right() {
                row.push_str(buf[(x, y)].symbol());
            }
            row.contains(needle)
        })
    }

    fn popup_col_of(v: &TuiView, y: u16, needle: &str) -> u16 {
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        let buf = v.test_backend().buffer();
        for x in popup.x..popup.right() {
            let mut s = String::new();
            for col in x..popup.right() {
                s.push_str(buf[(col, y)].symbol());
            }
            if s.starts_with(needle) {
                return x;
            }
        }
        panic!("needle {needle:?} not found as a cell-prefix on y={y}");
    }

    fn buffer_text(v: &TuiView) -> String {
        (0..v.test_backend().buffer().area().height)
            .map(|y| buffer_row(v, y))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn find_row(v: &TuiView, needle: &str) -> Option<u16> {
        (0..v.test_backend().buffer().area().height).find(|&y| buffer_row(v, y).contains(needle))
    }

    fn assert_cue_centered(v: &TuiView, label: &str) {
        let y = find_row(v, label).unwrap_or_else(|| {
            panic!("missing cue {label:?}\n{}", v.test_backend());
        });
        let buffer = v.test_backend().buffer();
        let width = buffer.area().width as usize;
        let mut start = None;
        let mut col = 0u16;
        while col < buffer.area().width {
            if buffer[(col, y)].symbol() != " " {
                start = Some(col as usize);
                break;
            }
            col = col.saturating_add(1);
        }
        let start = start.expect("cue row should contain the label");
        let expected = width.saturating_sub(UnicodeWidthStr::width(label)) / 2;
        assert_eq!(
            start,
            expected,
            "cue {label:?} should be centered on row {y}\n{}",
            v.test_backend()
        );
    }

    fn find_visual_row(v: &TuiView, needle: &str) -> Option<u16> {
        (0..v.test_backend().buffer().area().height)
            .find(|&y| visual_buffer_row(v, y).contains(needle))
    }

    fn visual_buffer_row(v: &TuiView, y: u16) -> String {
        let buffer = v.test_backend().buffer();
        let mut text = String::new();
        let mut x = 0u16;
        while x < buffer.area().width {
            let symbol = buffer[(x, y)].symbol();
            text.push_str(symbol);
            x = x.saturating_add(UnicodeWidthStr::width(symbol).max(1) as u16);
        }
        text
    }

    fn mouse_down(column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn mouse_scroll(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn mouse_move(column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn mouse_drag(column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn mouse_up(column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn off_bottom_delta_sets_cue_resize_and_fold_do_not() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "ponder".into(),
        });
        fill_users(&mut v, 40);
        let _ = v.draw();
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert!(!v.follow);
        let thought = v.transcript.interactive_ids()[0];
        let rev = v.transcript.content_revision();
        let _ = v.draw();
        assert!(
            buffer_has(&v, JUMP_TO_BOTTOM_CUE),
            "leaving the bottom without new output still offers jump\n{}",
            v.test_backend()
        );
        assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
        assert_cue_centered(&v, JUMP_TO_BOTTOM_CUE);

        let _ = v.terminal.resize(Rect::new(0, 0, 60, 20));
        assert!(v.handle_crossterm(Event::Resize(60, 20)).is_none());
        let _ = v.draw();
        assert!(!v.new_output, "resize must not set the new-output cue");
        assert!(buffer_has(&v, JUMP_TO_BOTTOM_CUE));
        assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
        assert_eq!(v.transcript.content_revision(), rev);

        v.transcript.toggle_collapsed(thought);
        let _ = v.draw();
        assert!(!v.new_output, "fold must not set the new-output cue");
        assert!(buffer_has(&v, JUMP_TO_BOTTOM_CUE));
        assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
        assert_eq!(v.transcript.content_revision(), rev);

        v.apply_event(&SessionEvent::TextDelta {
            text: "fresh assistant".into(),
        });
        let _ = v.draw();
        assert!(v.new_output);
        assert!(
            buffer_has(&v, NEW_MESSAGES_CUE),
            "assistant delta while off-bottom must show new-messages cue\n{}",
            v.test_backend()
        );
        assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
        assert_cue_centered(&v, NEW_MESSAGES_CUE);

        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "more thought".into(),
        });
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "out\n".into(),
        });
        let _ = v.draw();
        assert!(v.new_output);
        assert!(buffer_has(&v, NEW_MESSAGES_CUE));
        assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
    }

    #[test]
    fn cue_clears_on_end_echo_user_and_replace() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.apply_event(&SessionEvent::TextDelta {
            text: "delta".into(),
        });
        let _ = v.draw();
        assert!(v.new_output);

        v.handle_crossterm(key('x'));
        let cursor_before = v.input.cursor();
        v.handle_crossterm(key_code(KeyCode::End));
        assert_eq!(v.input.cursor(), cursor_before);
        assert!(!v.follow, "Input End must not jump the transcript");
        assert!(v.new_output, "Input End must not clear the cue");
        assert!(buffer_has(&v, NEW_MESSAGES_CUE));

        v.handle_crossterm(key_code(KeyCode::Tab));
        v.handle_crossterm(key_code(KeyCode::End));
        let _ = v.draw();
        assert!(v.follow);
        assert!(!v.new_output);
        assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
        assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));

        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.apply_event(&SessionEvent::TextDelta {
            text: "again".into(),
        });
        let _ = v.draw();
        assert!(v.new_output);
        assert_eq!(v.focus, Focus::Scrollback);
        v.handle_crossterm(key_code(KeyCode::End));
        let _ = v.draw();
        assert!(v.follow);
        assert!(!v.new_output);

        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.apply_event(&SessionEvent::TextDelta {
            text: "third".into(),
        });
        assert!(v.new_output);
        v.echo_user("next prompt");
        assert!(v.follow);
        assert!(!v.new_output);

        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.apply_event(&SessionEvent::TextDelta {
            text: "fourth".into(),
        });
        v.selection = Some(InteractionTarget::Member(v.transcript.entries()[0].id()));
        v.replace_items(&[]);
        assert!(v.follow);
        assert!(!v.new_output);
        assert!(v.selection.is_none());
        assert!(v.anchor.is_none());
    }

    #[test]
    fn clicking_follow_cue_returns_to_bottom() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::PageUp));
        let _ = v.draw();
        assert!(!v.follow);
        let jump_y = find_row(&v, JUMP_TO_BOTTOM_CUE).expect("jump cue");
        v.handle_crossterm(mouse_down(content_x(&v), jump_y));
        let _ = v.draw();
        assert!(v.follow, "clicking the cue row must follow the bottom");
        assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
        assert!(!buffer_has(&v, NEW_MESSAGES_CUE));

        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.apply_event(&SessionEvent::TextDelta {
            text: "fresh".into(),
        });
        let _ = v.draw();
        assert!(v.new_output);
        let msg_y = find_row(&v, NEW_MESSAGES_CUE).expect("new-messages cue");
        v.handle_crossterm(mouse_down(v.cue_area.right().saturating_sub(1), msg_y));
        let _ = v.draw();
        assert!(v.follow);
        assert!(!v.new_output);
        assert!(!buffer_has(&v, NEW_MESSAGES_CUE));
        assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));
    }

    #[test]
    fn scroll_up_with_short_content_does_not_show_jump_cue() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("short prompt");
        let _ = v.draw();
        assert!(v.follow);
        assert!(!buffer_has(&v, JUMP_TO_BOTTOM_CUE));

        v.handle_crossterm(key_code(KeyCode::PageUp));
        let _ = v.draw();
        assert!(v.follow, "page up on short content must not leave bottom");
        assert!(
            !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
            "short content must not display jump cue\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn cue_status_and_toast_coexist_at_normal_height() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let now = Instant::now();
        v.begin_turn();
        let _ = v.draw_at(now);
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.apply_event(&SessionEvent::TextDelta {
            text: "stream".into(),
        });
        v.toast("clipboard ping", Duration::from_secs(2), ToastKind::Info);
        let _ = v.draw_at(now);
        let cue_y = find_row(&v, NEW_MESSAGES_CUE).expect("cue row");
        let toast_y = find_row(&v, "clipboard ping").expect("toast row");
        let status_y = find_row(&v, "Responding")
            .or_else(|| find_row(&v, "Waiting for response"))
            .expect("status row");
        assert_ne!(cue_y, toast_y);
        assert_ne!(cue_y, status_y);
        assert_ne!(toast_y, status_y);
        assert!(
            cue_y < toast_y && toast_y < status_y,
            "cue, toast, status order"
        );
    }

    #[test]
    fn slash_card_overlays_scrollback_without_moving_history() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let _ = v.draw();
        let before_area = v.transcript_area;
        let before_page = v.page;
        let before_scroll = v.scroll;
        let before_top = buffer_row(&v, before_area.y);

        v.handle_crossterm(key('/'));
        let _ = v.draw();

        assert_eq!(v.transcript_area, before_area);
        assert_eq!(v.page, before_page);
        assert_eq!(v.scroll, before_scroll);
        assert_eq!(buffer_row(&v, before_area.y), before_top);
        let card = v.card_layout.as_ref().expect("slash card");
        assert!(
            card.outer.y >= v.transcript_area.y
                && card.outer.bottom() <= v.transcript_area.bottom(),
            "slash card must be painted inside the scrollback surface\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn permission_card_overlays_scrollback_without_changing_baseline_geometry() {
        let now = Instant::now();
        let mut baseline = TuiView::headless_for_test(80, 24);
        fill_users(&mut baseline, 40);
        baseline.set_permission_ask(Some(("bash", "cargo test")));
        baseline.permission = None;
        let _ = baseline.draw_at(now);
        let expected_area = baseline.transcript_area;
        let expected_page = baseline.page;
        let expected_scroll = baseline.scroll;
        let expected_top = buffer_row(&baseline, expected_area.y);

        let mut overlay = TuiView::headless_for_test(80, 24);
        fill_users(&mut overlay, 40);
        overlay.set_permission_ask(Some(("bash", "cargo test")));
        let _ = overlay.draw_at(now);

        assert_eq!(overlay.transcript_area, expected_area);
        assert_eq!(overlay.page, expected_page);
        assert_eq!(overlay.scroll, expected_scroll);
        assert_eq!(buffer_row(&overlay, expected_area.y), expected_top);
        let card = overlay.card_layout.as_ref().expect("permission card");
        assert!(
            card.outer.y >= overlay.transcript_area.y
                && card.outer.bottom() <= overlay.transcript_area.bottom(),
            "permission card must be painted inside the scrollback surface\n{}",
            overlay.test_backend()
        );
    }

    #[test]
    fn permission_card_keeps_footer_while_body_scrolls() {
        let mut v = TuiView::headless_for_test(80, 24);
        let summary = (0..20)
            .map(|i| format!("perm-body-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        v.set_permission_ask(Some(("bash", &summary)));
        let _ = v.draw();
        assert!(buffer_has(&v, "Permission required"));
        assert!(buffer_has(&v, "Run"));
        assert!(buffer_has(&v, "Allow"));
        let body = v.card_layout.as_ref().expect("permission card").body;
        let in_card_body = |v: &TuiView, body: Rect, needle: &str| {
            (body.y..body.y.saturating_add(body.height)).any(|y| buffer_row(v, y).contains(needle))
        };
        assert!(
            in_card_body(&v, body, "perm-body-00"),
            "first summary line starts in the card body\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        let _ = v.draw();
        assert!(
            v.permission
                .as_ref()
                .is_some_and(|state| state.expanded && state.body_scroll == 0),
            "first PageDown must expand a collapsed bash card without jumping"
        );
        let body = v.card_layout.as_ref().expect("permission card").body;
        assert!(
            in_card_body(&v, body, "perm-body-00"),
            "expand-in-place must keep the first command line visible\n{}",
            v.test_backend()
        );
        assert!(
            in_card_body(&v, body, "perm-body-04"),
            "newly revealed command lines under the fold must stay on screen\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        let _ = v.draw();
        let body = v.card_layout.as_ref().expect("permission card").body;
        assert!(
            buffer_has(&v, "Always allow"),
            "footer must stay while the body scrolls\n{}",
            v.test_backend()
        );
        assert!(
            !(body.y..body.y.saturating_add(body.height))
                .any(|y| buffer_row(&v, y).contains("perm-body-00")),
            "second PageDown should hide the first summary line\n{}",
            v.test_backend()
        );
        assert!(v
            .permission
            .as_ref()
            .is_some_and(|state| state.body_scroll > 0));
        assert!(v.follow);
    }

    #[test]
    fn wheel_down_through_bash_blocks_reaches_bottom_without_bouncing() {
        let mut v = TuiView::headless_for_test(150, 16);
        for i in 0..12 {
            let display = Some(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                command: "git log --oneline HEAD~20..HEAD | wc -l".into(),
                task_id: None,
            }));
            v.apply_event(&SessionEvent::ToolStarted {
                call_id: format!("wheel-{i}"),
                name: "bash".into(),
                summary: "统计提交数量".into(),
                display: display.clone(),
            });
            v.apply_event(&SessionEvent::ToolFinished {
                call_id: format!("wheel-{i}"),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "统计提交数量".into(),
                preview: "20\n".into(),
                preview_truncated: false,
                display,
            });
        }
        v.draw().unwrap();
        v.scroll_to_top();
        v.draw().unwrap();
        for step in 0..60 {
            let before = v.scroll;
            v.handle_crossterm(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 4,
                row: 4,
                modifiers: KeyModifiers::NONE,
            }));
            v.draw().unwrap();
            assert!(
                v.scroll > before,
                "wheel step {step} bounced: {before} -> {}",
                v.scroll
            );
            let after = v.scroll;
            v.draw().unwrap();
            assert_eq!(v.scroll, after, "idle redraw moved the viewport");
            if v.follow {
                break;
            }
        }
        assert!(v.follow, "downward wheel never reached the bottom");
        for _ in 0..60 {
            let before = v.scroll;
            v.handle_crossterm(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 4,
                row: 4,
                modifiers: KeyModifiers::NONE,
            }));
            v.draw().unwrap();
            assert!(v.scroll < before, "upward wheel failed to advance");
            if v.scroll == 0 {
                break;
            }
        }
        assert_eq!(v.scroll, 0, "upward wheel never reached the top");
    }

    #[test]
    fn bash_two_line_summary_stays_visible_on_wheel() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_permission_ask(Some(("bash", "查看当前 git 状态\n$ git status")));
        let _ = v.draw();
        let body = v.card_layout.as_ref().expect("permission card").body;
        let in_card_body = |v: &TuiView, body: Rect, needle: &str| {
            (body.y..body.y.saturating_add(body.height))
                .any(|y| visual_buffer_row(v, y).contains(needle))
        };
        assert!(
            in_card_body(&v, body, "查看当前 git 状态"),
            "description must stay in the card body\n{}",
            v.test_backend()
        );
        assert!(
            in_card_body(&v, body, "$ git status"),
            "command must stay in the card body\n{}",
            v.test_backend()
        );
        assert_eq!(body.height, 2, "two-line bash summary needs two body rows");

        assert!(v
            .handle_crossterm(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 4,
                row: body.y,
                modifiers: KeyModifiers::NONE,
            }))
            .is_none());
        let _ = v.draw();
        let body = v.card_layout.as_ref().expect("permission card").body;
        assert!(
            in_card_body(&v, body, "查看当前 git 状态"),
            "wheel must not hide the description\n{}",
            v.test_backend()
        );
        assert!(
            in_card_body(&v, body, "$ git status"),
            "wheel must not hide the command\n{}",
            v.test_backend()
        );
        assert_eq!(
            v.permission.as_ref().map(|state| state.body_scroll),
            Some(0),
            "short summaries must not body-scroll"
        );
    }

    #[test]
    fn slash_card_click_selects_without_executing() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('/'));
        let _ = v.draw();
        assert_eq!(
            v.input.selected_slash().as_ref().map(|e| e.command()),
            Some("/help")
        );
        let delete_y = find_row(&v, "/delete").expect("slash row");
        assert!(v.handle_crossterm(mouse_down(4, delete_y)).is_none());
        assert_eq!(
            v.input.selected_slash().as_ref().map(|e| e.command()),
            Some("/delete")
        );
        assert_eq!(v.input.buffer(), "/");
        let _ = v.draw();
        assert!(buffer_has(&v, "Commands"));
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(s)) if s == "/delete"
        ));
    }

    #[test]
    fn slash_card_uses_theme_color_for_command_and_dim_color_for_help() {
        let mut v = TuiView::headless_for_test(80, 24);
        for c in "/res".chars() {
            assert!(v.handle_crossterm(key(c)).is_none());
        }
        let _ = v.draw();

        let row = find_row(&v, "/resume").expect("resume slash row");
        let text = buffer_row(&v, row);
        let command_x = text.find("/resume").expect("command column") as u16;
        let help_x = text.find("Resume a previous session").expect("help column") as u16;
        let buffer = v.test_backend().buffer();

        assert_eq!(buffer[(command_x, row)].fg, rgb(BRANCH));
        assert_eq!(buffer[(help_x, row)].fg, rgb(DIM));
        assert_eq!(buffer[(command_x, row)].bg, rgb(super::super::SLASH_SEL));
        assert_eq!(buffer[(help_x, row)].bg, rgb(super::super::SLASH_SEL));
    }

    #[test]
    fn slash_card_includes_skill_rows_after_builtins() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_skill_slash_entries(&[SkillSlashEntry {
            command: "/review".into(),
            help: "Review the diff.".into(),
            tab: "/review ".into(),
        }]);
        for c in "/re".chars() {
            assert!(v.handle_crossterm(key(c)).is_none());
        }
        assert!(v.input.overlay_open());
        let _ = v.draw();
        assert!(buffer_has(&v, "/resume"), "{}", buffer_text(&v));
        assert!(buffer_has(&v, "/rewind"), "{}", buffer_text(&v));
        assert!(buffer_has(&v, "/rename"), "{}", buffer_text(&v));
        assert!(buffer_has(&v, "/review"), "{}", buffer_text(&v));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(
            v.input.selected_slash().as_ref().map(|e| e.command()),
            Some("/review")
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Tab)).is_none());
        assert_eq!(v.input.buffer(), "/review ");
    }

    #[test]
    fn resume_picker_overlays_history_and_emits_selected_path() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let _ = v.draw();
        let entries = vec![
            picker_entry("/tmp/first.jsonl", "First conversation", "first"),
            picker_entry("/tmp/second.jsonl", "Second conversation", "second"),
        ];

        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        let _ = v.draw();
        assert!(
            v.card_layout.is_none(),
            "resume must not use the 8-row card"
        );
        assert!(buffer_has(&v, "Resume session"), "{}", v.test_backend());
        assert!(buffer_has(&v, "[X]"), "{}", v.test_backend());
        assert!(buffer_has(&v, "/ to search"), "{}", v.test_backend());
        assert!(buffer_has(&v, "First conversation"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "Second conversation"),
            "{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "(●)") && !buffer_has(&v, "(○)"),
            "resume rows use the highlight instead of radio markers\n{}",
            v.test_backend()
        );

        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(path))
                if path.as_path() == Path::new("/tmp/second.jsonl")
        ));
        assert!(v.overlays.resume.is_none());
    }

    #[test]
    fn resume_modal_is_near_fullscreen_on_100x40() {
        let mut v = TuiView::headless_for_test(100, 40);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        let _ = v.draw();
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        assert_eq!(popup, Rect::new(1, 1, 98, 38), "{}", v.test_backend());
        assert!(v.handle_crossterm(mouse_down(0, 20)).is_none());
        assert!(v.overlays.resume.is_none(), "gutter click closes");
    }

    #[test]
    fn skills_modal_stays_large_centered_on_100x40() {
        let mut v = TuiView::headless_for_test(100, 40);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::Project
                )]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        assert_eq!(popup.width, 90, "{}", v.test_backend());
        assert_eq!(popup.height, 26, "{}", v.test_backend());
        assert_eq!(popup.x, 5);
    }

    #[test]
    fn resume_page_down_uses_full_list_height_not_medium() {
        let entries: Vec<SessionPickerEntry> = (0..28)
            .map(|i| picker_entry(&format!("/tmp/p{i}.jsonl"), &format!("Page{i}"), "1h ago"))
            .collect();
        let mut v = TuiView::headless_for_test(100, 40);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        assert_eq!(v.overlays.modal_list.selected, 0);
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        assert_eq!(
            v.overlays.modal_list.selected, 27,
            "full() list height on 100x40 is > 25 (medium); one PageDown must reach the last of 28"
        );
    }

    #[test]
    fn resume_expand_keeps_sessions_above_selected() {
        let entries: Vec<SessionPickerEntry> = (0..5)
            .map(|i| picker_entry(&format!("/tmp/pin{i}.jsonl"), &format!("Pin{i}"), "1h ago"))
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(v.overlays.modal_list.selected, 2);
        assert_eq!(v.overlays.modal_list.scroll, 0);
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert_eq!(
            v.overlays.modal_list.scroll,
            0,
            "expand must not pin by setting scroll = selected\n{}",
            v.test_backend()
        );
        assert_eq!(v.overlays.modal_list.selected, 2);
        assert!(buffer_has(&v, "Pin2"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "Pin0"),
            "sessions above the expanded title must stay visible\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_expand_last_visible_row_scrolls_up_enough_for_details() {
        let entries: Vec<SessionPickerEntry> = (0..30)
            .map(|i| {
                picker_entry(
                    &format!("/tmp/tail{i:02}.jsonl"),
                    &format!("Tail{i:02}"),
                    "1h ago",
                )
            })
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        for _ in 0..40 {
            assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        }
        let _ = v.draw();
        assert_eq!(v.overlays.modal_list.selected, 29);
        let scroll_before = v.overlays.modal_list.scroll;
        assert!(scroll_before > 0, "last row is below the first page");
        assert!(buffer_has(&v, "Tail29"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, &format!("Tail{scroll_before:02}")),
            "top of the window before expand\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(
            buffer_has(&v, "Session:"),
            "Codex scrolls up just enough so the last-row details are visible\n{}",
            v.test_backend()
        );
        assert!(buffer_has(&v, "Tail29"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "Tail28"),
            "sessions immediately above the last row stay\n{}",
            v.test_backend()
        );
        assert!(
            v.overlays.modal_list.scroll > scroll_before,
            "must eat rows above to reveal details, scroll {} -> {}\n{}",
            scroll_before,
            v.overlays.modal_list.scroll,
            v.test_backend()
        );
        assert!(
            v.overlays.modal_list.scroll < v.overlays.modal_list.selected,
            "must not pin the title to the top of the list\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, &format!("Tail{scroll_before:02}")),
            "the old top row should leave to make room for details\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_wheel_moves_selection_when_expanded_details_fit() {
        let entries: Vec<SessionPickerEntry> = (0..5)
            .map(|i| picker_entry(&format!("/tmp/pin{i}.jsonl"), &format!("Pin{i}"), "1h ago"))
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_list.selected, 2);
        assert_eq!(v.overlays.modal_list.scroll, 0);
        v.handle_wheel(1);
        assert_eq!(
            v.overlays.modal_list.selected,
            3,
            "wheel must move to the next session when details already fit\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_page_down_leaves_details_when_they_cannot_scroll() {
        let entries = [
            picker_entry("/tmp/a.jsonl", "Alpha session title", "1h ago"),
            picker_entry("/tmp/b.jsonl", "Beta session title", "2h ago"),
            picker_entry("/tmp/c.jsonl", "Gamma session title", "3h ago"),
        ];
        let mut v = TuiView::headless_for_test(80, 16);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_list.selected, 0);
        for _ in 0..6 {
            assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
        }
        assert!(
            v.overlays.modal_list.selected > 0,
            "PageDown past the last detail row must change sessions\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_expand_adds_scrollbar_when_details_overflow() {
        let entries = [
            picker_entry("/tmp/a.jsonl", "Alpha session title", "1h ago"),
            picker_entry("/tmp/b.jsonl", "Beta session title", "2h ago"),
            picker_entry("/tmp/c.jsonl", "Gamma session title", "3h ago"),
        ];
        let mut v = TuiView::headless_for_test(80, 16);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "█"),
            "collapsed 3 rows need no thumb\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "█"),
            "expanded content must show its overflow\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_scrollbar_follows_leaf_index_when_many_sessions() {
        let entries: Vec<SessionPickerEntry> = (0..40)
            .map(|i| {
                picker_entry(
                    &format!("/tmp/many{i}.jsonl"),
                    &format!("Many{i}"),
                    "1h ago",
                )
            })
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        let _ = v.draw();
        assert!(
            buffer_has(&v, "█"),
            "40 leaves need a thumb\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(
            buffer_has(&v, "█"),
            "expand must keep leaf-count thumb\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_picker_selection_stops_at_ends() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([
                picker_entry("/tmp/first.jsonl", "First conversation", "first"),
                picker_entry("/tmp/second.jsonl", "Second conversation", "second"),
                picker_entry("/tmp/third.jsonl", "Third conversation", "third"),
            ])
            .to_vec(),
        }));

        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
        let first = v.overlays.modal_list.selected;
        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
        assert_eq!(
            v.overlays.modal_list.selected, first,
            "Up stops at the first visible row"
        );

        for _ in 0..10 {
            assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        }
        let last = v.overlays.modal_list.selected;
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert_eq!(
            v.overlays.modal_list.selected, last,
            "Down stops at the last visible row"
        );
        assert!(last > first, "grouped list has more than one visible row");
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(path))
                if path.as_path() == Path::new("/tmp/third.jsonl")
        ));
    }

    #[test]
    fn resume_picker_jk_moves_like_rewind_and_stops_at_ends() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([
                picker_entry("/tmp/first.jsonl", "First conversation", "first"),
                picker_entry("/tmp/second.jsonl", "Second conversation", "second"),
            ])
            .to_vec(),
        }));
        assert!(v.handle_crossterm(key('k')).is_none());
        assert!(
            v.overlays.modal_list.search_active,
            "k from the first row focuses search like up"
        );
        assert!(v.overlays.modal_list.query.is_empty());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(!v.overlays.modal_list.search_active);
        let first = v.overlays.modal_list.selected;
        assert!(v.handle_crossterm(key('j')).is_none());
        let last = v.overlays.modal_list.selected;
        assert!(v.handle_crossterm(key('j')).is_none());
        assert_eq!(v.overlays.modal_list.selected, last);
        assert!(last > first);
        assert!(
            v.overlays.modal_list.query.is_empty(),
            "j/k must not enter the query while the list is focused"
        );
        assert!(v.handle_crossterm(key('k')).is_none());
        assert_eq!(v.overlays.modal_list.selected, first);
    }

    #[test]
    fn resume_picker_ctrl_c_closes_without_resuming() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([picker_entry(
                "/tmp/first.jsonl",
                "First conversation",
                "first",
            )])
            .to_vec(),
        }));
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC { .. })
        ));
        assert!(v.overlays.resume.is_none());
    }

    #[test]
    fn resume_picker_escape_closes_without_submitting() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([picker_entry(
                "/tmp/first.jsonl",
                "First conversation",
                "first",
            )])
            .to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.overlays.resume.is_none());
    }

    #[test]
    fn resume_picker_has_no_gutter_with_seven_rows() {
        let entries: Vec<SessionPickerEntry> = (0..7)
            .map(|i| picker_entry(&format!("/tmp/s{i}.jsonl"), &format!("S{i}"), ""))
            .collect();
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        let _ = v.draw();
        assert!(
            v.card_layout.is_none(),
            "resume must not use the 8-row card"
        );
        assert!(!buffer_has(&v, "Today ("), "{}", v.test_backend());
        assert!(!buffer_has(&v, "Older ("), "{}", v.test_backend());
        assert!(buffer_has(&v, "S0"), "{}", v.test_backend());
        assert!(buffer_has(&v, "S6"), "{}", v.test_backend());
    }

    fn resume_entries() -> [SessionPickerEntry; 3] {
        [
            picker_entry("/tmp/alpha.jsonl", "Alpha one", "just now"),
            picker_entry("/tmp/beta.jsonl", "Beta two", "1m ago"),
            picker_entry("/tmp/gamma.jsonl", "Gamma three", "2h ago"),
        ]
    }

    #[test]
    fn resume_picker_type_filters_titles_and_backspace_restores() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('/')).is_none());
        for ch in "gam".chars() {
            assert!(v.handle_crossterm(key(ch)).is_none());
        }
        assert_eq!(v.overlays.modal_list.query, "gam");
        let _ = v.draw();
        assert!(buffer_has(&v, "Gamma three"));
        assert!(!buffer_has(&v, "Alpha one"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "Beta two"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(path))
                if path.as_path() == Path::new("/tmp/gamma.jsonl")
        ));

        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('/')).is_none());
        for ch in "zzz".chars() {
            assert!(v.handle_crossterm(key(ch)).is_none());
        }
        assert_eq!(v.overlays.modal_list.query, "zzz");
        let _ = v.draw();
        assert!(!buffer_has(&v, "Alpha one"), "{}", v.test_backend());
        for _ in 0..3 {
            assert!(v.handle_crossterm(key_code(KeyCode::Backspace)).is_none());
        }
        assert!(v.overlays.modal_list.query.is_empty());
        let _ = v.draw();
        assert!(buffer_has(&v, "Alpha one"));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(
            !v.overlays.modal_list.search_active,
            "down leaves search onto the first session"
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(path))
                if path.as_path() == Path::new("/tmp/beta.jsonl")
        ));
    }

    #[test]
    fn resume_picker_slash_then_title_filters_without_literal_slash() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([
                picker_entry("/tmp/alpha.jsonl", "Alpha one", "just now"),
                picker_entry("/tmp/current.jsonl", "当前代码", "1m ago"),
            ])
            .to_vec(),
        }));
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.overlays.modal_list.query.is_empty());
        for ch in "当前代码".chars() {
            assert!(v.handle_crossterm(key(ch)).is_none());
        }
        assert_eq!(v.overlays.modal_list.query, "当前代码");
        let _ = v.draw();
        assert!(buffer_has(&v, "search:"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "1m ago"),
            "matching session should stay visible\n{}",
            v.test_backend()
        );
        assert!(!buffer_has(&v, "Alpha one"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "No matches"), "{}", v.test_backend());
    }

    #[test]
    fn resume_picker_esc_clears_query_then_closes() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.handle_crossterm(key('z')).is_none());
        assert_eq!(v.overlays.modal_list.query, "z");
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.overlays.resume.is_some());
        assert!(v.overlays.modal_list.query.is_empty());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(path))
                if path.as_path() == Path::new("/tmp/beta.jsonl")
        ));

        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.overlays.resume.is_none());
    }

    #[test]
    fn resume_picker_enter_on_empty_filter_does_not_resume() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.handle_crossterm(key('z')).is_none());
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(v.overlays.resume.is_some());
    }

    #[test]
    fn resume_picker_d_then_y_emits_delete_listed_session() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key('d')).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Delete this session?"));
        assert!(v.overlays.resume.is_some());
        assert!(matches!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::DeleteListedSession(path))
                if path.as_path() == Path::new("/tmp/beta.jsonl")
        ));
        assert!(v.overlays.resume.is_some());
    }

    #[test]
    fn resume_delete_confirm_enter_does_not_resume() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('d')).is_none());
        let _ = v.draw();
        assert!(
            buffer_has(&v, "Delete this session?"),
            "{}",
            v.test_backend()
        );
        assert!(
            v.handle_crossterm(key_enter()).is_none(),
            "Enter on delete confirm must not resume"
        );
        assert!(v.overlays.resume.is_some(), "picker stays open");
        assert!(
            v.overlays
                .resume
                .as_ref()
                .is_some_and(|state| state.pending_delete),
            "Enter must not leave the y/n confirm"
        );
    }

    #[test]
    fn resume_picker_d_then_n_cancels_delete_and_keeps_list() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('d')).is_none());
        assert!(v.handle_crossterm(key('n')).is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(path))
                if path.as_path() == Path::new("/tmp/alpha.jsonl")
        ));
    }

    #[test]
    fn resume_picker_up_from_first_leaf_does_not_select_a_header() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        let first = v.overlays.modal_list.selected;
        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
        assert_eq!(
            v.overlays.modal_list.selected, first,
            "flat resume has no header above the first leaf"
        );
        assert!(
            v.overlays.modal_list.search_active,
            "up from the first row focuses search"
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(!v.overlays.modal_list.search_active);
        assert_eq!(v.overlays.modal_list.selected, first);
        assert!(v.handle_crossterm(key('d')).is_none());
        assert!(
            v.overlays
                .resume
                .as_ref()
                .is_some_and(|state| state.pending_delete),
            "first row is a leaf so d arms delete"
        );
        let _ = v.draw();
        assert!(
            buffer_has(&v, "Delete this session?"),
            "{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_picker_j_moves_visible_rows_not_query() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('j')).is_none());
        assert!(
            v.overlays.modal_list.query.is_empty(),
            "list-focused j must move"
        );
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(path))
                if path.as_path() == Path::new("/tmp/beta.jsonl")
        ));

        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.handle_crossterm(key('o')).is_none());
        assert_eq!(v.overlays.modal_list.query, "o");
        assert!(v.overlays.modal_list.search_active);
        assert!(v.handle_crossterm(key('j')).is_none());
        assert_eq!(
            v.overlays.modal_list.query, "oj",
            "search-focused j types into the query"
        );
    }

    #[test]
    fn resume_picker_slash_refocuses_existing_query_after_list_navigation() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.handle_crossterm(key('a')).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(!v.overlays.modal_list.search_active);
        assert_eq!(v.overlays.modal_list.query, "a");

        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.overlays.modal_list.search_active);
        assert_eq!(
            v.overlays.modal_list.query, "a",
            "refocusing must preserve the query"
        );
        assert!(v.handle_crossterm(key('b')).is_none());
        assert_eq!(v.overlays.modal_list.query, "ab");
        assert!(v.handle_crossterm(key('/')).is_none());
        assert_eq!(
            v.overlays.modal_list.query, "ab/",
            "focused slash remains literal"
        );
    }

    #[test]
    fn resume_picker_query_clamps_selection_instead_of_resetting() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(v.handle_crossterm(key('e')).is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(path))
                if path.as_path() == Path::new("/tmp/gamma.jsonl")
        ));
    }

    #[test]
    fn resume_picker_click_disarms_pending_delete() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        assert!(v.handle_crossterm(key('d')).is_none());
        v.draw().expect("draw picker");
        assert!(buffer_has(&v, "Delete this session?"));
        assert!(v
            .overlays
            .resume
            .as_ref()
            .is_some_and(|state| state.pending_delete));
        let leaf_hits: Vec<_> = v
            .modal_row_hits
            .iter()
            .filter(|(_, _, group)| group.is_none())
            .cloned()
            .collect();
        assert!(
            leaf_hits.len() >= 2,
            "need two leaf hits\n{}",
            v.test_backend()
        );
        let (idx, rect, _) = leaf_hits[1];
        assert!(v.handle_crossterm(mouse_down(rect.x, rect.y)).is_none());
        assert_eq!(v.overlays.modal_list.selected, idx);
        assert!(
            !v.overlays
                .resume
                .as_ref()
                .is_some_and(|state| state.pending_delete),
            "clicking a leaf must disarm pending delete"
        );
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "Delete this session?"),
            "{}",
            v.test_backend()
        );
        assert!(
            v.handle_crossterm(key('y')).is_none(),
            "click must disarm delete so y is not confirm"
        );
        assert!(v.overlays.resume.is_some());
    }

    #[test]
    fn resume_picker_is_flat_mtime_list_without_age_headers() {
        let now = std::time::SystemTime::now();
        let mut today_a = picker_entry("/tmp/t1.jsonl", "Today A", "just now");
        today_a.modified = now;
        let mut today_b = picker_entry("/tmp/t2.jsonl", "Today B", "just now");
        today_b.modified = now;
        let mut older = picker_entry("/tmp/old.jsonl", "Older C", "8d ago");
        older.modified = now - Duration::from_secs(8 * 86400);
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([today_a, today_b, older]).to_vec(),
        }));
        let _ = v.draw();
        assert!(!buffer_has(&v, "Today ("), "{}", v.test_backend());
        assert!(!buffer_has(&v, "This week"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "Older ("), "{}", v.test_backend());
        assert!(buffer_has(&v, "Today A"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Older C"), "{}", v.test_backend());
        let first = find_row(&v, "Today A").expect("first leaf");
        let second = find_row(&v, "Today B").expect("second");
        let third = find_row(&v, "Older C").expect("third");
        assert!(first < second && second < third, "mtime order");
    }

    #[test]
    fn resume_modal_uses_caret_column_leaves() {
        let now = std::time::SystemTime::now();
        let mut today = picker_entry("/tmp/t.jsonl", "Today A", "just now");
        today.modified = now;
        let mut older = picker_entry("/tmp/o.jsonl", "Older C", "8d ago");
        older.modified = now - Duration::from_secs(8 * 86400);
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([today, older]).to_vec(),
        }));
        let _ = v.draw();
        assert!(
            !popup_has(&v, "◆"),
            "modal leaves must not use ◆\n{}",
            v.test_backend()
        );
        let today_y = find_row(&v, "Today A").expect("today leaf");
        let older_y = find_row(&v, "Older C").expect("older leaf");
        let today_x = popup_col_of(&v, today_y, "Today A");
        let older_x = popup_col_of(&v, older_y, "Older C");
        assert_eq!(
            today_x,
            older_x,
            "titles must share a column\n{}\n{}",
            buffer_row(&v, today_y),
            buffer_row(&v, older_y)
        );
        assert_eq!(
            v.test_backend().buffer()[(today_x.saturating_sub(2), today_y)].symbol(),
            MODAL_CHEVRON,
            "selected leaf caret two cols left of title\n{}",
            buffer_row(&v, today_y)
        );
        assert_eq!(
            v.test_backend().buffer()[(older_x.saturating_sub(2), older_y)].symbol(),
            " ",
            "unselected leaf caret slot is empty\n{}",
            buffer_row(&v, older_y)
        );
        let row = buffer_row(&v, today_y);
        let title = row.find("Today A").expect("title col");
        let time = row.find("just now").expect("time col");
        assert!(
            time > title + "Today A".len(),
            "time must be right-aligned\n{row:?}"
        );
        assert!(
            !buffer_has(&v, "type to filter"),
            "old card footer must not repeat under the modal\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_modal_has_no_foldable_age_headers() {
        let now = std::time::SystemTime::now();
        let mut today = picker_entry("/tmp/t.jsonl", "Today A", "just now");
        today.modified = now;
        let mut older = picker_entry("/tmp/o.jsonl", "Older C", "8d ago");
        older.modified = now - Duration::from_secs(8 * 86400);
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([today, older]).to_vec(),
        }));
        let _ = v.draw();
        assert!(
            v.modal_row_hits.iter().all(|(_, _, group)| group.is_none()),
            "flat resume has no group-header hits\n{}",
            v.test_backend()
        );
        assert!(buffer_has(&v, "Today A"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Older C"), "{}", v.test_backend());
    }

    #[test]
    fn resume_modal_search_paints_cursor_and_ellipsis() {
        let mut long = picker_entry(
            "/tmp/long.jsonl",
            "You must call the list_dir tool exactly once with path before answering after receiving",
            "1m ago",
        );
        long.modified = std::time::SystemTime::now();
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([long]).to_vec(),
        }));
        let _ = v.draw();
        assert!(
            popup_has(&v, "\u{2026}"),
            "long titles truncate with ellipsis\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.handle_crossterm(key('a')).is_none());
        let _ = v.draw();
        let y = find_row(&v, "search: a").expect("search row");
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        let buf = v.test_backend().buffer();
        assert!(
            (popup.x..popup.right()).any(|x| buf[(x, y)].modifier.contains(Modifier::REVERSED)),
            "search cursor missing\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_modal_slash_moves_terminal_cursor_to_search_bar() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        let _ = v.draw();
        assert!(v.handle_crossterm(key('/')).is_none());
        let _ = v.draw();
        let y = find_row(&v, "search:").expect("search row");
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        let buf = v.test_backend().buffer();
        let cursor_x = (popup.x..popup.right())
            .find(|&x| buf[(x, y)].modifier.contains(Modifier::REVERSED))
            .expect("painted search caret");
        v.test_backend_mut()
            .assert_cursor_position(Position::new(cursor_x, y));
    }

    #[test]
    fn help_right_expands_the_focused_shortcut() {
        let mut v = TuiView::headless_for_test(100, 40);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(
            !popup_has(&v, "arms rewind"),
            "collapsed help keeps the tail hidden\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(
            popup_has(&v, "arms rewind"),
            "right arrow must expand the focused shortcut\n{}",
            v.test_backend()
        );
        assert!(v.overlays.modal_list.expanded.contains("Esc"));
        v.handle_crossterm(key_code(KeyCode::Left));
        let _ = v.draw();
        assert!(!popup_has(&v, "arms rewind"));
    }

    #[test]
    fn help_modal_plain_leaves_use_caret_slot() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(
            !popup_has(&v, "◆"),
            "help leaves must not use ◆\n{}",
            v.test_backend()
        );
        assert!(
            popup_has(&v, "›"),
            "selected help leaf uses ›\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn skills_modal_puts_source_in_right_column() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::Project
                )]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(
            !popup_has(&v, "◆"),
            "skill leaves must not use ◆\n{}",
            v.test_backend()
        );
        let y = find_row(&v, "review").expect("skill");
        let row = buffer_row(&v, y);
        let name = row.find("review").expect("name");
        let source = row
            .find(".nanobuild/skills")
            .or_else(|| row.find("/repo/"))
            .expect(&format!("source on the right: {row:?}"));
        assert!(source > name, "source must be a right column\n{row:?}");
    }

    #[test]
    fn mcps_server_row_uses_chevron_until_tools_expand() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
                servers: vec![McpsOverlayRow {
                    name: "docs".into(),
                    status: McpServerStatus::Ready,
                    tool_count: 1,
                    last_error: None,
                    tools: vec!["echo".into()],
                }]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(
            popup_has(&v, "›"),
            "collapsed tools use ›\n{}",
            v.test_backend()
        );
        assert!(popup_has(&v, "ready"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_enter()).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "echo"), "{}", v.test_backend());
        let y = find_row(&v, "docs").expect("server");
        let row = buffer_row(&v, y);
        assert!(
            row.contains('⌄'),
            "expanded tools use ⌄ on the server row\n{row:?}"
        );
        let echo_y = find_row(&v, "echo").expect("tool");
        let docs_y = find_row(&v, "docs").expect("server");
        let echo_x = popup_col_of(&v, echo_y, "echo");
        let docs_x = popup_col_of(&v, docs_y, "docs");
        assert_eq!(
            echo_x,
            docs_x + 2,
            "tools indent two cols under the title\n{}\n{}",
            buffer_row(&v, docs_y),
            buffer_row(&v, echo_y)
        );
        let echo_row = buffer_row(&v, echo_y);
        assert!(
            !echo_row.contains('›') && !echo_row.contains('⌄') && !echo_row.contains('◆'),
            "{echo_row:?}"
        );
    }

    #[test]
    fn resume_picker_refresh_keeps_query() {
        let mut v = TuiView::headless_for_test(80, 24);
        let entries = resume_entries();
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.handle_crossterm(key('a')).is_none());
        assert!(v.handle_crossterm(key(' ')).is_none());
        assert_eq!(v.overlays.modal_list.query, "a ");
        v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume {
            entries: (entries[..2]).to_vec(),
        }));
        assert!(v.overlays.resume.is_some());
        assert_eq!(
            v.overlays.modal_list.query, "a ",
            "Some → Some must keep the typed query"
        );
    }

    #[test]
    fn resume_arrow_right_expands_codex_details_and_left_collapses() {
        let mut entry = picker_entry(
            "/tmp/01a03252-4641-7d62-bcf4-efa2700ba4b3.jsonl",
            "weekly report",
            "2h ago",
        );
        entry.id = Some("01a03252-4641-7d62-bcf4-efa2700ba4b3".into());
        entry.created_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_746_192_668));
        entry.modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_746_193_699);
        entry.git_branch = Some("main".into());
        let mut v = TuiView::headless_for_test(140, 32);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([entry]).to_vec(),
        }));
        let _ = v.draw();
        assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "←/→ expand") || buffer_has(&v, "expand"),
            "{}",
            v.test_backend()
        );
        assert!(!buffer_has(&v, "←/→ fold"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Created:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Updated:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Directory:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Branch:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "weekly report (01a03252-4641-7d62-bcf4-efa2700ba4b3)"),
            "{}",
            v.test_backend()
        );
        assert!(popup_has(&v, "⌄"), "{}", v.test_backend());
        let session_y = find_row(&v, "Session:").expect("details");
        let title_y = find_row(&v, "weekly report").expect("title");
        assert!(session_y > title_y);
        // 详情无 SELECT_BG：Session 行 bg 不是 SELECT_BG
        let buf = v.test_backend().buffer();
        let x = popup_col_of(&v, session_y, "Session:");
        assert_ne!(buf[(x, session_y)].bg, rgb(SELECT_BG));
        assert!(v.handle_crossterm(key_code(KeyCode::Left)).is_none());
        let _ = v.draw();
        assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(_))
        ));
    }

    #[test]
    fn resume_click_maps_through_expanded_detail_height() {
        let first = picker_entry("/tmp/first.jsonl", "First conversation", "1h ago");
        let second = picker_entry("/tmp/second.jsonl", "Second conversation", "2h ago");
        let mut v = TuiView::headless_for_test(100, 36);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([first, second]).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        let first_y = find_row(&v, "First conversation").expect("first");
        let y = find_row(&v, "Second conversation").expect("second title below details");
        assert!(
            y > first_y + 1,
            "details must occupy rows between titles\n{}",
            v.test_backend()
        );
        let x = popup_col_of(&v, y, "Second conversation");
        assert!(v.handle_crossterm(mouse_down(x, y)).is_none());
        assert_eq!(v.overlays.modal_list.selected, 1);
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "Session:"),
            "details follow the selected row\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_detail_hits_use_leaf_index_without_group_id() {
        let entry = picker_entry("/tmp/only.jsonl", "Only conversation", "1h ago");
        let mut v = TuiView::headless_for_test(100, 32);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([entry]).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        let y = find_row(&v, "Session:").expect("detail");
        let hit = v
            .modal_row_hits
            .iter()
            .find(|(_, rect, _)| rect.y == y)
            .expect("detail hit");
        assert_eq!(hit.0, 0, "{:?}", v.modal_row_hits);
        assert!(
            hit.2.is_none(),
            "detail click must not toggle_fold: {hit:?}"
        );
    }

    #[test]
    fn resume_filter_does_not_clear_expanded() {
        let entry = picker_entry("/tmp/alpha.jsonl", "alpha session", "1h ago");
        let mut v = TuiView::headless_for_test(100, 32);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([entry]).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key('/')).is_none());
        for ch in "zzz".chars() {
            assert!(v.handle_crossterm(key(ch)).is_none());
        }
        let _ = v.draw();
        assert!(buffer_has(&v, "No matches"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        let _ = v.draw();
        assert!(v.overlays.resume.is_some());
        assert!(
            buffer_has(&v, "Session:"),
            "clearing the filter must keep expanded\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_refresh_keeps_expanded_if_path_remains() {
        let a = picker_entry("/tmp/a.jsonl", "keep me", "1h ago");
        let b = picker_entry("/tmp/b.jsonl", "other", "2h ago");
        let mut v = TuiView::headless_for_test(100, 32);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([a.clone(), b.clone()]).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Session:"), "{}", v.test_backend());
        v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume {
            entries: ([a.clone(), b.clone()]).to_vec(),
        }));
        let _ = v.draw();
        assert!(
            buffer_has(&v, "Session:"),
            "Some→Some must keep expanded\n{}",
            v.test_backend()
        );
        v.overlay(OverlayCommand::Refresh(OverlayRefresh::Resume {
            entries: ([b]).to_vec(),
        }));
        let _ = v.draw();
        assert!(
            !buffer_has(&v, "Session:"),
            "dropping the expanded path clears it\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_expanded_missing_preview_keeps_conversation_header() {
        let entry = picker_entry("/tmp/missing-preview.jsonl", "empty-ish", "just now");
        let mut v = TuiView::headless_for_test(80, 28);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([entry]).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "No transcript preview available")
                || buffer_has(&v, "Could not load transcript preview"),
            "{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_expand_shows_last_six_source_lines_not_whole_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.jsonl");
        let mut body = String::new();
        for i in 1..=20 {
            body.push_str(&format!("prompt-line-{i:02}\n"));
        }
        let mut out = b"{\"schema_version\":2}\n".to_vec();
        out.extend(serde_json::to_vec(&protocol::ConversationItem::system("sys")).unwrap());
        out.push(b'\n');
        out.extend(serde_json::to_vec(&protocol::ConversationItem::user(body)).unwrap());
        out.push(b'\n');
        std::fs::write(&path, out).unwrap();

        let long = picker_entry(path.to_str().unwrap(), "long prompt session", "1h ago");
        let neighbor = picker_entry("/tmp/neighbor.jsonl", "Neighbor session", "2h ago");
        let mut v = TuiView::headless_for_test(80, 28);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([long, neighbor]).to_vec(),
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Conversation:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "prompt-line-20"), "{}", v.test_backend());
        assert!(buffer_has(&v, "prompt-line-15"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "prompt-line-01"),
            "must not dump the whole user prompt\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "prompt-line-14"),
            "seventh oldest source line must be dropped\n{}",
            v.test_backend()
        );
        assert!(
            buffer_has(&v, "Neighbor session"),
            "six source lines must leave the next session visible\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn resume_key_e_types_query_and_does_not_expand() {
        let entry = picker_entry("/tmp/alpha.jsonl", "alpha session", "1h ago");
        let mut v = TuiView::headless_for_test(100, 32);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([entry]).to_vec(),
        }));
        assert!(v.handle_crossterm(key('e')).is_none());
        assert!(
            v.overlays.modal_list.query.is_empty(),
            "list-focused letters must not start search"
        );
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.handle_crossterm(key('e')).is_none());
        assert_eq!(v.overlays.modal_list.query, "e");
        let _ = v.draw();
        assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key('l')).is_none());
        assert!(v.handle_crossterm(key('h')).is_none());
        assert_eq!(v.overlays.modal_list.query, "elh");
        let _ = v.draw();
        assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
    }

    #[test]
    fn mcps_right_expands_tools_and_left_collapses_them() {
        let mut v = TuiView::headless_for_test(80, 36);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
                servers: vec![McpsOverlayRow {
                    name: "docs".into(),
                    status: McpServerStatus::Ready,
                    tool_count: 1,
                    last_error: None,
                    tools: vec!["echo".into()],
                }]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(
            !popup_has(&v, "echo"),
            "tools stay hidden until expand\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(
            popup_has(&v, "echo"),
            "right arrow must expand the focused server\n{}",
            v.test_backend()
        );
        v.handle_crossterm(key_code(KeyCode::Left));
        let _ = v.draw();
        assert!(!popup_has(&v, "echo"));
    }

    #[test]
    fn mcps_overlay_lists_servers_and_reconnects_selected() {
        let mut v = TuiView::headless_for_test(80, 36);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
                servers: vec![
                    McpsOverlayRow {
                        name: "docs".into(),
                        status: McpServerStatus::Ready,
                        tool_count: 2,
                        last_error: None,
                        tools: vec!["echo".into(), "search".into()],
                    },
                    McpsOverlayRow {
                        name: "broken".into(),
                        status: McpServerStatus::Failed,
                        tool_count: 0,
                        last_error: Some("boom".into()),
                        tools: vec![],
                    },
                ]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(v.card_layout.is_none(), "mcp must not use the 8-row card");
        assert!(buffer_has(&v, "MCP servers"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Ready"), "{}", v.test_backend());
        assert!(buffer_has(&v, "docs"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Needs attention"), "{}", v.test_backend());
        assert!(buffer_has(&v, "broken"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Enter)).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "echo"), "{}", v.test_backend());
        assert!(matches!(
            v.handle_crossterm(key('r')),
            Some(InputEvent::McpsReconnect { ref server }) if server == "docs"
        ));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        let _ = v.draw();
        assert!(!v.overlay_open(OverlayKind::Mcps));
    }

    #[test]
    fn mcps_overlay_esc_reports_closed() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] })),
            OverlayAck::Hosted
        );
        assert!(v.overlay_open(OverlayKind::Mcps));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(!v.overlay_open(OverlayKind::Mcps));
    }

    #[test]
    fn ctrl_c_closes_mcps_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] })),
            OverlayAck::Hosted
        );
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC { .. })
        ));
        assert!(!v.overlay_open(OverlayKind::Mcps));
    }

    #[test]
    fn mcps_tool_rows_are_not_modal_row_hits() {
        let mut v = TuiView::headless_for_test(80, 36);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
                servers: vec![McpsOverlayRow {
                    name: "docs".into(),
                    status: McpServerStatus::Ready,
                    tool_count: 2,
                    last_error: None,
                    tools: vec!["echo".into(), "search".into()],
                }]
            })),
            OverlayAck::Hosted
        );
        assert!(v.handle_crossterm(key_enter()).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "echo"), "{}", v.test_backend());
        assert_eq!(
            v.modal_row_hits.len(),
            2,
            "tool lines must not be modal_row_hits\n{:?}",
            v.modal_row_hits
        );
    }

    #[test]
    fn mcps_overlay_expanded_tools_keep_selection_visible() {
        let mut v = TuiView::headless_for_test(80, 24);
        let tools: Vec<String> = (0..8).map(|i| format!("tool-{i}")).collect();
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
                servers: vec![
                    McpsOverlayRow {
                        name: "alpha-mcp".into(),
                        status: McpServerStatus::Ready,
                        tool_count: tools.len(),
                        last_error: None,
                        tools,
                    },
                    McpsOverlayRow {
                        name: "omega-mcp".into(),
                        status: McpServerStatus::Ready,
                        tool_count: 1,
                        last_error: None,
                        tools: vec!["omega-tool".into()],
                    },
                ]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(buffer_has(&v, "alpha-mcp"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        let _ = v.draw();
        assert!(
            buffer_has(&v, "omega-mcp"),
            "second server must stay in the visual window after expanding tools\n{}",
            v.test_backend()
        );
        let y = find_row(&v, "omega-mcp").expect("omega-mcp row");
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        assert!(
            y >= popup.y && y < popup.bottom(),
            "omega-mcp y={y} outside popup {popup:?}\n{}",
            v.test_backend()
        );
        assert!(
            v.modal_row_hits
                .iter()
                .any(|(idx, _, _)| *idx == v.overlays.modal_list.selected),
            "selected leaf must be painted\n{:?}",
            v.modal_row_hits
        );
    }

    fn overlay_skill(enabled: bool, user_invocable: bool) -> SkillInfo {
        SkillInfo {
            name: "review".into(),
            description: "Review the diff.".into(),
            path: PathBuf::from("/repo/.nanobuild/skills/review/SKILL.md"),
            base_directory: PathBuf::from("/repo/.nanobuild/skills/review"),
            source: "/repo/.nanobuild/skills".into(),
            hash: "h".into(),
            enabled,
            user_invocable,
            disable_model_invocation: false,
            argument_hint: None,
        }
    }

    fn overlay_item(skill: SkillInfo, group: SkillModalGroup) -> SkillsOverlayItem {
        SkillsOverlayItem::Skill { skill, group }
    }

    #[test]
    fn skills_expanded_description_scrolls_to_the_tail() {
        let mut skill = overlay_skill(true, true);
        skill.description = format!("{} unique-skill-tail.", "detail ".repeat(80));
        let mut v = TuiView::headless_for_test(36, 14);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(skill, SkillModalGroup::Project)]
            })),
            OverlayAck::Hosted
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        v.draw().unwrap();
        assert!(
            !popup_has(&v, "unique-skill-tail"),
            "the tail starts below the viewport\n{}",
            v.test_backend()
        );
        for _ in 0..40 {
            v.handle_wheel(1);
            v.draw().unwrap();
        }
        assert!(
            popup_has(&v, "unique-skill-tail"),
            "wheel must reach the rest of the description\n{}",
            v.test_backend()
        );
        assert!(v.overlays.modal_list.detail_scroll > 0);
        for _ in 0..40 {
            v.handle_crossterm(key_code(KeyCode::PageUp));
            v.draw().unwrap();
        }
        assert_eq!(v.overlays.modal_list.detail_scroll, 0);
        assert!(popup_has(&v, "review"));
    }

    #[test]
    fn skills_right_expands_the_description() {
        let mut skill = overlay_skill(true, true);
        skill.description = format!(
            "Review the diff. {} unique-skill-tail.",
            "detail ".repeat(12)
        );
        let mut v = TuiView::headless_for_test(80, 30);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(skill, SkillModalGroup::Project)]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(
            !popup_has(&v, "unique-skill-tail"),
            "collapsed skill keeps the description tail hidden\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key_code(KeyCode::Right)).is_none());
        let _ = v.draw();
        assert!(
            popup_has(&v, "unique-skill-tail"),
            "right arrow must expand the focused skill\n{}",
            v.test_backend()
        );
        v.handle_crossterm(key_code(KeyCode::Left));
        let _ = v.draw();
        assert!(!popup_has(&v, "unique-skill-tail"));
    }

    #[test]
    fn skills_modal_hides_eligibility_and_marks_disabled() {
        let mut enabled = overlay_skill(true, true);
        enabled.name = "codebase-memory".into();
        let mut disabled = overlay_skill(true, true);
        disabled.name = "catchup".into();
        disabled.enabled = false;
        let mut v = TuiView::headless_for_test(80, 26);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![
                    overlay_item(enabled, SkillModalGroup::User),
                    overlay_item(disabled, SkillModalGroup::User),
                ]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(buffer_has(&v, "codebase-memory"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "user/model"), "{}", v.test_backend());
        assert!(!buffer_has(&v, "enabled"), "{}", v.test_backend());
        assert!(buffer_has(&v, "[disabled]"), "{}", v.test_backend());
        assert!(buffer_has(&v, "catchup"), "{}", v.test_backend());
    }

    #[test]
    fn skills_modal_groups_search_and_space_not_in_query() {
        let mut v = TuiView::headless_for_test(80, 26);
        let mut user = overlay_skill(true, true);
        user.name = "presentations".into();
        user.source = "/Users/me/.agents/skills".into();
        user.description = "slides".into();
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![
                    overlay_item(overlay_skill(true, true), SkillModalGroup::Project),
                    overlay_item(user, SkillModalGroup::User),
                ]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(v.card_layout.is_none());
        assert!(buffer_has(&v, "Project"), "{}", v.test_backend());
        assert!(buffer_has(&v, "User"), "{}", v.test_backend());
        assert!(buffer_has(&v, "/ to search"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.handle_crossterm(key('z')).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "search: z"), "{}", v.test_backend());
        assert!(buffer_has(&v, "No matches"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.overlay_open(OverlayKind::Skills));
        assert!(v.handle_crossterm(key(' ')).is_some());
        assert!(v.overlays.skills.as_ref().is_some());
        assert!(v.overlays.modal_list.query.is_empty());
    }

    #[test]
    fn skills_space_types_into_focused_search_instead_of_toggling() {
        let mut v = TuiView::headless_for_test(80, 26);
        let mut skill = overlay_skill(true, true);
        skill.name = "codebase-memory".into();
        skill.description = "graph".into();
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(skill, SkillModalGroup::User)]
            })),
            OverlayAck::Hosted
        );
        assert!(v.handle_crossterm(key('/')).is_none());
        for ch in "code".chars() {
            assert!(v.handle_crossterm(key(ch)).is_none());
        }
        assert_eq!(v.overlays.modal_list.query, "code");
        assert!(v.overlays.modal_list.search_active);
        let _ = v.draw();
        let skill_y = find_row(&v, "codebase-memory").expect("skill row");
        let buf = v.test_backend().buffer();
        assert!(
            (0..buf.area().width).all(|x| buf[(x, skill_y)].bg != rgb(SELECT_BG)),
            "focused search must not keep the list selected\n{}",
            v.test_backend()
        );
        assert!(
            v.handle_crossterm(key(' ')).is_none(),
            "space in the search box must not toggle the skill"
        );
        assert_eq!(v.overlays.modal_list.query, "code ");
        assert!(v.handle_crossterm(key_code(KeyCode::Backspace)).is_none());
        assert_eq!(v.overlays.modal_list.query, "code");
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(!v.overlays.modal_list.search_active);
        assert!(matches!(
            v.handle_crossterm(key(' ')),
            Some(InputEvent::SkillsToggle { ref name }) if name == "codebase-memory"
        ));
        assert_eq!(v.overlays.modal_list.query, "code");
    }

    #[test]
    fn skills_up_from_first_row_focuses_search_and_down_returns_to_list() {
        let mut v = TuiView::headless_for_test(80, 26);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::User
                )]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        assert!(!v.overlays.modal_list.search_active);
        while !v.overlays.modal_list.search_active {
            let prev = v.overlays.modal_list.selected;
            assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
            if v.overlays.modal_list.search_active {
                break;
            }
            assert!(
                v.overlays.modal_list.selected < prev,
                "up must move toward the first row or focus search"
            );
        }
        let _ = v.draw();
        assert!(buffer_has(&v, "search:"), "{}", v.test_backend());
        let skill_y = find_row(&v, "review").expect("skill");
        let buf = v.test_backend().buffer();
        assert!(
            (0..buf.area().width).all(|x| buf[(x, skill_y)].bg != rgb(SELECT_BG)),
            "search focus hides list selection\n{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key(' ')).is_none());
        assert_eq!(v.overlays.modal_list.query, " ");
        assert!(v.handle_crossterm(key_code(KeyCode::Backspace)).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(!v.overlays.modal_list.search_active);
        assert!(matches!(
            v.handle_crossterm(key(' ')),
            Some(InputEvent::SkillsToggle { ref name }) if name == "review"
        ));
    }

    #[test]
    fn skills_click_search_bar_focuses_search() {
        let mut v = TuiView::headless_for_test(80, 26);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::User
                )]
            })),
            OverlayAck::Hosted
        );
        let _ = v.draw();
        let search = v.overlays.modal_chrome.search_bar_rect.expect("search hit");
        assert!(v
            .handle_crossterm(mouse_down(search.x.saturating_add(2), search.y))
            .is_none());
        assert!(v.overlays.modal_list.search_active);
        let _ = v.draw();
        assert!(buffer_has(&v, "search:"), "{}", v.test_backend());
        assert!(v.handle_crossterm(key(' ')).is_none());
        assert_eq!(v.overlays.modal_list.query, " ");
    }

    #[test]
    fn resume_help_mcps_up_and_click_focus_search() {
        let mut resume = TuiView::headless_for_test(80, 24);
        resume.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        let _ = resume.draw();
        assert!(resume.handle_crossterm(key_code(KeyCode::Up)).is_none());
        assert!(resume.overlays.modal_list.search_active);
        let search = resume
            .overlays
            .modal_chrome
            .search_bar_rect
            .expect("resume search");
        resume.overlays.modal_list.search_active = false;
        let _ = resume.draw();
        assert!(resume
            .handle_crossterm(mouse_down(search.x.saturating_add(2), search.y))
            .is_none());
        assert!(resume.overlays.modal_list.search_active);
        assert!(resume.handle_crossterm(key_code(KeyCode::Down)).is_none());
        assert!(!resume.overlays.modal_list.search_active);

        let mut help = TuiView::headless_for_test(80, 26);
        assert_eq!(
            help.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        let _ = help.draw();
        while !help.overlays.modal_list.search_active {
            let prev = help.overlays.modal_list.selected;
            assert!(help.handle_crossterm(key_code(KeyCode::Up)).is_none());
            if help.overlays.modal_list.search_active {
                break;
            }
            assert!(help.overlays.modal_list.selected < prev);
        }
        let search = help
            .overlays
            .modal_chrome
            .search_bar_rect
            .expect("help search");
        help.overlays.modal_list.search_active = false;
        let _ = help.draw();
        assert!(help
            .handle_crossterm(mouse_down(search.x.saturating_add(2), search.y))
            .is_none());
        assert!(help.overlays.modal_list.search_active);

        let mut mcps = TuiView::headless_for_test(80, 36);
        assert_eq!(
            mcps.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
                servers: vec![McpsOverlayRow {
                    name: "docs".into(),
                    status: McpServerStatus::Ready,
                    tool_count: 0,
                    last_error: None,
                    tools: vec![],
                }]
            })),
            OverlayAck::Hosted
        );
        let _ = mcps.draw();
        while !mcps.overlays.modal_list.search_active {
            let prev = mcps.overlays.modal_list.selected;
            assert!(mcps.handle_crossterm(key_code(KeyCode::Up)).is_none());
            if mcps.overlays.modal_list.search_active {
                break;
            }
            assert!(mcps.overlays.modal_list.selected < prev);
        }
        assert!(mcps.handle_crossterm(key(' ')).is_none());
        assert_eq!(mcps.overlays.modal_list.query, " ");
        let search = mcps
            .overlays
            .modal_chrome
            .search_bar_rect
            .expect("mcps search");
        mcps.overlays.modal_list.search_active = false;
        let _ = mcps.draw();
        assert!(mcps
            .handle_crossterm(mouse_down(search.x.saturating_add(2), search.y))
            .is_none());
        assert!(mcps.overlays.modal_list.search_active);
    }

    #[test]
    fn skills_modal_slash_activates_search_without_literal_slash() {
        let mut v = TuiView::headless_for_test(80, 24);
        let mut skill = overlay_skill(true, true);
        skill.name = "code-review".into();
        skill.description = "Review the current code.".into();
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(skill, SkillModalGroup::Project)]
            })),
            OverlayAck::Hosted
        );
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(
            v.overlays.modal_list.query.is_empty(),
            "`/` advertised by the search hint must not enter the query"
        );
        let _ = v.draw();
        assert!(
            buffer_has(&v, "search:"),
            "slash must switch the hint into the search field\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "/ to search"),
            "focused search must not keep the placeholder\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "/ to search"),
            "focused search must not keep the placeholder\n{}",
            v.test_backend()
        );
        let y = find_row(&v, "search:").expect("search row");
        let popup = v.overlays.modal_chrome.popup_area.expect("popup");
        let buf = v.test_backend().buffer();
        assert!(
            (popup.x..popup.right()).any(|x| buf[(x, y)].modifier.contains(Modifier::REVERSED)),
            "slash must put the cursor in the search bar\n{}",
            v.test_backend()
        );
        for ch in "code".chars() {
            assert!(v.handle_crossterm(key(ch)).is_none());
        }
        assert_eq!(v.overlays.modal_list.query, "code");
        let _ = v.draw();
        assert!(buffer_has(&v, "search: code"), "{}", v.test_backend());
        assert!(buffer_has(&v, "code-review"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "No matches"),
            "substring `code` must hit code-review\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn skills_modal_esc_after_slash_unfocuses_search_without_closing() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::Project
                )]
            })),
            OverlayAck::Hosted
        );
        assert!(v.handle_crossterm(key('/')).is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.overlay_open(OverlayKind::Skills));
        let _ = v.draw();
        assert!(
            buffer_has(&v, "/ to search"),
            "esc after slash should restore the placeholder\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn skills_overlay_enter_invokes_and_space_toggles() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![SkillsOverlayItem::Skill {
                    skill: overlay_skill(true, true),
                    group: SkillModalGroup::Project,
                }]
            })),
            OverlayAck::Hosted
        );
        assert!(matches!(
            v.handle_crossterm(key(' ')),
            Some(InputEvent::SkillsToggle { ref name }) if name == "review"
        ));
        assert!(v.overlay_open(OverlayKind::Skills));
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(ref s)) if s == "/skills review"
        ));
        assert!(
            v.overlay_open(OverlayKind::Skills),
            "Enter must leave the overlay open so session_ui can preview first"
        );
    }

    #[test]
    fn skills_overlay_enter_on_disabled_skill_keeps_overlay_open() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![SkillsOverlayItem::Skill {
                    skill: overlay_skill(false, true),
                    group: SkillModalGroup::Project,
                }]
            })),
            OverlayAck::Hosted
        );
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(ref s)) if s == "/skills review"
        ));
        assert!(
            v.overlay_open(OverlayKind::Skills),
            "disabled skill Enter still emits Line and must not close the overlay"
        );
    }

    #[test]
    fn skills_overlay_enter_on_diagnostic_and_empty_is_noop() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![SkillsOverlayItem::Diagnostic(SkillDiagnostic {
                    path: PathBuf::from("/repo/.nanobuild/skills/bad/SKILL.md"),
                    kind: skills::SkillDiagnosticKind::InvalidName,
                    message: "invalid skill name".into(),
                })]
            })),
            OverlayAck::Hosted
        );
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(v.overlay_open(OverlayKind::Skills));

        assert_eq!(
            v.overlay(OverlayCommand::Refresh(OverlayRefresh::Skills {
                items: vec![]
            })),
            OverlayAck::Hosted
        );
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(v.overlay_open(OverlayKind::Skills));
    }

    #[test]
    fn skills_overlay_esc_reports_closed() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills { items: vec![] })),
            OverlayAck::Hosted
        );
        assert!(v.overlay_open(OverlayKind::Skills));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(!v.overlay_open(OverlayKind::Skills));
    }

    #[test]
    fn ctrl_c_closes_skills_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills { items: vec![] })),
            OverlayAck::Hosted
        );
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC { .. })
        ));
        assert!(!v.overlay_open(OverlayKind::Skills));
    }

    #[test]
    fn mcps_overlay_swallows_space_and_paste() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] }));
        let _ = v.draw();
        assert!(
            buffer_has(&v, "No MCP servers configured"),
            "{}",
            v.test_backend()
        );
        assert!(
            buffer_has(&v, "Add [mcp_servers.<name>] in ~/.nanobuild/config.toml"),
            "{}",
            v.test_backend()
        );
        assert!(v.handle_crossterm(key(' ')).is_none());
        assert!(v.handle_crossterm(Event::Paste("docs".into())).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "search: docs") || v.overlays.modal_list.query == "docs");
    }

    #[test]
    fn event_is_consumed_by_highest_priority_layer() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let _ = v.draw();
        assert!(v.follow);

        v.set_permission_ask(Some(("bash", "echo")));
        let _ = v.draw();
        let header_y = find_row(&v, "Run").expect("permission or tool label");
        v.handle_crossterm(mouse_down(2, header_y));
        assert_eq!(
            v.focus,
            Focus::Input,
            "permission clicks must not fold transcript"
        );
        assert!(v.handle_crossterm(key('h')).is_none());
        assert!(v.input_is_empty());
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert!(v.follow);
        v.permission_resolved(true);
        v.clear_input();

        v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
            target: 1,
            preview: "latest turn".into(),
        }));
        let scroll = v.scroll;
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert!(v.follow);
        assert_eq!(v.scroll, scroll);
        assert!(v.handle_crossterm(key('a')).is_none());
        v.overlay(OverlayCommand::Close(OverlayKind::Rewind));

        v.handle_crossterm(key('/'));
        let _ = v.draw();
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert!(v.follow);
        v.input.dismiss_slash();
        v.clear_input();

        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert!(!v.follow);
    }

    #[test]
    fn rewind_confirm_card_uses_preview_and_yes_no_rows() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
            target: 2,
            preview: "latest turn".into(),
        }));
        let _ = v.draw();
        assert!(buffer_has(&v, "Rewind conversation to"));
        assert!(buffer_has(&v, "latest turn"));
        assert!(buffer_has(&v, "(●) Yes"));
        assert!(buffer_has(&v, "(○) No"));
        assert!(!buffer_has(&v, "1. Yes"));
        assert!(!buffer_has(&v, "2. No"));
        assert!(!buffer_has(&v, "confirm rewind?"));
        assert!(!buffer_has(&v, "rewind will discard"));
        assert!(matches!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::RewindConfirm { target: 2 })
        ));
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
            target: 2,
            preview: "latest turn".into(),
        }));
        assert!(v.handle_crossterm(key('a')).is_none());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::RewindConfirm { target: 2 })
        ));
        assert!(v.overlays.rewind.is_none());
    }

    #[test]
    fn cue_hidden_while_card_open_but_state_kept() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.apply_event(&SessionEvent::TextDelta {
            text: "fresh".into(),
        });
        let _ = v.draw();
        assert!(v.new_output);
        assert!(buffer_has(&v, NEW_MESSAGES_CUE));

        v.set_permission_ask(Some(("bash", "echo")));
        let _ = v.draw();
        assert!(v.new_output, "card must keep cue state");
        assert!(
            !buffer_has(&v, NEW_MESSAGES_CUE) && !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
            "cue row is hidden while a card is open\n{}",
            v.test_backend()
        );

        v.permission_resolved(true);
        let _ = v.draw();
        assert!(v.new_output);
        assert!(
            buffer_has(&v, NEW_MESSAGES_CUE),
            "cue returns after the card closes\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn off_bottom_permission_audit_sets_cue_without_prior_output() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::PageUp));
        assert!(!v.follow);
        assert!(!v.new_output);

        v.set_permission_ask(Some(("bash", "cargo test")));
        assert!(
            v.new_output,
            "opening a permission audit entry must record unseen output"
        );

        v.new_output = false;
        v.seen_revision = v.transcript.content_revision();
        v.permission_resolved(false);
        let _ = v.draw();
        assert!(
            v.new_output,
            "denying the permission audit entry must record its status change"
        );
        assert!(buffer_has(&v, NEW_MESSAGES_CUE));
    }

    #[test]
    fn layout_20x6_permission_slash_and_no_card() {
        let mut perm = TuiView::headless_for_test(20, 6);
        perm.set_permission_ask(Some(("bash", "cargo test --workspace")));
        let _ = perm.draw();
        assert!(
            buffer_has(&perm, "Resize"),
            "tiny permission resize guidance\n{}",
            perm.test_backend()
        );
        assert!(buffer_has(&perm, "Run"));
        assert!(
            buffer_has(&perm, "Allow") || buffer_has(&perm, "(●) 1."),
            "tiny permission actions\n{}",
            perm.test_backend()
        );
        assert!(buffer_has(&perm, "Session"));
        assert!(buffer_has(&perm, "Always"));
        assert!(buffer_has(&perm, "Cancel"));
        assert_eq!(
            perm.input_area.height,
            0,
            "permission tiny mode hides the input box\n{}",
            perm.test_backend()
        );
        assert!(!buffer_has(&perm, NEW_MESSAGES_CUE));
        assert!(!buffer_has(&perm, JUMP_TO_BOTTOM_CUE));

        let mut slash = TuiView::headless_for_test(20, 6);
        slash.handle_crossterm(key('/'));
        let _ = slash.draw();
        assert!(
            buffer_has(&slash, "/help") || buffer_has(&slash, "Commands"),
            "slash tiny keeps the selected command\n{}",
            slash.test_backend()
        );
        assert_eq!(
            slash.input_area.height,
            3,
            "slash tiny keeps input\n{}",
            slash.test_backend()
        );

        let mut none = TuiView::headless_for_test(20, 6);
        none.echo_user("hello-transcript");
        let _ = none.draw();
        assert!(
            buffer_has(&none, "hello-transcript"),
            "no-card 20x6 keeps a transcript row\n{}",
            none.test_backend()
        );
        assert_eq!(
            none.input_area.height,
            3,
            "no-card 20x6 keeps input\n{}",
            none.test_backend()
        );
    }

    #[test]
    fn layout_40x10_and_80x24_keep_required_rows() {
        let mut mid = TuiView::headless_for_test(40, 10);
        mid.set_permission_ask(Some(("bash", "cargo test")));
        mid.begin_turn();
        let _ = mid.draw();
        assert!(buffer_has(&mid, "Resize"));
        assert!(
            buffer_has(&mid, "Run") || buffer_has(&mid, "(●) 1. Allow") || buffer_has(&mid, "(●)")
        );
        assert!(
            mid.input_area.height >= 2,
            "40x10 permission keeps input\n{}",
            mid.test_backend()
        );

        let mut wide = TuiView::headless_for_test(80, 24);
        fill_users(&mut wide, 8);
        wide.begin_turn();
        wide.set_permission_ask(Some(("bash", "echo")));
        wide.toast("clipboard ping", Duration::from_secs(2), ToastKind::Info);
        let now = Instant::now();
        wide.handle_crossterm(key_code(KeyCode::PageUp));
        wide.apply_event(&SessionEvent::TextDelta {
            text: "stream".into(),
        });
        let _ = wide.draw_at(now);
        assert!(buffer_has(&wide, "Permission required"));
        assert!(buffer_has(&wide, "Always allow"));
        assert!(buffer_has(&wide, "Waiting for approval") || buffer_has(&wide, "Responding"));
        assert!(
            !buffer_has(&wide, NEW_MESSAGES_CUE) && !buffer_has(&wide, JUMP_TO_BOTTOM_CUE),
            "cue stays hidden while the card is open"
        );
        assert!(
            buffer_row(&wide, header_y(&wide)).contains('[')
                || !buffer_row(&wide, header_y(&wide)).contains("Permission"),
            "80x24 keeps the screen header above the card"
        );
    }

    #[test]
    fn permission_panel_background_stays_distinct_from_user_bar() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("user-bar-probe");
        v.set_permission_ask(Some(("bash", "echo")));
        let _ = v.draw();
        let buf = v.test_backend().buffer();
        let user_y = find_row(&v, "user-bar-probe").expect("user row");
        let user_x = content_x(&v).saturating_add(2);
        assert_eq!(
            buf[(user_x, user_y)].bg,
            rgb(USER_BG),
            "user bar uses the lifted fill\n{}",
            v.test_backend()
        );
        let card = v.card_layout.as_ref().expect("permission card");
        let panel = Color::Rgb(0x1B, 0x1F, 0x27);
        assert_eq!(
            buf[(card.header.x, card.header.y)].bg,
            panel,
            "permission panel keeps the original fill\n{}",
            v.test_backend()
        );
        assert_ne!(
            buf[(card.header.x, card.header.y)].bg,
            rgb(USER_BG),
            "lifting USER_BG must not brighten the permission card"
        );
    }

    fn cell_symbol(v: &TuiView, x: u16, y: u16) -> String {
        v.test_backend().buffer()[(x, y)].symbol().to_string()
    }

    fn box_right_x(v: &TuiView) -> u16 {
        v.test_backend().buffer().area().width.saturating_sub(1)
    }

    fn assert_no_dashed_box(v: &TuiView) {
        let buf = v.test_backend().buffer();
        let right = box_right_x(v);
        for y in 0..buf.area().height {
            for x in [0, right] {
                assert_ne!(
                    buf[(x, y)].symbol(),
                    "┆",
                    "selection box must stay solid, dashed at ({x},{y})\n{}",
                    v.test_backend()
                );
            }
        }
    }

    #[test]
    fn wide_layout_leaves_gutter_and_rounded_input() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(Some("nanobuild-mvp"), Path::new("/tmp"));
        v.echo_user("hello-gutter");
        let _ = v.draw();

        assert_eq!(v.input_area.x, 2);
        assert_eq!(v.input_area.width, 76);
        assert_eq!(v.transcript_area.x, 2);
        assert_eq!(cell_symbol(&v, 0, 0), " ");
        assert_eq!(cell_symbol(&v, 1, 0), " ");
        assert!(buffer_row(&v, header_y(&v)).contains("nanobuild-mvp"));

        let user_y = find_row(&v, "hello-gutter").expect("user row");
        assert_eq!(cell_symbol(&v, 0, user_y), " ");
        assert_eq!(cell_symbol(&v, 1, user_y), " ");
        assert_eq!(cell_symbol(&v, 2, user_y), "›");
        assert_eq!(cell_symbol(&v, 4, user_y), "h");

        let input = v.input_area;
        assert_eq!(cell_symbol(&v, 0, input.y), " ");
        assert_eq!(cell_symbol(&v, 1, input.y), " ");
        assert_eq!(cell_symbol(&v, input.x, input.y), "╭");
        assert_eq!(cell_symbol(&v, input.right() - 1, input.y), "╮");
        assert_eq!(cell_symbol(&v, input.x, input.bottom() - 1), "╰");
        assert_eq!(cell_symbol(&v, input.right() - 1, input.bottom() - 1), "╯");
    }

    #[test]
    fn selected_user_draws_box_in_insets() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(Some("nanobuild-mvp"), Path::new("/tmp"));
        v.echo_user("hello-gutter");
        v.draw().expect("draw");
        let user_y = find_row(&v, "hello-gutter").expect("user");
        assert_eq!(cell_symbol(&v, 0, user_y), " ");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("selected");
        assert_eq!(v.focus, Focus::Scrollback);
        let user_y = find_row(&v, "hello-gutter").expect("user");
        let right = box_right_x(&v);
        assert_eq!(cell_symbol(&v, 0, user_y), "│");
        assert_eq!(cell_symbol(&v, right, user_y), "│");
        assert_eq!(cell_symbol(&v, 1, user_y), " ");
        assert_eq!(cell_symbol(&v, 2, user_y), "›");
        assert_eq!(cell_symbol(&v, 4, user_y), "h");
        let buf = v.test_backend().buffer();
        assert_eq!(buf[(0, user_y)].fg, rgb(FRAME));
        assert_eq!(buf[(right, user_y)].fg, rgb(FRAME));
        assert_eq!(buf[(2, user_y)].bg, rgb(USER_BG));
        assert_ne!(buf[(0, user_y)].bg, rgb(USER_BG));
        assert_ne!(buf[(right, user_y)].bg, rgb(USER_BG));
        assert!(
            user_y > 0,
            "first user must have a row above for Grok corners"
        );
        assert_eq!(cell_symbol(&v, 0, user_y - 1), "┌");
        assert_eq!(cell_symbol(&v, right, user_y - 1), "┐");
        assert!(
            buffer_row(&v, header_y(&v)).contains("nanobuild-mvp"),
            "header stays on its own row\n{}",
            v.test_backend()
        );
        assert_ne!(
            cell_symbol(&v, 0, header_y(&v)),
            "┌",
            "selection box must not wrap the branch/cwd header\n{}",
            v.test_backend()
        );
        assert!(
            user_y > header_y(&v) + 1,
            "one blank row between header and first query\n{}",
            v.test_backend()
        );
        let below = user_y + 1;
        assert_eq!(cell_symbol(&v, 0, below), "└");
        assert_eq!(cell_symbol(&v, right, below), "┘");
        assert_no_dashed_box(&v);
    }

    #[test]
    fn short_selected_user_does_not_box_header() {
        let mut v = TuiView::headless_for_test(20, 12);
        v.set_header(Some("nanobuild-mvp"), Path::new("/tmp"));
        v.echo_user("short-user");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("draw");
        let user_y = find_row(&v, "short-user").expect("user");
        let header = header_y(&v);
        assert!(
            user_y > header + 1,
            "short terminals still gap header from the first query\n{}",
            v.test_backend()
        );
        assert_ne!(cell_symbol(&v, 0, header), "┌");
        assert_eq!(cell_symbol(&v, 0, user_y - 1), "┌");
        assert_eq!(cell_symbol(&v, 0, user_y), "│");
        assert!(buffer_row(&v, header).contains("nanobuild-mvp"));
    }

    #[test]
    fn input_focus_hides_message_box() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("hello-gutter");
        v.handle_crossterm(key_code(KeyCode::Tab));
        let user = entry_id_of(&v, |e| matches!(e, TranscriptEntry::User { .. }));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Input);
        assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
        v.draw().expect("input focus");
        let user_y = find_row(&v, "hello-gutter").expect("user");
        let right = box_right_x(&v);
        assert_eq!(cell_symbol(&v, 0, user_y), " ");
        assert_eq!(cell_symbol(&v, right, user_y), " ");
        assert_eq!(cell_symbol(&v, 2, user_y), "›");
    }

    #[test]
    fn narrow_selected_user_box_sits_in_one_col_gutter() {
        let mut v = TuiView::headless_for_test(20, 16);
        v.echo_user("hello-gutter");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("draw");
        let user_y = find_row(&v, "hello-gutter").expect("user");
        assert_eq!(cell_symbol(&v, 0, user_y), "│");
        assert_eq!(cell_symbol(&v, 19, user_y), "│");
        assert_eq!(cell_symbol(&v, 1, user_y), "›");
        assert!(user_y > 0);
        assert_eq!(cell_symbol(&v, 0, user_y - 1), "┌");
        assert_eq!(cell_symbol(&v, 19, user_y - 1), "┐");
    }

    #[test]
    fn zero_pad_omits_message_box() {
        let mut v = TuiView::headless_for_test(7, 24);
        v.echo_user("hi");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("draw");
        assert!(
            v.transcript_area.height > 0,
            "7x24 must keep a transcript row\n{}",
            v.test_backend()
        );
        let user_y = find_row(&v, "hi").expect("user");
        let ch = cell_symbol(&v, 0, user_y);
        assert!(
            ch != "│" && ch != "┌" && ch != "┆" && ch != "[",
            "pad=0 must omit the box, got {ch:?}\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn wrapped_user_box_covers_every_visible_body_line() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user(&format!("unique-user-head {}", "word ".repeat(40)));
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("draw");
        let first = find_row(&v, "unique-user-head").expect("first");
        let right = box_right_x(&v);
        assert_eq!(cell_symbol(&v, 0, first), "│");
        assert_eq!(cell_symbol(&v, right, first), "│");
        assert!(first > 0);
        assert_eq!(cell_symbol(&v, 0, first - 1), "┌");
        assert_eq!(cell_symbol(&v, right, first - 1), "┐");
        let second = first + 1;
        assert!(
            buffer_row(&v, second).contains("word"),
            "expected wrap\n{}",
            v.test_backend()
        );
        assert_eq!(cell_symbol(&v, 0, second), "│");
        assert_eq!(cell_symbol(&v, right, second), "│");
        assert_no_dashed_box(&v);
    }

    #[test]
    fn selected_assistant_draws_box_with_gap_corners() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("prompt-one");
        v.apply_event(&SessionEvent::TextDelta {
            text: "unique-assistant-reply".into(),
        });
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("draw");
        let y = find_row(&v, "unique-assistant-reply").expect("assistant");
        let right = box_right_x(&v);
        assert_eq!(cell_symbol(&v, 0, y), "│");
        assert_eq!(cell_symbol(&v, right, y), "│");
        assert_eq!(cell_symbol(&v, 0, y - 1), "┌");
        assert_eq!(cell_symbol(&v, right, y - 1), "┐");
        let below = y + 1;
        if below < v.transcript_area.bottom() {
            assert_eq!(cell_symbol(&v, 0, below), "└");
            assert_eq!(cell_symbol(&v, right, below), "┘");
        }
        let buf = v.test_backend().buffer();
        assert!(
            (0..buf.area().width).all(|x| buf[(x, y)].bg != rgb(SELECT_BG)),
            "assistant must not use SELECT_BG\n{}",
            v.test_backend()
        );
        assert_no_dashed_box(&v);
    }

    #[test]
    fn selected_user_box_stays_solid_when_head_scrolled_off() {
        let mut v = TuiView::headless_for_test(80, 12);
        v.echo_user(&format!("unique-user-head {}", "word ".repeat(200)));
        v.handle_crossterm(key_code(KeyCode::Tab));
        // Tab 的 reveal 会把长 User 的首行拉回视口；再 End 才能测到顶裁切。
        v.handle_crossterm(key_code(KeyCode::End));
        v.draw().expect("draw");
        assert!(
            find_row(&v, "unique-user-head").is_none(),
            "head must be scrolled off under follow\n{}",
            v.test_backend()
        );
        let y = (v.transcript_area.y..v.transcript_area.bottom())
            .find(|&row| buffer_row(&v, row).contains("word"))
            .expect("visible wrap line");
        let right = box_right_x(&v);
        assert_eq!(cell_symbol(&v, 0, y), "│");
        assert_eq!(cell_symbol(&v, right, y), "│");
        assert_ne!(cell_symbol(&v, 0, y), "┌");
        assert_no_dashed_box(&v);
    }

    #[test]
    fn selected_last_user_flush_with_viewport_bottom_closes_box() {
        let mut v = TuiView::headless_for_test(80, 12);
        for i in 0..20 {
            v.echo_user(&format!("pad-user-{i}"));
        }
        v.echo_user("unique-last-user");
        v.draw().expect("layout");
        let last = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "unique-last-user"),
        );
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("selected");
        let page = v.transcript_area.height as usize;
        let (start, len) = v.scrollback.entry_span(last).expect("last user span");
        let last_body = start + len - 1;
        v.follow = false;
        v.scroll = last_body.saturating_add(1).saturating_sub(page);
        v.anchor = v.scrollback.anchor_at(v.scroll);
        v.draw().expect("flush");
        let y = find_row(&v, "unique-last-user").expect("last user visible");
        assert_eq!(
            y,
            v.transcript_area.bottom() - 1,
            "last body must sit on the last transcript row\n{}",
            v.test_backend()
        );
        let right = box_right_x(&v);
        assert_eq!(cell_symbol(&v, 0, y), "│");
        assert_eq!(cell_symbol(&v, right, y), "│");
        assert_eq!(cell_symbol(&v, 0, y + 1), "└");
        assert_eq!(cell_symbol(&v, right, y + 1), "┘");
        assert_no_dashed_box(&v);
    }

    #[test]
    fn selected_assistant_after_skill_draws_complete_solid_box() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("请加载 skill");
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "s1".into(),
            name: "load_skill".into(),
            summary: "Skill codebase-memory".into(),
            display: Some(skill_display("")),
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "s1".into(),
            name: "load_skill".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "Skill codebase-memory".into(),
            preview: String::new(),
            preview_truncated: false,
            display: Some(skill_display("")),
        });
        v.apply_event(&SessionEvent::TextDelta {
            text: "unique-asst-head\n- unique-bullet-one\n- unique-bullet-two".into(),
        });
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("draw");
        let y = find_row(&v, "unique-bullet-two").expect("last bullet");
        let first = find_row(&v, "unique-asst-head").expect("assistant head");
        let right = box_right_x(&v);
        assert_eq!(cell_symbol(&v, 0, first), "│");
        assert_eq!(cell_symbol(&v, 0, first - 1), "┌");
        assert_eq!(cell_symbol(&v, right, first - 1), "┐");
        assert_eq!(cell_symbol(&v, 0, y), "│");
        assert_eq!(cell_symbol(&v, 0, y + 1), "└");
        assert_eq!(cell_symbol(&v, right, y + 1), "┘");
        assert_no_dashed_box(&v);
        let skill_y = find_row(&v, "Skill").expect("skill tool");
        assert_eq!(cell_symbol(&v, 0, skill_y), " ");
    }

    #[test]
    fn tab_keeps_last_assistant_visible_when_cue_appears() {
        let mut v = TuiView::headless_for_test(80, 24);
        for i in 0..20 {
            v.echo_user(&format!("pad-user-{i}"));
        }
        v.apply_event(&SessionEvent::TextDelta {
            text: "unique-bottom-assistant".into(),
        });
        v.draw().expect("layout");
        let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("draw");
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
        let y = find_row(&v, "unique-bottom-assistant")
            .expect("Tab must keep the last assistant in view after the cue appears");
        let ch = cell_symbol(&v, 0, y);
        assert!(
            ch == "│" || ch == "┌" || ch == "└",
            "last assistant must be boxed, got {ch:?}\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
            "Tab onto the last visible block must not offer jump to bottom\n{}",
            v.test_backend()
        );
        assert_no_dashed_box(&v);
    }

    #[test]
    fn clicking_message_box_gutter_selects_the_message() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("unique-click-user");
        v.apply_event(&SessionEvent::TextDelta {
            text: "unique-click-assistant".into(),
        });
        v.draw().expect("draw");
        let user = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "unique-click-user"),
        );
        let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
        let user_y = find_row(&v, "unique-click-user").expect("user");
        let asst_y = find_row(&v, "unique-click-assistant").expect("assistant");
        let right = box_right_x(&v);

        v.handle_crossterm(mouse_down(0, user_y));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(user)));

        v.handle_crossterm(mouse_down(right, asst_y));
        assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));

        v.handle_crossterm(mouse_down(1, user_y));
        assert_eq!(v.selection, Some(InteractionTarget::Member(user)));

        v.handle_crossterm(mouse_down(0, user_y.saturating_sub(1)));
        assert_eq!(
            v.selection,
            Some(InteractionTarget::Member(user)),
            "clicking the top corner selects the user"
        );
        v.handle_crossterm(mouse_down(right, user_y + 1));
        assert_eq!(
            v.selection,
            Some(InteractionTarget::Member(user)),
            "clicking the bottom corner selects the user"
        );

        v.handle_crossterm(mouse_down(right, asst_y));
        assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
        v.handle_crossterm(mouse_down(0, user_y.saturating_sub(1)));
        assert_eq!(
            v.selection,
            Some(InteractionTarget::Member(user)),
            "clicking the first-user top corner selects it even from another message"
        );
    }

    #[test]
    fn clicking_narrow_gutter_selects_the_user() {
        let mut v = TuiView::headless_for_test(20, 16);
        v.echo_user("narrow-hit");
        v.draw().expect("draw");
        let user = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "narrow-hit"),
        );
        let y = find_row(&v, "narrow-hit").expect("user");
        v.handle_crossterm(mouse_down(0, y));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
        v.handle_crossterm(mouse_down(19, y));
        assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
    }

    #[test]
    fn clicking_tool_header_gutter_selects_the_tool() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("prompt-one");
        finish_view_tool(&mut v, "c1", "bash", "ls");
        v.draw().expect("draw");
        let tool = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Tool { .. }));
        let y = find_row(&v, "Run").expect("tool");
        v.handle_crossterm(mouse_down(0, y));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(tool)));
    }

    #[test]
    fn selected_tool_has_no_message_box() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("prompt-one");
        finish_view_tool(&mut v, "c1", "bash", "ls");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("draw");
        let tool_y = find_row(&v, "Run").expect("tool");
        let right = box_right_x(&v);
        assert_eq!(cell_symbol(&v, 0, tool_y), " ");
        assert_ne!(cell_symbol(&v, 0, tool_y), "│");
        assert_ne!(cell_symbol(&v, right, tool_y), "│");
        let buf = v.test_backend().buffer();
        assert!(
            (0..buf.area().width).any(|x| buf[(x, tool_y)].bg == rgb(SELECT_BG)),
            "tool header keeps SELECT_BG\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn skill_user_box_does_not_cover_skill_card() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_skill_user("p1", "demo-skill", "unique-skill-prompt");
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("draw");
        let body_y = find_row(&v, "unique-skill-prompt").expect("prompt");
        let header_y = find_row(&v, "demo-skill").expect("skill header");
        let right = box_right_x(&v);
        assert_ne!(header_y, body_y);
        assert!(
            body_y < header_y,
            "skill prompt is painted before the skill header\n{}",
            v.test_backend()
        );
        let buf = v.test_backend().buffer();
        assert!(
            (0..buf.area().width).any(|x| buf[(x, header_y)].bg == rgb(SELECT_BG)),
            "selected skill card uses SELECT_BG\n{}",
            v.test_backend()
        );
        assert_eq!(cell_symbol(&v, 0, header_y), " ");
        assert_ne!(cell_symbol(&v, 0, header_y), "│");
        assert_ne!(cell_symbol(&v, right, header_y), "│");

        v.handle_crossterm(key_code(KeyCode::Up));
        v.draw().expect("draw");
        assert_eq!(cell_symbol(&v, 0, body_y), "│");
        assert_eq!(cell_symbol(&v, right, body_y), "│");
        assert!(body_y > 0);
        assert_eq!(cell_symbol(&v, 0, body_y - 1), "┌");
        assert_eq!(cell_symbol(&v, right, body_y - 1), "┐");
        assert_ne!(cell_symbol(&v, 0, header_y), "│");
        assert_ne!(cell_symbol(&v, right, header_y), "│");
    }

    #[test]
    fn expanded_skill_title_stays_bright_when_user_is_selected() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_skill_user("p1", "demo-skill", "unique-skill-prompt");
        v.apply_event(&SessionEvent::SkillInvocationUpdated {
            prompt_id: "p1".into(),
            phase: None,
            outcome: Some(InvocationOutcome::Succeeded),
            display: Some(protocol::SkillInvocationDisplay {
                version: 1,
                name: "demo-skill".into(),
                source: "project".into(),
                base_directory: "/repo".into(),
                original_input: "unique-skill-prompt".into(),
                args_preview: String::new(),
                body_preview: "# Demo\nbody".into(),
                body_truncated: false,
            }),
            error: None,
        });
        let skill = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "load_skill"),
        );
        v.transcript.set_collapsed(skill, false);
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.handle_crossterm(key_code(KeyCode::Up));
        v.draw().expect("draw");
        let user = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "unique-skill-prompt"),
        );
        assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
        let title_y = find_row(&v, "demo-skill").expect("skill title");
        assert_eq!(fg_of_text(&v, title_y, "demo-skill"), rgb(TOOL_PATH));
        assert_eq!(fg_of_text(&v, title_y, "Skill"), rgb(FG));
    }

    #[test]
    fn narrow_layout_uses_one_column_gutter_and_rounded_input() {
        let mut v = TuiView::headless_for_test(20, 6);
        v.echo_user("hello-gutter");
        let _ = v.draw();
        assert_eq!(v.input_area.x, 1);
        assert_eq!(v.input_area.width, 18);
        assert_eq!(cell_symbol(&v, 0, 0), " ");
        assert_eq!(cell_symbol(&v, v.input_area.x, v.input_area.y), "╭");
    }

    #[test]
    fn timestamps_follow_inset_content_width_gate() {
        let mut narrow = TuiView::headless_for_test(40, 24);
        narrow.echo_user("clock-probe");
        let _ = narrow.draw();
        let row = find_row(&narrow, "clock-probe").expect("user row");
        let text = buffer_row(&narrow, row);
        assert!(
            !text.contains(" AM") && !text.contains(" PM"),
            "40-col terminal content is 36 cols, so clocks stay off: {text:?}"
        );

        let mut wide = TuiView::headless_for_test(44, 24);
        wide.echo_user("clock-probe");
        let _ = wide.draw();
        let row = find_row(&wide, "clock-probe").expect("user row");
        let text = buffer_row(&wide, row);
        assert!(
            text.contains(" AM") || text.contains(" PM"),
            "44-col terminal content is 40 cols, so clocks stay on: {text:?}"
        );
    }

    #[test]
    fn transcript_wraps_to_inset_content_width() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user(&"x".repeat(66));
        let _ = v.draw();
        let rows: Vec<u16> = (0..v.test_backend().buffer().area().height)
            .filter(|&y| buffer_row(&v, y).contains('x'))
            .collect();
        assert!(
            rows.len() >= 2,
            "66 columns must wrap once timestamps reserve 11 of 76 inset cols\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn input_home_end_do_not_scroll_transcript() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::PageUp));
        let scroll = v.scroll;
        v.handle_crossterm(Event::Paste("hello".into()));
        v.handle_crossterm(key_code(KeyCode::Home));
        assert_eq!(v.input.cursor(), 0);
        assert_eq!(v.scroll, scroll);
        assert!(!v.follow);
        v.handle_crossterm(key_code(KeyCode::End));
        assert_eq!(v.input.cursor(), 5);
        assert_eq!(v.scroll, scroll);
        assert_eq!(v.focus, Focus::Input);
    }

    #[test]
    fn keyboard_selection_exits_follow_even_if_target_visible() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        finish_view_tool(&mut v, "t1", "bash", "alpha-cmd");
        finish_view_tool(&mut v, "t2", "bash", "beta-cmd");
        let _ = v.draw();
        assert!(v.follow);
        let ids = v.transcript.interactive_ids();
        let alpha = InteractionTarget::Member(ids[ids.len() - 2]);
        let beta = InteractionTarget::Member(ids[ids.len() - 1]);
        let page = v.page.max(1) as usize;
        let follow_off = v.scrollback.follow_offset(page);
        let in_view = v.scrollback.interactive_in_view(follow_off, page);
        assert!(
            in_view.contains(&alpha) && in_view.contains(&beta),
            "both tool titles must already be visible at the follow viewport"
        );

        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(beta));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.selection, Some(alpha));
        let _ = v.draw();
        assert!(
            !v.follow,
            "selecting a still-visible target must leave follow"
        );
        assert!(
            buffer_has(&v, "alpha-cmd"),
            "selected title must stay on screen\n{}",
            v.test_backend()
        );
        let scroll_before = v.scroll;

        v.apply_event(&SessionEvent::TextDelta {
            text: "streamed-output\n".repeat(40),
        });
        let _ = v.draw();
        assert!(
            !v.follow,
            "streaming must not resume follow after selection"
        );
        assert_eq!(
            v.scroll, scroll_before,
            "streaming must not yank the viewport back to the bottom"
        );
        assert!(
            buffer_has(&v, "alpha-cmd"),
            "selected title must remain visible after streaming\n{}",
            v.test_backend()
        );
        assert!(
            v.scroll < v.scrollback.follow_offset(v.page.max(1) as usize),
            "viewport must stay pinned above the new bottom"
        );
    }

    #[test]
    fn expanding_group_on_short_transcript_leaves_follow() {
        let mut v = TuiView::headless_for_test(80, 24);
        finish_view_tool(&mut v, "r1", "read_file", "src/app.rs");
        finish_view_tool(&mut v, "r2", "read_file", "src/render.rs");
        let first = v.transcript.entries()[0].id();
        let _ = v.draw();
        assert!(
            v.scrollback.total_lines() <= v.page.max(1) as usize,
            "fixture must fit on one page"
        );
        assert!(v.follow);
        assert!(!v.activity_state.expanded(first));

        let y = find_row(&v, "Read 2 files").expect("group header");
        assert!(v.handle_crossterm(mouse_down(2, y)).is_none());
        assert!(v.handle_crossterm(mouse_up(2, y)).is_none());
        assert!(
            !v.activity_state.expanded(first),
            "first click on an unselected group header only selects"
        );
        assert!(v.handle_crossterm(mouse_down(2, y)).is_none());
        assert!(v.handle_crossterm(mouse_up(2, y)).is_none());
        assert!(v.activity_state.expanded(first));
        assert!(
            !v.follow,
            "explicit expand must leave follow even when content fits on one page"
        );

        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::GroupHeader(first));
        v.follow = true;
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!v.activity_state.expanded(first));
        assert!(
            !v.follow,
            "explicit collapse must leave follow even when content fits on one page"
        );

        v.follow = true;
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(v.activity_state.expanded(first));
        assert!(!v.follow);

        let scroll_before = v.scroll;
        v.apply_event(&SessionEvent::TextDelta {
            text: "streamed-output\n".repeat(40),
        });
        let _ = v.draw();
        assert!(
            !v.follow,
            "streaming must not resume follow after explicit expand"
        );
        assert_eq!(
            v.scroll, scroll_before,
            "streaming must not yank the viewport to the bottom"
        );
        assert!(
            buffer_has(&v, "Read 2 files") || buffer_has(&v, "app.rs"),
            "expanded group must stay in view\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn collapsing_read_after_title_scrolls_offscreen_does_not_overflow() {
        let mut v = TuiView::headless_for_test(80, 12);
        let body = (1..=40)
            .map(|n| format!("body-line-{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        start_view_read(&mut v, "r1", "src/long.rs", &body);
        finish_view_read(&mut v, "r1", "src/long.rs", &body);
        let id = tool_id(&v, "r1");
        let _ = v.draw();

        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(id));
        v.handle_scrollback_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(
            v.transcript.entry(id),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ));

        v.sync_scrollback();
        let (start, _) = v
            .scrollback
            .target_span(InteractionTarget::Member(id))
            .expect("member span");
        let page = v.page.max(1) as usize;
        assert!(
            v.scrollback.total_lines() > page,
            "fixture must be taller than the viewport"
        );
        v.follow = false;
        v.scroll = start.saturating_add(page);
        v.anchor = v.scrollback.anchor_at(v.scroll);
        assert!(
            start < v.scroll,
            "title must sit above the visible window before collapse"
        );

        v.handle_scrollback_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert!(matches!(
            v.transcript.entry(id),
            Some(TranscriptEntry::Tool {
                collapsed: true,
                ..
            })
        ));
    }

    #[test]
    fn tab_into_already_selected_last_item_leaves_follow() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        finish_view_tool(&mut v, "t1", "bash", "last-cmd");
        let _ = v.draw();
        assert!(v.follow);
        let last = InteractionTarget::Member(
            *v.transcript
                .interactive_ids()
                .last()
                .expect("last interactive"),
        );

        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(last));
        v.handle_crossterm(key_code(KeyCode::End));
        assert!(v.follow, "End must restore follow");
        assert_eq!(v.selection, Some(last));

        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Input);
        assert!(v.follow, "Tab into the input box must keep follow");
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(last));
        assert!(
            !v.follow,
            "Tab into the already-selected last item must leave follow"
        );

        let scroll_before = v.scroll;
        v.apply_event(&SessionEvent::TextDelta {
            text: "streamed-output\n".repeat(40),
        });
        let _ = v.draw();
        assert!(
            !v.follow,
            "streaming must not resume follow after same-target Tab"
        );
        assert_eq!(
            v.scroll, scroll_before,
            "streaming must not yank the viewport back to the bottom"
        );
        assert!(
            buffer_has(&v, "last-cmd"),
            "selected title must remain visible after streaming\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn enter_scrollback_after_echo_user_uses_follow_viewport() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "top".into(),
            name: "bash".into(),
            summary: "top".into(),
            display: None,
        });
        fill_users(&mut v, 40);
        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "bottom thought".into(),
        });
        let _ = v.draw();
        let top_tool = tool_id(&v, "top");
        let bottom_thought = thought_id(&v);

        v.handle_crossterm(key_code(KeyCode::PageUp));
        assert!(!v.follow);
        let stale = v.scroll;
        let page = v.page.max(1) as usize;
        let stale_ids = v.scrollback.interactive_in_view(stale, page);
        assert!(
            !stale_ids.contains(&InteractionTarget::Member(bottom_thought)),
            "page-up viewport must not include the bottom thought"
        );

        v.echo_user("next prompt");
        assert!(v.follow);
        assert_eq!(v.scroll, stale, "echo_user must leave scroll unsynced");
        let next_prompt = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "next prompt"),
        );

        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(
            v.selection,
            Some(InteractionTarget::Member(next_prompt)),
            "follow viewport should select the bottom user, not the stale window"
        );
        assert_ne!(v.selection, Some(InteractionTarget::Member(top_tool)));
        assert_ne!(v.selection, Some(InteractionTarget::Member(bottom_thought)));
    }

    #[test]
    fn esc_without_overlay_keeps_input_focus_and_accepts_text() {
        let mut v = TuiView::headless_for_test(80, 24);

        v.handle_crossterm(key_code(KeyCode::Esc));
        v.handle_crossterm(key('x'));

        assert_eq!(v.focus, Focus::Input);
        assert_eq!(v.input.buffer(), "x");
    }

    #[test]
    fn tab_without_overlay_enters_scrollback_preserving_draft() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "think".into(),
        });
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            display: None,
        });
        let _ = v.draw();
        let ids = v.transcript.interactive_ids();
        v.handle_crossterm(Event::Paste("hello".into()));
        v.handle_crossterm(key_code(KeyCode::Left));
        let cursor = v.input.cursor();

        v.handle_crossterm(key_code(KeyCode::Tab));

        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(
            v.selection,
            Some(InteractionTarget::Member(ids[1])),
            "lowest interactive in viewport"
        );
        assert_eq!(v.input.buffer(), "hello");
        assert_eq!(v.input.cursor(), cursor);
    }

    #[test]
    fn tab_from_scrollback_returns_input_preserving_draft() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(Event::Paste("hello".into()));
        v.handle_crossterm(key_code(KeyCode::Left));
        let cursor = v.input.cursor();
        v.enter_scrollback();

        v.handle_crossterm(key_code(KeyCode::Tab));

        assert_eq!(v.focus, Focus::Input);
        assert_eq!(v.input.buffer(), "hello");
        assert_eq!(v.input.cursor(), cursor);
    }

    #[test]
    fn clicking_input_box_restores_input_focus() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(Event::Paste("draft".into()));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        v.draw().expect("scrollback draw");

        let input = v.input_area;
        assert!(input.height >= 2, "input box missing\n{}", v.test_backend());
        assert!(v
            .handle_crossterm(mouse_down(input.x.saturating_add(1), input.y))
            .is_none());

        assert_eq!(v.focus, Focus::Input);
    }

    #[test]
    fn scrollback_focus_dims_input_and_shows_key_hints() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.draw().expect("initial draw");

        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("scrollback draw");

        let input = v.input_area;
        assert_eq!(
            v.test_backend().buffer()[(input.x, input.y)].fg,
            Color::Rgb(INPUT_BORDER.0, INPUT_BORDER.1, INPUT_BORDER.2)
        );
        assert!(buffer_has(&v, "↑/↓ select"));
        assert!(buffer_has(&v, "Tab input"));
        assert!(
            !buffer_has(&v, "Tab/Esc input"),
            "Esc no longer returns to input from scrollback when a conversation exists"
        );
        assert!(
            !buffer_has(&v, "Esc input"),
            "footer must not advertise Esc as returning to input"
        );
    }

    #[test]
    fn scrollback_selection_highlights_tool_header_but_not_expanded_body() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "tool-body-line".into(),
        });
        v.draw().expect("initial draw");

        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("scrollback draw");

        let row = find_row(&v, "Run").expect("selected tool row");
        let buffer = v.test_backend().buffer();
        assert!(
            (0..buffer.area().width).any(|x| buffer[(x, row)].bg == rgb(SELECT_BG)),
            "selected tool header must use the dim selection bar\n{}",
            v.test_backend()
        );
        assert!(
            (0..buffer.area().width)
                .all(|x| !buffer[(x, row)].modifier.contains(Modifier::REVERSED)),
            "selected header must not invert to white\n{}",
            v.test_backend()
        );
        let body_row = find_row(&v, "tool-body-line").expect("expanded tool body");
        assert!(
            (0..buffer.area().width).all(|x| buffer[(x, body_row)].bg != rgb(SELECT_BG)
                && !buffer[(x, body_row)].modifier.contains(Modifier::REVERSED)),
            "selected tool body must remain readable\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn scrollback_selection_highlights_first_header_not_bash_command() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "暂存所有更改并提交\n$ git add -A && git commit -m \"feat: x\"".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "commit-body-line".into(),
        });
        v.draw().expect("initial draw");

        v.handle_crossterm(key_code(KeyCode::Tab));
        v.draw().expect("scrollback draw");

        let header_row = find_visual_row(&v, "暂存所有更改并提交").expect("description header");
        let command_row = find_row(&v, "git add").expect("bash command");
        let body_row = find_row(&v, "commit-body-line").expect("stdout");
        let buffer = v.test_backend().buffer();
        assert!(
            (0..buffer.area().width).any(|x| buffer[(x, header_row)].bg == rgb(SELECT_BG)),
            "first header line must be highlighted\n{}",
            v.test_backend()
        );
        for (label, row) in [("command", command_row), ("stdout", body_row)] {
            assert!(
                (0..buffer.area().width).all(|x| buffer[(x, row)].bg != rgb(SELECT_BG)
                    && !buffer[(x, row)].modifier.contains(Modifier::REVERSED)),
                "{label} must stay dim and unselected\n{}",
                v.test_backend()
            );
        }
        assert!(
            (0..buffer.area().width).all(|x| !buffer[(x, header_row)]
                .modifier
                .contains(Modifier::REVERSED)),
            "header highlight must not reverse to white\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn paste_from_scrollback_returns_to_input_and_submits_text() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.enter_scrollback();

        v.handle_crossterm(Event::Paste("pasted text".into()));

        assert_eq!(v.focus, Focus::Input);
        assert_eq!(v.input.buffer(), "pasted text");
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(text)) if text == "pasted text"
        ));
    }

    #[test]
    fn scrollback_text_keys_return_to_input_and_preserve_keypress() {
        for character in ['j', 'k', 'g', 'G', 'y', 'a', 'Z', '/'] {
            let mut v = TuiView::headless_for_test(80, 24);
            v.enter_scrollback();

            v.handle_crossterm(key(character));

            assert_eq!(v.focus, Focus::Input, "character {character:?}");
            assert_eq!(
                v.input.buffer(),
                character.to_string(),
                "character {character:?}"
            );
            if character == '/' {
                assert!(v.input.overlay_open());
            }
        }

        let mut v = TuiView::headless_for_test(80, 24);
        v.enter_scrollback();
        v.handle_crossterm(key_mod(KeyCode::Char('G'), KeyModifiers::SHIFT));
        assert_eq!(v.focus, Focus::Input);
        assert_eq!(v.input.buffer(), "G");
    }

    #[test]
    fn tab_enters_scrollback_and_esc_restores_input() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('/'));
        assert!(v.input.overlay_open());
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(!v.input.overlay_open());
        assert_eq!(v.focus, Focus::Input);
        v.clear_input();

        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "think".into(),
        });
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            display: None,
        });
        let _ = v.draw();
        let ids = v.transcript.interactive_ids();
        assert_eq!(ids.len(), 2);
        v.handle_crossterm(Event::Paste("hello".into()));
        v.handle_crossterm(key_code(KeyCode::Left));
        let cursor = v.input.cursor();
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(
            v.selection,
            Some(InteractionTarget::Member(ids[1])),
            "lowest interactive in viewport"
        );
        assert_eq!(v.input.buffer(), "hello");
        assert_eq!(v.input.cursor(), cursor);

        v.handle_crossterm(key_code(KeyCode::Esc));
        assert_eq!(v.focus, Focus::Input);
        assert_eq!(v.input.buffer(), "hello");
        assert_eq!(v.input.cursor(), cursor);
    }

    #[test]
    fn scrollback_keys_navigate_fold_and_users() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("user-one");
        v.apply_event(&SessionEvent::TextDelta {
            text: "assistant-one".into(),
        });
        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "thought body".into(),
        });
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "tool-body\n".into(),
        });
        v.echo_user("user-two");
        let _ = v.draw();

        let user_one = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "user-one"),
        );
        let assistant = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
        let thought = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Thought { .. }));
        let tool = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Tool { .. }));
        let user_two = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "user-two"),
        );

        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.selection, Some(InteractionTarget::Member(user_two)));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.selection, Some(InteractionTarget::Member(tool)));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.selection, Some(InteractionTarget::Member(assistant)));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.selection, Some(InteractionTarget::Member(user_one)));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(
            v.selection,
            Some(InteractionTarget::Member(user_one)),
            "clamp at first message"
        );

        v.handle_crossterm(key_code(KeyCode::Enter));
        assert!(matches!(
            v.transcript.entry(user_one),
            Some(TranscriptEntry::User { .. })
        ));

        v.handle_crossterm(key_code(KeyCode::Down));
        v.handle_crossterm(key_code(KeyCode::Down));
        assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
        v.handle_crossterm(key_code(KeyCode::Enter));
        assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Thought {
                collapsed: false,
                ..
            }
        )));
        v.handle_crossterm(key_code(KeyCode::Enter));
        v.handle_crossterm(key_code(KeyCode::Right));
        v.handle_crossterm(key_code(KeyCode::Left));
        assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Thought {
                collapsed: true,
                ..
            }
        )));

        let user_y = find_row(&v, "user-one").expect("user row");
        v.handle_crossterm(mouse_down(content_x(&v).saturating_add(2), user_y));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(user_one)));

        fill_users(&mut v, 30);
        let _ = v.draw();
        if v.focus == Focus::Scrollback {
            v.handle_crossterm(key_code(KeyCode::Tab));
        }
        v.handle_crossterm(key_code(KeyCode::Tab));
        v.handle_crossterm(key_code(KeyCode::Home));
        assert!(!v.follow);
        assert_eq!(v.scroll, 0);
        v.handle_crossterm(key(']'));
        let after_first = v.scroll;
        assert!(after_first > 0);
        v.handle_crossterm(key(']'));
        assert!(v.scroll >= after_first);
        v.handle_crossterm(key('['));
        v.handle_crossterm(key_code(KeyCode::End));
        assert!(v.follow);
    }

    #[test]
    fn jump_user_selects_the_landed_user() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("user-one");
        finish_view_tool(&mut v, "c1", "bash", "ls");
        v.echo_user("user-two");
        let _ = v.draw();
        let user_one = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "user-one"),
        );
        let user_two = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "user-two"),
        );

        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.selection, Some(InteractionTarget::Member(user_two)));
        v.handle_crossterm(key_code(KeyCode::Home));
        v.handle_crossterm(key(']'));
        assert_eq!(v.selection, Some(InteractionTarget::Member(user_two)));
        v.handle_crossterm(key('['));
        assert_eq!(v.selection, Some(InteractionTarget::Member(user_one)));
        v.draw().expect("bracket");
        let y = find_row(&v, "user-one").expect("user-one visible");
        assert_eq!(cell_symbol(&v, 0, y), "│");
        assert_eq!(cell_symbol(&v, box_right_x(&v), y), "│");
        assert!(y > 0);
        assert_eq!(cell_symbol(&v, 0, y - 1), "┌");
        assert_eq!(cell_symbol(&v, box_right_x(&v), y - 1), "┐");
    }

    #[test]
    fn tab_into_scrollback_selects_bottom_assistant() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("prompt-one");
        finish_view_tool(&mut v, "c1", "bash", "mid-cmd");
        v.apply_event(&SessionEvent::TextDelta {
            text: "unique-assistant-reply".into(),
        });
        let _ = v.draw();
        let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
    }

    #[test]
    fn selecting_next_message_scrolls_until_the_block_is_fully_visible() {
        let mut v = TuiView::headless_for_test(80, 12);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "Check render.rs diff details".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: (1..=20)
                .map(|i| format!("diff-line-{i}\n"))
                .collect::<String>(),
        });
        v.apply_event(&SessionEvent::TextDelta {
            text: "asst-head-unique\nasst-mid-unique\nasst-tail-unique".into(),
        });
        v.draw().expect("layout");
        let tool = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Tool { .. }));
        let asst = entry_id_of(&v, |e| matches!(e, TranscriptEntry::Assistant { .. }));
        let (start, len) = v
            .scrollback
            .target_span(InteractionTarget::Member(asst))
            .expect("assistant span");
        assert!(
            len > 1,
            "fixture must wrap the last message across multiple rows"
        );

        v.handle_crossterm(key_code(KeyCode::Tab));
        v.handle_crossterm(key_code(KeyCode::Up));
        v.draw().expect("tool selected");
        assert_eq!(v.selection, Some(InteractionTarget::Member(tool)));
        assert!(
            find_row(&v, "asst-tail-unique").is_none(),
            "Down-target tail must start off-screen after focusing the tool\n{}",
            v.test_backend()
        );

        v.handle_crossterm(key_code(KeyCode::Down));
        v.draw().expect("message selected");
        assert_eq!(v.selection, Some(InteractionTarget::Member(asst)));
        let head = find_row(&v, "asst-head-unique").expect("focused block head");
        let tail = find_row(&v, "asst-tail-unique").expect("focused block tail");
        let top = v.transcript_area.y;
        let bottom = v.transcript_area.bottom();
        assert!(
            head >= top && tail < bottom,
            "focused block must sit fully in the transcript, span={start}+{len} page={} scroll={} follow={}\n{}",
            v.page,
            v.scroll,
            v.follow,
            v.test_backend()
        );
        assert_eq!(cell_symbol(&v, 0, head), "│");
        assert_eq!(cell_symbol(&v, 0, tail), "│");
        if head > 0 {
            assert_eq!(cell_symbol(&v, 0, head - 1), "┌");
        }
        if tail + 1 < v.test_backend().buffer().area().height {
            assert_eq!(cell_symbol(&v, 0, tail + 1), "└");
        }
        assert!(
            !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
            "fully visible last block must not offer jump to bottom\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn enter_toggles_skill_user_not_plain_user() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("plain-user");
        v.echo_skill_user("p1", "demo-skill", "unique-skill-prompt");
        let _ = v.draw();
        let plain = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "plain-user"),
        );
        let skill_user = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "unique-skill-prompt"),
        );
        let skill = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "load_skill"),
        );
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.selection, Some(InteractionTarget::Member(skill)));
        assert!(matches!(
            v.transcript.entry(skill),
            Some(TranscriptEntry::Tool {
                collapsed: true,
                ..
            })
        ));
        v.handle_crossterm(key_code(KeyCode::Enter));
        assert!(matches!(
            v.transcript.entry(skill),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                ..
            })
        ));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.selection, Some(InteractionTarget::Member(skill_user)));
        v.handle_crossterm(key_code(KeyCode::Enter));
        assert!(matches!(
            v.transcript.entry(skill_user),
            Some(TranscriptEntry::User { .. })
        ));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.selection, Some(InteractionTarget::Member(plain)));
        v.handle_crossterm(key_code(KeyCode::Enter));
        assert!(matches!(
            v.transcript.entry(plain),
            Some(TranscriptEntry::User { .. })
        ));
    }

    #[test]
    fn mouse_header_toggles_and_body_selects() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "tool-body-line\n".into(),
        });
        let _ = v.draw();
        let id = v.transcript.interactive_ids()[0];
        assert!(v.transcript.entry(id).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Tool {
                collapsed: false,
                ..
            }
        )));

        let header_y = find_row(&v, "Run").expect("tool header");
        v.handle_crossterm(mouse_down(2, header_y));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
        assert!(v.transcript.entry(id).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Tool {
                collapsed: false,
                ..
            }
        )));
        v.handle_crossterm(mouse_up(2, header_y));
        assert!(
            v.transcript.entry(id).is_some_and(|e| matches!(
                e,
                TranscriptEntry::Tool {
                    collapsed: false,
                    ..
                }
            )),
            "first click on an unselected header only selects"
        );
        v.handle_crossterm(mouse_down(2, header_y));
        v.handle_crossterm(mouse_up(2, header_y));
        assert!(v.transcript.entry(id).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Tool {
                collapsed: true,
                ..
            }
        )));

        v.transcript.set_collapsed(id, false);
        let _ = v.draw();
        let body_y = find_row(&v, "tool-body-line").expect("tool body");
        v.handle_crossterm(mouse_down(4, body_y));
        assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
        assert!(v.transcript.entry(id).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Tool {
                collapsed: false,
                ..
            }
        )));
    }

    #[test]
    fn unselected_tool_header_click_selects_without_expanding() {
        let mut v = TuiView::headless_for_test(80, 24);
        finish_view_tool(&mut v, "r1", "read_file", "render.rs");
        finish_view_tool(&mut v, "b1", "bash", "echo other-tool");
        let read = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "read_file"),
        );
        let bash = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "bash"),
        );
        assert_eq!(v.member_collapsed(read), Some(true));
        assert_eq!(v.member_collapsed(bash), Some(false));
        v.draw().expect("draw");

        let read_y = find_row(&v, "render.rs").expect("read header");
        let title_x = content_x(&v);
        v.handle_crossterm(mouse_down(title_x, read_y));
        v.handle_crossterm(mouse_up(title_x, read_y));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(read)));
        assert_eq!(
            v.member_collapsed(read),
            Some(true),
            "unselected header click must select without expanding"
        );

        v.handle_crossterm(mouse_down(title_x, read_y));
        v.handle_crossterm(mouse_up(title_x, read_y));
        assert_eq!(
            v.member_collapsed(read),
            Some(false),
            "clicking the selected header expands it"
        );

        v.draw().expect("redraw after expand");
        let bash_y = find_row(&v, "other-tool").expect("bash header");
        v.handle_crossterm(mouse_down(title_x, bash_y));
        v.handle_crossterm(mouse_up(title_x, bash_y));
        assert_eq!(v.selection, Some(InteractionTarget::Member(bash)));
        assert_eq!(
            v.member_collapsed(bash),
            Some(false),
            "clicking a different header selects it without collapsing"
        );
        assert_eq!(v.member_collapsed(read), Some(false));

        v.focus = Focus::Input;
        v.selection = Some(InteractionTarget::Member(read));
        v.draw().expect("input focus hides the selection");
        let read_y = find_row(&v, "render.rs").expect("read header still visible");
        v.handle_crossterm(mouse_down(title_x, read_y));
        v.handle_crossterm(mouse_up(title_x, read_y));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(read)));
        assert_eq!(
            v.member_collapsed(read),
            Some(false),
            "input focus does not count as selected, so the click must not collapse"
        );
    }

    #[test]
    fn transcript_click_pins_viewport_without_folding() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        finish_view_tool(&mut v, "r1", "read_file", "render.rs");
        let read = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::Tool { name, .. } if name == "read_file"),
        );
        v.draw().expect("draw");
        assert!(v.follow);
        let y = find_row(&v, "render.rs").expect("read header at the bottom");
        let x = content_x(&v);
        assert!(v.handle_crossterm(mouse_down(x, y)).is_none());
        assert!(v.handle_crossterm(mouse_up(x, y)).is_none());
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.selection, Some(InteractionTarget::Member(read)));
        assert_eq!(
            v.member_collapsed(read),
            Some(true),
            "selecting the header must not expand it"
        );
        assert!(
            !v.follow,
            "selecting a block must stop following the bottom"
        );

        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        let user = entry_id_of(
            &v,
            |e| matches!(e, TranscriptEntry::User { text, .. } if text == "line 39"),
        );
        v.draw().expect("draw");
        assert!(v.follow);
        let y = find_row(&v, "line 39").expect("last user");
        assert!(v.handle_crossterm(mouse_down(content_x(&v), y)).is_none());
        assert!(v.handle_crossterm(mouse_up(content_x(&v), y)).is_none());
        assert_eq!(v.selection, Some(InteractionTarget::Member(user)));
        assert!(
            !v.follow,
            "clicking a message must stop following the bottom"
        );
    }

    #[tokio::test]
    async fn mouse_drag_selects_and_copies_transcript_text() {
        let clipboard = MemoryClipboard::new();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        v.echo_user("alpha beta gamma");
        v.draw().expect("initial draw");

        let row = find_row(&v, "alpha beta gamma").expect("user row");
        let start = content_x(&v).saturating_add(2);
        let end = start + "alpha beta".len() as u16 - 1;

        assert!(v.handle_crossterm(mouse_down(start, row)).is_none());
        assert!(v.handle_crossterm(mouse_drag(end, row)).is_none());
        v.draw().expect("selection draw");
        for col in start..=end {
            assert!(
                v.test_backend().buffer()[(col, row)]
                    .modifier
                    .contains(Modifier::REVERSED),
                "selected cell {col} must be highlighted\n{}",
                v.test_backend()
            );
        }

        assert!(v.handle_crossterm(mouse_up(end, row)).is_none());
        for _ in 0..20 {
            v.tick(Instant::now());
            if !clipboard.texts().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(clipboard.texts(), vec!["alpha beta".to_string()]);
        assert!(buffer_has(&v, "Copied selection"));
    }

    #[tokio::test]
    async fn mouse_drag_copies_cjk_across_markdown_lines() {
        let clipboard = MemoryClipboard::new();
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        v.apply_event(&SessionEvent::TextDelta {
            text: "第一行 **粗体**\n第二行 `代码`".into(),
        });
        v.draw().expect("initial draw");

        let first_row = find_visual_row(&v, "第一行 粗体")
            .unwrap_or_else(|| panic!("first markdown row\n{}", v.test_backend()));
        let last_row = find_visual_row(&v, "第二行 代码")
            .unwrap_or_else(|| panic!("second markdown row\n{}", v.test_backend()));
        let end = content_x(&v) + UnicodeWidthStr::width("第二行 代码") as u16 - 1;
        assert!(v
            .handle_crossterm(mouse_down(content_x(&v), first_row))
            .is_none());
        assert!(v.handle_crossterm(mouse_drag(end, last_row)).is_none());
        assert!(v.handle_crossterm(mouse_up(end, last_row)).is_none());

        for _ in 0..20 {
            v.tick(Instant::now());
            if !clipboard.texts().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            clipboard.texts(),
            vec!["第一行 粗体\n第二行 代码".to_string()]
        );
    }

    #[tokio::test]
    async fn transcript_reflow_cancels_an_in_progress_mouse_selection() {
        let clipboard = MemoryClipboard::new();
        let mut v = TuiView::headless_for_test(40, 16);
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        v.echo_user("select this text");
        v.draw().expect("initial draw");

        let row = find_row(&v, "select this text").expect("user row");
        assert!(v
            .handle_crossterm(mouse_down(content_x(&v).saturating_add(2), row))
            .is_none());
        assert!(v.handle_crossterm(mouse_drag(5, row)).is_none());
        assert!(v.text_selection.is_some());

        v.apply_event(&SessionEvent::TextDelta {
            text: "new output changes the scrollback layout".into(),
        });
        assert!(v.handle_crossterm(mouse_up(5, row)).is_none());
        tokio::task::yield_now().await;

        assert!(v.text_selection.is_none());
        assert!(clipboard.texts().is_empty());
    }

    #[test]
    fn mixed_running_and_failed_group_keeps_running_animation() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "r1".into(),
            name: "read_file".into(),
            summary: "src/secret.rs".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "r1".into(),
            name: "read_file".into(),
            ok: false,
            outcome: InvocationOutcome::Failed,
            summary: "src/secret.rs".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        start_view_search(&mut v, "s1", "needle", "hit");
        let group_id = v.transcript.entries()[0].id();
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::GroupHeader(group_id));
        v.animation_tick = 0;
        let _ = v.draw();

        let header = find_row(&v, "1 running").expect("mixed group header");
        let row = buffer_row(&v, header);
        assert!(
            row.contains("running") && row.contains("failed"),
            "header must keep both statuses: {row:?}"
        );
        assert!(
            v.tool_animation_active(),
            "a visible Running member must keep the running tick"
        );
        assert_eq!(
            fg_of_text(&v, header, "failed"),
            rgb(FAILED),
            "failed fragment must keep FAILED under the running wave\n{}",
            v.test_backend()
        );
        assert_eq!(
            fg_of_text(&v, header, "running"),
            rgb(DIM),
            "running fragment must take the wave at tick 0\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn offscreen_running_tool_does_not_drive_header_animation() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            display: None,
        });
        fill_users(&mut v, 80);
        let now = Instant::now();
        let _ = v.draw_at(now);
        assert!(
            !v.tool_animation_active(),
            "offscreen running tool must not animate the header"
        );
        let tick = v.animation_tick;
        v.tick(now + TOOL_ANIMATION_INTERVAL * 3);
        assert_eq!(v.animation_tick, tick);
    }

    async fn tick_until_toast(v: &mut TuiView, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            v.tick(Instant::now());
            if buffer_has(v, needle) {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for toast {needle:?}\n{}",
                    v.test_backend()
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn transcript_blob(v: &TuiView) -> String {
        format!("{:?}", v.transcript.entries())
    }

    fn assert_no_horizontal_overflow(v: &TuiView) {
        let buf = v.test_backend().buffer();
        let width = buf.area().width;
        for y in 0..buf.area().height {
            let mut used = 0usize;
            let mut x = 0u16;
            while x < width {
                let symbol = buf[(x, y)].symbol();
                if symbol.is_empty() {
                    x = x.saturating_add(1);
                    continue;
                }
                let w = UnicodeWidthStr::width(symbol).max(1) as u16;
                used = used.saturating_add(w as usize);
                x = x.saturating_add(w);
            }
            assert!(
                used <= width as usize,
                "row {y} overflows ({used} > {width})\n{}",
                v.test_backend()
            );
        }
    }

    fn buffer_blob(v: &TuiView) -> String {
        let buf = v.test_backend().buffer();
        let width = buf.area().width;
        (0..buf.area().height)
            .map(|y| {
                let mut s = String::new();
                let mut x = 0u16;
                while x < width {
                    let symbol = buf[(x, y)].symbol();
                    if symbol.is_empty() {
                        x = x.saturating_add(1);
                        continue;
                    }
                    let w = UnicodeWidthStr::width(symbol).max(1) as u16;
                    s.push_str(symbol);
                    x = x.saturating_add(w);
                }
                s
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn assert_visible_rich_markdown(v: &TuiView) {
        let blob = buffer_blob(v);
        assert!(
            blob.contains("docs"),
            "link label missing\n{}",
            v.test_backend()
        );
        assert!(
            blob.contains("code"),
            "inline code missing\n{}",
            v.test_backend()
        );
        assert!(blob.contains("bold"), "bold missing\n{}", v.test_backend());
        assert!(blob.contains("你好"), "CJK missing\n{}", v.test_backend());
        assert!(blob.contains("👨‍👩‍👧‍👦"), "emoji missing\n{}", v.test_backend());
        assert!(
            blob.contains("http://example.com"),
            "link URL must be visible\n{}",
            v.test_backend()
        );

        let buf = v.test_backend().buffer();
        let mut underlined = String::new();
        let mut saw_code = false;
        let mut saw_bold = false;
        for y in 0..buf.area().height {
            let row = buffer_row(v, y);
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                let ch = cell.symbol();
                if ch == " " || ch.is_empty() {
                    continue;
                }
                if cell.modifier.contains(Modifier::UNDERLINED) {
                    underlined.push_str(ch);
                }
                if cell.fg == rgb(BRANCH) && row.contains("code") && "code".contains(ch) {
                    saw_code = true;
                    assert!(
                        !cell.modifier.contains(Modifier::UNDERLINED),
                        "code must not be underlined\n{row}"
                    );
                }
                if cell.modifier.contains(Modifier::BOLD)
                    && row.contains("bold")
                    && "bold".contains(ch)
                {
                    saw_bold = true;
                }
            }
        }
        assert!(
            underlined.contains("docs"),
            "link cells must be underlined: {underlined:?}\n{}",
            v.test_backend()
        );
        assert!(
            saw_code,
            "code cells missing from the visible buffer\n{}",
            v.test_backend()
        );
        assert!(
            saw_bold,
            "bold cells missing from the visible buffer\n{}",
            v.test_backend()
        );
    }

    fn rich_markdown() -> &'static str {
        "see [docs](http://example.com) and `code` **bold** 你好 👨‍👩‍👧‍👦"
    }

    #[test]
    fn running_turn_off_bottom_cue_hidden_by_card_then_status_and_cue_share_two_rows() {
        let mut v = TuiView::headless_for_test(80, 24);
        fill_users(&mut v, 40);
        v.begin_turn();
        let now = Instant::now();
        let _ = v.draw_at(now);
        v.handle_crossterm(key_code(KeyCode::PageUp));
        v.apply_event(&SessionEvent::TextDelta {
            text: "off-bottom-delta".into(),
        });
        let _ = v.draw_at(now);
        assert!(v.new_output);
        assert!(buffer_has(&v, NEW_MESSAGES_CUE));
        assert!(
            buffer_has(&v, "Responding") || buffer_has(&v, "Waiting for response"),
            "running turn must keep a status row\n{}",
            v.test_backend()
        );

        v.set_permission_ask(Some(("bash", "echo")));
        let _ = v.draw_at(now);
        assert!(v.new_output, "card must keep cue state");
        assert!(
            !buffer_has(&v, NEW_MESSAGES_CUE) && !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
            "cue is hidden while a permission card is open\n{}",
            v.test_backend()
        );
        assert!(buffer_has(&v, "Permission required"));

        v.permission_resolved(true);
        let _ = v.draw_at(now);
        assert!(v.new_output);
        let cue_y = find_row(&v, NEW_MESSAGES_CUE).expect("cue returns after permission closes");
        let status_y = find_row(&v, "Responding")
            .or_else(|| find_row(&v, "Waiting for response"))
            .expect("status returns after permission closes");
        assert_ne!(
            cue_y,
            status_y,
            "status and cue must occupy two rows after the card closes\n{}",
            v.test_backend()
        );

        v.handle_crossterm(key('/'));
        let _ = v.draw_at(now);
        assert!(v.new_output, "slash card must keep cue state");
        assert!(
            !buffer_has(&v, NEW_MESSAGES_CUE) && !buffer_has(&v, JUMP_TO_BOTTOM_CUE),
            "cue is hidden while a slash card is open\n{}",
            v.test_backend()
        );
        assert!(buffer_has(&v, "Commands"));
        v.input.dismiss_slash();
        v.clear_input();
        let _ = v.draw_at(now);
        let cue_y = find_row(&v, NEW_MESSAGES_CUE).expect("cue returns after slash closes");
        let status_y = find_row(&v, "Responding")
            .or_else(|| find_row(&v, "Waiting for response"))
            .expect("status remains after slash closes");
        assert_ne!(
            cue_y,
            status_y,
            "status and cue must occupy two rows after the slash card closes\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn rewind_picker_defaults_to_latest_and_enter_opens_confirm() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
            points: vec![
                RewindPick {
                    prompt_index: 1,
                    preview: "first turn".into(),
                },
                RewindPick {
                    prompt_index: 2,
                    preview: "latest turn".into(),
                },
            ],
        }));
        let _ = v.draw();
        assert!(buffer_has(&v, "Rewind to which turn?"));
        assert!(buffer_has(&v, "first turn"));
        assert!(buffer_has(&v, "latest turn"));
        assert!(
            !(0..v.test_backend().buffer().area().height).any(|y| {
                let row = buffer_row(&v, y);
                row.contains("(●)") || row.contains("(○)")
            }),
            "rewind targets should not use radio markers\n{}",
            v.test_backend()
        );
        let latest_y = find_row(&v, "latest turn").expect("latest rewind target");
        assert_eq!(
            v.test_backend().buffer()[(content_x(&v).saturating_add(2), latest_y)].bg,
            rgb(super::super::SLASH_SEL),
            "latest turn should still be selected by background"
        );
        assert!(v.handle_crossterm(key('y')).is_none());
        assert!(v.handle_crossterm(key_enter()).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "Rewind conversation to"));
        assert!(buffer_has(&v, "latest turn"));
        assert!(matches!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::RewindConfirm { target: 2 })
        ));
    }

    #[test]
    fn rewind_picker_up_then_enter_confirms_earlier_turn() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
            points: vec![
                RewindPick {
                    prompt_index: 1,
                    preview: "first turn".into(),
                },
                RewindPick {
                    prompt_index: 2,
                    preview: "latest turn".into(),
                },
            ],
        }));
        assert!(v.handle_crossterm(key_code(KeyCode::Up)).is_none());
        assert!(v.handle_crossterm(key_enter()).is_none());
        let _ = v.draw();
        assert!(buffer_has(&v, "first turn"));
        assert!(matches!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::RewindConfirm { target: 1 })
        ));
    }

    #[test]
    fn rewind_picker_esc_cancels_without_confirming() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindPicker {
            points: vec![RewindPick {
                prompt_index: 1,
                preview: "only turn".into(),
            }],
        }));
        assert!(matches!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::RewindCancel)
        ));
        assert!(v.overlays.rewind.is_none());
    }

    #[test]
    fn rewind_confirmation_and_status_are_both_visible_and_y_only_confirms_rewind() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.begin_turn();
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "c1".into(),
            name: "bash".into(),
            text: "tool-body\n".into(),
        });
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        assert!(v.selection.is_some());
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
            target: 1,
            preview: "latest turn".into(),
        }));
        let now = Instant::now();
        let _ = v.draw_at(now);
        assert!(buffer_has(&v, "Rewind conversation to"));
        assert!(buffer_has(&v, "(●) Yes"));
        let conf_y = find_row(&v, "Rewind conversation to").expect("confirmation row");
        let status_y = find_row(&v, "Running")
            .or_else(|| find_row(&v, "Waiting for response"))
            .expect("status row beside confirmation");
        assert_ne!(
            conf_y,
            status_y,
            "rewind confirmation and status must both be visible\n{}",
            v.test_backend()
        );
        assert!(matches!(
            v.handle_crossterm(key('y')),
            Some(InputEvent::RewindConfirm { target: 1 })
        ));
        assert!(v.input_is_empty());
        assert!(v.overlays.rewind.is_none());
    }

    #[tokio::test]
    async fn replace_items_clears_selection_hits_and_anchor_late_copy_only_toasts() {
        let (clipboard, _) = SlowClipboard::new(Duration::from_millis(80));
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_clipboard(clipboard);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "old".into(),
            name: "bash".into(),
            summary: "build".into(),
            display: None,
        });
        v.apply_event(&SessionEvent::ToolOutputDelta {
            call_id: "old".into(),
            name: "bash".into(),
            text: "old-tool-output\n".into(),
        });
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::Tab));
        let old_id = v.selection.expect("old Tool selected");
        assert!(
            v.header_hits.iter().any(|(id, _)| *id == old_id)
                || v.body_hits.iter().any(|(id, _)| *id == old_id),
            "selected Tool must have a hit rect before replace"
        );
        v.handle_crossterm(key_code(KeyCode::PageUp));
        assert!(!v.follow);
        assert!(v.anchor.is_some(), "leaving follow must keep an anchor");
        assert_eq!(v.selection, Some(old_id));
        v.spawn_copy(CopyKind::Selection, "old-tool-output".into());
        assert!(v.copy_in_flight > 0);

        v.replace_items(&[ConversationItem::user("after-replace")]);
        assert!(v.selection.is_none(), "replace_items must clear selection");
        assert!(
            v.anchor.is_none(),
            "replace_items must clear the scroll anchor"
        );
        assert!(
            v.header_hits.is_empty() && v.body_hits.is_empty(),
            "replace_items must clear stale hit rects"
        );
        assert!(
            v.copy_in_flight > 0,
            "copy must stay in flight across replace"
        );

        tick_until_toast(&mut v, "Copied selection").await;
        assert!(
            v.selection.is_none(),
            "late copy must not restore selection"
        );
        assert!(v.anchor.is_none());
        assert!(
            v.header_hits.iter().all(|(id, _)| *id != old_id)
                && v.body_hits.iter().all(|(id, _)| *id != old_id),
            "late copy must not restore old hit rects"
        );
        assert!(!transcript_blob(&v).contains("Copied selection"));
        assert!(buffer_has(&v, "after-replace"));
        assert!(v.text_selection.is_none());

        finish_view_tool(&mut v, "n1", "read_file", "a.rs");
        finish_view_tool(&mut v, "n2", "read_file", "b.rs");
        let _ = v.draw();
        let new_first = v
            .transcript
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::Tool { id, name, .. } if name == "read_file" => Some(*id),
                _ => None,
            })
            .expect("replacement reads");
        assert!(
            !v.activity_state.expanded(old_id.entry_id()),
            "old group state must not leak across sessions"
        );
        assert!(
            !v.activity_state.expanded(new_first),
            "replacement group must start collapsed"
        );
        v.selection = Some(old_id);
        v.sync_scrollback();
        assert_ne!(
            v.selection,
            Some(old_id),
            "same numeric id must not restore the previous session target"
        );
    }

    fn readonly_group_items(user: &str, files: &[&str]) -> Vec<ConversationItem> {
        let calls = files
            .iter()
            .enumerate()
            .map(|(index, path)| protocol::ToolCall {
                id: format!("r{index}"),
                name: "read_file".into(),
                arguments: serde_json::json!({ "target_file": path }).to_string(),
            })
            .collect::<Vec<_>>();
        let mut items = vec![
            ConversationItem::user(user),
            ConversationItem::assistant("", calls),
        ];
        items.extend(files.iter().enumerate().map(|(index, path)| {
            ConversationItem::tool_result(format!("r{index}"), format!("1|// {path}"))
        }));
        items
    }

    #[test]
    fn replace_items_into_readonly_group_stays_collapsed() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("old-prompt");
        finish_view_tool(&mut v, "old", "bash", "build");
        let _ = v.draw();
        let bash_id = v
            .transcript
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::Tool { id, name, .. } if name == "bash" => Some(*id),
                _ => None,
            })
            .expect("old bash");
        assert!(
            v.scrollback
                .keep_visible_members(v.selection, v.anchor.as_ref())
                .contains(&bash_id),
            "expanded bash must be in the pre-replace keep_visible set"
        );

        v.transcript.reset_next_entry_id();
        v.replace_items(&readonly_group_items(
            "new-prompt",
            &["src/a.rs", "src/b.rs"],
        ));
        let _ = v.draw();

        let group_id = v
            .transcript
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::Tool { id, name, .. } if name == "read_file" => Some(*id),
                _ => None,
            })
            .expect("replacement reads");
        assert!(
            !v.activity_state.expanded(group_id),
            "full replace must initialize a new readonly group collapsed"
        );
        assert!(
            buffer_has(&v, "Read 2 files"),
            "collapsed replacement group header must render\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "a.rs") && !buffer_has(&v, "b.rs"),
            "stale keep_visible must not expand the replacement group\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn expand_live_thought_compact_and_tool_finish_keep_user_fold() {
        let mut v = TuiView::headless_for_test(80, 24);
        let t0 = Instant::now();
        v.begin_turn();
        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "live-plan".into(),
        });
        let _ = v.draw_at(t0);
        let thought = v.transcript.interactive_ids()[0];
        assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Thought {
                live: true,
                collapsed: true,
                ..
            }
        )));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.selection, Some(InteractionTarget::Member(thought)));
        v.handle_crossterm(key_code(KeyCode::Enter));
        assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Thought {
                collapsed: false,
                ..
            }
        )));

        let compact_at = t0 + Duration::from_secs(10);
        v.apply_event(&SessionEvent::OperationStarted {
            operation: shell::SessionOperation::Compacting,
        });
        // apply_event stamps Instant::now(); restamp so draw_at can tell compact's clock from the turn.
        v.turn_status.apply_event(
            &SessionEvent::OperationStarted {
                operation: shell::SessionOperation::Compacting,
            },
            compact_at,
        );
        let _ = v.draw_at(compact_at);
        assert!(
            buffer_has(&v, "Compacting…"),
            "compact must paint through TuiView draw\n{}",
            v.test_backend()
        );
        assert!(
            buffer_has(&v, "0.0s"),
            "compact elapsed is compact's clock\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "10.0s"),
            "must not use the whole-turn clock while compact is visible\n{}",
            v.test_backend()
        );
        v.apply_event(&SessionEvent::TextDelta {
            text: "answer".into(),
        });
        let _ = v.draw_at(compact_at + Duration::from_secs(2));
        assert!(
            buffer_has(&v, "Compacting…"),
            "TextDelta during compact stays masked\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "Responding"),
            "Responding must stay masked during compact\n{}",
            v.test_backend()
        );
        v.apply_event(&SessionEvent::OperationFinished {
            operation: shell::SessionOperation::Compacting,
        });
        let _ = v.draw_at(compact_at + Duration::from_secs(2));
        let (_, restored) = row_above_input(&v);
        assert!(
            restored.contains("Responding…"),
            "finish compact restores Responding on the status row: {restored:?}\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "Compacting…"),
            "finished compact must leave the status row\n{}",
            v.test_backend()
        );
        assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Thought {
                collapsed: false,
                ..
            }
        )));

        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            display: None,
        });
        let _ = v.draw_at(compact_at);
        let tool = tool_id(&v, "c1");
        v.transcript.set_collapsed(tool, true);
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "bash".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: "exit 0".into(),
            preview: String::new(),
            preview_truncated: false,
            display: None,
        });
        assert!(v.transcript.entry(tool).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Tool {
                collapsed: true,
                ..
            }
        )));
        assert!(v.transcript.entry(thought).is_some_and(|e| matches!(
            e,
            TranscriptEntry::Thought {
                collapsed: false,
                ..
            }
        )));

        v.set_ui_operation(Some(UiOperation::LoadingSession));
        v.apply_event(&SessionEvent::TurnEnded {
            prompt_id: "p1".into(),
            outcome: shell::TurnOutcome::Completed {
                final_text: String::new(),
            },
        });
        let _ = v.draw_at(compact_at);
        assert!(
            buffer_has(&v, "Loading session…"),
            "TurnEnded must not clear UI Creating operation\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn narrow_rich_markdown_does_not_overflow_and_keeps_action_rows() {
        let markdown = rich_markdown();

        let mut mid = TuiView::headless_for_test(40, 10);
        mid.apply_event(&SessionEvent::TextDelta {
            text: markdown.into(),
        });
        let _ = mid.draw();
        assert_no_horizontal_overflow(&mid);
        assert_visible_rich_markdown(&mid);

        mid.set_permission_ask(Some(("bash", "cargo test")));
        mid.begin_turn();
        let _ = mid.draw();
        assert_no_horizontal_overflow(&mid);
        assert!(
            buffer_has(&mid, "Permission") || buffer_has(&mid, "Run"),
            "40x10 must keep required permission rows\n{}",
            mid.test_backend()
        );
        assert!(
            buffer_has(&mid, "Allow once")
                || buffer_has(&mid, "Once")
                || buffer_has(&mid, "(●) 1."),
            "40x10 must keep permission actions\n{}",
            mid.test_backend()
        );
        assert!(
            mid.input_area.height >= 2,
            "40x10 keeps input\n{}",
            mid.test_backend()
        );

        let mut tiny = TuiView::headless_for_test(20, 6);
        tiny.apply_event(&SessionEvent::TextDelta {
            text: markdown.into(),
        });
        let _ = tiny.draw();
        assert_no_horizontal_overflow(&tiny);
        assert_eq!(
            tiny.input_area.height,
            3,
            "20x6 no-card keeps input\n{}",
            tiny.test_backend()
        );

        tiny.set_permission_ask(Some(("bash", "cargo test --workspace")));
        let _ = tiny.draw();
        assert_no_horizontal_overflow(&tiny);
        assert!(
            buffer_has(&tiny, "Resize"),
            "20x6 permission resize guidance\n{}",
            tiny.test_backend()
        );
        assert!(
            buffer_has(&tiny, "Allow once")
                || buffer_has(&tiny, "Once")
                || buffer_has(&tiny, "(●) 1."),
            "20x6 permission keeps action rows\n{}",
            tiny.test_backend()
        );
    }

    #[test]
    fn slash_escape_dismisses_overlay_without_clearing() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('/'));
        assert!(v.input.overlay_open());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(!v.input.overlay_open());
        assert_eq!(v.input.buffer(), "/");
        assert!(v.pending_esc.is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert_eq!(v.input.buffer(), "/");
        assert!(matches!(
            v.pending_esc.as_ref().map(|pending| pending.arm),
            Some(EscArm::Clear)
        ));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.input_is_empty());
    }

    #[test]
    fn esc_esc_clears_draft_after_hint() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key('i'));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert_eq!(v.input.buffer(), "hi");
        let _ = v.draw();
        assert!(buffer_has(&v, "press again to clear"));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.input_is_empty());
        assert!(v.pending_esc.is_none());
    }

    #[test]
    fn expired_clear_arm_does_not_clear_on_next_esc() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.pending_esc.as_mut().unwrap().until = Instant::now() - Duration::from_secs(1);
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert_eq!(v.input.buffer(), "h");
        assert!(matches!(
            v.pending_esc.as_ref().map(|p| p.arm),
            Some(EscArm::Clear)
        ));
    }

    #[test]
    fn typing_cancels_clear_arm_and_toast() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.handle_crossterm(key('i'));
        assert!(v.pending_esc.is_none());
        assert_eq!(v.input.buffer(), "hi");
        let _ = v.draw();
        assert!(!buffer_has(&v, "press again to clear"));
    }

    #[test]
    fn ctrl_c_cancels_clear_arm_so_next_esc_rearms() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key('i'));
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(matches!(
            v.pending_esc.as_ref().map(|pending| pending.arm),
            Some(EscArm::Clear)
        ));
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC { .. })
        ));
        assert!(v.pending_esc.is_none());
        assert_eq!(v.input.buffer(), "hi");
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert_eq!(v.input.buffer(), "hi");
        assert!(matches!(
            v.pending_esc.as_ref().map(|pending| pending.arm),
            Some(EscArm::Clear)
        ));
    }

    #[test]
    fn empty_prompt_esc_esc_emits_rewind_when_user_exists() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("hello");
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.pending_esc.is_some());
        let _ = v.draw();
        assert!(
            buffer_has(&v, "press again to rewind"),
            "first Esc on empty input with a conversation must hint rewind: {}",
            v.test_backend()
        );
        assert!(!buffer_has(&v, "press again to clear"));
        assert!(matches!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::Line(ref s)) if s == "/rewind"
        ));
        assert!(v.input.buffer().is_empty());
        assert_eq!(v.input.history_len(), 0);
    }

    #[test]
    fn empty_session_esc_esc_does_not_rewind() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.pending_esc.is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.pending_esc.is_none());
    }

    #[test]
    fn system_only_transcript_does_not_rewind() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.system("hello", SystemKind::Info);
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert!(v.pending_esc.is_none());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    }

    #[test]
    fn scrollback_esc_with_draft_returns_to_input() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("hello");
        let _ = v.draw();
        v.handle_crossterm(key('x'));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert_eq!(v.focus, Focus::Input);
        assert_eq!(v.input.buffer(), "x");
        assert!(v.pending_esc.is_none());
    }

    #[test]
    fn scrollback_esc_esc_rewinds_when_empty_with_user() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("hello");
        let _ = v.draw();
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert_eq!(v.focus, Focus::Scrollback);
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
        assert_eq!(v.focus, Focus::Scrollback);
        assert!(matches!(
            v.handle_crossterm(key_code(KeyCode::Esc)),
            Some(InputEvent::Line(ref s)) if s == "/rewind"
        ));
    }

    #[test]
    fn ctrl_z_restores_draft_cleared_by_esc_esc() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('h'));
        v.handle_crossterm(key('i'));
        v.handle_crossterm(key_code(KeyCode::Esc));
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.input_is_empty());
        v.handle_crossterm(key_mod(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(v.input.buffer(), "hi");
    }

    fn mcp_display(result: &str, truncated: bool, unknown: bool) -> tools::ToolDisplayData {
        tools::ToolDisplayData::Mcp(tools::McpDisplay {
            version: 1,
            server: "docs".into(),
            tool: "search".into(),
            arguments_preview: r#"{"q":"中文查询很长很长很长"}"#.into(),
            arguments_truncated: false,
            result_preview: result.into(),
            result_truncated: truncated,
            result_unknown: unknown,
        })
    }

    fn apply_mcp(
        v: &mut TuiView,
        call_id: &str,
        summary: &str,
        display: tools::ToolDisplayData,
        finished: Option<(InvocationOutcome, &str)>,
    ) {
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: call_id.into(),
            name: "docs__search".into(),
            summary: summary.into(),
            display: Some(display.clone()),
        });
        if let Some((outcome, preview)) = finished {
            v.apply_event(&SessionEvent::ToolFinished {
                call_id: call_id.into(),
                name: "docs__search".into(),
                ok: outcome == InvocationOutcome::Succeeded,
                outcome,
                summary: String::new(),
                preview: preview.into(),
                preview_truncated: false,
                display: Some(display),
            });
        }
    }

    #[test]
    fn mcp_expand_then_update_keeps_fold_and_focus() {
        let mut v = TuiView::headless_for_test(80, 24);
        apply_mcp(
            &mut v,
            "c1",
            "MCP · docs / search · 执行中",
            mcp_display("", false, false),
            None,
        );
        let id = tool_id(&v, "c1");
        v.transcript.set_collapsed(id, false);
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(id));
        v.sync_scrollback();
        let scroll = v.scroll;
        apply_mcp(
            &mut v,
            "c1",
            "MCP · docs / search · 成功",
            mcp_display(r#"{"hits":[{"title":"中文"}]} "#, false, false),
            Some((InvocationOutcome::Succeeded, r#"{"hits":1}"#)),
        );
        match &v.transcript.entries()[0] {
            TranscriptEntry::Tool {
                id: card_id,
                collapsed: false,
                summary,
                display: Some(tools::ToolDisplayData::Mcp(mcp)),
                ..
            } => {
                assert_eq!(*card_id, id);
                assert_eq!(summary, "MCP · docs / search · 成功");
                assert!(mcp.result_preview.contains("hits"));
            }
            other => panic!("{other:?}"),
        }
        v.sync_scrollback();
        assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.scroll, scroll);
        assert!(painted_has(&v, "中文"));
        assert!(painted_has(&v, tools::MCP_REWIND_NOTE));
    }

    #[test]
    fn mcp_relayout_keeps_scroll_anchor_across_widths() {
        for width in [40_u16, 80, 120] {
            let mut v = TuiView::headless_for_test(width, 24);
            apply_mcp(
                &mut v,
                "c1",
                "MCP · docs / search · 成功",
                mcp_display("{\"hits\":1}", true, false),
                Some((InvocationOutcome::Succeeded, "{\"hits\":1}")),
            );
            let id = tool_id(&v, "c1");
            v.transcript.set_collapsed(id, false);
            v.focus = Focus::Scrollback;
            v.selection = Some(InteractionTarget::Member(id));
            v.sync_scrollback();
            let _ = v.draw();
            assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
            assert!(
                buffer_has(&v, "MCP") || painted_has(&v, "MCP"),
                "width {width} missing MCP header"
            );
        }
    }

    fn skill_display(body: &str) -> tools::ToolDisplayData {
        tools::ToolDisplayData::Skill(tools::SkillDisplay {
            version: 1,
            name: "review".into(),
            source: "project".into(),
            base_directory: "/repo/.nanobuild/skills/review".into(),
            args_preview: "src".into(),
            body_preview: body.into(),
            body_truncated: false,
        })
    }

    #[test]
    fn skill_expand_then_update_keeps_fold_and_focus() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ToolStarted {
            call_id: "c1".into(),
            name: "load_skill".into(),
            summary: "Skill review  loading".into(),
            display: Some(skill_display("")),
        });
        let id = tool_id(&v, "c1");
        v.transcript.set_collapsed(id, false);
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(id));
        v.sync_scrollback();
        let scroll = v.scroll;
        v.apply_event(&SessionEvent::ToolFinished {
            call_id: "c1".into(),
            name: "load_skill".into(),
            ok: true,
            outcome: InvocationOutcome::Succeeded,
            summary: String::new(),
            preview: "Check".into(),
            preview_truncated: false,
            display: Some(skill_display("Check the 中文 diff.")),
        });
        match &v.transcript.entries()[0] {
            TranscriptEntry::Tool {
                id: card_id,
                collapsed: false,
                summary,
                ..
            } => {
                assert_eq!(*card_id, id);
                assert_eq!(summary, "Skill review");
            }
            other => panic!("{other:?}"),
        }
        v.sync_scrollback();
        assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
        assert_eq!(v.focus, Focus::Scrollback);
        assert_eq!(v.scroll, scroll);
        assert!(painted_has(&v, "中文"));
    }

    #[test]
    fn skill_relayout_keeps_scroll_anchor_across_widths() {
        for width in [40_u16, 80, 120] {
            let mut v = TuiView::headless_for_test(width, 24);
            v.apply_event(&SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "load_skill".into(),
                summary: "Skill review".into(),
                display: Some(skill_display("preview")),
            });
            v.apply_event(&SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "load_skill".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: String::new(),
                preview: "preview".into(),
                preview_truncated: false,
                display: Some(skill_display("preview")),
            });
            let id = tool_id(&v, "c1");
            v.transcript.set_collapsed(id, false);
            v.focus = Focus::Scrollback;
            v.selection = Some(InteractionTarget::Member(id));
            v.sync_scrollback();
            let _ = v.draw();
            assert_eq!(v.selection, Some(InteractionTarget::Member(id)));
            assert!(
                buffer_has(&v, "Skill") || painted_has(&v, "Skill"),
                "width {width} missing Skill header"
            );
        }
    }

    #[test]
    fn user_skill_is_foldable_and_replace_items_clears_focus() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_skill_user("p1", "review", "/review src");
        v.apply_event(&SessionEvent::SkillInvocationUpdated {
            prompt_id: "p1".into(),
            phase: None,
            outcome: Some(InvocationOutcome::Succeeded),
            display: Some(protocol::SkillInvocationDisplay {
                version: 1,
                name: "review".into(),
                source: "project".into(),
                base_directory: "/repo".into(),
                original_input: "/review src".into(),
                args_preview: "src".into(),
                body_preview: "preview".into(),
                body_truncated: false,
            }),
            error: None,
        });
        let ids = v.transcript.interactive_ids();
        assert_eq!(ids.len(), 2);
        let skill_id = ids[1];
        v.focus = Focus::Scrollback;
        v.selection = Some(InteractionTarget::Member(skill_id));
        v.sync_scrollback();
        v.handle_crossterm(key_code(KeyCode::Right));
        match v.transcript.entry(skill_id) {
            Some(TranscriptEntry::Tool {
                collapsed: false, ..
            }) => {}
            other => panic!("{other:?}"),
        }
        v.replace_items(&[ConversationItem::User(protocol::UserItem {
            content: "body".into(),
            images: Vec::new(),
            prompt_index: Some(1),
            skill_invocation: Some(protocol::SkillInvocationDisplay {
                version: 1,
                name: "review".into(),
                source: "project".into(),
                base_directory: "/repo".into(),
                original_input: "/review src".into(),
                args_preview: "src".into(),
                body_preview: "preview".into(),
                body_truncated: false,
            }),
            created_at: None,
            interjection: false,
        })]);
        assert!(v.selection.is_none(), "rewind/replace must clear focus");
        assert!(v.anchor.is_none());
        assert_eq!(v.transcript.entries().len(), 2);
        let user = crate::tui::render::render_entry(&v.transcript.entries()[0], 80).join("\n");
        let skill = crate::tui::render::render_entry(&v.transcript.entries()[1], 80).join("\n");
        assert!(user.contains("/review src"), "{user}");
        assert!(skill.contains("Skill"), "{skill}");
        assert!(skill.contains("review"), "{skill}");
        assert!(!skill.contains("已加载"), "{skill}");
        assert!(!user.contains("body"), "{user}");
    }

    #[test]
    fn help_compact_footer_does_not_advertise_enter() {
        let mut v = TuiView::headless_for_test(40, 12);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess".into(),
            })),
            OverlayAck::Hosted
        );
        v.draw().unwrap();
        assert!(buffer_has(&v, "Esc"), "{}", v.test_backend());
        assert!(
            !buffer_has(&v, "Enter select"),
            "Help Enter is a no-op; compact footer must not name it\n{}",
            v.test_backend()
        );
        assert!(!buffer_has(&v, "Enter · Esc"), "{}", v.test_backend());
    }

    #[test]
    fn skills_compact_footer_says_run_not_select() {
        let mut v = TuiView::headless_for_test(40, 12);
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                items: vec![overlay_item(
                    overlay_skill(true, true),
                    SkillModalGroup::Project,
                )]
            })),
            OverlayAck::Hosted
        );
        v.draw().unwrap();
        assert!(
            !buffer_has(&v, "Enter select"),
            "Skills Enter runs a skill\n{}",
            v.test_backend()
        );
        assert!(
            buffer_has(&v, "Enter run") || buffer_has(&v, "Enter · Esc"),
            "{}",
            v.test_backend()
        );
    }

    #[test]
    fn toast_is_visible_over_resume_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        v.toast(
            "session operation in progress",
            Duration::from_secs(2),
            ToastKind::Info,
        );
        v.draw().unwrap();
        assert!(
            buffer_has(&v, "session operation in progress"),
            "toasts must paint above the resume overlay\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn modal_small_screen_keeps_content_and_exit_visible() {
        for (w, h) in [
            (20, 6),
            (40, 10),
            (40, 11),
            (40, 12),
            (80, 19),
            (80, 22),
            (80, 24),
            (100, 40),
        ] {
            for kind in 0..4 {
                let mut v = TuiView::headless_for_test(w, h);
                match kind {
                    0 => {
                        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                            session_id: "audit".into(),
                        }));
                    }
                    1 => {
                        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                            items: vec![overlay_item(
                                overlay_skill(true, true),
                                SkillModalGroup::Project,
                            )],
                        }));
                    }
                    2 => {
                        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] }));
                    }
                    _ => {
                        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
                            entries: (resume_entries()).to_vec(),
                        }));
                    }
                }
                v.draw().unwrap();
                assert!(
                    v.overlays.modal_chrome.search_bar_rect.is_some(),
                    "{kind} {w}x{h}\n{}",
                    v.test_backend()
                );
                assert!(
                    buffer_has(&v, "Esc"),
                    "{kind} {w}x{h}\n{}",
                    v.test_backend()
                );
                if kind != 2 {
                    assert!(!v.modal_row_hits.is_empty(), "{kind} {w}x{h}");
                }
                if kind == 0 && h == 24 {
                    assert!(v.modal_row_hits.len() >= 8);
                }
                if let (Some(popup), Some(search)) = (
                    v.overlays.modal_chrome.popup_area,
                    v.overlays.modal_chrome.search_bar_rect,
                ) {
                    for (_, rect, _) in &v.modal_row_hits {
                        assert!(
                            rect.y >= search.bottom(),
                            "list overlaps search {kind} {w}x{h} search={search:?} row={rect:?}\n{}",
                            v.test_backend()
                        );
                        assert!(
                            rect.bottom() < popup.bottom(),
                            "list overlaps footer/border {kind} {w}x{h} popup={popup:?} row={rect:?}\n{}",
                            v.test_backend()
                        );
                    }
                }
                v.handle_crossterm(key_code(KeyCode::Esc));
                assert!(!v.modal_is_open());
            }
        }
    }

    #[test]
    fn invisible_modal_blocks_actions_and_can_be_closed() {
        let mut v = TuiView::headless_for_test(19, 10);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Esc"));
        assert!(v.handle_crossterm(key_enter()).is_none());
        v.handle_crossterm(key_code(KeyCode::Esc));
        assert!(v.overlays.resume.is_none());
    }

    #[test]
    fn tiny_modal_swallows_wheel() {
        let mut v = TuiView::headless_for_test(19, 10);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_list.selected, 0);
        v.handle_wheel(1);
        assert_eq!(
            v.overlays.modal_list.selected,
            0,
            "fallback Esc/Resize overlay must ignore wheel\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn search_focus_owns_letters_and_enter_only_selects_results() {
        for kind in 0..3 {
            let mut v = TuiView::headless_for_test(100, 40);
            match kind {
                0 => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                        session_id: "audit".into(),
                    }));
                }
                1 => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                        items: vec![overlay_item(
                            overlay_skill(true, true),
                            SkillModalGroup::Project,
                        )],
                    }));
                }
                _ => {
                    v.overlay(OverlayCommand::Open(OverlayOpen::Mcps { servers: vec![] }));
                }
            }
            v.draw().unwrap();
            v.handle_crossterm(key_code(KeyCode::Up));
            if !v.overlays.modal_list.search_active {
                v.handle_crossterm(key('/'));
            }
            for ch in "hljr ".chars() {
                v.handle_crossterm(key(ch));
            }
            assert_eq!(v.overlays.modal_list.query, "hljr ");
            assert!(v.overlays.modal_list.collapsed.is_empty());
            assert!(v.handle_crossterm(key_enter()).is_none());
            assert!(!v.overlays.modal_list.search_active);
        }
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        v.handle_crossterm(key('/'));
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(v.overlays.resume.is_some());
        assert!(!v.overlays.modal_list.search_active);
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::ResumeSession(_))
        ));
        v.overlay(OverlayCommand::Open(OverlayOpen::Skills {
            items: vec![overlay_item(
                overlay_skill(true, true),
                SkillModalGroup::Project,
            )],
        }));
        v.handle_crossterm(key('/'));
        assert!(v.handle_crossterm(key_enter()).is_none());
        assert!(v.overlays.skills.is_some());
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(_))
        ));
    }

    #[test]
    fn long_search_and_rename_follow_edit_position() {
        let mut v = TuiView::headless_for_test(40, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (resume_entries()).to_vec(),
        }));
        v.handle_crossterm(Event::Paste("中".repeat(100)));
        v.handle_crossterm(key('Z'));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Z"));
        v.overlay(OverlayCommand::Close(OverlayKind::Resume));
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "中".repeat(100),
        }));
        v.handle_crossterm(key('Z'));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Z"));
        v.handle_crossterm(key_code(KeyCode::Home));
        v.handle_crossterm(key('A'));
        v.draw().unwrap();
        assert!(buffer_has(&v, "A"));
        assert!(!buffer_blob(&v).contains("Z"), "{}", v.test_backend());
        assert!(v.overlays.rename.as_ref().unwrap().buffer.ends_with('Z'));
    }

    #[test]
    fn wrapped_input_arrows_move_cursor_before_history() {
        let mut v = TuiView::headless_for_test(40, 24);
        v.set_input("old prompt");
        v.handle_crossterm(key_enter());
        let draft = "中文 👩‍💻 text ".repeat(10);
        v.set_input(&draft);
        v.draw().unwrap();
        let end = v.input.cursor();
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.input.buffer(), draft);
        assert!(v.input.cursor() < end);
        v.handle_crossterm(key_code(KeyCode::Down));
        assert_eq!(v.input.cursor(), end);
        v.handle_crossterm(key_code(KeyCode::Home));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.input.buffer(), "old prompt");
        v.handle_crossterm(key_code(KeyCode::Down));
        assert_eq!(v.input.buffer(), draft);
    }

    #[test]
    fn wrapped_input_down_from_last_row_loads_next_history() {
        let mut v = TuiView::headless_for_test(40, 24);
        let wrapped = "中文 👩‍💻 text ".repeat(10);
        v.set_input(&wrapped);
        v.handle_crossterm(key_enter());
        v.set_input("live draft");
        v.draw().unwrap();
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.input.buffer(), wrapped);
        v.handle_crossterm(key_code(KeyCode::Down));
        assert_eq!(
            v.input.buffer(),
            "live draft",
            "Down on the last visual row must leave the buffer for newer history\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn emoji_cursor_and_wrap_share_grapheme_widths() {
        for value in ["👩‍💻", "e\u{301}", "🇨🇳", "👍🏽", "中👩‍💻文"] {
            let layout = layout_input(value, value.len(), 40, 6, "", &[], None, &[]);
            assert_eq!(
                layout.cursor_col as usize,
                layout.lines[0].width(),
                "{value}"
            );
            let mut input = InputBox::default();
            input.set_text(value);
            input.move_left();
            assert!(value
                .grapheme_indices(true)
                .any(|(i, _)| i == input.cursor()));
            input.move_right();
            assert_eq!(input.cursor(), value.len());
        }
        let value = "👩‍💻👩‍💻";
        let layout = layout_input(value, value.len(), 6, 6, "", &[], None, &[]);
        assert_eq!(layout.lines.len(), 2, "full row reserves next-row caret");
        assert_eq!(layout.cursor_col, 2);
        assert_eq!(layout.cursor_row, 1);
    }

    #[test]
    fn resume_bottom_expand_clips_details_instead_of_inner_scroll() {
        let entries: Vec<_> = (0..30)
            .map(|i| picker_entry(&format!("/tmp/audit-{i}.jsonl"), &format!("Audit{i}"), "1h"))
            .collect();
        let mut v = TuiView::headless_for_test(80, 16);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: (entries).to_vec(),
        }));
        for _ in 0..40 {
            v.handle_crossterm(key_code(KeyCode::Down));
        }
        v.handle_crossterm(key_code(KeyCode::Right));
        v.draw().unwrap();
        assert_eq!(v.overlays.modal_list.selected, 29);
        assert!(buffer_has(&v, "Audit29"), "{}", v.test_backend());
        assert!(
            buffer_has(&v, "█"),
            "many leaves still have a thumb\n{}",
            v.test_backend()
        );
        let selected = v.overlays.modal_list.selected;
        v.handle_wheel(1);
        v.draw().unwrap();
        assert_eq!(
            v.overlays.modal_list.selected,
            selected,
            "wheel at the last session must not inner-scroll details\n{}",
            v.test_backend()
        );
        v.handle_crossterm(key_code(KeyCode::Left));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "Session:"), "{}", v.test_backend());
        assert!(buffer_has(&v, "Audit29"), "{}", v.test_backend());
    }

    #[test]
    fn short_model_card_pages_and_thumb_use_visible_height() {
        let mut overlay = sample_model_overlay();
        overlay.entries = (0..20)
            .map(|i| {
                let mut e = overlay.entries[0].clone();
                e.id = format!("model-{i}");
                e
            })
            .collect();
        let mut v = TuiView::headless_for_test(40, 10);
        v.overlay(OverlayCommand::Open(OverlayOpen::Model {
            current: overlay.current,
            entries: overlay.entries,
        }));
        v.draw().unwrap();
        let height = v.card_layout.as_ref().unwrap().body.height;
        assert_eq!(v.overlay_page_step(), height as i32);
        v.handle_crossterm(key_code(KeyCode::PageDown));
        v.draw().unwrap();
        assert_eq!(v.overlays.model.as_ref().unwrap().selected, height as usize);
        for _ in 0..30 {
            v.handle_crossterm(key_code(KeyCode::Down));
        }
        v.draw().unwrap();
        let body = v.card_layout.as_ref().unwrap().body;
        assert_eq!(
            v.test_backend().buffer()[(body.right() - 1, body.bottom() - 1)].symbol(),
            "█"
        );
    }

    #[test]
    fn narrow_queue_keeps_confirm_and_cancel_hints() {
        for width in [20, 40, 80] {
            let mut v = TuiView::headless_for_test(width, 24);
            seed_two_queued(&mut v);
            v.overlay(OverlayCommand::Open(OverlayOpen::Queue));
            v.draw().unwrap();
            assert!(buffer_has(&v, "Enter"), "{}", v.test_backend());
            assert!(buffer_has(&v, "Esc"), "{}", v.test_backend());
        }
    }

    fn footer_row(v: &TuiView) -> u16 {
        v.height
            .saturating_sub(1)
            .saturating_sub(outer_vpad(v.height))
    }

    fn user_row(v: &TuiView, needle: &str) -> u16 {
        find_row(v, needle).unwrap_or_else(|| {
            panic!("missing user row {needle:?}\n{}", v.test_backend());
        })
    }

    fn assistant_row(v: &TuiView, needle: &str) -> u16 {
        find_row(v, needle).unwrap_or_else(|| {
            panic!("missing assistant row {needle:?}\n{}", v.test_backend());
        })
    }

    fn first_blank_cell(v: &TuiView) -> (u16, u16) {
        let skip = [
            header_y(v),
            user_row(v, "user-body"),
            assistant_row(v, "assistant-body"),
            footer_row(v),
        ];
        let buf = v.test_backend().buffer();
        for y in 0..buf.area().height {
            if skip.contains(&y) {
                continue;
            }
            for x in 0..buf.area().width {
                if buf[(x, y)].symbol() == " " {
                    return (x, y);
                }
            }
        }
        panic!("no blank cell\n{}", v.test_backend());
    }

    fn assert_narrow_yn_footer(v: &TuiView, label: &str) {
        let footer = buffer_row(v, footer_row(v));
        assert!(
            footer.contains('y') && footer.contains("Esc"),
            "{label} width-20 footer must keep y/Esc, got {footer:?}\n{}",
            v.test_backend()
        );
        assert!(
            !footer.contains("Enter"),
            "{label} width-20 footer must not advertise Enter, got {footer:?}\n{}",
            v.test_backend()
        );
    }

    #[test]
    fn narrow_confirm_overlays_keep_y_not_enter() {
        let mut v = TuiView::headless_for_test(20, 24);
        v.set_permission_ask(Some(("bash", "echo hi")));
        v.draw().unwrap();
        assert_narrow_yn_footer(&v, "permission");

        let mut v = TuiView::headless_for_test(20, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
        v.draw().unwrap();
        assert_narrow_yn_footer(&v, "delete");

        let mut v = TuiView::headless_for_test(20, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::RewindConfirm {
            target: 2,
            preview: "latest turn".into(),
        }));
        v.draw().unwrap();
        assert_narrow_yn_footer(&v, "rewind");
    }

    #[test]
    fn dark_palette_background_covers_screen_modal_and_card() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.draw().unwrap();
        assert_eq!(
            v.test_backend().buffer()[(0, 0)].bg,
            rgb(super::super::BACKGROUND)
        );
        v.overlay(OverlayCommand::Open(OverlayOpen::Help {
            session_id: "audit".into(),
        }));
        v.draw().unwrap();
        let popup = v.overlays.modal_chrome.popup_area.unwrap();
        assert_eq!(
            v.test_backend().buffer()[(popup.x + 1, popup.y + 1)].bg,
            rgb(super::super::BACKGROUND)
        );
        v.overlay(OverlayCommand::Close(OverlayKind::Help));
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "name".into(),
        }));
        v.draw().unwrap();
        let card = v.card_layout.as_ref().unwrap();
        assert_eq!(
            v.test_backend().buffer()[(card.outer.x, card.outer.y)].bg,
            rgb(super::super::BACKGROUND)
        );
        v.overlay(OverlayCommand::Close(OverlayKind::Rename));
        v.draw().unwrap();
        let input = v.input_area;
        assert!(input.width > 0 && input.height > 0);
        assert_eq!(
            v.test_backend().buffer()[(input.x, input.y)].bg,
            rgb(super::super::BACKGROUND),
            "input chrome must use the dark background\n{}",
            v.test_backend()
        );
        let footer_y = v
            .height
            .saturating_sub(1)
            .saturating_sub(outer_vpad(v.height));
        assert_eq!(
            v.test_backend().buffer()[(input.x, footer_y)].bg,
            rgb(super::super::BACKGROUND),
            "footer must use the dark background\n{}",
            v.test_backend()
        );
    }
    #[test]
    fn ux_fix_permission_requires_visible_context() {
        for h in 1..=6 {
            let mut v = TuiView::headless_for_test(40, h);
            v.set_permission_ask(Some(("bash", "critical command context")));
            v.draw().unwrap();
            assert!(buffer_has(&v, "Resize"));
            for c in ['y', 'a', 'w', '1', '2', '3'] {
                assert!(v.handle_crossterm(key(c)).is_none());
            }
            assert!(v.handle_crossterm(key_enter()).is_none());
            assert!(permission_overlay::submit_index(&mut v, 0).is_none());
            assert!(
                matches!(v.handle_crossterm(key_code(KeyCode::Esc)),Some(InputEvent::Line(ref s)) if s=="n")
            );
            v.test_backend_mut().resize(80, 24);
            v.handle_crossterm(Event::Resize(80, 24));
            v.draw().unwrap();
            assert!(buffer_has(&v, "critical command context"));
            assert!(
                matches!(v.handle_crossterm(key_enter()),Some(InputEvent::Line(ref s)) if s=="y")
            );
        }
    }
    #[test]
    fn ux_fix_delete_reveals_selected_cancel() {
        let mut v = TuiView::headless_for_test(40, 9);
        v.overlay(OverlayCommand::Open(OverlayOpen::Delete));
        v.draw().unwrap();
        v.handle_crossterm(key_code(KeyCode::Down));
        v.draw().unwrap();
        assert!(buffer_has(&v, "Cancel"));
        assert!(v
            .card_layout
            .as_ref()
            .unwrap()
            .row_hits
            .iter()
            .any(|(i, _)| *i == 1));
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::DeleteCancel)
        ));
    }
    #[test]
    fn ux_fix_mcp_details_reach_last_tool_and_return() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Mcps {
            servers: vec![McpsOverlayRow {
                name: "server".into(),
                status: McpServerStatus::Ready,
                tool_count: 80,
                last_error: None,
                tools: (0..80).map(|i| format!("tool-{i:02}")).collect(),
            }],
        }));
        v.handle_crossterm(key_enter());
        v.draw().unwrap();
        for _ in 0..100 {
            v.handle_wheel(1);
            v.draw().unwrap();
        }
        assert!(buffer_has(&v, "tool-79"), "{}", v.test_backend());
        assert!(buffer_has(&v, "server"));
        for _ in 0..100 {
            v.handle_crossterm(key_code(KeyCode::PageUp));
            v.draw().unwrap();
        }
        assert!(buffer_has(&v, "tool-00"));
        v.test_backend_mut().resize(20, 6);
        v.handle_crossterm(Event::Resize(20, 6));
        v.draw().unwrap();
        for _ in 0..100 {
            v.handle_wheel(1);
            v.draw().unwrap();
        }
        assert!(buffer_has(&v, "tool-79"), "{}", v.test_backend());
    }
    #[test]
    fn ux_fix_resume_details_reach_last_line() {
        let mut e = picker_entry("/tmp/ux-missing.jsonl", "session", "1h");
        e.id = Some("LONGSESSION".repeat(20));
        let mut v = TuiView::headless_for_test(40, 10);
        v.overlay(OverlayCommand::Open(OverlayOpen::Resume {
            entries: ([e]).to_vec(),
        }));
        v.handle_crossterm(key_code(KeyCode::Right));
        v.draw().unwrap();
        for _ in 0..100 {
            v.handle_crossterm(key_code(KeyCode::PageDown));
            v.draw().unwrap();
        }
        assert!(v.overlays.modal_list.detail_scroll > 0);
        assert!(buffer_has(&v, "preview"), "{}", v.test_backend());
        assert!(buffer_has(&v, "session"));
        for _ in 0..100 {
            v.handle_wheel(-1);
            v.draw().unwrap();
        }
        assert_eq!(v.overlays.modal_list.detail_scroll, 0);
        v.test_backend_mut().resize(20, 6);
        v.handle_crossterm(Event::Resize(20, 6));
        v.draw().unwrap();
        for _ in 0..100 {
            v.handle_wheel(1);
            v.draw().unwrap();
        }
        assert!(buffer_has(&v, "preview"), "{}", v.test_backend());
    }
    #[test]
    fn ux_fix_scrollback_accepts_unicode_and_digits() {
        for text in ["你好123", "123", "👩‍💻"] {
            let mut v = TuiView::headless_for_test(80, 24);
            v.echo_user("previous");
            v.draw().unwrap();
            v.handle_crossterm(key_code(KeyCode::Tab));
            for c in text.chars() {
                v.handle_crossterm(key(c));
            }
            assert_eq!(v.input.buffer(), text);
            assert_eq!(v.focus, Focus::Input);
        }
    }
    #[test]
    fn ux_fix_rename_moves_and_deletes_whole_graphemes() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.overlay(OverlayCommand::Open(OverlayOpen::Rename {
            initial: "A👩‍💻B".into(),
        }));
        v.handle_crossterm(key_code(KeyCode::Left));
        v.handle_crossterm(key_code(KeyCode::Left));
        assert_eq!(v.overlays.rename.as_ref().unwrap().cursor, 1);
        v.handle_crossterm(key('X'));
        assert_eq!(v.overlays.rename.as_ref().unwrap().buffer, "AX👩‍💻B");
        v.handle_crossterm(key_code(KeyCode::Delete));
        assert_eq!(v.overlays.rename.as_ref().unwrap().buffer, "AXB");
    }
    #[tokio::test]
    async fn ux_fix_status_copies_untruncated_value() {
        let value = format!("{}TAIL-ID", "prefix/".repeat(30));
        let mut v = TuiView::headless_for_test(40, 24);
        let clipboard = MemoryClipboard::new();
        v.set_clipboard(clipboard.clone());
        v.overlay(OverlayCommand::Open(OverlayOpen::Status {
            lines: vec![("Session".into(), value.clone())],
        }));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "TAIL-ID"));
        v.handle_crossterm(key_enter());
        wait_clipboard(&mut v, &clipboard, 1).await;
        assert_eq!(clipboard.texts(), vec![value]);
        assert!(v.overlays.status.is_some());
    }

    #[test]
    fn paint_toast_info_uses_branch() {
        let line = paint_toast("Copied selection", ToastKind::Info);
        assert_eq!(line.spans.len(), 1);
        assert_eq!(line.spans[0].content.as_ref(), "Copied selection");
        assert_fg_only(&line.spans[0], BRANCH);
    }

    #[test]
    fn paint_toast_danger_uses_failed() {
        let line = paint_toast("rewind cannot be stopped", ToastKind::Danger);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], FAILED);
    }

    #[test]
    fn paint_toast_always_approve_on_uses_failed() {
        let line = paint_toast(
            "\u{26A0} Always-approve ON: all tool actions auto-run",
            ToastKind::Danger,
        );
        assert_fg_only(span_containing(&line, "Always-approve"), FAILED);
        assert_fg_only(&line.spans[0], FAILED);
    }

    #[test]
    fn paint_toast_accept_edits_on_uses_writing() {
        let line = paint_toast(
            "\u{26A0} Accept-edits ON: file edits auto-run",
            ToastKind::Permission,
        );
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], WRITING);
    }

    #[test]
    fn paint_toast_permission_off_uses_branch() {
        let line = paint_toast("\u{2713} Always-approve: off", ToastKind::Info);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], BRANCH);
    }

    #[test]
    fn paint_toast_truncated_keeps_kind() {
        let line = paint_toast("\u{26A0} Always-appr\u{2026}", ToastKind::Danger);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], FAILED);
        assert_eq!(
            line.spans[0].content.as_ref(),
            "\u{26A0} Always-appr\u{2026}"
        );
    }

    #[test]
    fn toast_paints_kind_colors() {
        let mut v = TuiView::headless_for_test(80, 24);

        v.toast("Copied selection", Duration::from_secs(2), ToastKind::Info);
        v.draw().unwrap();
        let y = find_row(&v, "Copied selection").expect("info toast");
        assert_eq!(fg_of_text(&v, y, "Copied selection"), rgb(BRANCH));

        v.toast(
            "rewind cannot be stopped",
            Duration::from_secs(2),
            ToastKind::Danger,
        );
        v.draw().unwrap();
        let y = find_row(&v, "rewind cannot be stopped").expect("danger toast");
        assert_eq!(fg_of_text(&v, y, "rewind cannot be stopped"), rgb(FAILED));

        v.toast(
            "\u{26A0} Accept-edits ON: file edits auto-run",
            Duration::from_secs(2),
            ToastKind::Permission,
        );
        v.draw().unwrap();
        let y = find_row(&v, "Accept-edits").expect("permission toast");
        assert_eq!(fg_of_text(&v, y, "Accept-edits"), rgb(WRITING));

        v.apply_event(&SessionEvent::Notice {
            text: "skipped binary: bin.dat".into(),
        });
        v.draw().unwrap();
        let y = find_row(&v, "skipped binary: bin.dat").expect("notice toast");
        assert_eq!(fg_of_text(&v, y, "skipped binary: bin.dat"), rgb(BRANCH));

        v.toast(
            "\u{26A0} Always-approve ON: all tool actions auto-run",
            Duration::from_secs(2),
            ToastKind::Danger,
        );
        v.draw().unwrap();
        let y = find_row(&v, "Always-approve ON").expect("always-approve on");
        assert_eq!(fg_of_text(&v, y, "Always-approve ON"), rgb(FAILED));

        v.toast(
            "\u{2713} Always-approve: off",
            Duration::from_secs(2),
            ToastKind::Info,
        );
        v.draw().unwrap();
        let y = find_row(&v, "Always-approve: off").expect("always-approve off");
        assert_eq!(fg_of_text(&v, y, "Always-approve: off"), rgb(BRANCH));
    }

    fn cursor_cell_after(v: &TuiView, needle: &str) -> (Color, Color) {
        let y = find_row(v, needle).expect(needle);
        let buf = v.test_backend().buffer();
        let mut assembled = String::new();
        let mut starts = Vec::new();
        for x in 0..buf.area().width {
            let symbol = buf[(x, y)].symbol();
            if symbol.is_empty() {
                continue;
            }
            starts.push((assembled.len(), x));
            assembled.push_str(symbol);
        }
        let byte_at = assembled.find(needle).expect(needle) + needle.len();
        let x = starts
            .iter()
            .find(|(start, _)| *start == byte_at)
            .or_else(|| starts.iter().find(|(start, _)| *start >= byte_at))
            .map(|(_, x)| *x)
            .expect("column after needle");
        (buf[(x, y)].fg, buf[(x, y)].bg)
    }

    #[test]
    fn streaming_cursor_pulse_peaks_at_half_period() {
        let trough = (
            blend_channel(BACKGROUND.0, RUNNING.0, 15, 100),
            blend_channel(BACKGROUND.1, RUNNING.1, 15, 100),
            blend_channel(BACKGROUND.2, RUNNING.2, 15, 100),
        );
        assert_eq!(cursor_pulse_bg(ThemePreference::Oscura, 0), rgb(trough));
        let peak = (
            blend_channel(BACKGROUND.0, RUNNING.0, 55, 100),
            blend_channel(BACKGROUND.1, RUNNING.1, 55, 100),
            blend_channel(BACKGROUND.2, RUNNING.2, 55, 100),
        );
        let at_eight = cursor_pulse_bg(ThemePreference::Oscura, 8);
        let dist_peak = {
            let Color::Rgb(r, g, b) = at_eight else {
                panic!("{at_eight:?}")
            };
            (r as i32 - peak.0 as i32).abs()
                + (g as i32 - peak.1 as i32).abs()
                + (b as i32 - peak.2 as i32).abs()
        };
        let dist_trough = {
            let Color::Rgb(r, g, b) = at_eight else {
                panic!("{at_eight:?}")
            };
            (r as i32 - trough.0 as i32).abs()
                + (g as i32 - trough.1 as i32).abs()
                + (b as i32 - trough.2 as i32).abs()
        };
        assert!(
            dist_peak < dist_trough,
            "tick 8 should sit near the peak: {at_eight:?}"
        );
    }

    #[test]
    fn streaming_cursor_paints_while_responding() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TextDelta { text: "Hi".into() });
        v.draw().unwrap();
        let (fg, bg) = cursor_cell_after(&v, "Hi");
        assert_eq!(fg, rgb(FG));
        assert_ne!(bg, Color::Reset);
        assert_ne!(bg, rgb(BG_RESET.unwrap_or(BACKGROUND)));

        v.apply_event(&SessionEvent::TurnEnded {
            prompt_id: "1".into(),
            outcome: shell::TurnOutcome::Completed {
                final_text: "Hi".into(),
            },
        });
        v.draw().unwrap();
        let (fg, bg) = cursor_cell_after(&v, "Hi");
        assert_eq!(fg, rgb(FG));
        assert!(
            bg == Color::Reset || bg == rgb(BG_RESET.unwrap_or(BACKGROUND)),
            "caret bg must clear after TurnEnded: {bg:?}"
        );
    }

    #[test]
    fn thought_does_not_paint_streaming_cursor() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::ReasoningDelta {
            text: "plan".into(),
        });
        v.draw().unwrap();
        assert!(
            find_row(&v, "Thinking").is_some() || buffer_has(&v, "Thinking"),
            "thought header should paint\n{}",
            v.test_backend()
        );
        let buf = v.test_backend().buffer();
        for y in 0..buf.area().height {
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                if cell.symbol() == " " {
                    assert!(
                        cell.bg == Color::Reset || cell.bg == rgb(BG_RESET.unwrap_or(BACKGROUND)),
                        "thought must not wash a caret cell at ({x},{y}): {:?}",
                        cell.bg
                    );
                }
            }
        }
    }

    #[test]
    fn settings_terminal_theme_resets_bg_and_body_fg() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.echo_user("user-body");
        v.apply_event(&SessionEvent::TextDelta {
            text: "assistant-body".into(),
        });
        v.set_permission_mode(true, false);
        v.set_theme(ThemePreference::Terminal);
        v.tick(Instant::now());

        assert_eq!(
            fg_of_text(&v, user_row(&v, "user-body"), "user-body"),
            rgb(FG)
        );
        assert_eq!(
            fg_of_text(&v, assistant_row(&v, "assistant-body"), "assistant-body"),
            Color::Reset
        );
        assert_eq!(
            fg_of_text(&v, footer_row(&v), "always-approve"),
            rgb(FAILED)
        );
        let blank = first_blank_cell(&v);
        assert_eq!(v.test_backend().buffer()[blank].bg, Color::Reset);

        v.set_theme(ThemePreference::Oscura);
        v.tick(Instant::now());
        assert_eq!(v.test_backend().buffer()[blank].bg, rgb(BACKGROUND));
        assert_eq!(
            fg_of_text(&v, assistant_row(&v, "assistant-body"), "assistant-body"),
            rgb(FG)
        );
    }

    #[test]
    fn paint_footer_always_approve_uses_failed() {
        let line = paint_footer("instruct_model · always-approve", true, false);
        assert_fg_only(span_containing(&line, "always-approve"), FAILED);
        assert_fg_only(span_containing(&line, "instruct_model"), DIM);
        assert_fg_only(span_containing(&line, " · "), DIM);
        let both = paint_footer("instruct_model · always-approve", true, true);
        assert_fg_only(span_containing(&both, "always-approve"), FAILED);
    }

    #[test]
    fn paint_footer_accept_edits_uses_writing() {
        let line = paint_footer("instruct_model · accept-edits", false, true);
        assert_fg_only(span_containing(&line, "accept-edits"), WRITING);
        assert_fg_only(span_containing(&line, "instruct_model"), DIM);
        assert_fg_only(span_containing(&line, " · "), DIM);
    }

    #[test]
    fn paint_footer_default_stays_dim() {
        let line = paint_footer("model · default", false, false);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], DIM);
        assert_eq!(line.spans[0].content.as_ref(), "model · default");
    }

    #[test]
    fn paint_footer_queued_and_steer_stay_dim() {
        let line = paint_footer("model · accept-edits · steer · queued 2", false, true);
        assert_fg_only(span_containing(&line, "accept-edits"), WRITING);
        assert_fg_only(span_containing(&line, "model"), DIM);
        assert_fg_only(span_containing(&line, "steer"), DIM);
        assert_fg_only(span_containing(&line, "queued 2"), DIM);
    }

    #[test]
    fn paint_footer_hint_prefix_keeps_mode_color() {
        let line = paint_footer("Enter submit · Esc · Tab · always-approve", true, false);
        assert_fg_only(span_containing(&line, "always-approve"), FAILED);
        assert_fg_only(span_containing(&line, "Enter submit"), DIM);
        assert_fg_only(span_containing(&line, "Tab"), DIM);
    }

    #[test]
    fn paint_footer_truncated_mode_keeps_accent() {
        let line = paint_footer("always-appr\u{2026}", true, false);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], FAILED);
        assert_eq!(line.spans[0].content.as_ref(), "always-appr\u{2026}");
    }

    #[test]
    fn paint_footer_prefix_without_ellipsis_stays_dim() {
        let line = paint_footer("hint · always", true, false);
        assert_eq!(line.spans.len(), 1);
        assert_fg_only(&line.spans[0], DIM);
        assert_eq!(line.spans[0].content.as_ref(), "hint · always");
    }

    #[test]
    fn ux_fix_footer_preserves_approval_mode() {
        let mut v = TuiView::headless_for_test(40, 24);
        v.set_model(&"model-name-".repeat(8));
        v.set_permission_mode(true, false);
        v.draw().unwrap();
        assert!(buffer_has(&v, "always-approve"));
        v.set_permission_mode(false, true);
        v.draw().unwrap();
        assert!(buffer_has(&v, "accept-edits"));
    }

    #[test]
    fn footer_paints_permission_mode_colors() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_model("instruct_model");

        v.set_permission_mode(true, false);
        v.draw().unwrap();
        let y = find_row(&v, "always-approve").expect("always-approve footer");
        assert_eq!(fg_of_text(&v, y, "always-approve"), rgb(FAILED));
        assert_eq!(fg_of_text(&v, y, "instruct_model"), rgb(DIM));

        v.set_permission_mode(false, true);
        v.draw().unwrap();
        let y = find_row(&v, "accept-edits").expect("accept-edits footer");
        assert_eq!(fg_of_text(&v, y, "accept-edits"), rgb(WRITING));
        assert_eq!(fg_of_text(&v, y, "instruct_model"), rgb(DIM));

        v.set_permission_mode(false, false);
        v.draw().unwrap();
        let y = find_row(&v, "instruct_model · default").expect("default footer");
        assert_eq!(fg_of_text(&v, y, "default"), rgb(DIM));
        assert_eq!(fg_of_text(&v, y, "instruct_model"), rgb(DIM));
    }

    #[test]
    fn shift_tab_emits_cycle_permission_for_all_encodings() {
        let encodings = [
            key_code(KeyCode::BackTab),
            key_mod(KeyCode::BackTab, KeyModifiers::SHIFT),
            key_mod(KeyCode::Tab, KeyModifiers::SHIFT),
        ];
        for event in encodings {
            let mut v = TuiView::headless_for_test(80, 12);
            assert!(
                matches!(
                    v.handle_crossterm(event.clone()),
                    Some(InputEvent::CyclePermission)
                ),
                "Shift+Tab ({event:?}) must cycle permission mode"
            );
            assert_eq!(v.focus, Focus::Input);
            assert!(
                v.handle_crossterm(key_code(KeyCode::Tab)).is_none(),
                "plain Tab must still enter scrollback"
            );
            assert_eq!(v.focus, Focus::Scrollback);
            assert!(
                matches!(v.handle_crossterm(event), Some(InputEvent::CyclePermission)),
                "Shift+Tab from scrollback must still cycle"
            );
        }
    }

    #[test]
    fn shift_tab_does_not_cycle_while_slash_mention_or_help_owns_keys() {
        let mut slash = TuiView::headless_for_test(80, 16);
        slash.handle_crossterm(key('/'));
        assert!(slash.slash_card_open());
        assert!(
            slash.handle_crossterm(key_code(KeyCode::BackTab)).is_none(),
            "Shift+Tab must not cycle while the slash card is open"
        );
        assert_eq!(slash.input.buffer(), "/");

        let mut mention = TuiView::headless_for_test(80, 16);
        mention.handle_crossterm(key('@'));
        assert!(mention.mention_card_open());
        assert!(
            mention
                .handle_crossterm(key_mod(KeyCode::Tab, KeyModifiers::SHIFT))
                .is_none(),
            "Shift+Tab must not cycle while @ mentions are open"
        );

        let mut help = TuiView::headless_for_test(80, 16);
        assert_eq!(
            help.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        assert!(
            help.handle_crossterm(key_code(KeyCode::BackTab)).is_none(),
            "Shift+Tab must not cycle while Help is open"
        );
    }
    #[test]
    fn ux_fix_vertical_motion_keeps_desired_column() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_input("abcdefgh\nx\nabcdefgh");
        v.handle_crossterm(key_code(KeyCode::Up));
        v.handle_crossterm(key_code(KeyCode::Up));
        assert_eq!(v.input.cursor(), 8);
        v.handle_crossterm(key_code(KeyCode::Left));
        v.handle_crossterm(key_code(KeyCode::Down));
        v.handle_crossterm(key_code(KeyCode::Down));
        assert_eq!(v.input.cursor(), 18);
    }

    #[test]
    fn todo_list_paints_above_the_composer_and_ignores_clicks() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: vec![tools::TodoItem {
                id: "a".into(),
                content: "read registry".into(),
                status: tools::TodoStatus::Pending,
            }],
            prompt_text: "- [pending] a: read registry\n".into(),
            generation: 1,
        });
        v.draw().unwrap();
        assert!(buffer_has(&v, "read registry"));
        let y = (0..v.height)
            .find(|y| buffer_row(&v, *y).contains("read registry"))
            .unwrap();
        v.handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(v.focus, Focus::Input));
        assert!(v.selection.is_none());
        assert!(v.text_selection.is_none());
        v.replace_items(&[]);
        assert_eq!(v.todos.len(), 1);
        v.clear_todos();
        v.draw().unwrap();
        assert!(!buffer_has(&v, "read registry"));
    }

    #[test]
    fn todo_list_wheel_scrolls_past_the_fifth_task() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: (0..7)
                .map(|idx| tools::TodoItem {
                    id: idx.to_string(),
                    content: format!("task {idx}"),
                    status: tools::TodoStatus::Pending,
                })
                .collect(),
            prompt_text: String::new(),
            generation: 1,
        });
        v.draw().unwrap();
        assert!(buffer_has(&v, "task 0"));
        assert!(!buffer_has(&v, "task 5"));
        let y = (0..v.height)
            .find(|y| buffer_row(&v, *y).contains("task 0"))
            .unwrap();
        v.handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 4,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "task 0"));
        assert!(buffer_has(&v, "task 5"));
        assert!(!buffer_has(&v, "task 6"));
    }

    #[test]
    fn todo_list_ctrl_t_hides_and_shows_the_card() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_input("draft");
        v.apply_event(&SessionEvent::TodosUpdated {
            items: (0..7)
                .map(|idx| tools::TodoItem {
                    id: idx.to_string(),
                    content: format!("task {idx}"),
                    status: tools::TodoStatus::Pending,
                })
                .collect(),
            prompt_text: String::new(),
            generation: 1,
        });
        v.draw().unwrap();
        let y = (0..v.height)
            .find(|y| buffer_row(&v, *y).contains("task 0"))
            .unwrap();
        v.handle_crossterm(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 4,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
        v.draw().unwrap();
        assert!(buffer_has(&v, "task 5"));

        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL))
            .is_none());
        assert_eq!(v.input.buffer(), "draft");
        assert!(matches!(v.focus, Focus::Input));
        v.draw().unwrap();
        assert!(!buffer_has(&v, "task 5"), "{}", v.test_backend());
        assert_eq!(v.todo_list_area.height, 0);
        assert_eq!(v.todos.len(), 7);
        assert!(v.todo_hidden);

        v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
        v.draw().unwrap();
        assert!(buffer_has(&v, "task 5"));
        assert!(!buffer_has(&v, "task 0"));
        assert!(!v.todo_hidden);
        assert_eq!(v.input.buffer(), "draft");

        v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
        v.apply_event(&SessionEvent::TodosUpdated {
            items: vec![tools::TodoItem {
                id: "later".into(),
                content: "arrived hidden".into(),
                status: tools::TodoStatus::Pending,
            }],
            prompt_text: String::new(),
            generation: 2,
        });
        v.draw().unwrap();
        assert!(!buffer_has(&v, "arrived hidden"), "{}", v.test_backend());
        assert!(v.todo_hidden);

        v.clear_todos();
        v.apply_event(&SessionEvent::TodosUpdated {
            items: vec![tools::TodoItem {
                id: "fresh".into(),
                content: "after clear".into(),
                status: tools::TodoStatus::Pending,
            }],
            prompt_text: String::new(),
            generation: 1,
        });
        v.draw().unwrap();
        assert!(!buffer_has(&v, "after clear"), "{}", v.test_backend());

        v.handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL));
        v.draw().unwrap();
        assert!(buffer_has(&v, "after clear"));

        v.handle_crossterm(key_code(KeyCode::Tab));
        assert!(matches!(v.focus, Focus::Scrollback));
        assert!(v
            .handle_crossterm(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL))
            .is_none());
        assert!(matches!(v.focus, Focus::Scrollback));
        assert_eq!(v.input.buffer(), "draft");
        v.draw().unwrap();
        assert!(!buffer_has(&v, "after clear"));

        let help = crate::tui::slash::help_overlay_rows("s");
        let ctrl_t = help
            .iter()
            .find(|row| row.label == "Ctrl+T")
            .expect("Ctrl+T help row");
        assert_eq!(ctrl_t.detail, "hide or show the todo list");
    }

    #[test]
    fn older_todo_snapshot_does_not_replace_a_newer_list() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: vec![tools::TodoItem {
                id: "b".into(),
                content: "new".into(),
                status: tools::TodoStatus::Pending,
            }],
            prompt_text: "- [pending] b: new\n".into(),
            generation: 2,
        });
        v.apply_event(&SessionEvent::TodosUpdated {
            items: vec![tools::TodoItem {
                id: "a".into(),
                content: "old".into(),
                status: tools::TodoStatus::Pending,
            }],
            prompt_text: "- [pending] a: old\n".into(),
            generation: 1,
        });
        assert_eq!(v.todos.len(), 1);
        assert_eq!(v.todos[0].id, "b");
    }

    #[test]
    fn help_modal_click_over_the_todo_band_reaches_the_modal() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TodosUpdated {
            items: vec![tools::TodoItem {
                id: "a".into(),
                content: "read registry".into(),
                status: tools::TodoStatus::Pending,
            }],
            prompt_text: "- [pending] a: read registry\n".into(),
            generation: 1,
        });
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "sess-1".into(),
            })),
            OverlayAck::Hosted
        );
        v.draw().unwrap();
        assert!(
            v.todo_list_area.height > 0,
            "todo band must be painted\n{}",
            v.test_backend()
        );
        let popup = v.overlays.modal_chrome.popup_area.expect("help chrome");
        assert!(buffer_has(&v, "Help"), "{}", v.test_backend());
        let band = v.todo_list_area;
        let mut hit = None;
        for row in band.y..band.bottom() {
            for col in band.x..band.right() {
                let pos = Position::new(col, row);
                if band.contains(pos) && popup.contains(pos) {
                    hit = Some((col, row));
                    break;
                }
            }
            if hit.is_some() {
                break;
            }
        }
        let (col, row) = hit.expect("help popup must cover the todo band");
        assert!(!v.modal_pointer_capture);
        assert!(v.handle_crossterm(mouse_down(col, row)).is_none());
        assert!(
            v.modal_pointer_capture,
            "a click inside both the todo band and the help popup must reach handle_modal_click"
        );
    }

    fn tiny_png() -> Vec<u8> {
        vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 224, 81,
            178, 0, 0, 0, 164, 0, 103, 152, 208, 224, 152, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ]
    }

    fn ctrl_v_key() -> Event {
        Event::Key(KeyEvent::new(
            KeyCode::Char('V'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ))
    }

    async fn view_with_image_store() -> (TuiView, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let chat = chat::ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .expect("chat");
        let store = chat.image_store().expect("shared image store");
        let mut view = TuiView::headless_for_test(80, 24);
        view.install_session_image_store("sess-clip", Some(store));
        (view, dir)
    }

    async fn tick_until_paste_settled(v: &mut TuiView) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            v.tick(Instant::now());
            if v.paste_in_flight == 0 {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for clipboard paste\n{}",
                    v.test_backend()
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_until_clipboard_started(clipboard: &GatedImageClipboard) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !clipboard.started() {
            if Instant::now() >= deadline {
                panic!("clipboard read did not start");
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn ctrl_v_inserts_clipboard_image_chip() {
        let (mut v, _dir) = view_with_image_store().await;
        let clipboard = FakeImageClipboard::png(tiny_png());
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        v.input.insert('/');
        assert!(v.input.overlay_open());

        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        tick_until_paste_settled(&mut v).await;

        assert_eq!(v.input.buffer(), "/[Image: clipboard]");
        assert_eq!(v.input.image_spans().len(), 1);
        assert!(!v.input.overlay_open());
        assert!(v.toast.is_none());
        match &v.input.image_spans()[0].image {
            protocol::ImageRef::Path { path } => {
                let stored = std::fs::read(path).expect("stored clipboard image");
                assert!(stored.starts_with(&[0x89, b'P', b'N', b'G']));
            }
            protocol::ImageRef::Url { url } => panic!("clipboard chip must be a path, got {url}"),
        }
    }

    #[tokio::test]
    async fn ctrl_v_no_image_keeps_text_and_toasts() {
        let (mut v, _dir) = view_with_image_store().await;
        v.set_input("stay");
        v.set_clipboard(FakeImageClipboard::none());
        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        tick_until_paste_settled(&mut v).await;

        assert_eq!(v.input.buffer(), "stay");
        assert!(v.input.image_spans().is_empty());
        assert!(
            buffer_has(&v, "clipboard has no image"),
            "missing toast\n{}",
            v.test_backend()
        );
    }

    #[tokio::test]
    async fn modal_swallows_clipboard_image_paste() {
        let (mut v, _dir) = view_with_image_store().await;
        v.set_clipboard(FakeImageClipboard::png(tiny_png()));
        v.input.insert_str("keep");
        assert_eq!(
            v.overlay(OverlayCommand::Open(OverlayOpen::Help {
                session_id: "s".into(),
            })),
            OverlayAck::Hosted
        );

        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        tick_until_paste_settled(&mut v).await;

        assert_eq!(v.input.buffer(), "keep");
        assert!(v.input.image_spans().is_empty());
        assert!(v.toast.is_none());
        assert!(v.overlay_open(OverlayKind::Help));
        assert_eq!(v.paste_in_flight, 0);
    }

    #[tokio::test]
    async fn oversize_file_list_fails_without_unbounded_decode() {
        let (mut v, dir) = view_with_image_store().await;
        let path = dir.path().join("huge.png");
        std::fs::write(&path, &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
            .expect("png magic");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("reopen huge file");
        file.set_len((protocol::MAX_RAW_IMAGE_BYTES as u64).saturating_add(1))
            .expect("set oversize length");
        drop(file);
        v.set_input("keep");
        v.set_clipboard(FakeImageClipboard::file(path));

        let started = Instant::now();
        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        tick_until_paste_settled(&mut v).await;

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "oversize file must fail from the raw cap, not a full decode"
        );
        assert_eq!(v.input.buffer(), "keep");
        assert!(v.input.image_spans().is_empty());
        assert!(
            buffer_has(&v, "image is too large"),
            "missing cap toast\n{}",
            v.test_backend()
        );
        assert!(
            !buffer_has(&v, "invalid image data"),
            "oversize file was decoded\n{}",
            v.test_backend()
        );
    }

    #[tokio::test]
    async fn clipboard_and_tool_share_session_image_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let chat = chat::ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .expect("chat");
        let (sampler, _probe) = sampler::scripted_handle(Vec::new());
        let handle = shell::AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            agent::AgentDefinition::builtin(),
            sampler,
            chat,
            Arc::new(tools::AtomicPermission::deny_by_default()),
            shell::SessionWiring::new(protocol::ProviderScope::new(
                protocol::ApiBackend::ChatCompletions,
                "test",
                "grok-4",
            )),
        );
        let tool_store = handle.image_store().expect("tool store");
        let again = handle.image_store().expect("cached store");
        assert!(Arc::ptr_eq(&tool_store, &again));

        let mut v = TuiView::headless_for_test(80, 24);
        crate::session_ui::bind_view_session_images(&mut v, &handle);
        let bound = v.image_store.clone().expect("view store");
        assert!(
            Arc::ptr_eq(&tool_store, &bound),
            "clipboard paste must use SessionHandle's shared store"
        );

        v.set_clipboard(FakeImageClipboard::png(tiny_png()));
        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        tick_until_paste_settled(&mut v).await;
        assert_eq!(v.input.image_spans().len(), 1);

        let fitted = protocol::fit_image(&tiny_png()).expect("tiny png");
        let tool_path =
            tools::ImageStore::store_fitted(tool_store.as_ref(), &fitted).expect("tool write");
        assert_eq!(
            tool_path.parent().map(|path| path.to_path_buf()),
            Some(chat::image_dir_for(&handle.session_path()))
        );

        let filler = tool_path.parent().expect("image dir").join("filler.bin");
        let file = std::fs::File::create(&filler).expect("filler");
        file.set_len(256 * 1024 * 1024).expect("fill quota");
        drop(file);

        v.set_clipboard(FakeImageClipboard::png(tiny_png()));
        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        tick_until_paste_settled(&mut v).await;
        assert_eq!(v.input.image_spans().len(), 1);
        assert!(
            buffer_has(&v, "image storage full"),
            "paste must observe the shared quota\n{}",
            v.test_backend()
        );
        let tool_error = tool_store.store(&fitted).expect_err("quota");
        assert_eq!(tool_error, "image storage full");
    }

    #[tokio::test]
    async fn stale_generation_discards_clipboard_paste() {
        let (mut v, _dir) = view_with_image_store().await;
        let clipboard = GatedImageClipboard::png(tiny_png());
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        wait_until_clipboard_started(&clipboard).await;
        v.set_input("next target");
        clipboard.release();
        tick_until_paste_settled(&mut v).await;
        assert_eq!(v.input.buffer(), "next target");
        assert!(v.input.image_spans().is_empty());
        assert!(v.toast.is_none());

        let clipboard = GatedImageClipboard::png(tiny_png());
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        v.set_input("session target");
        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        wait_until_clipboard_started(&clipboard).await;
        let store = v.image_store.clone();
        v.install_session_image_store("other-session", store);
        clipboard.release();
        tick_until_paste_settled(&mut v).await;
        assert_eq!(v.input.buffer(), "session target");
        assert!(v.input.image_spans().is_empty());
        assert!(v.toast.is_none());
    }

    #[tokio::test]
    async fn ctrl_enter_continuation_discards_late_clipboard_paste() {
        use crate::ui::SessionView;

        let (mut v, _dir) = view_with_image_store().await;
        let clipboard = GatedImageClipboard::png(tiny_png());
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        wait_until_clipboard_started(&clipboard).await;
        for ch in "note\\".chars() {
            v.handle_crossterm(key(ch));
        }
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some(InputEvent::SteerSubmit)
        ));
        assert!(v.take_input_submission().is_none());
        clipboard.release();
        tick_until_paste_settled(&mut v).await;
        assert_eq!(v.input.buffer(), "");
        assert!(
            v.input.image_spans().is_empty(),
            "a paste started before Ctrl+Enter must not land in the continuation draft"
        );
        assert!(v.toast.is_none());
        match v.handle_crossterm(key_enter()) {
            Some(InputEvent::Line(text)) => {
                assert!(text.contains("note"), "{text}");
                assert!(!text.contains("[Image:"), "{text}");
            }
            other => panic!("parked continuation should submit on plain Enter: {other:?}"),
        }
    }

    #[tokio::test]
    async fn replaced_composer_discards_inflight_clipboard_paste() {
        let (mut v, _dir) = view_with_image_store().await;
        v.input.insert_str("draft");
        let clipboard = GatedImageClipboard::png(tiny_png());
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        wait_until_clipboard_started(&clipboard).await;
        assert!(v
            .handle_crossterm(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE
            )))
            .is_some());
        clipboard.release();
        tick_until_paste_settled(&mut v).await;
        assert_eq!(v.input.buffer(), "");
        assert!(v.input.image_spans().is_empty());
        assert!(v.toast.is_none());

        v.input.remember("older".into());
        let clipboard = GatedImageClipboard::png(tiny_png());
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        wait_until_clipboard_started(&clipboard).await;
        assert!(v
            .handle_crossterm(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)))
            .is_none());
        clipboard.release();
        tick_until_paste_settled(&mut v).await;
        assert_eq!(v.input.buffer(), "older");
        assert!(v.input.image_spans().is_empty());
        assert!(v.toast.is_none());
    }

    #[tokio::test]
    async fn clipboard_read_timeout_does_not_store() {
        let (mut v, dir) = view_with_image_store().await;
        let clipboard = GatedImageClipboard::png(tiny_png());
        v.set_clipboard(Arc::clone(&clipboard) as Arc<dyn Clipboard>);
        struct ReleaseGate<'a>(&'a GatedImageClipboard);
        impl Drop for ReleaseGate<'_> {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let _guard = ReleaseGate(clipboard.as_ref());

        assert!(v.handle_crossterm(ctrl_v_key()).is_none());
        tick_until_paste_settled(&mut v).await;

        assert!(v.input.image_spans().is_empty());
        assert!(
            buffer_has(&v, "clipboard timeout"),
            "timed-out read must toast\n{}",
            v.test_backend()
        );
        assert!(
            image_dir_entries(dir.path()).is_empty(),
            "timeout must not store"
        );
        clipboard.release();
        tokio::time::sleep(Duration::from_millis(200)).await;
        v.tick(Instant::now());
        assert!(v.input.image_spans().is_empty());
        assert!(
            image_dir_entries(dir.path()).is_empty(),
            "a late read must not store after timeout"
        );
    }

    fn image_dir_entries(dir: &std::path::Path) -> Vec<std::ffi::OsString> {
        let image_dir = chat::image_dir_for(&dir.join("session.jsonl"));
        let mut names = Vec::new();
        let entries = match std::fs::read_dir(&image_dir) {
            Ok(entries) => entries,
            Err(_) => return names,
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            names.push(entry.file_name());
        }
        names
    }
}
