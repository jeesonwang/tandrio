use serde::{Deserialize, Serialize};

pub mod chat_completions;
pub mod messages;
pub mod responses;

pub use chat_completions::encode_chat_completions;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItem {
    System(SystemItem),
    User(UserItem),
    Assistant(AssistantItem),
    ToolResult(ToolResultItem),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemItem {
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserItem {
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssistantItem {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolResultItem {
    pub tool_call_id: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

pub type ToolDefinition = ToolSpec;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationRequest {
    pub items: Vec<ConversationItem>,
    pub tools: Vec<ToolSpec>,
    pub model: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationResponse {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
}

/// Providers that validate `function.arguments` reject the whole request.
/// Execution still sees the original text and writes an error ToolResult.
pub fn sanitize_tool_arguments(_id: &str, _name: &str, arguments: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(value) if value.is_object() => arguments.to_string(),
        _ => "{}".to_string(),
    }
}

impl ConversationItem {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System(SystemItem {
            content: content.into(),
        })
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: content.into(),
        })
    }
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self::Assistant(AssistantItem {
            content: content.into(),
            tool_calls,
        })
    }
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::ToolResult(ToolResultItem {
            tool_call_id: tool_call_id.into(),
            content: content.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_tagged_roundtrip() {
        let items = vec![
            ConversationItem::System(SystemItem {
                content: "sys".into(),
            }),
            ConversationItem::User(UserItem {
                content: "hi".into(),
            }),
            ConversationItem::Assistant(AssistantItem {
                content: "ok".into(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"target_file":"a.rs"}"#.into(),
                }],
            }),
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: "c1".into(),
                content: "fn main() {}".into(),
            }),
        ];
        let line = serde_json::to_string(&items[2]).unwrap();
        assert!(line.contains(r#""type":"assistant""#));
        assert!(line.contains(r#""name":"read_file""#));
        let back: ConversationItem = serde_json::from_str(&line).unwrap();
        match back {
            ConversationItem::Assistant(a) => {
                assert_eq!(a.tool_calls[0].arguments, r#"{"target_file":"a.rs"}"#);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn sanitize_invalid_arguments_becomes_empty_object() {
        assert_eq!(sanitize_tool_arguments("c1", "bash", "not-json"), "{}");
        assert_eq!(
            sanitize_tool_arguments("c1", "bash", r#"{"command":"ls"}"#),
            r#"{"command":"ls"}"#
        );
        for non_object in ["null", "[]", "\"text\"", "42"] {
            assert_eq!(sanitize_tool_arguments("c1", "bash", non_object), "{}");
        }
    }
}
