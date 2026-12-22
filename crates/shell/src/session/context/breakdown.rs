use std::collections::HashMap;
use std::ops::Range;

use agent::{PartKind, PromptSpan};
use protocol::{ConversationItem, ConversationRequest, ToolChoice};
use sampler::TokenPart;
use tools::{ToolOrigin, ToolSnapshot};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Breakdown {
    pub sources: Vec<SourceRow>,
    pub prompts: Vec<PromptRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRow {
    pub name: String,
    pub tokens: u64,
    pub items: Vec<(String, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptRow {
    pub index: Option<u64>,
    pub ordinal: usize,
    pub input: u64,
    pub reply: u64,
    pub tools: u64,
    pub items: Vec<(String, u64)>,
}

impl PromptRow {
    pub fn total(&self) -> u64 {
        self.input
            .saturating_add(self.reply)
            .saturating_add(self.tools)
    }
}

#[derive(Clone, Copy)]
enum PromptField {
    Input,
    Reply,
    Tools,
}

#[derive(Clone)]
enum Target {
    Prompt {
        ordinal: usize,
        field: PromptField,
    },
    Source {
        name: &'static str,
        item: String,
    },
    Other,
    System {
        content_len: usize,
        spans: Vec<PromptSpan>,
    },
}

#[derive(Clone)]
struct Attribution {
    target: Target,
    item: String,
}

#[derive(Default)]
struct ItemAttribution {
    body: Option<Attribution>,
    images: Option<Attribution>,
    calls: Vec<Option<Attribution>>,
}

struct PromptState {
    prompts: Vec<PromptRow>,
    current: Option<usize>,
    calls: HashMap<String, Option<usize>>,
}

impl PromptState {
    fn new() -> Self {
        Self {
            prompts: Vec::new(),
            current: None,
            calls: HashMap::new(),
        }
    }

    fn start(&mut self, index: Option<u64>) -> usize {
        let ordinal = self.prompts.len();
        self.prompts.push(PromptRow {
            index,
            ordinal,
            ..PromptRow::default()
        });
        self.current = Some(ordinal);
        ordinal
    }

    fn prompt_for_user(&mut self, index: Option<u64>, interjection: bool) -> usize {
        if interjection {
            if let Some(current) = self.current {
                return current;
            }
        }
        if let Some(index) = index {
            if let Some(current) = self.current {
                if self.prompts[current].index == Some(index) {
                    return current;
                }
            }
        }
        self.start(index)
    }

    fn reset_after_summary(&mut self) {
        self.current = None;
        self.calls.clear();
    }

    fn register_call(&mut self, id: &str, prompt: Option<usize>) {
        match self.calls.get_mut(id) {
            Some(existing) => *existing = None,
            None => {
                self.calls.insert(id.to_owned(), prompt);
            }
        }
    }

    fn register_or_reuse_call(&mut self, id: &str, prompt: Option<usize>) -> Option<usize> {
        if let Some(existing) = self.calls.get(id) {
            return *existing;
        }
        self.calls.insert(id.to_owned(), prompt);
        prompt
    }

    fn call_prompt(&self, id: &str) -> Option<usize> {
        self.calls.get(id).copied().flatten()
    }
}

pub(in crate::session) fn collect(
    req: &ConversationRequest,
    parts: &[agent::PromptSpan],
    tools: &ToolSnapshot,
) -> (sampler::RequestTokenEstimate, Breakdown) {
    let (roles, mut prompts) = prelabel_items(req, parts);
    let tool_sources = req
        .tools
        .iter()
        .map(|tool| tool_source(tools, &tool.name))
        .collect::<Vec<_>>();
    let choice_source = match &req.tool_choice {
        ToolChoice::Named(name) => tool_source(tools, name),
        _ => None,
    };
    let mut breakdown = Breakdown {
        sources: Vec::new(),
        prompts: std::mem::take(&mut prompts),
    };

    let estimate = sampler::estimate_with_parts(req, |part, range| {
        let (attribution, label) = match part {
            TokenPart::Body(index) => roles
                .get(index)
                .and_then(|role| role.body.clone())
                .map(|attr| (Some(attr.clone()), attr.item)),
            TokenPart::Image(index, image) => roles
                .get(index)
                .and_then(|role| role.images.clone())
                .map(|mut attr| {
                    attr.item = format!("{} image #{}", attr.item, image + 1);
                    (Some(attr.clone()), attr.item)
                }),
            TokenPart::Call(index, call) => roles
                .get(index)
                .and_then(|role| role.calls.get(call).and_then(Clone::clone))
                .map(|attr| (Some(attr.clone()), attr.item)),
            TokenPart::Definition(index) => tool_sources
                .get(index)
                .and_then(Clone::clone)
                .map(|source| (Some(source.clone()), source.item)),
            TokenPart::Choice => choice_source
                .clone()
                .map(|source| (Some(source.clone()), source.item)),
        }
        .unwrap_or_else(|| {
            (
                Some(Attribution {
                    target: Target::Other,
                    item: "Other context".to_owned(),
                }),
                "Other context".to_owned(),
            )
        });

        if let Some(attribution) = attribution {
            if let Target::System { content_len, spans } = &attribution.target {
                credit_system(
                    &mut breakdown,
                    range,
                    *content_len,
                    spans.as_slice(),
                    &attribution.item,
                );
            } else {
                credit(&mut breakdown, &attribution, &label, credit_range(range));
            }
        }
    });

    finish_sort(&mut breakdown);
    (estimate, breakdown)
}

fn prelabel_items(
    req: &ConversationRequest,
    parts: &[PromptSpan],
) -> (Vec<ItemAttribution>, Vec<PromptRow>) {
    let mut state = PromptState::new();
    let mut roles = Vec::with_capacity(req.items.len());
    for item in &req.items {
        let mut role = ItemAttribution::default();
        match item {
            ConversationItem::System(system) => {
                role.body = Some(Attribution {
                    target: Target::System {
                        content_len: system.content.len(),
                        spans: if valid_spans(&system.content, parts) {
                            parts.to_vec()
                        } else {
                            Vec::new()
                        },
                    },
                    item: "System prompt".to_owned(),
                });
            }
            ConversationItem::User(user) => {
                if item.is_environment_context() {
                    let attr = source("Environment", "Environment context");
                    role.body = Some(attr.clone());
                    role.images = Some(attr);
                } else {
                    let prompt = state.prompt_for_user(user.prompt_index, user.interjection);
                    let attr = prompt_attr(prompt, PromptField::Input, "Input");
                    role.body = Some(attr.clone());
                    role.images = Some(attr);
                }
            }
            ConversationItem::Assistant(assistant) => {
                role.body = Some(prompt_or_other(state.current, PromptField::Reply, "Reply"));
                for call in &assistant.tool_calls {
                    let attr = prompt_or_other(
                        state.current,
                        PromptField::Tools,
                        &format!("Call {}", call.id),
                    );
                    role.calls.push(Some(attr));
                    let prompt = state.current;
                    state.register_call(&call.id, prompt);
                }
            }
            ConversationItem::ToolResult(result) => {
                let attr = match state.call_prompt(&result.tool_call_id) {
                    Some(prompt) => prompt_attr(
                        prompt,
                        PromptField::Tools,
                        &format!("Tool result {}", result.tool_call_id),
                    ),
                    None => other_attr("Other context"),
                };
                role.body = Some(attr.clone());
                role.images = Some(attr);
            }
            ConversationItem::SystemReminder(reminder) => {
                if reminder.compaction_summary {
                    let attr = source("Compaction summary", "Compaction summary");
                    role.body = Some(attr.clone());
                    role.images = Some(attr);
                    state.reset_after_summary();
                } else {
                    let attr = other_attr("Other context");
                    role.body = Some(attr.clone());
                    role.images = Some(attr);
                }
            }
            ConversationItem::Reasoning(reasoning) => {
                role.body = Some(prompt_or_other(
                    state.current,
                    PromptField::Reply,
                    "Reasoning",
                ));
                let _ = reasoning;
            }
            ConversationItem::BackendToolCall(call) => {
                let prompt = state.register_or_reuse_call(&call.id, state.current);
                let attr = match prompt {
                    Some(prompt) => prompt_attr(
                        prompt,
                        PromptField::Tools,
                        &format!("Backend tool {}", call.name),
                    ),
                    None => other_attr("Other context"),
                };
                role.body = Some(attr);
            }
            ConversationItem::SessionMeta(_) | ConversationItem::Route(_) => {}
            ConversationItem::BackgroundTaskNotice(_)
            | ConversationItem::AgentMessage(_)
            | ConversationItem::TurnAborted(_) => {
                role.body = Some(other_attr("Other context"));
            }
        }
        roles.push(role);
    }
    (roles, state.prompts)
}

fn valid_spans(content: &str, spans: &[PromptSpan]) -> bool {
    if spans.is_empty() {
        return false;
    }
    let mut cursor = 0usize;
    for span in spans {
        if span.bytes.start != cursor
            || span.bytes.end < span.bytes.start
            || span.bytes.end > content.len()
            || !content.is_char_boundary(span.bytes.start)
            || !content.is_char_boundary(span.bytes.end)
        {
            return false;
        }
        cursor = span.bytes.end;
    }
    cursor == content.len()
}

fn prompt_attr(ordinal: usize, field: PromptField, item: &str) -> Attribution {
    Attribution {
        target: Target::Prompt { ordinal, field },
        item: item.to_owned(),
    }
}

fn prompt_or_other(current: Option<usize>, field: PromptField, item: &str) -> Attribution {
    current.map_or_else(
        || other_attr("Other context"),
        |ordinal| prompt_attr(ordinal, field, item),
    )
}

fn other_attr(item: &str) -> Attribution {
    Attribution {
        target: Target::Other,
        item: item.to_owned(),
    }
}

fn source(name: &'static str, item: &str) -> Attribution {
    Attribution {
        target: Target::Source {
            name,
            item: item.to_owned(),
        },
        item: item.to_owned(),
    }
}

fn tool_source(snapshot: &ToolSnapshot, name: &str) -> Option<Attribution> {
    let registered = snapshot
        .scope_allowed_tools()
        .find(|(registered_name, _)| *registered_name == name)
        .map(|(_, registered)| registered);
    let (source_name, item) = match registered.map(|registered| &registered.origin) {
        Some(ToolOrigin::Builtin | ToolOrigin::SkillLoader) => ("Built-in tools", name.to_owned()),
        Some(ToolOrigin::Mcp { server, .. }) => ("MCP tools", format!("{name} ({server})")),
        None => ("Other tools", name.to_owned()),
    };
    Some(source(source_name, &item))
}

fn credit_range(range: Range<usize>) -> u64 {
    range
        .end
        .div_ceil(4)
        .saturating_sub(range.start.div_ceil(4)) as u64
}

fn credit_system(
    breakdown: &mut Breakdown,
    range: Range<usize>,
    content_len: usize,
    spans: &[PromptSpan],
    parent_item: &str,
) {
    if spans.is_empty() {
        credit(
            breakdown,
            &source("System prompt", parent_item),
            parent_item,
            credit_range(range),
        );
        return;
    }
    let mut cursor = range.start;
    for span in spans {
        let start = range
            .start
            .saturating_add(span.bytes.start.min(content_len));
        let end = range.start.saturating_add(span.bytes.end.min(content_len));
        if end > start {
            let source_name = match span.kind {
                PartKind::System => "System prompt",
                PartKind::Project => "Project instructions",
                PartKind::Extension => "Skills / Extensions",
            };
            let attr = source(source_name, &span.label);
            credit(breakdown, &attr, &span.label, credit_range(start..end));
            cursor = end;
        }
    }
    if cursor < range.end {
        credit(
            breakdown,
            &source("System prompt", parent_item),
            parent_item,
            credit_range(cursor..range.end),
        );
    }
}

fn credit(breakdown: &mut Breakdown, attribution: &Attribution, item: &str, tokens: u64) {
    if tokens == 0 {
        return;
    }
    match &attribution.target {
        Target::Prompt { ordinal, field } => {
            let prompt = &mut breakdown.prompts[*ordinal];
            match field {
                PromptField::Input => prompt.input = prompt.input.saturating_add(tokens),
                PromptField::Reply => prompt.reply = prompt.reply.saturating_add(tokens),
                PromptField::Tools => prompt.tools = prompt.tools.saturating_add(tokens),
            }
            add_item(&mut prompt.items, item, tokens);
            add_source(&mut breakdown.sources, "Messages", item, tokens);
        }
        Target::Source {
            name,
            item: source_item,
        } => {
            add_source(&mut breakdown.sources, name, source_item, tokens);
        }
        Target::Other => add_source(&mut breakdown.sources, "Other context", item, tokens),
        Target::System { .. } => unreachable!("system attribution is split before crediting"),
    }
}

fn add_source(sources: &mut Vec<SourceRow>, name: &str, item: &str, tokens: u64) {
    let Some(source) = sources.iter_mut().find(|source| source.name == name) else {
        sources.push(SourceRow {
            name: name.to_owned(),
            tokens,
            items: vec![(item.to_owned(), tokens)],
        });
        return;
    };
    source.tokens = source.tokens.saturating_add(tokens);
    add_item(&mut source.items, item, tokens);
}

fn add_item(items: &mut Vec<(String, u64)>, name: &str, tokens: u64) {
    if let Some((_, value)) = items.iter_mut().find(|(item, _)| item == name) {
        *value = value.saturating_add(tokens);
    } else {
        items.push((name.to_owned(), tokens));
    }
}

fn finish_sort(breakdown: &mut Breakdown) {
    breakdown
        .sources
        .sort_by(|left, right| left.name.cmp(&right.name));
    for source in &mut breakdown.sources {
        source.items.sort_by(|left, right| left.0.cmp(&right.0));
    }
    breakdown.prompts.sort_by_key(|prompt| prompt.ordinal);
    for prompt in &mut breakdown.prompts {
        prompt.items.sort_by(|left, right| left.0.cmp(&right.0));
    }
}

#[cfg(test)]
pub(in crate::session) fn check_totals(
    breakdown: &Breakdown,
    estimate: sampler::RequestTokenEstimate,
) {
    assert_eq!(
        breakdown
            .sources
            .iter()
            .map(|source| source.tokens)
            .sum::<u64>(),
        estimate.input_tokens()
    );
    let messages = breakdown
        .sources
        .iter()
        .find(|source| source.name == "Messages")
        .map_or(0, |source| source.tokens);
    assert_eq!(
        breakdown.prompts.iter().map(PromptRow::total).sum::<u64>(),
        messages
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    struct McpStub;

    #[async_trait::async_trait]
    impl tools::ErasedTool for McpStub {
        fn id(&self) -> &str {
            "remote__echo"
        }

        fn definition(&self) -> protocol::ToolSpec {
            protocol::ToolSpec {
                name: self.id().into(),
                description: "mcp description".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        async fn call(
            &self,
            _: tools::ToolContext,
            args: serde_json::Value,
        ) -> tools::ToolRunResult {
            tools::ToolRunResult::new(true, args.to_string(), "echo")
        }
    }

    fn request(items: Vec<ConversationItem>) -> ConversationRequest {
        ConversationRequest::new(
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "model"),
            items,
            vec![],
        )
    }

    fn user_with_prompt_index(content: &str, prompt_index: u64) -> ConversationItem {
        let mut item = ConversationItem::user(content);
        if let ConversationItem::User(user) = &mut item {
            user.prompt_index = Some(prompt_index);
        }
        item
    }

    #[test]
    fn collect_preserves_message_totals_and_call_pairing() {
        let req = request(vec![
            ConversationItem::user("ask"),
            ConversationItem::assistant(
                "answer",
                vec![protocol::ToolCall {
                    id: "call-1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("call-1", "result"),
        ]);
        let (estimate, breakdown) = collect(&req, &[], &ToolSnapshot::default());
        check_totals(&breakdown, estimate);
        assert_eq!(breakdown.prompts.len(), 1);
        assert!(breakdown.prompts[0].tools > 0);
    }

    #[test]
    fn images_credit_the_retained_parent() {
        let user = protocol::UserItem {
            content: "look".into(),
            images: vec![protocol::ImageRef::Url { url: "x".into() }],
            prompt_index: Some(1),
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text: None,
        };
        let req = request(vec![ConversationItem::User(user)]);
        let (estimate, breakdown) = collect(&req, &[], &ToolSnapshot::default());
        check_totals(&breakdown, estimate);
        assert!(breakdown.prompts[0].input >= 6_000);
        assert!(breakdown.prompts[0]
            .items
            .iter()
            .any(|(name, tokens)| name.contains("image") && *tokens == 6_000));
    }

    #[test]
    fn system_spans_use_recorded_kinds_without_searching_text() {
        let content = "abcdefgh";
        let req = request(vec![ConversationItem::system(content)]);
        let parts = vec![
            PromptSpan {
                bytes: 0..4,
                kind: PartKind::System,
                label: "System prompt".into(),
            },
            PromptSpan {
                bytes: 4..8,
                kind: PartKind::Project,
                label: "Project instructions".into(),
            },
        ];
        let (estimate, breakdown) = collect(&req, &parts, &ToolSnapshot::default());
        check_totals(&breakdown, estimate);
        assert_eq!(estimate.input_tokens(), 2);
        assert_eq!(
            breakdown.sources,
            vec![
                SourceRow {
                    name: "Project instructions".into(),
                    tokens: 1,
                    items: vec![("Project instructions".into(), 1)],
                },
                SourceRow {
                    name: "System prompt".into(),
                    tokens: 1,
                    items: vec![("System prompt".into(), 1)],
                },
            ]
        );
        assert!(breakdown.prompts.is_empty());
    }

    #[test]
    fn backend_calls_and_results_follow_ids_across_prompt_rounds() {
        let scope =
            protocol::ProviderScope::new(protocol::ApiBackend::Responses, "openai", "model");
        let foreign_scope =
            protocol::ProviderScope::new(protocol::ApiBackend::Responses, "other", "model");
        let mut backend_result = protocol::ConversationItem::tool_result("backend-1", "found");
        if let ConversationItem::ToolResult(result) = &mut backend_result {
            result.images.push(protocol::ImageRef::Url {
                url: "image".into(),
            });
        }
        let mut req = ConversationRequest::new(
            scope.clone(),
            vec![
                ConversationItem::Reasoning(protocol::ReasoningItem {
                    scope: foreign_scope.clone(),
                    text: Some("foreign reasoning".into()),
                    encrypted: None,
                    id: Some("foreign-reasoning".into()),
                    raw: None,
                    duration_ms: None,
                }),
                ConversationItem::BackendToolCall(protocol::BackendToolCallItem {
                    scope: foreign_scope,
                    id: "foreign-backend".into(),
                    name: "web_search_call".into(),
                    raw: protocol::ProviderRawItem::new(
                        r#"{"type":"web_search_call","status":"completed"}"#.into(),
                    )
                    .unwrap(),
                    summary: None,
                }),
                user_with_prompt_index("first", 10),
                ConversationItem::assistant(
                    "reply",
                    vec![protocol::ToolCall {
                        id: "local-1".into(),
                        name: "tool".into(),
                        arguments: "{}".into(),
                    }],
                ),
                ConversationItem::tool_result("local-1", "done"),
                user_with_prompt_index("second", 11),
                ConversationItem::BackendToolCall(protocol::BackendToolCallItem {
                    scope,
                    id: "backend-1".into(),
                    name: "web_search_call".into(),
                    raw: protocol::ProviderRawItem::new(
                        r#"{"type":"web_search_call","status":"completed"}"#.into(),
                    )
                    .unwrap(),
                    summary: None,
                }),
                backend_result,
                ConversationItem::system_reminder("notice"),
                ConversationItem::tool_result("orphan", "lost"),
            ],
            vec![protocol::ToolSpec {
                name: "tool".into(),
                description: "desc".into(),
                parameters: serde_json::json!({}),
            }],
        );
        req.tool_choice = protocol::ToolChoice::Named("tool".into());

        let (estimate, breakdown) = collect(&req, &[], &ToolSnapshot::default());
        check_totals(&breakdown, estimate);
        assert_eq!(estimate.input_tokens(), 6_026);
        assert_eq!(
            breakdown.sources,
            vec![
                SourceRow {
                    name: "Messages".into(),
                    tokens: 6_020,
                    items: vec![
                        ("Backend tool web_search_call".into(), 12),
                        ("Call local-1".into(), 1),
                        ("Input".into(), 4),
                        ("Reply".into(), 1),
                        ("Tool result backend-1".into(), 1),
                        ("Tool result backend-1 image #1".into(), 6_000),
                        ("Tool result local-1".into(), 1),
                    ],
                },
                SourceRow {
                    name: "Other context".into(),
                    tokens: 2,
                    items: vec![("Other context".into(), 2)],
                },
                SourceRow {
                    name: "Other tools".into(),
                    tokens: 4,
                    items: vec![("tool".into(), 4)],
                },
            ]
        );
        assert_eq!(
            breakdown.prompts,
            vec![
                PromptRow {
                    index: Some(10),
                    ordinal: 0,
                    input: 2,
                    reply: 1,
                    tools: 2,
                    items: vec![
                        ("Call local-1".into(), 1),
                        ("Input".into(), 2),
                        ("Reply".into(), 1),
                        ("Tool result local-1".into(), 1),
                    ],
                },
                PromptRow {
                    index: Some(11),
                    ordinal: 1,
                    input: 2,
                    reply: 0,
                    tools: 6_013,
                    items: vec![
                        ("Backend tool web_search_call".into(), 12),
                        ("Input".into(), 2),
                        ("Tool result backend-1".into(), 1),
                        ("Tool result backend-1 image #1".into(), 6_000),
                    ],
                },
            ]
        );
    }

    #[test]
    fn definitions_and_choice_use_registered_tool_origins() {
        let mut bridge = tools::ToolBridge::mvp();
        bridge.register_skill_loader(Arc::new(skills::SkillCatalog::default()));
        bridge
            .replace_mcp_tools(
                1,
                vec![tools::RegisteredTool {
                    tool: Arc::new(McpStub),
                    origin: tools::ToolOrigin::Mcp {
                        server: "remote".into(),
                        tool: "echo".into(),
                        config_fingerprint: "test".into(),
                    },
                    access: tools::RegistrationAccess::Mcp,
                }],
            )
            .unwrap();
        let mut req = ConversationRequest::new(
            protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "model"),
            vec![user_with_prompt_index("prompt", 3)],
            vec![
                protocol::ToolSpec {
                    name: "read_file".into(),
                    description: "builtin description".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
                protocol::ToolSpec {
                    name: "load_skill".into(),
                    description: "skill description".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
                protocol::ToolSpec {
                    name: "remote__echo".into(),
                    description: "mcp description".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
            ],
        );
        req.tool_choice = protocol::ToolChoice::Named("remote__echo".into());

        let (estimate, breakdown) = collect(&req, &[], &bridge.snapshot());
        check_totals(&breakdown, estimate);
        assert_eq!(estimate.input_tokens(), 38);
        assert_eq!(
            breakdown.sources,
            vec![
                SourceRow {
                    name: "Built-in tools".into(),
                    tokens: 22,
                    items: vec![("load_skill".into(), 11), ("read_file".into(), 11)],
                },
                SourceRow {
                    name: "MCP tools".into(),
                    tokens: 14,
                    items: vec![("remote__echo (remote)".into(), 14)],
                },
                SourceRow {
                    name: "Messages".into(),
                    tokens: 2,
                    items: vec![("Input".into(), 2)],
                },
            ]
        );
        assert_eq!(
            breakdown.prompts,
            vec![PromptRow {
                index: Some(3),
                ordinal: 0,
                input: 2,
                reply: 0,
                tools: 0,
                items: vec![("Input".into(), 2)],
            }]
        );
    }
}
