"""Local transcript fixtures. Use a deterministic counter without downloading a BPE."""

import copy
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import measure_tool_results as measure
from tool_result_projection import NOTICES

GOLDEN = Path(__file__).parent / "fixtures/tool_results_v4.jsonl"


def native_rows():
    return [json.loads(line) for line in GOLDEN.read_bytes().splitlines()[1:]]


def write_meta(path, schema_version=2, history_epoch=0, **usage):
    meta = {
        "schema_version": schema_version,
        "history_epoch": history_epoch,
        "usage": {
            "total_input_tokens": 500,
            "total_cached_input_tokens": 100,
            "estimate_at_last_response": 0,
            "estimated_since_model": 0,
            "last_usage_completeness": "complete",
            "usage_anchor_item_count": 0,
            **usage,
        },
    }
    Path(str(path) + ".meta.json").write_text(json.dumps(meta))


def assistant(*calls):
    return {
        "type": "assistant",
        "content": "",
        "tool_calls": [
            {"id": key, "name": name, "arguments": "{}"} for key, name in calls
        ],
    }


def result(key, text, **extra):
    return {
        "type": "tool_result",
        "tool_call_id": key,
        "content": text,
        "ok": True,
        "outcome": "succeeded",
        **extra,
    }


def display(name, origin="builtin", bridged=False):
    return {
        "executed_tool": {
            "name": name,
            "version": 1,
            "origin": origin,
            "bridged": bridged,
        }
    }


WATERMARK = {
    "type": "identity_watermark",
    "version": 1,
    "namespace": "0123456789abcdef0123456789abcdef",
    "history_epoch": 0,
    "next_sequence": 10,
}


def batch(key, *assistants, mode="normal"):
    entries, seen = [], set()
    for offset, row in enumerate(assistants):
        for index, call in enumerate(row["tool_calls"]):
            provider = call["id"]
            selected = mode == "truncated" or not provider or provider not in seen
            seen.add(provider)
            seq = len(entries) + 1
            entries.append(
                {
                    "assistant_offset": offset,
                    "raw_index": index,
                    "provider_call_id": provider,
                    "selected": selected,
                    "display_id": f"display-{key}-{seq}" if selected else None,
                    "sequence": seq if selected else None,
                }
            )
    return {
        "type": "tool_batch_identity",
        "version": 1,
        "batch_id": key,
        "turn_id": "turn",
        "executor_id": "executor",
        "history_epoch": 0,
        "mode": mode,
        "assistant_count": len(assistants),
        "entries": entries,
    }


def bound(record, index, text, source="observed", **extra):
    identity = record["entries"][index].copy()
    del identity["selected"], identity["sequence"]
    identity.update(version=1, batch_id=record["batch_id"], source=source)
    return result(identity["provider_call_id"], text, acp_identity=identity, **extra)


class MeasureTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.cwd = Path(tmp.name).resolve()
        self.root = self.cwd / "sessions"
        self.directory = (
            self.root / hashlib.sha256(str(self.cwd).encode()).hexdigest()[:16]
        )
        self.directory.mkdir(parents=True)

    def write(self, name, rows, version=3, **manifest):
        path = self.directory / (name + ".jsonl")
        records = [{"schema_version": version}, *rows]
        path.write_text(
            "".join(json.dumps(row) + "\n" for row in records), encoding="utf-8"
        )
        Path(str(path) + ".manifest.json").write_text(
            json.dumps(
                {
                    "session_id": name,
                    "child": False,
                    "namespace": "local",
                    "roots": [str(self.cwd)],
                    **manifest,
                }
            )
        )
        return path

    def scan(self):
        return measure.scan([self.cwd, self.cwd], self.root, len)

    def test_rescan_includes_new_sessions_and_appends_exactly_once(self):
        path = self.write("one", [assistant(("x", "bash")), result("x", "中文")])
        first = self.scan()
        self.assertEqual(first["bytes"]["p95"], 6)
        self.assertEqual(first["totals"]["ledger_tokens"], 2)
        self.assertEqual(first, self.scan())
        with path.open("a") as stream:
            for row in [assistant(("x", "grep")), result("x", "3:test")]:
                stream.write(json.dumps(row) + "\n")
        self.write("two", [assistant(("x", "read_file")), result("x", "new")])
        after = self.scan()
        self.assertEqual(after["totals"]["rows"], 3)
        self.assertEqual(after["totals"]["tokens"], 11)
        self.assertEqual(after["tools"]["grep"]["matches"], 1)
        self.assertNotEqual(first["snapshot_sha256"], after["snapshot_sha256"])
        self.assertEqual(after, self.scan())

    def test_legacy_unclosed_duplicate_and_repaired_groups(self):
        self.write(
            "old",
            [
                assistant(("x", "bash"), ("y", "grep")),
                result("x", "bad"),
                assistant(("x", "bash"), ("x", "grep")),
                result("x", "also bad"),
                assistant(("x", "bash")),
                result("x", "interrupted", ok=None, outcome=None),
                assistant(("x", "bash")),
                result("x", "denied", ok=False, outcome="denied"),
            ],
        )
        report = self.scan()
        self.assertEqual(
            report["excluded"]["ambiguous_legacy"], {"rows": 2, "tokens": 11}
        )
        self.assertEqual(report["excluded"]["legacy_interrupted"]["rows"], 1)
        self.assertEqual(report["totals"]["tokens"], 6)
        self.assertEqual(report["totals"]["ok"], 0)

    def test_real_interruption_text_is_not_a_synthetic_repair(self):
        self.write(
            "actual",
            [
                assistant(("a", "bash")),
                result("a", "interrupted", ok=None, outcome="succeeded"),
                assistant(("b", "bash")),
                result("b", "interrupted", ok=None, outcome=None, display={}),
            ],
        )
        report = self.scan()
        self.assertEqual(report["totals"]["rows"], 2)
        self.assertEqual(report["excluded"], {})

    def test_v4_multi_assistant_selected_slots_and_reused_provider_ids(self):
        first = assistant(("a", "bash"))
        second = assistant(("a", "grep"), ("b", "tool_call"), ("c", "read_file"))
        one = batch("one", first, second)
        last = assistant(("a", "read_file"))
        two = batch("two", last)
        self.write(
            "private",
            [
                WATERMARK,
                first,
                {
                    "type": "reasoning",
                    "scope": {
                        "backend": "responses",
                        "provider_id": "test",
                        "model": "test",
                    },
                    "text": "private",
                },
                second,
                one,
                bound(
                    one, 2, '{ "secret": 1 }', display=display("private", "mcp", True)
                ),
                bound(one, 3, "synthetic", "synthetic"),
                bound(one, 0, "ok"),
                last,
                two,
                bound(two, 0, "read", images=[{"kind": "path", "path": "secret"}]),
            ],
            4,
        )
        data = self.scan()
        self.assertEqual(data["files"], {"v4": 1})
        self.assertEqual(set(data["tools"]), {"bash", "read_file", "mcp_json"})
        self.assertEqual(data["tools"]["mcp_json"]["outside_whitespace"], 1)
        self.assertEqual(data["tools"]["read_file"]["with_images"], 1)
        self.assertEqual(data["excluded"]["synthetic"]["tokens"], 9)
        self.assertNotIn("secret", json.dumps(data))
        self.assertNotIn("private", json.dumps(data))

    def test_v4_truncated_batch_duplicate_ids_use_coordinates(self):
        a = assistant(("x", "bash"), ("x", "grep"))
        b = batch("one", a, mode="truncated")
        self.write("h", [WATERMARK, a, b, bound(b, 1, "long"), bound(b, 0, "a")], 4)
        self.assertEqual(self.scan()["tools"]["grep"]["tokens"], 4)

    def test_native_golden_fixture(self):
        path = self.write("native", [], 4)
        path.write_bytes(GOLDEN.read_bytes())
        report = self.scan()
        self.assertEqual(report["files"], {"v4": 1})
        self.assertEqual(report["excluded"]["synthetic"]["rows"], 1)
        self.assertEqual(set(report["tools"]), {"read_file", "mcp_json"})
        totals = report["totals"]
        self.assertEqual(totals["rows"], 3)
        self.assertEqual(totals["image_count"], 1)
        self.assertEqual(totals["ledger_tokens"], totals["text_ledger_tokens"] + 6000)
        self.assertEqual(report["tools"]["read_file"]["references"], 1)
        self.assertEqual(
            totals["reference_savings"],
            len(native_rows()[4]["content"]) - len(NOTICES["read_file"]),
        )

    def test_v4_valid_unbound_prefix_is_excluded(self):
        a = assistant(("x", "bash"))
        b = batch("batch", a)
        self.write(
            "old", [WATERMARK, a, result("x", "unbound"), a, b, bound(b, 0, "ok")], 4
        )
        report = self.scan()
        self.assertEqual(report["totals"]["tokens"], 2)
        self.assertEqual(report["excluded"]["unbound_v4"], {"rows": 1, "tokens": 7})

    def test_v4_without_watermark_requires_native_v4_item_and_no_bindings(self):
        rows = [assistant(("x", "bash")), result("x", "unbound")]
        self.write(
            "native", rows + [{"type": "turn_aborted", "reason": "cancelled"}], 4
        )
        self.write("missing", rows, 4)
        self.write("bound", native_rows()[1:], 4)
        report = self.scan()
        self.assertEqual(report["files"], {"v4": 1})
        self.assertEqual(sum(report["skipped"].values()), 2)
        self.assertEqual(report["totals"]["excluded_only_sessions"], 1)
        self.assertEqual(report["totals"]["rows"], 0)

    def test_v4_corrupt_identity_invalidates_whole_file(self):
        def check(rows):
            self.write("invalid", rows, 4)
            data = self.scan()
            self.assertEqual(data["totals"]["rows"], 0)
            self.assertEqual(sum(data["skipped"].values()), 1)

        for index, key, value in [
            (0, "namespace", "bad"),
            (0, "extra", 0),
            (0, "version", True),
            (0, "next_sequence", -1),
            (3, "assistant_count", 2.0),
            (3, "history_epoch", 1 << 64),
            (3, "extra", 0),
        ]:
            with self.subTest(index=index, key=key):
                rows = native_rows()
                rows[index][key] = value
                check(rows)
        for index, key, value in [
            (0, "sequence", None),
            (0, "assistant_offset", False),
            (1, "display_id", "wrong"),
            (1, "sequence", 2),
            (1, "selected", True),
            (2, "raw_index", 1.0),
            (2, "extra", 1),
        ]:
            with self.subTest(entry=index, key=key):
                rows = native_rows()
                rows[3]["entries"][index][key] = value
                check(rows)
        for key, value in [
            ("version", True),
            ("batch_id", "bad"),
            ("provider_call_id", "bad"),
            ("display_id", "bad"),
            ("assistant_offset", False),
            ("raw_index", 0.0),
            ("extra", 1),
            ("source", "guessed"),
        ]:
            with self.subTest(binding=key):
                rows = native_rows()
                rows[4]["acp_identity"][key] = value
                check(rows)
        rows = native_rows()
        check(rows + [rows[4]])
        check(rows + [result("x", "unbound")])
        check(rows + [assistant(), rows[4]])
        del rows[4]["acp_identity"]
        check(rows)

    def test_only_observed_slots_before_abort_are_measured(self):
        rows = native_rows()
        rows.insert(5, {"type": "turn_aborted", "reason": "cancelled"})
        self.write("stopped", rows, 4)
        data = self.scan()
        self.assertEqual(data["totals"]["rows"], 1)
        self.assertEqual(data["excluded"]["aborted"]["rows"], 2)

    def test_v4_strict_payload_and_physical_lines(self):
        p = self.write("native", [], 4)
        raw = GOLDEN.read_bytes()
        p.write_bytes(b"  \r\n" + raw.replace(b"\n", b"\r\n \n"))
        self.assertEqual(self.scan()["totals"]["rows"], 3)
        p.write_bytes(raw + b'{"type":"user","content":"unfinished')
        self.assertEqual(self.scan()["totals"]["recovered_lines"], 1)
        for bad in [
            raw + b'{"type":"tool_b',
            raw + b'{"acp_identity":',
            raw + b"{\n",
            raw + b'{"type":"reasoning"}\n',
            raw + b'{"type":"turn_aborted"}\n',
            raw.replace(b'"kind":"path"', b'"kind":"unknown"'),
            raw.replace(b'"schema_version":4', b'"schema_version":4,"x":1'),
        ]:
            p.write_bytes(bad)
            self.assertFalse(self.scan()["files"])
        p.write_bytes(raw)
        with patch("tool_result_history.MAX_LINE", 128):
            self.assertEqual(self.scan()["skipped"], {"oversized_line": 1})

    def test_legacy_bridge_inference_does_not_grant_projection(self):
        a = assistant(("a", "tool_call"))
        a["tool_calls"][0]["arguments"] = (
            """{"name":"'GREP'","arguments":{"pattern":"a\nb"}}"""
        )
        text = "  8:x\n\t9:y\n１２:skip\n18446744073709551616:skip\n" + "*" * 100
        pair = [
            a,
            result("a", text, display={"type": "search", "data": {"truncated": False}}),
        ]
        self.write(
            "legacy",
            pair
            + pair
            + [
                a,
                result("a", "[tool_call bridge refused] missing"),
                a,
                result("a", 'Tool call "tool_call" was not executed: truncated'),
            ],
        )
        data = self.scan()
        self.assertEqual(data["tools"]["grep"]["inferred"], 2)
        self.assertEqual(data["tools"]["grep"]["matches"], 4)
        self.assertEqual(data["tools"]["tool_call"]["rows"], 2)
        self.assertEqual(data["totals"]["reference_savings"], 0)

    def test_validated_read_pages_and_invalidation(self):
        rows = native_rows()
        first = rows[4]

        def read(key, text=None):
            a = assistant((key, "read_file"))
            a["tool_calls"][0]["arguments"] = '{"file_path":"input"}'
            return [a, result(key, text or first["content"], display=first["display"])]

        self.write("read", read("1") + read("2"))
        self.assertGreater(self.scan()["totals"]["reference_savings"], 0)
        for mutation in ("write_file", "edit_file"):
            self.write(
                "read",
                read("1") + [assistant(("w", mutation)), result("w", "ok")] + read("2"),
            )
            self.assertEqual(self.scan()["totals"]["reference_savings"], 0)
        for forged in ("1|" + "x" * 90, "2|" + "z" * 90):
            self.write("read", read("1", forged) + read("2", forged))
            self.assertEqual(self.scan()["totals"]["reference_savings"], 0)
        for k, v in [
            ("truncated_for_context", True),
            ("covered_range", {"start": 2, "end": 2}),
            ("display_digest", [0] * 32),
            ("digest", [0] * 32),
            ("total_lines", 1001),
        ]:
            first = native_rows()[4]
            first["display"]["file_read_evidence"][k] = v
            self.write("read", read("1") + read("2"))
            self.assertEqual(self.scan()["totals"]["reference_savings"], 0)

    def test_visibility_uses_live_indexes_and_matching_epoch(self):
        info = dict(display("list_dir"), type="list", data={"truncated": False})

        def turn(i):
            return [
                {"type": "user", "prompt_index": i, "content": "q"},
                assistant(("x", "list_dir")),
                result("x", "a" * 100, display=info),
            ]

        p = self.write("two", turn(1) + turn(2) + [assistant()])
        write_meta(p, history_epoch=3)
        for epoch, index, hidden in [(3, 1, True), (2, 1, False), (3, 99, False)]:
            Path(str(p) + ".model-context").write_text(
                json.dumps(
                    {"prompts": {"p": index}, "excluded": ["p"], "history_epoch": epoch}
                )
            )
            totals = self.scan()["totals"]
            self.assertEqual(totals["tokens"], 200)
            self.assertEqual(totals["visible_rows"], 1 if hidden else 2)
            self.assertEqual(totals["prefix_tokens"], 100 if hidden else 300)
            self.assertEqual(
                totals["reference_savings"],
                0 if hidden else 100 - len(NOTICES["list_dir"]),
            )

    def test_cache_history_and_per_session_reconciliation(self):
        pair = [assistant(("a", "bash")), result("a", "test")]
        a = self.write("a", pair)
        b = self.write("b", pair)
        self.write("empty", [assistant()])
        self.write("excluded", [WATERMARK, *pair], 4)
        write_meta(a, cache_counts_incomplete=False)
        write_meta(b)
        report = self.scan()
        totals = report["totals"]
        self.assertTrue(totals["cache_counts_incomplete"])
        self.assertIsNone(totals["cached_input_tokens"])
        self.assertEqual(totals["known_cached_input_tokens"], 200)
        self.assertEqual(totals["cache_complete_sessions"], 1)
        self.assertEqual(totals["cache_incomplete_sessions"], 1)
        self.assertEqual(totals["excluded_only_sessions"], 1)
        self.assertEqual(totals["empty_sessions"], 1)
        self.assertEqual(len(report["sessions"]), 4)
        for k in ("assistant_points", "rows", "tokens", "input_tokens"):
            self.assertEqual(
                totals[k], sum(s["totals"].get(k, 0) for s in report["sessions"])
            )
        self.assertEqual(
            sum(
                s["excluded"].get("unbound_v4", {}).get("rows", 0)
                for s in report["sessions"]
            ),
            1,
        )
        write_meta(b, schema_version=1)
        totals = self.scan()["totals"]
        self.assertEqual(totals["missing_usage"], 1)
        self.assertEqual(totals["input_tokens"], 500)
        self.assertIsNone(totals["cached_input_tokens"])

    def test_deferred_overflow_metadata_matches_rust_without_adding_input(self):
        path = self.write("one", [assistant(("a", "bash")), result("a", "ok")])
        pending = {"projection": [0] * 32, "prefix": [255] * 32}
        for value in (None, pending, {**pending, "input_tokens": 71_359}):
            write_meta(path, deferred_overflow=value, cache_counts_incomplete=False)
            totals = self.scan()["totals"]
            self.assertEqual(totals["input_tokens"], 500)
            self.assertEqual(totals["cached_input_tokens"], 100)
        for value in (
            False,
            {"projection": [0] * 32},
            {**pending, "prefix": [False] * 32},
            {**pending, "projection": [1] * 31},
            {**pending, "input_tokens": -1},
        ):
            write_meta(path, deferred_overflow=value)
            totals = self.scan()["totals"]
            self.assertEqual(totals["rows"], 1)
            self.assertEqual(totals["missing_usage"], 1)
            self.assertNotIn("input_tokens", totals)

    def test_explicit_incomplete_and_empty_legacy_cache_history(self):
        p = self.write("one", [assistant(("a", "bash")), result("a", "ok")])
        write_meta(p, cache_counts_incomplete=True)
        self.assertIsNone(self.scan()["totals"]["cached_input_tokens"])
        write_meta(p, total_input_tokens=0, total_cached_input_tokens=0)
        data = self.scan()["totals"]
        self.assertEqual(data["cached_input_tokens"], 0)
        self.assertFalse(data["cache_counts_incomplete"])

    def test_repaired_bridge_and_exact_legacy_interruption(self):
        call = assistant(("a", "tool_call"))
        call["tool_calls"][0]["arguments"] = (
            r'{"name":"read_file","arguments":{"file_path":"dir\x"}}'
        )
        prefix = "The session was interrupted while awaiting approval."
        self.write(
            "two",
            [call, result("a", prefix + " Regular content", ok=None, outcome=None)],
            2,
        )
        data = self.scan()
        self.assertEqual(data["tools"]["read_file"]["inferred"], 1)
        self.assertEqual(data["excluded"], {})

    def test_filter_forks_children_and_bad_histories(self):
        rows = [assistant(("x", "bash")), result("x", "ignore")]
        self.write("child", rows, child=True)
        self.write("other", rows, roots=["/different/workspace"])
        path = self.write("copy", rows)
        Path(str(path) + ".fork-identities.json").touch()
        self.write("unsupported", rows, 99)
        self.write("damaged", rows).write_bytes(b'{"schema_version":3}\n{')
        self.write("bad_batch", [WATERMARK, {"type": "tool_batch_identity"}], 4)
        self.write("valid", [assistant(("ok", "bash")), result("ok", "ok")])
        data = self.scan()
        self.assertEqual(
            data["skipped"],
            {
                "child_or_fork": 2,
                "workspace_mismatch": 1,
                "invalid_history": 1,
                "unsupported_schema": 1,
            },
        )
        self.assertEqual(data["totals"]["tokens"], 2)
        self.assertEqual(data["totals"]["recovered_lines"], 1)

    def test_signals_and_mcp_origin(self):
        rows = []
        for key, (name, text, origin) in enumerate(
            [
                ("bash", "\x1b[31merror\nx\nx\na\nb\na\nb\n", "builtin"),
                ("bash", r'{"a":"quoted \" text"}', "mcp"),
                ("private", '["a"]\n["b"]', "mcp"),
                ("private", '{"x":NaN}', "mcp"),
                ("custom", '{"x":1}', "builtin"),
            ]
        ):
            rows.extend(
                [
                    assistant((str(key), name)),
                    result(str(key), text, display=display(name, origin)),
                ]
            )
        self.write("test", rows)
        tools = self.scan()["tools"]
        for signal in ("ansi_csi", "repeated_lines", "repeated_blocks"):
            self.assertEqual(tools["bash"][signal], 1)
        self.assertNotIn("outside_whitespace", tools["mcp_json"])
        self.assertEqual(tools["mcp_other"]["rows"], 2)
        self.assertEqual(tools["other"]["rows"], 1)

    def test_projection_is_separate_from_denominator(self):
        info = dict(display("list_dir"), type="list", data={"truncated": False})
        pair = [assistant(("x", "list_dir")), result("x", "a" * 100, display=info)]
        path = self.write("one", pair + pair + [assistant()])
        write_meta(path, cache_counts_incomplete=False)
        totals = self.scan()["totals"]
        self.assertEqual(totals["tokens"], 200)
        self.assertEqual(totals["prefix_tokens"], 300)
        self.assertEqual(
            totals["projected_prefix_tokens"], 200 + len(NOTICES["list_dir"])
        )
        self.assertEqual(totals["cached_input_tokens"], 100)

    def test_wire_cases_match_rust_v4_and_legacy_recovery(self):
        cases = GOLDEN.with_name("tool_result_wire_cases.jsonl")
        for n, line in enumerate(cases.read_text().splitlines(), 1):
            case = json.loads(line)
            with self.subTest(case=n):
                self.write("sample", native_rows() + [case["item"]], 4)
                report = self.scan()
                self.assertEqual(report["totals"]["rows"], 3 if case["valid"] else 0)
                self.assertEqual(bool(report["skipped"]), not case["valid"])
                self.write("sample", [case["item"]], 3)
                self.assertEqual(
                    self.scan()["totals"]["recovered_lines"], int(not case["valid"])
                )

    def compacted(self):
        first = {"type": "user", "prompt_index": 1, "content": "first"}
        last = dict(first, prompt_index=2, content="last")
        call = assistant(("x", "bash"))
        old, tail, new = [batch(k, call) for k in ("old", "tail", "new")]
        summary = {
            "type": "system_reminder",
            "content": "summary",
            "compaction_summary": True,
        }
        live = [
            dict(WATERMARK, history_epoch=1),
            last,
            call,
            tail,
            bound(tail, 0, "same"),
            summary,
            call,
            new,
            bound(new, 0, "same"),
            assistant(),
        ]
        archive = [
            WATERMARK,
            first,
            call,
            old,
            bound(old, 0, "same"),
            last,
            call,
            tail,
            bound(tail, 0, "same"),
        ]
        # Tests corrupt each side independently, like two files on disk.
        return live, copy.deepcopy(archive)

    def with_archive(self, live, archive, version=4):
        p = self.write("long", live, version)
        side = Path(str(p) + ".rewind_history")
        side.write_text(
            "".join(
                json.dumps(x) + "\n" for x in [{"schema_version": version}, *archive]
            )
        )
        return p, side

    def test_rust_clipped_v4_keeps_both_results_from_the_shorter_window(self):
        p = self.write("clipped_v4", [], 4)
        for suffix, offsets in [("", [0, 1]), (".rewind_history", [1, 2])]:
            data = GOLDEN.with_name("clipped_v4.jsonl" + suffix).read_bytes()
            Path(str(p) + suffix).write_bytes(data)
            rows = [json.loads(line) for line in data.splitlines()]
            self.assertEqual(
                [
                    r["acp_identity"]["assistant_offset"]
                    for r in rows
                    if "acp_identity" in r
                ][-2:],
                offsets,
            )
        report = self.scan()
        self.assertEqual(report["archives"], {"merged": 1})
        self.assertEqual(report["totals"]["active_rows"], 2)
        self.assertEqual(report["totals"]["archive_only_rows"], 1)
        self.assertEqual(report["tools"]["bash"]["tokens"], 12)

    def test_rebased_v4_tail_requires_all_original_tool_slots(self):
        live, archive = self.compacted()
        progress = dict(assistant(), content="progress", phase="commentary")
        # The writer cut only the first, call-free assistant. All stable
        # identities survive, but offsets refer to the shorter batch window.
        longer = batch("tail", progress, archive[-3])
        archive[-2:] = [longer, bound(longer, 0, "same")]
        archive.insert(-3, progress)
        self.with_archive(live, archive)
        report = self.scan()
        self.assertEqual(report["archives"], {"merged": 1})
        self.assertEqual(report["totals"]["rows"], 3)
        self.assertEqual(report["totals"]["archive_only_rows"], 1)
        # Individually valid but different occurrences cannot be collapsed.
        for key, value in [
            ("turn_id", "another"),
            ("executor_id", "another"),
            ("history_epoch", 3),
            ("mode", "truncated"),
        ]:
            with self.subTest(field=key):
                different = archive[:-2] + [dict(longer, **{key: value}), archive[-1]]
                self.with_archive(live, different)
                self.assertEqual(self.scan()["archives"], {"rejected": 1})
        moved = batch("tail", assistant(("y", "read_file")), archive[-3])
        moved["entries"][0]["display_id"] = "other"
        moved["entries"][1].update(display_id="display-tail-1", sequence=1)
        old = archive[:-4] + [
            assistant(("y", "read_file")),
            archive[-3],
            moved,
            bound(moved, 1, "same"),
        ]
        self.with_archive(live, old)
        self.assertEqual(self.scan()["archives"], {"rejected": 1})

    def test_archived_rows_do_not_change_projection_or_usage(self):
        live, archive = self.compacted()
        p = self.write("long", live, 4)
        write_meta(p, history_epoch=1)
        active = self.scan()
        self.assertEqual(active["archives"], {"missing": 1})
        self.with_archive(live, archive)
        full = self.scan()
        self.assertEqual(full, self.scan())
        self.assertNotEqual(active["snapshot_sha256"], full["snapshot_sha256"])
        self.assertEqual(full["archives"], {"merged": 1})
        self.assertEqual(full["tools"]["bash"]["rows"], 3)
        self.assertEqual(full["totals"]["tokens"], 12)
        self.assertEqual(full["totals"]["archive_only_tokens"], 4)
        self.assertEqual(full["totals"]["archive_only_rows"], 1)
        self.assertEqual(full["totals"]["active_rows"], 2)
        self.assertEqual(full["totals"]["active_tokens"], 8)
        self.assertEqual(full["totals"]["input_tokens"], 500)
        for name in [
            "visible_tokens",
            "prefix_tokens",
            "projected_prefix_tokens",
            "assistant_points",
            "reference_savings",
        ]:
            self.assertEqual(full["totals"][name], active["totals"][name])
        archive[4]["content"] = "edit"
        self.with_archive(live, archive)
        self.assertNotEqual(self.scan()["snapshot_sha256"], full["snapshot_sha256"])

    def test_archived_only_results_and_exclusions(self):
        live, archive = self.compacted()
        live = [live[0], live[1], live[5], assistant()]
        archive[-1]["acp_identity"]["source"] = "synthetic"
        p, _ = self.with_archive(live, archive)
        write_meta(p, history_epoch=1)
        report = self.scan()
        self.assertEqual(report["totals"]["measured_sessions"], 1)
        self.assertEqual(report["totals"]["visible_rows"], 0)
        self.assertEqual(report["totals"]["archive_only_rows"], 1)
        self.assertEqual(report["excluded"]["synthetic"]["rows"], 1)
        self.assertEqual(report["totals"]["input_tokens"], 500)

    def test_unverified_or_conflicting_archive_never_changes_active_counts(self):
        for index, fields in [
            (0, {"namespace": "f" * 32}),
            (0, {"history_epoch": 8}),
            (5, {"content": "unrelated"}),
            (8, {"content": "conflicting"}),
            (6, {"tool_calls": assistant(("x", "grep"))["tool_calls"]}),
            (8, {"acp_identity": {}}),
        ]:
            with self.subTest(index=index, fields=fields):
                live, archive = self.compacted()
                archive[index].update(fields)
                self.with_archive(live, archive)
                data = self.scan()
                self.assertEqual(data["totals"]["rows"], 2)
                self.assertEqual(data["archives"], {"rejected": 1})
        p, side = self.with_archive(*self.compacted())
        side.write_text("broken")
        self.assertEqual(self.scan()["archives"], {"rejected": 1})
        side.unlink()
        side.symlink_to(p)
        self.assertEqual(self.scan()["archives"], {"rejected": 1})

    def test_manual_rewind_and_pending_transaction(self):
        live, archive = self.compacted()
        live.pop(5)
        p, _ = self.with_archive(live, archive)
        self.assertEqual(self.scan()["totals"]["rows"], 2)
        Path(str(p) + ".rewind_txn.json").touch()
        self.assertEqual(self.scan()["skipped"], {"pending_rewind": 1})

    def test_legacy_archive_overlapping_tail_and_new_identical_calls(self):
        live, archive = self.compacted()
        call = assistant(("x", "bash"))
        pair = [call, result("x", "same")]
        old = [archive[1], *pair, archive[5], *pair, *pair]
        new = [live[1], *pair, live[5], dict(live[1], prompt_index=3), *pair]
        self.with_archive(new, old, 3)
        data = self.scan()
        self.assertEqual(data["totals"]["rows"], 4)
        self.assertEqual(data["totals"]["archive_only_rows"], 2)
        self.assertEqual(data["totals"]["active_rows"], 2)

    def test_cancel_upgrade_matches_rust_without_merging_later_identical_calls(self):
        path = self.write("migrated_v4", [], 4)
        old = Path(str(path) + ".rewind_history")
        original = GOLDEN.with_name("migrated_v4.jsonl").read_bytes()
        archive = GOLDEN.with_name("migrated_v4.jsonl.rewind_history").read_bytes()
        old.write_bytes(archive)
        path.write_bytes(original)
        report = self.scan()
        self.assertEqual(report["archives"], {"merged": 1})
        self.assertEqual(report["totals"]["active_rows"], 2)
        self.assertEqual(report["totals"]["archive_only_rows"], 1)
        self.assertEqual(report["tools"]["bash"]["tokens"], 12)
        self.assertEqual(report, self.scan())
        for changed in [
            original.replace(b'"reason":"cancelled"', b'"reason":"fork_boundary"'),
            original.replace(b'"turn_id":"fork:', b'"turn_id":"other:', 1),
            original.replace(b'"history_epoch":1', b'"history_epoch":2', 1),
            original.replace(b'"content":"same"', b'"content":"other"', 1),
            original.replace(b'"source":"observed"', b'"source":"synthetic"', 1),
            original.replace(b'"prompt_index":3', b'"prompt_index":2'),
            original.rsplit(b'{"type":"turn_aborted"', 1)[0],
        ]:
            path.write_bytes(changed)
            data = self.scan()
            self.assertEqual(data["archives"], {"rejected": 1})
            if b'"source":"synthetic"' in changed:
                self.assertEqual(data["totals"]["rows"], 1)
                self.assertEqual(data["excluded"]["synthetic"]["rows"], 1)
            else:
                self.assertEqual(data["totals"]["rows"], 2)
        path.write_bytes(original)
        old.write_bytes(
            archive.replace(b'"content":"same"', b'"content":"interrupted"', 1)
        )
        data = self.scan()
        self.assertEqual(data["archives"], {"merged": 1})
        self.assertEqual(data["totals"]["rows"], 2)
        self.assertEqual(data["excluded"]["legacy_interrupted"]["rows"], 1)

    def test_verified_tool_preview_keeps_only_one_execution(self):
        live, archive = self.compacted()
        original = "中" * 90
        prefix = "中" * 5
        preview = prefix + "\n[... truncated 255 bytes ...]"
        archive[-1]["content"] = original
        live[4]["content"] = preview
        self.with_archive(live, archive)
        report = self.scan()
        self.assertEqual(report["archives"], {"merged": 1})
        self.assertEqual(report["totals"]["active_rows"], 2)
        self.assertEqual(report["totals"]["archive_only_rows"], 1)
        self.assertEqual(report["totals"]["active_tokens"], len(preview) + 4)
        for changes in [
            {"content": preview.replace("255", "254")},
            {"content": "另" + preview[1:]},
            {"ok": False},
            {"display": {"file_read_evidence": {}}},
        ]:
            copy = list(live)
            copy[4] = dict(copy[4], **changes)
            self.with_archive(copy, archive)
            self.assertEqual(self.scan()["archives"], {"rejected": 1})

    def test_legacy_recapture_needs_a_unique_later_user_and_an_exact_tail(self):
        p = self.write("migrated_v4", [], 4)
        p.write_bytes(GOLDEN.with_name("migrated_v4.jsonl").read_bytes())
        old = Path(str(p) + ".rewind_history")
        archive = GOLDEN.with_name("migrated_v4.jsonl.rewind_history").read_bytes()
        later = [
            {"type": "user", "content": "again", "prompt_index": 3},
            assistant(("x", "bash")),
            {"type": "tool_result", "tool_call_id": "x", "content": "same"},
        ]

        def capture(more):
            old.write_bytes(
                archive + b"".join((json.dumps(row) + "\n").encode() for row in more)
            )
            return self.scan()

        report = capture(later)
        self.assertEqual(report["archives"], {"merged": 1})
        self.assertEqual(report["totals"]["rows"], 3)
        self.assertEqual(report["totals"]["archive_only_rows"], 1)
        for changed in [
            [dict(later[0], content="changed"), *later[1:]],
            [*later[:-1], dict(later[-1], content="changed")],
            [*later, *later],
        ]:
            self.assertEqual(capture(changed)["archives"], {"rejected": 1})

    def test_agent_message_or_first_required_sample_can_upgrade_before_cancel(self):
        path = self.write("migrated_v4", [], 4)
        old = Path(str(path) + ".rewind_history")
        old.write_bytes(
            GOLDEN.with_name("migrated_v4.jsonl.rewind_history").read_bytes()
        )
        rows = [
            json.loads(line)
            for line in GOLDEN.with_name("migrated_v4.jsonl")
            .read_bytes()
            .splitlines()[1:-1]
        ]
        agent = next(
            value
            for line in GOLDEN.with_name("tool_result_wire_cases.jsonl")
            .read_text()
            .splitlines()
            if (value := json.loads(line)["item"])["type"] == "agent_message"
        )
        self.write("migrated_v4", [*rows, agent], 4)
        self.assertEqual(self.scan()["archives"], {"merged": 1})
        # The first real sample reserves sequence 1, then the writer gives
        # the copied prefix sequence 2. Both groups use the same provider ID.
        batches = [i for i, r in enumerate(rows) if r["type"] == "tool_batch_identity"]
        a, b = batches
        rows[a], rows[b] = rows[b], rows[a]
        rows[a + 1], rows[b + 1] = rows[b + 1], rows[a + 1]
        rows[a]["turn_id"] = rows[b]["turn_id"]
        rows[b]["turn_id"] = "real-turn"
        self.write("migrated_v4", rows, 4)
        result = self.scan()
        self.assertEqual(result["archives"], {"merged": 1})
        self.assertEqual(result["totals"]["rows"], 3)
        for change in [
            {"turn_id": rows[a]["turn_id"]},
            {"executor_id": "foreign"},
            {"history_epoch": 2},
        ]:
            invalid = list(rows)
            invalid[b] = dict(rows[b], **change)
            self.write("migrated_v4", invalid, 4)
            self.assertEqual(self.scan()["archives"], {"rejected": 1})

    def test_rust_compaction_fixture_keeps_distinct_batches(self):
        p = self.write("long", [], 4)
        for suffix in ("", ".rewind_history"):
            f = GOLDEN.with_name("compacted_v4.jsonl" + suffix)
            Path(str(p) + suffix).write_bytes(f.read_bytes())
        data = self.scan()
        self.assertEqual(data["archives"], {"merged": 1})
        self.assertEqual(data["totals"]["active_rows"], 1)
        self.assertEqual(data["totals"]["archive_only_rows"], 1)
        self.assertEqual(data["tools"]["bash"]["tokens"], 8)
        self.assertEqual(data["totals"]["visible_tokens"], 4)
        self.assertEqual(data["totals"]["assistant_points"], 2)
        self.assertEqual(data["totals"]["prefix_tokens"], 4)
        self.assertEqual(data["totals"]["projected_prefix_tokens"], 4)

    def test_summary_display_projection_and_legacy_boundaries(self):
        rows = [
            json.loads(line)
            for line in GOLDEN.with_name("compacted_v4.jsonl")
            .read_bytes()
            .splitlines()[1:]
        ]
        summary, copy, answer = rows[-3:]
        self.write("sample", [rows[0], summary, copy], 4)
        self.assertEqual(self.scan()["totals"]["assistant_points"], 0)
        legacy = dict(copy["display"])
        del legacy["fallback"]
        old_copy = dict(copy, display=legacy)
        cases = [
            json.loads(line)["item"]
            for line in GOLDEN.with_name("tool_result_wire_cases.jsonl")
            .read_text()
            .splitlines()
        ]
        deliveries = [
            next(r for r in cases if r["type"] == kind)
            for kind in ("agent_message", "background_task_notice")
        ]
        for tail, hidden in [
            ([summary, *deliveries, old_copy], True),
            ([dict(summary, content=summary["content"] + "\u3000"), old_copy], True),
            ([dict(summary, content=summary["content"] + "\x1c"), old_copy], False),
            ([dict(summary, compaction_summary=False), old_copy], False),
            ([summary, dict(summary, content="invalid"), old_copy], False),
            ([summary, dict(copy, display=None, display_copy=True)], False),
            ([summary, dict(copy, display=dict(legacy, fallback="notice"))], False),
            ([summary, dict(copy, display=dict(legacy, id="fallback-invalid"))], False),
            ([summary, dict(copy, phase="commentary")], False),
            (
                [
                    summary,
                    dict(
                        copy,
                        display=dict(
                            copy["display"],
                            stream={"message_id": "x", "byte_offset": 0},
                        ),
                    ),
                ],
                False,
            ),
            ([summary, dict(old_copy, content=copy["content"] + " ")], False),
            ([summary, {"type": "user", "content": "new"}, old_copy], False),
            ([summary, answer, old_copy], False),
            ([dict(copy, display=dict(copy["display"], id="fork-x"))], True),
        ]:
            with self.subTest(tail=tail):
                self.write("sample", rows[:-3] + tail + [answer], 4)
                totals = self.scan()["totals"]
                points = 2 + sum(r["type"] == "assistant" for r in tail) - int(hidden)
                self.assertEqual(totals["assistant_points"], points)
                self.assertEqual(totals["prefix_tokens"], 4 * (points - 1))
                self.assertEqual(totals["rows"], 1)
        # A marker may never hide a real tool call or alter its binding.
        rows[3]["display"] = copy["display"]
        self.write("sample", rows, 4)
        self.assertEqual(self.scan()["totals"]["assistant_points"], 2)
        self.assertEqual(self.scan()["totals"]["rows"], 1)

    def test_recompaction_ignores_only_verified_display_in_archive_suffix(self):
        live, archive = self.compacted()
        copy = json.loads(
            GOLDEN.with_name("compacted_v4.jsonl").read_bytes().splitlines()[-2]
        )
        archive.append(copy)
        self.with_archive(live, archive)
        data = self.scan()
        self.assertEqual(data["archives"], {"merged": 1})
        self.assertEqual(data["totals"]["rows"], 3)
        self.assertEqual(data["totals"]["archive_only_rows"], 1)
        copy["display"]["fallback"] = "notice"
        self.with_archive(live, archive)
        self.assertEqual(self.scan()["archives"], {"rejected": 1})

    def test_archive_change_during_tokenization_rejects_mixed_snapshot(self):
        _, side = self.with_archive(*self.compacted())

        def count(text):
            side.write_text("changed")
            return len(text)

        report = measure.scan([self.cwd], self.root, count)
        self.assertEqual(report["skipped"], {"changed_during_scan": 1})
        self.assertEqual(report["totals"]["rows"], 0)
        self.assertEqual(report["archives"], {})

    def test_archive_cross_boundary_identity_collision_and_broken_active(self):
        live, archive = self.compacted()
        live[7:9] = archive[3:5]
        self.with_archive(live, archive)
        self.assertEqual(self.scan()["archives"], {"rejected": 1})
        live[4]["acp_identity"] = {}
        self.with_archive(live, archive)
        self.assertEqual(self.scan()["totals"]["rows"], 0)

    def test_fork_marker_and_untyped_summary_do_not_import_archive(self):
        live, archive = self.compacted()
        archive.insert(1, {"type": "turn_aborted", "reason": "fork_boundary"})
        self.with_archive(live, archive)
        self.assertEqual(self.scan()["archives"], {"rejected": 1})
        live[5].pop("compaction_summary")
        self.with_archive(live, archive[0:1] + archive[2:])
        self.assertEqual(self.scan()["archives"], {})
        self.assertEqual(self.scan()["totals"]["rows"], 2)
