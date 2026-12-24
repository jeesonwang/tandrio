use async_trait::async_trait;
use protocol::ToolSpec;

use crate::tool::{ClassifierProjection, Tool, ToolContext, ToolRunResult};

#[async_trait]
pub trait ErasedTool: Send + Sync + 'static {
    fn id(&self) -> &str;
    fn definition(&self) -> ToolSpec;
    /// Check execution constraints before permission review, independently of the declared schema.
    fn validate_preflight(&self, _args: &serde_json::Value) -> Result<(), String> {
        Ok(())
    }

    fn should_defer(&self) -> bool {
        false
    }
    fn always_load(&self) -> bool {
        false
    }
    fn search_hint(&self) -> &str {
        ""
    }
    fn classifier_input(&self, _args: &serde_json::Value) -> String {
        String::new()
    }
    fn classifier_projection(&self, args: &serde_json::Value) -> ClassifierProjection {
        ClassifierProjection {
            text: self.classifier_input(args),
            truncated: false,
        }
    }
    async fn call(&self, ctx: ToolContext, args: serde_json::Value) -> ToolRunResult;
}

pub struct ToolAdapter<T: Tool>(pub T);

#[async_trait]
impl<T: Tool> ErasedTool for ToolAdapter<T> {
    fn id(&self) -> &str {
        self.0.id()
    }

    fn definition(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.id().to_string(),
            description: self.0.dynamic_description().into_owned(),
            parameters: self.0.parameters_schema(),
        }
    }

    fn validate_preflight(&self, args: &serde_json::Value) -> Result<(), String> {
        self.0.validate_preflight(args)
    }

    fn should_defer(&self) -> bool {
        self.0.should_defer()
    }

    fn always_load(&self) -> bool {
        self.0.always_load()
    }

    fn search_hint(&self) -> &str {
        self.0.search_hint()
    }

    fn classifier_input(&self, args: &serde_json::Value) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &serde_json::Value) -> ClassifierProjection {
        match serde_json::from_value::<T::Args>(args.clone()) {
            Ok(parsed) => self.0.classifier_projection(&parsed),
            Err(_) => ClassifierProjection::default(),
        }
    }

    async fn call(&self, ctx: ToolContext, args: serde_json::Value) -> ToolRunResult {
        match <T::Args as serde::Deserialize>::deserialize(&args) {
            Ok(parsed) => self.0.run(&ctx, parsed).await.into(),
            Err(err) => {
                let formatted = self.0.format_args_error(&args, &err);
                // A byte cap can remove the delimiter which identifies URL credentials.
                let clean = crate::redact_display_text(&formatted);
                let end = crate::floor_char_boundary(&clean, 512);
                let detail = &clean[..end];
                ToolRunResult::new(
                    false,
                    format!("invalid arguments: {detail}"),
                    "invalid arguments",
                )
            }
        }
    }
}
