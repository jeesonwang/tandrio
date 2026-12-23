use super::{ContextReport, PromptRow};

pub const CONTEXT_UNAVAILABLE: &str =
    "Context usage is unavailable: the model's context window is unknown or invalid.";

fn percent(n: u64, d: u64) -> String {
    if d == 0 {
        return "—".into();
    }
    let x = (u128::from(n) * 1000 + u128::from(d) / 2) / u128::from(d);
    format!("{}.{:01}%", x / 10, x % 10)
}

fn hit_rate(hit: Option<u64>, input: Option<u64>) -> String {
    match (hit, input) {
        (Some(h), Some(i)) if i > 0 => percent(h, i).replace(".0%", "%"),
        _ => "—".into(),
    }
}

fn tokens(value: u64) -> String {
    let raw = value.to_string();
    let first = raw.len() % 3;
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    if first != 0 {
        out.push_str(&raw[..first]);
    }
    for (index, chunk) in raw.as_bytes()[first..].chunks(3).enumerate() {
        if first != 0 || index > 0 {
            out.push(',');
        }
        out.push_str(std::str::from_utf8(chunk).unwrap_or("0"));
    }
    out
}

fn valid_window(report: &ContextReport) -> Option<u64> {
    report.window.filter(|window| *window > 0)
}

fn source_name(name: &str) -> &'static str {
    match name {
        "System prompt"
        | "Project instructions"
        | "Skills / Extensions"
        | "Environment"
        | "Built-in tools"
        | "MCP tools"
        | "Other tools"
        | "Compaction summary"
        | "Messages" => match name {
            "System prompt" => "System prompt",
            "Project instructions" => "Project instructions",
            "Skills / Extensions" => "Skills / Extensions",
            "Environment" => "Environment",
            "Built-in tools" => "Built-in tools",
            "MCP tools" => "MCP tools",
            "Other tools" => "Other tools",
            "Compaction summary" => "Compaction summary",
            "Messages" => "Messages",
            _ => "Other context",
        },
        _ => "Other context",
    }
}

fn item_name(source: &str, item: &str) -> &'static str {
    match source_name(source) {
        "Messages" => match item {
            "Input" => "Input",
            "Reply" => "Reply",
            "Reasoning" => "Reasoning",
            value if value.starts_with("image #") => "Image",
            value if value.starts_with("Call ") => "Tool call",
            value if value.starts_with("Tool result ") => "Tool result",
            value if value.starts_with("Backend tool ") => "Backend tool",
            _ => "Message item",
        },
        "System prompt" => "System prompt",
        "Project instructions" => "Project instructions",
        "Skills / Extensions" => "Skill / extension",
        "Environment" => "Environment context",
        "Built-in tools" => "Built-in tool",
        "MCP tools" => "MCP tool",
        "Other tools" => "Other tool",
        "Compaction summary" => "Compaction summary",
        _ => "Other context",
    }
}

fn used_value(report: &ContextReport) -> String {
    match report.used {
        Some(value) if report.provider => tokens(value),
        Some(value) => format!("~{}", tokens(value)),
        None if valid_window(report).is_some() => "~0".into(),
        None => "—".into(),
    }
}

fn value_with_percent(value: Option<u64>, window: Option<u64>, approximate: bool) -> String {
    let Some(value) = value else {
        return "—".into();
    };
    let prefix = if approximate { "~" } else { "" };
    match window {
        Some(window) => format!("{prefix}{} ({})", tokens(value), percent(value, window)),
        None => format!("{prefix}{}", tokens(value)),
    }
}

fn cache_line(value: Option<u64>) -> String {
    value.map_or_else(|| "—".into(), tokens)
}

fn prompt_label(prompt: &PromptRow) -> String {
    prompt.index.map_or_else(
        || format!("Prompt (snapshot #{})", prompt.ordinal + 1),
        |index| format!("Prompt #{index}"),
    )
}

#[derive(Clone)]
struct Group {
    lines: Vec<String>,
    tokens: u64,
}

fn source_groups(report: &ContextReport) -> Vec<Group> {
    let mut groups: Vec<_> = report
        .breakdown
        .sources
        .iter()
        .map(|source| {
            let name = source_name(&source.name);
            let mut lines = vec![format!("  {name}: ~{} tokens", tokens(source.tokens))];
            lines.extend(source.items.iter().map(|(item, value)| {
                format!("    {}: ~{} tokens", item_name(name, item), tokens(*value))
            }));
            Group {
                lines,
                tokens: source.tokens,
            }
        })
        .collect();
    groups.sort_by_key(|group| std::cmp::Reverse(group.tokens));
    groups
}

fn prompt_groups(report: &ContextReport, window: Option<u64>) -> Vec<Group> {
    report
        .breakdown
        .prompts
        .iter()
        .rev()
        .map(|prompt| {
            let mut lines = vec![format!(
                "  {}: Input ~{} · Reply ~{} · Tools ~{} · Total ~{}{}",
                prompt_label(prompt),
                tokens(prompt.input),
                tokens(prompt.reply),
                tokens(prompt.tools),
                tokens(prompt.total()),
                window.map_or_else(String::new, |window| {
                    format!(" ({})", percent(prompt.total(), window))
                })
            )];
            lines.extend(prompt.items.iter().map(|(item, value)| {
                format!(
                    "    {}: ~{} tokens",
                    item_name("Messages", item),
                    tokens(*value)
                )
            }));
            Group {
                lines,
                tokens: prompt.total(),
            }
        })
        .collect()
}

fn omitted_line(groups: &[Group], selected: &[bool]) -> Option<String> {
    let count = selected.iter().filter(|selected| !**selected).count();
    if count == 0 {
        return None;
    }
    let total = groups
        .iter()
        .zip(selected)
        .filter_map(|(group, selected)| (!*selected).then_some(group.tokens))
        .sum::<u64>();
    Some(omission(count, total))
}

fn omission(count: usize, total: u64) -> String {
    format!("  {count} omitted (~{} tokens)", tokens(total))
}

// ACP may have thousands of prompts. Account for complete groups and the
// changing omission line without rebuilding the whole report for each row.
fn select_groups(groups: &[Group], selected: &mut [bool], remaining: &mut usize) {
    let mut count = groups.len();
    let mut total = groups.iter().map(|group| group.tokens).sum::<u64>();
    let line_bytes = |count, total| {
        if count == 0 {
            0
        } else {
            1 + omission(count, total).len()
        }
    };
    let mut previous = line_bytes(count, total);
    for (group, include) in groups.iter().zip(selected) {
        let next = line_bytes(count - 1, total - group.tokens);
        let bytes = group.lines.iter().map(|line| 1 + line.len()).sum::<usize>();
        if let Some(left) = remaining.saturating_add(previous).checked_sub(bytes + next) {
            *include = true;
            *remaining = left;
            count -= 1;
            total -= group.tokens;
            previous = next;
        }
    }
}

fn render(
    fixed: &[String],
    source: &[Group],
    source_selected: &[bool],
    prompts: &[Group],
    prompt_selected: &[bool],
) -> String {
    let mut lines = fixed.to_vec();
    lines.extend(
        source
            .iter()
            .zip(source_selected)
            .filter(|(_, selected)| **selected)
            .flat_map(|(group, _)| group.lines.iter().cloned()),
    );
    if let Some(line) = omitted_line(source, source_selected) {
        lines.push(line);
    }
    lines.push("Prompts".into());
    lines.extend(
        prompts
            .iter()
            .zip(prompt_selected)
            .filter(|(_, selected)| **selected)
            .flat_map(|(group, _)| group.lines.iter().cloned()),
    );
    if let Some(line) = omitted_line(prompts, prompt_selected) {
        lines.push(line);
    }
    lines.join("\n")
}

impl ContextReport {
    pub fn lines(&self) -> Vec<(String, String)> {
        let window = valid_window(self);
        let shown_used = self.used.or(self.estimate);
        let mut lines = vec![("Context Usage".into(), String::new())];
        if !self.model.is_empty() {
            lines.push(("Model".into(), self.model.clone()));
        }
        lines.push((
            "Used".into(),
            value_with_percent(shown_used, window, !self.provider),
        ));
        for source in &self.breakdown.sources {
            lines.push((
                source_name(&source.name).into(),
                value_with_percent(Some(source.tokens), window, true),
            ));
        }
        if let Some(space) = self.space {
            lines.push(("Free space".into(), tokens(space.free)));
            lines.push(("Autocompact buffer".into(), tokens(space.buffer)));
        } else {
            lines.push(("Free space".into(), "unknown".into()));
            lines.push(("Autocompact buffer".into(), "unknown".into()));
        }

        lines.push(("Context Details".into(), String::new()));
        lines.push((
            "Window".into(),
            window.map_or_else(|| "unknown".into(), tokens),
        ));
        lines.push(("Used".into(), used_value(self)));
        lines.push((
            "Source".into(),
            if self.provider {
                "Provider usage + estimated delta".into()
            } else if self.estimate.is_some() {
                "Estimated".into()
            } else {
                "—".into()
            },
        ));
        lines.push((
            "Budget estimate".into(),
            value_with_percent(self.conservative, window, true),
        ));
        if self.used != self.estimate && self.estimate.is_some() {
            lines.push(("Estimated breakdown".into(), "available above".into()));
            lines.push((
                "Estimated input".into(),
                value_with_percent(self.estimate, window, true),
            ));
        }
        if let Some(space) = self.space {
            lines.push(("Remaining".into(), tokens(space.remaining)));
            lines.push((
                "Compact at".into(),
                format!("{} ({}%)", tokens(space.at), self.threshold),
            ));
            lines.push(("Until compact".into(), tokens(space.until)));
        } else {
            lines.push(("Remaining".into(), "unknown".into()));
            lines.push(("Compact at".into(), "unknown".into()));
            lines.push(("Until compact".into(), "unknown".into()));
        }

        lines.push(("Prompt Cache".into(), String::new()));
        lines.push((
            "Prompt cache".into(),
            if self.cache_enabled { "on" } else { "off" }.into(),
        ));
        let last_input = cache_line(self.cache.last_input_tokens);
        let last_hit = cache_line(self.cache.last_cached_input_tokens);
        lines.push((
            "Cache last".into(),
            format!(
                "{} / {} ({})",
                last_hit,
                last_input,
                hit_rate(
                    self.cache.last_cached_input_tokens,
                    self.cache.last_input_tokens
                )
            ),
        ));
        let total_incomplete = self.cache_counts_incomplete || self.cache.cache_counts_incomplete;
        let total_hit = if total_incomplete {
            "—".into()
        } else {
            tokens(self.cache.total_cached_input_tokens)
        };
        let total_rate = if total_incomplete {
            "—".into()
        } else {
            hit_rate(
                Some(self.cache.total_cached_input_tokens),
                Some(self.cache.total_input_tokens),
            )
        };
        lines.push((
            "Cache total".into(),
            format!(
                "{} / {} ({total_rate})",
                total_hit,
                tokens(self.cache.total_input_tokens)
            ),
        ));
        lines
    }

    pub fn plain_text(&self, max_bytes: Option<usize>) -> Result<String, String> {
        if !self.available() {
            if max_bytes.is_some_and(|cap| CONTEXT_UNAVAILABLE.len() > cap) {
                return Err("context report exceeds byte budget".into());
            }
            return Ok(CONTEXT_UNAVAILABLE.into());
        }

        let mut fixed = Vec::new();
        for (label, value) in self.lines() {
            if value.is_empty() {
                fixed.push(label);
            } else {
                fixed.push(format!("{label:<18} {value}"));
            }
        }
        fixed.push("Included above".into());
        fixed.push("Sources".into());

        let source = source_groups(self);
        let prompts = prompt_groups(self, valid_window(self));
        let Some(cap) = max_bytes else {
            return Ok(render(
                &fixed,
                &source,
                &vec![true; source.len()],
                &prompts,
                &vec![true; prompts.len()],
            ));
        };

        let mut source_selected = vec![false; source.len()];
        let mut prompt_selected = vec![false; prompts.len()];
        let summary_len = render(
            &fixed,
            &source,
            &source_selected,
            &prompts,
            &prompt_selected,
        )
        .len();
        let mut remaining = cap
            .checked_sub(summary_len)
            .ok_or_else(|| "context report exceeds byte budget".to_owned())?;
        select_groups(&prompts, &mut prompt_selected, &mut remaining);
        select_groups(&source, &mut source_selected, &mut remaining);
        Ok(render(
            &fixed,
            &source,
            &source_selected,
            &prompts,
            &prompt_selected,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{ConversationItem, ConversationRequest, ProviderScope, ToolCall, ToolSpec};
    use tools::ToolSnapshot;

    #[test]
    fn context_text_preserves_missing_and_zero() {
        assert_eq!(percent(4000, 64000), "6.3%");
        assert_eq!(percent(70000, 64000), "109.4%");
        assert_eq!(hit_rate(Some(0), Some(10)), "0%");
        assert_eq!(hit_rate(None, Some(10)), "—");
        assert_eq!(hit_rate(Some(0), Some(0)), "—");
        let mut report = ContextReport::default();
        assert_eq!(report.plain_text(None).unwrap(), CONTEXT_UNAVAILABLE);
        report.cache.last_input_tokens = Some(60000);
        report.cache.last_cached_input_tokens = Some(48000);
        let text = report.plain_text(None).unwrap();
        for needle in [
            "Context Usage",
            "Context Details",
            "Prompt Cache",
            "unknown",
            "80%",
        ] {
            assert!(text.contains(needle), "missing {needle} in {text}");
        }
        assert!(!text.contains("Share") && !text.contains('\u{1b}'));
    }

    #[test]
    fn context_budget_uses_conservative_estimate_for_mixed_language_input() {
        let request = ConversationRequest::new(
            ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "model"),
            vec![ConversationItem::user("abcd中文")],
            vec![],
        );
        let (estimate, breakdown) =
            super::super::breakdown::collect(&request, &[], &ToolSnapshot::default());
        let mut report = ContextReport {
            used: Some(7),
            provider: true,
            estimate: Some(estimate.input_tokens()),
            conservative: Some(estimate.conservative_input_tokens()),
            breakdown,
            ..Default::default()
        };
        for (window, budget, input) in [(Some(100), "~5 (5.0%)", "~3 (3.0%)"), (None, "~5", "~3")] {
            report.window = window;
            let lines = report.lines();
            let text = report.plain_text(None).unwrap();
            for (label, value) in [("Budget estimate", budget), ("Estimated input", input)] {
                assert!(lines.iter().any(|(k, v)| k == label && v == value));
                assert!(text
                    .lines()
                    .any(|line| line == format!("{label:<18} {value}")));
            }
        }
    }

    #[test]
    fn context_group_budget_tracks_omission_digits_and_utf8_exactly() {
        let groups: Vec<_> = (0..12)
            .map(|i| Group {
                lines: vec![format!("模型 #{i}"), "    detail".repeat(1 + i % 3)],
                tokens: 100,
            })
            .collect();
        let fixed = vec!["Usage".to_owned()];
        let render_selected = |selected: &[bool]| render(&fixed, &[], &[], &groups, selected);
        let summary = render_selected(&vec![false; groups.len()]).len();
        let full = render_selected(&vec![true; groups.len()]).len();
        for cap in summary..=full {
            let mut expected = vec![false; groups.len()];
            for i in 0..groups.len() {
                expected[i] = true;
                expected[i] = render_selected(&expected).len() <= cap;
            }
            let mut selected = vec![false; groups.len()];
            let mut remaining = cap - summary;
            select_groups(&groups, &mut selected, &mut remaining);
            assert_eq!(selected, expected);
            assert_eq!(render_selected(&selected).len() + remaining, cap);
        }
    }

    #[test]
    fn context_text_budget_keeps_complete_groups() {
        let report = ContextReport {
            window: Some(64000),
            used: Some(100),
            estimate: Some(100),
            breakdown: super::super::Breakdown {
                prompts: (0..8)
                    .map(|ordinal| PromptRow {
                        ordinal,
                        input: 10,
                        reply: 10,
                        tools: 10,
                        items: vec![("Input".into(), 10)],
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let full = report.plain_text(None).unwrap();
        let text = report.plain_text(Some(full.len() / 2)).unwrap();
        assert!(text.len() <= full.len() / 2);
        assert!(text.contains("omitted"));
        assert!(text.contains("Prompt (snapshot #8)"));
    }

    #[test]
    fn context_text_redacts_real_history_and_tools_with_utf8_byte_budget() {
        let mut items = Vec::with_capacity(220 * 3);
        for index in 0..220u64 {
            let prompt =
                format!("RAW_PROMPT_CANARY {index} /private/tandrio/secret\u{1b}[31m中文🦀");
            let call_id = format!("RAW_TOOL_CANARY_CALL_{index}");
            let mut user = ConversationItem::user(prompt);
            if let ConversationItem::User(user) = &mut user {
                user.prompt_index = Some(index + 1);
            }
            items.push(user);
            items.push(ConversationItem::assistant(
                "assistant history 中文",
                vec![ToolCall {
                    id: call_id.clone(),
                    name: "RAW_TOOL_CANARY".into(),
                    arguments: r#"{"path":"/private/tandrio/secret","key":"SECRET_KEY"}"#.into(),
                }],
            ));
            items.push(ConversationItem::tool_result(
                call_id,
                "RAW_TOOL_CANARY result /private/tandrio/secret \u{1b}[2K中文🦀",
            ));
        }
        let request = ConversationRequest::new(
            ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "model"),
            items,
            vec![ToolSpec {
                name: "RAW_TOOL_CANARY".into(),
                description: "RAW_TOOL_CANARY definition /private/tandrio/secret".into(),
                parameters: serde_json::json!({"key":"SECRET_KEY"}),
            }],
        );
        let (estimate, breakdown) =
            super::super::breakdown::collect(&request, &[], &ToolSnapshot::default());
        let report = ContextReport {
            model: "模型🦀".into(),
            window: Some(64_000),
            used: Some(estimate.input_tokens()),
            estimate: Some(estimate.input_tokens()),
            provider: true,
            threshold: 80,
            breakdown,
            ..Default::default()
        };

        let assert_public = |text: &str| {
            for needle in [
                "RAW_PROMPT_CANARY",
                "RAW_TOOL_CANARY",
                "/private/",
                "SECRET_KEY",
                "\u{1b}",
            ] {
                assert!(
                    !text.contains(needle),
                    "sensitive text leaked: {needle} in {text}"
                );
            }
        };

        let full = report.plain_text(None).unwrap();
        assert_public(&full);
        assert!(full.contains("模型🦀"));

        let cap = full.len() / 2;
        let capped = report.plain_text(Some(cap)).unwrap();
        assert!(capped.len() <= cap);
        assert!(capped.contains("模型🦀"));
        assert!(capped.contains("Prompts"));
        assert!(capped.contains("Prompt #220"));
        assert!(capped.contains("omitted"));
        assert_public(&capped);
    }
}
