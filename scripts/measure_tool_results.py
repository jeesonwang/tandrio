#!/usr/bin/env python3
# /// script
# requires-python = ">=3.10"
# dependencies = ["tiktoken==0.14.0"]
# ///
"""Measure retained Tandrio ToolResult text locally, without replaying commands.

    uv run scripts/measure_tool_results.py /path/to/workspace
    uv run scripts/measure_tool_results.py repo1 repo2 --json > report.json

Each run scans current top-level local histories, including newly created sessions.
Verified pre-summary results are counted once. Request projections use live rows only.
Reports are snapshots, not increments. Do not sum reports from overlapping runs.
The first run may download the public tokenizer vocabulary. No session data is
sent to a provider. Output never includes content, paths, IDs or custom tool names.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from itertools import chain
from pathlib import Path
from typing import Callable

from tool_result_archive import recover_archive, verify_stable
from tool_result_history import (
    HistoryError,
    is_synthetic_repair,
    read_history as read_history,
    read_transcript,
    reject_constant,
    require,
    uint,
    v4_pairs,
)
from tool_result_projection import Projection, digest as is_digest, executed

TokenCount = Callable[[str], int]
ENCODING = "o200k_base"
BUILTINS = {
    "bash",
    "grep",
    "read_file",
    "list_dir",
    "load_skill",
    "write_file",
    "edit_file",
    "todo_write",
    "tool_call",
    "tool_search",
    "spawn_agent",
    "wait_agent",
    "list_agents",
    "send_agent_message",
    "interrupt_agent",
    "ask_user",
    "kill_task",
    "get_task_output",
    "read_mcp_resource",
}


def legacy_pairs(rows):
    """Mirror chat::identity_batch::legacy_observed_calls, including group rejection."""
    calls, results = {}, []
    ambiguous = False
    for row in rows + [{"type": "user"}]:
        kind = row["type"]
        if kind in ("user", "turn_aborted") or (kind == "assistant" and results):
            valid = not calls and not ambiguous
            for result, call in results:
                reason = None if valid else "ambiguous_legacy"
                # Check the row's own format, even when the active transcript
                # has moved to V4 since this archive was captured.
                if valid and is_synthetic_repair(result):
                    reason = "legacy_interrupted"
                yield result, call if valid else None, reason
            calls, results, ambiguous = {}, [], False
        if kind == "assistant":
            for call in row.get("tool_calls", []):
                key = call["id"]
                ambiguous |= not key or key in calls
                calls[key] = call
        elif kind == "tool_result":
            call = calls.pop(row["tool_call_id"], None)
            ambiguous |= call is None
            results.append((row, call))


def is_json_container(text):
    try:
        return isinstance(
            json.loads(text, parse_constant=reject_constant), (dict, list)
        )
    except (ValueError, RecursionError):
        return False


def legacy_target(raw):
    # Match resolve_persisted_tool_call. Repair controls and invalid escapes in
    # strings only. Never synthesize closing quotes or missing object members.
    try:
        try:
            envelope = json.loads(raw, parse_constant=reject_constant)
        except ValueError:
            parts = re.split(r'("(?:[^"\\]|\\.)*")', raw, flags=re.DOTALL)
            for i in range(1, len(parts), 2):
                parts[i] = re.sub(
                    r'\\(["\\/bfnrtu])|\\', lambda m: m[0] if m[1] else "\\\\", parts[i]
                )
            envelope = json.loads(
                "".join(parts), strict=False, parse_constant=reject_constant
            )
        if set(envelope) != {"name", "arguments"} or not isinstance(
            envelope["arguments"], dict
        ):
            return None
        name = envelope["name"].strip()
    except (TypeError, KeyError, ValueError, AttributeError, RecursionError):
        return None
    if len(name) >= 2 and name[0] == name[-1] and name[0] in "\"'":
        name = name[1:-1].strip()
    if name[:5].lower() == "mcp__" and "__" in name[5:]:
        name = name[5:]
    if not name or name.lower() in ("tool_call", "tool_search"):
        return None
    return name.lower() if name.isascii() and name.lower() in BUILTINS else name


def classify(call, row):
    display = row["display"] if isinstance(row.get("display"), dict) else {}
    meta = executed(row)
    name = call["name"]
    if name == "tool_call":
        if row["content"].startswith(
            ("[tool_call bridge refused] ", 'Tool call "tool_call" was not executed:')
        ):
            return "tool_call"
        if meta:
            if not meta.get("bridged") or meta["name"].lower() == "tool_call":
                return "tool_call"
            name = meta["name"]
        else:
            name = legacy_target(call["arguments"])
            if not name and display.get("type") != "mcp":
                return None
    elif meta and (meta.get("bridged") or meta["name"] != name):
        return None
    if (meta and meta["origin"] == "mcp") or (
        not meta and display.get("type") == "mcp"
    ):
        return "mcp_json" if is_json_container(row["content"]) else "mcp_other"
    return name if name in BUILTINS else "other"


def match_line(line):
    # grep::numbered_line_info accepts leading ASCII whitespace and a usize.
    m = re.match(r"[ \t\r\f\n]*([0-9]+):", line)
    if not m:
        return False
    digits = m[1].lstrip("0") or "0"
    return len(digits) <= 20 and uint(int(digits))


def signals(name, row):
    """Surface opportunities, without asserting that a row is safe to transform."""
    text = row["content"]
    display = row.get("display")
    data = display.get("data") if isinstance(display, dict) else None
    if not isinstance(data, dict):
        data = {}
    if row.get("images"):
        yield "with_images"
    if re.search(r"\n\[(?:\.\.\. )?truncated \d+ bytes", text):
        yield "truncation_marker"
    if name == "bash":
        if data.get("task_id"):
            yield "background"
        if "[Showing " in text and "output truncated at " in text:
            yield "foreground_footer"
        if "\x1b[" in text:
            yield "ansi_csi"
        lines = text.splitlines(keepends=True)
        if any(a == b for a, b in zip(lines, lines[1:])):
            yield "repeated_lines"
        if any(
            lines[i : i + k] == lines[i + k : i + 2 * k]
            for k in range(2, 17)
            for i in range(len(lines) - 2 * k + 1)
        ):
            yield "repeated_blocks"
    if name in ("grep", "read_file", "list_dir") and data.get("truncated"):
        yield "display_truncated"
    if name == "mcp_json":
        # Skip complete JSON string tokens, including escaped quotes.
        if re.search(r"[ \t\r\n]", re.sub(r'"(?:[^"\\]|\\.)*"', '""', text)):
            yield "outside_whitespace"
    if name.startswith("mcp_") and row.get("ok") is False:
        yield "errors"


@dataclass
class Measurements:
    totals: Counter = field(default_factory=Counter)
    tools: dict = field(default_factory=lambda: defaultdict(Counter))
    excluded: dict = field(default_factory=lambda: defaultdict(Counter))
    sizes: list = field(default_factory=list)

    def add(self, session):
        self.totals.update(session.totals)
        self.sizes.extend(session.sizes)
        for name, stats in session.tools.items():
            self.tools[name].update(stats)
        for reason, stats in session.excluded.items():
            self.excluded[reason].update(stats)

    def report(self):
        sizes = sorted(self.sizes)
        total = self.totals["tokens"]
        totals = {
            "scanned_sessions": 0,
            "measured_sessions": 0,
            "excluded_only_sessions": 0,
            "empty_sessions": 0,
            "rows": len(sizes),
            "tokens": total,
            "active_rows": 0,
            "active_tokens": 0,
            "archive_only_rows": 0,
            "archive_only_tokens": 0,
            "visible_rows": 0,
            "visible_tokens": 0,
            "reference_savings": 0,
            "assistant_points": 0,
            "prefix_tokens": 0,
            "projected_prefix_tokens": 0,
            **self.totals,
        }
        if totals.get("measured_sessions"):
            incomplete = bool(
                totals.get("cache_incomplete_sessions") or totals.get("missing_usage")
            )
            totals["cache_counts_incomplete"] = incomplete
            totals["cached_input_tokens"] = (
                None if incomplete else totals.get("known_cached_input_tokens", 0)
            )
        return {
            "totals": totals,
            "bytes": {
                f"p{p}": sizes[math.ceil(len(sizes) * p / 100) - 1] if sizes else None
                for p in (50, 95, 100)
            },
            "tools": {
                name: dict(
                    stats,
                    percent=round(100 * stats["tokens"] / total, 2) if total else None,
                )
                for name, stats in sorted(self.tools.items())
            },
            "excluded": dict(self.excluded),
        }


def pairs_for(version, rows):
    return v4_pairs(rows) if version == 4 else legacy_pairs(rows)


def measure(
    version: int,
    rows: list[dict],
    count: TokenCount,
    excluded=frozenset(),
    *,
    archived=(),
) -> Measurements:
    stats = Measurements()
    totals = stats.totals
    projection = Projection()
    # Count positions in the same selected sequence as RequestBuilder. Keep
    # the stored population separate so visibility cannot change its denominator.
    pairs = pairs_for(version, rows)
    preceding = {}
    visible = True
    for row in rows:
        if row["type"] == "user":
            visible = row.get("prompt_index") not in excluded
        if visible and row["type"] == "assistant" and not row.get("display_copy"):
            totals["assistant_points"] += 1
        if row["type"] == "tool_result":
            preceding[id(row)] = totals["assistant_points"] if visible else None
    for row, call, reason in chain(archived, pairs):
        text = row["content"]
        tokens = count(text)
        name = None if reason else classify(call, row)
        if name is None:
            stats.excluded[reason or "unknown_identity"].update(rows=1, tokens=tokens)
            continue
        size = len(text.encode())
        images = len(row.get("images", []))
        ok = row.get("ok") is True
        stats.sizes.append(size)
        confirmed = executed(row) is not None
        totals.update(
            rows=1,
            bytes=size,
            tokens=tokens,
            text_ledger_tokens=(size + 3) // 4,
            image_count=images,
            ledger_tokens=(size + 24000 * images + 3) // 4,
            ok=int(ok),
            ok_tokens=tokens if ok else 0,
            metadata=int(confirmed),
            inferred=int(not confirmed),
        )
        tool = stats.tools[name]
        tool.update(rows=1, ok=int(ok), bytes=size, tokens=tokens)
        evidence = "confirmed" if confirmed else "inferred"
        tool[evidence] += 1
        tool[evidence + "_tokens"] += tokens
        outcome = row.get("outcome")
        if outcome in ("failed", "denied", "cancelled", "skipped", "timed_out"):
            tool[outcome] += 1
            tool[outcome + "_tokens"] += tokens
        for signal in signals(name, row):
            tool[signal] += 1
            tool[signal + "_tokens"] += tokens
        if name == "grep":
            tool["matches"] += sum(map(match_line, text.split("\n")))
        if id(row) not in preceding:
            totals.update(archive_only_rows=1, archive_only_tokens=tokens)
            continue
        totals.update(active_rows=1, active_tokens=tokens)
        if preceding[id(row)] is None:
            totals.update(hidden_rows=1, hidden_tokens=tokens)
            continue
        notice = projection.observe(call, row)
        projected = count(notice) if notice else tokens
        following = totals["assistant_points"] - preceding[id(row)]
        totals.update(
            visible_rows=1,
            visible_tokens=tokens,
            reference_savings=tokens - projected,
            prefix_tokens=tokens * following,
            projected_prefix_tokens=projected * following,
        )
        if notice:
            tool.update(references=1, reference_savings=tokens - projected)
    return stats


def sidecar(path, suffix):
    file = path.with_name(path.name + suffix)
    if file.is_symlink() or not file.is_file():
        raise ValueError
    with file.open("rb") as stream:
        raw = stream.read(16 * 1024 * 1024 + 1)
    if len(raw) > 16 * 1024 * 1024:
        raise ValueError
    return json.loads(raw, parse_constant=reject_constant)


def context(path, rows):
    """Keep model visibility and optional usage independent of row validation."""
    stats = Counter()
    epoch = 0
    try:
        meta = sidecar(path, ".meta.json")
        require(uint(meta["schema_version"]) and meta["schema_version"] == 2)
        usage = meta["usage"]
        require(
            all(
                uint(usage[k])
                for k in (
                    "estimate_at_last_response",
                    "estimated_since_model",
                    "usage_anchor_item_count",
                )
            )
        )
        require(usage["last_usage_completeness"] in ("missing", "partial", "complete"))
        require(
            usage.get("last_input_tokens") is None or uint(usage["last_input_tokens"])
        )
        # Rust deserializes this optional signal along with the ledger. Its
        # input was counted already in total_input_tokens.
        pending = usage.get("deferred_overflow")
        if pending is not None:
            require(
                isinstance(pending, dict)
                and is_digest(pending.get("projection"))
                and is_digest(pending.get("prefix"))
                and (
                    pending.get("input_tokens") is None or uint(pending["input_tokens"])
                )
            )
        total, cached = (
            usage.get("total_input_tokens", 0),
            usage.get("total_cached_input_tokens", 0),
        )
        incomplete = usage.get("cache_counts_incomplete", True)
        require(uint(total) and uint(cached) and type(incomplete) is bool)
        require(uint(meta.get("history_epoch", 0)))
        epoch = meta.get("history_epoch", 0)
        if total == 0 and usage.get("last_input_tokens") is None:
            incomplete = False
        stats.update(
            usage_sessions=1,
            input_tokens=total,
            known_cached_input_tokens=cached,
            cache_complete_sessions=int(not incomplete),
            cache_incomplete_sessions=int(incomplete),
        )
    except (OSError, ValueError, KeyError, TypeError, AttributeError, RecursionError):
        stats["missing_usage"] += 1
    try:
        ctx = sidecar(path, ".model-context")
        prompts, excluded = ctx.get("prompts", {}), ctx.get("excluded", [])
        require(isinstance(prompts, dict) and all(map(uint, prompts.values())))
        require(
            isinstance(excluded, list) and all(isinstance(i, str) for i in excluded)
        )
        require(uint(ctx.get("history_epoch", 0)))
        if ctx.get("history_epoch", 0) == epoch:
            live = {
                r["prompt_index"]
                for r in rows
                if r["type"] == "user" and r.get("prompt_index") is not None
            }
            indexes = live.intersection(prompts.get(k) for k in excluded)
            if indexes:
                stats["sessions_with_exclusions"] += 1
                return indexes, stats
    except (OSError, ValueError, TypeError, AttributeError, RecursionError):
        stats["missing_context"] += 1
    return set(), stats


def scan(workspaces: list[Path], sessions_root: Path, count: TokenCount) -> dict:
    aggregate = Measurements()
    files, skipped, summaries, archives = Counter(), Counter(), [], Counter()
    snapshot = hashlib.sha256()
    for cwd in sorted({str(p.resolve(strict=True)) for p in workspaces}):
        directory = sessions_root / hashlib.sha256(cwd.encode()).hexdigest()[:16]
        if not directory.is_dir() or directory.is_symlink():
            skipped["missing_workspace_directory"] += 1
            continue
        for path in sorted(directory.glob("*.jsonl")):
            try:
                if path.is_symlink() or not path.is_file():
                    skipped["not_regular"] += 1
                    continue
                manifest = sidecar(path, ".manifest.json")
                if (
                    manifest.get("child")
                    or manifest.get("parent_session_id")
                    or path.with_name(path.name + ".fork-identities.json").exists()
                ):
                    skipped["child_or_fork"] += 1
                    continue
                if (
                    manifest["roots"][0] != cwd
                    or manifest.get("namespace", "local") not in ("native", "local")
                    or manifest.get("session_id", path.stem) != path.stem
                ):
                    skipped["workspace_mismatch"] += 1
                    continue
                live = read_transcript(
                    path, compare_items=os.path.lexists(str(path) + ".rewind_history")
                )
                verify_stable(path, live)
                version, recovered = live.version, live.recovered
                archived, digest, archive_status, archive_stamp = recover_archive(
                    path, live, pairs_for
                )
                excluded, usage = context(path, live.rows)
                session = measure(
                    version, live.rows, count, excluded, archived=archived
                )
                verify_stable(path, live, archive_stamp)
                del live, archived
            except HistoryError as error:
                skipped[str(error)] += 1
                continue
            except (
                OSError,
                ValueError,
                KeyError,
                IndexError,
                TypeError,
                AttributeError,
                RecursionError,
            ):
                # Never print exception details, which may contain private transcript data.
                skipped["unreadable_or_invalid"] += 1
                continue
            files[f"v{version}"] += 1
            snapshot.update(digest)
            session.totals["scanned_sessions"] += 1
            session.totals["recovered_lines"] += recovered
            if session.sizes:
                session.totals["measured_sessions"] += 1
                session.totals.update(usage)
            elif session.excluded:
                session.totals["excluded_only_sessions"] += 1
            else:
                session.totals["empty_sessions"] += 1
            if archive_status:
                archives[archive_status] += 1
            summaries.append(
                {"schema": version, "archive": archive_status, **session.report()}
            )
            aggregate.add(session)
    return {
        "encoding": ENCODING,
        "snapshot_sha256": snapshot.hexdigest(),
        "files": dict(files),
        "skipped": dict(skipped),
        "archives": dict(archives),
        "sessions": summaries,
        **aggregate.report(),
    }


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "workspaces",
        nargs="*",
        type=Path,
        default=[Path.cwd()],
        help="local workspace directories (default: current directory)",
    )
    home = Path(os.environ.get("TANDRIO_HOME") or Path.home() / ".tandrio")
    parser.add_argument(
        "--sessions-root",
        type=Path,
        default=home / "sessions",
        help="parent of hashed workspace directories (default: $TANDRIO_HOME/sessions)",
    )
    parser.add_argument(
        "--json", action="store_true", help="emit a machine-readable aggregate snapshot"
    )
    args = parser.parse_args()
    try:
        import tiktoken
    except ImportError:
        parser.error("install tiktoken==0.14.0 or run this script with uv run")
    try:
        enc = tiktoken.get_encoding(ENCODING)
    except Exception:
        parser.error(
            "cannot load the o200k_base vocabulary; check the local tiktoken cache"
        )
    if not all(p.is_dir() for p in args.workspaces):
        parser.error("workspace must be an existing directory")
    report = scan(
        args.workspaces, args.sessions_root, lambda text: len(enc.encode_ordinary(text))
    )
    report["tiktoken"] = getattr(tiktoken, "__version__", "unknown")
    if args.json:
        print(json.dumps(report, sort_keys=True, indent=2))
    else:
        print(
            f"{report['totals'].get('measured_sessions', 0)} sessions with measured results | {ENCODING}"
        )
        for key in ("files", "skipped", "archives", "excluded", "totals", "bytes"):
            print(key, report[key])
        print("tool                  rows     ok       bytes     tokens    share")
        for name, stats in report["tools"].items():
            share = "n/a" if stats["percent"] is None else f"{stats['percent']:.2f}%"
            print(
                f"{name:20} {stats['rows']:5} {stats['ok']:6} {stats['bytes']:11} {stats['tokens']:10} {share:>8}"
            )
            details = {
                k: v
                for k, v in stats.items()
                if k not in ("rows", "ok", "bytes", "tokens", "percent")
            }
            if details:
                print(" ", details)
        print(
            "Signal tokens cover matching rows, not savings. Prefix totals are estimates."
        )
    return 0 if report["files"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
