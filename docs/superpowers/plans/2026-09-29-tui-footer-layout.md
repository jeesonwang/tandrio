# Footer Layout Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Remove the one-row header and the blank row under it, and show session status plus action hints as two footer rows under the composer.

**Architecture:** `allocate_stacked_screen_inner` keeps today's shrink order, then folds a surviving header row into a second footer row and gives the old header/transcript gap back to the transcript. `compose_status_line` paints model, effort, tokens, cwd, and branch from left to right with the spec's drop order. The action hint stays on its own left-aligned row and no longer shares width with the model. Branch name and status glyphs come from a background git probe that paint only polls.

**Tech Stack:** Rust, ratatui `Line` / `Span`, existing `fmt_tokens`, `token_usage_style`, `footer_model_segment`, `shorten_cwd`, `truncate_middle`, `truncate_ellipsis`. No new crates.

**Spec:** [2026-09-29-tui-footer-layout-design.md](../specs/2026-09-29-tui-footer-layout-design.md). Read it before coding. §§3–6 are the behavior source of truth. The queue-card title `≡ Queue {n}` is already on `main` (`8eb10ce`). Do not put `queued` back into that title.

## Global Constraints

- Status row, left to right, only for segments that exist: model, effort, tokens `used / window`, cwd, branch. Join with ` · `. No leading, trailing, or doubled separator. No `queued N` on this row. The right side of the row stays empty.
- Model text stays `footer_model_segment`: bare id, or `(provider) id` only when `provider_count > 1` and that form fits. `/status`, the settings startup model, and the `model {token}` system line stay on `model_status_label` / `model_footer_label`. Do not change them.
- Effort is omitted when empty. Drop the whole effort segment. Do not cut `high` in half.
- Tokens use `fmt_tokens` and `token_usage_style`. No `used` means no token segment, even if the window is known. Window `0` still shows the numbers and does not take a warning color. Integer K format stays.
- Cwd is the existing `shorten_cwd` string. Do not change the `~` rule. Further narrowing uses `truncate_middle`.
- Branch segment is `⎇ {name}{glyphs}` (`⎇` is U+2387, one space, then the name, then glyphs with no spaces). Whole segment is `ACCENT_PRIMARY` `#C4B5FD`. Clean is `⎇ main`. Detached name is `HEAD`. Not a repo, or no successful probe yet: omit the segment. Do not leave a lone `⎇`.
- Glyph order, no counts: `|` in progress (merge, rebase, cherry-pick, revert), `!` unmerged, `*` unstaged tracked, `+` staged, `?` untracked, `$` stash, `⇣` behind only, `⇡` ahead only, `⇕` diverged. `⇕` replaces `⇣` and `⇡`. Conflicted files do not also set `*` or `+`. Ignored files add nothing. No upstream adds no arrow.
- Drop order, display columns: (1) whole branch segment, (2) whole effort segment, (3) provider prefix, leaving the bare id, (4) middle-truncate cwd until the bare id's natural width and the whole token segment fit, including omitting cwd, (5) end-ellipsis the bare id, floor `min(4, id width)`, (6) middle-truncate tokens. A row must not exceed its width. The §2 narrow picture is an illustration of those truncation kinds. Do not assert that exact string. A line that still shows cwd still has the natural model id. A line that end-ellipsizes the model has already omitted cwd.
- Colors: model is `ACCENT_PRIMARY`. Effort and cwd are `FG`. Status-row and action-row ` · ` separators are `DIM`. Branch segment is `ACCENT_PRIMARY`. Tokens are `FG`, `WRITING` at the auto-compact threshold, `ACCENT_ERROR` at 95% or reserve overflow. Action-row keys are `FG`. Action-row descriptions are `MUTED`.
- Action row is left-aligned on its own row and is the last terminal row. Full hint, compact hint, then truncate the compact hint's first ` · ` piece. That choice uses only the action row's width. A long model must not shorten the hint. Hints are `ActionHints` in `chrome.rs`, joined by ` · `. `paint_action_hint` paints the key `FG`, the description `MUTED`, and the separator `DIM`. Generating follow-up is `↵ Queue · Ctrl+O Steer` (or `↵ Steer · Ctrl+O Steer` when steer is on). A foldable scrollback compact hint uses `Enter expand` when Enter will expand and `Enter fold` when Enter will fold.
- Help, settings, MCP, skills, and resume keep an empty action row, and that row still occupies its line. The status row still occupies its own line when the model is empty.
- Height: when today's layout would draw the header, footer height becomes 2 and the transcript gains the old gap row. When today's layout would already have dropped the header and kept the footer, footer height stays 1 and only the action row is painted. When both would be dropped, footer height stays 0. `PermissionTiny` and `SlashTiny` early returns stay header 0 and footer 0. Do not change the shrink order of toast, cue, card, todo, queue, input, or turn-status.
- The queue card and the jump pill may both show. `can_show_follow_cue` rejects only `card_slot_occupied`. Do not reserve or paint the pill for a permission card, slash menu, mention popup, or other modal. If shrink sets cue height to 0, paint no pill. Never paint `↓ Latest` or `↓ New output`. Esc-to-bottom policy stays. Click target stays the pill. Remove `header_cue_area`. Do not add a footer hit rect.
- Do not change turn-status text. Its `⇣{tokens}` glyph stays even though the branch can also show `⇣`.
- Do not change queue-card keys, title, or `queue_palette`. Pending count stays `≡ Queue {n}`.
- One cargo invocation per step, one filter unless the step says the whole lib. `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`. `--offline`. Never `cargo test --workspace`. Never `cargo test --bin nanobuild`.
- rustc on PATH is 1.98. Do not point `RUSTC` at 1.85. No let-chains. No `is_multiple_of`. `pub` items used only from tests fail `cargo rustc -p nanobuild --lib -- -D warnings` because `tui` is private. Keep test helpers `pub(crate)` and referenced from non-test code, or `#[cfg(test)]`.
- If cargo reports a stale rlib, touch a file already in the task and rerun the same command. Do not commit a whitespace-only touch.
- Stage explicit paths. Commit `<type>: <description>`. No co-author trailer. Do not stage `docs/superpowers/plans/2026-09-26-tui-theme-palette.md`, `docs/superpowers/plans/2026-09-28-providers-and-effort.md`, or this plan.
- The footer spec is untracked. Code tasks must not stage it. Task 6 updates its status and commits that file alone.

## File map

| File | Responsibility |
| --- | --- |
| `crates/nanobuild/src/tui/git_header.rs` | `GitProbe`, glyph string, porcelain parser, `probe_git`, `BranchCache` |
| `crates/nanobuild/src/tui/render.rs` | `compose_status_line`. Delete `render_header` once unused |
| `crates/nanobuild/src/tui/app/chrome.rs` | Status and action lines. Delete `prepare_header` and the `queued N` append |
| `crates/nanobuild/src/tui/app/style.rs` | Delete `paint_header`. Action line does not use the old right-aligning `paint_footer` |
| `crates/nanobuild/src/tui/card.rs` | Replace `with_header_transcript_gap` with the header fold |
| `crates/nanobuild/src/tui/app/frame.rs` | Paint zero or two footer lines. Stop painting the header and the header cue |
| `crates/nanobuild/src/tui/app/policy.rs` | Pill visibility ignores the queue card |
| `crates/nanobuild/src/tui/app/mouse.rs` | Remove the header-cue click |
| `crates/nanobuild/src/tui/app.rs` | Remove `FrameGeometry.header_cue_area`. Hold `branch_segment` |
| `crates/nanobuild/src/tui/app/session_view.rs` | `set_header` updates cwd and clears the segment. `TurnEnded` asks for a refresh |
| `crates/nanobuild/src/session_ui/mod.rs` and `event_loop.rs` | Stop blocking on `git_branch` before the first frame |
| `crates/nanobuild/src/tui/app/tests*.rs` | Header-row assertions move to the status footer row |

---

### Task 1: Branch glyphs

**Files:**
- Modify: `crates/nanobuild/src/tui/git_header.rs`
- Test: `crates/nanobuild/src/tui/git_header.rs` `mod tests`

**Interfaces:**
- Consumes: nothing from later tasks
- Produces: `GitProbe` and `branch_glyphs(probe: &GitProbe) -> String`. `branch_text(name: &str, glyphs: &str) -> String` returns `format!("⎇ {name}{glyphs}")`.

- [ ] **Step 1: Write the failing test**

Add this inside `mod tests`:

```rust
#[test]
fn branch_glyphs_follow_the_spec_order() {
    let mut probe = GitProbe::clean();
    assert_eq!(branch_glyphs(&probe), "");
    assert_eq!(branch_text("main", ""), "⎇ main");

    probe.in_progress = true;
    probe.conflicted = true;
    probe.unstaged = true;
    probe.staged = true;
    probe.untracked = true;
    probe.stashed = true;
    probe.ahead = Some(2);
    probe.behind = Some(1);
    assert_eq!(branch_glyphs(&probe), "|!*+?$⇕");
    assert_eq!(branch_text("main", &branch_glyphs(&probe)), "⎇ main|!*+?$⇕");

    probe.ahead = Some(0);
    probe.behind = Some(3);
    assert_eq!(branch_glyphs(&probe), "|!*+?$⇣");
    probe.ahead = Some(4);
    probe.behind = Some(0);
    assert_eq!(branch_glyphs(&probe), "|!*+?$⇡");
    probe.ahead = None;
    probe.behind = None;
    assert_eq!(branch_glyphs(&probe), "|!*+?$");
}

#[test]
fn branch_glyphs_ignore_zero_counts_and_missing_upstream() {
    let probe = GitProbe {
        in_progress: false,
        conflicted: false,
        unstaged: false,
        staged: false,
        untracked: false,
        stashed: false,
        ahead: Some(0),
        behind: Some(0),
    };
    assert_eq!(branch_glyphs(&probe), "");
}
```

`GitProbe::clean` sets every flag false and both counts to `None`. Do not put the branch name on `GitProbe`. The name is a separate string because detached HEAD displays `HEAD` even when the probe has an oid.

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- branch_glyphs`

Expected: FAIL compiling, `GitProbe` and `branch_glyphs` not found.

- [ ] **Step 3: Implement the glyph string**

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitProbe {
    pub in_progress: bool,
    pub conflicted: bool,
    pub unstaged: bool,
    pub staged: bool,
    pub untracked: bool,
    pub stashed: bool,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
}

impl GitProbe {
    pub(crate) fn clean() -> Self {
        Self {
            in_progress: false,
            conflicted: false,
            unstaged: false,
            staged: false,
            untracked: false,
            stashed: false,
            ahead: None,
            behind: None,
        }
    }
}

pub(crate) fn branch_glyphs(probe: &GitProbe) -> String {
    let mut glyphs = String::new();
    if probe.in_progress {
        glyphs.push('|');
    }
    if probe.conflicted {
        glyphs.push('!');
    }
    if probe.unstaged {
        glyphs.push('*');
    }
    if probe.staged {
        glyphs.push('+');
    }
    if probe.untracked {
        glyphs.push('?');
    }
    if probe.stashed {
        glyphs.push('$');
    }
    match (probe.ahead, probe.behind) {
        (Some(ahead), Some(behind)) if ahead > 0 && behind > 0 => glyphs.push('⇕'),
        (Some(ahead), _) if ahead > 0 => glyphs.push('⇡'),
        (_, Some(behind)) if behind > 0 => glyphs.push('⇣'),
        _ => {}
    }
    glyphs
}

pub(crate) fn branch_text(name: &str, glyphs: &str) -> String {
    format!("⎇ {name}{glyphs}")
}
```

`GitProbe` stays `pub(crate)`. The branch name is not a field on it.

- [ ] **Step 4: Run the test to verify it passes**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- branch_glyphs`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/git_header.rs
git commit -m "feat: encode footer branch glyphs"
```

---

### Task 2: Parse git status and cache it without blocking

**Files:**
- Modify: `crates/nanobuild/src/tui/git_header.rs`
- Test: same module

**Interfaces:**
- Consumes: `GitProbe`, `branch_glyphs`, `branch_text`
- Produces:
  - `parse_status_v2(bytes: &[u8]) -> Option<(String, GitProbe)>`. `None` means the output is not a successful status (caller treats process failure separately). The string is the display name (`HEAD` when porcelain says `(detached)`).
  - `fn probe_marks_in_progress(paths_that_exist: &[bool; 5]) -> bool` is unnecessary if `apply_in_progress` and `apply_stash` are fields set by `finish_probe`.
  - `BranchSegment { name: String, glyphs: String }` with `fn text(&self) -> String`.
  - `BranchCache` methods: `new()`, `set_cwd(&mut self, cwd: &Path)`, `request_refresh(&mut self)`, `poll(&mut self, now: Instant) -> Option<&BranchSegment>`, `shown(&self) -> Option<&BranchSegment>`.
  - `const BRANCH_PROBE_TIMEOUT: Duration = Duration::from_millis(500);`
  - `const BRANCH_REFRESH_INTERVAL: Duration = Duration::from_secs(3);`

`poll` never calls `recv`. It uses `try_recv`. A probe older than `BRANCH_PROBE_TIMEOUT` is dropped and the previous success stays. `Ok(None)` from a finished probe means "not a git repo" and clears `shown`. `Err` keeps `shown`. A cwd change clears `shown` immediately and abandons the in-flight probe so the old repo cannot paint on the new directory.

- [ ] **Step 1: Write the failing parser tests**

```rust
#[test]
fn parse_status_v2_reads_name_flags_and_divergence() {
    let raw = b"\
# branch.oid abc\0\
# branch.head main\0\
# branch.upstream origin/main\0\
# branch.ab +2 -1\0\
1 M. N... 100644 100644 100644 abc def path/tracked\0\
1 .M N... 100644 100644 100644 abc def path/unstaged\0\
1 A. N... 100644 100644 100644 abc def path/added\0\
u UU N... 100644 100644 100644 100644 aaa bbb ccc ddd path/conflict\0\
? path/new\0";
    let (name, probe) = parse_status_v2(raw).expect("status");
    assert_eq!(name, "main");
    assert!(probe.staged && probe.unstaged && probe.conflicted && probe.untracked);
    assert_eq!(probe.ahead, Some(2));
    assert_eq!(probe.behind, Some(1));
    assert!(!probe.stashed && !probe.in_progress);
    assert_eq!(branch_glyphs(&probe), "!*+?⇕");
}

#[test]
fn parse_status_v2_detached_is_head_and_skips_ignored() {
    let raw = b"# branch.oid abc\0# branch.head (detached)\0! ignored\0";
    let (name, probe) = parse_status_v2(raw).expect("status");
    assert_eq!(name, "HEAD");
    assert_eq!(branch_glyphs(&probe), "");
    assert!(probe.ahead.is_none() && probe.behind.is_none());
}

#[test]
fn parse_status_v2_conflict_does_not_count_as_staged_or_unstaged() {
    let raw = b"# branch.head main\0u AA N... 1 2 3 4 a b c d only-conflict\0";
    let (_, probe) = parse_status_v2(raw).expect("status");
    assert!(probe.conflicted);
    assert!(!probe.staged && !probe.unstaged);
    assert_eq!(branch_glyphs(&probe), "!");
}
```

The `1` / `u` lines above are only required to carry an XY code in the first three bytes (`1 XY` or `u XY`). The parser must not depend on the rest of a fixture matching a real `git` version byte-for-byte, but a real `git status --porcelain=v2 -z` sample from this machine may replace the fixtures if the XY columns differ. Keep the assertions.

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- parse_status_v2`

Expected: FAIL, `parse_status_v2` not found.

- [ ] **Step 3: Implement the parser**

Split on `b'\0'` and drop empty records.

- A record starting with `# branch.head ` : the rest is the name. `(detached)` becomes `HEAD`.
- A record starting with `# branch.ab ` : parse `+{ahead} -{behind}`. Missing line leaves both counts `None`.
- A record starting with `1 ` or `2 `: index status is byte 2, worktree status is byte 3. `M`, `A`, `D`, `R`, `C`, `T` in column 1 sets `staged`. The same set in column 2 sets `unstaged`. Do not set those flags for `U` or `?`.
- A record starting with `u ` sets `conflicted` only.
- A record starting with `? ` sets `untracked`.
- A record starting with `!` is ignored.
- If no `# branch.head` record exists, return `None`.

`apply_stash(probe, stash_exists: bool)` sets `stashed`. `apply_in_progress(probe, exists: bool)` sets `in_progress`. They are one-line setters so Task 2's process code and the tests can share them.

- [ ] **Step 4: Write cache tests that do not spawn git**

Drive the cache through a test seam `fn poll_with(&mut self, now: Instant, incoming: ProbeUpdate)` where `ProbeUpdate` is `Pending`, `Finished(Result<Option<(String, GitProbe)>, ()>)`, or call the same transition the `mpsc` path uses. Do not sleep.

```rust
#[test]
fn branch_cache_keeps_the_last_success_when_a_probe_fails() {
    let mut cache = BranchCache::new();
    let now = Instant::now();
    cache.poll_with(
        now,
        ProbeUpdate::Finished(Ok(Some((
            "main".into(),
            GitProbe { unstaged: true, ..GitProbe::clean() },
        )))),
    );
    assert_eq!(cache.shown().map(BranchSegment::text).as_deref(), Some("⎇ main*"));
    cache.poll_with(now, ProbeUpdate::Finished(Err(())));
    assert_eq!(cache.shown().map(BranchSegment::text).as_deref(), Some("⎇ main*"));
}

#[test]
fn branch_cache_hides_the_segment_until_the_first_success() {
    let mut cache = BranchCache::new();
    let now = Instant::now();
    assert!(cache.shown().is_none());
    cache.poll_with(now, ProbeUpdate::Pending);
    assert!(cache.shown().is_none());
    cache.poll_with(now, ProbeUpdate::Finished(Ok(None)));
    assert!(cache.shown().is_none());
}

#[test]
fn branch_cache_clears_the_segment_when_cwd_changes() {
    let mut cache = BranchCache::new();
    let now = Instant::now();
    cache.poll_with(
        now,
        ProbeUpdate::Finished(Ok(Some(("main".into(), GitProbe::clean())))),
    );
    cache.set_cwd(Path::new("/elsewhere"));
    assert!(cache.shown().is_none());
}

#[test]
fn branch_cache_drops_a_timed_out_probe_and_keeps_the_snapshot() {
    let mut cache = BranchCache::new();
    let now = Instant::now();
    cache.poll_with(
        now,
        ProbeUpdate::Finished(Ok(Some(("main".into(), GitProbe::clean())))),
    );
    cache.begin_for_test(now);
    cache.poll(now + BRANCH_PROBE_TIMEOUT + Duration::from_millis(1));
    assert_eq!(cache.shown().map(BranchSegment::text).as_deref(), Some("⎇ main"));
    assert!(cache.inflight_is_none());
}
```

Adjust private test accessors so this compiles. `request_refresh` plus an elapsed interval must be allowed to start a probe only when nothing is in flight. `poll` on a live receiver uses `try_recv` and ignores a stale generation after a timeout or a cwd change.

- [ ] **Step 5: Implement `probe_git` on a background thread**

`BranchCache::poll` starts a thread only when `request_refresh` was set or `BRANCH_REFRESH_INTERVAL` has elapsed since the last start, and no probe is in flight. The thread runs `probe_git(cwd)` and sends `Result<Option<(String, GitProbe)>, ()>`.

`probe_git`:

```text
git -C {cwd} --no-optional-locks status --porcelain=v2 --branch --untracked-files=normal --ignore-submodules=all -z
```

Non-zero status or a spawn error is `Ok(None)` when git reports "not a git repository", and `Err(())` for other failures. Parse stdout with `parse_status_v2`.

Then, still inside the probe, without blocking the UI thread:

- `git -C {cwd} rev-parse --verify --quiet refs/stash` succeeds => `stashed = true`.
- `in_progress` is true when any of these `git -C {cwd} rev-parse --git-path` results exist on disk: `MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `rebase-merge`, `rebase-apply`.

One overall deadline is `BRANCH_PROBE_TIMEOUT`, enforced by the cache dropping the receiver. The thread may finish later. A generation counter discards that late message. Do not call `child.wait` on the UI thread. The existing `git_branch` helper stays until Task 5 deletes its callers.

Env on every git command: `GIT_TERMINAL_PROMPT=0`, stdin null, stderr null.

- [ ] **Step 6: Add one real-repo test**

```rust
#[test]
fn probe_git_sees_unstaged_and_untracked_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    assert!(Command::new("git").arg("-C").arg(path).args(["init"]).status().unwrap().success());
    std::fs::write(path.join("tracked"), b"a").unwrap();
    assert!(Command::new("git").arg("-C").arg(path).args(["add", "tracked"]).status().unwrap().success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["-c", "user.email=t@example.com", "-c", "user.name=t", "commit", "-m", "init"])
        .status()
        .unwrap()
        .success());
    std::fs::write(path.join("tracked"), b"b").unwrap();
    std::fs::write(path.join("new"), b"c").unwrap();
    let (name, probe) = probe_git(path).unwrap().expect("repo");
    let head = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .unwrap();
    let head = String::from_utf8(head.stdout).unwrap();
    assert_eq!(name, head.trim());
    assert!(probe.unstaged && probe.untracked);
    assert!(!probe.staged && !probe.conflicted);
    assert_eq!(branch_glyphs(&probe), "*?");
}
```

Do not hard-code `main` if `git init` on this machine uses `master`. Read the branch with `rev-parse --abbrev-ref HEAD` inside the test and compare `name` to that string. `probe_git` of `tempfile::tempdir()` with no `git init` returns `Ok(None)`.

- [ ] **Step 7: Run the tests**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- branch_`

Expected: PASS, including Task 1.

- [ ] **Step 8: Commit**

```bash
git add crates/nanobuild/src/tui/git_header.rs
git commit -m "feat: probe branch status off the paint path"
```

---

### Task 3: Status line composer

**Files:**
- Modify: `crates/nanobuild/src/tui/render.rs`
- Test: `crates/nanobuild/src/tui/render.rs` `mod tests`

**Interfaces:**
- Consumes: `BranchSegment`, `footer_model_segment`, `fmt_tokens`, `token_usage_style`, `truncate_middle`, `truncate_ellipsis` (re-export or call the one in `extensions_ui`), `DIM`, `FG`, `ACCENT_PRIMARY`, `display_cols`
- Produces:

```rust
pub(crate) struct StatusLineInput<'a> {
    pub model_id: &'a str,
    pub provider: &'a str,
    pub provider_count: usize,
    pub effort: Option<&'a str>,
    pub used: Option<u64>,
    pub window: u64,
    pub threshold: u8,
    pub cwd: &'a str,
    pub branch: Option<&'a BranchSegment>,
}

pub(crate) fn compose_status_line(input: &StatusLineInput<'_>, width: usize) -> Line<'static>
```

Leave `render_header` in place until Task 4 deletes it. This task must not change `prepare_footer`.

- [ ] **Step 1: Write the failing tests**

```rust
fn sample(width: usize) -> String {
    let branch = BranchSegment { name: "main".into(), glyphs: "*".into() };
    let line = compose_status_line(
        &StatusLineInput {
            model_id: "instruct_model",
            provider: "xisoft",
            provider_count: 2,
            effort: Some("high"),
            used: Some(12_000),
            window: 256_000,
            threshold: 85,
            cwd: "~/work/ossp/nanobuild",
            branch: Some(&branch),
        },
        width,
    );
    assert!(line.width() <= width, "{line:?}");
    line.spans.iter().map(|span| span.content.clone()).collect()
}

#[test]
fn status_line_orders_segments_and_skips_empty_ones() {
    let text = sample(120);
    assert_eq!(
        text,
        "(xisoft) instruct_model · high · 12K / 256K · ~/work/ossp/nanobuild · ⎇ main*"
    );
    let branch = BranchSegment { name: "main".into(), glyphs: "*".into() };
    let line = compose_status_line(
        &StatusLineInput {
            model_id: "instruct_model",
            provider: "xisoft",
            provider_count: 1,
            effort: None,
            used: None,
            window: 256_000,
            threshold: 85,
            cwd: "~/work",
            branch: Some(&branch),
        },
        80,
    );
    let text: String = line.spans.iter().map(|span| span.content.clone()).collect();
    assert_eq!(text, "instruct_model · ~/work · ⎇ main*");
    assert!(!text.contains("queued"));
    assert!(!text.contains("0 /"));
}

#[test]
fn status_line_colors_each_segment() {
    let branch = BranchSegment { name: "main".into(), glyphs: String::new() };
    let line = compose_status_line(
        &StatusLineInput {
            model_id: "m",
            provider: "",
            provider_count: 1,
            effort: Some("high"),
            used: Some(12),
            window: 100,
            threshold: 85,
            cwd: "~/x",
            branch: Some(&branch),
        },
        80,
    );
    assert_eq!(span_fg(&line, "m"), rgb(ACCENT_PRIMARY));
    assert_eq!(span_fg(&line, "high"), rgb(FG));
    assert_eq!(span_fg(&line, " · "), rgb(DIM));
    assert_eq!(span_fg(&line, "12 / 100"), rgb(FG));
    assert_eq!(span_fg(&line, "~/x"), rgb(FG));
    assert_eq!(span_fg(&line, "⎇ main"), rgb(ACCENT_PRIMARY));
}
```

Add `status_line_drops_in_spec_order`. Measure the full `sample(120)` string with `display_cols` and call `sample` at the widths below. Required cases:

| Width situation | Visible result |
| --- | --- |
| One column below the full line | Branch segment and its separator are gone. Effort, qualified model, full tokens, and full cwd remain |
| Too narrow for effort as well | Effort and its separator are gone. No partial `hi` |
| Too narrow for `(xisoft) instruct_model` but wide enough for the bare id plus the other remaining segments | Bare `instruct_model`. No `(xisoft)` |
| Bare id plus whole tokens fit, full cwd does not | Cwd contains `…`, model id is still `instruct_model`, tokens are still `12K / 256K` |
| Bare id plus whole tokens do not fit even with cwd omitted | Cwd is absent. Model is end-ellipsized. Tokens stay `12K / 256K` |
| `min(4, id width)` columns of model plus the whole token segment do not fit | Tokens contain `…`. Model width is 4 for `instruct_model` |
| `used: None` | No token segment |
| `window: 0`, `used: Some(12)` | Text contains `12 / 0`. That span is `FG` |
| `used` at 95% of the window | Token span is `ACCENT_ERROR` |
| `used` at the threshold and below 95% | Token span is `WRITING` |
| Empty model, effort, cwd, and branch | Empty line, width 0 |

Effort is dropped before the model is end-ellipsized. Do not keep `· high` by shrinking the model to 4 columns. That was the old shared-row footer. The 4-column floor applies only in step 5, after effort, branch, prefix, and cwd are already gone.

`span_fg` finds the span whose content contains the needle. Put ` · ` in its own span so the separator is not glued onto the model text.

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- status_line_`

Expected: FAIL, `compose_status_line` not found.

- [ ] **Step 3: Implement `compose_status_line`**

Build the pieces in order. Each piece is text plus a color. Separators are their own `DIM` spans, inserted only between pieces that survived. Model is `ACCENT_PRIMARY`. Effort is `FG`.

Attempt to join. If `display_cols` of the join is within `width`, return it. Otherwise apply one drop and try again:

1. Remove the branch piece.
2. Remove the effort piece.
3. Replace the model piece with the bare id when it currently shows a provider prefix.
4. Set the cwd piece to `truncate_middle(cwd, budget)` and decrease `budget` until the join fits or the piece is empty. An empty cwd piece is omitted.
5. End-ellipsis the bare id from its natural width down to `model_id.width().min(4)` using `truncate_ellipsis`.
6. Middle-truncate the token piece until the join fits. If the model floor alone is wider than `width`, end-ellipsis the model to `width` and omit every other piece.

Qualified model text for the first attempt is `footer_model_segment(model_id, provider, provider_count, usize::MAX)`. Step 3 is what forces the bare id. Do not call `footer_model_segment` again with a shrinking budget. That helper would drop the prefix as soon as the qualified form exceeds the budget, which skips the spec order.

Token text is `format!("{} / {}", fmt_tokens(used), fmt_tokens(window))` only when `used` is `Some`. Color is `token_usage_style(...).unwrap_or(FG)`.

- [ ] **Step 4: Run the test to verify it passes**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- status_line_`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/render.rs
git commit -m "feat: compose the footer status line"
```

---

### Task 4: Two footer rows, no header, queue does not hide the pill

**Files:**
- Modify: `crates/nanobuild/src/tui/card.rs`
- Modify: `crates/nanobuild/src/tui/app/chrome.rs`
- Modify: `crates/nanobuild/src/tui/app/style.rs`
- Modify: `crates/nanobuild/src/tui/app/frame.rs`
- Modify: `crates/nanobuild/src/tui/app/policy.rs`
- Modify: `crates/nanobuild/src/tui/app/mouse.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/app/session_view.rs`
- Modify: `crates/nanobuild/src/tui/render.rs` (delete `render_header` and its tests)
- Modify the tests named in Step 4
- Test: `card.rs` layout tests, `app/tests/permission.rs`, `app/tests/navigation.rs`, `app/tests/ux.rs`, `app/tests/queue.rs`, `app/tests/session.rs`

**Interfaces:**
- Consumes: `compose_status_line`, `BranchSegment`
- Produces: `TuiView::prepare_status_line(&self, width: usize) -> Line<'static>` and `TuiView::prepare_action_line(&self, width: usize, slash_open: bool, mention_open: bool) -> Line<'static>`. `set_branch_segment(&mut self, segment: Option<BranchSegment>)`. `FrameGeometry.header_cue_area` is gone. `can_show_follow_cue` is `!self.card_slot_occupied()`.

This task switches the screen. Do not commit until the lib suite is green. Tasks 1–3 stay behavior-neutral; this one is the layout change.

- [ ] **Step 1: Write the failing layout tests**

In `card.rs` tests, replace `allocate_screen_gaps_header_from_transcript_when_tall`.

```rust
#[test]
fn allocate_screen_folds_the_header_into_a_second_footer_row() {
    let wide = allocate_screen(req(80, 24));
    assert_eq!(wide.header.height, 0);
    assert_eq!(wide.footer.height, 2);
    assert_eq!(wide.transcript.y, 1);
    assert_eq!(wide.footer.bottom(), 23);
    assert_eq!(next_band_y(&wide), wide.transcript.bottom());

    let short = allocate_screen(req(20, 12));
    assert_eq!(short.header.height, 0);
    assert_eq!(short.footer.height, 2);
    assert_eq!(next_band_y(&short), short.transcript.bottom());
}

#[test]
fn allocate_screen_keeps_only_the_action_row_when_the_header_would_drop() {
    let screen = allocate_screen(req(20, 5));
    assert_eq!(screen.mode, LayoutMode::Normal);
    assert_eq!(screen.header.height, 0);
    assert_eq!(screen.footer.height, 1);
    assert_eq!(screen.transcript.height, 1);
    assert_eq!(screen.input.height, 3);
}

#[test]
fn tiny_permission_and_slash_still_have_no_footer() {
    let mut perm = req(20, 6);
    perm.permission = true;
    perm.permission_body_lines = 8;
    perm.permission_footer_lines = PERMISSION_CHOICES.len() as u16;
    let screen = allocate_screen(perm);
    assert_eq!(screen.mode, LayoutMode::PermissionTiny);
    assert_eq!(screen.header.height, 0);
    assert_eq!(screen.footer.height, 0);

    let mut slash = req(20, 6);
    slash.slash_rows = 8;
    let screen = allocate_screen(slash);
    assert_eq!(screen.mode, LayoutMode::SlashTiny);
    assert_eq!(screen.header.height, 0);
    assert_eq!(screen.footer.height, 0);
}
```

`next_band_y` is the `y` of the first of status, todo, queue, input, footer whose height is non-zero. There is no blank row between the transcript and that band.

Update `allocate_screen_adds_vertical_pad_when_tall`: the first content row is the transcript at `y == 1`, not a header. `footer.bottom()` stays 23. `req(20, 6)` still starts at `y == 0`.

Keep `overlay_fallback_tiny_drops_vertical_pad_and_keeps_composer` asserting `first.y == 0`, `last.bottom() == 16`, and composer height at least 3. The early Tiny returns are unchanged. If the restack path now copies a 2-row footer, keep the screen filled and do not invent a header row.

- [ ] **Step 2: Run the layout test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- allocate_screen_folds_the_header`

Expected: FAIL. Today's tall screen has `header.height == 1` and `footer.height == 1`.

- [ ] **Step 3: Fold the header row**

Replace the call to `with_header_transcript_gap` at the end of `allocate_stacked_screen_inner` with `fold_header_into_status_row`. Delete `with_header_transcript_gap`.

```rust
fn fold_header_into_status_row(mut screen: ScreenLayout) -> ScreenLayout {
    if screen.mode != LayoutMode::Normal || screen.header.height == 0 {
        return screen;
    }
    if screen.transcript.y != screen.header.bottom() {
        return screen;
    }
    let lift = screen.header.height;
    let header_bottom = screen.header.bottom();
    for band in [
        &mut screen.transcript,
        &mut screen.card,
        &mut screen.confirmation,
        &mut screen.cue,
        &mut screen.toast,
        &mut screen.status,
        &mut screen.todo_list,
        &mut screen.queue_list,
        &mut screen.input,
        &mut screen.footer,
    ] {
        if band.y >= header_bottom {
            band.y = band.y.saturating_sub(lift);
        }
    }
    screen.header.height = 0;
    screen.footer.height = screen.footer.height.saturating_add(lift);
    screen
}
```

Do not subtract 1 from `transcript.height`. Before this function, `stack_screen` has already put the old gap's row inside the transcript. The old gap function used to take it back. Leaving it there is the transcript's extra row. The header's own row becomes the extra footer row. Sum of heights stays equal to the pre-gap pack, with no hole.

The shrink variables `header` and `footer` stay 0 or 1 through the existing loop. Do not start `footer` at 2. The fold is what turns a surviving header into the second footer row. `refresh`'s `+1` stays, because that is the row the old gap consumed.

Cue reservation in `frame.rs` becomes:

```rust
cue: cue_active && !self.card_slot_occupied(),
```

`can_show_follow_cue` loses `&& !self.overlays.queue_painted()`. `allocate_stacked_screen_inner` already clears cue when `has_perm` or `has_slash`.

- [ ] **Step 4: Paint status and action as separate rows**

Delete `prepare_header`, `paint_header`, and `render_header`. Move the assertions in `fmt_tokens_and_header_omits_zero_usage` and `header_keeps_context_when_left_side_needs_truncation` onto `compose_status_line` (no `used` hides tokens; a narrow line keeps the whole token segment and middle-truncates cwd).

`prepare_status_line` calls `compose_status_line` with `self.model`, provider fields, `thinking_level`, `used_tokens`, `context_window`, `auto_compact_threshold_percent`, `cwd_disp`, and `branch_segment`. It does not read `self.queued`.

`prepare_action_line` builds `ActionHints` and joins pieces with ` · `. Choose the full string when its display width is `<= width`, else the compact string when it fits, else `truncate_ellipsis` of the compact string's first ` · ` piece. Do not subtract model width. `paint_action_hint` paints keys `FG`, descriptions `MUTED`, and separators `DIM`. An empty hint returns `Line::default()`.

Delete `paint_footer` if nothing else calls it. Replace `paint_footer_separates_queue_and_action` with an assertion that `prepare_status_line` does not contain `queued` and `prepare_action_line` starts at column 0 with the hint.

In `frame.rs`, stop building `header_line` and `header_cue_area`. Remove the header `Paragraph`. When `footer.height >= 2`, paint the status line at `footer.y` with height 1 and the action line at `footer.y + 1` with height 1. When `footer.height == 1`, paint only the action line in that rect. When it is 0, paint neither.

Remove `FrameGeometry.header_cue_area` and the mouse branch that calls `return_to_bottom` from it. Pill clicks stay on `cue_button`.

`set_header` still stores cwd and `shorten_cwd`. It ignores the branch argument and sets `branch_segment = None`. Add `set_branch_segment`. Remove the `branch: Option<String>` field if it becomes unused, so `-D warnings` stays clean.

- [ ] **Step 5: Update the draw tests that still look at the old header row**

`header_y` is `outer_vpad`, which on an 80x24 screen is the first transcript row after this task, not a branch row. The bottom outer pad is gone. `footer_row` is the action row and the last terminal row (`footer.bottom() - 1`). Add `status_footer_row`: when `geometry` footer height is 2, it is `footer.y`; tests that need tokens or the branch use it.

| Test | New assertion |
| --- | --- |
| `session.rs` `replace_items_keeps_usage_in_header` | `12K` is on the status footer row |
| `session.rs` `reset_usage_clears_header_tokens` | status footer row has no `12K` and no `0 /` |
| `session.rs` `header_token_span_warns_at_threshold_not_cwd` | token span on the status row is `WRITING`; cwd span on that row is `FG` |
| `session.rs` `header_token_span_uses_session_auto_compact_threshold` | same row, threshold 80 warns and 85 stays `FG` |
| `session.rs` `set_header_draws_branch_name` | after `set_header`, the branch is absent; `set_branch_segment(BranchSegment { name: "nanobuild-mvp", glyphs: "" })` paints `⎇ nanobuild-mvp` in `ACCENT_PRIMARY` on the status row. `/tmp` stays `FG` |
| `rendering.rs` `compacting_status_keeps_context_and_stop_hint` | `12K / 256K` is on the status footer row. The turn-status row above the input still contains `Compacting…`, `Ctrl+C stop`, and `⇣12K` |
| `activity.rs` `running_tool_animation_keeps_header_context_visible` | each frame's status footer row contains `12K / 256K` |
| `composer.rs` `wide_layout_leaves_gutter_and_rounded_input` | gutter and rounded input stay. Branch text is on the status row, not at `header_y` |
| `navigation.rs` `selected_user_draws_box_in_insets` and `short_selected_user_does_not_box_header` | delete the blank-row-under-header assertion. The selection box may use the first transcript row. Branch text is only on the status row, and that row is not `┌` |
| `rendering.rs` permission case that accepts `[` on `header_y` | delete it. Assert the open permission card still hides both cue labels |
| `navigation.rs` `esc_returns_when_the_queue_hides_the_pill` | queue and pill are both visible. Buffer contains the jump pill, not `↓ Latest`. Esc still returns to the bottom and the pill disappears |
| `ux.rs` `ux_new_output_has_a_header_entry_with_queue_visible` | with the queue painted, the new-messages pill is visible and clicking it follows. No `↓ New output`. No `header_cue_area` |
| `queue.rs` `painted_queue_does_not_reserve_follow_cue_row` | rename. Queue painted, scrolled up, `cue_area.height > 0`, pill text is in the buffer, status and action rows do not contain `↓` |
| `queue.rs` `set_queue_auto_shows_unfocused` | delete `buffer_has(..., "queued 2")`. Keep `≡ Queue 2` |
| `permission.rs` `footer_prefixes_provider_only_when_several_fit` | status row starts with `(xisoft) instruct_model · high`. Action row is `? Help`. They are different rows. Width 32 drops the provider on the status row and still shows `instruct_model`. Help overlay: status row is the model line, action row is empty, footer height is 2 |
| `permission.rs` `footer_budget_shows_effort_beside_a_short_model_id` and `footer_budget_keeps_four_columns_for_a_long_model_id` | delete. Task 3 covers that drop order. Do not require `inst… · high` on a shared row |
| `permission.rs` `footer_budget_counts_the_hint_gap_once_for_queued` | delete. No status row contains `queued` |
| `ux.rs` `ux_narrow_footer_keeps_actions_and_cancel_without_overflow` | bottom row still has the focused-queue or save hint. The width loop asserts both `prepare_status_line` and `prepare_action_line` are within `width` |
| `ux.rs` `ux_footer_keeps_context_actions_and_permission_mode` | with a draft, the action row contains `↵ Send` and not `? Help`. Status row holds the model |

Search the lib tests for `↓ Latest`, `↓ New output`, `header_cue_area`, and `prepare_header`. Update every hit. `prepare_footer` callers become the two new methods.

- [ ] **Step 6: Run the suite**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline`

Expected: PASS. This invocation has no test-name filter because the layout change crosses modules.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo rustc -p nanobuild --lib --offline -- -D warnings`

Expected: exit 0.

- [ ] **Step 7: Commit**

```bash
git add crates/nanobuild/src/tui/card.rs \
  crates/nanobuild/src/tui/render.rs \
  crates/nanobuild/src/tui/app/chrome.rs \
  crates/nanobuild/src/tui/app/style.rs \
  crates/nanobuild/src/tui/app/frame.rs \
  crates/nanobuild/src/tui/app/policy.rs \
  crates/nanobuild/src/tui/app/mouse.rs \
  crates/nanobuild/src/tui/app.rs \
  crates/nanobuild/src/tui/app/session_view.rs \
  crates/nanobuild/src/tui/app/tests.rs \
  crates/nanobuild/src/tui/app/tests/permission.rs \
  crates/nanobuild/src/tui/app/tests/navigation.rs \
  crates/nanobuild/src/tui/app/tests/ux.rs \
  crates/nanobuild/src/tui/app/tests/queue.rs \
  crates/nanobuild/src/tui/app/tests/session.rs \
  crates/nanobuild/src/tui/app/tests/rendering.rs \
  crates/nanobuild/src/tui/app/tests/activity.rs \
  crates/nanobuild/src/tui/app/tests/composer.rs
git commit -m "feat: move the header into a two-row footer"
```

Add any other test file the build showed still mentioning the header cue. Do not `git add -A`.

---

### Task 5: Refresh the branch from the session without blocking a frame

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs` (hold `BranchCache` next to `branch_segment`)
- Modify: `crates/nanobuild/src/tui/app/session_view.rs`
- Modify: `crates/nanobuild/src/tui/app/frame.rs` or `tick`, whichever already runs every frame
- Modify: `crates/nanobuild/src/session_ui/mod.rs`
- Modify: `crates/nanobuild/src/session_ui/event_loop.rs`
- Modify: `crates/nanobuild/src/tui/git_header.rs` only if Task 2's cache API needs a cwd argument on first start
- Test: a headless test in `app/tests/session.rs`

**Interfaces:**
- Consumes: `BranchCache`, `set_branch_segment`
- Produces: paint reads `branch_segment`, which `poll` updates. `git_branch` has no callers and is deleted.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn turn_end_requests_a_branch_refresh_without_painting_a_guess() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.set_header(Some("ignored"), Path::new("/tmp"));
    v.tick(Instant::now());
    let status = buffer_row(&v, status_footer_row(&v));
    assert!(!status.contains('⎇'), "{status}");
    v.apply_event(&SessionEvent::TurnEnded {
        prompt_id: "p".into(),
        outcome: shell::TurnOutcome::Completed { final_text: String::new() },
    });
    assert!(v.branch_refresh_requested());
}
```

`branch_refresh_requested` can be `#[cfg(test)]` only if a non-test method also reads the flag. Prefer asserting through `BranchCache`'s existing `request_refresh` state via a `pub(crate)` getter that production `poll` also uses.

The test must not wait on git and must not require `/tmp` to be a repository. The first frame omits the branch. That is the spec: no successful probe yet, no invented glyphs.

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- turn_end_requests_a_branch_refresh`

Expected: FAIL.

- [ ] **Step 3: Wire the cache**

- `set_header` calls `branch_cache.set_cwd(cwd)` and `request_refresh`. It still clears the painted segment inside `set_cwd`.
- `apply_event` on `SessionEvent::TurnEnded` calls `request_refresh`.
- `tick` and the draw path call `branch_cache.poll(now)` and, when `shown()` changes, `set_branch_segment`. `poll` uses `try_recv` only.
- In `session_ui/mod.rs`, delete the blocking `git_branch(&handle.cwd())` before alt-screen. Pass `None` into the session loop. Delete the same blocking calls in `event_loop.rs`. Update the comment that says the 500ms branch lookup happens before alt-screen.
- Delete `git_branch` and `git_branch_none_outside_repo` once nothing references them. `probe_git` on a non-repo covers that case.

Do not call `probe_git` from `prepare_status_line`.

- [ ] **Step 4: Run the tests and the warnings gate**

Run: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline -- turn_end_requests_a_branch_refresh`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p nanobuild --lib --offline`

Expected: PASS.

Then: `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo rustc -p nanobuild --lib --offline -- -D warnings`

Expected: exit 0.

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui/app.rs \
  crates/nanobuild/src/tui/app/session_view.rs \
  crates/nanobuild/src/tui/app/frame.rs \
  crates/nanobuild/src/tui/git_header.rs \
  crates/nanobuild/src/session_ui/mod.rs \
  crates/nanobuild/src/session_ui/event_loop.rs \
  crates/nanobuild/src/tui/app/tests/session.rs
git commit -m "feat: refresh footer branch status in the background"
```

---

### Task 6: Mark the spec implemented

**Files:**
- Modify: `docs/superpowers/specs/2026-09-29-tui-footer-layout-design.md` status line only

- [ ] **Step 1: Change the status**

Replace `状态：已确认，尚未实施` with `状态：已实施`.

- [ ] **Step 2: Commit only the spec**

```bash
git add docs/superpowers/specs/2026-09-29-tui-footer-layout-design.md
git commit -m "docs: mark the footer layout spec implemented"
```

If this commit is the spec's first commit, that is intended. Do not add the other untracked plan files.

---

## Self-review

- Spec §3 segment order, colors, empty separators, and glyph table: Tasks 1–3.
- `queued N` removed from the status row, count stays on `≡ Queue {n}`: Task 4. The card title is already on `main`.
- Width drop order and the 4-column floor: Task 3. The floor is not the old "shrink the model to keep effort" rule.
- Height cases, including action-only and tiny layouts: Task 4.
- Pill coexists with the queue, modals and short height omit it, no footer substitute, no header hit rect: Task 4.
- Background probe, timeout, last success, omit before the first success: Tasks 2 and 5.
- Non-goals: `/status`, settings startup model, system `model` line, turn-status, tool headers, `shorten_cwd`, integer K, quota countdown, file counts: no task touches them.
- §2 ASCII is not a literal snapshot. Task 3's table is the assertion.
