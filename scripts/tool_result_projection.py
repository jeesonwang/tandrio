"""Mirror chat::readonly_results on model-visible, observed tool rows only."""

from __future__ import annotations

import hashlib
import json
import re
import struct
import sys

from tool_result_history import reject_constant, strings, uint, require

NOTICES = {
    "list_dir": "[list_dir unchanged] See the earlier identical listing.",
    "grep": "[grep unchanged] See the earlier identical search result.",
    "read_file": "[read_file unchanged] See the earlier read of this file and range.",
}


def executed(row):
    display = row.get("display")
    if not isinstance(display, dict):
        return None
    meta = display.get("executed_tool")
    if (
        isinstance(meta, dict)
        and uint(meta.get("version"))
        and meta["version"] == 1
        and strings(meta, "name")
        and meta.get("origin") in ("builtin", "mcp", "skill_loader")
        and type(meta.get("bridged", False)) is bool
    ):
        return meta
    return None


def arguments(call, meta):
    try:
        args = json.loads(call["arguments"], parse_constant=reject_constant)
        if meta.get("bridged"):
            if call["name"] != "tool_call" or args.get("name") != meta["name"]:
                return None
            args = args["arguments"]
        elif call["name"] != meta["name"]:
            return None
        return args if isinstance(args, dict) else None
    except (ValueError, KeyError, TypeError, AttributeError, RecursionError):
        return None


def complete(row, kind):
    display = row["display"]
    data = display.get("data")
    return (
        row.get("ok") is True
        and row.get("outcome") == "succeeded"
        and not row.get("images")
        and row.get("control") is None
        and display.get("file_read_excluded") is not True
        and display.get("type") == kind
        and isinstance(data, dict)
        and data.get("truncated") is False
        and "\n[truncated " not in row["content"]
        and "\n[... truncated " not in row["content"]
    )


def digest(value):
    return (
        isinstance(value, list)
        and len(value) == 32
        and all(uint(n) and n < 256 for n in value)
    )


def evidence(row):
    """Treat unusable metadata as missing proof, including invalidating prior reads."""
    try:
        proof = row["display"]["file_read_evidence"]
        require(uint(proof["version"]) and proof["version"] == 1)
        key = proof["key"]
        parts = tuple(key[k] for k in ("namespace", "workspace_root", "path"))
        require(all(isinstance(s, str) for s in parts))
        require(
            sum(len(json.dumps(s, ensure_ascii=False).encode()) - 2 for s in parts)
            + 1024
            <= 16384
        )
        if sys.platform == "darwin":
            logical = key.get("logical_in_native_workspace", False)
            require(type(logical) is bool)
            parts += (logical,)
        kind = proof["kind"]
        require(kind in ("read", "write", "replace") and uint(proof["total_lines"]))
        for k in (
            ("before_digest", "after_digest") if kind == "replace" else ("digest",)
        ):
            require(digest(proof[k]))
        if kind == "read":
            require(type(proof["truncated_for_context"]) is bool)
            for k in ("raw_digest", "display_digest"):
                require(proof.get(k) is None or digest(proof[k]))
            require(proof.get("raw_len") is None or uint(proof["raw_len"]))
            for k in ("covered_range", "byte_range"):
                if proof.get(k) is not None:
                    require(uint(proof[k]["start"]) and uint(proof[k]["end"]))
        return parts, proof
    except (KeyError, TypeError, ValueError):
        return None


def integer(value):
    if isinstance(value, str) and "_" not in value:
        try:
            value = int(value.strip(), 10)
        except ValueError:
            value = float(value.strip())
    if type(value) is float and value.is_integer():
        value = int(value)
    require(type(value) is int and -(1 << 63) <= value < (1 << 63))
    return value


def selection(args, total):
    # ReadFileArgs::line_range uses a one-based offset, or counts from EOF.
    try:
        require(
            strings(args, "file_path") and set(args) <= {"file_path", "offset", "limit"}
        )
        offset = 1 if args.get("offset") is None else integer(args["offset"])
        limit = 1000 if args.get("limit") is None else integer(args["limit"])
        require(limit >= 0)
        start = min(total, max(0, total + offset if offset < 0 else offset - 1))
        return start, min(total, start + limit)
    except ValueError:
        return None


class Projection:
    def __init__(self):
        self.queries = {}
        self.files = {}

    def observe(self, call, row):
        """Return a replacement, or None for the original text."""
        if call["name"] == "tool_search":
            return None
        meta = executed(row)
        name = meta["name"] if meta else call["name"]
        if name in ("write_file", "edit_file") and row.get("ok") is True:
            known = evidence(row)
            if known:
                self.files.pop(known[0], None)
            else:
                self.files.clear()
            return None
        if not meta or meta["origin"] != "builtin" or name not in NOTICES:
            return None
        args = arguments(call, meta)
        if args is None:
            return None
        page = json.dumps(args, sort_keys=True)
        text = row["content"]
        notice = NOTICES[name]
        if name == "read_file":
            repeated = self.repeated_read(row, args, page)
        else:
            key = name, page
            if not complete(row, "list" if name == "list_dir" else "search"):
                self.queries.pop(key, None)
                return None
            repeated = self.queries.get(key) == text
            self.queries[key] = text
        return notice if repeated and len(notice) < len(text.encode()) else None

    def repeated_read(self, row, args, page):
        known = evidence(row)
        if not known:
            self.files.clear()
            return False
        key, proof = known
        if proof["kind"] != "read" or any(
            proof.get(k) is not None for k in ("raw_digest", "raw_len", "byte_range")
        ):
            return False
        version = bytes(proof["digest"])
        if key not in self.files or self.files[key][0] != version:
            self.files[key] = (version, {})
        pages = self.files[key][1]
        total = proof["total_lines"]
        selected = selection(args, total)
        if selected is None:
            return False
        start, end = selected
        text = row["content"]
        line, sep, _ = text.partition("|")
        if (
            not complete(row, "read")
            or len(text.encode()) <= len(NOTICES["read_file"])
            or proof["truncated_for_context"]
            or start >= end
            or (args.get("limit") is None and end < total)
            or proof.get("covered_range") != {"start": start + 1, "end": end}
            or not proof.get("display_digest")
            or not sep
            or not re.fullmatch(r"\+?[0-9]{1,20}", line)
            or int(line) != start + 1
        ):
            pages.pop(page, None)
            return False
        # tools::implementations::read_file::numbered_digest, for complete numbered reads.
        if pages.get(page) == (text, proof):
            h = hashlib.sha256(b"read_file:numbered:v1" + version + b"\x00\x01")
            h.update(struct.pack("<QQQ", total, start + 1, end))
            h.update(text.encode())
            if h.digest() == bytes(proof["display_digest"]):
                return True
        pages[page] = text, proof
        return False
