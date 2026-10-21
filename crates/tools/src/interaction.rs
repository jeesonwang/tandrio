//! Transport-neutral user interaction. No implementation opens or fetches URLs.
mod formats;
mod pattern;

use std::sync::Arc;

use async_trait::async_trait;
use protocol::ExecutionOwner;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sensitivity {
    Ordinary,
    Secret,
}

// Deliberately no Debug: messages, schemas, answers and URLs may contain secrets.
#[derive(Clone)]
pub enum UserQuestion {
    Form {
        message: String,
        schema: FormSchema,
        sensitivity: Sensitivity,
    },
    Url {
        message: String,
        url: String,
        elicitation_id: String,
        sensitivity: Sensitivity,
    },
}
#[derive(Clone, PartialEq)]
pub enum UserAnswer {
    Accept(Value),
    Decline,
    Cancel,
    /// The caller must durably suspend the turn; this is not an answered question.
    NeedsFollowUp {
        message: String,
    },
    /// URL consent/completion carries no credentials or form content.
    UrlAccepted {
        elicitation_id: String,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InteractionError {
    #[error("interaction cancelled")]
    Cancelled,
    #[error("secure interaction unavailable")]
    SecureInteractionUnavailable,
    #[error("interaction mode unavailable")]
    UnsupportedMode,
    #[error("invalid interaction schema")]
    InvalidSchema,
    #[error("invalid interaction answer")]
    InvalidAnswer,
    #[error("invalid interaction parameters")]
    InvalidParams,
    #[error("interaction failed")]
    Failed,
    #[error("pattern executor unavailable")]
    ExecutorUnavailable,
    #[error("interaction budget exceeded")]
    BudgetExceeded,
}

pub use pattern::{
    is_match as pattern_is_match, run_pattern_worker, set_pattern_worker, with_pattern_scope,
};

/// Notified only when a reverse interaction RPC actually starts and ends.
pub trait InteractionNotifier: Send + Sync {
    fn opened(&self, key: &str);
    fn closed(&self, key: &str);
}
#[async_trait]
pub trait InteractionHandle: Send + Sync {
    async fn ask(
        &self,
        question: UserQuestion,
        cancel: CancellationToken,
    ) -> Result<UserAnswer, InteractionError>;

    fn bind_turn(&self, _owner: &ExecutionOwner, _generation: u64, _cancel: &CancellationToken) {}

    fn clear_turn(&self, _owner: &ExecutionOwner, _generation: u64) {}

    fn attach_notifier(&self, _notifier: Arc<dyn InteractionNotifier>) {}

    /// Complete a URL elicitation that this handle registered. Foreign ids return false.
    fn complete_url(&self, _elicitation_id: &str) -> bool {
        false
    }

    /// True when this handle has a consented URL elicitation with this id.
    fn has_consented_url(&self, _elicitation_id: &str) -> bool {
        false
    }
}
pub struct NativeInteraction;
#[async_trait]
impl InteractionHandle for NativeInteraction {
    async fn ask(
        &self,
        question: UserQuestion,
        cancel: CancellationToken,
    ) -> Result<UserAnswer, InteractionError> {
        if cancel.is_cancelled() {
            return Err(InteractionError::Cancelled);
        }
        match question {
            UserQuestion::Form {
                sensitivity: Sensitivity::Secret,
                ..
            }
            | UserQuestion::Url {
                sensitivity: Sensitivity::Secret,
                ..
            } => Err(InteractionError::SecureInteractionUnavailable),
            UserQuestion::Form { message, .. } => Ok(UserAnswer::NeedsFollowUp { message }),
            UserQuestion::Url { .. } => Err(InteractionError::UnsupportedMode),
        }
    }
}
impl UserQuestion {
    /// Recheck untrusted adapter responses before consuming them.
    pub fn validate_answer(&self, answer: &UserAnswer) -> Result<(), InteractionError> {
        match (self, answer) {
            (_, UserAnswer::Decline | UserAnswer::Cancel) => Ok(()),
            (
                Self::Url {
                    sensitivity: Sensitivity::Secret,
                    elicitation_id,
                    ..
                },
                UserAnswer::UrlAccepted {
                    elicitation_id: reply,
                },
            ) if !elicitation_id.is_empty() && elicitation_id == reply => Ok(()),
            (
                Self::Form {
                    sensitivity: Sensitivity::Secret,
                    ..
                }
                | Self::Url {
                    sensitivity: Sensitivity::Secret,
                    ..
                },
                _,
            ) => Err(InteractionError::SecureInteractionUnavailable),
            (Self::Form { schema, .. }, UserAnswer::Accept(value)) => schema.validate(value),
            (Self::Form { message, .. }, UserAnswer::NeedsFollowUp { message: reply })
                if message == reply =>
            {
                Ok(())
            }
            (
                Self::Url { elicitation_id, .. },
                UserAnswer::UrlAccepted {
                    elicitation_id: reply,
                },
            ) if !elicitation_id.is_empty() && elicitation_id == reply => Ok(()),
            _ => Err(InteractionError::InvalidAnswer),
        }
    }
}

/// A fail-closed subset of the locked ACP 1.11.0 elicitation schema.
/// Keeps the official wire shape rather than introducing another schema dialect.
#[derive(Clone)]
pub struct FormSchema(Value);
impl FormSchema {
    pub fn new(value: Value) -> Result<Self, InteractionError> {
        let object = value.as_object().ok_or(InteractionError::InvalidSchema)?;
        keys(
            object,
            &[
                "type",
                "properties",
                "required",
                "_meta",
                "title",
                "description",
            ],
        )?;
        for key in ["title", "description"] {
            if object
                .get(key)
                .is_some_and(|item| !item.is_null() && !item.is_string())
            {
                return Err(InteractionError::InvalidSchema);
            }
        }
        if value["type"] != "object" {
            return Err(InteractionError::InvalidSchema);
        }
        let properties = value["properties"]
            .as_object()
            .ok_or(InteractionError::InvalidSchema)?;
        for schema in properties.values() {
            check_property(schema)?;
        }
        if let Some(required) = value.get("required").filter(|v| !v.is_null()) {
            let required = required.as_array().ok_or(InteractionError::InvalidSchema)?;
            let mut seen = std::collections::HashSet::new();
            for name in required {
                let name = name.as_str().ok_or(InteractionError::InvalidSchema)?;
                if !properties.contains_key(name) || !seen.insert(name) {
                    return Err(InteractionError::InvalidSchema);
                }
            }
        }
        Ok(Self(value))
    }
    pub fn as_json(&self) -> &Value {
        &self.0
    }
    pub fn validate(&self, answer: &Value) -> Result<(), InteractionError> {
        let object = answer.as_object().ok_or(InteractionError::InvalidAnswer)?;
        let properties = self.0["properties"].as_object().expect("checked schema");
        if let Some(required) = self.0["required"].as_array() {
            if required
                .iter()
                .any(|key| !object.contains_key(key.as_str().expect("checked required")))
            {
                return Err(InteractionError::InvalidAnswer);
            }
        }
        for (key, value) in object {
            let schema = properties.get(key).ok_or(InteractionError::InvalidAnswer)?;
            if !matches_property(schema, value)? {
                return Err(InteractionError::InvalidAnswer);
            }
        }
        Ok(())
    }
}
fn keys(object: &serde_json::Map<String, Value>, allowed: &[&str]) -> Result<(), InteractionError> {
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        Err(InteractionError::InvalidSchema)
    } else {
        Ok(())
    }
}
fn present<'a>(schema: &'a Value, key: &str) -> Option<&'a Value> {
    schema.get(key).filter(|v| !v.is_null())
}
fn check_property(schema: &Value) -> Result<(), InteractionError> {
    let object = schema.as_object().ok_or(InteractionError::InvalidSchema)?;
    let mut allowed = vec!["type", "title", "description", "default", "_meta"];
    match schema["type"].as_str() {
        Some("boolean") => {}
        Some("string") => allowed.extend([
            "minLength",
            "maxLength",
            "enum",
            "oneOf",
            "pattern",
            "format",
        ]),
        Some("number" | "integer") => allowed.extend(["minimum", "maximum"]),
        Some("array") => allowed.extend(["items", "minItems", "maxItems"]),
        _ => return Err(InteractionError::InvalidSchema),
    }
    keys(object, &allowed)?;
    for (lo, hi) in [("minLength", "maxLength"), ("minItems", "maxItems")] {
        for key in [lo, hi] {
            if present(schema, key).is_some_and(|v| v.as_u64().is_none()) {
                return Err(InteractionError::InvalidSchema);
            }
        }
        if let (Some(lo), Some(hi)) = (present(schema, lo), present(schema, hi)) {
            if lo.as_u64() > hi.as_u64() {
                return Err(InteractionError::InvalidSchema);
            }
        }
    }
    for key in ["minimum", "maximum"] {
        if present(schema, key).is_some_and(|v| {
            v.as_f64().is_none() || (schema["type"] == "integer" && v.as_i64().is_none())
        }) {
            return Err(InteractionError::InvalidSchema);
        }
    }
    if let (Some(lo), Some(hi)) = (present(schema, "minimum"), present(schema, "maximum")) {
        if lo.as_f64() > hi.as_f64() {
            return Err(InteractionError::InvalidSchema);
        }
    }
    if let Some(format) = present(schema, "format") {
        if !format.as_str().is_some_and(formats::supported) {
            return Err(InteractionError::InvalidSchema);
        }
    }
    if let Some(pattern) = present(schema, "pattern") {
        let pattern = pattern.as_str().ok_or(InteractionError::InvalidSchema)?;
        match pattern::syntax_ok(pattern) {
            Ok(true) => {}
            Ok(false) | Err(pattern::PatternError::Syntax) => {
                return Err(InteractionError::InvalidSchema);
            }
            Err(pattern::PatternError::Unavailable | pattern::PatternError::Protocol) => {
                return Err(InteractionError::ExecutorUnavailable);
            }
            Err(pattern::PatternError::Cancelled) => return Err(InteractionError::Cancelled),
            Err(pattern::PatternError::Budget) => return Err(InteractionError::BudgetExceeded),
        }
    }
    check_choices(schema, "enum", false)?;
    check_choices(schema, "oneOf", true)?;
    if schema["type"] == "array" {
        let items = &schema["items"];
        keys(
            items.as_object().ok_or(InteractionError::InvalidSchema)?,
            &["type", "enum", "anyOf", "_meta"],
        )?;
        if (present(items, "enum").is_some() && items["type"] != "string")
            || (present(items, "anyOf").is_some() && present(items, "type").is_some())
            || (present(items, "enum").is_none() && present(items, "anyOf").is_none())
        {
            return Err(InteractionError::InvalidSchema);
        }
        check_choices(items, "enum", false)?;
        check_choices(items, "anyOf", true)?;
    }
    if let Some(default) = present(schema, "default") {
        if !matches_property(schema, default)? {
            return Err(InteractionError::InvalidSchema);
        }
    }
    Ok(())
}
fn check_choices(schema: &Value, key: &str, titled: bool) -> Result<(), InteractionError> {
    if let Some(choices) = present(schema, key) {
        let choices = choices
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or(InteractionError::InvalidSchema)?;
        let mut seen = std::collections::HashSet::new();
        for option in choices {
            let value = if titled {
                keys(
                    option.as_object().ok_or(InteractionError::InvalidSchema)?,
                    &["const", "title", "description", "_meta"],
                )?;
                if !option["title"].is_string() {
                    return Err(InteractionError::InvalidSchema);
                }
                &option["const"]
            } else {
                option
            };
            if !seen.insert(value.as_str().ok_or(InteractionError::InvalidSchema)?) {
                return Err(InteractionError::InvalidSchema);
            }
        }
    }
    Ok(())
}
fn choices_match(schema: &Value, key: &str, value: &Value, titled: bool) -> bool {
    present(schema, key).is_none_or(|choices| {
        choices.as_array().is_some_and(|choices| {
            choices.iter().any(|option| {
                if titled {
                    &option["const"] == value
                } else {
                    option == value
                }
            })
        })
    })
}
fn pattern_matches(pattern: &str, text: &str) -> Result<bool, InteractionError> {
    match pattern::is_match(pattern, text) {
        Ok(matched) => Ok(matched),
        Err(pattern::PatternError::Cancelled) => Err(InteractionError::Cancelled),
        Err(pattern::PatternError::Budget) => Err(InteractionError::BudgetExceeded),
        Err(
            pattern::PatternError::Unavailable
            | pattern::PatternError::Protocol
            | pattern::PatternError::Syntax,
        ) => Err(InteractionError::ExecutorUnavailable),
    }
}

fn matches_property(schema: &Value, value: &Value) -> Result<bool, InteractionError> {
    match schema["type"].as_str() {
        Some("boolean") => Ok(value.is_boolean()),
        Some("string") => {
            let Some(text) = value.as_str() else {
                return Ok(false);
            };
            let length = text.chars().count() as u64;
            if present(schema, "minLength").is_some_and(|v| length < v.as_u64().unwrap())
                || present(schema, "maxLength").is_some_and(|v| length > v.as_u64().unwrap())
                || present(schema, "format")
                    .is_some_and(|f| !formats::valid(f.as_str().expect("checked format"), text))
                || !choices_match(schema, "enum", value, false)
                || !choices_match(schema, "oneOf", value, true)
            {
                return Ok(false);
            }
            if let Some(pattern) = present(schema, "pattern").and_then(Value::as_str) {
                return pattern_matches(pattern, text);
            }
            Ok(true)
        }
        Some("integer") => Ok(value
            .as_i64()
            .map(i128::from)
            .or_else(|| value.as_u64().map(i128::from))
            .is_some_and(|number| {
                present(schema, "minimum").is_none_or(|v| number >= i128::from(v.as_i64().unwrap()))
                    && present(schema, "maximum")
                        .is_none_or(|v| number <= i128::from(v.as_i64().unwrap()))
            })),
        Some("number") => Ok(value.as_f64().is_some_and(|number| {
            present(schema, "minimum").is_none_or(|v| number >= v.as_f64().unwrap())
                && present(schema, "maximum").is_none_or(|v| number <= v.as_f64().unwrap())
        })),
        Some("array") => Ok(value.as_array().is_some_and(|values| {
            let length = values.len() as u64;
            present(schema, "minItems").is_none_or(|v| length >= v.as_u64().unwrap())
                && present(schema, "maxItems").is_none_or(|v| length <= v.as_u64().unwrap())
                && values.iter().all(|value| {
                    value.is_string()
                        && choices_match(&schema["items"], "enum", value, false)
                        && choices_match(&schema["items"], "anyOf", value, true)
                })
        })),
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn formats_accept_valid_schema_and_revalidate_answers_and_defaults() {
        for (format, good, bad) in [
            ("email", "\"a@b\"@example.com", "a..b@example.com"),
            ("uri", "urn:example:test", "https://example.com/%ZZ"),
            ("date", "2024-02-29", "2023-02-29"),
            ("date-time", "2016-12-31T23:59:60Z", "2024-02-29T24:00:00Z"),
        ] {
            let valid = FormSchema::new(
                serde_json::json!({"type":"object","properties":{"value":{"type":"string","format":format,"default":good}}}),
            );
            assert!(valid.is_ok(), "format {format} must be supported");
            let valid = valid.ok().unwrap();
            assert!(valid.validate(&serde_json::json!({"value":good})).is_ok());
            assert!(valid.validate(&serde_json::json!({"value":bad})).is_err());
            assert!(FormSchema::new(serde_json::json!({"type":"object","properties":{"value":{"type":"string","format":format,"default":bad}}})).is_err());
        }
    }
    #[test]
    fn integer_bounds_do_not_round_large_values() {
        let schema = FormSchema::new(serde_json::json!({"type":"object","properties":{"n":{"type":"integer","minimum":9007199254740993i64,"maximum":9007199254740993i64}}})).unwrap();
        assert!(schema
            .validate(&serde_json::json!({"n":9007199254740993i64}))
            .is_ok());
        assert!(schema
            .validate(&serde_json::json!({"n":9007199254740992i64}))
            .is_err());
    }
    #[test]
    fn choices_bounds_pattern_and_unknown_fields_are_revalidated() {
        let schema = FormSchema::new(serde_json::json!({"type":"object","properties":{"name":{"type":"string","enum":["甲","甲甲"]},"count":{"type":"integer","minimum":1,"maximum":3},"tags":{"type":"array","minItems":1,"maxItems":2,"items":{"type":"string","enum":["x","y"]}}},"required":["count"]})).unwrap();
        assert!(schema
            .validate(&serde_json::json!({"name":"甲甲","count":3,"tags":["x","y"]}))
            .is_ok());
        for value in [
            serde_json::json!({"name":"乙","count":2}),
            serde_json::json!({"count":0}),
            serde_json::json!({"count":1.5}),
            serde_json::json!({"count":4}),
            serde_json::json!({"count":1,"tags":["z"]}),
            serde_json::json!({"count":1,"extra":"secret"}),
        ] {
            assert!(schema.validate(&value).is_err());
        }
    }
    #[test]
    fn root_title_and_description_match_omission() {
        let titled = FormSchema::new(serde_json::json!({
            "type": "object",
            "title": "Name",
            "description": "who",
            "properties": {"name": {"type": "string"}}
        }));
        assert!(
            titled.is_ok(),
            "root title and description are locked optional fields"
        );
        let absent = FormSchema::new(serde_json::json!({
            "type": "object",
            "title": null,
            "description": null,
            "properties": {"name": {"type": "string"}}
        }));
        assert!(absent.is_ok(), "null title and description match omission");
    }

    #[test]
    fn unsupported_and_malformed_constraints_fail_closed() {
        for property in [
            serde_json::json!({"type":"string","format":"not-a-format"}),
            serde_json::json!({"type":"string","pattern":"["}),
            serde_json::json!({"type":"string","minLength":3,"maxLength":2}),
            serde_json::json!({"type":"boolean","minimum":0}),
            serde_json::json!({"type":"string","enum":[true]}),
        ] {
            assert!(FormSchema::new(
                serde_json::json!({"type":"object","properties":{"value":property}})
            )
            .is_err());
        }
    }
    #[tokio::test]
    async fn native_followup_does_not_answer_or_expose_secrets() {
        let schema = FormSchema::new(serde_json::json!({"type":"object","properties":{}})).unwrap();
        let ordinary = UserQuestion::Form {
            message: "选择一个名称".into(),
            schema: schema.clone(),
            sensitivity: Sensitivity::Ordinary,
        };
        let answer = NativeInteraction
            .ask(ordinary.clone(), CancellationToken::new())
            .await
            .ok()
            .unwrap();
        assert!(matches!(&answer,UserAnswer::NeedsFollowUp{message} if message == "选择一个名称"));
        assert!(ordinary.validate_answer(&answer).is_ok());
        let secret = UserQuestion::Form {
            message: "private-api-key".into(),
            schema,
            sensitivity: Sensitivity::Secret,
        };
        assert!(matches!(
            NativeInteraction
                .ask(secret.clone(), CancellationToken::new())
                .await,
            Err(InteractionError::SecureInteractionUnavailable)
        ));
        assert!(matches!(
            secret.validate_answer(&UserAnswer::Accept(serde_json::json!({}))),
            Err(InteractionError::SecureInteractionUnavailable)
        ));
        assert!(matches!(
            secret.validate_answer(&UserAnswer::NeedsFollowUp {
                message: "private-api-key".into()
            }),
            Err(InteractionError::SecureInteractionUnavailable)
        ));
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            NativeInteraction.ask(ordinary, cancelled).await,
            Err(InteractionError::Cancelled)
        ));
    }
    #[tokio::test]
    async fn url_acceptance_retains_id_and_cannot_return_token_or_followup() {
        let question = UserQuestion::Url {
            message: "授权".into(),
            url: "https://invalid.example/secret-query".into(),
            elicitation_id: "original-id".into(),
            sensitivity: Sensitivity::Secret,
        };
        assert!(question
            .validate_answer(&UserAnswer::UrlAccepted {
                elicitation_id: "original-id".into()
            })
            .is_ok());
        assert!(question
            .validate_answer(&UserAnswer::UrlAccepted {
                elicitation_id: "foreign-id".into()
            })
            .is_err());
        assert!(question
            .validate_answer(&UserAnswer::Accept(serde_json::json!({"token":"secret"})))
            .is_err());
        assert!(question
            .validate_answer(&UserAnswer::NeedsFollowUp {
                message: "授权".into()
            })
            .is_err());
        assert!(matches!(
            NativeInteraction
                .ask(question, CancellationToken::new())
                .await,
            Err(InteractionError::SecureInteractionUnavailable)
        ));
    }
    #[test]
    fn titled_multiselect_uses_official_anyof_without_type() {
        let schema = FormSchema::new(
            serde_json::json!({"type":"object","properties":{"choice":{"type":"array","minItems":1,"maxItems":2,"items":{"anyOf":[{"const":"甲","title":"第一"},{"const":"乙","title":"第二"}]}}}}),
        );
        assert!(schema.is_ok());
        let schema = schema.ok().unwrap();
        assert!(schema
            .validate(&serde_json::json!({"choice":["甲","乙"]}))
            .is_ok());
        for value in [
            serde_json::json!({"choice":[]}),
            serde_json::json!({"choice":["丙"]}),
            serde_json::json!({"choice":[true]}),
        ] {
            assert!(schema.validate(&value).is_err());
        }
    }
    use super::*;
    use serde_json::json;
    #[test]
    fn required_boolean_and_unicode_length_are_revalidated() {
        let schema = FormSchema::new(json!({"type":"object","properties":{"ok":{"type":"boolean"},"name":{"type":"string","minLength":2,"maxLength":2}},"required":["ok","name"]})).unwrap();
        assert!(schema.validate(&json!({"ok":true,"name":"你好"})).is_ok());
        for answer in [
            json!({"name":"你好"}),
            json!({"ok":"true","name":"你好"}),
            json!({"ok":true,"name":"你"}),
        ] {
            assert!(schema.validate(&answer).is_err());
        }
    }
}
