"""Plan per-OS Rust tests from the Git diff and Cargo dependency graph."""

from collections import defaultdict
import json
import os
from pathlib import Path
import re
import subprocess
import tomllib


SHARDS = {
    "core": ("protocol", "skills", "tools", "sampler", "mcp", "chat"),
    "shell": ("agent", "shell"),
    "acp": ("acp",),
    "app": ("tandrio",),
}
FULL = list(SHARDS)
# include_str! inputs that Cargo's package dependency graph cannot describe.
EXTRA_CONSUMERS = {
    "Cargo.lock": {"acp"},
    "crates/tandrio/tests/fixtures/fork-2e2d3051.json": {"shell"},
}
PLATFORM_PATH = re.compile(
    r"(^|[./_-])(macos|apple|darwin|unix|linux|windows|win32|platform|os)([./_-]|$)", re.I
)
PLATFORM_SUFFIXES = {
    ".c", ".h", ".cc", ".cpp", ".hpp", ".m", ".mm", ".swift", ".plist",
    ".sh", ".bash", ".zsh", ".fish", ".py", ".pl", ".rb", ".ps1", ".cmd", ".bat",
}
PLATFORM_CODE = (
    r"target_(os|family|vendor|arch|env|feature)|"
    # Match platform names in grouped imports, cfg and Tokio paths, not slice.windows().
    r"(^|[^[:alnum:]_.])(unix|windows)([^[:alnum:]_]|$)|"
    r"(std|tokio)::os::|env::consts::(OS|ARCH|FAMILY)|libc::|extern \"C\"|CARGO_CFG_TARGET_|"
    r"objc2|core_foundation|darwin|macos"
)
MODULE = re.compile(
    r"(?P<attrs>(?:#\s*\[[^\]]*\]\s*(?://[^\n]*\n\s*)*)+)"
    r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>\w+)\s*;"
)
READ_ERRORS = (KeyError, OSError, ValueError, TypeError, subprocess.CalledProcessError)


def revisions(event, payload):
    if event == "push" and payload["before"].strip("0"):
        return payload["before"], payload["after"]
    if event == "pull_request":
        pr = payload["pull_request"]
        base, head = pr["base"]["sha"], pr["head"]["sha"]
        # Use the same tree as cargo metadata and the test jobs. The PR's fork
        # point can predate consumers added to the target branch.
        checkout, *parents = subprocess.check_output(
            ["git", "rev-list", "-1", "--parents", "HEAD"], text=True
        ).split()
        if checkout == head:
            subprocess.run(["git", "merge-base", "--is-ancestor", base, head], check=True)
        elif parents != [base, head]:
            raise ValueError("Checkout does not match the PR merge")
        return base, checkout
    return None


def changed_paths(base, head):
    # A move across crates affects both owners. Preserve even non-UTF-8 filenames.
    raw = subprocess.check_output(
        ["git", "diff", "--name-only", "--no-renames", "-z", base, head, "--"]
    )
    return [os.fsdecode(path) for path in raw.split(b"\0") if path]


def workspace_metadata():
    return json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    ))


def read_toml(revision, path):
    raw = subprocess.check_output(["git", "show", f"{revision}:{path}"])
    return tomllib.loads(raw.decode())


def changed_keys(before, after):
    return {key for key in before.keys() | after.keys() if before.get(key) != after.get(key)}


def dependency_features(dependencies):
    """Cargo can change target-specific feature activation without touching the lock."""
    flags = {"features", "default-features", "default_features", "optional"}
    return {
        (name, key): spec[key]
        for name, spec in dependencies.items() if isinstance(spec, dict)
        for key in flags.intersection(spec)
    }


def dependents(changed, reverse):
    affected = set(changed)
    pending = list(affected)
    while pending:
        for name in reverse.get(pending.pop(), ()):
            if name not in affected:
                affected.add(name)
                pending.append(name)
    return affected


def lock_changes(before, after, members):
    # A lock entry may disappear, so walk the union of the old and new graphs.
    # Group ambiguous versions by name on edges to err towards extra coverage.
    reverse = defaultdict(set)

    def entries(lock):
        if lock.keys() != {"version", "package"} or lock["version"] not in (3, 4):
            raise ValueError("Unknown lockfile format")
        result = {}
        for pkg in lock["package"]:
            name = pkg["name"]
            result[name, pkg["version"], pkg.get("source")] = pkg
            for dep in pkg.get("dependencies", []):
                reverse[dep.split(" ", 1)[0]].add(name)
        return result

    changed = changed_keys(entries(before), entries(after))
    if before["version"] != after["version"] or not changed:
        raise ValueError("Unclassified lockfile change")
    # Cargo.lock has no cfg on edges, and --no-deps metadata only exposes
    # direct targets. An external package can be macOS-only several hops down.
    external = any(source is not None or name not in members for name, _, source in changed)
    return dependents({name for name, _, _ in changed}, reverse), external


def gated_modules(sources, base, head):
    """Find out-of-line modules whose platform guard lives in another file."""
    changed = {Path(path) for path in sources}
    directories = {parent for path in changed for parent in path.parents}
    # Only read possible module declarations in the changed crates. Include the
    # old tree for removals and moves, just as for the source scan below.
    roots = {str(Path(*path.parts[:2])) for path in changed}
    matches = subprocess.run([
        "git", "--literal-pathspecs", "grep", "-lzE", "--all-match",
        "-e", r"mod[[:space:]]+[[:alnum:]_]+[[:space:]]*;",
        "-e", "target_|unix|windows", base, head, "--", *sorted(roots),
    ], stdout=subprocess.PIPE)
    if matches.returncode == 1:
        return False
    matches.check_returncode()
    for entry in matches.stdout.split(b"\0"):
        if not entry.endswith(b".rs"):
            continue
        parent = Path(os.fsdecode(entry.split(b":", 1)[1]))
        code = subprocess.check_output(["git", "show", os.fsdecode(entry)]).decode()
        for declaration in MODULE.finditer(code):
            attrs = declaration["attrs"]
            if not re.search(r"cfg(?:_attr)?\s*\([^]]*(?:target_|\bunix\b|\bwindows\b)", attrs):
                continue
            explicit = re.search(r'\bpath\s*=\s*"([^"]+)"', attrs)
            if explicit:
                children = [Path(os.path.normpath(parent.parent / explicit[1]))]
            else:
                # Crate roots and mod.rs resolve siblings; foo.rs owns foo/*.
                children = [folder / (declaration["name"] + ".rs")
                            for folder in (parent.parent, parent.with_suffix(""))]
            for child in children:
                subtree = child.parent if child.name == "mod.rs" else child.with_suffix("")
                if child in changed or subtree in directories:
                    return True
    return False


def platform_sources(paths, base, head):
    for path in paths:
        p = Path(path)
        if PLATFORM_PATH.search(path) or p.name == "build.rs" or p.suffix.lower() in PLATFORM_SUFFIXES:
            return True
        # Test harnesses also execute helpers without a file extension.
        if "tests" in p.parts and not p.suffix:
            return True
    # Check whole files on both sides: a changed line may be inside an unchanged
    # cfg block, or the PR may have deleted the platform implementation entirely.
    sources = [p for p in paths if p.endswith(".rs")]
    if not sources:
        return False
    result = subprocess.run([
        "git", "--literal-pathspecs", "grep", "-qEi", PLATFORM_CODE,
        base, head, "--", *sources,
    ])
    if result.returncode == 1:  # git grep exits 1 only for a clean non-match.
        return gated_modules(sources, base, head)
    result.check_returncode()
    return True


def select_shards(paths, metadata, base, head, is_pr):
    packages = {pkg["name"]: pkg for pkg in metadata["packages"]}
    root = Path(metadata["workspace_root"])
    owners = {
        Path(pkg["manifest_path"]).parent.relative_to(root): name
        for name, pkg in packages.items()
    }
    affected = set()
    platform = False
    workspace_deps = set()
    locked = set()
    sources = []
    for path in paths:
        if path.startswith("docs/") or path in ("README.md", "README.zh-CN.md", "AGENTS.md"):
            continue
        affected.update(EXTRA_CONSUMERS.get(path, ()))
        if path == "Cargo.lock":
            locked, external = lock_changes(read_toml(base, path), read_toml(head, path), packages)
            platform |= external
            if not locked.intersection(packages):
                return FULL, False, "Unmapped lockfile change"
            affected.update(locked.intersection(packages))
            continue
        if path == "Cargo.toml":
            old, new = read_toml(base, path), read_toml(head, path)
            old_deps = old["workspace"].pop("dependencies", {})
            new_deps = new["workspace"].pop("dependencies", {})
            if old != new:
                return FULL, False, "Shared workspace settings changed"
            workspace_deps = changed_keys(old_deps, new_deps)
            platform |= dependency_features(old_deps) != dependency_features(new_deps)
            continue
        owner = next((owners[parent] for parent in Path(path).parents if parent in owners), None)
        if not owner:
            return FULL, False, "Shared input or unknown path"
        affected.add(owner)
        if path.endswith("/Cargo.toml"):
            old, new = read_toml(base, path), read_toml(head, path)
            platform |= any(old.get(key) != new.get(key) for key in ("target", "features"))
            platform |= any(
                dependency_features(old.get(key, {})) != dependency_features(new.get(key, {}))
                for key in ("dependencies", "dev-dependencies", "build-dependencies")
            )
        else:
            sources.append(path)

    # cargo metadata includes normal, build, dev, optional and target dependencies.
    reverse = defaultdict(set)
    unmapped = workspace_deps.copy()
    for name, pkg in packages.items():
        for dep in pkg["dependencies"]:
            if dep.get("path"):
                reverse[dep["name"]].add(name)
            key = dep.get("rename") or dep["name"]
            if key in workspace_deps:
                unmapped.discard(key)
                affected.add(name)
            if dep.get("target") and (key in workspace_deps or dep["name"] in locked):
                platform = True
    if unmapped:
        return FULL, False, "Unmapped workspace dependency"
    if not affected:
        return FULL, False, "Full run or no usable diff"

    affected = dependents(affected, reverse)
    selected = [shard for shard, members in SHARDS.items() if affected.intersection(members)]
    reason = "Affected packages: " + ", ".join(sorted(affected))
    if is_pr and (platform or platform_sources(sources, base, head)):
        return selected, False, reason + " (platform-sensitive change)"
    return selected, is_pr, reason


def plan():
    try:
        metadata = workspace_metadata()
        expected = {pkg for members in SHARDS.values() for pkg in members}
        if {pkg["name"] for pkg in metadata["packages"]} != expected:
            raise ValueError("Update SHARDS to match Cargo workspace members")
    except READ_ERRORS:
        # A new workspace member must never silently drop out of the test matrix.
        print("::warning::Check Cargo metadata and SHARDS. Testing the entire workspace.")
        return ["workspace"], False, "Workspace fallback"

    try:
        event = os.environ["GITHUB_EVENT_NAME"]
        if os.environ.get("GITHUB_REF_TYPE") == "tag" or event not in ("push", "pull_request"):
            return FULL, False, "Full regression"
        payload = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
        refs = revisions(event, payload)
        if not refs:
            return FULL, False, "No base revision"
        return select_shards(changed_paths(*refs), metadata, *refs, event == "pull_request")
    except READ_ERRORS:
        print("::warning::Could not classify changes. Running all shards on both platforms.")
        return FULL, False, "Diff fallback"


def main():
    selected, smoke, reason = plan()
    macos = ["smoke"] if smoke else selected
    packages = {name: " ".join("-p " + pkg for pkg in members) for name, members in SHARDS.items()}
    packages.update(workspace="--workspace", smoke="-p tandrio --test integration")
    matrix = [
        {"os": runner, "name": name, "packages": packages[name]}
        for runner, shards in [("ubuntu-latest", selected), ("macos-15", macos)]
        for name in shards
    ]
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print("shards=" + json.dumps(matrix), file=output)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
        print(f"### Rust tests\n\n{reason}\n", file=summary)
        print(f"- Linux: {', '.join(selected)}\n- macOS: {', '.join(macos)}", file=summary)


if __name__ == "__main__":
    main()
