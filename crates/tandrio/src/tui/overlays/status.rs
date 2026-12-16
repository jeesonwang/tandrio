use crate::config::ThemePreference;
use crate::extensions_ui::truncate_ellipsis;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

pub(super) fn section_title(section: crate::ui::StatusSection) -> &'static str {
    use crate::ui::StatusSection::*;
    match section {
        Session => "Session",
        Model => "Model",
        Workspace => "Workspace",
        Diagnostics => "Diagnostics",
    }
}

fn rgb(c: (u8, u8, u8)) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c.0, c.1, c.2)
}

pub(crate) fn row(
    theme: ThemePreference,
    label: &str,
    value: &str,
    inner_width: usize,
) -> Line<'static> {
    let colors = theme.colors();
    if inner_width == 0 {
        return Line::default();
    }
    let is_model = label.trim_end() == "model";
    let label = truncate_ellipsis(label, inner_width);
    let mut spans = vec![Span::styled(
        label.clone(),
        Style::default().fg(rgb(colors.dim)),
    )];
    let used = UnicodeWidthStr::width(label.as_str());
    let budget = inner_width.saturating_sub(used.saturating_add(2));
    let value = if is_model {
        model_value_that_fits(value, budget)
    } else {
        value.to_string()
    };
    if budget > 0 && !value.is_empty() {
        let value = truncate_ellipsis(&value, budget);
        if !value.is_empty() {
            spans.push(Span::styled(
                format!("  {value}"),
                Style::default().fg(rgb(colors.fg)),
            ));
        }
    }
    Line::from(spans)
}

/// `(provider) id` falls back to the bare id when the value column is too narrow.
fn model_value_that_fits(value: &str, budget: usize) -> String {
    if UnicodeWidthStr::width(value) <= budget {
        return value.to_string();
    }
    let Some(rest) = value.strip_prefix('(') else {
        return value.to_string();
    };
    let Some((_, id)) = rest.split_once(") ") else {
        return value.to_string();
    };
    if id.is_empty() || UnicodeWidthStr::width(id) >= UnicodeWidthStr::width(value) {
        return value.to_string();
    }
    id.to_string()
}

#[cfg(test)]
mod tests {
    use super::row;
    use ratatui::text::Line;

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn model_row_drops_provider_when_the_value_column_is_narrow() {
        let wide = line_text(&row(
            crate::ThemePreference::Oscura,
            "model",
            "(openai) gpt-5.1",
            40,
        ));
        assert!(wide.contains("(openai)"), "{wide}");
        let fitted = line_text(&row(
            crate::ThemePreference::Oscura,
            "model",
            "(openai) gpt-5",
            16,
        ));
        assert!(fitted.contains("gpt-5"), "{fitted}");
        assert!(
            !fitted.contains("(openai)"),
            "a narrow model row falls back to the bare id: {fitted}"
        );
        let narrow = line_text(&row(
            crate::ThemePreference::Oscura,
            "model",
            "(openai) gpt-5.1",
            12,
        ));
        assert!(
            !narrow.contains("(openai)"),
            "a narrower model row still drops the provider: {narrow}"
        );
        let other = line_text(&row(
            crate::ThemePreference::Oscura,
            "endpoint",
            "(openai) gpt-5.1",
            40,
        ));
        assert!(other.contains("(openai)"), "{other}");
    }
}
