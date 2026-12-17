use std::collections::BTreeSet;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Debug, Default)]
pub struct ModalListState {
    pub query: String,
    /// The settings submenu owns its cursor so the parent keeps its selection.
    pub(crate) setting_picker: Option<Box<super::overlays::settings::SettingPicker>>,
    /// A refreshed catalog outlives the picker, including its first visible frame.
    pub(crate) settings_catalog_paint: super::overlays::settings::CatalogPaint,
    /// The parent and each picker have independent mouse targets, even at identical coordinates.
    pub(crate) settings_parent_presented_at: Option<std::time::Instant>,
    pub collapsed: BTreeSet<String>,
    pub selected: usize,
    pub scroll: usize,
    pub detail_scroll: usize,
    pub fresh: bool,
    pub search_active: bool,
    /// Leaf ids with an inline detail open. Settings uses this; other modals leave it empty.
    pub expanded: BTreeSet<String>,
}

impl ModalListState {
    pub fn new() -> Self {
        Self {
            fresh: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModalLeaf<'a> {
    pub id: &'a str,
    pub search_text: &'a str,
}

#[derive(Clone, Debug)]
pub struct ModalGroup<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub items: Vec<ModalLeaf<'a>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisibleRow {
    Header {
        group_id: String,
        collapsed: bool,
        count: usize,
    },
    Leaf {
        group_id: String,
        item_id: String,
    },
}

impl VisibleRow {
    pub fn identity(&self) -> String {
        match self {
            Self::Header { group_id, .. } => format!("h:{group_id}"),
            Self::Leaf { item_id, .. } => format!("i:{item_id}"),
        }
    }

    pub fn is_header(&self) -> bool {
        matches!(self, Self::Header { .. })
    }

    pub fn group_id(&self) -> &str {
        match self {
            Self::Header { group_id, .. } | Self::Leaf { group_id, .. } => group_id,
        }
    }
}

pub fn query_hits(query: &str, text: &str) -> bool {
    query.is_empty() || text.to_lowercase().contains(&query.to_lowercase())
}

pub fn visible_rows(groups: &[ModalGroup<'_>], state: &ModalListState) -> Vec<VisibleRow> {
    visible_rows_ex(groups, state, true)
}

pub fn visible_rows_ex(
    groups: &[ModalGroup<'_>],
    state: &ModalListState,
    headers: bool,
) -> Vec<VisibleRow> {
    let searching = !state.query.is_empty();
    let mut out = Vec::new();
    for group in groups {
        let group_hit = query_hits(&state.query, group.label);
        let leaves: Vec<&ModalLeaf<'_>> = group
            .items
            .iter()
            .filter(|leaf| group_hit || query_hits(&state.query, leaf.search_text))
            .collect();
        if leaves.is_empty() {
            continue;
        }
        let collapsed = !searching && state.collapsed.contains(group.id);
        if headers {
            out.push(VisibleRow::Header {
                group_id: group.id.to_string(),
                collapsed,
                count: leaves.len(),
            });
            if collapsed {
                continue;
            }
        }
        for leaf in leaves {
            out.push(VisibleRow::Leaf {
                group_id: group.id.to_string(),
                item_id: leaf.id.to_string(),
            });
        }
    }
    out
}

pub fn first_leaf_index(rows: &[VisibleRow]) -> usize {
    rows.iter()
        .position(|row| matches!(row, VisibleRow::Leaf { .. }))
        .unwrap_or(0)
}

pub fn sync_selection(state: &mut ModalListState, rows: &[VisibleRow]) {
    if rows.is_empty() {
        state.selected = 0;
        state.fresh = false;
        return;
    }
    if state.fresh {
        state.selected = first_leaf_index(rows);
        state.fresh = false;
        return;
    }
    state.selected = state.selected.min(rows.len() - 1);
}

pub fn retain_selection(state: &mut ModalListState, old: &[VisibleRow], new: &[VisibleRow]) {
    state.fresh = false;
    if new.is_empty() {
        state.selected = 0;
        state.scroll = 0;
        return;
    }
    if let Some(old_row) = old.get(state.selected) {
        let id = old_row.identity();
        if let Some(index) = new.iter().position(|row| row.identity() == id) {
            state.selected = index;
            return;
        }
        let gid = old_row.group_id();
        if let Some(index) = new
            .iter()
            .position(|row| matches!(row, VisibleRow::Header { group_id, .. } if group_id == gid))
        {
            state.selected = index;
            return;
        }
    }
    state.selected = first_leaf_index(new).min(new.len() - 1);
}

pub fn height_offset(heights: &[usize], from: usize, index: usize) -> usize {
    let end = index.min(heights.len());
    if end <= from {
        return 0;
    }
    heights[from..end].iter().sum()
}

/// Keep `selected` on screen when rows have uneven heights.
pub fn ensure_heights_visible(state: &mut ModalListState, heights: &[usize], view_rows: usize) {
    let n = heights.len();
    if view_rows == 0 || n == 0 {
        state.scroll = 0;
        return;
    }
    let total: usize = heights.iter().sum();
    if total <= view_rows {
        state.scroll = 0;
        return;
    }
    let selected = state.selected.min(n - 1);
    if selected < state.scroll {
        state.scroll = selected;
    }
    let needed = heights[selected].min(view_rows);
    while state.scroll < selected {
        let offset = height_offset(heights, state.scroll, selected);
        if offset.saturating_add(needed) <= view_rows {
            break;
        }
        state.scroll = state.scroll.saturating_add(1);
    }
    // Fill a short tail only while the selected row stays inside the viewport.
    while state.scroll > 0 && height_offset(heights, state.scroll, n) < view_rows {
        let next = state.scroll - 1;
        let offset = height_offset(heights, next, selected);
        if offset.saturating_add(needed) > view_rows {
            break;
        }
        state.scroll = next;
    }
}

/// How many expanded-body lines to skip. A one-row viewport also scrolls the title away.
pub fn detail_body_skip(is_selected: bool, view_rows: usize, detail_scroll: usize) -> usize {
    if !is_selected {
        0
    } else if view_rows <= 1 {
        detail_scroll.saturating_sub(1)
    } else {
        detail_scroll
    }
}

pub fn detail_hides_title(is_selected: bool, view_rows: usize, detail_scroll: usize) -> bool {
    is_selected && view_rows <= 1 && detail_scroll > 0
}

/// Pan within an expanded row. Returns whether the body is taller than the viewport.
pub fn scroll_expanded_detail(
    detail_scroll: &mut usize,
    extra_lines: usize,
    view_rows: usize,
    delta: i32,
) -> bool {
    let max = extra_lines.saturating_sub(view_rows.saturating_sub(1));
    let step = view_rows.saturating_sub(1).max(1) as i32;
    let delta = delta.clamp(-step, step);
    let old = (*detail_scroll).min(max);
    let next = (old as i64 + i64::from(delta)).clamp(0, max as i64) as usize;
    *detail_scroll = next;
    max > 0
}

pub fn ensure_visible(state: &mut ModalListState, n_rows: usize, view_rows: usize) {
    if view_rows == 0 || n_rows == 0 {
        state.scroll = 0;
        return;
    }
    if state.selected < state.scroll {
        state.scroll = state.selected;
    } else if state.selected >= state.scroll.saturating_add(view_rows) {
        state.scroll = state.selected.saturating_add(1).saturating_sub(view_rows);
    }
    let max_scroll = n_rows.saturating_sub(view_rows);
    state.scroll = state.scroll.min(max_scroll);
}

pub fn move_selection(state: &mut ModalListState, rows: &[VisibleRow], delta: i32) {
    if rows.is_empty() {
        state.selected = 0;
        return;
    }
    let last = rows.len().saturating_sub(1) as i32;
    state.selected = (state.selected as i32).saturating_add(delta).clamp(0, last) as usize;
}

/// Edge nav between the search bar and the list.
///
/// - Up from the first row (or an empty list) focuses search.
/// - Down from search lands on the first leaf (or row 0).
/// - Up while search is focused is a no-op.
///
/// Returns `true` when the list selection moved and the caller should
/// `ensure_visible` / pin. Returns `false` when only search focus changed.
pub fn step_search_or_list(state: &mut ModalListState, rows: &[VisibleRow], delta: i32) -> bool {
    if delta == 0 {
        return false;
    }
    if state.search_active {
        if delta < 0 || rows.is_empty() {
            return false;
        }
        state.search_active = false;
        state.selected = first_leaf_index(rows).min(rows.len() - 1);
        return true;
    }
    if rows.is_empty() || (delta < 0 && state.selected == 0) {
        state.search_active = true;
        return false;
    }
    move_selection(state, rows, delta);
    true
}

pub fn selected_row<'a>(rows: &'a [VisibleRow], state: &ModalListState) -> Option<&'a VisibleRow> {
    rows.get(state.selected)
}

pub fn push_query_char(state: &mut ModalListState, ch: char) {
    if ch.is_control() {
        return;
    }
    if !state.search_active {
        state.search_active = true;
        if ch == '/' {
            return;
        }
    }
    state.query.push(ch);
}

/// Paste always focuses search. A leading `/` on an empty query is the
/// activation key, not a literal (same as typing `/`).
pub fn push_query_paste(state: &mut ModalListState, chars: impl IntoIterator<Item = char>) {
    let mut chars = chars.into_iter().filter(|ch| !ch.is_control()).peekable();
    if !state.search_active {
        state.search_active = true;
        if chars.peek() == Some(&'/') && state.query.is_empty() {
            chars.next();
        }
    }
    for ch in chars {
        push_query_char(state, ch);
    }
}

/// Unfocus the search bar and clear any query.
///
/// Returns `None` when search was already idle (caller should close the modal).
/// `Some(true)` if the query was cleared (visible rows may change).
/// `Some(false)` if only the caret was dismissed.
pub fn dismiss_search(state: &mut ModalListState) -> Option<bool> {
    if !state.search_active && state.query.is_empty() {
        return None;
    }
    let query_changed = !state.query.is_empty();
    state.search_active = false;
    if query_changed {
        state.query.clear();
    }
    Some(query_changed)
}

pub fn backspace_query(state: &mut ModalListState) {
    if let Some((byte, _)) = state.query.grapheme_indices(true).next_back() {
        state.query.truncate(byte);
    }
}

pub fn toggle_fold(state: &mut ModalListState, group_id: &str) {
    let collapse = !state.collapsed.contains(group_id);
    set_fold(state, group_id, collapse);
}

pub fn set_fold(state: &mut ModalListState, group_id: &str, collapsed: bool) {
    // A filter forces matching groups open. Keep the unfiltered folds intact.
    if !state.query.is_empty() {
        return;
    }
    if collapsed {
        state.collapsed.insert(group_id.to_string());
    } else {
        state.collapsed.remove(group_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_groups() -> Vec<ModalGroup<'static>> {
        vec![
            ModalGroup {
                id: "project",
                label: "Project",
                items: vec![
                    ModalLeaf {
                        id: "review",
                        search_text: "review the diff",
                    },
                    ModalLeaf {
                        id: "lint",
                        search_text: "lint sources",
                    },
                ],
            },
            ModalGroup {
                id: "user",
                label: "User",
                items: vec![ModalLeaf {
                    id: "presentations",
                    search_text: "presentations slides",
                }],
            },
        ]
    }

    #[test]
    fn fresh_selection_skips_header() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        let rows = visible_rows(&groups, &state);
        assert!(matches!(
            rows.first(),
            Some(VisibleRow::Header { group_id, .. }) if group_id == "project"
        ));
        sync_selection(&mut state, &rows);
        assert!(matches!(
            selected_row(&rows, &state),
            Some(VisibleRow::Leaf { item_id, .. }) if item_id == "review"
        ));
    }

    #[test]
    fn up_from_first_row_focuses_search_and_down_returns_to_first_leaf() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        let rows = visible_rows(&groups, &state);
        sync_selection(&mut state, &rows);
        assert!(state.selected > 0, "first leaf is below the group header");
        assert!(step_search_or_list(&mut state, &rows, -1));
        assert_eq!(state.selected, 0);
        assert!(!state.search_active);
        assert!(!step_search_or_list(&mut state, &rows, -1));
        assert!(state.search_active);
        assert!(!step_search_or_list(&mut state, &rows, -1));
        assert!(state.search_active, "up in search stays in search");
        assert!(step_search_or_list(&mut state, &rows, 1));
        assert!(!state.search_active);
        assert_eq!(state.selected, first_leaf_index(&rows));
    }

    #[test]
    fn query_filters_and_group_label_reveals_all() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        state.fresh = false;
        push_query_char(&mut state, '/');
        push_query_char(&mut state, 'r');
        push_query_char(&mut state, 'e');
        let rows = visible_rows(&groups, &state);
        let ids: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Leaf { item_id, .. } => Some(item_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["review", "presentations"]);

        state.query = "project".into();
        let rows = visible_rows(&groups, &state);
        let ids: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Leaf { item_id, .. } => Some(item_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["review", "lint"]);
    }

    #[test]
    fn collapse_hides_leaves_until_searching() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        set_fold(&mut state, "project", true);
        let rows = visible_rows(&groups, &state);
        assert!(matches!(
            &rows[0],
            VisibleRow::Header {
                collapsed: true,
                count: 2,
                ..
            }
        ));
        assert!(!rows.iter().any(|row| matches!(
            row,
            VisibleRow::Leaf { item_id, .. } if item_id == "review"
        )));
        state.query = "review".into();
        let rows = visible_rows(&groups, &state);
        assert!(rows.iter().any(|row| matches!(
            row,
            VisibleRow::Leaf { item_id, .. } if item_id == "review"
        )));
        assert!(matches!(
            &rows[0],
            VisibleRow::Header {
                collapsed: false,
                ..
            }
        ));
        assert!(state.collapsed.contains("project"));
    }

    #[test]
    fn retain_selection_by_identity_and_backspace_unicode() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        let old = visible_rows(&groups, &state);
        sync_selection(&mut state, &old);
        move_selection(&mut state, &old, 1);
        assert!(matches!(
            selected_row(&old, &state),
            Some(VisibleRow::Leaf { item_id, .. }) if item_id == "lint"
        ));
        let new = visible_rows(&groups, &state);
        retain_selection(&mut state, &old, &new);
        assert!(matches!(
            selected_row(&new, &state),
            Some(VisibleRow::Leaf { item_id, .. }) if item_id == "lint"
        ));
        state.query = "a中b".into();
        backspace_query(&mut state);
        assert_eq!(state.query, "a中");
        backspace_query(&mut state);
        assert_eq!(state.query, "a");
    }

    #[test]
    fn clear_query_after_search_selects_collapsed_group_header() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        set_fold(&mut state, "project", true);
        state.query = "review".into();
        let old = visible_rows(&groups, &state);
        state.selected = old
            .iter()
            .position(|row| matches!(row, VisibleRow::Leaf { item_id, .. } if item_id == "review"))
            .unwrap();
        state.fresh = false;
        assert_eq!(dismiss_search(&mut state), Some(true));
        let new = visible_rows(&groups, &state);
        retain_selection(&mut state, &old, &new);
        assert!(matches!(
            selected_row(&new, &state),
            Some(VisibleRow::Header { group_id, collapsed: true, .. }) if group_id == "project"
        ));
    }

    #[test]
    fn empty_query_slash_is_activation_not_literal() {
        let groups = sample_groups();
        let mut state = ModalListState::new();
        push_query_char(&mut state, '/');
        assert!(
            state.query.is_empty(),
            "placeholder `/` must not become the query"
        );
        assert!(state.search_active, "slash must focus the search bar");
        assert_eq!(dismiss_search(&mut state), Some(false));
        assert!(!state.search_active);
        push_query_char(&mut state, '/');
        for ch in "review".chars() {
            push_query_char(&mut state, ch);
        }
        assert_eq!(state.query, "review");
        let rows = visible_rows(&groups, &state);
        let ids: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Leaf { item_id, .. } => Some(item_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["review"]);
    }

    #[test]
    fn slash_inserts_once_query_is_non_empty() {
        let mut state = ModalListState::new();
        push_query_char(&mut state, '/');
        push_query_char(&mut state, 'a');
        push_query_char(&mut state, '/');
        push_query_char(&mut state, 'b');
        assert_eq!(state.query, "a/b");
    }

    #[test]
    fn direct_typing_starts_search_and_leading_slash_is_optional() {
        let mut state = ModalListState::new();
        push_query_char(&mut state, 'c');
        push_query_char(&mut state, ' ');
        assert!(state.search_active);
        assert_eq!(state.query, "c ");
        push_query_char(&mut state, '/');
        assert_eq!(state.query, "c /");

        let mut slashed = ModalListState::new();
        push_query_char(&mut slashed, '/');
        assert!(slashed.search_active);
        assert!(slashed.query.is_empty());
        push_query_char(&mut slashed, 'c');
        assert_eq!(slashed.query, "c");

        slashed.search_active = false;
        push_query_char(&mut slashed, '/');
        assert!(slashed.search_active);
        assert_eq!(
            slashed.query, "c",
            "re-focusing search via `/` must not append a literal slash"
        );

        let mut pasted = ModalListState::new();
        push_query_paste(&mut pasted, "/foo".chars());
        assert!(pasted.search_active);
        assert_eq!(pasted.query, "foo");
    }

    #[test]
    fn visible_rows_ex_can_omit_headers() {
        let groups = [ModalGroup {
            id: "sessions",
            label: "Today",
            items: vec![ModalLeaf {
                id: "/tmp/a.jsonl",
                search_text: "alpha",
            }],
        }];
        let state = ModalListState::new();
        let rows = visible_rows_ex(&groups, &state, false);
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0], VisibleRow::Leaf { .. }));
    }

    #[test]
    fn query_hits_is_case_insensitive_substring_not_fuzzy() {
        assert!(query_hits("CODE", "code-review the diff"));
        assert!(query_hits("review", "code-review the diff"));
        assert!(
            !query_hits("/code", "code-review the diff"),
            "a leading slash is a literal, not a search activator inside the haystack"
        );
        assert!(
            !query_hits("cd", "code-review"),
            "gaps are not fuzzy-matched"
        );
    }

    #[test]
    fn ensure_heights_visible_does_not_backfill_the_selection_offscreen() {
        let heights = [1, 4, 4, 1];
        let mut state = ModalListState {
            selected: 3,
            fresh: false,
            ..ModalListState::default()
        };
        ensure_heights_visible(&mut state, &heights, 6);
        let offset = height_offset(&heights, state.scroll, 3);
        assert!(
            offset + heights[3] <= 6,
            "selected row must stay in the viewport, scroll {} offset {offset}",
            state.scroll
        );
    }

    #[test]
    fn ensure_visible_keeps_selected_in_window() {
        let mut state = ModalListState::new();
        state.fresh = false;
        state.selected = 12;
        ensure_visible(&mut state, 20, 5);
        assert_eq!(state.scroll, 8);
        state.selected = 2;
        ensure_visible(&mut state, 20, 5);
        assert_eq!(state.scroll, 2);
    }

    #[test]
    fn down_in_search_with_empty_results_keeps_search_active() {
        let mut state = ModalListState::new();
        state.search_active = true;
        state.query = "no-match".into();
        assert!(!step_search_or_list(&mut state, &[], 1));
        assert!(state.search_active);
    }
}
