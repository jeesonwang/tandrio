# Skills

A skill is a directory that contains `SKILL.md`. Tandrio discovers them at session start and on `/skills reload`. It does **not** download skills; you place directories on disk.

Discovery order (closer wins; at the same layer `.tandrio/skills` wins over `.agents/skills`):

1. From the session cwd up through each ancestor to the git root (cwd only if there is no git root): `.tandrio/skills`, then `.agents/skills`
2. `$TANDRIO_HOME/skills` (or `~/.tandrio/skills` when `TANDRIO_HOME` is unset)
3. `~/.agents/skills`
4. `[skills].paths`, in the order written

Explicit `paths` are relative to the directory that contains `config.toml`; `~/` expands to home. You can point at a skills root or at a single `SKILL.md`. Directory walks do not follow symlinks; an explicit root is canonicalized first.

```toml
# ~/.tandrio/config.toml
[skills]
enabled = true
paths = ["~/team-skills", "/absolute/path/special/SKILL.md"]
ignore = ["/absolute/path/team-skills/legacy"]
disabled = ["deploy"]
```

| Field | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | `false` skips discovery: no catalog, no `load_skill`, slash names stay unknown. |
| `paths` | empty | Extra roots after the automatic ones. |
| `ignore` | empty | Canonical path-prefix filter **before** the name contest. An ignored winner can fall back to a farther skill of the same name. |
| `disabled` | empty | Keep the winning name in the list, but reject both user slash and `load_skill`. No fallback. |

Create a skill:

```text
~/.tandrio/skills/review/SKILL.md
# or, in a repo:
.tandrio/skills/review/SKILL.md
```

```markdown
---
name: review
description: Review the current diff for bugs and missing tests.
user-invocable: true
disable-model-invocation: false
---
Read the diff in $ARGUMENTS.
Use ${SKILL_DIR}/references/checklist.md if it exists.
```

| Frontmatter | Default | Meaning |
| --- | --- | --- |
| `name` | parent directory | Slugified then checked: `1..=64` chars of `[a-z0-9-]`, not starting or ending with `-`. ASCII is lowercased; spaces/underscores/other non `[a-z0-9]` become hyphens. Missing or invalid `name` uses the parent directory (also slugified). |
| `description` | first non-heading paragraph | Required in practice; empty body/description is invalid. Truncated to 512 Unicode characters. |
| `user-invocable` | `true` | Whether `/skills <name>` and `/<name>` work. |
| `disable-model-invocation` | `false` | `true` hides it from the model catalog and from `load_skill`. |
| `argument-hint` | unset | Display-only hint. |

`allowed-tools`, `model`, `effort`, `context`, `agent`, `hooks`, and frontmatter `paths` are reported as unused and never grant tools, change models, or execute.

`/skills` lists name, description, source, and diagnostics; disabled skills show `[disabled]`, enabled skills draw no badge; it does not start a model turn. `/skills reload` rescans when idle and atomically adds or removes `load_skill` as model-invocable entries go 0↔N; a running turn returns `busy`. `/skills <name> [args]` is the explicit invoke path (use this for a skill named `help`). `/<name> [args]` works only after built-in commands miss, and only if that name is user-invocable. `/help` is always help. Space in the skills overlay writes `[skills].disabled`.

`$ARGUMENTS` is replaced once with the invoke args. `${SKILL_DIR}` is replaced with the canonical skill directory. There is no command substitution and no `$ARGUMENTS[n]` expansion. Loading reads only that `SKILL.md` through the existing Read policy (explicit Deny still wins; Ask still prompts). Scripts and reference files are not auto-run; later `read_file` / `bash` / MCP calls use the normal permission path.

Tandrio lists skill names and descriptions only when the agent can call `load_skill` and the listing fits within 64 KiB. If the listing exceeds that budget, Tandrio omits the catalog and loader. Users can still check diagnostics with `/skills`.

In a session:

| Command | Effect |
| --- | --- |
| `/skills` | List name, description, source, and diagnostics; disabled skills show `[disabled]`, enabled skills draw no badge. No model turn. |
| `/skills reload` | Rescan when idle. A running turn returns `busy`. |
| `/skills <name> [args]` | Explicit invoke (use this when the name collides with a builtin such as `help`). |
| `/<name> [args]` | Works only after builtin slash commands miss, and only if the skill is user-invocable. `/help` is always help. |

`/clear` rediscovers the catalog. `/resume` uses the current catalog for new loads and does not rewrite skill bodies already in history. After `/compact` drops an old body, the model can `load_skill` again.

Limits: max depth 8, 10 000 directory entries per root, 256 KiB per `SKILL.md`, 256 skills in the catalog, 64 KiB catalog listing (oversize disables the model catalog, not user slash). No marketplace, file watcher, or bundled/plugin skills.
