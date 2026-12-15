use ratatui::{buffer::Buffer, layout::Rect, style::Color};

#[derive(Clone, Copy, Default)]
pub(in crate::tui) struct ThemeDecorations {
    pub composer_badge: Option<&'static str>,
    pub watermark: Option<&'static Watermark>,
}

/// Pre-sized dot patterns in descending order of size.
pub(in crate::tui) struct Watermark(pub(super) &'static [Portrait]);

pub(super) struct Portrait {
    pub width: u16,
    pub height: u16,
    // Column, row, ink, and contiguous Braille cells. Spaces retain the background.
    pub strokes: &'static [(u16, u16, Color, &'static str)],
}

impl Watermark {
    pub(in crate::tui) fn paint(&self, buffer: &mut Buffer, area: Rect) {
        let area = area.intersection(*buffer.area());
        // Reserve half of each axis as whitespace around the largest fitting portrait.
        let Some(face) = self
            .0
            .iter()
            .find(|face| face.width <= area.width / 2 && face.height <= area.height / 2)
        else {
            return;
        };
        let left = area.x + (area.width - face.width) / 2;
        let top = area.y + (area.height - face.height) / 2;
        for &(x, y, color, dots) in face.strokes {
            buffer.set_string(left + x, top + y, dots, color);
        }
    }
}
