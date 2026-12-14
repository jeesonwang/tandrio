use std::collections::HashSet;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use tokio::sync::oneshot;
use unicode_width::UnicodeWidthStr;

use super::overlay_blocks_modified_char;
use crate::config::ThemePreference;
use crate::tui::card::{truncate_width, MAX_BODY_ROWS};
use crate::tui::modal_list::{backspace_query, push_query_paste, ModalListState};
use crate::tui::search_highlight::substring_spans;
use crate::tui::transcript::{format_replay_clock, reusable_user_text};
use crate::tui::{TranscriptEntry, TranscriptModel};

pub(crate) const SEARCH_HEADER_ROWS: u16 = 2;

fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

struct Prompt {
    text: String,
    time: Option<String>,
}

pub(crate) struct PromptHistory {
    prompts: Vec<Prompt>,
    matches: Vec<usize>,
    pending: Option<oneshot::Receiver<std::io::Result<Vec<Prompt>>>>,
    load_failed: bool,
}

impl PromptHistory {
    pub(crate) fn new(transcript: &TranscriptModel) -> Self {
        let mut seen = HashSet::new();
        let prompts: Vec<_> = transcript
            .entries()
            .iter()
            .rev()
            .filter_map(|entry| {
                let TranscriptEntry::User {
                    text,
                    authored_text,
                    time,
                    ..
                } = entry
                else {
                    return None;
                };
                let text = authored_text.as_ref().unwrap_or(text);
                if text.trim().is_empty() || !seen.insert(text) {
                    return None;
                }
                Some(Prompt {
                    text: text.clone(),
                    time: if transcript.show_timestamps() {
                        time.clone()
                    } else {
                        None
                    },
                })
            })
            .collect();
        let matches = (0..prompts.len()).collect();
        Self {
            prompts,
            matches,
            pending: None,
            load_failed: false,
        }
    }

    pub(crate) fn load(directory: PathBuf, show_timestamps: bool) -> Self {
        let (sender, receiver) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let result = read_prompts(&directory, show_timestamps, || sender.is_closed());
            let _ = sender.send(result);
        });
        Self {
            prompts: Vec::new(),
            matches: Vec::new(),
            pending: Some(receiver),
            load_failed: false,
        }
    }

    pub(crate) fn poll(&mut self, list: &mut ModalListState) -> bool {
        let Some(pending) = &mut self.pending else {
            return false;
        };
        match pending.try_recv() {
            Ok(Ok(prompts)) => self.prompts = prompts,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            _ => self.load_failed = true,
        }
        self.pending = None;
        self.filter(list);
        true
    }

    pub(crate) fn loading(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn match_count(&self) -> usize {
        self.matches.len()
    }

    pub(crate) fn body_row_count(&self) -> usize {
        self.matches.len().clamp(1, MAX_BODY_ROWS)
    }

    pub(crate) fn selected(&self, list: &ModalListState) -> Option<&str> {
        self.matches
            .get(list.selected)
            .map(|&index| self.prompts[index].text.as_str())
    }

    pub(crate) fn move_selection(&self, list: &mut ModalListState, delta: isize) {
        list.selected = list
            .selected
            .saturating_add_signed(delta)
            .min(self.matches.len().saturating_sub(1));
    }

    pub(crate) fn handle_key(&mut self, list: &mut ModalListState, key: KeyEvent, page: isize) {
        match key.code {
            KeyCode::Up => self.move_selection(list, -1),
            KeyCode::Down => self.move_selection(list, 1),
            KeyCode::Char('r' | 'R') if key.modifiers == KeyModifiers::CONTROL => {
                self.move_selection(list, 1)
            }
            KeyCode::PageUp => self.move_selection(list, -page),
            KeyCode::PageDown => self.move_selection(list, page),
            KeyCode::Home => list.selected = 0,
            KeyCode::End => list.selected = self.matches.len().saturating_sub(1),
            KeyCode::Backspace if !list.query.is_empty() => {
                backspace_query(list);
                self.filter(list);
            }
            KeyCode::Char('u' | 'U') if key.modifiers == KeyModifiers::CONTROL => {
                list.query.clear();
                self.filter(list);
            }
            KeyCode::Char(ch) if !ch.is_control() && !overlay_blocks_modified_char(&key) => {
                list.query.push(ch);
                self.filter(list);
            }
            _ => {}
        }
    }

    pub(crate) fn paste_query(&mut self, list: &mut ModalListState, text: &str) {
        list.search_active = true;
        push_query_paste(
            list,
            text.chars()
                .map(|ch| if ch.is_whitespace() { ' ' } else { ch }),
        );
        self.filter(list);
    }

    fn filter(&mut self, list: &mut ModalListState) {
        let query = list.query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        self.matches.clear();
        for (index, prompt) in self.prompts.iter().enumerate() {
            if words.is_empty() {
                self.matches.push(index);
            } else {
                let text = prompt.text.to_lowercase();
                if words.iter().all(|&word| text.contains(word)) {
                    self.matches.push(index);
                }
            }
        }
        list.selected = 0;
        list.scroll = 0;
    }

    pub(crate) fn render_card_rows(
        &self,
        theme: ThemePreference,
        list: &ModalListState,
        width: usize,
    ) -> Vec<Line<'static>> {
        let colors = theme.colors();
        if width == 0 {
            return Vec::new();
        }
        if self.matches.is_empty() {
            let message = if self.pending.is_some() {
                "Loading prompt history…"
            } else if self.load_failed {
                "Could not read prompt history"
            } else if self.prompts.is_empty() {
                "No sent prompts yet"
            } else {
                "No matching prompts"
            };
            return vec![Line::from(Span::styled(
                truncate_width(message, width),
                Style::default().fg(rgb(colors.dim)),
            ))];
        }

        let query = list.query.trim();
        let base_style = Style::default().fg(rgb(colors.fg));
        let dim_style = Style::default().fg(rgb(colors.dim));
        self.matches
            .iter()
            .map(|&index| {
                let prompt = &self.prompts[index];
                let label = tools::sanitize_display_text(&prompt.text)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let time = prompt.time.as_deref().unwrap_or("");
                let time_w = UnicodeWidthStr::width(time);
                if !time.is_empty() && width >= time_w.saturating_add(6) {
                    let max_label = width.saturating_sub(time_w).saturating_sub(2);
                    let shown = truncate_width(&label, max_label);
                    let shown_w = UnicodeWidthStr::width(shown.as_str());
                    let gap = width.saturating_sub(shown_w).saturating_sub(time_w).max(2);
                    let mut spans = substring_spans(theme, &label, &shown, query, base_style);
                    spans.push(Span::raw(" ".repeat(gap)));
                    spans.push(Span::styled(time.to_string(), dim_style));
                    Line::from(spans)
                } else {
                    let shown = truncate_width(&label, width);
                    Line::from(substring_spans(theme, &label, &shown, query, base_style))
                }
            })
            .collect()
    }
}

fn read_prompts(
    directory: &Path,
    show_timestamps: bool,
    cancelled: impl Fn() -> bool,
) -> std::io::Result<Vec<Prompt>> {
    let mut entries = Vec::new();
    let now = Local::now();
    for path in chat::list_session_paths(directory)? {
        if cancelled() {
            break;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(users) = chat::read_session_user_items(&path) else {
            continue;
        };
        let modified = metadata.modified().ok().map(DateTime::<Local>::from);
        for user in users.iter().rev() {
            let text = reusable_user_text(user);
            if !text.trim().is_empty() {
                let created_at = user
                    .created_at
                    .as_deref()
                    .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
                    .map(|time| time.with_timezone(&Local));
                let time = if show_timestamps {
                    user.created_at
                        .as_deref()
                        .and_then(|time| format_replay_clock(time, now))
                } else {
                    None
                };
                entries.push((
                    created_at.or(modified),
                    Prompt {
                        text: text.into(),
                        time,
                    },
                ));
            }
        }
    }
    entries.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    let mut seen = HashSet::new();
    entries.retain(|(_, prompt)| seen.insert(prompt.text.clone()));
    Ok(entries.into_iter().map(|(_, prompt)| prompt).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ConversationItem;
    use serde_json::json;

    #[test]
    fn ctrl_r_prompt_history_keeps_current_prompts_when_the_archive_is_missing_or_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let (_, path) = chat::create_session_file(dir.path()).unwrap();
        let row =
            serde_json::to_string(&ConversationItem::indexed_user("Current prompt", 2)).unwrap();
        std::fs::write(&path, row).unwrap();
        let archive = chat::rewind_history_path(&path);
        let partial =
            "{\"type\":\"user\",\"content\":\"Partial archive\",\"prompt_index\":2}\ninvalid json";
        for contents in [
            None,
            Some("{\"schema_version\":4}\ninvalid json\n"),
            Some(partial),
            Some(&format!("{partial}\n")),
        ] {
            if let Some(contents) = contents {
                std::fs::write(&archive, contents).unwrap();
            }
            let prompts = read_prompts(dir.path(), false, || false).unwrap();
            assert_eq!(prompts.len(), 1);
            assert_eq!(prompts[0].text, "Current prompt");
        }
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_r_prompt_history_skips_symlinked_rewind_archives() {
        let dir = tempfile::tempdir().unwrap();
        let (_, path) = chat::create_session_file(dir.path()).unwrap();
        let unrelated = dir.path().join("other-history");
        for (path, index, text) in [
            (&path, 2, "Current prompt"),
            (&unrelated, 1, "Unrelated prompt"),
        ] {
            std::fs::write(
                path,
                serde_json::to_vec(&ConversationItem::indexed_user(text, index)).unwrap(),
            )
            .unwrap();
        }
        std::os::unix::fs::symlink(unrelated, chat::rewind_history_path(&path)).unwrap();

        let prompts = read_prompts(dir.path(), false, || false).unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].text, "Current prompt");
    }

    #[tokio::test]
    async fn ctrl_r_prompt_history_reads_archived_and_live_turns_after_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let (_, path) = chat::create_session_file(dir.path()).unwrap();
        let chat = chat::ChatStateHandle::load(path, "system".into())
            .await
            .unwrap();
        for (index, text) in [(1, "Archived prompt"), (2, "Shared prompt")] {
            chat.push_item(ConversationItem::indexed_user(text, index))
                .await
                .unwrap();
        }
        let live = chat.items().await.unwrap();
        chat.capture_rewind_history(&live).await.unwrap();
        chat.replace_items(chat::assemble_compacted_history(&live, "summary").unwrap())
            .await
            .unwrap();
        chat.push_item(ConversationItem::indexed_user("Latest prompt", 3))
            .await
            .unwrap();

        let prompts = read_prompts(dir.path(), false, || false).unwrap();
        assert_eq!(
            prompts
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            ["Latest prompt", "Shared prompt", "Archived prompt"]
        );
    }

    #[tokio::test]
    async fn ctrl_r_prompt_history_recovers_only_text_blocks_from_legacy_acp_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let (_, path) = chat::create_session_file(dir.path()).unwrap();
        let store = chat::ClientContentStore::open(&path).unwrap();
        let resource = json!({"type":"resource", "resource":{"text":"private file body", "uri":"file:///note"}});
        let mut rows = Vec::new();
        for blocks in [
            vec![
                json!({"type":"text", "text":"Read literal [Image #1]"}),
                resource.clone(),
                json!({"type":"resource_link", "name":"private link", "uri":"file:///link"}),
                json!({"type":"text", "text":" and explain it."}),
            ],
            vec![resource],
        ] {
            let staged = store.stage(blocks).await.unwrap();
            let prepared = store.publish_ready(staged).await.unwrap();
            rows.push(json!({"type":"user", "content":"Model input with private file body",
                "client_message":{"message_id":"msg", "history_epoch":0, "content_ref":prepared.content_ref()}}).to_string());
        }
        std::fs::write(&path, rows.join("\n")).unwrap();
        // The same references are unavailable in a different session.
        let (_, missing) = chat::create_session_file(dir.path()).unwrap();
        std::fs::write(&missing, &rows[0]).unwrap();

        let prompts = read_prompts(dir.path(), false, || false).unwrap();
        assert_eq!(
            prompts
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            ["Read literal [Image #1]\n and explain it."]
        );
        assert!(!missing.with_extension("jsonl.client").exists());
    }
}
