//! Structural storage bounds shared by actual allocation owners.
use crate::{ConversationItem, ImageRef};
use std::mem::size_of;
fn string_bytes(value: &str, capacity: usize, copying: bool) -> usize {
    if copying {
        value.len()
    } else {
        capacity
    }
}
fn text(value: &String, copying: bool) -> usize {
    string_bytes(value, value.capacity(), copying)
}
fn optional(value: &Option<String>, copying: bool) -> usize {
    value.as_ref().map_or(0, |s| text(s, copying))
}
fn images(value: &[ImageRef], capacity: usize, copying: bool) -> usize {
    (if copying { value.len() } else { capacity })
        .saturating_mul(size_of::<ImageRef>())
        .saturating_add(
            value
                .iter()
                .map(|image| match image {
                    ImageRef::Path { path } => text(path, copying),
                    ImageRef::Url { url } => text(url, copying),
                })
                .sum::<usize>(),
        )
}
fn scope(value: &crate::ProviderScope, copying: bool) -> usize {
    text(&value.provider_id, copying).saturating_add(text(&value.model, copying))
}
fn raw(value: &crate::ProviderRawItem, copying: bool) -> usize {
    if copying {
        value.byte_len()
    } else {
        value.storage_capacity()
    }
}
fn display(value: &crate::NativeAssistantDisplay, copying: bool) -> usize {
    text(&value.id, copying)
        .saturating_add(
            value
                .stream
                .as_ref()
                .map_or(0, |span| text(&span.message_id, copying)),
        )
        .saturating_add(text(&value.source.owner.session_id, copying))
        .saturating_add(optional(&value.source.owner.executor_id, copying))
        .saturating_add(optional(&value.source.owner.turn_id, copying))
}
// serde_json uses std BTreeMap (preserve_order is disabled). Rust 1.88's
// B=6 nodes contain 11 key/value slots and up to 12 child pointers. Charging
// one full internal node per entry bounds both occupied and empty retained
// roots without guessing from serialized size. This is an explicit bound,
// not a measurement of inaccessible allocator/node capacity.
pub(crate) fn value_bytes(value: &serde_json::Value, copying: bool) -> usize {
    match value {
        serde_json::Value::String(s) => text(s, copying),
        serde_json::Value::Array(a) => (if copying { a.len() } else { a.capacity() })
            .saturating_mul(size_of::<serde_json::Value>())
            .saturating_add(a.iter().map(|v| value_bytes(v, copying)).sum::<usize>()),
        serde_json::Value::Object(map) => {
            let node = 2 * size_of::<usize>()
                + 2 * size_of::<u16>()
                + 11 * (size_of::<String>() + size_of::<serde_json::Value>())
                + 12 * size_of::<usize>();
            map.len().max(1).saturating_mul(node).saturating_add(
                map.iter()
                    .map(|(k, v)| text(k, copying).saturating_add(value_bytes(v, copying)))
                    .sum::<usize>(),
            )
        }
        _ => 0,
    }
}
pub fn item_heap_bytes(item: &ConversationItem, copying: bool) -> usize {
    match item {
        ConversationItem::System(v) => text(&v.content, copying),
        ConversationItem::User(v) => {
            let mut bytes = text(&v.content, copying)
                .saturating_add(images(&v.images, v.images.capacity(), copying))
                .saturating_add(optional(&v.created_at, copying))
                .saturating_add(optional(&v.user_authored_text, copying));
            if let Some(s) = &v.skill_invocation {
                bytes = bytes.saturating_add(
                    [
                        &s.name,
                        &s.source,
                        &s.base_directory,
                        &s.original_input,
                        &s.args_preview,
                        &s.body_preview,
                    ]
                    .iter()
                    .map(|s| text(s, copying))
                    .sum::<usize>(),
                );
            }
            if let Some(m) = &v.client_message {
                bytes = bytes
                    .saturating_add(text(&m.message_id, copying))
                    .saturating_add(text(&m.content_ref.relative_path, copying))
                    .saturating_add(text(&m.content_ref.sha256, copying));
            }
            bytes
        }
        ConversationItem::Assistant(v) => text(&v.content, copying)
            .saturating_add(optional(&v.created_at, copying))
            .saturating_add(
                (if copying {
                    v.tool_calls.len()
                } else {
                    v.tool_calls.capacity()
                })
                .saturating_mul(size_of::<crate::ToolCall>()),
            )
            .saturating_add(
                v.tool_calls
                    .iter()
                    .map(|c| {
                        text(&c.id, copying)
                            .saturating_add(text(&c.name, copying))
                            .saturating_add(text(&c.arguments, copying))
                    })
                    .sum::<usize>(),
            )
            .saturating_add(v.display.as_ref().map_or(0, |v| display(v, copying)))
            .saturating_add(match &v.phase {
                Some(crate::AssistantPhase::Other(s)) => text(s, copying),
                _ => 0,
            }),
        ConversationItem::ToolResult(v) => text(&v.tool_call_id, copying)
            .saturating_add(text(&v.content, copying))
            .saturating_add(images(&v.images, v.images.capacity(), copying))
            .saturating_add(v.display.as_ref().map_or(0, |v| value_bytes(v, copying)))
            .saturating_add(v.control.as_ref().map_or(0, |c| {
                text(&c.question_id, copying)
                    .saturating_add(text(&c.call_id, copying))
                    .saturating_add(text(&c.message, copying))
            })),
        ConversationItem::SystemReminder(v) => {
            let words = if copying {
                v.fork_file_invalidations.len()
            } else {
                v.fork_file_invalidations.capacity()
            };
            text(&v.content, copying).saturating_add(words.saturating_mul(size_of::<(u16, u64)>()))
        }
        ConversationItem::Reasoning(v) => scope(&v.scope, copying)
            .saturating_add(optional(&v.text, copying))
            .saturating_add(optional(&v.encrypted, copying))
            .saturating_add(optional(&v.id, copying))
            .saturating_add(v.raw.as_ref().map_or(0, |v| raw(v, copying))),
        ConversationItem::BackendToolCall(v) => scope(&v.scope, copying)
            .saturating_add(text(&v.id, copying))
            .saturating_add(text(&v.name, copying))
            .saturating_add(raw(&v.raw, copying))
            .saturating_add(optional(&v.summary, copying)),
        ConversationItem::SessionMeta(v) => optional(&v.title, copying),
        ConversationItem::Route(v) => {
            text(&v.provider, copying).saturating_add(text(&v.model, copying))
        }
        ConversationItem::BackgroundTaskNotice(v) => text(&v.delivery_id, copying)
            .saturating_add(text(&v.summary, copying))
            .saturating_add(
                (if copying {
                    v.entries.len()
                } else {
                    v.entries.capacity()
                })
                .saturating_mul(size_of::<crate::BackgroundTaskNoticeEntry>()),
            )
            .saturating_add(
                v.entries
                    .iter()
                    .map(|e| {
                        text(&e.task_id, copying)
                            .saturating_add(text(&e.label, copying))
                            .saturating_add(optional(&e.output_note, copying))
                    })
                    .sum::<usize>(),
            ),
        ConversationItem::AgentMessage(v) => text(&v.message_id, copying)
            .saturating_add(text(&v.sender_session_id, copying))
            .saturating_add(text(&v.sender_path, copying))
            .saturating_add(text(&v.recipient_session_id, copying))
            .saturating_add(text(&v.recipient_path, copying))
            .saturating_add(optional(&v.turn_id, copying))
            .saturating_add(text(&v.body, copying))
            .saturating_add(
                v.background_tasks
                    .as_ref()
                    .map_or(0, |report| report.heap_bytes(copying)),
            ),
        ConversationItem::TurnAborted(v) => text(&v.reason, copying),
    }
}

impl crate::BackgroundTaskReport {
    /// Heap retained by this report, or needed for a clone when copying.
    pub fn heap_bytes(&self, copying: bool) -> usize {
        [
            &self.detached_running,
            &self.detached_finished,
            &self.unresolved,
        ]
        .into_iter()
        .fold(
            {
                let count = if copying {
                    self.handoffs.len()
                } else {
                    self.handoffs.capacity()
                };
                let strings = if copying {
                    self.retained_task_ids.len()
                } else {
                    self.retained_task_ids.capacity()
                };
                let retained = self
                    .retained_task_ids
                    .iter()
                    .fold(strings.saturating_mul(size_of::<String>()), |bytes, id| {
                        bytes.saturating_add(text(id, copying))
                    });
                let base = text(&self.owner_agent_path, copying)
                    .saturating_add(retained)
                    .saturating_add(optional(&self.handoff_error, copying))
                    .saturating_add(count.saturating_mul(size_of::<crate::TransferReceipt>()));
                self.handoffs.iter().fold(base, |total, r| {
                    total
                        .saturating_add(text(&r.commit_id, copying))
                        .saturating_add(text(&r.previous_session_id, copying))
                        .saturating_add(text(&r.owner_session_id, copying))
                        .saturating_add(text(&r.task.task_id, copying))
                        .saturating_add(optional(&r.task.origin_session_id, copying))
                        .saturating_add(optional(&r.task.origin_agent_path, copying))
                        .saturating_add(optional(&r.task.command_summary, copying))
                })
            },
            |bytes, group| {
                let slots = if copying {
                    group.len()
                } else {
                    group.capacity()
                };
                group.iter().fold(
                    bytes.saturating_add(
                        slots.saturating_mul(size_of::<crate::BackgroundTaskReportEntry>()),
                    ),
                    |total, entry| {
                        total
                            .saturating_add(text(&entry.task_id, copying))
                            .saturating_add(optional(&entry.command_summary, copying))
                    },
                )
            },
        )
    }
}
