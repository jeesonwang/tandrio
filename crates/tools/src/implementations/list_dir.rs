use std::collections::{HashMap, VecDeque};
use std::path::Path;

use async_trait::async_trait;
use ignore::WalkBuilder;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::backends::{BackendErrorKind, FileIntent};
use crate::paths::resolve_session_path;
use crate::rules::{ReadGuardPhase, ReadPathGuard};
use crate::tool::{ClassifierProjection, Tool, ToolContext, ToolRunResult};
use crate::{clamp_display_text, ListDisplay, ListRow, ToolDisplayData, MAX_DISPLAY_BYTES};

const DEFAULT_MAX_OUTPUT_CHARS: usize = 10_000;
pub const MAX_LIST_DIR_LIMIT: usize = 2_000;
const LIMIT_MODE_MAX_BYTES: usize = MAX_DISPLAY_BYTES - 512;
const TOP_K_EXTENSIONS: usize = 3;
const MAX_GLOBAL_ITEMS: usize = 100_000;
const MAX_SEED_ITEMS: usize = 100_000;
const ROOT_TRUNCATION_NOTICE: &str = "    ...\n\n\
    Note: this directory is too large to list fully. Try list_dir on a narrower subdirectory \
    or pass limit (up to 2000).";

fn format_limit_label(raw_limit: usize, effective_limit: usize) -> String {
    if raw_limit != effective_limit {
        format!("limit={effective_limit}, clamped from {raw_limit}")
    } else {
        format!("limit={effective_limit}")
    }
}

fn format_untruncated_clamp_notice(raw_limit: usize, effective_limit: usize) -> Option<String> {
    (raw_limit != effective_limit).then(|| {
        format!(
            "\n    [Note: limit={raw_limit} was clamped to {effective_limit} (valid range 1-{MAX_LIST_DIR_LIMIT}).]"
        )
    })
}

fn format_root_limit_truncation_notice(
    shown: usize,
    total: usize,
    raw_limit: usize,
    effective_limit: usize,
    stopped_by_bytes: bool,
) -> String {
    let limit_label = format_limit_label(raw_limit, effective_limit);
    if stopped_by_bytes {
        format!(
            "    ...\n\n    [Showing {shown} of {total} entries ({limit_label}; output size limit reached). \
             Try list_dir on a narrower subdirectory.]"
        )
    } else if effective_limit < MAX_LIST_DIR_LIMIT {
        let next = (effective_limit.saturating_mul(2)).min(MAX_LIST_DIR_LIMIT);
        format!(
            "    ...\n\n    [Showing {shown} of {total} entries ({limit_label}). \
             Use limit={next} (max {MAX_LIST_DIR_LIMIT}) for more, or list a narrower subdirectory.]"
        )
    } else {
        format!(
            "    ...\n\n    [Showing {shown} of {total} entries ({limit_label}; max limit reached). \
             Try list_dir on a narrower subdirectory.]"
        )
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListDirArgs {
    #[schemars(description = "Directory path, relative to the workspace root or absolute.")]
    pub file_path: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_lenient::deserialize_lenient_option_usize"
    )]
    #[schemars(
        with = "crate::schema::IntegerSchema",
        description = "Optional maximum number of entries to expand (1-2000; out-of-range values are clamped). Omit to use the default 10,000-character tree summary."
    )]
    pub limit: Option<usize>,
}

pub struct ListDirTool;

#[async_trait]
impl Tool for ListDirTool {
    type Args = ListDirArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "list_dir"
    }

    fn search_hint(&self) -> &'static str {
        "list directory ls tree files folder"
    }

    fn description(&self) -> &'static str {
        "Lists files and directories in a given path.\n\
         The 'file_path' parameter can be relative to the workspace root or absolute.\n\n\
         Other details:\n    \
         - The result does not display dot-files and dot-directories.\n    \
         - Respects .gitignore patterns (files/directories ignored by git are not shown).\n    \
         - By default, output is budgeted to 10,000 characters: large directories are summarized with file counts and extension breakdowns. Pass 'limit' (1-2000; out-of-range values are clamped) to expand up to that many entries (also capped at ~16KB output).\n    \
         - On remote workspace backends, lists direct non-hidden entries of file_path without gitignore filtering or recursive summary."
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let file_path = crate::classifier_input::redact_and_bound(
            &args.file_path,
            crate::classifier_input::MAX_STRING_CHARS,
        );
        let mut obj = serde_json::Map::new();
        obj.insert(
            "file_path".into(),
            serde_json::Value::String(file_path.text),
        );
        if let Some(limit) = args.limit {
            obj.insert("limit".into(), serde_json::json!(limit));
        }
        ClassifierProjection {
            text: serde_json::Value::Object(obj).to_string(),
            truncated: file_path.truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let root = resolve_session_path(&ctx.cwd, ctx.home_dir.as_deref(), &args.file_path);
        let summary_path = ctx.format_display_path(&root);
        if ctx
            .read_guard
            .as_ref()
            .is_some_and(|g| g.blocks_read(&root, &ctx.read_phase))
        {
            let mut res = crate::tool::permission_denied("");
            res.summary = crate::path_failure_summary(&summary_path, "permission denied");
            return res;
        }
        let authority = ctx.file_backend().authority();
        if authority != "native" && authority != "local" {
            return list_via_backend(ctx, &args, &root, &summary_path).await;
        }
        if ctx.cancel.is_cancelled() {
            return ToolRunResult::from_outcome(
                protocol::InvocationOutcome::Cancelled,
                "cancelled",
                crate::path_failure_summary(&summary_path, "cancelled"),
            );
        }
        if authority == "native" {
            if let Err(err) = ctx
                .file_backend()
                .resolve(&root, FileIntent::Read, &ctx.backend_operation())
                .await
            {
                return match err.kind {
                    BackendErrorKind::Cancelled => ToolRunResult::from_outcome(
                        protocol::InvocationOutcome::Cancelled,
                        "cancelled",
                        crate::path_failure_summary(&summary_path, "cancelled"),
                    ),
                    BackendErrorKind::Denied => {
                        let mut res = crate::tool::permission_denied("");
                        res.summary =
                            crate::path_failure_summary(&summary_path, "permission denied");
                        res
                    }
                    BackendErrorKind::NotFound => ToolRunResult::new(
                        false,
                        format!("not a directory: {summary_path}"),
                        crate::path_failure_summary(&summary_path, "not a directory"),
                    ),
                    _ => ToolRunResult::new(
                        false,
                        format!("Error calling tool: {}", err.message),
                        crate::path_failure_summary(&summary_path, &err.message),
                    ),
                };
            }
        }
        let anchor = ctx.anchored_open_root(&root).or_else(|| {
            ctx.workspace.as_ref().and_then(|ws| {
                crate::rules::anchored_workspace_root(&root, ws.roots()).map(Path::to_path_buf)
            })
        });
        enum WalkOutcome {
            Ready(DirNode, bool),
            Failed(Box<ToolRunResult>),
        }
        let walk_root = root.clone();
        let walk_summary = summary_path.clone();
        let read_guard = ctx.read_guard.clone();
        let read_phase = ctx.read_phase.clone();
        let cancel = ctx.cancel.clone();
        let walk_res = tokio::task::spawn_blocking(move || -> WalkOutcome {
            if cancel.is_cancelled() {
                return WalkOutcome::Failed(Box::new(ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    crate::path_failure_summary(&walk_summary, "cancelled"),
                )));
            }
            let meta = match std::fs::symlink_metadata(&walk_root) {
                Ok(meta) => meta,
                Err(_) => {
                    return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                        false,
                        format!("not a directory: {walk_summary}"),
                        crate::path_failure_summary(&walk_summary, "not a directory"),
                    )));
                }
            };
            if meta.file_type().is_symlink() {
                return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                    false,
                    format!("Path is a symlink: {walk_summary}"),
                    crate::path_failure_summary(&walk_summary, "symlink"),
                )));
            }
            if !meta.is_dir() {
                return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                    false,
                    format!("not a directory: {walk_summary}"),
                    crate::path_failure_summary(&walk_summary, "not a directory"),
                )));
            }
            if let Some(anchor) = anchor {
                if let Err(err) = crate::anchored::verify_dir_nofollow(&anchor, &walk_root) {
                    if crate::anchored::is_nofollow_err(&err) {
                        return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                            false,
                            format!("Path traverses a symlink: {walk_summary}"),
                            crate::path_failure_summary(&walk_summary, "traverses symlink"),
                        )));
                    }
                    return WalkOutcome::Failed(Box::new(ToolRunResult::new(
                        false,
                        format!("not a directory: {walk_summary}"),
                        crate::path_failure_summary(&walk_summary, "not a directory"),
                    )));
                }
            }
            let (tree, truncated) =
                build_tree_with_guard(&walk_root, read_guard.as_ref(), &read_phase, &cancel);
            if cancel.is_cancelled() {
                return WalkOutcome::Failed(Box::new(ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    crate::path_failure_summary(&walk_summary, "cancelled"),
                )));
            }
            WalkOutcome::Ready(tree, truncated)
        })
        .await;
        let (mut tree, truncated) = match walk_res {
            Ok(WalkOutcome::Ready(tree, truncated)) => (tree, truncated),
            Ok(WalkOutcome::Failed(result)) => return *result,
            Err(err) => {
                let err_msg = err.to_string();
                return ToolRunResult::new(
                    false,
                    format!("list_dir failed: {err_msg}"),
                    crate::path_failure_summary(&summary_path, &err_msg),
                );
            }
        };

        let display_path = compute_display_path(ctx, &args.file_path, &root);
        let entry_count = tree.files.len().saturating_add(tree.subdirs.len());
        let (body, rows, limit_truncated) = match args.limit {
            Some(raw_limit) => {
                expand_with_entry_limit(&mut tree, raw_limit, TOP_K_EXTENSIONS, truncated)
            }
            None => {
                let (body, rows) = budget_expand(
                    &mut tree,
                    DEFAULT_MAX_OUTPUT_CHARS,
                    TOP_K_EXTENSIONS,
                    truncated,
                    ROOT_TRUNCATION_NOTICE,
                );
                (body, rows, false)
            }
        };
        let trimmed_body = body.trim_end();
        let prompt_text = if trimmed_body.is_empty() {
            format!("- {display_path}/")
        } else {
            format!("- {display_path}/\n{trimmed_body}")
        };
        let noun = if entry_count == 1 { "entry" } else { "entries" };
        let is_truncated =
            truncated || limit_truncated || prompt_text.contains("too large to list fully");
        let summary = if is_truncated {
            format!("{summary_path} (truncated) ({entry_count} {noun})")
        } else {
            format!("{summary_path} ({entry_count} {noun})")
        };
        ToolRunResult::new(true, prompt_text, summary).with_display(ToolDisplayData::List(
            ListDisplay {
                root: clamp_display_text(&summary_path, MAX_DISPLAY_BYTES),
                rows,
                entry_count,
                truncated: is_truncated,
            },
        ))
    }
}

async fn list_via_backend(
    ctx: &ToolContext,
    args: &ListDirArgs,
    root: &Path,
    summary_path: &str,
) -> ToolRunResult {
    let entries = match ctx.list_backend_dir(root).await {
        Ok(entries) => entries,
        Err(err) => {
            let reason = err.user_message();
            return ToolRunResult::new(
                false,
                format!("failed to list {summary_path}: {reason}"),
                crate::path_failure_summary(summary_path, &reason),
            );
        }
    };
    let mut names = Vec::new();
    for entry in entries {
        if blocked(ctx, &entry.path) {
            continue;
        }
        let Some(name) = entry.path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let rendered = match entry.kind {
            crate::DirectoryEntryKind::Directory => format!("{name}/"),
            _ => name.to_string(),
        };
        names.push(rendered);
    }
    names.sort();
    let entry_count = names.len();
    let display_path = compute_display_path(ctx, &args.file_path, root);
    let header = format!("- {display_path}/");
    let mut out = header.clone();
    let limit_spec = args
        .limit
        .map(|raw| (raw, raw.clamp(1, MAX_LIST_DIR_LIMIT)));
    let effective_limit = limit_spec.map(|(_, eff)| eff);
    let char_budget = if effective_limit.is_some() {
        LIMIT_MODE_MAX_BYTES
    } else {
        DEFAULT_MAX_OUTPUT_CHARS
    };
    let mut truncated_by_limit = false;
    let mut truncated_by_bytes = false;
    let mut shown = 0usize;
    let notice_overhead = if effective_limit.is_some() {
        256usize.max(1usize + ROOT_TRUNCATION_NOTICE.len())
    } else {
        1usize + ROOT_TRUNCATION_NOTICE.len()
    };
    let line_budget = char_budget.saturating_sub(notice_overhead);
    for name in &names {
        if effective_limit.is_some_and(|limit| shown >= limit) {
            truncated_by_limit = true;
            break;
        }
        let line = format!("\n  - {name}");
        if out.len().saturating_add(line.len()) > line_budget.max(header.len()) {
            truncated_by_bytes = true;
            break;
        }
        out.push_str(&line);
        shown += 1;
    }
    let truncated = truncated_by_limit || truncated_by_bytes;
    if truncated {
        out.push('\n');
        if let Some((raw_limit, effective_limit)) = limit_spec {
            let notice = format_root_limit_truncation_notice(
                shown,
                entry_count,
                raw_limit,
                effective_limit,
                truncated_by_bytes,
            );
            out.push_str(&notice);
        } else {
            out.push_str(ROOT_TRUNCATION_NOTICE);
        }
    } else if let Some((raw_limit, effective_limit)) = limit_spec {
        if let Some(clamp_note) = format_untruncated_clamp_notice(raw_limit, effective_limit) {
            out.push('\n');
            out.push_str(&clamp_note);
        }
    }
    let noun = if entry_count == 1 { "entry" } else { "entries" };
    let summary = if truncated {
        format!("{summary_path} (truncated) ({entry_count} {noun})")
    } else {
        format!("{summary_path} ({entry_count} {noun})")
    };
    ToolRunResult::new(true, out, summary).with_display(ToolDisplayData::List(ListDisplay {
        root: clamp_display_text(summary_path, MAX_DISPLAY_BYTES),
        rows: Vec::new(),
        entry_count,
        truncated,
    }))
}

fn compute_display_path(ctx: &ToolContext, target: &str, root: &Path) -> String {
    let resolved = if target.trim().is_empty() || target.trim() == "." {
        ctx.cwd.clone()
    } else {
        root.to_path_buf()
    };
    ctx.format_display_path(&resolved)
}

fn blocked(ctx: &ToolContext, path: &Path) -> bool {
    blocked_with_guard(ctx.read_guard.as_ref(), &ctx.read_phase, path)
}

fn blocked_with_guard(guard: Option<&ReadPathGuard>, phase: &ReadGuardPhase, path: &Path) -> bool {
    guard.is_some_and(|g| g.blocks_read(path, phase))
}

fn list_dir_walk_builder_with_guard(
    root: &Path,
    guard: Option<ReadPathGuard>,
    phase: ReadGuardPhase,
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .standard_filters(true)
        .follow_links(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true);
    if let Some(guard) = guard {
        builder.filter_entry(move |entry| !guard.blocks_read(entry.path(), &phase));
    }
    builder
}

#[derive(Debug, Default)]
struct DirAccum {
    total_files: usize,
    by_ext: HashMap<String, usize>,
}

impl DirAccum {
    fn add_ext(&mut self, ext: &str) {
        self.total_files += 1;
        *self.by_ext.entry(ext.to_owned()).or_default() += 1;
    }

    fn to_summary(&self, top_n: usize) -> String {
        if self.by_ext.is_empty() {
            return String::new();
        }
        let mut items: Vec<(String, usize)> =
            self.by_ext.iter().map(|(k, v)| (k.clone(), *v)).collect();
        items.sort_by(|a, b| match b.1.cmp(&a.1) {
            std::cmp::Ordering::Equal => a.0.cmp(&b.0),
            other => other,
        });
        let mut parts: Vec<String> = Vec::new();
        let mut top_sum: usize = 0;
        for (ext, count) in items.iter().take(top_n) {
            top_sum += *count;
            if ext == "no-ext" {
                parts.push(format!("{count} *no-ext"));
            } else {
                parts.push(format!("{count} *.{ext}"));
            }
        }
        let ellipsis = if top_sum < self.total_files {
            ", ..."
        } else {
            ""
        };
        let file_word = if self.total_files == 1 {
            "file"
        } else {
            "files"
        };
        format!(
            "[{} {} in subtree: {}{ellipsis}]",
            self.total_files,
            file_word,
            parts.join(", ")
        )
    }
}

fn ext_key_from_path(path: &Path) -> String {
    path.extension().map_or("no-ext".to_string(), |s| {
        s.to_string_lossy().to_ascii_lowercase()
    })
}

#[derive(Debug)]
struct DirNode {
    depth: usize,
    files: Vec<String>,
    subdirs: Vec<String>,
    children: HashMap<String, DirNode>,
    subtree: DirAccum,
    is_expanded: bool,
}

impl DirNode {
    fn new(depth: usize) -> Self {
        Self {
            depth,
            files: Vec::new(),
            subdirs: Vec::new(),
            children: HashMap::new(),
            subtree: DirAccum::default(),
            is_expanded: false,
        }
    }

    fn add_item(&mut self, rel_parts: &[&str], is_dir: bool) {
        if rel_parts.is_empty() {
            return;
        }
        if rel_parts.len() == 1 {
            let name = rel_parts[0].to_owned();
            if is_dir {
                let key = format!("{name}/");
                if !self.children.contains_key(&key) {
                    self.children
                        .insert(key.clone(), DirNode::new(self.depth + 1));
                    self.subdirs.push(key);
                }
            } else {
                let ext = ext_key_from_path(Path::new(&name));
                self.files.push(name);
                self.subtree.add_ext(&ext);
            }
            return;
        }
        let subdir = rel_parts[0];
        let key = format!("{subdir}/");
        if !self.children.contains_key(&key) {
            self.children
                .insert(key.clone(), DirNode::new(self.depth + 1));
            self.subdirs.push(key.clone());
        }
        let child = self.children.get_mut(&key).expect("just inserted");
        child.add_item(&rel_parts[1..], is_dir);
        if !is_dir {
            let ext = ext_key_from_path(Path::new(rel_parts.last().unwrap()));
            self.subtree.add_ext(&ext);
        }
    }

    fn sort_recursive(&mut self) {
        self.files.sort_by_key(|a| a.to_ascii_lowercase());
        self.subdirs.sort_by_key(|a| a.to_ascii_lowercase());
        for child in self.children.values_mut() {
            child.sort_recursive();
        }
    }

    fn all_subitems_sorted(&self) -> Vec<&str> {
        let mut items: Vec<&str> = self
            .files
            .iter()
            .map(String::as_str)
            .chain(self.subdirs.iter().map(String::as_str))
            .collect();
        items.sort_by_key(|a| a.to_ascii_lowercase());
        items
    }

    fn subitem_line(&self, name: &str) -> String {
        let indent = "  ".repeat(self.depth + 1);
        format!("{indent}- {name}")
    }

    fn summary_str(&self, top_k: usize) -> String {
        self.subtree.to_summary(top_k)
    }

    fn summary_char_cost(&self, top_k: usize) -> usize {
        let s = self.summary_str(top_k);
        if s.is_empty() {
            return 0;
        }
        (self.depth + 1) * 2 + s.len() + 1
    }

    fn render_expanded(&self, top_k: usize, mut rows: Option<&mut Vec<ListRow>>) -> String {
        let mut out = String::new();
        for name in self.all_subitems_sorted() {
            out.push_str(&self.subitem_line(name));
            out.push('\n');
            if let Some(rows) = rows.as_deref_mut() {
                rows.push(list_entry_row(name, self.depth + 1));
            }
            if let Some(child) = self.children.get(name) {
                out.push_str(&child.render_subtree(top_k, rows.as_deref_mut()));
            }
        }
        out
    }

    fn render_subtree(&self, top_k: usize, mut rows: Option<&mut Vec<ListRow>>) -> String {
        if self.is_expanded {
            return self.render_expanded(top_k, rows);
        }
        let summary = self.summary_str(top_k);
        if summary.is_empty() {
            return String::new();
        }
        let indent = "  ".repeat(self.depth + 1);
        if let Some(rows) = rows.as_mut() {
            rows.push(ListRow::Summary {
                depth: self.depth + 1,
                text: summary.clone(),
            });
        }
        format!("{indent}{summary}\n")
    }
}

fn seed_depth1_children(
    root: &Path,
    root_node: &mut DirNode,
    guard: Option<&ReadPathGuard>,
    phase: &ReadGuardPhase,
    cancel: &CancellationToken,
) -> bool {
    let walker = list_dir_walk_builder_with_guard(root, guard.cloned(), phase.clone())
        .max_depth(Some(1))
        .build();
    let mut seed_count: usize = 0;
    for entry in walker {
        if cancel.is_cancelled() {
            return false;
        }
        let Ok(entry) = entry else { continue };
        if entry.depth() != 1 {
            continue;
        }
        if blocked_with_guard(guard, phase, entry.path()) {
            continue;
        }
        let Some(ft) = entry.file_type() else {
            continue;
        };
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        seed_count += 1;
        if seed_count > MAX_SEED_ITEMS {
            return true;
        }
        root_node.add_item(&[name], ft.is_dir());
    }
    false
}

fn build_tree_with_guard(
    root: &Path,
    guard: Option<&ReadPathGuard>,
    phase: &ReadGuardPhase,
    cancel: &CancellationToken,
) -> (DirNode, bool) {
    let mut root_node = DirNode::new(0);
    let seed_truncated = seed_depth1_children(root, &mut root_node, guard, phase, cancel);
    let walker = list_dir_walk_builder_with_guard(root, guard.cloned(), phase.clone()).build();
    let mut item_count: usize = 0;
    let mut walk_truncated = false;
    for entry in walker {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(entry) = entry else { continue };
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if entry.depth() <= 1 {
            continue;
        }
        if blocked_with_guard(guard, phase, entry.path()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
        if parts.is_empty() {
            continue;
        }
        item_count += 1;
        if item_count > MAX_GLOBAL_ITEMS {
            walk_truncated = true;
            break;
        }
        root_node.add_item(&parts, ft.is_dir());
    }
    root_node.sort_recursive();
    (root_node, seed_truncated || walk_truncated)
}

fn budget_expand(
    root: &mut DirNode,
    max_chars: usize,
    top_k: usize,
    truncated: bool,
    truncation_notice: &str,
) -> (String, Vec<ListRow>) {
    let cutoff_msg = if truncated {
        format!(
            "\nNote: there are more than {MAX_GLOBAL_ITEMS} items in the directory, \
             so not all files may be shown.\n"
        )
    } else {
        String::new()
    };
    if root.files.is_empty() && root.subdirs.is_empty() {
        let mut out = String::new();
        let mut rows = Vec::new();
        push_notice(&mut out, &mut rows, &cutoff_msg);
        return (out, rows);
    }
    root.is_expanded = true;
    let root_expanded = root.render_expanded(top_k, None);
    if root_expanded.len() > max_chars {
        let (mut out, mut rows) = render_truncated_root(root, max_chars, top_k, truncation_notice);
        push_notice(&mut out, &mut rows, &cutoff_msg);
        return (out, rows);
    }
    let mut remaining = max_chars - root_expanded.len();
    let mut queue: VecDeque<Vec<String>> = VecDeque::new();
    for name in &root.subdirs {
        queue.push_back(vec![name.clone()]);
    }
    while let Some(node_path) = queue.pop_front() {
        let Some(node) = navigate_mut(root, &node_path) else {
            continue;
        };
        node.is_expanded = true;
        let expanded = node.render_expanded(top_k, None);
        let summary_cost = node.summary_char_cost(top_k);
        if expanded.len() > remaining + summary_cost {
            node.is_expanded = false;
            continue;
        }
        remaining += summary_cost;
        remaining -= expanded.len();
        let child_names: Vec<String> = node.subdirs.clone();
        for child_name in child_names {
            let mut child_path = node_path.clone();
            child_path.push(child_name);
            queue.push_back(child_path);
        }
    }
    let mut rows = Vec::new();
    let mut out = root.render_expanded(top_k, Some(&mut rows));
    push_notice(&mut out, &mut rows, &cutoff_msg);
    (out, rows)
}

fn expand_with_entry_limit(
    root: &mut DirNode,
    raw_limit: usize,
    top_k: usize,
    truncated: bool,
) -> (String, Vec<ListRow>, bool) {
    expand_with_entry_limit_with_budget(root, raw_limit, LIMIT_MODE_MAX_BYTES, top_k, truncated)
}

fn expand_with_entry_limit_with_budget(
    root: &mut DirNode,
    raw_limit: usize,
    max_bytes: usize,
    top_k: usize,
    truncated: bool,
) -> (String, Vec<ListRow>, bool) {
    let effective_limit = raw_limit.clamp(1, MAX_LIST_DIR_LIMIT);
    let cutoff_msg = if truncated {
        format!(
            "\nNote: there are more than {MAX_GLOBAL_ITEMS} items in the directory, \
             so not all files may be shown.\n"
        )
    } else {
        String::new()
    };
    if root.files.is_empty() && root.subdirs.is_empty() {
        let mut out = String::new();
        let mut rows = Vec::new();
        if let Some(clamp_note) = format_untruncated_clamp_notice(raw_limit, effective_limit) {
            push_notice(&mut out, &mut rows, &clamp_note);
        }
        push_notice(&mut out, &mut rows, &cutoff_msg);
        return (out, rows, false);
    }
    let root_direct = root.files.len().saturating_add(root.subdirs.len());
    root.is_expanded = true;
    let root_expanded = root.render_expanded(top_k, None);
    if root_direct > effective_limit || root_expanded.len() > max_bytes {
        let mut out = String::new();
        let mut rows = Vec::new();
        let mut remaining = max_bytes;
        let child_summary_indent = "  ".repeat(root.depth + 2);
        let mut shown = 0usize;
        let mut stopped_by_bytes = false;
        for name in root.all_subitems_sorted() {
            if shown >= effective_limit {
                break;
            }
            let mut chunk = root.subitem_line(name);
            chunk.push('\n');
            let child_summary = root.children.get(name).and_then(|child| {
                let summary = child.summary_str(top_k);
                (!summary.is_empty()).then_some(summary)
            });
            if let Some(summary) = child_summary.as_deref() {
                chunk.push_str(&format!("{child_summary_indent}{summary}\n"));
            }
            if chunk.len() > remaining {
                stopped_by_bytes = true;
                break;
            }
            out.push_str(&chunk);
            remaining -= chunk.len();
            shown += 1;
            rows.push(list_entry_row(name, root.depth + 1));
            if let Some(summary) = child_summary {
                rows.push(ListRow::Summary {
                    depth: root.depth + 2,
                    text: summary,
                });
            }
        }
        let notice = format_root_limit_truncation_notice(
            shown,
            root_direct,
            raw_limit,
            effective_limit,
            stopped_by_bytes,
        );
        push_notice(&mut out, &mut rows, &notice);
        push_notice(&mut out, &mut rows, &cutoff_msg);
        return (out, rows, true);
    }

    let mut used_entries = root_direct;
    let mut remaining = max_bytes - root_expanded.len();
    let mut collapsed_by_entry_limit = false;
    let mut collapsed_by_bytes = false;
    let mut queue: VecDeque<Vec<String>> = VecDeque::new();
    for name in &root.subdirs {
        queue.push_back(vec![name.clone()]);
    }
    while let Some(node_path) = queue.pop_front() {
        let Some(node) = navigate_mut(root, &node_path) else {
            continue;
        };
        let child_direct = node.files.len().saturating_add(node.subdirs.len());
        if used_entries.saturating_add(child_direct) > effective_limit {
            if child_direct > 0 {
                collapsed_by_entry_limit = true;
            }
            continue;
        }
        node.is_expanded = true;
        let expanded = node.render_expanded(top_k, None);
        let summary_cost = node.summary_char_cost(top_k);
        if expanded.len() > remaining + summary_cost {
            node.is_expanded = false;
            collapsed_by_bytes = true;
            continue;
        }
        used_entries = used_entries.saturating_add(child_direct);
        remaining += summary_cost;
        remaining -= expanded.len();
        let child_names: Vec<String> = node.subdirs.clone();
        for child_name in child_names {
            let mut child_path = node_path.clone();
            child_path.push(child_name);
            queue.push_back(child_path);
        }
    }
    let collapsed = collapsed_by_entry_limit || collapsed_by_bytes;
    let mut rows = Vec::new();
    let mut out = root.render_expanded(top_k, Some(&mut rows));
    if collapsed {
        let limit_label = format_limit_label(raw_limit, effective_limit);
        let notice = if collapsed_by_bytes {
            let reason = if effective_limit >= MAX_LIST_DIR_LIMIT && collapsed_by_entry_limit {
                "max limit and output size limit reached"
            } else {
                "output size limit reached"
            };
            format!(
                "\n    [Expanded {used_entries} entries ({limit_label}; {reason}). \
                 List a narrower subdirectory.]"
            )
        } else if effective_limit < MAX_LIST_DIR_LIMIT {
            let next = (effective_limit.saturating_mul(2)).min(MAX_LIST_DIR_LIMIT);
            format!(
                "\n    [Expanded {used_entries} entries ({limit_label}). \
                 Use limit={next} (max {MAX_LIST_DIR_LIMIT}) or list a subdirectory for more.]"
            )
        } else {
            format!(
                "\n    [Expanded {used_entries} entries ({limit_label}; max limit reached). \
                 List a narrower subdirectory.]"
            )
        };
        push_notice(&mut out, &mut rows, &notice);
    } else if let Some(clamp_note) = format_untruncated_clamp_notice(raw_limit, effective_limit) {
        push_notice(&mut out, &mut rows, &clamp_note);
    }
    push_notice(&mut out, &mut rows, &cutoff_msg);
    (out, rows, collapsed)
}

fn navigate_mut<'a>(root: &'a mut DirNode, path: &[String]) -> Option<&'a mut DirNode> {
    let mut node = root;
    for key in path {
        node = node.children.get_mut(key)?;
    }
    Some(node)
}

fn render_truncated_root(
    root: &DirNode,
    max_chars: usize,
    top_k: usize,
    notice: &str,
) -> (String, Vec<ListRow>) {
    let mut out = String::new();
    let mut rows = Vec::new();
    let mut remaining = max_chars;
    let child_summary_indent = "  ".repeat(root.depth + 2);
    for name in root.all_subitems_sorted() {
        let mut chunk = root.subitem_line(name);
        chunk.push('\n');
        let child_summary = root.children.get(name).and_then(|child| {
            let summary = child.summary_str(top_k);
            (!summary.is_empty()).then_some(summary)
        });
        if let Some(summary) = child_summary.as_deref() {
            chunk.push_str(&format!("{child_summary_indent}{summary}\n"));
        }
        if chunk.len() > remaining {
            break;
        }
        out.push_str(&chunk);
        remaining -= chunk.len();
        rows.push(list_entry_row(name, root.depth + 1));
        if let Some(summary) = child_summary {
            rows.push(ListRow::Summary {
                depth: root.depth + 2,
                text: summary,
            });
        }
    }
    push_notice(&mut out, &mut rows, notice);
    (out, rows)
}

fn list_entry_row(name: &str, depth: usize) -> ListRow {
    if name.ends_with('/') {
        ListRow::Directory {
            path: name.to_string(),
            depth,
        }
    } else {
        ListRow::File {
            path: name.to_string(),
            depth,
        }
    }
}

fn push_notice(out: &mut String, rows: &mut Vec<ListRow>, notice: &str) {
    if notice.is_empty() {
        return;
    }
    out.push_str(notice);
    let text = notice.trim();
    if !text.is_empty() {
        rows.push(ListRow::Notice {
            text: text.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{
        PermissionPolicy, PermissionRule, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool,
        SessionPolicy,
    };
    use crate::tool::Tool;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn list_dir_rejects_legacy_target_directory_alias() {
        assert!(serde_json::from_value::<ListDirArgs>(serde_json::json!({
            "target_directory": "."
        }))
        .is_err());
    }

    #[tokio::test]
    async fn list_dir_skips_denied_children() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.txt"), "ok").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "SECRET=1").unwrap();
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("**/secret.txt".into()),
        }])
        .unwrap();
        let session = SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };
        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: None,
                },
            )
            .await;
        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(!listed.prompt_text.contains("secret.txt"));
        assert!(listed.prompt_text.contains("ok.txt"));
        assert!(!listed.prompt_text.contains(".env"));
    }

    #[tokio::test]
    async fn list_dir_does_not_descend_into_an_exactly_denied_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public.txt"), "public").unwrap();
        let private = dir.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::write(private.join("secret.txt"), "secret").unwrap();
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Read,
            pattern: Some("private".into()),
        }])
        .unwrap();
        let session = SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let ctx = ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            output_observer: None,
            workspace: None,
            read_guard: Some(ReadPathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
            file_read_path_mode: crate::FileReadPathMode::default(),
            file_reads: None,
            read_phase: ReadGuardPhase::Preview,
            write_guard: None,
            snapshot: None,
            image_store: None,
            changes: None,
            change_call: None,
            execution_owner: crate::ExecutionOwner {
                session_id: String::new(),
                executor_id: None,
                turn_id: None,
            },
            sandbox: crate::SandboxRequirement::NotRequired,
            acp_confirmed: false,
            files: None,
            discovery: None,
            terminal_observer: None,
            call_id: None,
            turn_id: None,
            sampling_request_id: None,
            stall_view: Default::default(),
            task_origin: None,
            output_pump_slot: None,
            tool_snapshot: None,
            read_only_bash: false,
            approved_shell_state: None,
            approved_shell_environment: None,
            shell_dispatch_check: None,
            home_dir: None,
        };

        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: None,
                },
            )
            .await;

        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(listed.prompt_text.contains("public.txt"));
        assert!(
            !listed.prompt_text.contains("private"),
            "{}",
            listed.prompt_text
        );
        assert!(
            !listed.prompt_text.contains("secret.txt"),
            "{}",
            listed.prompt_text
        );
    }

    #[tokio::test]
    async fn list_dir_hides_dotfiles_and_summarizes_large_dirs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".hidden"), "x").unwrap();
        std::fs::write(dir.path().join("visible.rs"), "x").unwrap();
        let nested = dir.path().join("src");
        std::fs::create_dir(&nested).unwrap();
        for i in 0..20 {
            std::fs::write(nested.join(format!("f{i}.rs")), "x").unwrap();
        }
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: None,
                },
            )
            .await;
        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(listed.prompt_text.contains("visible.rs"));
        assert!(!listed.prompt_text.contains(".hidden"));
        assert!(
            listed.prompt_text.contains("src/"),
            "{}",
            listed.prompt_text
        );
        assert!(
            !listed.prompt_text.contains(".hidden"),
            "{}",
            listed.prompt_text
        );
    }

    #[tokio::test]
    async fn list_dir_summary_reports_zero_entries_for_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: None,
                },
            )
            .await;

        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(
            listed.summary.ends_with("(0 entries)"),
            "{}",
            listed.summary
        );
    }

    #[tokio::test]
    async fn list_dir_summary_counts_direct_directory_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "a").unwrap();
        std::fs::write(dir.path().join("b.rs"), "b").unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: None,
                },
            )
            .await;

        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(
            listed.summary.ends_with("(3 entries)"),
            "{}",
            listed.summary
        );
    }

    #[tokio::test]
    async fn list_dir_summary_count_ignores_subtree_summary_lines() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("src");
        std::fs::create_dir(&nested).unwrap();
        for index in 0..400 {
            std::fs::write(
                nested.join(format!("file-{index:03}-with-a-long-name.rs")),
                "x",
            )
            .unwrap();
        }
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let listed = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: None,
                },
            )
            .await;

        assert!(listed.ok, "{}", listed.prompt_text);
        assert!(
            listed.prompt_text.contains("files in subtree"),
            "{}",
            listed.prompt_text
        );
        assert!(listed.summary.ends_with("(1 entry)"), "{}", listed.summary);
    }

    #[test]
    fn subtree_summary_lists_top_extensions() {
        let mut acc = DirAccum::default();
        for _ in 0..5 {
            acc.add_ext("rs");
        }
        for _ in 0..2 {
            acc.add_ext("toml");
        }
        acc.add_ext("md");
        acc.add_ext("lock");
        let summary = acc.to_summary(3);
        assert_eq!(
            summary,
            "[9 files in subtree: 5 *.rs, 2 *.toml, 1 *.lock, ...]"
        );
    }

    #[test]
    fn budget_expand_summarizes_when_child_listing_exceeds_budget() {
        let mut root = DirNode::new(0);
        for i in 0..40 {
            let name = format!("file_{i:02}_aaaaaaaaaaaaaaaa.rs");
            root.add_item(&["nested", &name], false);
        }
        root.sort_recursive();
        let (body, rows) = budget_expand(&mut root, 180, 3, false, "NOTICE");
        assert!(
            body.contains("files in subtree") && body.contains("*.rs"),
            "expected subtree summary, got: {body}"
        );
        assert!(!body.contains("file_00_aaaaaaaaaaaaaaaa.rs"), "{body}");
        assert!(rows
            .iter()
            .any(|row| matches!(row, ListRow::Summary { .. })));
        assert!(!rows.iter().any(|row| matches!(
            row,
            ListRow::File { path, .. } if path.contains("file_00_aaaaaaaaaaaaaaaa.rs")
        )));
    }

    #[tokio::test]
    async fn list_dir_native_backend_blocks_outside_workspace_and_symlinks() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("sub")).unwrap();
        std::fs::write(outside.path().join("sub/leak.txt"), "secret").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), ws.path().join("link_dir")).unwrap();

        let identity =
            protocol::WorkspaceIdentity::new("native".into(), ws.path().to_path_buf(), vec![])
                .unwrap();
        let policy = crate::SessionPolicy {
            policy: crate::PermissionPolicy::compile(&crate::default_sensitive_rules()).unwrap(),
            enforce_workspace_boundary: true,
            ..crate::SessionPolicy::default()
        };
        let backend = std::sync::Arc::new(crate::NativeFileBackend::new(
            identity.clone(),
            policy.clone(),
            crate::FileOpLock::new(),
        ));
        let ctx = ToolContext::new(ws.path().to_path_buf(), CancellationToken::new())
            .with_workspace(identity)
            .with_files(backend);

        let outside_res = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: outside.path().to_string_lossy().into_owned(),
                    limit: None,
                },
            )
            .await;
        assert!(!outside_res.ok);

        #[cfg(unix)]
        {
            let link_root_res = ListDirTool
                .run(
                    &ctx,
                    ListDirArgs {
                        file_path: "link_dir".into(),
                        limit: None,
                    },
                )
                .await;
            assert!(!link_root_res.ok);

            let link_sub_res = ListDirTool
                .run(
                    &ctx,
                    ListDirArgs {
                        file_path: "link_dir/sub".into(),
                        limit: None,
                    },
                )
                .await;
            assert!(!link_sub_res.ok);
            assert!(!link_sub_res.prompt_text.contains("leak.txt"));
        }
    }

    #[tokio::test]
    async fn list_via_backend_truncates_oversized_remote_listing() {
        struct ManyEntriesBackend(usize);

        #[async_trait]
        impl crate::backends::FileBackend for ManyEntriesBackend {
            fn authority(&self) -> crate::backends::BackendAuthorityId {
                "remote".into()
            }
            async fn resolve(
                &self,
                path: &Path,
                _intent: FileIntent,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<crate::backends::PathIdentity> {
                Ok(crate::backends::PathIdentity {
                    authority: "remote".into(),
                    namespace: "remote".into(),
                    logical_path: path.to_path_buf(),
                    verified: path.to_string_lossy().into_owned(),
                })
            }
            async fn read_text(
                &self,
                _path: &crate::backends::PathIdentity,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<crate::backends::TextSnapshot> {
                Err(crate::backends::BackendError::unsupported("unused"))
            }
            async fn read_binary(
                &self,
                _path: &crate::backends::PathIdentity,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<Vec<u8>> {
                Err(crate::backends::BackendError::unsupported("unused"))
            }
            async fn list_dir(
                &self,
                path: &crate::backends::PathIdentity,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<Vec<crate::backends::DirectoryEntry>> {
                Ok((0..self.0)
                    .map(|i| crate::backends::DirectoryEntry {
                        path: path
                            .logical_path
                            .join(format!("very_long_entry_name_{i:05}.txt")),
                        kind: crate::backends::DirectoryEntryKind::File,
                    })
                    .collect())
            }
            async fn write_text(
                &self,
                _path: &crate::backends::PathIdentity,
                _text: &str,
                _precondition: crate::backends::WritePrecondition,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<crate::backends::WriteReceipt> {
                Err(crate::backends::BackendError::unsupported("unused"))
            }
        }

        let ctx = ToolContext::new(
            std::path::PathBuf::from("/remote"),
            CancellationToken::new(),
        )
        .with_files(std::sync::Arc::new(ManyEntriesBackend(600)));
        let res = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: None,
                },
            )
            .await;
        assert!(res.ok);
        assert!(res.prompt_text.len() <= DEFAULT_MAX_OUTPUT_CHARS);
        assert!(res.summary.contains("(truncated)"));
        let Some(ToolDisplayData::List(display)) = res.display else {
            panic!("expected ListDisplay");
        };
        assert!(display.truncated);
        assert_eq!(display.entry_count, 600);
    }

    #[tokio::test]
    async fn list_dir_failure_summaries_include_path_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        std::fs::write(cwd.join("plain.txt"), "hello").unwrap();
        let link_target = cwd.join("target_dir");
        std::fs::create_dir(&link_target).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&link_target, cwd.join("link_dir")).unwrap();

        let ctx = ToolContext::new(cwd.clone(), CancellationToken::new());

        let missing = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: "src/nope".into(),
                    limit: None,
                },
            )
            .await;
        assert!(!missing.ok);
        assert_eq!(missing.summary, "src/nope (not a directory)");

        let file_res = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: "plain.txt".into(),
                    limit: None,
                },
            )
            .await;
        assert!(!file_res.ok);
        assert_eq!(file_res.summary, "plain.txt (not a directory)");

        #[cfg(unix)]
        {
            let sym_res = ListDirTool
                .run(
                    &ctx,
                    ListDirArgs {
                        file_path: "link_dir".into(),
                        limit: None,
                    },
                )
                .await;
            assert!(!sym_res.ok);
            assert_eq!(sym_res.summary, "link_dir (symlink)");
        }

        let session = crate::rules::SessionPolicy {
            policy: crate::rules::PermissionPolicy::compile(&[crate::rules::PermissionRule {
                action: crate::rules::RuleAction::Deny,
                tool: crate::rules::RuleTool::Read,
                pattern: Some("private/*".into()),
            }])
            .unwrap(),
            ..crate::rules::SessionPolicy::default()
        };
        let guarded_ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
            .with_guards(Some(ReadPathGuard::from_policy(&session, cwd)), None);
        let denied = ListDirTool
            .run(
                &guarded_ctx,
                ListDirArgs {
                    file_path: "private/sub".into(),
                    limit: None,
                },
            )
            .await;
        assert!(!denied.ok);
        assert_eq!(denied.summary, "private/sub (permission denied)");
    }

    #[tokio::test]
    async fn list_dir_limit_expands_entries_and_guides_next_limit() {
        let parsed: ListDirArgs = serde_json::from_value(serde_json::json!({
            "file_path": ".",
            "limit": "25"
        }))
        .unwrap();
        assert_eq!(parsed.limit, Some(25));

        let schema = crate::generate_schema::<ListDirArgs>();
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["limit"]["type"], "integer");

        let dir = tempfile::tempdir().unwrap();
        for i in 0..300 {
            std::fs::write(
                dir.path()
                    .join(format!("file_{i:03}_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.txt")),
                "x",
            )
            .unwrap();
        }
        let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());

        let capped = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: Some(10),
                },
            )
            .await;
        assert!(capped.ok, "{}", capped.prompt_text);
        assert!(capped.summary.contains("(truncated)"), "{}", capped.summary);
        assert!(
            capped.prompt_text.contains(
                "[Showing 10 of 300 entries (limit=10). Use limit=20 (max 2000) for more"
            ),
            "{}",
            capped.prompt_text
        );
        assert!(capped.prompt_text.contains("file_009_"));
        assert!(!capped.prompt_text.contains("file_010_"));

        // limit=500 fits all 300 entries under LIMIT_MODE_MAX_BYTES (~15.8KB) whereas default 10KB truncates.
        let expanded = ListDirTool
            .run(
                &ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: Some(500),
                },
            )
            .await;
        assert!(expanded.ok, "{}", expanded.prompt_text);
        assert!(expanded.prompt_text.contains("file_000_"));
        assert!(expanded.prompt_text.contains("file_299_"));
        assert!(
            !expanded.summary.contains("(truncated)"),
            "{}",
            expanded.summary
        );
    }

    #[test]
    fn list_dir_description_and_schema_document_thresholds_and_clamping() {
        let desc = ListDirTool.description();
        assert!(desc.contains("10,000 characters"), "{desc}");
        assert!(desc.contains("1-2000"), "{desc}");
        assert!(desc.contains("clamped"), "{desc}");

        let schema = crate::generate_schema::<ListDirArgs>();
        let limit_desc = schema["properties"]["limit"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(limit_desc.contains("1-2000"), "{limit_desc}");
        assert!(limit_desc.contains("clamped"), "{limit_desc}");
        assert!(limit_desc.contains("10,000"), "{limit_desc}");
    }

    #[tokio::test]
    async fn list_dir_limit_clamping_and_at_limit_notices_are_honest() {
        // 1. High clamp without truncation (3 files, limit=5000 -> clamped to 2000).
        let small = tempfile::tempdir().unwrap();
        for i in 0..3 {
            std::fs::write(small.path().join(format!("f{i}.txt")), "x").unwrap();
        }
        let small_ctx = ToolContext::new(small.path().to_path_buf(), CancellationToken::new());
        let high_small = ListDirTool
            .run(
                &small_ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: Some(5000),
                },
            )
            .await;
        assert!(high_small.ok, "{}", high_small.prompt_text);
        assert!(
            !high_small.summary.contains("(truncated)"),
            "{}",
            high_small.summary
        );
        assert!(
            high_small
                .prompt_text
                .contains("[Note: limit=5000 was clamped to 2000 (valid range 1-2000).]"),
            "{}",
            high_small.prompt_text
        );

        // 2. Low clamp on empty directory (limit=0 -> clamped to 1).
        let empty = tempfile::tempdir().unwrap();
        let empty_ctx = ToolContext::new(empty.path().to_path_buf(), CancellationToken::new());
        let low_empty = ListDirTool
            .run(
                &empty_ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: Some(0),
                },
            )
            .await;
        assert!(low_empty.ok, "{}", low_empty.prompt_text);
        assert!(
            !low_empty.summary.contains("(truncated)"),
            "{}",
            low_empty.summary
        );
        assert!(
            low_empty
                .prompt_text
                .contains("[Note: limit=0 was clamped to 1 (valid range 1-2000).]"),
            "{}",
            low_empty.prompt_text
        );

        // 3. Low clamp with root truncation (5 files, limit=0 -> limit=1, clamped from 0).
        let five = tempfile::tempdir().unwrap();
        for i in 0..5 {
            std::fs::write(five.path().join(format!("f{i}.txt")), "x").unwrap();
        }
        let five_ctx = ToolContext::new(five.path().to_path_buf(), CancellationToken::new());
        let low_trunc = ListDirTool
            .run(
                &five_ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: Some(0),
                },
            )
            .await;
        assert!(low_trunc.ok, "{}", low_trunc.prompt_text);
        assert!(
            low_trunc.summary.contains("(truncated)"),
            "{}",
            low_trunc.summary
        );
        assert!(
            low_trunc.prompt_text.contains(
                "[Showing 1 of 5 entries (limit=1, clamped from 0). Use limit=2 (max 2000) for more"
            ),
            "{}",
            low_trunc.prompt_text
        );

        // 4. High clamp on large root hitting LIMIT_MODE_MAX_BYTES via ListDirTool::run.
        let large = tempfile::tempdir().unwrap();
        for i in 0..400 {
            std::fs::write(
                large
                    .path()
                    .join(format!("file_{i:03}_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.txt")),
                "x",
            )
            .unwrap();
        }
        let large_ctx = ToolContext::new(large.path().to_path_buf(), CancellationToken::new());
        let bytes_capped = ListDirTool
            .run(
                &large_ctx,
                ListDirArgs {
                    file_path: ".".into(),
                    limit: Some(5000),
                },
            )
            .await;
        assert!(bytes_capped.ok, "{}", bytes_capped.prompt_text);
        assert!(
            bytes_capped.summary.contains("(truncated)"),
            "{}",
            bytes_capped.summary
        );
        assert!(
            bytes_capped
                .prompt_text
                .contains("(limit=2000, clamped from 5000; output size limit reached)"),
            "{}",
            bytes_capped.prompt_text
        );
        assert!(
            !bytes_capped.prompt_text.contains("pass a larger limit"),
            "{}",
            bytes_capped.prompt_text
        );
        assert!(
            !bytes_capped.prompt_text.contains("Use limit="),
            "{}",
            bytes_capped.prompt_text
        );
    }

    #[test]
    fn list_dir_root_and_subdir_max_limit_and_byte_collapse_notices() {
        // 1. Root truncation hitting max limit (2000 / clamped 5000) with generous byte budget.
        let mut root_2050 = DirNode::new(0);
        for i in 0..2050 {
            root_2050.add_item(&[&format!("f_{i:04}.txt")], false);
        }
        root_2050.sort_recursive();
        let (body_clamped, _rows, trunc_clamped) =
            expand_with_entry_limit_with_budget(&mut root_2050, 5000, 1024 * 1024, 3, false);
        assert!(trunc_clamped);
        assert!(
            body_clamped.contains(
                "[Showing 2000 of 2050 entries (limit=2000, clamped from 5000; max limit reached)."
            ),
            "{body_clamped}"
        );
        assert!(!body_clamped.contains("Use limit="), "{body_clamped}");
        assert!(
            !body_clamped.contains("pass a larger limit"),
            "{body_clamped}"
        );

        let mut root_2050_exact = DirNode::new(0);
        for i in 0..2050 {
            root_2050_exact.add_item(&[&format!("f_{i:04}.txt")], false);
        }
        root_2050_exact.sort_recursive();
        let (body_exact, _rows, trunc_exact) =
            expand_with_entry_limit_with_budget(&mut root_2050_exact, 2000, 1024 * 1024, 3, false);
        assert!(trunc_exact);
        assert!(
            body_exact.contains("[Showing 2000 of 2050 entries (limit=2000; max limit reached)."),
            "{body_exact}"
        );
        assert!(!body_exact.contains("Use limit="), "{body_exact}");

        // 2. Subdirectory collapse at max limit (2000 / clamped 5000) must NOT be silent.
        let make_nested_max = || {
            let mut root = DirNode::new(0);
            root.add_item(&["small", "a.txt"], false);
            root.add_item(&["small", "b.txt"], false);
            for i in 0..2000 {
                root.add_item(&["huge", &format!("h_{i:04}.txt")], false);
            }
            root.sort_recursive();
            root
        };
        let (sub_clamped, _rows, sub_trunc_clamped) =
            expand_with_entry_limit(&mut make_nested_max(), 5000, 3, false);
        assert!(sub_trunc_clamped);
        assert!(
            sub_clamped.contains(
                "[Expanded 4 entries (limit=2000, clamped from 5000; max limit reached)."
            ),
            "{sub_clamped}"
        );
        assert!(!sub_clamped.contains("Use limit="), "{sub_clamped}");

        let (sub_exact, _rows, sub_trunc_exact) =
            expand_with_entry_limit(&mut make_nested_max(), 2000, 3, false);
        assert!(sub_trunc_exact);
        assert!(
            sub_exact.contains("[Expanded 4 entries (limit=2000; max limit reached)."),
            "{sub_exact}"
        );
        assert!(!sub_exact.contains("Use limit="), "{sub_exact}");

        // 3. Subdirectory collapse due to byte budget even when limit < 2000 must not suggest larger limit.
        let mut sub_bytes = DirNode::new(0);
        for i in 0..400 {
            sub_bytes.add_item(
                &[
                    "nested",
                    &format!("very_long_nested_file_name_{i:03}_aaaaaaaaaaaaaaaaaaaa.rs"),
                ],
                false,
            );
        }
        sub_bytes.sort_recursive();
        let (bytes_sub_out, _rows, bytes_sub_trunc) =
            expand_with_entry_limit(&mut sub_bytes, 500, 3, false);
        assert!(bytes_sub_trunc);
        assert!(
            bytes_sub_out.contains("[Expanded 1 entries (limit=500; output size limit reached)."),
            "{bytes_sub_out}"
        );
        assert!(!bytes_sub_out.contains("Use limit="), "{bytes_sub_out}");
    }

    #[tokio::test]
    async fn list_via_backend_limit_clamp_and_truncation_notices() {
        struct RemoteEntriesBackend(usize);

        #[async_trait]
        impl crate::backends::FileBackend for RemoteEntriesBackend {
            fn authority(&self) -> crate::backends::BackendAuthorityId {
                "remote".into()
            }
            async fn resolve(
                &self,
                path: &Path,
                _intent: FileIntent,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<crate::backends::PathIdentity> {
                Ok(crate::backends::PathIdentity {
                    authority: "remote".into(),
                    namespace: "remote".into(),
                    logical_path: path.to_path_buf(),
                    verified: path.to_string_lossy().into_owned(),
                })
            }
            async fn read_text(
                &self,
                _path: &crate::backends::PathIdentity,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<crate::backends::TextSnapshot> {
                Err(crate::backends::BackendError::unsupported("unused"))
            }
            async fn read_binary(
                &self,
                _path: &crate::backends::PathIdentity,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<Vec<u8>> {
                Err(crate::backends::BackendError::unsupported("unused"))
            }
            async fn list_dir(
                &self,
                path: &crate::backends::PathIdentity,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<Vec<crate::backends::DirectoryEntry>> {
                Ok((0..self.0)
                    .map(|i| crate::backends::DirectoryEntry {
                        path: path
                            .logical_path
                            .join(format!("very_long_entry_name_{i:05}.txt")),
                        kind: crate::backends::DirectoryEntryKind::File,
                    })
                    .collect())
            }
            async fn write_text(
                &self,
                _path: &crate::backends::PathIdentity,
                _text: &str,
                _precondition: crate::backends::WritePrecondition,
                _op: &crate::backends::BackendOperationContext,
            ) -> crate::backends::BackendResult<crate::backends::WriteReceipt> {
                Err(crate::backends::BackendError::unsupported("unused"))
            }
        }

        let make_ctx = |count| {
            ToolContext::new(
                std::path::PathBuf::from("/remote"),
                CancellationToken::new(),
            )
            .with_files(std::sync::Arc::new(RemoteEntriesBackend(count)))
        };

        // 1. Clamped high + truncated by byte limit.
        let byte_res = ListDirTool
            .run(
                &make_ctx(600),
                ListDirArgs {
                    file_path: ".".into(),
                    limit: Some(5000),
                },
            )
            .await;
        assert!(byte_res.ok, "{}", byte_res.prompt_text);
        assert!(
            byte_res.summary.contains("(truncated)"),
            "{}",
            byte_res.summary
        );
        assert!(
            byte_res
                .prompt_text
                .contains("(limit=2000, clamped from 5000; output size limit reached)"),
            "{}",
            byte_res.prompt_text
        );
        assert!(
            !byte_res.prompt_text.contains("pass a larger limit"),
            "{}",
            byte_res.prompt_text
        );
        assert!(
            !byte_res.prompt_text.contains("Use limit="),
            "{}",
            byte_res.prompt_text
        );

        // 2. Clamped low + truncated by entry limit.
        let low_res = ListDirTool
            .run(
                &make_ctx(20),
                ListDirArgs {
                    file_path: ".".into(),
                    limit: Some(0),
                },
            )
            .await;
        assert!(low_res.ok, "{}", low_res.prompt_text);
        assert!(
            low_res.summary.contains("(truncated)"),
            "{}",
            low_res.summary
        );
        assert!(
            low_res.prompt_text.contains(
                "[Showing 1 of 20 entries (limit=1, clamped from 0). Use limit=2 (max 2000) for more"
            ),
            "{}",
            low_res.prompt_text
        );

        // 3. Clamped high without truncation.
        let ok_res = ListDirTool
            .run(
                &make_ctx(5),
                ListDirArgs {
                    file_path: ".".into(),
                    limit: Some(5000),
                },
            )
            .await;
        assert!(ok_res.ok, "{}", ok_res.prompt_text);
        assert!(
            !ok_res.summary.contains("(truncated)"),
            "{}",
            ok_res.summary
        );
        assert!(
            ok_res
                .prompt_text
                .contains("[Note: limit=5000 was clamped to 2000 (valid range 1-2000).]"),
            "{}",
            ok_res.prompt_text
        );
    }
}
