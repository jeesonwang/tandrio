use std::io::{self, stdout, Stdout};
use std::panic;
use std::path::Path;
use std::time::Instant;

use chrono::Local;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use nanobuild_shell::SessionEvent;
use nanobuild_types::ConversationItem;
use ratatui::backend::CrosstermBackend;
#[cfg(test)]
use ratatui::backend::TestBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::{Frame, Terminal};
use unicode_width::UnicodeWidthStr;

use super::{
    render_entry_painted, render_footer, render_header, shorten_cwd, slash_matches, InputBox, Mark,
    PaintedLine, SessionView, SystemKind, ToolStatus, TranscriptEntry, TranscriptModel, BG_RESET,
    BRANCH, DIM, FAILED, FG, INPUT_BORDER, INPUT_FOCUS, OK, SLASH_SEL, USER_BG,
};
use crate::session_ui::{InputEvent, PromptQueueView};

enum TuiTerminal {
    Crossterm(Terminal<CrosstermBackend<Stdout>>),
    #[cfg(test)]
    Test(Terminal<TestBackend>),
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
    input: InputBox,
    used_tokens: Option<u64>,
    context_window: u64,
    model: String,
    branch: Option<String>,
    cwd_disp: String,
    bypass: bool,
    accept_edits: bool,
    queued: usize,
    permission_ask: Option<String>,
    follow: bool,
    scroll: usize,
    width: u16,
    height: u16,
    page: u16,
    last_total: usize,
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
        Self {
            terminal,
            entered,
            transcript: TranscriptModel::default(),
            input: InputBox::default(),
            used_tokens: None,
            context_window: 0,
            model: String::new(),
            branch: None,
            cwd_disp: String::new(),
            bypass: false,
            accept_edits: false,
            queued: 0,
            permission_ask: None,
            follow: true,
            scroll: 0,
            width,
            height,
            page: height.saturating_sub(5),
            last_total: 0,
        }
    }

    pub fn handle_crossterm(&mut self, event: Event) -> Option<InputEvent> {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Release => None,
            Event::Key(key) if key.modifiers.contains(KeyModifiers::CONTROL) => match key.code {
                KeyCode::Char('c' | 'C') => Some(InputEvent::CtrlC),
                KeyCode::Char('d' | 'D') => Some(InputEvent::Eof),
                _ => None,
            },
            Event::Key(key) if self.permission_ask.is_some() => match key.code {
                KeyCode::PageUp => {
                    self.scroll_by(-(self.page.max(1) as i32));
                    None
                }
                KeyCode::PageDown => {
                    self.scroll_by(self.page.max(1) as i32);
                    None
                }
                _ => permission_key(key),
            },
            Event::Key(key) => self.handle_key(key),
            Event::Mouse(mouse) => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => self.scroll_by(-3),
                    MouseEventKind::ScrollDown => self.scroll_by(3),
                    _ => {}
                }
                None
            }
            Event::Paste(_) if self.permission_ask.is_some() => None,
            Event::Paste(text) => {
                self.input.insert_str(&text);
                None
            }
            Event::Resize(w, h) => {
                self.width = w;
                self.height = h;
                let _ = self.terminal.resize(Rect::new(0, 0, w, h));
                None
            }
            _ => None,
        }
    }

    pub fn draw(&mut self) -> io::Result<()> {
        if let Ok(size) = self.terminal.size() {
            self.width = size.width;
            self.height = size.height;
        }
        let width = self.width.max(1) as usize;
        let header = render_header(
            self.branch.as_deref(),
            &self.cwd_disp,
            self.used_tokens,
            self.context_window,
            width,
        );
        let footer = render_footer(&self.model, self.bypass, self.accept_edits, self.queued);
        let header_line = paint_header(&header, self.branch.as_deref());
        let transcript_lines: Vec<Line<'static>> = self
            .transcript
            .entries()
            .iter()
            .flat_map(|entry| {
                render_entry_painted(entry, width)
                    .into_iter()
                    .map(move |line| paint_entry_line(entry, line, width))
            })
            .collect();
        let overlay = self.overlay_lines(width);
        let buffer = self.input.buffer().to_string();
        let cursor = self.input.cursor().min(buffer.len());
        let before = buffer.get(..cursor).unwrap_or("").to_string();
        let permission = self.permission_ask.is_some();
        let follow = self.follow;
        let scroll = self.scroll;

        let mut offset = 0usize;
        let mut page = 0u16;
        let mut total = 0usize;
        self.terminal.draw(|f| {
            let area = f.area();
            f.render_widget(
                Block::default().style(Style::default().bg(reset_bg()).fg(rgb(FG))),
                area,
            );
            let overlay_h = overlay.len() as u16;
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Min(1),
                    Constraint::Length(overlay_h),
                    Constraint::Length(3),
                    Constraint::Length(1),
                ])
                .split(area);
            let header_a = chunks[0];
            let trans_a = chunks[1];
            let overlay_a = chunks[2];
            let input_a = chunks[3];
            let footer_a = chunks[4];

            total = transcript_lines.len();
            let trans_h = trans_a.height as usize;
            page = trans_h as u16;
            let max_off = total.saturating_sub(trans_h);
            offset = if follow { max_off } else { scroll.min(max_off) };

            f.render_widget(Paragraph::new(header_line.clone()), header_a);
            f.render_widget(
                Paragraph::new(transcript_lines.clone()).scroll((offset as u16, 0)),
                trans_a,
            );
            if overlay_h > 0 {
                f.render_widget(Paragraph::new(overlay.clone()), overlay_a);
            }

            let border = if permission {
                rgb(INPUT_BORDER)
            } else {
                rgb(INPUT_FOCUS)
            };
            f.render_widget(
                Paragraph::new(format!("› {buffer}"))
                    .style(Style::default().fg(rgb(FG)))
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_style(Style::default().fg(border)),
                    ),
                input_a,
            );
            f.render_widget(
                Paragraph::new(footer.clone())
                    .alignment(Alignment::Right)
                    .style(Style::default().fg(rgb(DIM))),
                footer_a,
            );

            if !permission {
                let inner = input_a.inner(Margin::new(1, 1));
                if inner.width > 0 && inner.height > 0 {
                    let prefix_w = UnicodeWidthStr::width("› ") as u16;
                    let before_w = UnicodeWidthStr::width(before.as_str()) as u16;
                    let x = inner
                        .x
                        .saturating_add(prefix_w)
                        .saturating_add(before_w)
                        .min(inner.x.saturating_add(inner.width.saturating_sub(1)));
                    f.set_cursor_position(Position::new(x, inner.y));
                }
            }
        })?;
        self.scroll = offset;
        self.page = page;
        self.last_total = total;
        if self.page > 0 && self.scroll >= self.last_total.saturating_sub(self.page as usize) {
            self.follow = true;
        }
        Ok(())
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<InputEvent> {
        match key.code {
            KeyCode::Enter => self.input.submit().map(InputEvent::Line),
            KeyCode::Backspace => {
                self.input.backspace();
                None
            }
            KeyCode::Delete => {
                self.input.delete();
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
            KeyCode::Up => {
                if self.input.overlay_open() {
                    self.input.move_slash(-1);
                } else {
                    self.input.history(-1);
                }
                None
            }
            KeyCode::Down => {
                if self.input.overlay_open() {
                    self.input.move_slash(1);
                } else {
                    self.input.history(1);
                }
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
            KeyCode::PageUp => {
                self.scroll_by(-(self.page.max(1) as i32));
                None
            }
            KeyCode::PageDown => {
                self.scroll_by(self.page.max(1) as i32);
                None
            }
            KeyCode::Char(c) if !c.is_control() => {
                self.input.insert(c);
                None
            }
            _ => None,
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        let max = self.last_total.saturating_sub(self.page.max(1) as usize);
        if delta < 0 {
            if self.follow {
                self.scroll = max;
                self.follow = false;
            }
            self.scroll = self.scroll.saturating_sub((-delta) as usize);
        } else {
            if self.follow {
                return;
            }
            self.scroll = (self.scroll + delta as usize).min(max);
            if self.scroll >= max {
                self.follow = true;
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

    fn overlay_lines(&self, width: usize) -> Vec<Line<'static>> {
        if let Some(name) = &self.permission_ask {
            return vec![
                Line::from(Span::styled(name.clone(), Style::default().fg(rgb(FG)))),
                Line::from(Span::styled(
                    "y once   a this session   n deny",
                    Style::default().fg(rgb(DIM)),
                )),
            ];
        }
        if !self.input.overlay_open() {
            return Vec::new();
        }
        let matches = slash_matches(self.input.buffer());
        let selected = self.input.slash_index();
        matches
            .iter()
            .take(8)
            .enumerate()
            .map(|(i, entry)| {
                let mut text = format!(" {:<16} {}", entry.command, entry.help);
                pad_cols(&mut text, width);
                let style = if i == selected {
                    Style::default().fg(rgb(FG)).bg(rgb(SLASH_SEL))
                } else {
                    Style::default().fg(rgb(FG))
                };
                Line::from(Span::styled(text, style))
            })
            .collect()
    }
}

impl SessionView for TuiView {
    fn echo_user(&mut self, text: &str) {
        self.follow = true;
        self.transcript.echo_user(text, Local::now());
        let _ = self.draw();
    }

    fn begin_turn(&mut self) {
        self.transcript.begin_turn(Instant::now());
        let _ = self.draw();
    }

    fn apply_event(&mut self, event: &SessionEvent) {
        if let SessionEvent::Usage { used_tokens } = event {
            self.used_tokens = Some(*used_tokens);
        }
        self.transcript
            .apply_event(event, Local::now(), Instant::now());
        let _ = self.draw();
    }

    fn system(&mut self, text: &str, kind: SystemKind) {
        self.transcript.system(text, kind);
        let _ = self.draw();
    }

    fn set_permission_ask(&mut self, ask: Option<(&str, &str)>) {
        match ask {
            Some((name, summary)) => {
                self.transcript.set_permission_ask(name, summary);
                self.permission_ask = Some(name.to_string());
            }
            None => self.permission_ask = None,
        }
        let _ = self.draw();
    }

    fn permission_resolved(&mut self, allowed: bool) {
        self.transcript.permission_resolved(allowed);
        self.permission_ask = None;
        let _ = self.draw();
    }

    fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool) {
        self.bypass = bypass;
        self.accept_edits = accept_edits;
        let _ = self.draw();
    }

    fn set_queue(&mut self, queue: &PromptQueueView) {
        self.queued = queue.queued_count;
        let _ = self.draw();
    }

    fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
        let _ = self.draw();
    }

    fn set_header(&mut self, branch: Option<&str>, cwd: &Path) {
        self.branch = branch.map(str::to_string);
        self.cwd_disp = shorten_cwd(cwd, dirs::home_dir().as_deref());
        let _ = self.draw();
    }

    fn set_context_window(&mut self, window: u64) {
        self.context_window = window;
        let _ = self.draw();
    }

    fn replace_items(&mut self, items: &[ConversationItem]) {
        self.transcript.replace_items(items);
        let _ = self.draw();
    }

    fn reset_usage(&mut self) {
        self.used_tokens = None;
        let _ = self.draw();
    }

    fn tick(&mut self, _now: Instant) {
        let _ = self.draw();
    }

    fn input_is_empty(&self) -> bool {
        self.input.is_empty()
    }

    fn clear_input(&mut self) {
        self.input.clear();
        let _ = self.draw();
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

fn permission_key(key: KeyEvent) -> Option<InputEvent> {
    match key.code {
        KeyCode::Char('y' | 'Y') => Some(InputEvent::Line("y".into())),
        KeyCode::Char('a' | 'A') => Some(InputEvent::Line("a".into())),
        KeyCode::Char('n' | 'N') => Some(InputEvent::Line("n".into())),
        _ => None,
    }
}

fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

fn reset_bg() -> Color {
    match BG_RESET {
        None => Color::Reset,
        Some((r, g, b)) => Color::Rgb(r, g, b),
    }
}

fn paint_header(header: &str, branch: Option<&str>) -> Line<'static> {
    if let Some(name) = branch {
        let prefix = format!("[{name}]  ");
        if let Some(rest) = header.strip_prefix(&prefix) {
            return Line::from(vec![
                Span::styled(prefix, Style::default().fg(rgb(BRANCH))),
                Span::styled(rest.to_string(), Style::default().fg(rgb(FG))),
            ]);
        }
    }
    Line::from(Span::styled(
        header.to_string(),
        Style::default().fg(rgb(FG)),
    ))
}

fn mark_style(mark: Mark) -> Style {
    match mark {
        Mark::Plain => Style::default().fg(rgb(FG)),
        Mark::Bold => Style::default().fg(rgb(FG)).add_modifier(Modifier::BOLD),
        Mark::Italic => Style::default().fg(rgb(FG)).add_modifier(Modifier::ITALIC),
        Mark::Code => Style::default()
            .fg(rgb(FG))
            .add_modifier(Modifier::UNDERLINED),
        Mark::Dim => Style::default().fg(rgb(DIM)),
    }
}

fn paint_entry_line(entry: &TranscriptEntry, line: PaintedLine, width: usize) -> Line<'static> {
    match entry {
        TranscriptEntry::User { .. } => paint_user_line(line, width),
        TranscriptEntry::Assistant { .. } => {
            let mut spans = vec![Span::styled(line.text, mark_style(line.mark))];
            if let Some(ts) = line.timestamp {
                spans.push(Span::styled(ts, Style::default().fg(rgb(DIM))));
            }
            Line::from(spans)
        }
        TranscriptEntry::Thought { .. } | TranscriptEntry::Worked { .. } => {
            Line::from(Span::styled(line.text, Style::default().fg(rgb(DIM))))
        }
        TranscriptEntry::System { kind, .. } => {
            let color = match kind {
                SystemKind::Info => rgb(DIM),
                SystemKind::Error => rgb(FAILED),
            };
            Line::from(Span::styled(line.text, Style::default().fg(color)))
        }
        TranscriptEntry::Tool { status, .. } => match status {
            ToolStatus::Ok => paint_tool_status(line.text, " ok", rgb(OK)),
            ToolStatus::Failed => paint_tool_status(line.text, " failed", rgb(FAILED)),
            ToolStatus::Running => {
                Line::from(Span::styled(line.text, Style::default().fg(rgb(FG))))
            }
        },
    }
}

fn paint_user_line(line: PaintedLine, width: usize) -> Line<'static> {
    let body = Style::default().fg(rgb(FG)).bg(rgb(USER_BG));
    let dim = Style::default().fg(rgb(DIM)).bg(rgb(USER_BG));
    let mut used = UnicodeWidthStr::width(line.text.as_str());
    let mut spans = vec![Span::styled(line.text, body)];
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

fn paint_tool_status(text: String, suffix: &str, color: Color) -> Line<'static> {
    if let Some(body) = text.strip_suffix(suffix) {
        Line::from(vec![
            Span::styled(body.to_string(), Style::default().fg(rgb(FG))),
            Span::styled(suffix.to_string(), Style::default().fg(color)),
        ])
    } else {
        Line::from(Span::styled(text, Style::default().fg(color)))
    }
}

fn pad_cols(s: &mut String, width: usize) {
    let w = UnicodeWidthStr::width(s.as_str());
    if w < width {
        s.push_str(&" ".repeat(width - w));
    }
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
    use super::*;
    use crate::tui::{can_start_interactive_tui, fmt_tokens};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};

    fn key(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    fn key_code(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn key_enter() -> Event {
        key_code(KeyCode::Enter)
    }

    fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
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
        assert!(v.handle_crossterm(key_enter()).is_none());
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(v.handle_crossterm(key('Y')), Some(InputEvent::Line(s)) if s == "y"));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(v.handle_crossterm(key('a')), Some(InputEvent::Line(s)) if s == "a"));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(v.handle_crossterm(key('n')), Some(InputEvent::Line(s)) if s == "n"));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(v.handle_crossterm(key('h')).is_none());
        assert!(v.input_is_empty());
        assert!(v.handle_crossterm(key_code(KeyCode::Esc)).is_none());
    }

    #[test]
    fn page_up_scrolls_during_permission_overlay() {
        let mut v = TuiView::headless_for_test(80, 24);
        for i in 0..40 {
            v.echo_user(&format!("line {i}"));
        }
        let _ = v.draw();
        assert!(v.follow);
        v.set_permission_ask(Some(("search_replace", "--- a\n+++ b\n")));
        assert!(v.handle_crossterm(key_code(KeyCode::PageUp)).is_none());
        assert!(!v.follow);
        assert!(v.handle_crossterm(key_code(KeyCode::PageDown)).is_none());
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
    fn ctrl_c_and_ctrl_d_always_become_input_events() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('x'));
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC)
        ));
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(InputEvent::Eof)
        ));
        v.set_permission_ask(Some(("bash", "echo")));
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(InputEvent::CtrlC)
        ));
    }

    #[test]
    fn slash_overlay_tab_and_enter() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.handle_crossterm(key('/'));
        v.handle_crossterm(key_code(KeyCode::Tab));
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(s)) if s == "/help"
        ));
        v.handle_crossterm(key('/'));
        v.handle_crossterm(key('e'));
        v.handle_crossterm(key('x'));
        assert!(matches!(
            v.handle_crossterm(key_enter()),
            Some(InputEvent::Line(s)) if s == "/exit"
        ));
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
        let header = buffer_row(&v, 0);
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
        let header = buffer_row(&v, 0);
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
    fn paste_and_shift_enter() {
        let mut v = TuiView::headless_for_test(80, 24);
        assert!(v.handle_crossterm(Event::Paste("hello".into())).is_none());
        assert!(!v.input_is_empty());
        assert!(matches!(
            v.handle_crossterm(key_mod(KeyCode::Enter, KeyModifiers::SHIFT)),
            Some(InputEvent::Line(s)) if s == "hello"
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

    fn buffer_row(v: &TuiView, y: u16) -> String {
        let buf = v.test_backend().buffer();
        let mut s = String::new();
        for x in 0..buf.area().width {
            s.push_str(buf[(x, y)].symbol());
        }
        s
    }

    #[test]
    fn set_header_draws_branch_name() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.set_header(Some("nanobuild-mvp"), Path::new("/tmp"));
        let header = buffer_row(&v, 0);
        assert!(
            header.contains("nanobuild-mvp"),
            "header missing branch: {header:?}"
        );
        let buf = v.test_backend().buffer();
        let branch_fg = Color::Rgb(BRANCH.0, BRANCH.1, BRANCH.2);
        assert!(
            (0..buf.area().width).any(|x| buf[(x, 0)].fg == branch_fg),
            "BRANCH color not painted: {header:?}"
        );
    }

    #[test]
    fn assistant_markdown_marks_are_visible() {
        let mut v = TuiView::headless_for_test(80, 24);
        v.apply_event(&SessionEvent::TextDelta {
            text: "**bold**\n*em*\n`code`".into(),
        });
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
                if cell.modifier.contains(Modifier::UNDERLINED) && "code".contains(ch) && ch != " "
                {
                    saw_code = true;
                }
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
}
