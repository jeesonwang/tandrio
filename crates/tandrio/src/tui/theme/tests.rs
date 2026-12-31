use super::{
    cue_palette, palette, queue_palette, theme_paint, todo_palette, CuePalette, Palette,
    QueuePalette, TodoPalette, ACCENT_BLEND_BG, ACCENT_PRIMARY, BACKGROUND, BG_RESET, BORDER,
    BORDER_FOCUS, BORDER_MUTED, DIM, FG, OSCURA, SCROLLBAR_THUMB, SLASH_SEL, TODO_IN_PROGRESS,
    USER_BG, WRITING,
};
use crate::config::ThemePreference;
use ratatui::{buffer::Buffer, layout::Rect};

#[test]
fn oscura_palette_matches_the_role_constants() {
    let oscura = palette(ThemePreference::Oscura);
    assert_eq!(palette(ThemePreference::Terminal), oscura);
    assert_eq!(
        oscura,
        Palette {
            background: (0x03, 0x03, 0x04),
            user_bg: (0x2A, 0x2F, 0x38),
            permission_bg: (0x1B, 0x1F, 0x27),
            fg: (0xE6, 0xE6, 0xE6),
            fg_secondary: (0xA8, 0xAD, 0xB7),
            dim: (0x81, 0x86, 0x8F),
            border: (0x7D, 0x6A, 0xA3),
            border_focus: (0x9B, 0x87, 0xC7),
            border_muted: (0x5B, 0x4D, 0x82),
            muted: (0x81, 0x86, 0x8F),
            scrollbar_thumb: (0x5E, 0x64, 0x6C),
            tool_output: (0xA8, 0xAD, 0xB7),
            tool_path: (0xA7, 0xD7, 0xA0),
            diff_meta: (0xA5, 0xB4, 0xFC),
            diff_hunk: (0x67, 0xE8, 0xF9),
            diff_insert: (0x7E, 0xE7, 0x87),
            diff_delete: (0xF8, 0x51, 0x49),
            diff_insert_bg: (0x10, 0x2A, 0x18),
            diff_delete_bg: (0x2A, 0x12, 0x14),
            tool_number: (0x7D, 0xD3, 0xFC),
            accent_primary: (0xC4, 0xB5, 0xFD),
            ok: (0x7E, 0xE7, 0x87),
            accent_success: (0x50, 0xB4, 0x8C),
            accent_error: (0xDC, 0x5A, 0x64),
            accent_blend_bg: (0x03, 0x03, 0x04),
            running: (0x79, 0xC0, 0xFF),
            writing: (0xE3, 0xB3, 0x41),
            retrying: (0xF0, 0xA4, 0x5D),
            failed: (0xF8, 0x51, 0x49),
            slash_sel: (0x3A, 0x2F, 0x55),
            select_bg: (0x24, 0x24, 0x24),
            permission_hover: (0x2A, 0x24, 0x38),
            todo_in_progress: (0xA7, 0x8B, 0xFA),
        }
    );
    assert_eq!(oscura.background, BACKGROUND);
    assert_eq!(oscura.accent_blend_bg, ACCENT_BLEND_BG);
    assert_eq!(oscura.fg, FG);
    assert_eq!(oscura.dim, DIM);
    assert_eq!(oscura.scrollbar_thumb, SCROLLBAR_THUMB);
    assert_eq!(oscura.accent_primary, ACCENT_PRIMARY);
    assert_eq!(oscura.border, BORDER);
    assert_eq!(oscura.border_focus, BORDER_FOCUS);
    assert_eq!(oscura.border_muted, BORDER_MUTED);
    assert_eq!(oscura.todo_in_progress, TODO_IN_PROGRESS);
    assert_eq!(oscura.writing, WRITING);
    assert_eq!(oscura.slash_sel, SLASH_SEL);
    assert_eq!(BG_RESET, Some(oscura.background));
    assert_eq!(oscura.todo().in_progress_bg, oscura.select_bg);
    let todo = TodoPalette {
        in_progress_bg: (0x25, 0x21, 0x34),
        ..oscura.todo()
    };
    assert_eq!(todo_palette(ThemePreference::Oscura), todo);
    assert_eq!(queue_palette(ThemePreference::Oscura), oscura.queue());
    assert_eq!(todo_palette(ThemePreference::Terminal), todo);
    assert_eq!(queue_palette(ThemePreference::Terminal), oscura.queue());
}

#[test]
fn theme_paint_shares_the_oscura_palette() {
    let oscura = theme_paint(ThemePreference::Oscura);
    let terminal = theme_paint(ThemePreference::Terminal);
    assert_eq!(oscura.palette, OSCURA);
    assert_eq!(terminal.palette, OSCURA);
    assert_eq!(oscura.screen_bg, Some(OSCURA.background));
    assert_eq!(oscura.body_fg, Some(OSCURA.fg));
    assert_eq!(oscura.blend_bg, OSCURA.accent_blend_bg);
    assert!(oscura.cursor_blends);
    assert_eq!(terminal.screen_bg, None);
    assert_eq!(terminal.body_fg, None);
    assert_eq!(terminal.blend_bg, (0, 0, 0));
    assert!(!terminal.cursor_blends);
    assert_eq!(OSCURA.background, OSCURA.accent_blend_bg);
}

pub(in crate::tui) fn assert_readable_contrast(
    theme: ThemePreference,
    fg: (u8, u8, u8),
    bg: (u8, u8, u8),
) {
    fn luminance((r, g, b): (u8, u8, u8)) -> f64 {
        let linear = |byte: u8| {
            let c = f64::from(byte) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }
    let a = luminance(fg);
    let b = luminance(bg);
    let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
    assert!(ratio >= 4.5, "{theme:?} {fg:?} on {bg:?}: {ratio}");
}

#[test]
fn theme_message_and_cue_text_have_readable_contrast() {
    for theme in [
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        let row = theme.user_row();
        let colors = theme.colors();
        let bg = colors.user_bg;
        let cue = cue_palette(theme);
        for (fg, bg) in [
            (colors.fg, colors.background),
            (colors.accent_primary, colors.background),
            (colors.diff_insert, colors.diff_insert_bg),
            (colors.diff_delete, colors.diff_delete_bg),
            (row.text, bg),
            (row.secondary, bg),
            (row.accent, bg),
            (cue.fg, cue.bg),
            (cue.hover_fg, cue.hover_bg),
        ] {
            assert_readable_contrast(theme, fg, bg);
        }
    }
}

#[test]
fn cue_palette_uses_existing_theme_roles() {
    let expected = CuePalette {
        bg: USER_BG,
        fg: ACCENT_PRIMARY,
        hover_bg: ACCENT_PRIMARY,
        hover_fg: BACKGROUND,
    };
    assert_eq!(cue_palette(ThemePreference::Oscura), expected);
    assert_eq!(cue_palette(ThemePreference::Terminal), expected);
}

#[test]
fn terminal_and_oscura_share_the_queue_palette() {
    let oscura = queue_palette(ThemePreference::Oscura);
    assert_eq!(queue_palette(ThemePreference::Terminal), oscura);
    assert_eq!(
        oscura,
        QueuePalette {
            header_accent: ACCENT_PRIMARY,
            header_title: ACCENT_PRIMARY,
            prefix: DIM,
            preview: FG,
            suffix: WRITING,
            hint: DIM,
            selected_bg: SLASH_SEL,
        }
    );
}

#[test]
fn rail7a_todo_colors_are_readable_across_themes() {
    for theme in [
        ThemePreference::Oscura,
        ThemePreference::Terminal,
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        let todo = todo_palette(theme);
        let colors = theme.colors();
        if matches!(
            theme,
            ThemePreference::NeonPink | ThemePreference::KittyPink
        ) {
            assert_eq!(todo.in_progress_bg, colors.select_bg);
        }
        assert_eq!(todo.completed, colors.accent_success);
        assert_readable_contrast(theme, todo.in_progress, todo.in_progress_bg);
        assert_readable_contrast(theme, todo.completed, colors.background);
    }
}

#[test]
fn terminal_and_oscura_share_the_todo_palette() {
    let oscura = todo_palette(ThemePreference::Oscura);
    assert_eq!(todo_palette(ThemePreference::Terminal), oscura);
    assert_eq!(
        oscura,
        TodoPalette {
            border: BORDER,
            header_accent: ACCENT_PRIMARY,
            header_title: ACCENT_PRIMARY,
            pending: FG,
            in_progress: TODO_IN_PROGRESS,
            in_progress_bg: (0x25, 0x21, 0x34),
            completed: OSCURA.accent_success,
            dim: DIM,
        }
    );
}

#[test]
fn only_kitty_pink_decorates_the_composer_and_transcript() {
    for theme in [
        ThemePreference::Oscura,
        ThemePreference::Terminal,
        ThemePreference::Paper,
        ThemePreference::NeonPink,
        ThemePreference::KittyPink,
    ] {
        let decorations = theme.decorations();
        let kitty = theme == ThemePreference::KittyPink;
        assert_eq!(decorations.composer_badge, kitty.then_some("🎀"));
        assert_eq!(decorations.watermark.is_some(), kitty);
    }
}

#[test]
fn kitty_is_centered_and_never_clipped() {
    let watermark = ThemePreference::KittyPink.decorations().watermark.unwrap();
    for face in watermark.0 {
        let area = Rect::new(7, 2, face.width * 2 + 1, face.height * 2 + 1);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 120, 40));
        watermark.paint(&mut buffer, area);
        let left = area.x + (area.width - face.width) / 2;
        let top = area.y + (area.height - face.height) / 2;
        let mut expected = 0;
        for &(x, y, ink, dots) in face.strokes {
            assert!(x as usize + dots.chars().count() <= face.width as usize);
            assert!(y < face.height);
            for (i, dot) in dots.chars().enumerate() {
                let cell = &buffer[(left + x + i as u16, top + y)];
                assert_eq!(cell.symbol(), dot.to_string());
                assert_eq!(cell.fg, ink);
                expected += 1;
            }
        }
        assert_eq!(
            buffer
                .content()
                .iter()
                .filter(|c| c.symbol() != " ")
                .count(),
            expected
        );
    }
    let mut tiny = Buffer::empty(Rect::new(0, 0, 80, 8));
    let area = *tiny.area();
    watermark.paint(&mut tiny, area);
    assert_eq!(tiny, Buffer::empty(area));
}

#[test]
fn watermark_uses_the_visible_buffer_when_the_layout_is_stale() {
    let watermark = ThemePreference::KittyPink.decorations().watermark.unwrap();
    let old = Rect::new(2, 0, 116, 32);
    let visible = Rect::new(5, 1, 80, 15);
    let mut buffer = Buffer::empty(visible);
    watermark.paint(&mut buffer, old);
    let mut expected = Buffer::empty(visible);
    watermark.paint(&mut expected, visible);
    assert_ne!(expected, Buffer::empty(visible));
    assert_eq!(buffer, expected);

    let tiny = Rect::new(0, 0, 120, 10);
    let mut buffer = Buffer::empty(tiny);
    watermark.paint(&mut buffer, old);
    assert_eq!(buffer, Buffer::empty(tiny));
}
