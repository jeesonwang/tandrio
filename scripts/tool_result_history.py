"""Read-only subset of chat::persist and identity_batch for offline measurement."""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re

MAX_LINE = 16 * 1024 * 1024
U64 = (1 << 64) - 1
SLOT = {"assistant_offset", "raw_index", "provider_call_id", "display_id"}
CONTINUATION_PREFIX = (
    "This session is being continued from a previous conversation that ran out of context. "
    "The summary below covers the earlier portion of the conversation.\n\n"
)
LEGACY_FALLBACK = re.compile(
    r"fallback-(?i:[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12})"
)
# Rust str::trim uses Unicode White_Space. Python additionally strips U+001C–001F.
RUST_WHITESPACE = "\t\n\v\f\r \x85\xa0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"


class HistoryError(ValueError):
    """Only fixed reason codes, never untrusted data, may enter the report."""


def require(ok, reason="invalid_history"):
    if not ok:
        raise HistoryError(reason)


def uint(n):
    return type(n) is int and 0 <= n <= U64


# Exact sentinels from protocol::is_interrupted_tool_result.
INTERRUPTED = {
    "interrupted",
    "Tool result unavailable: the session was interrupted before this call's outcome was recorded. "
    "The call may or may not have executed, and side effects may already have occurred. "
    "Before retrying, verify the current state (e.g. git history, file contents, or remote state). Do not repeat the call blindly.",
    "The session was interrupted while awaiting approval. This call did not execute. Request approval again if the action is still needed.",
    "The session was interrupted while asking the user a question. No answer was recorded. Do not infer an answer. Ask again if the information is still needed.",
}


def is_synthetic_repair(row):
    return (
        row["content"] in INTERRUPTED
        and not row.get("images")
        and all(row.get(k) is None for k in ("ok", "display", "outcome", "control"))
    )


def strings(obj, *fields):
    return all(isinstance(obj.get(k), str) for k in fields)


def reject_constant(_):
    raise ValueError("non-JSON number")


def optional_strings(obj, *fields):
    require(all(obj.get(k) is None or isinstance(obj[k], str) for k in fields))


def check_task(entry, *, report):
    require(strings(entry, "task_id"))
    for key in ("exit_code", "signal"):
        n = entry.get(key)
        require(n is None or (type(n) is int and -(2**31) <= n < 2**31))
    require(type(entry.get("cleanup_unconfirmed", False)) is bool)
    terminal = (
        "completed",
        "failed",
        "timed_out",
        "stopped_by_user",
        "stopped_by_model",
        "session_closed",
        "interrupted_on_restart",
        "unknown",
    )
    if report:
        require(entry["status"] in (*terminal, "running"))
        optional_strings(entry, "command_summary")
        require(
            entry.get("phase") in (None, "starting", "running", "draining", "terminal")
        )
        require(
            entry.get("termination_reason")
            in (
                None,
                "exited",
                "signaled",
                "timed_out",
                "user_stopped",
                "model_stopped",
                "session_closed",
                "interrupted_on_restart",
                "wait_error",
                "unknown",
            )
        )
        require(type(entry.get("output_drain_incomplete", False)) is bool)
    else:
        require(
            entry["status"] in (*terminal, "wait_error") and strings(entry, "label")
        )
        optional_strings(entry, "output_note")
        require(entry.get("duration_ms") is None or uint(entry["duration_ms"]))


def check_agent(row):
    require(
        uint(row["notice_seq"])
        and strings(
            row,
            "message_id",
            "sender_session_id",
            "sender_path",
            "recipient_session_id",
            "recipient_path",
            "body",
        )
    )
    require(row["kind"] in ("message", "followup", "turn_result"))
    optional_strings(row, "turn_id")
    require(row.get("status") in (None, "completed", "errored", "interrupted"))
    require(type(row.get("truncated", False)) is bool)
    tasks = row.get("background_tasks")
    if tasks is not None:
        require(strings(tasks, "owner_agent_path"))
        require(
            tasks.get("reason")
            in (
                None,
                "reminder_limit",
                "max_turns",
                "stationarity",
                "context_limit",
                "delivery_error",
                "missing_report",
            )
        )
        for key in ("detached_running", "detached_finished", "unresolved"):
            entries = tasks.get(key, [])
            require(isinstance(entries, list))
            for entry in entries:
                check_task(entry, report=True)


def check_user(row):
    require(row.get("prompt_index") is None or uint(row["prompt_index"]))
    optional_strings(row, "created_at", "user_authored_text")
    require(type(row.get("interjection", False)) is bool)
    skill = row.get("skill_invocation")
    if skill is not None:
        require(uint(skill["version"]) and skill["version"] < 2**32)
        require(
            strings(
                skill,
                "name",
                "source",
                "base_directory",
                "original_input",
                "args_preview",
                "body_preview",
            )
            and type(skill["body_truncated"]) is bool
        )
    client = row.get("client_message")
    if client is not None:
        require(strings(client, "message_id") and uint(client["history_epoch"]))
        ref = client["content_ref"]
        require(strings(ref, "relative_path", "sha256") and uint(ref["bytes"]))


def check_assistant(row):
    require(isinstance(row.get("tool_calls", []), list))
    for call in row.get("tool_calls", []):
        require(strings(call, "id", "name", "arguments"))
    optional_strings(row, "created_at", "phase")
    require(row.get("phase") is None or row["phase"].strip())
    require(
        row.get("responses_tool_ids_paired") is None
        or type(row["responses_tool_ids_paired"]) is bool
    )
    display = row.get("display")
    if display is not None:
        source = display["source"]
        require(strings(display, "id") and uint(source["history_epoch"]))
        require(display.get("fallback") in (None, "compaction_summary", "notice"))
        require(strings(source["owner"], "session_id"))
        optional_strings(source["owner"], "turn_id", "executor_id")
        stream = display.get("stream")
        if stream is not None:
            require(strings(stream, "message_id") and uint(stream["byte_offset"]))


def check_item(row):
    kind = row["type"]
    if kind in ("user", "assistant", "tool_result", "system", "system_reminder"):
        require(strings(row, "content"))
    if kind in ("user", "tool_result"):
        images = row.get("images", [])
        require(isinstance(images, list))
        for image in images:
            if not isinstance(image, str):
                optional_strings(image, "path", "url")
                key = image["kind"]
                require(key in ("path", "url") and strings(image, key) and image[key])
    if kind == "user":
        check_user(row)
    elif kind == "assistant":
        check_assistant(row)
    elif kind == "tool_result":
        require(strings(row, "tool_call_id"))
        require(row.get("ok") is None or type(row["ok"]) is bool)
        control = row.get("control")
        if control is not None:
            require(strings(control, "question_id", "call_id", "message"))
            require(uint(control["version"]) and control["version"] < 2**32)
            require(type(control.get("consumed", False)) is bool)
        require(
            row.get("outcome")
            in (
                None,
                "succeeded",
                "failed",
                "denied",
                "skipped",
                "cancelled",
                "timed_out",
            )
        )
    elif kind in ("reasoning", "backend_tool_call"):
        scope = row["scope"]
        require(strings(scope, "provider_id", "model"))
        require(scope["backend"] in ("chat_completions", "responses", "messages"))
        if kind == "backend_tool_call":
            require(strings(row, "id", "name") and strings(row, "raw"))
            optional_strings(row, "summary")
        else:
            optional_strings(row, "text", "encrypted", "id", "raw")
            require(row.get("duration_ms") is None or uint(row["duration_ms"]))
        if row.get("raw") is not None:
            # ProviderRawItem is a string containing one JSON object.
            require(
                isinstance(json.loads(row["raw"], parse_constant=reject_constant), dict)
            )
    elif kind == "turn_aborted":
        require(strings(row, "reason"))
    elif kind == "agent_message":
        check_agent(row)
    elif kind == "background_task_notice":
        require(
            uint(row["notice_seq"])
            and strings(row, "delivery_id", "summary")
            and uint(row.get("remaining_pending", 0))
            and isinstance(row["entries"], list)
        )
        for entry in row["entries"]:
            check_task(entry, report=False)
    elif kind == "route":
        require(strings(row, "provider", "model"))
        optional_strings(row, "thinking")
        if row.get("thinking") is not None:
            require(
                row["thinking"].isascii()
                and row["thinking"].lower()
                in ("off", "minimal", "low", "medium", "high", "xhigh", "max")
            )
    elif kind == "system_reminder":
        require(type(row.get("compaction_summary", False)) is bool)
        pairs = row.get("fork_file_invalidations", [])
        require(isinstance(pairs, list))
        for pair in pairs:
            require(
                isinstance(pair, list)
                and len(pair) == 2
                and all(map(uint, pair))
                and pair[0] < 2**16
            )
    elif kind == "session_meta":
        optional_strings(row, "title")
        require(type(row.get("manual", False)) is bool)
        require(row.get("creation_source") in (None, "interactive", "headless"))
    else:
        require(kind == "system")


def identity(record, fields):
    require(
        set(record) == fields and uint(record["version"]) and record["version"] == 1,
        "invalid_identity",
    )


def batch_slots(record, window, displays):
    identity(
        record,
        {
            "type",
            "version",
            "batch_id",
            "turn_id",
            "executor_id",
            "history_epoch",
            "mode",
            "assistant_count",
            "entries",
        },
    )
    size = record["assistant_count"]
    require(uint(size) and 0 < size <= len(window))
    require(
        strings(record, "batch_id", "turn_id", "executor_id") and record["batch_id"]
    )
    require(uint(record["history_epoch"]) and record["mode"] in ("normal", "truncated"))
    require(isinstance(record["entries"], list) and record["entries"])
    seen, slots = set(), {}
    expected = (
        (i, j, call)
        for i, calls in enumerate(window[-size:])
        for j, call in enumerate(calls)
    )
    for entry, (i, j, call) in zip(record["entries"], expected, strict=True):
        require(set(entry) <= SLOT | {"selected", "sequence"})
        require(uint(entry["assistant_offset"]) and uint(entry["raw_index"]))
        require((entry["assistant_offset"], entry["raw_index"]) == (i, j))
        key = call["id"]
        require(entry["provider_call_id"] == key)
        selected = record["mode"] == "truncated" or not key or key not in seen
        seen.add(key)
        require(entry["selected"] is selected)
        display = entry.get("display_id")
        if selected:
            require(isinstance(display, str) and display and display not in displays)
            require(uint(entry.get("sequence")))
            displays.add(display)
            slots[i, j] = (call, display)
        else:
            require(display is None and entry.get("sequence") is None)
    return slots


def v4_pairs(rows):
    """Validate the entire transcript before publishing any observed pair."""
    window, slots, pairs = [], {}, []
    batches, displays = set(), set()
    active = previous = None
    aborted = False
    for row in rows:
        kind = row["type"]
        if kind in ("user", "assistant"):
            slots.clear()
            active = None
            aborted = False
            if kind == "assistant":
                window.append(row.get("tool_calls", []))
            else:
                window.clear()
        elif kind == "turn_aborted":
            # Identity validation still checks occupied slots, but observed_call_triples
            # closes the observation window on TurnAborted.
            aborted = True
        elif kind == "tool_batch_identity":
            require(previous == "assistant" and row["batch_id"] not in batches)
            slots = batch_slots(row, window, displays)
            active = row["batch_id"]
            batches.add(active)
            window.clear()
        elif kind == "tool_result":
            window.clear()
            if active is None:
                require("acp_identity" not in row, "invalid_binding")
                pairs.append((row, None, "unbound_v4"))
            else:
                binding = row.get("acp_identity")
                require(isinstance(binding, dict), "invalid_binding")
                identity(binding, SLOT | {"version", "batch_id", "source"})
                slot = binding["assistant_offset"], binding["raw_index"]
                require(all(map(uint, slot)) and slot in slots, "invalid_binding")
                call, display = slots.pop(slot)
                require(
                    active == binding["batch_id"]
                    and display == binding["display_id"]
                    and binding["provider_call_id"]
                    == row["tool_call_id"]
                    == call["id"],
                    "invalid_binding",
                )
                source = binding["source"]
                require(source in ("observed", "synthetic"))
                reason = "aborted" if aborted else None
                if source == "synthetic":
                    reason = "synthetic"
                pairs.append((row, call, reason))
        previous = kind
    return pairs


def ordinary_fragment(raw):
    """Probe top-level keys like persist::recoverable_v4_fragment, ignoring nested text."""
    suffix = raw.rsplit('"', 1)[-1]
    for token, minimum in [
        ('identity_watermark"', 1),
        ('tool_batch_identity"', 6),
        ('acp_identity"', 3),
    ]:
        if len(suffix) >= minimum and token.startswith(suffix):
            raw += token[len(suffix) :]
            break
    parser = json.JSONDecoder()
    pos = 0
    try:
        while True:
            pos = re.compile(r"\s*").match(raw, pos).end()
            if raw[pos] != ("{" if pos == 0 else ","):
                break
            pos = re.compile(r"\s*").match(raw, pos + 1).end()
            key, pos = parser.raw_decode(raw, pos)
            if key == "acp_identity":
                return False
            sep = re.compile(r"\s*:\s*").match(raw, pos)
            if not sep:
                break
            value, pos = parser.raw_decode(raw, sep.end())
            if key == "type" and value in ("identity_watermark", "tool_batch_identity"):
                return False
    except (ValueError, IndexError):
        pass
    return True


@dataclass
class Transcript:
    version: int
    rows: list[dict]
    digest: bytes
    recovered: int
    watermark: dict | None
    stamp: tuple


def file_stamp(stat):
    return stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns


def is_summary_copy(row, summary):
    """Mirror protocol::RequestBuilder::is_compaction_display_copy before reducing rows."""
    display = row.get("display")
    if (
        not display
        or row.get("tool_calls")
        or row.get("phase") is not None
        or display.get("stream") is not None
    ):
        return False
    if display.get("fallback") is not None:
        return display["fallback"] == "compaction_summary"
    return (
        bool(summary)
        and LEGACY_FALLBACK.fullmatch(display["id"]) is not None
        and row["content"] == "Compaction completed.\n\n" + summary
    )


def read_transcript(path: Path, *, compare_items=False) -> Transcript:
    digest, rows = hashlib.sha256(), []
    version, watermark, recovered = None, None, 0
    summary = None
    with path.open("rb") as stream:
        before = os.fstat(stream.fileno())
        while line := stream.readline(MAX_LINE + 2):
            digest.update(line)
            content = line.removesuffix(b"\n").removesuffix(b"\r")
            require(len(content) <= MAX_LINE, "oversized_line")
            try:
                text = content.decode().strip()
                if not text:
                    continue
                row = json.loads(text, parse_constant=reject_constant)
            except ValueError:
                if version in (2, 3) or (
                    version == 4
                    and not line.endswith(b"\n")
                    and ordinary_fragment(content.decode(errors="replace").strip())
                ):
                    recovered += 1
                    continue
                raise HistoryError("malformed_line") from None
            if version is None:
                require(
                    isinstance(row, dict) and set(row) == {"schema_version"},
                    "invalid_header",
                )
                version = row["schema_version"]
                require(uint(version) and version in (2, 3, 4), "unsupported_schema")
                continue
            kind = row.get("type") if isinstance(row, dict) else None
            if version == 4 and kind == "identity_watermark":
                identity(
                    row,
                    {"type", "version", "namespace", "history_epoch", "next_sequence"},
                )
                require(
                    not rows
                    and not watermark
                    and re.fullmatch("[0-9a-fA-F]{32}", row["namespace"])
                )
                require(uint(row["history_epoch"]) and uint(row["next_sequence"]))
                watermark = row
                continue
            if version == 4 and kind == "tool_batch_identity":
                require(watermark)
            else:
                try:
                    check_item(row)
                except (ValueError, KeyError, TypeError, AttributeError):
                    if version == 4:
                        raise
                    recovered += 1
                    continue
                if version == 4 and "acp_identity" in row:
                    require(watermark and kind == "tool_result", "invalid_binding")
                # Only a typed reminder can identify a pre-marker fallback.
                # Concurrent deliveries and envelope metadata may intervene.
                display_copy = kind == "assistant" and is_summary_copy(row, summary)
                if kind == "system_reminder":
                    if row.get("compaction_summary"):
                        body = row["content"]
                        summary = (
                            body[len(CONTINUATION_PREFIX) :].strip(RUST_WHITESPACE)
                            if body.startswith(CONTINUATION_PREFIX)
                            else None
                        )
                elif kind not in (
                    "route",
                    "session_meta",
                    "agent_message",
                    "background_task_notice",
                ):
                    summary = None
                if kind != "tool_result":
                    # Keep private non-tool content out of the retained scan state.
                    compact = {"type": kind}
                    if kind == "assistant":
                        compact["tool_calls"] = row.get("tool_calls", [])
                        if display_copy:
                            compact["display_copy"] = True
                    elif kind == "user":
                        compact["prompt_index"] = row.get("prompt_index")
                        compact["interjection"] = row.get("interjection", False)
                        compact["environment"] = (
                            row["content"].lstrip().startswith("<environment_context>")
                        )
                    elif kind == "system_reminder":
                        compact["summary"] = row.get("compaction_summary", False)
                        compact["fork"] = not compact["summary"] and row[
                            "content"
                        ].startswith("<fork_context ")
                    elif kind == "agent_message":
                        compact["followup"] = row["kind"] == "followup"
                    elif kind == "turn_aborted":
                        compact["fork"] = row["reason"] == "fork_boundary"
                        compact["cancelled"] = row["reason"] == "cancelled"
                    if compare_items:
                        compact["digest"] = hashlib.sha256(
                            json.dumps(row, sort_keys=True, ensure_ascii=False).encode()
                        ).digest()
                    row = compact
            rows.append(row)
    after = path.stat()
    require(
        file_stamp(before) == file_stamp(after),
        "changed_during_scan",
    )
    require(version is not None, "invalid_header")
    if version == 4 and not watermark:
        require(any(r["type"] in ("agent_message", "turn_aborted") for r in rows))
    return Transcript(
        version, rows, digest.digest(), recovered, watermark, file_stamp(before)
    )


def read_history(path: Path):
    """Read a single file without consulting any sidecars."""
    data = read_transcript(path)
    return data.version, data.rows, data.digest, data.recovered
