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

    def run_matrix(self, event, payload):
        self.event.write_text(json.dumps(payload))
        self.output.write_text("")
        with patch.dict(os.environ, GITHUB_EVENT_NAME=event,
                        GITHUB_EVENT_PATH=str(self.event), GITHUB_OUTPUT=str(self.output),
                        GITHUB_STEP_SUMMARY=str(self.summary)):
            ci_matrix.main()
        key, data = self.output.read_text().strip().split("=", 1)
        self.assertEqual(key, "shards")
        return json.loads(data)

    def test_full_runs(self):
        for event, payload in [
            ("schedule", {}), ("workflow_dispatch", {}),
            ("push", {"before": "0" * 40, "after": "HEAD"}),
        ]:
            with self.subTest(event=event, payload=payload):
                matrix = self.run_matrix(event, payload)
                self.assertEqual([s["name"] for s in matrix], ["core", "shell", "acp", "app"])
                self.assertEqual(matrix[-1]["packages"], "-p tandrio")

    def test_unavailable_base_keeps_all_shards(self):
        with patch.object(ci_matrix, "changed_paths", side_effect=subprocess.CalledProcessError(1, "git")), \
                redirect_stdout(io.StringIO()):
            matrix = self.run_matrix("push", {})
        self.assertEqual([entry["name"] for entry in matrix], list(ci_matrix.SHARDS))

    def test_unmapped_member_tests_entire_workspace(self):
        self.metadata["packages"].append({"name": "new"})
        with redirect_stdout(io.StringIO()):
            matrix = self.run_matrix("schedule", {})
        self.assertEqual(matrix, [{"name": "workspace", "packages": "--workspace"}])

    def test_workspace_dependencies(self):
        for paths, expected in [
            (["crates/tandrio/src/tui/app.rs", "docs/test.md"], ["app"]),
            (["crates/acp/src/lib.rs"], ["acp", "app"]),
            (["crates/agent/templates/prompt.md"], ["shell", "acp", "app"]),
            (["crates/shell/tests/example.rs", "crates/tandrio/src/main.rs"], ["shell", "acp", "app"]),
            (["crates/skills/src/lib.rs"], list(ci_matrix.SHARDS)),
            (["crates/protocol/src/lib.rs"], list(ci_matrix.SHARDS)),
            (["crates/tandrio/src/main.rs", "Cargo.lock"], list(ci_matrix.SHARDS)),
            (["crates/tandrio/Cargo.toml"], list(ci_matrix.SHARDS)),
            (["vendor/acp-sdk/lib.rs"], list(ci_matrix.SHARDS)),
            ([".github/workflows/ci.yml"], list(ci_matrix.SHARDS)),
            (["new/file.txt"], list(ci_matrix.SHARDS)),
        ]:
            with self.subTest(paths=paths), patch.object(ci_matrix, "changed_paths", return_value=paths):
                self.assertEqual([s["name"] for s in self.run_matrix("push", {})], expected)

    def test_pr_uses_merge_base_and_push_includes_both_sides_of_move(self):
        def git(*args):
            return subprocess.check_output(["git", "-C", str(self.root), *args]).decode().strip()

        def commit(message):
            git("add", "-A")
            git("-c", "user.name=CI", "-c", "user.email=ci@example.org",
                "commit", "--no-gpg-sign", "-qm", message)
            return git("rev-parse", "HEAD")

        git("init", "-q")
        old = self.root / "crates/shell/src/old.rs"
        old.parent.mkdir(parents=True)
        old.write_text("content")
        start = commit("base")
        (self.root / "Cargo.lock").touch()
        base = commit("main moved")
        git("checkout", "-q", "--detach", start)
        new = self.root / "crates/tandrio/src/space and\nnewline.rs"
        new.parent.mkdir(parents=True)
        old.rename(new)
        head = commit("move")
        expected = {old.relative_to(self.root).as_posix(), new.relative_to(self.root).as_posix()}
        with patch.dict(os.environ, GIT_DIR=str(self.root / ".git")):
            pr = {"pull_request": {"base": {"sha": base}, "head": {"sha": head}}}
            self.assertEqual(set(ci_matrix.changed_paths("pull_request", pr)), expected)
            push = {"before": start, "after": head}
            self.assertEqual(set(ci_matrix.changed_paths("push", push)), expected)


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
