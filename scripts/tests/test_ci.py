"""Regression tests for Rust CI selection and reporting."""

from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import ci_matrix
import ci_summary


class MatrixTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.git("init", "-q")
        self.event = self.root / "event.json"
        self.output = self.root / "output"
        self.summary = self.root / "summary"
        # Keep this Python-only job independent of rustup and network access.
        dependencies = {"tools": ["skills", "protocol"], "agent": ["tools"],
                        "shell": ["agent", "shell"], "acp": ["shell"], "tandrio": ["acp"]}
        self.metadata = {
            "workspace_root": "/repo",
            "packages": [
                {"name": name, "manifest_path": f"/repo/crates/{name}/Cargo.toml",
                 "dependencies": [{"name": dep, "path": f"/repo/crates/{dep}"}
                                  for dep in dependencies.get(name, [])]}
                for group in ci_matrix.SHARDS.values() for name in group
            ],
        }
        mock = patch.object(ci_matrix, "workspace_metadata", return_value=self.metadata)
        mock.start()
        self.addCleanup(mock.stop)

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.repo), *args]).decode().strip()

    def commit(self, files):
        for name, content in files.items():
            path = self.repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            if content is None:
                path.unlink()
            else:
                path.write_text(content)
        self.git("add", "-A")
        self.git("-c", "user.name=CI", "-c", "user.email=ci@example.org",
                 "commit", "--no-gpg-sign", "-qm", "test")
        return self.git("rev-parse", "HEAD")

    def merge_pr(self, base, head):
        self.git("checkout", "-q", "--detach", base)
        self.git("-c", "user.name=CI", "-c", "user.email=ci@example.org",
                 "merge", "--no-gpg-sign", "--no-edit", "--no-ff", head)

    def run_matrix(self, event, payload, ref_type="branch"):
        self.event.write_text(json.dumps(payload))
        self.output.write_text("")
        with patch.dict(os.environ, GITHUB_EVENT_NAME=event, GITHUB_REF_TYPE=ref_type,
                        GIT_DIR=str(self.repo / ".git"), GIT_WORK_TREE=str(self.repo),
                        GITHUB_EVENT_PATH=str(self.event), GITHUB_OUTPUT=str(self.output),
                        GITHUB_STEP_SUMMARY=str(self.summary)):
            ci_matrix.main()
        key, data = self.output.read_text().strip().split("=", 1)
        self.assertEqual(key, "shards")
        return json.loads(data)

    def assert_jobs(self, matrix, linux, macos=None):
        expected = [("ubuntu-latest", name) for name in linux]
        expected += [("macos-15", name) for name in (linux if macos is None else macos)]
        self.assertCountEqual([(row["os"], row["name"]) for row in matrix], expected)

    def pr(self, base, head):
        return self.run_matrix("pull_request", {
            "pull_request": {"base": {"sha": base}, "head": {"sha": head}}
        })

    def test_full_runs(self):
        for event, payload in [
            ("schedule", {}), ("workflow_dispatch", {}),
            ("push", {"before": "0" * 40, "after": "HEAD"}),
        ]:
            with self.subTest(event=event, payload=payload):
                matrix = self.run_matrix(event, payload)
                self.assert_jobs(matrix, list(ci_matrix.SHARDS))
                self.assertEqual(matrix[-1]["packages"], "-p tandrio")

    def test_unavailable_base_keeps_all_shards(self):
        with patch.object(ci_matrix, "changed_paths", side_effect=subprocess.CalledProcessError(1, "git")), \
                redirect_stdout(io.StringIO()):
            matrix = self.run_matrix("push", {"before": "abc", "after": "def"})
        self.assert_jobs(matrix, list(ci_matrix.SHARDS))

    def test_unmapped_member_tests_entire_workspace(self):
        self.metadata["packages"].append({"name": "new"})
        with redirect_stdout(io.StringIO()):
            matrix = self.run_matrix("schedule", {})
        self.assert_jobs(matrix, ["workspace"])
        self.assertTrue(all(row["packages"] == "--workspace" for row in matrix))

    def test_workspace_dependencies(self):
        for paths, expected in [
            (["crates/tandrio/src/tui/app.rs", "docs/test.md"], ["app"]),
            (["crates/acp/src/lib.rs"], ["acp", "app"]),
            (["crates/agent/templates/prompt.md"], ["shell", "acp", "app"]),
            (["crates/shell/tests/example.rs", "crates/tandrio/src/main.rs"], ["shell", "acp", "app"]),
            (["crates/skills/src/lib.rs"], list(ci_matrix.SHARDS)),
            (["crates/protocol/src/lib.rs"], list(ci_matrix.SHARDS)),
            (["vendor/acp-sdk/lib.rs"], list(ci_matrix.SHARDS)),
            ([".github/workflows/ci.yml"], list(ci_matrix.SHARDS)),
            (["new/file.txt"], list(ci_matrix.SHARDS)),
        ]:
            with self.subTest(paths=paths), patch.object(ci_matrix, "changed_paths", return_value=paths):
                self.assert_jobs(self.run_matrix("push", {"before": "abc", "after": "def"}), expected)

    def test_push_and_pr_ignore_only_known_docs_and_root_agents(self):
        workflow = Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml"
        triggers = workflow.read_text().split("\n  workflow_dispatch:", 1)[0]
        push, pr = triggers.split("\n  pull_request:\n")
        # Keep the exact allowlist: Markdown in crates can be a build input.
        patterns = push.split("    paths-ignore: &docs_only\n", 1)[1].splitlines()
        self.assertCountEqual(patterns, [
            '      - "docs/**"', '      - "README.md"', '      - "README.zh-CN.md"',
            '      - "AGENTS.md"',
        ])
        self.assertEqual(pr.strip(), "paths-ignore: *docs_only")

    def test_root_agents_does_not_change_mixed_push_or_pr_selection(self):
        base = self.commit({"README.md": "base"})
        head = self.commit({"AGENTS.md": "guidelines", "crates/acp/src/lib.rs": "fn run() {}"})
        self.assert_jobs(self.run_matrix("push", {"before": base, "after": head}), ["acp", "app"])
        self.assert_jobs(self.pr(base, head), ["acp", "app"], ["smoke"])

        native = self.commit({"AGENTS.md": None, "crates/acp/src/io.rs": "#[cfg(unix)]\nfn io() {}"})
        self.assert_jobs(self.pr(head, native), ["acp", "app"])

    def test_nested_agents_and_unknown_paths_keep_their_coverage(self):
        # An app change makes an accidentally ignored second path observable.
        for path, expected in [
            ("crates/shell/AGENTS.md", ["shell", "acp", "app"]),
            ("crates/agent/templates/prompt.md", ["shell", "acp", "app"]),
            ("other/AGENTS.md", list(ci_matrix.SHARDS)),
            ("AGENTS.md.bak", list(ci_matrix.SHARDS)),
        ]:
            paths = ["AGENTS.md", "crates/tandrio/src/main.rs", path]
            with self.subTest(path=path), patch.object(ci_matrix, "changed_paths", return_value=paths):
                self.assert_jobs(self.run_matrix("push", {"before": "abc", "after": "def"}), expected)

    def test_app_dependency_and_source_change_also_covers_lock_consumer(self):
        app = next(pkg for pkg in self.metadata["packages"] if pkg["name"] == "tandrio")
        app["dependencies"].append({"name": "icu_properties"})
        lock = ('version=4\n[[package]]\nname="icu_properties"\nversion="2"\n'
                '[[package]]\nname="tandrio"\nversion="1"\n')
        base = self.commit({
            "Cargo.toml": "[workspace.dependencies]\n",
            "crates/tandrio/Cargo.toml": "[dependencies]\n",
            "Cargo.lock": lock,
        })
        head = self.commit({
            "Cargo.toml": '[workspace.dependencies]\nicu_properties="2"\n',
            "crates/tandrio/Cargo.toml": "[dependencies]\nicu_properties.workspace=true\n",
            "Cargo.lock": lock + 'dependencies=["icu_properties"]\n',
            "crates/tandrio/src/tui/app.rs": "fn render() {}",
        })
        self.assert_jobs(self.run_matrix("push", {"before": base, "after": head}), ["acp", "app"])
        self.assert_jobs(self.pr(base, head), ["acp", "app"], ["smoke"])
        self.assert_jobs(self.run_matrix("push", {"before": base, "after": head}, "tag"),
                         list(ci_matrix.SHARDS))

    def test_app_only_lock_change_includes_acp_schema_contract(self):
        lock = 'version=4\n[[package]]\nname="tandrio"\nversion="1"\n'
        base = self.commit({"Cargo.lock": lock})
        head = self.commit({"Cargo.lock": lock.replace('version="1"', 'version="2"')})
        self.assert_jobs(self.pr(base, head), ["acp", "app"], ["smoke"])

    def test_lock_only_transitive_change_and_source_union(self):
        lock = ('version=4\n[[package]]\nname="acp"\nversion="1"\ndependencies=["parent"]\n'
                '[[package]]\nname="parent"\nversion="1"\ndependencies=["leaf 1.0"]\n'
                '[[package]]\nname="leaf"\nversion="1.0"\n')
        base = self.commit({"Cargo.lock": lock})
        head = self.commit({"Cargo.lock": lock.replace("1.0", "1.1")})
        self.assert_jobs(self.run_matrix("push", {"before": base, "after": head}), ["acp", "app"])
        head = self.commit({"crates/chat/src/lib.rs": "fn chat() {}"})
        self.assert_jobs(self.run_matrix("push", {"before": base, "after": head}),
                         ["core", "acp", "app"])

    def test_workspace_feature_change_with_renamed_target_dependency(self):
        acp = next(p for p in self.metadata["packages"] if p["name"] == "acp")
        acp["dependencies"].append({"name": "external", "rename": "alias",
                                    "kind": "build", "target": "cfg(unix)"})
        alias = '[workspace.dependencies.alias]\npackage="external"\nversion="1"\n'
        base = self.commit({"Cargo.toml": alias})
        head = self.commit({"Cargo.toml": alias + 'features=["a"]'})
        self.assert_jobs(self.pr(base, head), ["acp", "app"])

    def test_lock_graph_keeps_consumers_of_removed_packages_and_target_dependencies(self):
        acp = next(pkg for pkg in self.metadata["packages"] if pkg["name"] == "acp")
        acp["dependencies"].append({"name": "native", "target": 'cfg(target_os = "macos")'})
        lock = ('version=4\n[[package]]\nname="acp"\nversion="1"\ndependencies=["native"]\n'
                '[[package]]\nname="native"\nversion="1"\n')
        base = self.commit({"Cargo.lock": lock + 'dependencies=["old"]\n'
                          '[[package]]\nname="old"\nversion="1"\n'})
        head = self.commit({"Cargo.lock": lock})
        self.assert_jobs(self.pr(base, head), ["acp", "app"])

    def test_transitive_lock_change_behind_a_portable_dependency_keeps_macos(self):
        # The platform restriction is inside the external crate, absent from
        # workspace metadata and Cargo.lock.
        acp = next(pkg for pkg in self.metadata["packages"] if pkg["name"] == "acp")
        acp["dependencies"].append({"name": "reqwest", "target": None})
        lock = ('version=4\n[[package]]\nname="acp"\nversion="1"\ndependencies=["reqwest"]\n'
                '[[package]]\nname="reqwest"\nversion="1"\ndependencies=["verifier"]\n'
                '[[package]]\nname="verifier"\nversion="1"\ndependencies=["security-framework"]\n'
                '[[package]]\nname="security-framework"\nversion="3.6.0"\n')
        base = self.commit({"Cargo.lock": lock})
        head = self.commit({"Cargo.lock": lock.replace("3.6.0", "3.7.0")})
        self.assert_jobs(self.pr(base, head), ["acp", "app"])

    def test_member_manifest_includes_dependents_and_detects_target_changes(self):
        path = "crates/shell/Cargo.toml"
        base = self.commit({path: "[dependencies]\n"})
        head = self.commit({path: '[dependencies]\nnew="1"\n'})
        self.assert_jobs(self.pr(base, head), ["shell", "acp", "app"], ["smoke"])
        target = self.commit({path: '[target.\'cfg(unix)\'.dependencies]\nnew="1"\n'})
        self.assert_jobs(self.pr(head, target), ["shell", "acp", "app"])

    def test_feature_forwarding_to_macos_without_a_lockfile_change(self):
        path = "crates/tools/Cargo.toml"
        manifest = ('[features]\ntest-support = []\n'
                    '[target.\'cfg(target_os = "macos")\'.dependencies]\ncore-foundation = "0.10"\n')
        base = self.commit({path: manifest})
        changed = self.commit({path: manifest.replace("[]", '["core-foundation/mac_os_10_8_features"]')})
        self.assert_jobs(self.pr(base, changed), list(ci_matrix.SHARDS))
        reverted = self.commit({path: manifest})
        self.assert_jobs(self.pr(changed, reverted), list(ci_matrix.SHARDS))

    def test_dependency_feature_flags_preserve_affected_macos_shards(self):
        app = next(p for p in self.metadata["packages"] if p["name"] == "tandrio")
        app["dependencies"].append({"name": "client"})
        path = "crates/tandrio/Cargo.toml"
        base = self.commit({
            "Cargo.toml": '[workspace.dependencies.client]\nversion="1"\n',
            path: '[dependencies.client]\nworkspace=true\n',
        })
        head = self.commit({"Cargo.toml": '[workspace.dependencies.client]\nversion="1"\ndefault-features=false\n'})
        self.assert_jobs(self.pr(base, head), ["app"])
        member = self.commit({path: '[dependencies.client]\nworkspace=true\nfeatures=["native"]\n'})
        self.assert_jobs(self.pr(head, member), ["app"])

    def test_platform_apis_outside_std_os_on_both_sides_of_diff(self):
        path = "crates/tools/src/implementations/bash.rs"
        plain = "fn portable() {}"
        base = self.commit({path: plain})
        for api in ("tokio::net::unix::pipe::Receiver", "tokio::signal::unix::Signal",
                    "tokio::net::windows::named_pipe", "tokio::net::{unix::pipe, TcpStream}"):
            with self.subTest(api=api):
                head = self.commit({path: f"use {api};"})
                self.assert_jobs(self.pr(base, head), list(ci_matrix.SHARDS))
                base = self.commit({path: plain})
                self.assert_jobs(self.pr(head, base), list(ci_matrix.SHARDS))
        portable = self.commit({path: "fn pairs(x: &[u8]) { let _ = x.windows(2); }"})
        self.assert_jobs(self.pr(base, portable), list(ci_matrix.SHARDS), ["smoke"])

    def test_external_test_scripts_keep_macos_coverage_on_edits_and_deletion(self):
        shell = "crates/tools/tests/fixtures/controlled-rg.sh"
        python = "crates/mcp/tests/ambiguous_http_support/server.py"
        helper = "crates/tandrio/tests/fixtures/helper"
        base = self.commit({shell: "#!/bin/sh\nsleep 0.05", python: "import sys"})
        changed = self.commit({shell: "#!/bin/sh\nsleep 0.1"})
        self.assert_jobs(self.pr(base, changed), list(ci_matrix.SHARDS))
        removed = self.commit({python: None})
        self.assert_jobs(self.pr(changed, removed), ["core"])
        added = self.commit({helper: "#!/usr/bin/env bash\necho ready"})
        self.assert_jobs(self.pr(removed, added), ["app"])

    def test_platform_edits_and_deletions_keep_full_affected_macos_shards(self):
        path = "crates/acp/src/io.rs"
        base = self.commit({path: '#[cfg(target_os = "macos")]\nfn io() {}'})
        head = self.commit({path: '#[cfg(target_os = "macos")]\nfn io() { run() }'})
        self.assert_jobs(self.pr(base, head), ["acp", "app"])
        removed = self.commit({path: None, "crates/acp/src/plain.rs": "fn io() {}"})
        self.assert_jobs(self.pr(head, removed), ["acp", "app"])
        platform = self.commit({"crates/acp/src/platform/darwin.rs": "fn io() {}"})
        self.assert_jobs(self.pr(removed, platform), ["acp", "app"])

    def test_parent_cfg_and_grouped_imports_keep_macos_shards(self):
        parent = "crates/tandrio/tests/integration.rs"
        child = "crates/tandrio/tests/integration/stdio_cleanup.rs"
        base = self.commit({
            parent: '#[cfg(unix)]\n#[path = "integration/stdio_cleanup.rs"]\nmod cleanup;\n'
                    '#[path = "integration/other.rs"]\nmod other;\n',
            child: "fn check() {}",
            "crates/acp/src/lib.rs": '#[cfg(target_os = "macos")]\nmod native;',
        })
        changed = self.commit({child: "fn check() { run() }"})
        self.assert_jobs(self.pr(base, changed), ["app"])
        removed = self.commit({child: None})
        self.assert_jobs(self.pr(changed, removed), ["app"])
        other = self.commit({"crates/tandrio/tests/integration/other.rs": "fn other() {}"})
        self.assert_jobs(self.pr(removed, other), ["app"], ["smoke"])
        nested = self.commit({"crates/acp/src/native/child.rs": "fn nested() {}"})
        self.assert_jobs(self.pr(other, nested), ["acp", "app"])
        grouped = self.commit({"crates/acp/src/path.rs": "use std::{\n    os::unix::fs::symlink,\n};"})
        self.assert_jobs(self.pr(nested, grouped), ["acp", "app"])

    def test_shared_app_fixture_selects_shell_consumers(self):
        fixture = "crates/tandrio/tests/fixtures/fork-2e2d3051.json"
        base = self.commit({fixture: "{}"})
        head = self.commit({fixture: '{"new":true}'})
        self.assert_jobs(self.run_matrix("push", {"before": base, "after": head}),
                         ["shell", "acp", "app"])
        self.assert_jobs(self.pr(base, head), ["shell", "acp", "app"], ["smoke"])
        removed = self.commit({fixture: None})
        self.assert_jobs(self.run_matrix("push", {"before": head, "after": removed}),
                         ["shell", "acp", "app"])

    def test_ordinary_pr_has_one_macos_smoke_and_push_keeps_both_platforms(self):
        base = self.commit({"README.md": "base"})
        head = self.commit({"crates/tools/src/lib.rs": "fn tool() {}"})
        matrix = self.pr(base, head)
        self.assert_jobs(matrix, list(ci_matrix.SHARDS), ["smoke"])
        smoke = next(row for row in matrix if row["name"] == "smoke")
        self.assertEqual(smoke["packages"], "-p tandrio --test integration")
        self.assertIn("smoke", self.summary.read_text())
        self.assert_jobs(self.run_matrix("push", {"before": base, "after": head}), list(ci_matrix.SHARDS))

    def test_shared_and_unreadable_inputs_force_full_matrix_even_with_app_changes(self):
        base = self.commit({"Cargo.toml": "[workspace]", "Cargo.lock": "version=4"})
        for path, content in [
            ("Cargo.toml", "[workspace]\n[profile.test]\ndebug=true"),
            ("Cargo.toml", '[workspace.dependencies]\nunknown="1"'),
            ("Cargo.lock", "broken lockfile"),
            (".github/workflows/ci.yml", "changed"),
            ("vendor/sdk/src/lib.rs", "changed"),
        ]:
            with self.subTest(path=path), redirect_stdout(io.StringIO()):
                head = self.commit({path: content, "crates/tandrio/src/main.rs": "fn main() {}"})
                self.assert_jobs(self.pr(base, head), list(ci_matrix.SHARDS))
                self.git("checkout", "-q", "--detach", base)

    def test_pr_uses_merged_lock_with_new_consumers_on_base(self):
        lock = ('version=4\n[[package]]\nname="acp"\nversion="1"\n'
                '[[package]]\nname="tandrio"\nversion="1"\ndependencies=["leaf"]\n'
                '[[package]]\nname="leaf"\nversion="0.2.17"\n')
        start = self.commit({"Cargo.lock": lock})
        base = self.commit({"Cargo.lock": lock.replace('version="1"\n',
                           'version="1"\ndependencies=["leaf"]\n', 1)})
        self.git("checkout", "-q", "--detach", start)
        head = self.commit({"Cargo.lock": lock.replace("0.2.17", "0.2.19")})
        with redirect_stdout(io.StringIO()):
            self.assert_jobs(self.pr(base, head), list(ci_matrix.SHARDS))
        self.merge_pr(base, head)
        self.assert_jobs(self.pr(base, head), ["acp", "app"])

    def test_pr_uses_merged_checkout_and_push_includes_both_sides_of_move(self):
        old = "crates/shell/src/old.rs"
        start = self.commit({old: "content"})
        base = self.commit({"Cargo.lock": ""})
        self.git("checkout", "-q", "--detach", start)
        new = "crates/tandrio/src/space and\nnewline.rs"
        head = self.commit({old: None, new: "content"})
        with patch.dict(os.environ, GIT_DIR=str(self.repo / ".git"), GIT_WORK_TREE=str(self.repo)):
            self.assertEqual(set(ci_matrix.changed_paths(start, head)), {old, new})
        self.merge_pr(base, head)
        self.assert_jobs(self.pr(base, head), ["shell", "acp", "app"], ["smoke"])
        self.assert_jobs(self.run_matrix("push", {"before": start, "after": head}),
                         ["shell", "acp", "app"])

    def test_successive_main_pushes_do_not_replace_each_others_shards(self):
        base = self.commit({"README.md": "base"})
        first = self.commit({"crates/acp/src/lib.rs": "fn first() {}"})
        second = self.commit({"crates/tandrio/src/main.rs": "fn second() {}"})
        self.assert_jobs(self.run_matrix("push", {"before": base, "after": first}), ["acp", "app"])
        self.assert_jobs(self.run_matrix("push", {"before": first, "after": second}), ["app"])
        # Even with cancellation disabled, a shared group can replace a pending run.
        workflow = Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml"
        concurrency = workflow.read_text().split("\nconcurrency:\n", 1)[1].split("\n\n", 1)[0]
        self.assertIn("github.event_name == 'push' && github.run_id || github.ref", concurrency)
        self.assertIn("cancel-in-progress: ${{ github.event_name == 'pull_request' }}", concurrency)


class SummaryTests(unittest.TestCase):
    def test_color_and_partial_failures(self):
        summary = ci_summary.summarize([
            "  \x1b[1mFinished\x1b[0m `test` profile [unoptimized] target(s) in 12m 13s",
            "test result: ok. 10 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.02s",
            "test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.23s",
        ])
        self.assertIn("| 12m 13s | 1.25s | 2 | 12 | 1 | 1 |", summary)

    def test_compile_error_has_no_made_up_timings(self):
        self.assertIn("| Unavailable | Unavailable |", ci_summary.summarize(["error: build failed"]))


if __name__ == "__main__":
    unittest.main()
