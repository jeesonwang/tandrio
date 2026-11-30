use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use vte::{Params, Parser, Perform};

use super::{MdSpan, SpanStyle, TerminalColor};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalLimits {
    pub max_rows: usize,
    pub max_cols: usize,
    pub max_cells: usize,
}

impl TerminalLimits {
    pub fn production() -> Self {
        Self {
            max_rows: 4096,
            max_cols: 4096,
            max_cells: 1_048_576,
        }
    }

    #[cfg(test)]
    pub fn test() -> Self {
        Self {
            max_rows: 32,
            max_cols: 80,
            max_cells: 256,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Cell {
    text: String,
    style: SpanStyle,
    continuation: bool,
}

impl Cell {
    fn blank() -> Self {
        Self {
            text: String::new(),
            style: SpanStyle::default(),
            continuation: false,
        }
    }

    fn is_blank(&self) -> bool {
        self.text.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalOutput {
    rows: Vec<Vec<Cell>>,
}

impl TerminalOutput {
    pub fn parse(raw: &str, limits: TerminalLimits) -> Self {
        let mut parser = Parser::new();
        let mut grid = TerminalGrid::new(limits);
        parser.advance(&mut grid, raw.as_bytes());
        Self { rows: grid.rows }
    }

    pub fn styled_lines(&self) -> Vec<Vec<MdSpan>> {
        let mut lines = Vec::with_capacity(self.rows.len());
        let mut offset = 0u64;
        for (index, row) in self.rows.iter().enumerate() {
            let mut spans = Vec::new();
            let mut current_text = String::new();
            let mut current_style = SpanStyle::default();
            let mut current_start = offset;
            for piece in visible_cells(row) {
                if current_text.is_empty() {
                    current_style = piece.style;
                    current_start = offset;
                    current_text.push_str(piece.text);
                } else if piece.style == current_style {
                    current_text.push_str(piece.text);
                } else {
                    spans.push(finish_span(&mut current_text, current_style, current_start));
                    current_style = piece.style;
                    current_start = offset;
                    current_text.push_str(piece.text);
                }
                offset += piece.text.len() as u64;
            }
            if !current_text.is_empty() {
                spans.push(finish_span(&mut current_text, current_style, current_start));
            }
            if index + 1 < self.rows.len() {
                offset += 1;
            }
            lines.push(spans);
        }
        lines
    }

    #[cfg(test)]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for (index, row) in self.rows.iter().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            for piece in visible_cells(row) {
                out.push_str(piece.text);
            }
        }
        out
    }
}

struct VisibleCell<'a> {
    text: &'a str,
    style: SpanStyle,
}

#[cfg(test)]
mod unicode_regressions {
    use super::*;
    #[test]
    fn grapheme_expansion_at_right_edge_keeps_the_whole_emoji() {
        let limits = TerminalLimits {
            max_rows: 4,
            max_cols: 3,
            max_cells: 12,
        };
        assert_eq!(TerminalOutput::parse("ab❤️", limits).plain_text(), "ab\n❤️");
        assert_eq!(
            TerminalOutput::parse("ab中X", limits).plain_text(),
            "ab\n中X"
        );
    }

    #[test]
    fn terminal_cursor_and_erase_use_display_columns() {
        for (raw, expected) in [
            ("中\r\x1b[2CX", "中X"),
            ("e\u{301}\r\x1b[1CX", "e\u{301}X"),
            ("中\rX", "X"),
            ("中\r\x1b[1CX", " X"),
            ("中\r\x1b[1C\x1b[K", ""),
            ("中X\r\x1b[1C\x1b[1K", "  X"),
            ("👩‍💻\r\x1b[2CX", "👩‍💻X"),
        ] {
            assert_eq!(
                TerminalOutput::parse(raw, TerminalLimits::production()).plain_text(),
                expected,
                "{raw:?}"
            );
        }
    }
}

fn visible_cells(row: &[Cell]) -> impl Iterator<Item = VisibleCell<'_>> {
    let last = row.iter().rposition(|cell| !cell.is_blank());
    row.iter()
        .take(last.map_or(0, |index| index + 1))
        .filter(|cell| !cell.continuation)
        .map(|cell| VisibleCell {
            text: if cell.is_blank() {
                " "
            } else {
                cell.text.as_str()
            },
            style: cell.style,
        })
}

fn finish_span(text: &mut String, style: SpanStyle, start: u64) -> MdSpan {
    let text = std::mem::take(text);
    let end = start + text.len() as u64;
    MdSpan {
        text,
        style,
        source_range: Some(start..end),
    }
}

struct TerminalGrid {
    limits: TerminalLimits,
    rows: Vec<Vec<Cell>>,
    cursor_row: usize,
    cursor_col: usize,
    style: SpanStyle,
}

impl TerminalGrid {
    fn new(limits: TerminalLimits) -> Self {
        Self {
            limits: TerminalLimits {
                max_rows: limits.max_rows.max(1),
                max_cols: limits.max_cols.max(1),
                max_cells: limits.max_cells.max(1),
            },
            rows: vec![Vec::new()],
            cursor_row: 0,
            cursor_col: 0,
            style: SpanStyle::default(),
        }
    }

    fn cell_count(&self) -> usize {
        self.rows.iter().map(Vec::len).sum()
    }

    fn clamp_cursor(&mut self) {
        self.cursor_row = self.cursor_row.min(self.limits.max_rows - 1);
        self.cursor_col = self.cursor_col.min(self.limits.max_cols - 1);
    }

    fn ensure_row(&mut self, row: usize) {
        while self.rows.len() <= row && self.rows.len() < self.limits.max_rows {
            self.rows.push(Vec::new());
        }
    }

    fn pad_row(&mut self, row: usize, col: usize) -> bool {
        let want = col + 1;
        if want > self.limits.max_cols {
            return false;
        }
        let current_len = match self.rows.get(row) {
            Some(line) if line.len() > col => return true,
            Some(line) => line.len(),
            None => return false,
        };
        let missing = want - current_len;
        if self.cell_count() + missing > self.limits.max_cells {
            return false;
        }
        self.rows[row].resize(want, Cell::blank());
        true
    }

    fn newline(&mut self) {
        self.cursor_col = 0;
        if self.cursor_row + 1 >= self.limits.max_rows {
            if !self.rows.is_empty() {
                self.rows.remove(0);
            }
            self.cursor_row = self.limits.max_rows - 1;
            self.ensure_row(self.cursor_row);
            return;
        }
        self.cursor_row += 1;
        self.ensure_row(self.cursor_row);
    }

    fn write_char(&mut self, c: char) {
        // VTE emits scalars; combining marks and emoji ZWJ sequences extend the
        // preceding grapheme, rather than consuming another terminal cell.
        if !c.is_ascii() && self.cursor_col > 0 {
            if let Some(row) = self.rows.get(self.cursor_row) {
                let mut col = self.cursor_col - 1;
                while col > 0 && row.get(col).is_some_and(|cell| cell.continuation) {
                    col -= 1;
                }
                if let Some(previous) = row.get(col).filter(|cell| !cell.text.is_empty()) {
                    let mut text = previous.text.clone();
                    text.push(c);
                    if text.graphemes(true).count() == 1 {
                        let width = text.width().max(1);
                        let style = previous.style;
                        if col + width <= self.limits.max_cols {
                            self.put_grapheme(col, text, width, style);
                        } else if width <= self.limits.max_cols {
                            clear_glyph(&mut self.rows[self.cursor_row], col);
                            self.newline();
                            self.put_grapheme(0, text, width, style);
                        }
                        return;
                    }
                }
            }
        }
        let text = c.to_string();
        let width = text.width();
        if width == 0 || width > self.limits.max_cols {
            return;
        }
        if self.cursor_col + width > self.limits.max_cols {
            self.newline();
        }
        self.put_grapheme(self.cursor_col, text, width, self.style);
    }

    fn put_grapheme(&mut self, col: usize, text: String, width: usize, style: SpanStyle) {
        self.ensure_row(self.cursor_row);
        if !self.pad_row(self.cursor_row, col + width - 1) {
            return;
        }
        let row = &mut self.rows[self.cursor_row];
        for index in col..col + width {
            clear_glyph(row, index);
        }
        row[col] = Cell {
            text,
            style,
            continuation: false,
        };
        for cell in &mut row[col + 1..col + width] {
            *cell = Cell {
                text: String::new(),
                style,
                continuation: true,
            };
        }
        self.cursor_col = col + width;
    }

    fn apply_sgr(&mut self, params: &Params) {
        if params.is_empty() {
            self.style = SpanStyle::default();
            return;
        }
        let mut iter = params.iter();
        while let Some(param) = iter.next() {
            let code = param.first().copied().unwrap_or(0);
            if code == 38 || code == 48 {
                let color = if param.len() > 1 {
                    color_from_spec(&param[1..], &mut iter)
                } else {
                    color_from_spec(&[], &mut iter)
                };
                if code == 38 {
                    self.style.fg = color;
                } else {
                    self.style.bg = color;
                }
                continue;
            }
            match code {
                0 => self.style = SpanStyle::default(),
                1 => self.style.bold = true,
                2 => self.style.dim = true,
                3 => self.style.italic = true,
                4 => self.style.underline = true,
                7 => self.style.reverse = true,
                21 | 22 => {
                    self.style.bold = false;
                    self.style.dim = false;
                }
                23 => self.style.italic = false,
                24 => self.style.underline = false,
                27 => self.style.reverse = false,
                30..=37 => self.style.fg = Some(TerminalColor::Indexed((code - 30) as u8)),
                39 => self.style.fg = None,
                40..=47 => self.style.bg = Some(TerminalColor::Indexed((code - 40) as u8)),
                49 => self.style.bg = None,
                90..=97 => self.style.fg = Some(TerminalColor::Indexed((code - 82) as u8)),
                100..=107 => self.style.bg = Some(TerminalColor::Indexed((code - 92) as u8)),
                _ => {}
            }
        }
    }

    fn erase_line(&mut self, mode: u16) {
        if self.cursor_row >= self.rows.len() {
            return;
        }
        let col = self.cursor_col;
        let line = &mut self.rows[self.cursor_row];
        match mode {
            0 => {
                clear_glyph(line, col);
                line.truncate(col.min(line.len()));
            }
            1 => {
                let end = (col + 1).min(line.len());
                if end > 0 {
                    clear_glyph(line, end - 1);
                }
                for cell in &mut line[..end] {
                    *cell = Cell::blank();
                }
            }
            2 => line.clear(),
            _ => {}
        }
    }

    fn erase_display(&mut self, mode: u16) {
        match mode {
            0 => {
                self.erase_line(0);
                self.rows.truncate(self.cursor_row + 1);
            }
            1 => {
                let row = self.cursor_row.min(self.rows.len());
                for line in self.rows.iter_mut().take(row) {
                    line.clear();
                }
                self.erase_line(1);
            }
            2 | 3 => {
                for line in &mut self.rows {
                    line.clear();
                }
            }
            _ => {}
        }
    }

    fn cursor_up(&mut self, count: usize) {
        self.cursor_row = self.cursor_row.saturating_sub(count);
    }

    fn cursor_down(&mut self, count: usize) {
        self.cursor_row = self.cursor_row.saturating_add(count);
        self.clamp_cursor();
    }

    fn cursor_forward(&mut self, count: usize) {
        self.cursor_col = self.cursor_col.saturating_add(count);
        self.clamp_cursor();
    }

    fn cursor_back(&mut self, count: usize) {
        self.cursor_col = self.cursor_col.saturating_sub(count);
    }
}

fn clear_glyph(row: &mut [Cell], col: usize) {
    if col >= row.len() {
        return;
    }
    let mut start = col;
    while start > 0 && row[start].continuation {
        start -= 1;
    }
    let end = (start + row[start].text.width().max(1)).min(row.len());
    for cell in &mut row[start..end] {
        *cell = Cell::blank();
    }
}

fn as_u8(value: u16) -> u8 {
    value.min(u16::from(u8::MAX)) as u8
}

fn next_u8<'a>(iter: &mut impl Iterator<Item = &'a [u16]>) -> u8 {
    iter.next()
        .and_then(|param| param.first().copied())
        .map(as_u8)
        .unwrap_or(0)
}

fn color_from_spec<'a>(
    spec: &[u16],
    rest: &mut impl Iterator<Item = &'a [u16]>,
) -> Option<TerminalColor> {
    let mut parts = spec.iter().copied();
    let kind = parts.next().unwrap_or_else(|| {
        rest.next()
            .and_then(|param| param.first().copied())
            .unwrap_or(0)
    });
    match kind {
        5 => {
            let index = parts.next().map(as_u8).unwrap_or_else(|| next_u8(rest));
            Some(TerminalColor::Indexed(index))
        }
        2 => {
            let mut rgb = [0u8; 3];
            for slot in &mut rgb {
                *slot = parts.next().map(as_u8).unwrap_or_else(|| next_u8(rest));
            }
            Some(TerminalColor::Rgb(rgb[0], rgb[1], rgb[2]))
        }
        _ => None,
    }
}

fn csi_count(params: &Params) -> usize {
    match params
        .iter()
        .next()
        .and_then(|param| param.first().copied())
    {
        None | Some(0) => 1,
        Some(value) => value as usize,
    }
}

fn csi_mode(params: &Params) -> u16 {
    params
        .iter()
        .next()
        .and_then(|param| param.first().copied())
        .unwrap_or(0)
}

fn cup_coord(param: Option<&[u16]>) -> usize {
    match param.and_then(|value| value.first().copied()).unwrap_or(1) {
        0 => 0,
        value => (value as usize).saturating_sub(1),
    }
}

impl Perform for TerminalGrid {
    fn print(&mut self, c: char) {
        self.write_char(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x08 => self.cursor_col = self.cursor_col.saturating_sub(1),
            0x09 => self.cursor_col = (self.cursor_col / 8 + 1) * 8,
            0x0A..=0x0C => self.newline(),
            0x0D => self.cursor_col = 0,
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {}

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore || !intermediates.is_empty() {
            return;
        }
        match action {
            'A' => self.cursor_up(csi_count(params)),
            'B' => self.cursor_down(csi_count(params)),
            'C' => self.cursor_forward(csi_count(params)),
            'D' => self.cursor_back(csi_count(params)),
            'E' => {
                self.cursor_down(csi_count(params));
                self.cursor_col = 0;
            }
            'F' => {
                self.cursor_up(csi_count(params));
                self.cursor_col = 0;
            }
            'G' => {
                self.cursor_col = cup_coord(params.iter().next());
                self.clamp_cursor();
            }
            'H' | 'f' => {
                let mut iter = params.iter();
                self.cursor_row = cup_coord(iter.next());
                self.cursor_col = cup_coord(iter.next());
                self.clamp_cursor();
            }
            'J' => self.erase_display(csi_mode(params)),
            'K' => self.erase_line(csi_mode(params)),
            'd' => {
                self.cursor_row = cup_coord(params.iter().next());
                self.clamp_cursor();
            }
            'm' => self.apply_sgr(params),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::SpanRole;

    #[test]
    fn carriage_return_keeps_only_final_visible_progress() {
        let parsed = TerminalOutput::parse("10%\r20%\n", TerminalLimits::test());
        assert_eq!(parsed.plain_text(), "20%\n");
    }

    #[test]
    fn tab_advances_to_next_eight_column_stop() {
        let parsed = TerminalOutput::parse("a\tb\n", TerminalLimits::test());
        assert_eq!(parsed.plain_text(), "a       b\n");
    }

    #[test]
    fn sgr_styles_do_not_enter_plain_text() {
        let parsed = TerminalOutput::parse("\x1b[31mred\x1b[0m", TerminalLimits::test());
        assert_eq!(parsed.plain_text(), "red");
        assert_eq!(
            parsed.styled_lines()[0][0].style.fg,
            Some(TerminalColor::Indexed(1))
        );
    }

    #[test]
    fn erase_in_line_clears_to_end() {
        let parsed = TerminalOutput::parse("abcd\r\x1b[Kz", TerminalLimits::test());
        assert_eq!(parsed.plain_text().trim_end_matches('\n'), "z");
    }

    #[test]
    fn osc_52_is_ignored_without_side_effects() {
        let parsed = TerminalOutput::parse("a\x1b]52;c;SECRET\x07b", TerminalLimits::test());
        assert_eq!(parsed.plain_text(), "ab");
        assert!(!parsed.plain_text().contains("SECRET"));
    }

    #[test]
    fn cursor_clamps_to_limits() {
        let parsed = TerminalOutput::parse("\x1b[9999;9999H!", TerminalLimits::test());
        assert!(parsed.plain_text().contains('!'));
    }

    #[test]
    fn incomplete_csi_does_not_panic() {
        let parsed = TerminalOutput::parse("ok\x1b[31", TerminalLimits::test());
        assert!(parsed.plain_text().contains("ok"));
    }

    #[test]
    fn backspace_moves_cursor_for_overwrite() {
        let parsed = TerminalOutput::parse("abc\x08d", TerminalLimits::test());
        assert_eq!(parsed.plain_text(), "abd");
    }

    #[test]
    fn sgr_256_color_sets_indexed_foreground() {
        let parsed = TerminalOutput::parse("\x1b[38;5;196mx", TerminalLimits::test());
        assert_eq!(
            parsed.styled_lines()[0][0].style.fg,
            Some(TerminalColor::Indexed(196))
        );
        assert_eq!(parsed.plain_text(), "x");
    }

    #[test]
    fn sgr_rgb_sets_rgb_foreground() {
        let parsed = TerminalOutput::parse("\x1b[38;2;1;2;3mx", TerminalLimits::test());
        assert_eq!(
            parsed.styled_lines()[0][0].style.fg,
            Some(TerminalColor::Rgb(1, 2, 3))
        );
        assert_eq!(parsed.plain_text(), "x");
    }

    #[test]
    fn sgr_background_and_modifiers() {
        let parsed = TerminalOutput::parse("\x1b[41;1;3;4;7mx", TerminalLimits::test());
        let style = parsed.styled_lines()[0][0].style;
        assert_eq!(style.bg, Some(TerminalColor::Indexed(1)));
        assert!(style.bold);
        assert!(style.italic);
        assert!(style.underline);
        assert!(style.reverse);
        assert_eq!(parsed.plain_text(), "x");
    }

    #[test]
    fn ansi_dim_sets_span_dim_not_tool_auxiliary() {
        let parsed = TerminalOutput::parse("\x1b[2mdim", TerminalLimits::test());
        let style = parsed.styled_lines()[0][0].style;
        assert!(style.dim);
        assert_ne!(style.role, SpanRole::ToolAuxiliary);
        assert_eq!(parsed.plain_text(), "dim");
    }

    #[test]
    fn incomplete_leading_escape_recovers_visible_text() {
        let parsed = TerminalOutput::parse("\x1b[38;2mRECOVERED", TerminalLimits::test());
        assert!(parsed.plain_text().contains("RECOVERED"));
    }

    #[test]
    fn styled_source_range_uses_plain_text_offsets() {
        let parsed = TerminalOutput::parse("\x1b[31mred\x1b[0m", TerminalLimits::test());
        let span = &parsed.styled_lines()[0][0];
        let range = span.source_range.as_ref().expect("source_range");
        let plain = parsed.plain_text();
        assert_eq!(
            &plain[range.start as usize..range.end as usize],
            span.text.as_str()
        );
        assert_eq!(range.start, 0);
        assert_eq!(&plain[range.start as usize..range.end as usize], "red");
    }
}
