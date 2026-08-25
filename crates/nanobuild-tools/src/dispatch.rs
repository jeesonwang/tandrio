use async_trait::async_trait;
use nanobuild_types::ToolSpec;

use crate::tool::{Tool, ToolContext, ToolRunResult};

#[async_trait]
pub trait ErasedTool: Send + Sync {
    fn id(&self) -> &str;
    fn definition(&self) -> ToolSpec;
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
            description: self.0.description().to_string(),
            parameters: crate::schema::generate_schema::<T::Args>(),
        }
    }

    async fn call(&self, ctx: ToolContext, args: serde_json::Value) -> ToolRunResult {
        match serde_json::from_value::<T::Args>(args) {
            Ok(parsed) => self.0.run(&ctx, parsed).await.into(),
            Err(_) => ToolRunResult {
                ok: false,
                prompt_text: "invalid arguments".to_string(),
                summary: "invalid arguments".to_string(),
            },
        }
    }
}
