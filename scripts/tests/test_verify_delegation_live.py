"""Exercise live delegation assertions offline using synthetic transcripts."""

import json
from pathlib import Path
import sys
import tempfile
import tomllib
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import verify_delegation_live as live


class DelegationChecks(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name) / "home"
        self.root = self.home / "sessions/example/root.jsonl"
        self.children = self.root.parent / "subagents/root"

    def run_case(self, case, calls, answer="session_cost_usd", results=()):
        self.children.mkdir(parents=True, exist_ok=True)
        rows = [{"type": "assistant", "tool_calls": calls}, *results]
        self.root.write_text("\n".join(map(json.dumps, rows)))
        return live.inspect(self.home, case, "a/main", "a/small", answer)["errors"]

    def test_isolation(self):
        config = {
            "providers": [
                {
                    "id": "a",
                    "models": [{"id": "main"}, {"id": "small"}, {"id": "unused"}],
                },
                {"id": "other", "models": [{"id": "other"}]},
            ]
        }
        live.prepare(
            self.home, self.home.parent / "workspace", config, "a/main", "a/small", True
        )
        copied = tomllib.loads((self.home / "config.toml").read_text())
        self.assertEqual(len(copied["providers"]), 1)
        self.assertEqual(
            [m["id"] for m in copied["providers"][0]["models"]], ["main", "small"]
        )
        self.assertEqual(copied["small_model"]["model"], "small")
        self.assertEqual(
            {r["tool"] for r in copied["permission"]["rules"] if r["action"] == "deny"},
            {"edit", "bash", "mcp"},
        )

    def test_single_line_lookup(self):
        args = {"file_path": "src/store.rs", "offset": 2, "limit": 1}
        read = {"id": "r", "name": "read_file", "arguments": json.dumps(args)}
        result = {
            "type": "tool_result",
            "tool_call_id": "r",
            "ok": True,
            "outcome": "succeeded",
            "content": "2|" + live.FILES["store.rs"].splitlines()[1],
        }
        self.assertEqual(self.run_case("lines", [read], "read_invoice", [result]), [])
        wrapped = {
            "id": "r",
            "name": "tool_call",
            "arguments": json.dumps({"name": "read_file", "arguments": args}),
        }
        self.assertEqual(
            self.run_case("lines", [wrapped], "read_invoice", [result]), []
        )
        for results in (
            [],
            [dict(result, tool_call_id="another")],
            [dict(result, ok=False)],
            [dict(result, outcome="failed")],
            [dict(result, content="1|other")],
        ):
            with self.subTest(results=results):
                self.assertTrue(self.run_case("lines", [read], "read_invoice", results))
        grep = {"id": "g", "name": "grep", "arguments": "{}"}
        fallback = [
            dict(result, ok=False, outcome="failed", content="invalid arguments"),
            dict(result, tool_call_id="g"),
        ]
        self.assertIn(
            "read_file failed",
            self.run_case("lines", [read, grep], "read_invoice", fallback),
        )
        self.assertIn(
            "expected one read of line two",
            self.run_case("lines", [read, read], "read_invoice"),
        )
        read["arguments"] = json.dumps(dict(args, extra_selector=0))
        self.assertIn(
            "unexpected read_file argument",
            self.run_case("lines", [read], "read_invoice"),
        )

    def test_wait_outcomes_are_reported_without_copying_message_text(self):
        self.children.mkdir(parents=True, exist_ok=True)
        rows = []
        for i, timed_out in enumerate([True, False]):
            call = {"id": str(i), "name": "wait_agent", "arguments": "{}"}
            rows.append({"type": "assistant", "tool_calls": [call]})
            rows.append(
                {
                    "type": "tool_result",
                    "tool_call_id": call["id"],
                    "ok": True,
                    "content": json.dumps(
                        {"timed_out": timed_out, "message": "secret"}
                    ),
                }
            )
        self.root.write_text("\n".join(map(json.dumps, rows)))
        report = live.inspect(self.home, "explicit", "a/main", "a/small", "")
        self.assertEqual(report["waits"], ["timeout", "activity"])
        self.assertNotIn("secret", str(report))

        rows[-1].update(ok=False, content="failed")
        self.root.write_text("\n".join(map(json.dumps, rows)))
        report = live.inspect(self.home, "explicit", "a/main", "a/small", "")
        self.assertIn("wait_agent failed", report["errors"])

    def test_local_and_deferred_calls(self):
        read = {
            "id": "r",
            "name": "read_file",
            "arguments": '{"file_path":"src/footer.rs"}',
        }
        spawn = {
            "name": "tool_call",
            "arguments": json.dumps({"name": "spawn_agent", "arguments": {}}),
        }
        result = {"type": "tool_result", "tool_call_id": "r", "ok": True}
        self.assertEqual(self.run_case("lookup", [read], results=[result]), [])
        self.assertIn(
            "unexpected delegation count", self.run_case("lookup", [read, spawn])
        )
        (self.children / "child.jsonl.meta.json").write_text('{"schema_version":1}')
        (self.children / "child.meta.json").write_text(
            json.dumps(
                {
                    "status": "completed",
                    "role_name": "explorer",
                    "creation_config": {
                        "route": {"provider_id": "a", "model_id": "small"}
                    },
                }
            )
        )
        self.assertEqual(self.run_case("explicit", [spawn]), [])
        self.assertIn("wrong child route", self.run_case("named", [spawn]))
        self.assertIn(
            "missing evidence in answer", self.run_case("explicit", [spawn], "done")
        )
