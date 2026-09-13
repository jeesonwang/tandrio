# Skill 名加载时规范化 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 按任务执行。步骤用 checkbox 跟踪。

**Goal:** 加载时按 Grok 算法把 Skill `name` slugify 成 kebab-case，使 `name: Presentations` 进入 catalog；slash / `load_skill` / `disabled` 对查询串做同一规范化。

**Architecture:** `normalize_skill_name` 放在 `crates/skills/src/parse.rs` 并导出。解析按 frontmatter 原文 → 父目录名 两个候选，先规范化再校验。`SkillCatalog::{get,resolve,user_invocable,with_skill_enabled}` 规范化查询串。发现阶段的 `disabled` 集合、`session_ui` 缓存按名查找、`write_skills_disabled` 的读写比较都走同一函数。

**Tech Stack:** 现有 `skills` / `nanobuild` crate；不新增依赖。算法逐字复制 Grok `normalize_skill_name`。

**Spec:** [2026-09-14-skill-name-normalize-design.md](../specs/2026-09-14-skill-name-normalize-design.md)

## Global Constraints

- 规范名仍是 `1..=64` 个 `[a-z0-9-]`，首尾不是 `-`。不对齐 Codex Title Case 标识符。
- 不读 `agents/openai.yaml`，不为改写增加诊断行。
- 不改 MCP 工具名规则、发现根、YAML 失败语义、description 规则。
- `invalid skill name '{raw}'` 的 `raw` 是规范化前的原文，禁止 `invalid skill name ''`。
- 查询串规范化后为空：`get` 返回 `None`；`resolve` 返回 `NotFound(原文)`。
- 工作目录：仓库根 `/Users/wjs/work/ossp/nanobuild`。测试用 `cargo test -p <crate> …`。
- 每个任务单独提交；不要 `git add .`；不要把无关的 tui-activity-group / overlay / crate-rename 文档塞进本功能提交。
- crate 名是 `skills`（`cargo test -p skills`），不是 `nanobuild-skills`。

---

## 文件结构

| 路径 | 职责 |
| --- | --- |
| `crates/skills/src/parse.rs` | `normalize_skill_name`；选名（frontmatter → 目录） |
| `crates/skills/src/lib.rs` | 导出 `normalize_skill_name` |
| `crates/skills/src/catalog.rs` | 查表前规范化查询串 |
| `crates/skills/src/discovery.rs` | `disabled` 配置条目规范化后再比 |
| `crates/skills/tests/parse.rs` | 规范化与解析选名 |
| `crates/skills/tests/discovery.rs` | `Presentations` 发现、disabled、Illegal 夹具 |
| `crates/nanobuild/src/session_ui.rs` | 缓存按名查找走规范化 |
| `crates/nanobuild/src/config.rs` | `write_skills_disabled` 写规范名、比较时规范化 |
| `crates/nanobuild/src/extensions_ui.rs` | InvalidName 夹具不再用 Presentations |
| `README.md` / `README.zh-CN.md` | `name` 行 |
| `docs/superpowers/specs/2026-09-11-tui-mcps-skills-overlay-design.md` | §4.2 示例 |

执行顺序：**T1 → T2 → T3 → T4 → T5**。

---

### Task 1: `normalize_skill_name`

**Files:**
- Modify: `crates/skills/src/parse.rs`
- Modify: `crates/skills/src/lib.rs`
- Test: `crates/skills/tests/parse.rs`

**Interfaces:**
- Consumes: 无
- Produces: `pub fn normalize_skill_name(name: &str) -> String`

- [ ] **Step 1: 写失败测试**

在 `crates/skills/tests/parse.rs` 顶部把 `use` 改成：

```rust
use skills::{normalize_skill_name, parse_skill, SkillError, MAX_SKILL_DESCRIPTION_CHARS};
```

文件末尾追加：

```rust
#[test]
fn normalize_skill_name_matches_grok() {
    assert_eq!(normalize_skill_name("Presentations"), "presentations");
    assert_eq!(normalize_skill_name("my cool skill"), "my-cool-skill");
    assert_eq!(normalize_skill_name("My  Cool  Skill"), "my-cool-skill");
    assert_eq!(normalize_skill_name("re_view"), "re-view");
    assert_eq!(normalize_skill_name("narrate_crash_video"), "narrate-crash-video");
    assert_eq!(normalize_skill_name("no__double"), "no-double");
    assert_eq!(normalize_skill_name("_leading"), "leading");
    assert_eq!(normalize_skill_name("trailing_"), "trailing");
    assert_eq!(normalize_skill_name("tool-v1.2"), "tool-v1-2");
    assert_eq!(normalize_skill_name(" -my-skill- "), "my-skill");
    assert_eq!(normalize_skill_name("-review-"), "review");
    assert_eq!(normalize_skill_name("日本語"), "");
    assert_eq!(normalize_skill_name("***"), "");
    assert_eq!(normalize_skill_name("---"), "");
    assert_eq!(normalize_skill_name(""), "");
    assert_eq!(normalize_skill_name("review"), "review");
    assert_eq!(normalize_skill_name(&"A".repeat(65)).len(), 65);
}
```

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p skills --test parse normalize_skill_name_matches_grok
```

Expected: FAIL，`cannot find function \`normalize_skill_name\` in crate \`skills\``（或同类 unresolved import）。

- [ ] **Step 3: 实现并导出**

在 `crates/skills/src/parse.rs` 里、`validate_name` 之前插入（与 Grok 逐字同语义）：

```rust
pub fn normalize_skill_name(name: &str) -> String {
    let mut result = String::with_capacity(name.len());
    for c in name.trim().chars() {
        let c = c.to_ascii_lowercase();
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() {
            c
        } else {
            '-'
        };
        if c == '-' && result.ends_with('-') {
            continue;
        }
        result.push(c);
    }
    result.trim_matches('-').to_string()
}
```

`crates/skills/src/lib.rs` 把

```rust
pub use parse::parse_skill;
```

改成：

```rust
pub use parse::{normalize_skill_name, parse_skill};
```

本任务不要改 `parse_skill` / `validate_name`。

- [ ] **Step 4: 跑测试确认通过**

Run:

```bash
cargo test -p skills --test parse
```

Expected: PASS（含原有解析测试；`invalid_name_is_rejected` 此时仍应绿，因为解析尚未改）。

- [ ] **Step 5: Commit**

```bash
git add crates/skills/src/parse.rs crates/skills/src/lib.rs crates/skills/tests/parse.rs
git commit -m "$(cat <<'EOF'
feat(skills): add Grok-compatible skill name slugify

Export normalize_skill_name without changing parse or catalog lookup yet.
EOF
)"
```

---

### Task 2: 解析选名（frontmatter → 目录）

**Files:**
- Modify: `crates/skills/src/parse.rs`
- Test: `crates/skills/tests/parse.rs`
- Test: `crates/skills/tests/discovery.rs`（现有 `Illegal` 夹具在规范化后会合法，必须一起改）

**Interfaces:**
- Consumes: `normalize_skill_name`
- Produces: `parse_skill` 的 `SkillInfo.name` 为规范名；非法时 `InvalidName("invalid skill name '{raw}'")`，`raw` 为第一个候选原文

- [ ] **Step 1: 改失败测试**

删除 `invalid_name_is_rejected`，换成：

```rust
fn parse_named(path: &str, name: &str) -> Result<skills::SkillInfo, SkillError> {
    parse_skill(
        Path::new(path),
        &format!("---\nname: \"{name}\"\ndescription: ok\n---\nBody.\n"),
    )
}

#[test]
fn title_case_and_underscores_become_slugs() {
    assert_eq!(
        parse_named("/skills/presentations/SKILL.md", "Presentations")
            .unwrap()
            .name,
        "presentations"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "Review").unwrap().name,
        "review"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "re_view").unwrap().name,
        "re-view"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "my cool skill")
            .unwrap()
            .name,
        "my-cool-skill"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "tool-v1.2")
            .unwrap()
            .name,
        "tool-v1-2"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "-review-")
            .unwrap()
            .name,
        "review"
    );
    assert_eq!(
        parse_named("/skills/review/SKILL.md", "").unwrap().name,
        "review"
    );
}

#[test]
fn invalid_frontmatter_name_falls_back_to_directory() {
    assert_eq!(
        parse_named("/skills/validdir/SKILL.md", "日本語")
            .unwrap()
            .name,
        "validdir"
    );
    assert_eq!(
        parse_named("/skills/validdir/SKILL.md", &"a".repeat(65))
            .unwrap()
            .name,
        "validdir"
    );
}

#[test]
fn missing_name_normalizes_directory() {
    let parsed = parse_skill(
        Path::new("/skills/My_Skill/SKILL.md"),
        "---\ndescription: Review code.\n---\nBody.\n",
    )
    .unwrap();
    assert_eq!(parsed.name, "my-skill");
}

#[test]
fn both_candidates_invalid_keeps_raw_in_error() {
    let err = parse_named("/skills/スライド/SKILL.md", "日本語").unwrap_err();
    let message = err.to_string();
    assert!(
        matches!(err, SkillError::InvalidName(_)),
        "{err:?}"
    );
    assert!(message.contains("日本語"), "{message}");
    assert!(!message.contains("invalid skill name ''"), "{message}");
}

#[test]
fn too_long_name_and_invalid_directory_is_rejected() {
    let too_long = "a".repeat(65);
    let err = parse_named("/skills/スライド/SKILL.md", &too_long).unwrap_err();
    assert!(matches!(err, SkillError::InvalidName(_)), "{err:?}");
    assert!(err.to_string().contains(&too_long), "{err}");
}
```

保留现有 `missing_name_uses_parent_directory`（`code-review` 规范化后仍是自身）。

把 `crates/skills/tests/discovery.rs` 的 `empty_description_and_illegal_name_are_diagnostics` 里：

```rust
    let illegal = skills.join("Illegal").join("SKILL.md");
```

改成（`Illegal` 会变成合法 `illegal`，不再能当 InvalidName 夹具）：

```rust
    let illegal = skills.join("日本語").join("SKILL.md");
```

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p skills --test parse title_case_and_underscores_become_slugs
```

Expected: FAIL，`Presentations` 仍走今日 `InvalidName`。

- [ ] **Step 3: 实现选名**

在 `parse.rs` 用下面替换 frontmatter 里对 `name` 的处理（`if mapping_get(..., "name")` 整段）以及后面的 `let name = match name` 和 `fallback_name`：

frontmatter 循环内：

```rust
        let mut raw_name = None;
        if mapping_get(&mapping, "name").is_some() {
            let value = optional_string(&mapping, "name")?.unwrap_or_default();
            if !value.is_empty() {
                raw_name = Some(value);
            }
        }
```

注意：`raw_name` 必须在 `if let Some(yaml)` **之外**声明（`let mut raw_name = None;` 放在 frontmatter 处理之前，与 `name` 变量同级），然后删掉原来的 `let mut name = None`。frontmatter 块结束后：

```rust
    let name = select_skill_name(raw_name.as_deref(), path)?;
```

删除 `validate_name` 与 `fallback_name`，换成：

```rust
fn select_skill_name(frontmatter: Option<&str>, path: &Path) -> Result<String, SkillError> {
    let dir_raw = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str());
    for raw in [frontmatter, dir_raw].into_iter().flatten() {
        let normalized = normalize_skill_name(raw);
        if is_valid_skill_name(&normalized) {
            return Ok(normalized);
        }
    }
    if frontmatter.is_none() && dir_raw.is_none() {
        return Err(SkillError::InvalidName(
            "skill name is missing and path has no directory".into(),
        ));
    }
    let raw = frontmatter.or(dir_raw).unwrap_or("");
    Err(SkillError::InvalidName(format!(
        "invalid skill name '{raw}'"
    )))
}
```

`is_valid_skill_name` 保持原实现，只检验规范化后的字符串。

- [ ] **Step 4: 跑测试确认通过**

Run:

```bash
cargo test -p skills --test parse
cargo test -p skills --test discovery empty_description_and_illegal_name_are_diagnostics
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/skills/src/parse.rs crates/skills/tests/parse.rs crates/skills/tests/discovery.rs
git commit -m "$(cat <<'EOF'
fix(skills): slugify SKILL.md names and fall back to directory

Title Case and underscored frontmatter names become kebab-case.
Invalid slugs try the parent directory before InvalidName.
EOF
)"
```

---

### Task 3: catalog 查找与 disabled

**Files:**
- Modify: `crates/skills/src/catalog.rs`
- Modify: `crates/skills/src/discovery.rs`
- Test: `crates/skills/src/catalog.rs` 的 `#[cfg(test)]`
- Test: `crates/skills/tests/discovery.rs`

**Interfaces:**
- Consumes: `crate::parse::normalize_skill_name`（catalog.rs 用 `use crate::parse::normalize_skill_name`；discovery 同样）
- Produces: `get` / `resolve` / `user_invocable` / `with_skill_enabled` 对查询串规范化；`disabled = ["Presentations"]` 关掉规范名 `presentations`

- [ ] **Step 1: 写失败测试**

在 `crates/skills/src/catalog.rs` 测试模块追加：

```rust
    #[test]
    fn lookup_normalizes_query() {
        let mut catalog = SkillCatalog::default();
        catalog.skills.insert(
            "presentations".into(),
            info("presentations", "slides", true, false),
        );
        assert_eq!(
            catalog.get("Presentations").map(|s| s.name.as_str()),
            Some("presentations")
        );
        assert!(catalog.resolve("Presentations").is_ok());
        assert!(catalog.user_invocable("Presentations").is_some());
        let off = catalog.with_skill_enabled("Presentations", false);
        assert!(!off.get("presentations").unwrap().enabled);
        assert!(matches!(
            catalog.resolve("!!!"),
            Err(SkillError::NotFound(name)) if name == "!!!"
        ));
        assert!(catalog.get("!!!").is_none());
    }

    #[test]
    fn resolve_disabled_uses_canonical_name() {
        let mut catalog = SkillCatalog::default();
        let mut skill = info("presentations", "slides", false, false);
        skill.enabled = false;
        catalog
            .skills
            .insert("presentations".into(), skill);
        assert!(matches!(
            catalog.resolve("Presentations"),
            Err(SkillError::Disabled(name)) if name == "presentations"
        ));
    }
```

注意：现有 `info()` 总是 `enabled: true`。`resolve_disabled` 必须在 insert 前把 `enabled` 设为 `false`（上面已写）。

在 `crates/skills/tests/discovery.rs` 追加：

```rust
#[test]
fn title_case_name_is_cataloged_as_slug() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_named_skill(
        &repo.join(".nanobuild").join("skills"),
        "presentations",
        "Presentations",
        "slides",
    );
    let catalog = discover(
        &roots_for(&repo, Some(&repo), None, None),
        &SkillsConfig {
            disabled: vec!["Presentations".into()],
            ..SkillsConfig::default()
        },
    )
    .unwrap();
    let skill = catalog.get("presentations").expect("slug in catalog");
    assert_eq!(skill.name, "presentations");
    assert!(!skill.enabled);
    assert!(matches!(
        catalog.resolve("Presentations"),
        Err(SkillError::Disabled(_))
    ));
    assert!(catalog.diagnostics().is_empty(), "{:?}", catalog.diagnostics());
}
```

`write_named_skill` 已在该文件存在。YAML 是 `name: Presentations`（无引号）；serde 会读成字符串。

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p skills lookup_normalizes_query
cargo test -p skills --test discovery title_case_name_is_cataloged_as_slug
```

Expected: `lookup_normalizes_query` FAIL（`get("Presentations")` 为 `None`）。discovery 测试在 T2 之后可能已经能把 skill 放进 catalog，但 `disabled = ["Presentations"]` 还关不掉 `presentations`，`enabled` 仍为 true。

- [ ] **Step 3: 实现查找与 disabled**

`catalog.rs` 增加 `use crate::parse::normalize_skill_name;`，替换：

```rust
    pub fn resolve(&self, name: &str) -> Result<&SkillInfo, SkillError> {
        let key = normalize_skill_name(name);
        if key.is_empty() {
            return Err(SkillError::NotFound(name.to_string()));
        }
        match self.skills.get(&key) {
            Some(skill) if skill.enabled => Ok(skill),
            Some(_) => Err(SkillError::Disabled(key)),
            None => Err(SkillError::NotFound(key)),
        }
    }

    pub fn get(&self, name: &str) -> Option<&SkillInfo> {
        let key = normalize_skill_name(name);
        if key.is_empty() {
            return None;
        }
        self.skills.get(&key)
    }

    pub fn with_skill_enabled(&self, name: &str, enabled: bool) -> Self {
        let mut next = self.clone();
        let key = normalize_skill_name(name);
        if key.is_empty() {
            return next;
        }
        if let Some(skill) = next.skills.get_mut(&key) {
            skill.enabled = enabled;
        }
        next
    }
```

`user_invocable` 已调用 `get`，不必再改。

`discovery.rs` 增加 `use crate::parse::normalize_skill_name;`，把 `resolve_catalog` 里：

```rust
    let disabled: HashSet<&str> = disabled.iter().map(String::as_str).collect();
    let mut skills = BTreeMap::new();
    for (name, mut candidate) in winners {
        if disabled.contains(name.as_str()) {
```

改成：

```rust
    let disabled: HashSet<String> = disabled
        .iter()
        .map(|name| normalize_skill_name(name))
        .filter(|name| !name.is_empty())
        .collect();
    let mut skills = BTreeMap::new();
    for (name, mut candidate) in winners {
        if disabled.contains(&name) {
```

- [ ] **Step 4: 跑测试确认通过**

Run:

```bash
cargo test -p skills
```

Expected: PASS（crate 全部测试，含 load / template）。

- [ ] **Step 5: Commit**

```bash
git add crates/skills/src/catalog.rs crates/skills/src/discovery.rs crates/skills/tests/discovery.rs
git commit -m "$(cat <<'EOF'
fix(skills): normalize skill lookup and disabled names

Catalog get/resolve and [skills].disabled match Title Case queries
to kebab-case keys.
EOF
)"
```

---

### Task 4: slash 缓存查找与 disabled 写盘

**Files:**
- Modify: `crates/nanobuild/src/session_ui.rs`
- Modify: `crates/nanobuild/src/config.rs`
- Test: `crates/nanobuild/src/session_ui.rs` 的 `#[cfg(test)]`
- Test: `crates/nanobuild/tests/cli_config.rs`

**Interfaces:**
- Consumes: `skills::normalize_skill_name`
- Produces: `/Presentations` 命中缓存里的 `presentations`；`write_skills_disabled` 写入规范名，enable 时能删掉原文 `Presentations`

- [ ] **Step 1: 写失败测试**

在 `session_ui.rs` 测试模块（`sample_skill` 附近）追加：

```rust
    #[test]
    fn preview_and_unknown_slash_normalize_skill_query() {
        let mut skill = sample_skill();
        skill.name = "presentations".into();
        let skills = vec![skill];
        assert_eq!(preview_skill_invoke(&skills, "Presentations"), Ok(()));
        let (name, args) = unknown_skill_parts("/Presentations extra").unwrap();
        assert_eq!(name, "Presentations");
        assert_eq!(args, "extra");
        assert!(
            cached_skill(&skills, &name).is_some(),
            "/Presentations must hit presentations in the cache"
        );
        assert!(cached_skill(&skills, "!!!").is_none());
    }
```

在 `crates/nanobuild/tests/cli_config.rs` 追加：

```rust
#[test]
fn write_skills_disabled_normalizes_and_matches_title_case() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[skills]\ndisabled = [\"Presentations\"]\n").unwrap();
    write_skills_disabled(&path, "presentations", true).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("Presentations"), "{text}");
    write_skills_disabled(&path, "Presentations", false).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"presentations\""), "{text}");
    assert!(!text.contains("\"Presentations\""), "{text}");
}
```

- [ ] **Step 2: 跑测试确认失败**

Run:

```bash
cargo test -p nanobuild preview_and_unknown_slash_normalize_skill_query
cargo test -p nanobuild --test cli_config write_skills_disabled_normalizes_and_matches_title_case
```

Expected: 前者 FAIL（`cached_skill` 未定义，或 `preview_skill_invoke` 对 `Presentations` 返回 `unknown skill`）；后者 FAIL（`Presentations` 仍留在 disabled 数组里）。

- [ ] **Step 3: 实现**

在 `session_ui.rs` 的 `unknown_skill_parts` 上方加入：

```rust
fn cached_skill<'a>(skills: &'a [SkillInfo], query: &str) -> Option<&'a SkillInfo> {
    let key = skills::normalize_skill_name(query);
    if key.is_empty() {
        None
    } else {
        skills.iter().find(|skill| skill.name == key)
    }
}

fn cached_skill_mut<'a>(skills: &'a mut [SkillInfo], query: &str) -> Option<&'a mut SkillInfo> {
    let key = skills::normalize_skill_name(query);
    if key.is_empty() {
        None
    } else {
        skills.iter_mut().find(|skill| skill.name == key)
    }
}
```

替换 `preview_skill_invoke`：

```rust
fn preview_skill_invoke(skills: &[SkillInfo], name: &str) -> Result<(), &'static str> {
    match cached_skill(skills, name) {
        Some(s) if s.enabled && s.user_invocable => Ok(()),
        Some(s) if !s.enabled => Err("skill is disabled"),
        Some(_) => Err("skill is not user-invocable"),
        None => Err("unknown skill"),
    }
}
```

`Unknown` 分支里：

```rust
                if skills_cache.iter().any(|skill| skill.name == name) {
```

改成：

```rust
                if cached_skill(skills_cache, &name).is_some() {
```

`toggle_skill_enabled` 里两处 `skills_cache.iter().find(|skill| skill.name == name)` / `iter_mut().find` 改成 `cached_skill` / `cached_skill_mut`。写入配置前把名字收成规范名：

```rust
    let canonical = {
        let key = skills::normalize_skill_name(&name);
        if key.is_empty() {
            name.clone()
        } else {
            key
        }
    };
    let enabled = cached_skill(skills_cache, &canonical)
        .map(|skill| skill.enabled)
        .unwrap_or(true);
    if let Err(err) = write_skills_disabled(path, &canonical, !enabled) {
```

后面 `cached_skill_mut(skills_cache, &canonical)` 打标；`submit_set_skill_enabled` 也传 `canonical`（在现有 `handle.submit_set_skill_enabled(name, !enabled)` 处改用 `canonical.clone()`）。

`try_invoke_skill` 在 preview 成功后，把提交给 actor 的 `name` 也换成规范名，避免会话层再做一次原文精确匹配：

```rust
        Ok(()) => {
            overlays.close(view);
            let canonical = skills::normalize_skill_name(&name);
            let invoke_name = if canonical.is_empty() {
                name
            } else {
                canonical
            };
            submit_skill_turn(handle, queue, view, invoke_name, args, original_input);
        }
```

`original_input` 仍是用户打的 `/Presentations`。

`config.rs` 的 `write_skills_disabled`：在改数组前

```rust
    let key = {
        let normalized = skills::normalize_skill_name(name);
        if normalized.is_empty() {
            name.to_string()
        } else {
            normalized
        }
    };
```

`enabled` 分支：

```rust
        arr.retain(|v| {
            v.as_str()
                .map(|entry| skills::normalize_skill_name(entry) != key)
                .unwrap_or(true)
        });
```

禁用分支：若已有条目规范化后等于 `key` 则不 push；否则 `arr.push(key.as_str())`。

`config.rs` 已能用 `skills` 依赖（nanobuild Cargo.toml 已有 `skills = { path = "../skills" }`）。若文件顶部没有 `use skills::normalize_skill_name;`，可直接写 `skills::normalize_skill_name`，与 `session_ui` 一致。

- [ ] **Step 4: 跑测试确认通过**

Run:

```bash
cargo test -p nanobuild preview_and_unknown_slash_normalize_skill_query
cargo test -p nanobuild --test cli_config write_skills_disabled
cargo test -p nanobuild skills_overlay
```

Expected: PASS。`skills_overlay` 过滤现有叠层测试，防止 toggle 回归。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/session_ui.rs crates/nanobuild/src/config.rs crates/nanobuild/tests/cli_config.rs
git commit -m "$(cat <<'EOF'
fix(tui): match Title Case skill slashes to catalog slugs

/Presentations hits presentations; disabled config writes and
matches the canonical kebab-case name.
EOF
)"
```

---

### Task 5: 夹具与文档

**Files:**
- Modify: `crates/nanobuild/src/extensions_ui.rs`（`skills_fallback_truncates_description_and_labels_diagnostics`）
- Modify: `docs/superpowers/specs/2026-09-11-tui-mcps-skills-overlay-design.md` §4.2 示例
- Modify: `docs/superpowers/specs/2026-09-14-skill-name-normalize-design.md` 状态行
- Modify: `README.md`、`README.zh-CN.md` 的 `name` 行
- Modify（若仍含该夹具）: `docs/superpowers/plans/2026-09-11-tui-mcps-skills-overlay.md`

**Interfaces:**
- Consumes: T2 的 InvalidName 文案规则
- Produces: 文档与展示夹具不再把 `Presentations` 当作无效名

- [ ] **Step 1: 改夹具并跑展示测试**

`extensions_ui.rs` 里诊断样本改为两边都非法的路径：

```rust
        let diag = SkillDiagnostic {
            path: PathBuf::from("/Users/me/.agents/skills/日本語/SKILL.md"),
            kind: SkillDiagnosticKind::InvalidName,
            message: "invalid skill name '日本語'".into(),
        };
```

断言仍检查 `invalid name`、不含 `InvalidName`。

叠层规格 §4.2 把：

```text
   presentations    invalid name  invalid skill name 'Presentations'
```

换成：

```text
   日本語           invalid name  invalid skill name '日本語'
```

README.md：

```
| `name` | parent directory | Slugified then checked: `1..=64` chars of `[a-z0-9-]`, not starting or ending with `-`. ASCII is lowercased; spaces/underscores/other non `[a-z0-9]` become hyphens. Missing or invalid `name` uses the parent directory (also slugified). |
```

README.zh-CN.md：

```
| `name` | 父目录名 | 先规范化再校验：`1..=64` 个 `[a-z0-9-]`，首尾不能是 `-`。ASCII 转小写；空格/下划线/其它非 `[a-z0-9]` 变成连字符。缺省或规范化后非法时用父目录名（同样规范化）。 |
```

把 `2026-09-14-skill-name-normalize-design.md` 状态从 `待审核` 改为 `已批准，实施中`。

若 `docs/superpowers/plans/2026-09-11-tui-mcps-skills-overlay.md` 仍有 `invalid skill name 'Presentations'`，同样改成 `日本語` 夹具，避免后续按旧计划回归。

Run:

```bash
cargo test -p nanobuild skills_fallback_truncates_description_and_labels_diagnostics
```

Expected: PASS。

- [ ] **Step 2: 全量相关测试**

Run:

```bash
cargo test -p skills
cargo test -p nanobuild --test cli_config
cargo test -p nanobuild preview_and_unknown_slash_normalize_skill_query
cargo test -p nanobuild skills_overlay
cargo test -p nanobuild skills_fallback
```

Expected: PASS。

- [ ] **Step 3: Commit**

```bash
git add crates/nanobuild/src/extensions_ui.rs \
  docs/superpowers/specs/2026-09-11-tui-mcps-skills-overlay-design.md \
  docs/superpowers/specs/2026-09-14-skill-name-normalize-design.md \
  README.md README.zh-CN.md
```

若改了 overlay 计划，一并 `git add` 该文件。不要 `git add .`。

```bash
git commit -m "$(cat <<'EOF'
docs: describe skill name slugify and drop Presentations invalid fixture
EOF
)"
```

---

## 计划自检

**Spec 覆盖：**

| 规格条款 | 任务 |
| --- | --- |
| Grok `normalize_skill_name` | T1 |
| 解析候选 A→B、原文错误 | T2 |
| `Presentations` → catalog `presentations` | T2 + T3 |
| `get`/`resolve`/`user_invocable`/`with_skill_enabled` | T3 |
| `disabled = ["Presentations"]` | T3 |
| `session_ui` 缓存 `/Presentations` | T4 |
| 写入 disabled 为规范名 | T4 |
| 叠层/README/夹具 | T5 |
| 不报改写诊断、不改 MCP 名 | 无对应代码（T2 成功路径不 push diagnostic） |

**会断的旧测试（已写入任务，禁止漏改）：**

- `parse.rs` `invalid_name_is_rejected`（T2 删除）
- `discovery.rs` `empty_description_and_illegal_name_are_diagnostics` 的目录 `Illegal`（T2 改为 `日本語`）
- `extensions_ui` Presentations InvalidName 夹具（T5）
