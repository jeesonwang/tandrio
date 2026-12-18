use std::collections::HashSet;
use std::sync::{RwLock, Weak};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::deferred::{
    escape_json_tag_chars, resolve_registered_tool_name, strip_matching_quotes,
    ReviewedDeclarations, ToolNameResolution,
};
use crate::registry::{RegisteredTool, ToolOrigin, ToolSnapshot};
use crate::schema::IntegerSchema;
use crate::tool::{Tool, ToolContext, ToolRunResult};

pub const DEFAULT_MAX_RESULTS: usize = 5;
pub const HARD_MAX_RESULTS: usize = 20;

const SCORE_NAME_EXACT_BUILTIN: u32 = 10;
const SCORE_NAME_SUBSTR_BUILTIN: u32 = 5;
const SCORE_HINT_BUILTIN: u32 = 4;
const SCORE_DESC_BUILTIN: u32 = 2;
const SCORE_NAME_EXACT_MCP: u32 = 12;
const SCORE_NAME_SUBSTR_MCP: u32 = 6;
const SCORE_ACTION_ALIAS_BUILTIN: u32 = 6;

const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "at", "be", "can", "could", "did", "do", "does", "for", "from", "how",
    "i", "in", "is", "it", "me", "my", "of", "on", "or", "please", "should", "that", "the",
    "these", "this", "those", "to", "was", "were", "what", "which", "with", "would", "you",
];

fn action_term_aliases(term: &str) -> &'static [&'static str] {
    match term {
        "cancel" | "clear" | "delete" | "remove" | "stop" => {
            &["cancel", "delete", "remove", "stop", "clear"]
        }
        _ => &[],
    }
}

fn schema_default_max_results() -> Option<u64> {
    Some(DEFAULT_MAX_RESULTS as u64)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolSearchArgs {
    #[schemars(
        description = "Query to find deferred tools. Use \"select:<tool_name>\" for direct selection, or keywords to search."
    )]
    pub query: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_u64"
    )]
    #[schemars(
        with = "IntegerSchema",
        default = "schema_default_max_results",
        description = "Maximum number of results to return (default: 5, max: 20)"
    )]
    pub max_results: Option<u64>,
}

pub struct ToolSearchTool {
    pub registry: Weak<RwLock<ToolSnapshot>>,
    pub reviewed: ReviewedDeclarations,
}

impl ToolSearchTool {
    pub fn new(registry: Weak<RwLock<ToolSnapshot>>, reviewed: ReviewedDeclarations) -> Self {
        Self { registry, reviewed }
    }
}

#[async_trait]
impl Tool for ToolSearchTool {
    type Args = ToolSearchArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "tool_search"
    }

    fn description(&self) -> &'static str {
        "Fetch parameter schemas for deferred tools listed in `<deferred_tools>`.\n\n\
         Returns matched declarations in `<functions>`. Hidden deferred tools remain undeclared after search: \
         invoke them via `tool_call` with exact name and schema-matching arguments. If a matched tool is already \
         declared, call it directly (`tool_call` accepts hidden deferred tools only).\n\n\
         Query forms:\n\
         - \"select:ToolA,ToolB\" — exact names (MCP: `<server>__<tool>` or `mcp__<server>__<tool>`)\n\
         - \"keyword phrase\" — up to max_results best matches\n\
         - \"+must-word other\" — require \"must-word\" in the name, rank by remaining terms"
    }

    fn should_defer(&self) -> bool {
        false
    }

    fn always_load(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "tool search discover find schema"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let mut schema = crate::schema::generate_schema::<Self::Args>();
        if let Some(props) = schema
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        {
            if let Some(query) = props
                .get_mut("query")
                .and_then(serde_json::Value::as_object_mut)
            {
                query.insert("minLength".to_string(), serde_json::json!(1));
            }
            if let Some(max_results) = props
                .get_mut("max_results")
                .and_then(serde_json::Value::as_object_mut)
            {
                max_results.insert("minimum".to_string(), serde_json::json!(1));
                max_results.insert(
                    "maximum".to_string(),
                    serde_json::json!(HARD_MAX_RESULTS as u64),
                );
            }
        }
        schema
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let owned_snapshot;
        let snapshot = match &ctx.tool_snapshot {
            Some(snap) => snap,
            None => {
                let Some(registry) = self.registry.upgrade() else {
                    return ToolRunResult::new(
                        false,
                        "Error: tool registry is closed.",
                        "Tool registry closed",
                    );
                };
                owned_snapshot = registry.read().expect("tool registry").clone();
                &owned_snapshot
            }
        };
        execute_tool_search(snapshot, &self.reviewed, args)
    }
}

pub fn execute_tool_search(
    snapshot: &ToolSnapshot,
    reviewed_store: &ReviewedDeclarations,
    args: ToolSearchArgs,
) -> ToolRunResult {
    let query = args.query.trim();
    if query.is_empty() {
        return ToolRunResult::new(
            false,
            "Error: query is empty. Use `select:ToolName` or free-text keywords.",
            "Empty query",
        );
    }

    let max_results = args
        .max_results
        .unwrap_or(DEFAULT_MAX_RESULTS as u64)
        .clamp(1, HARD_MAX_RESULTS as u64) as usize;

    if query
        .get(.."select:".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("select:"))
    {
        let rest = &query["select:".len()..];
        let mut seen = HashSet::new();
        let mut names = Vec::new();
        let mut truncated = Vec::new();
        for raw in rest.split(',') {
            let stripped = strip_matching_quotes(raw.trim());
            if stripped.is_empty() {
                continue;
            }
            let dedup_key = match resolve_registered_tool_name(stripped, snapshot) {
                ToolNameResolution::Exact(name) => format!("exact\0{name}"),
                ToolNameResolution::Ambiguous(candidates) => {
                    format!("ambiguous\0{}", candidates.join("\0"))
                }
                ToolNameResolution::NotFound => {
                    format!("unresolved\0{}", stripped.to_ascii_lowercase())
                }
            };
            if !seen.insert(dedup_key) {
                continue;
            }
            if names.len() >= max_results {
                truncated.push(stripped.to_string());
                continue;
            }
            names.push(stripped.to_string());
        }
        return return_schemas(snapshot, reviewed_store, &names, &truncated);
    }

    let terms = tokenize(query);
    let required_terms: Vec<&str> = terms
        .iter()
        .filter_map(|t| t.strip_prefix('+'))
        .filter(|t| !t.is_empty())
        .collect();
    let search_terms: Vec<&str> = terms
        .iter()
        .map(|t| t.strip_prefix('+').unwrap_or(t.as_str()))
        .filter(|t| !t.is_empty())
        .collect();

    if search_terms.is_empty() {
        return ToolRunResult::new(
            false,
            "Error: no search terms extracted from query. Use `select:ToolName` or include keywords.",
            "No search terms",
        );
    }

    if !snapshot.is_bridge_available() {
        return ToolRunResult::new(
            false,
            "Error: The deferred-tool bridge is unavailable in this session, so hidden tool schemas cannot be reviewed or invoked.",
            "Deferred-tool bridge unavailable",
        );
    }

    let hidden = snapshot.hidden_deferred_names();
    let mut scored: Vec<(String, u32)> = Vec::new();
    for (name, registered) in snapshot.scope_allowed_tools() {
        if !hidden.contains(name) {
            continue;
        }
        if !candidate_matches_required(name, &required_terms) {
            continue;
        }
        let score = score_tool(registered, &search_terms);
        if score > 0 {
            scored.push((name.to_string(), score));
        }
    }

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let matches: Vec<String> = scored
        .into_iter()
        .take(max_results)
        .map(|(name, _)| name)
        .collect();
    if matches.is_empty() {
        return ToolRunResult::new(
            true,
            format!(
                "No tools found matching '{}'. Try broader keywords or use `select:ToolName`.",
                escape_json_tag_chars(query)
            ),
            format!("No matches for '{query}'"),
        );
    }

    return_schemas(snapshot, reviewed_store, &matches, &[])
}

fn return_schemas(
    snapshot: &ToolSnapshot,
    reviewed_store: &ReviewedDeclarations,
    names: &[String],
    truncated: &[String],
) -> ToolRunResult {
    if names.is_empty() {
        return ToolRunResult::new(false, "Error: no tool names provided.", "No tool names");
    }

    let bridge_available = snapshot.is_bridge_available();
    let hidden = (!bridge_available).then(|| snapshot.hidden_deferred_names());
    let mut reviewed: Vec<RegisteredTool> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut ambiguous: Vec<(String, Vec<String>)> = Vec::new();
    let mut bridge_unavailable: Vec<String> = Vec::new();

    for requested in names {
        match resolve_registered_tool_name(requested, snapshot) {
            ToolNameResolution::Ambiguous(candidates) => {
                ambiguous.push((requested.clone(), candidates));
            }
            ToolNameResolution::NotFound => {
                missing.push(requested.clone());
            }
            ToolNameResolution::Exact(canonical) => {
                let Some(registered) = snapshot.get(&canonical) else {
                    missing.push(requested.clone());
                    continue;
                };
                if hidden.as_ref().is_some_and(|set| set.contains(&canonical)) {
                    bridge_unavailable.push(canonical);
                    continue;
                }
                reviewed.push(registered);
            }
        }
    }

    for registered in &reviewed {
        reviewed_store.record(registered);
    }

    let mut schema_blocks = Vec::with_capacity(reviewed.len());
    #[derive(serde::Serialize)]
    struct FunctionDeclaration<'a> {
        name: &'a str,
        #[serde(rename = "serverName", skip_serializing_if = "Option::is_none")]
        server_name: Option<&'a str>,
        description: &'a str,
        parameters: &'a serde_json::Value,
    }
    for registered in &reviewed {
        let spec = registered.tool.definition();
        let server_name = match &registered.origin {
            ToolOrigin::Mcp { server, .. } => Some(server.as_str()),
            ToolOrigin::Builtin | ToolOrigin::SkillLoader => None,
        };
        let declaration = FunctionDeclaration {
            name: &spec.name,
            server_name,
            description: &spec.description,
            parameters: &spec.parameters,
        };
        let raw_json = serde_json::to_string(&declaration).unwrap_or_else(|_| "{}".to_string());
        schema_blocks.push(format!(
            "<function>{}</function>",
            escape_json_tag_chars(&raw_json)
        ));
    }

    let mut content = String::new();
    if !schema_blocks.is_empty() {
        content.push_str("<functions>\n");
        content.push_str(&schema_blocks.join("\n"));
        content.push_str("\n</functions>");
    }
    if !missing.is_empty() {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str("Not found: ");
        content.push_str(&escape_json_tag_chars(&missing.join(", ")));
    }
    if !ambiguous.is_empty() {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        let entries: Vec<String> = ambiguous
            .iter()
            .map(|(requested, candidates)| {
                let options = candidates
                    .iter()
                    .map(|name| format!("select:{name}"))
                    .collect::<Vec<_>>()
                    .join(" or ");
                format!(
                    "\"{}\" matches more than one registered tool by case. Re-run tool_search with one exact name, e.g. {options}.",
                    escape_json_tag_chars(requested)
                )
            })
            .collect();
        content.push_str("Ambiguous — ");
        content.push_str(&entries.join("\n"));
    }
    if !bridge_unavailable.is_empty() {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str(&format!(
            "Unavailable: The deferred-tool bridge is incomplete in this session; hidden schemas were not returned for: {}",
            bridge_unavailable.join(", ")
        ));
    }
    if !truncated.is_empty() {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str("Truncated by max_results — request these in a follow-up call: ");
        content.push_str(&escape_json_tag_chars(&truncated.join(", ")));
    }

    let mut display_parts = Vec::new();
    if !reviewed.is_empty() {
        display_parts.push(format!("Reviewed {} tool(s)", reviewed.len()));
    }
    if !missing.is_empty() {
        display_parts.push(format!("{} missing", missing.len()));
    }
    if !ambiguous.is_empty() {
        display_parts.push(format!("{} ambiguous", ambiguous.len()));
    }
    if !bridge_unavailable.is_empty() {
        display_parts.push(format!("{} bridge unavailable", bridge_unavailable.len()));
    }
    if !truncated.is_empty() {
        display_parts.push(format!("{} truncated", truncated.len()));
    }
    let summary = if display_parts.is_empty() {
        "No tools reviewed".to_string()
    } else {
        display_parts.join(", ")
    };

    let ok = !reviewed.is_empty() || bridge_unavailable.is_empty();
    ToolRunResult::new(ok, content, summary)
}

pub fn tokenize(query: &str) -> Vec<String> {
    query
        .to_lowercase()
        .split_whitespace()
        .filter_map(normalize_search_term)
        .collect()
}

fn is_term_boundary_char(c: char) -> bool {
    !(c.is_alphanumeric() || matches!(c, '_' | '.' | '+' | '#' | '-'))
}

fn normalize_search_term(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (required, body) = match trimmed.strip_prefix('+') {
        Some(rest) => (true, rest),
        None => (false, trimmed),
    };
    let normalized = body.trim_matches(is_term_boundary_char);
    if normalized.chars().count() < 2 || STOP_WORDS.contains(&normalized) {
        return None;
    }
    if required {
        Some(format!("+{normalized}"))
    } else {
        Some(normalized.to_string())
    }
}

fn term_variants(term: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let aliases = action_term_aliases(term);
    if aliases.is_empty() {
        out.push(term);
    } else {
        out.extend_from_slice(aliases);
    }
    if let Some(stripped) = crate::deferred::strip_mcp_prefix(term)
        .or_else(|| term.strip_prefix("mcp__").filter(|rest| !rest.is_empty()))
    {
        if !out.contains(&stripped) {
            out.push(stripped);
        }
    }
    out
}

fn candidate_matches_required(name: &str, required_terms: &[&str]) -> bool {
    if required_terms.is_empty() {
        return true;
    }
    let name_lower = name.to_lowercase();
    required_terms.iter().all(|term| {
        term_variants(term)
            .iter()
            .any(|variant| name_lower.contains(variant))
    })
}

pub fn score_tool(registered: &RegisteredTool, terms: &[&str]) -> u32 {
    let is_mcp = matches!(registered.origin, ToolOrigin::Mcp { .. });
    let def = registered.tool.definition();
    let name_lower = def.name.to_lowercase();
    let desc_lower = def.description.to_lowercase();
    let hint_lower = registered.tool.search_hint().to_lowercase();
    let hint_parts: Vec<&str> = hint_lower.split_whitespace().collect();

    let mut total = 0u32;
    for term in terms {
        if term.is_empty() {
            continue;
        }
        let variants = term_variants(term);
        let mut name_score = 0u32;
        for variant in &variants {
            if name_lower == *variant
                || name_lower.ends_with(&format!("_{variant}"))
                || name_lower.ends_with(&format!(".{variant}"))
            {
                name_score = name_score.max(if is_mcp {
                    SCORE_NAME_EXACT_MCP
                } else {
                    SCORE_NAME_EXACT_BUILTIN
                });
            } else if name_lower.contains(variant) {
                name_score = name_score.max(if is_mcp {
                    SCORE_NAME_SUBSTR_MCP
                } else {
                    SCORE_NAME_SUBSTR_BUILTIN
                });
            }
        }
        total = total.saturating_add(name_score);

        if hint_parts
            .iter()
            .any(|part| variants.iter().any(|variant| part == variant))
        {
            total = total.saturating_add(SCORE_HINT_BUILTIN);
        }
        if variants.iter().any(|variant| desc_lower.contains(variant)) {
            total = total.saturating_add(SCORE_DESC_BUILTIN);
        }
        if !action_term_aliases(term).is_empty()
            && variants
                .iter()
                .filter(|variant| **variant != *term)
                .any(|variant| {
                    name_lower.contains(variant) || hint_parts.iter().any(|part| part == variant)
                })
        {
            total = total.saturating_add(SCORE_ACTION_ALIAS_BUILTIN);
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deferred::ReviewedDeclarations;
    use std::sync::{Arc, RwLock};

    #[test]
    fn tool_search_description_is_concise_and_omits_cache_rationale() {
        let snap = Arc::new(RwLock::new(ToolSnapshot::default()));
        let tool = ToolSearchTool::new(Arc::downgrade(&snap), ReviewedDeclarations::default());
        let desc = tool.description();
        assert!(desc.len() < 650, "desc len = {}: {desc}", desc.len());
        assert!(!desc.contains("prompt-cache"), "{desc}");
        assert!(desc.contains("<deferred_tools>"), "{desc}");
        assert!(desc.contains("<functions>"), "{desc}");
        assert!(desc.contains("tool_call"), "{desc}");
        assert!(desc.contains("select:"), "{desc}");
    }
}
