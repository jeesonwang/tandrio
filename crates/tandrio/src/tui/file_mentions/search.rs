use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::fs;
use std::path::Path;

use super::{fuzzy_match, fuzzy_match_score};

/// Signals used to break ties among equal-scoring file mention matches.
#[allow(dead_code)] // Consumed by Task 2/3 background ranking.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MentionRankSignals<'a> {
    pub dirty_files: &'a HashSet<String>,
    pub recent_files: &'a HashSet<String>,
}

/// Ranked file mention candidate owning its path and character highlight indices.
#[allow(dead_code)] // Consumed by Task 2/3 background ranking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnedMentionHit {
    pub path: String,
    pub score: i32,
    pub indices: Vec<usize>,
    pub order: usize,
}

struct RankedCandidate {
    path: String,
    score: i32,
    tier: u8,
    order: usize,
}

impl RankedCandidate {
    fn cmp_best_first(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| self.tier.cmp(&other.tier))
            .then_with(|| other.order.cmp(&self.order))
    }
}

struct WorstFirst(RankedCandidate);

impl PartialEq for WorstFirst {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for WorstFirst {}

impl PartialOrd for WorstFirst {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WorstFirst {
    fn cmp(&self, other: &Self) -> Ordering {
        // Invert best-first ordering so BinaryHeap::peek() holds the worst
        // candidate currently in the bounded top-k set.
        other.0.cmp_best_first(&self.0)
    }
}

fn signal_tier(path: &str, signals: &MentionRankSignals<'_>) -> u8 {
    if signals.dirty_files.contains(path) {
        2
    } else if signals.recent_files.contains(path) {
        1
    } else {
        0
    }
}

/// Ranks matching file mentions with a bounded heap, breaking equal-score ties
/// by dirty > recent > other, and optionally retaining a selected path within `limit`.
#[allow(dead_code)] // Consumed by Task 2 background worker.
pub(crate) fn rank_bounded_mentions(
    paths: impl IntoIterator<Item = String>,
    needle: &str,
    signals: &MentionRankSignals<'_>,
    limit: usize,
    retained_path: Option<&str>,
) -> Vec<OwnedMentionHit> {
    if limit == 0 {
        return Vec::new();
    }

    let mut heap: BinaryHeap<WorstFirst> = BinaryHeap::with_capacity(limit);
    let mut retained_candidate: Option<RankedCandidate> = None;

    for (order, path) in paths.into_iter().enumerate() {
        let Some(score) = (if needle.is_empty() {
            Some(0)
        } else {
            fuzzy_match_score(&path, needle)
        }) else {
            continue;
        };

        let tier = signal_tier(&path, signals);
        if retained_path == Some(path.as_str()) && retained_candidate.is_none() {
            retained_candidate = Some(RankedCandidate {
                path: path.clone(),
                score,
                tier,
                order,
            });
        }

        let candidate = RankedCandidate {
            path,
            score,
            tier,
            order,
        };
        if heap.len() < limit {
            heap.push(WorstFirst(candidate));
        } else if let Some(worst) = heap.peek() {
            if candidate.cmp_best_first(&worst.0) == Ordering::Greater {
                heap.pop();
                heap.push(WorstFirst(candidate));
            }
        }
    }

    let mut selected: Vec<RankedCandidate> = heap.into_vec().into_iter().map(|w| w.0).collect();
    selected.sort_by(|a, b| b.cmp_best_first(a));

    if let Some(retained) = retained_candidate {
        if !selected.iter().any(|c| c.path == retained.path) {
            if selected.len() >= limit {
                selected.pop();
            }
            selected.push(retained);
            selected.sort_by(|a, b| b.cmp_best_first(a));
        }
    }

    selected
        .into_iter()
        .map(|cand| {
            let indices = if needle.is_empty() {
                Vec::new()
            } else {
                fuzzy_match(&cand.path, needle)
                    .map(|(_, indices)| indices)
                    .unwrap_or_default()
            };
            OwnedMentionHit {
                path: cand.path,
                score: cand.score,
                indices,
                order: cand.order,
            }
        })
        .collect()
}

/// Non-recursively lists direct children of `dir_path` inside `workspace_root`,
/// preserving valid dotfiles and directory names while filtering control characters,
/// non-UTF-8 names, and symlinks escaping the workspace root.
#[allow(dead_code)] // Consumed by Task 2 shallow fallback.
pub(crate) fn list_shallow_dir_entries(
    workspace_root: &Path,
    dir_prefix: &str,
    dir_path: &Path,
) -> Option<Vec<String>> {
    let canon_root = workspace_root.canonicalize().ok()?;
    let canon_dir = dir_path.canonicalize().ok()?;
    if !canon_dir.is_dir() || !canon_dir.starts_with(&canon_root) {
        return None;
    }

    let read_dir = fs::read_dir(&canon_dir).ok()?;
    let prefix = dir_prefix.trim_matches('/');
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            continue;
        };
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.chars().any(char::is_control)
        {
            continue;
        }
        if entry.file_type().is_ok_and(|ft| ft.is_symlink()) {
            let Ok(target) = entry.path().canonicalize() else {
                continue;
            };
            if !target.starts_with(&canon_root) {
                continue;
            }
        }
        if prefix.is_empty() {
            entries.push(name.to_string());
        } else {
            entries.push(format!("{prefix}/{name}"));
        }
    }
    entries.sort();
    Some(entries)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;

    use super::*;
    use crate::tui::file_mentions::perf_tests::{
        synthetic_hundred_thousand_paths, SENTINEL_NEEDLE, SENTINEL_PATH,
    };
    use crate::tui::file_mentions::MAX_MENTION_CANDIDATES;

    #[test]
    fn ranking_prefers_dirty_then_recent_only_on_equal_match_score() {
        // 1 & 2. Equal fuzzy score: dirty (2) > recent (1) > plain (0); both dirty+recent -> dirty.
        let paths = vec![
            "a0.rs".to_string(), // plain, order 0
            "a1.rs".to_string(), // recent only, order 1
            "a2.rs".to_string(), // dirty only, order 2
            "a3.rs".to_string(), // both dirty and recent, order 3
            "zzz_xyz.rs".to_string(),
        ];
        let dirty: HashSet<String> = ["a2.rs", "a3.rs", "zzz_xyz.rs"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let recent: HashSet<String> = ["a1.rs", "a3.rs", "zzz_xyz.rs"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let signals = MentionRankSignals {
            dirty_files: &dirty,
            recent_files: &recent,
        };
        let hits = rank_bounded_mentions(paths, "a", &signals, MAX_MENTION_CANDIDATES, None);
        let hit_paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        // 3. Non-matching dirty/recent file is NEVER included.
        assert_eq!(hit_paths, vec!["a2.rs", "a3.rs", "a1.rs", "a0.rs"]);

        // 4. Weaker fuzzy match with dirty signal NEVER outranks stronger fuzzy match without signal.
        let paths = vec![
            "x/m_a_i_n_extra.rs".to_string(), // dirty, weak match
            "main.rs".to_string(),            // plain, strong consecutive basename match
        ];
        let dirty: HashSet<String> = ["x/m_a_i_n_extra.rs".to_string()].into_iter().collect();
        let recent = HashSet::new();
        let signals = MentionRankSignals {
            dirty_files: &dirty,
            recent_files: &recent,
        };
        let hits = rank_bounded_mentions(paths, "main", &signals, MAX_MENTION_CANDIDATES, None);
        assert_eq!(hits[0].path, "main.rs");
        assert_eq!(hits[1].path, "x/m_a_i_n_extra.rs");

        // 5. Output capped at 25 and sentinel at index 75,000 in 100k dataset is found.
        let big_paths = synthetic_hundred_thousand_paths();
        let empty = HashSet::new();
        let empty_signals = MentionRankSignals {
            dirty_files: &empty,
            recent_files: &empty,
        };
        let broad_hits = rank_bounded_mentions(
            big_paths.clone(),
            "src",
            &empty_signals,
            MAX_MENTION_CANDIDATES,
            None,
        );
        assert_eq!(broad_hits.len(), MAX_MENTION_CANDIDATES);

        let sentinel_hits = rank_bounded_mentions(
            big_paths,
            SENTINEL_NEEDLE,
            &empty_signals,
            MAX_MENTION_CANDIDATES,
            None,
        );
        assert_eq!(
            sentinel_hits.first().map(|h| h.path.as_str()),
            Some(SENTINEL_PATH)
        );

        // 6. When retained_path matches but ranks 30th, output has 25 items: top 24 + retained_path.
        let equal_paths: Vec<String> = (0..35).map(|i| format!("item_{i:02}.rs")).collect();
        let retained = "item_29.rs";
        let hits = rank_bounded_mentions(
            equal_paths,
            "item",
            &empty_signals,
            MAX_MENTION_CANDIDATES,
            Some(retained),
        );
        assert_eq!(hits.len(), MAX_MENTION_CANDIDATES);
        assert!(hits.iter().any(|h| h.path == retained));
        assert_eq!(hits[24].path, retained);
        assert_eq!(hits[23].path, "item_23.rs");
        assert!(!hits.iter().any(|h| h.path == "item_24.rs"));

        // Edge cases: limit == 0, limit == 1 with retained_path, empty needle.
        assert!(rank_bounded_mentions(
            vec!["a.rs".to_string()],
            "a",
            &empty_signals,
            0,
            Some("a.rs")
        )
        .is_empty());

        let one = rank_bounded_mentions(
            vec!["b0.rs".into(), "b1.rs".into(), "b2.rs".into()],
            "b",
            &empty_signals,
            1,
            Some("b2.rs"),
        );
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].path, "b2.rs");

        let empty_needle = rank_bounded_mentions(
            vec!["z.rs".into(), "a.rs".into()],
            "",
            &MentionRankSignals {
                dirty_files: &["a.rs".to_string()].into_iter().collect(),
                recent_files: &empty,
            },
            MAX_MENTION_CANDIDATES,
            None,
        );
        assert_eq!(empty_needle[0].path, "a.rs");
        assert_eq!(empty_needle[0].score, 0);
        assert!(empty_needle[0].indices.is_empty());
    }

    #[test]
    fn shallow_dir_entries_handle_prefix_dotfiles_dirs_and_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/sub_dir")).unwrap();
        fs::write(root.join("src/.env.example"), "KEY=1\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        fs::write(root.join("src/sub_dir/nested.rs"), "nested\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::write(root.join("src/bad\nname"), "x").unwrap();
            fs::write(root.join("src/tab\tname"), "x").unwrap();
            let outside = tempfile::NamedTempFile::new().unwrap();
            symlink(outside.path(), root.join("src/escape_link")).unwrap();
            let outside_dir = tempfile::tempdir().unwrap();
            symlink(outside_dir.path(), root.join("outside_dir_link")).unwrap();
            assert_eq!(
                list_shallow_dir_entries(root, "outside_dir_link", &root.join("outside_dir_link")),
                None
            );
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let invalid = root.join("src").join(OsStr::from_bytes(b"bad\xff.rs"));
            fs::write(&invalid, "x").unwrap();
        }

        let entries = list_shallow_dir_entries(root, "src", &root.join("src"))
            .expect("existing prefix directory must yield Some");
        assert!(entries.contains(&"src/.env.example".to_string()));
        assert!(entries.contains(&"src/sub_dir".to_string()));
        assert!(entries.contains(&"src/lib.rs".to_string()));
        assert!(!entries.iter().any(|e| e.contains("nested.rs")));
        assert!(!entries.iter().any(|e| e.contains('\n') || e.contains('\t')));
        assert!(!entries.iter().any(|e| e.contains("escape_link")));
        assert!(!entries.iter().any(|e| e.contains('\u{fffd}')));

        // Non-existent dir_path and regular file return None (never fall back to workspace_root).
        assert_eq!(
            list_shallow_dir_entries(root, "missing", &root.join("missing")),
            None
        );
        assert_eq!(
            list_shallow_dir_entries(root, "src/lib.rs", &root.join("src/lib.rs")),
            None
        );

        // Workspace root with empty prefix works too.
        let root_entries =
            list_shallow_dir_entries(root, "", root).expect("workspace root must yield Some");
        assert!(root_entries.contains(&"src".to_string()));
    }
}
