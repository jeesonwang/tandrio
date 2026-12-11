use std::collections::HashSet;
use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

use super::super::{SessionView, TuiView};
use super::{
    filter_mention_files, rank_mention_files, relative_posix, MentionWorkerHooks,
    MAX_MENTION_CANDIDATES, MAX_MENTION_FILES,
};

pub(super) const SYNTHETIC_PATH_COUNT: usize = 100_000;
pub(super) const SENTINEL_INDEX: usize = 75_000;
pub(super) const SENTINEL_PATH: &str = "src/deep/sentinel_target_75k.rs";
pub(super) const SENTINEL_NEEDLE: &str = "sentinel75k";
pub(super) const BENCH_TOKENS: &[&str] = &[
    "@",
    "@s",
    "@sr",
    "@src",
    "@src/",
    "@src/u",
    "@src/ui",
    "@src/ui/",
    "@src/ui/c",
    "@src/ui/ca",
    "@src/ui/car",
    "@src/ui/card",
    "@m",
    "@ma",
    "@mai",
    "@main",
    "@se",
    "@sen",
    "@sent",
    "@sentinel75k",
];

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

pub(super) fn synthetic_hundred_thousand_paths() -> Vec<String> {
    const ROOTS: &[&str] = &[
        "src", "crates", "packages", "apps", "docs", "tests", "scripts", "tools",
    ];
    const SUBS: &[&str] = &[
        "ui", "core", "api", "runtime", "state", "render", "utils", "model", "net", "store",
    ];
    const STEMS: &[&str] = &[
        "main", "lib", "card", "mod", "index", "helper", "worker", "cache", "search", "view",
    ];
    const EXTS: &[&str] = &["rs", "ts", "md", "json", "toml"];

    let mut seed: u64 = 0x5EED_0000_0001_0001;
    let mut paths = Vec::with_capacity(SYNTHETIC_PATH_COUNT);
    for idx in 0..SYNTHETIC_PATH_COUNT {
        if idx == SENTINEL_INDEX {
            paths.push(SENTINEL_PATH.to_string());
            continue;
        }
        let r = (splitmix64(&mut seed) as usize) % ROOTS.len();
        let s1 = (splitmix64(&mut seed) as usize) % SUBS.len();
        let s2 = (splitmix64(&mut seed) as usize) % SUBS.len();
        let st = (splitmix64(&mut seed) as usize) % STEMS.len();
        let ex = (splitmix64(&mut seed) as usize) % EXTS.len();
        paths.push(format!(
            "{}/{}/{}/{}_{:06}.{}",
            ROOTS[r], SUBS[s1], SUBS[s2], STEMS[st], idx, EXTS[ex]
        ));
    }
    paths
}

pub(super) fn percentile_duration(samples: &[Duration], pct: f64) -> Duration {
    assert!(!samples.is_empty(), "samples must not be empty");
    let mut sorted = samples.to_vec();
    sorted.sort();
    let idx = ((sorted.len() as f64 * pct).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn char_key(ch: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
}

fn backspace_key() -> Event {
    Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
}

/// Simulates the pre-change synchronous `TuiView` input-to-redraw pipeline:
/// `handle_mention_key` runs `filtered_mentions()` before editing, then
/// `draw_frame` runs `ranked_mentions()` and `chrome` runs `filtered_mentions()`
/// synchronously on the UI thread for every keystroke + draw.
fn measure_sync_baseline_pipeline(paths: &[String]) -> (Duration, Duration, Duration) {
    let mut view = TuiView::headless_for_test(80, 24);

    let open_start = Instant::now();
    view.handle_crossterm(char_key('@'));
    black_box(rank_mention_files(paths, "@"));
    black_box(filter_mention_files(paths, "@"));
    view.draw().expect("draw initial mention popup");
    let first_result = open_start.elapsed();

    let mut current = "@".to_string();
    let mut keystroke_latencies = Vec::with_capacity(BENCH_TOKENS.len());
    keystroke_latencies.push(first_result);

    let mut last_search_duration = Duration::ZERO;
    for &target in &BENCH_TOKENS[1..] {
        while !target.starts_with(&current) && !current.is_empty() {
            let prev_token = current.clone();
            current.pop();
            let t0 = Instant::now();
            black_box(filter_mention_files(paths, &prev_token));
            view.handle_crossterm(backspace_key());
            black_box(rank_mention_files(paths, &current));
            black_box(filter_mention_files(paths, &current));
            view.draw().expect("draw after backspace");
            keystroke_latencies.push(t0.elapsed());
        }
        let suffix = &target[current.len()..];
        for ch in suffix.chars() {
            let prev_token = current.clone();
            current.push(ch);
            let t0 = Instant::now();
            black_box(filter_mention_files(paths, &prev_token));
            view.handle_crossterm(char_key(ch));
            black_box(rank_mention_files(paths, &current));
            black_box(filter_mention_files(paths, &current));
            view.draw().expect("draw after keystroke");
            let dt = t0.elapsed();
            keystroke_latencies.push(dt);
            last_search_duration = dt;
        }
    }

    let p95 = percentile_duration(&keystroke_latencies, 0.95);
    (first_result, last_search_duration, p95)
}

#[ignore = "100k synthetic baseline benchmark; run explicitly with --ignored --nocapture"]
#[test]
fn measure_hundred_thousand_paths_baseline() {
    let paths = synthetic_hundred_thousand_paths();
    assert_eq!(paths.len(), SYNTHETIC_PATH_COUNT);
    assert_eq!(paths[SENTINEL_INDEX], SENTINEL_PATH);

    // 1. Old 5,000-cap behavior: truncates at MAX_MENTION_FILES and misses index 75,000.
    let capped_paths = &paths[..MAX_MENTION_FILES];
    let capped_hits = filter_mention_files(capped_paths, &format!("@{SENTINEL_NEEDLE}"));
    let sentinel_hit_under_5k_cap = capped_hits.contains(&SENTINEL_PATH);
    assert!(
        !sentinel_hit_under_5k_cap,
        "5,000-cap baseline must miss sentinel at index {SENTINEL_INDEX}"
    );
    let (capped_first, capped_last, capped_p95) = measure_sync_baseline_pipeline(capped_paths);

    // 2. Old synchronous UI-thread ranking on all 100,000 paths (without 5,000 cap).
    let t_rank_100k = Instant::now();
    let full_hits = rank_mention_files(&paths, &format!("@{SENTINEL_NEEDLE}"));
    let sync_sentinel_rank_duration = t_rank_100k.elapsed();
    assert_eq!(
        full_hits.first().map(|h| h.path),
        Some(SENTINEL_PATH),
        "uncapped ranking must locate sentinel at index {SENTINEL_INDEX}"
    );

    let (sync_100k_first, sync_100k_last, sync_100k_p95) = measure_sync_baseline_pipeline(&paths);

    println!("=== 100,000 Synthetic Paths Baseline (Pre-Change) ===");
    println!(
        "5,000-cap baseline: first_result={:.2}ms, last_query={:.2}ms, input_to_redraw_p95={:.2}ms, sentinel_75k_hit={}",
        capped_first.as_secs_f64() * 1000.0,
        capped_last.as_secs_f64() * 1000.0,
        capped_p95.as_secs_f64() * 1000.0,
        sentinel_hit_under_5k_cap,
    );
    println!(
        "100k sync baseline: first_result={:.2}ms, search_complete(sentinel75k_rank)={:.2}ms (last_ui_step={:.2}ms), input_to_redraw_p95={:.2}ms, sentinel_75k_hit_without_cap=true",
        sync_100k_first.as_secs_f64() * 1000.0,
        sync_sentinel_rank_duration.as_secs_f64() * 1000.0,
        sync_100k_last.as_secs_f64() * 1000.0,
        sync_100k_p95.as_secs_f64() * 1000.0,
    );
}

#[ignore = "100k synthetic async benchmark; run explicitly with --ignored --nocapture"]
#[test]
fn measure_hundred_thousand_paths_async_completion() {
    let dir = tempfile::tempdir().expect("create perf tempdir");
    std::fs::create_dir_all(dir.path().join("src/ui")).expect("create src/ui");
    std::fs::create_dir_all(dir.path().join("src/deep")).expect("create src/deep");

    let paths = Arc::new(synthetic_hundred_thousand_paths());
    assert_eq!(paths.len(), SYNTHETIC_PATH_COUNT);
    assert_eq!(paths[SENTINEL_INDEX], SENTINEL_PATH);

    let hook_paths = Arc::clone(&paths);
    let hooks = MentionWorkerHooks {
        enumerate_deep: Arc::new(move |workspace_root, dir_path, sink| {
            let rel_prefix = dir_path
                .strip_prefix(workspace_root)
                .ok()
                .and_then(|p| relative_posix(Path::new(""), p));
            for path in hook_paths.iter() {
                if let Some(prefix) = &rel_prefix {
                    let matches_prefix = path
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with('/'));
                    if !matches_prefix {
                        continue;
                    }
                }
                if !sink(path.clone()) {
                    return false;
                }
            }
            true
        }),
        enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
        git_dirty: Arc::new(|_| HashSet::new()),
        now: Arc::new(Instant::now),
    };

    let mut view = TuiView::headless_for_test(80, 24);
    SessionView::set_header(&mut view, None, dir.path());
    view.install_mention_worker_hooks(hooks);

    // 1. Measure cold first-result time on `@` while UI stays non-blocking.
    let open_start = Instant::now();
    view.handle_crossterm(char_key('@'));
    view.draw().expect("draw initial async mention popup");
    let open_ui_latency = open_start.elapsed();
    view.drain_mention_updates_for_test(Duration::from_secs(5));
    view.draw().expect("draw drained initial mention popup");
    let first_result = open_start.elapsed();
    assert!(!view.mention_hits.is_empty());
    assert!(view.mention_hits.len() <= MAX_MENTION_CANDIDATES);

    // 2. Measure non-blocking UI input-to-redraw p95 across the entire token sequence,
    //    and measure `@sentinel75k` background search completion time.
    let mut current = "@".to_string();
    let mut keystroke_latencies = Vec::with_capacity(BENCH_TOKENS.len());
    keystroke_latencies.push(open_ui_latency);

    let mut sentinel_submit_at = Instant::now();
    for &target in &BENCH_TOKENS[1..] {
        while !target.starts_with(&current) && !current.is_empty() {
            current.pop();
            let t0 = Instant::now();
            view.handle_crossterm(backspace_key());
            view.draw().expect("draw after async backspace");
            keystroke_latencies.push(t0.elapsed());
        }
        let suffix = &target[current.len()..];
        for ch in suffix.chars() {
            current.push(ch);
            let t0 = Instant::now();
            if current == format!("@{SENTINEL_NEEDLE}") {
                sentinel_submit_at = t0;
            }
            view.handle_crossterm(char_key(ch));
            view.draw().expect("draw after async keystroke");
            keystroke_latencies.push(t0.elapsed());
        }
    }

    view.drain_mention_updates_for_test(Duration::from_secs(5));
    view.draw().expect("draw final sentinel75k hits");
    let search_complete = sentinel_submit_at.elapsed();

    assert!(!view.mention_searching);
    assert!(view.mention_hits.len() <= MAX_MENTION_CANDIDATES);
    assert_eq!(
        view.mention_hits.first().map(|h| h.path.as_str()),
        Some(SENTINEL_PATH),
        "async search must locate sentinel at index {SENTINEL_INDEX}: {:?}",
        view.mention_hits
    );

    let p95 = percentile_duration(&keystroke_latencies, 0.95);

    println!("=== 100,000 Synthetic Paths Async Completion (Post-Change) ===");
    println!(
        "100k async completion: first_result={:.2}ms (open_ui={:.2}ms), search_complete(sentinel75k)={:.2}ms, input_to_redraw_p95={:.2}ms, sentinel_75k_hit=true, displayed={}",
        first_result.as_secs_f64() * 1000.0,
        open_ui_latency.as_secs_f64() * 1000.0,
        search_complete.as_secs_f64() * 1000.0,
        p95.as_secs_f64() * 1000.0,
        view.mention_hits.len(),
    );
}
