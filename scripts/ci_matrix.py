"""Select Rust test shards for GitHub Actions from workspace path dependencies."""

import json
import os
from pathlib import Path
import subprocess


SHARDS = {
    "core": ("protocol", "skills", "tools", "sampler", "mcp", "chat"),
    "shell": ("agent", "shell"),
    "acp": ("acp",),
    "app": ("tandrio",),
}


def changed_paths(event, payload):
    if event == "push":
        base, head = payload["before"], payload["after"]
        if not base.strip("0"):
            return []
        revisions = [base, head]
    elif event == "pull_request":
        pr = payload["pull_request"]
        revisions = [pr["base"]["sha"] + "..." + pr["head"]["sha"]]
    else:
        return []
    # A move across crates affects both owners. Preserve even non-UTF-8 filenames.
    raw = subprocess.check_output(
        ["git", "diff", "--name-only", "--no-renames", "-z", *revisions, "--"]
    )
    return [os.fsdecode(path) for path in raw.split(b"\0") if path]


def workspace_metadata():
    return json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    ))


def select_shards(paths, metadata):
    packages = {pkg["name"]: pkg for pkg in metadata["packages"]}
    expected = {pkg for members in SHARDS.values() for pkg in members}
    if packages.keys() != expected:
        raise ValueError("Update SHARDS to match Cargo workspace members")

    root = Path(metadata["workspace_root"])
    owners = {
        Path(pkg["manifest_path"]).parent.relative_to(root): name
        for name, pkg in packages.items()
    }
    affected = set()
    for path in paths:
        if path.startswith("docs/") or path in ("README.md", "README.zh-CN.md"):
            continue
        owner = next((owners[parent] for parent in Path(path).parents if parent in owners), None)
        if not owner or path.endswith("/Cargo.toml"):
            return list(SHARDS), "Shared input or unknown path"
        affected.add(owner)
    if not affected:
        return list(SHARDS), "Full run or no usable diff"

    # Include all reverse dependencies, even dev/build and platform-specific edges.
    pending = list(affected)
    while pending:
        changed = pending.pop()
        for name, pkg in packages.items():
            if name not in affected and any(
                dep.get("path") and dep["name"] == changed for dep in pkg["dependencies"]
            ):
                affected.add(name)
                pending.append(name)
    selected = [shard for shard, members in SHARDS.items() if affected.intersection(members)]
    return selected, "Affected packages: " + ", ".join(sorted(affected))


def plan():
    try:
        event = os.environ["GITHUB_EVENT_NAME"]
        payload = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
        paths = changed_paths(event, payload)
    except (KeyError, OSError, ValueError, subprocess.CalledProcessError):
        print("::warning::Could not determine changed files. Running all shards.")
        paths = []

    try:
        selected, reason = select_shards(paths, workspace_metadata())
    except (KeyError, OSError, ValueError, subprocess.CalledProcessError):
        # A new workspace member must never silently drop out of the test matrix.
        print("::warning::Check Cargo metadata and SHARDS. Testing the entire workspace.")
        return [{"name": "workspace", "packages": "--workspace"}], "Workspace fallback"

    return [
        {"name": name, "packages": " ".join("-p " + pkg for pkg in SHARDS[name])}
        for name in selected
    ], reason


def main():
    matrix, reason = plan()
    selected = [entry["name"] for entry in matrix]
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print("shards=" + json.dumps(matrix), file=output)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
        print("### Rust tests on Linux and macOS\n", file=summary)
        print(f"{reason}\n\nSelected shards: {', '.join(selected)}", file=summary)


if __name__ == "__main__":
    main()
