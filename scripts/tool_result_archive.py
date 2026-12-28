"""Recover pre-summary results from the current branch's rewind sidecar only."""

from __future__ import annotations

import hashlib
import os
from pathlib import Path

from tool_result_history import (
    Transcript,
    file_stamp,
    is_synthetic_repair,
    read_transcript,
    require,
    v4_pairs,
)


def verify_stable(path: Path, live: Transcript, archive_stamp=None):
    # commit_rewind replaces the two histories separately under a journal.
    require(not os.path.lexists(str(path) + ".rewind_txn.json"), "pending_rewind")
    if archive_stamp is not None:
        side = Path(str(path) + ".rewind_history")
        require(file_stamp(side.lstat()) == archive_stamp, "changed_during_scan")
    require(file_stamp(path.lstat()) == live.stamp, "changed_during_scan")


def tail(rows):
    # assemble_compacted_history_with keeps a suffix after the last turn anchor.
    # Display-only copies remain in replay history but not in the working tail.
    return [
        r
        for r in rows
        if r["type"] not in ("system", "session_meta", "system_reminder", "route")
        and not (r["type"] == "assistant" and r.get("display_copy"))
        and not (r["type"] == "user" and r["environment"])
    ]


def migrated_tail(live: Transcript, summary: int, executor: str):
    """Verify the writer's first V4 allocation against a legacy sidecar."""
    wm = live.watermark
    require(wm and wm["history_epoch"] > 0)
    namespace, epoch = wm["namespace"], wm["history_epoch"]
    prefix = f"fork:{namespace}:"
    display = f"tool:v4:{namespace}:{len(executor.encode())}:{executor}:{epoch}:"

    def next_sequence(batch, n, *, legacy):
        require(
            batch["executor_id"] == executor
            and batch["history_epoch"] == epoch
            and batch["batch_id"] == f"b:{namespace}:{n}"
        )
        for entry in batch["entries"]:
            if not entry["selected"]:
                require(not legacy)
                continue
            require(
                entry["sequence"] == n
                and n < wm["next_sequence"]
                and entry["display_id"] == display + str(n)
            )
            n += 1
        return n

    # The sample that upgrades the file reserves its slots first. A marker
    # or agent message instead leaves the first sequence for the legacy rows.
    n = 1
    for end, event in enumerate(live.rows[summary + 1 :], summary + 1):
        kind = event["type"]
        if kind == "agent_message" or (kind == "turn_aborted" and event["cancelled"]):
            break
        if kind == "tool_batch_identity" and not event["turn_id"].startswith(prefix):
            n = next_sequence(event, 1, legacy=False)
            break
    else:
        raise ValueError("missing_upgrade")

    before, later = [], []
    for i, row in enumerate(live.rows[:end]):
        if row["type"] == "system_reminder":
            continue
        if row["type"] == "tool_batch_identity":
            suffix = row["turn_id"].removeprefix(prefix)
            require(
                row["turn_id"].startswith(prefix)
                and suffix.isascii()
                and suffix.isdecimal()
                and row["mode"] == "normal"
            )
            n = next_sequence(row, n, legacy=True)
            continue
        if row["type"] == "tool_result":
            source = "synthetic" if is_synthetic_repair(row) else "observed"
            require(row.get("acp_identity", {}).get("source") == source)
            row = {k: v for k, v in row.items() if k != "acp_identity"}
        (before if i < summary else later).append(row)
    return tail(before), tail(later)


def check_tool_preview(original, preview, retained, index):
    # Match compact::same_retained_item. A single adjacent invocation is
    # unchanged, and only its text result immediately before the summary may
    # be shortened. V4 metadata occupies a separate physical record.
    require(index > 0)
    call_index = index - 1
    if retained[call_index]["type"] == "tool_batch_identity":
        call_index -= 1
    require(call_index >= 0)
    caller = retained[call_index]
    require(
        caller["type"] == "assistant"
        and len(caller["tool_calls"]) == 1
        and caller["tool_calls"][0]["id"] == preview["tool_call_id"]
        and preview.get("control") is None
        and dict(preview, content=original["content"]) == original
    )
    display = preview.get("display")
    require(not isinstance(display, dict) or "file_read_evidence" not in display)
    prefix, sep, marker = preview["content"].rpartition("\n[... truncated ")
    require(prefix and sep)
    data = original["content"].encode()
    length = len(prefix.encode())
    cut = (length + 3) // 4 * 4
    require(
        length + 64 < len(data)
        and data[:cut].decode(errors="ignore") == prefix
        and marker == f"{len(data) - length} bytes ...]"
    )


def check_retained_tail(previous, retained, preview_at):
    """Only a trimmed, call-free assistant prefix may shift V4 slot offsets."""
    shift = 0
    for i, (before, after) in enumerate(zip(previous, retained, strict=True)):
        require(before["type"] == after["type"])
        if after["type"] == "tool_batch_identity":
            shift = before["assistant_count"] - after["assistant_count"]
            if shift:
                require(shift > 0 and before["entries"][0]["assistant_offset"] == shift)
                after = dict(
                    after,
                    assistant_count=before["assistant_count"],
                    entries=[
                        dict(e, assistant_offset=e["assistant_offset"] + shift)
                        for e in after["entries"]
                    ],
                )
        elif shift and after["type"] == "tool_result" and "acp_identity" in after:
            binding = after["acp_identity"]
            after = dict(
                after,
                acp_identity=dict(
                    binding, assistant_offset=binding["assistant_offset"] + shift
                ),
            )
        if i == preview_at and before != after and after["type"] == "tool_result":
            check_tool_preview(before, after, retained, i)
        else:
            require(before == after)


def retained_result_count(
    live: Transcript, old: Transcript, summary: int, executor: str
):
    """Accept the user-anchored suffix case of compact::rewind_positions.

    A match stops at the summary unless a later unique numbered prompt proves
    that a legacy capture was published without another summary.
    """
    migrated = live.version == 4 and old.version in (2, 3)
    require(
        (old.version == live.version or migrated)
        and not old.recovered
        and not live.recovered
    )
    if live.version == 4 and not migrated:
        a, b = old.watermark, live.watermark
        require(a and b and a["namespace"] == b["namespace"])
        require(a["history_epoch"] + 1 == b["history_epoch"])
        # Validate both files independently and reject cross-boundary reuse of
        # a batch, display ID or occupied slot after the summary.
        v4_pairs(old.rows + live.rows[summary + 1 :])
    for rows in (old.rows, live.rows):
        require(
            not any(
                r["type"] in ("system_reminder", "turn_aborted") and r["fork"]
                for r in rows
            )
        )
    if migrated:
        copied, later = migrated_tail(live, summary, executor)
    else:
        copied, later = tail(live.rows[:summary]), []
    require(
        copied and copied[0]["type"] == "user" and copied[0]["prompt_index"] is not None
    )
    anchors = [
        i
        for i, r in enumerate(old.rows)
        if r["type"] == "user"
        and not r["environment"]
        and r["prompt_index"] == copied[0]["prompt_index"]
    ]
    require(len(anchors) == 1 and old.rows[anchors[0]] == copied[0])
    require(not copied[0]["interjection"])
    if migrated:
        require(
            sum(
                row["type"] == "user"
                and row["prompt_index"] == copied[0]["prompt_index"]
                for row in live.rows
            )
            == 1
        )
    previous = tail(old.rows[anchors[0] + 1 :])
    retained = copied[1:]
    if migrated:
        last = next(
            (
                i
                for i in reversed(range(len(previous)))
                if previous[i]["type"] == "user" and not previous[i]["interjection"]
            ),
            None,
        )
        if last is not None:
            user = previous[last]
            index = user["prompt_index"]
            require(index is not None)
            for rows in (old.rows, live.rows):
                require(
                    sum(
                        r["type"] == "user"
                        and not r["environment"]
                        and r["prompt_index"] == index
                        for r in rows
                    )
                    == 1
                )
            end = later.index(user) + len(previous) - last
            require(end <= len(later))
            retained.extend(later[:end])
    require(len(retained) <= len(previous))
    cut = len(previous) - len(retained)
    preview_at = (
        len(copied) - 2 if live.rows[summary - 1]["type"] == "tool_result" else -1
    )
    check_retained_tail(previous[cut:], retained, preview_at)
    # Only an exact suffix is safe for legacy IDs. A newer user hidden in
    # the gap would instead indicate an unrelated/stale archive.
    require(
        not any(
            (r["type"] == "user" and not r["interjection"])
            or (r["type"] == "agent_message" and r["followup"])
            for r in (previous[:cut] if migrated else previous)
        )
    )
    return sum(r["type"] == "tool_result" for r in retained)


def recover_archive(path: Path, live: Transcript, pairs_for):
    """Return exclusive pairs, fingerprint, fixed status and accepted file stamp."""
    summaries = [
        i
        for i, r in enumerate(live.rows)
        if r["type"] == "system_reminder" and r["summary"]
    ]
    if not summaries:
        return [], live.digest, None, None
    side = Path(str(path) + ".rewind_history")
    try:
        if not os.path.lexists(side):
            return [], live.digest, "missing", None
        require(len(summaries) == 1 and not side.is_symlink() and side.is_file())
        old = read_transcript(side, compare_items=True)
        overlap = retained_result_count(live, old, summaries[0], path.stem)
        pairs = list(pairs_for(old.version, old.rows))
        # Pair the whole archive before dropping the suffix so the legacy
        # complete-group test and turn-aborted handling see the original rows.
        prefix = pairs[: len(pairs) - overlap]
        require(file_stamp(side.lstat()) == old.stamp)
        digest = hashlib.sha256(b"rewind_history\0" + live.digest + old.digest).digest()
        return prefix, digest, "merged", old.stamp
    except (
        OSError,
        ValueError,
        KeyError,
        IndexError,
        TypeError,
        AttributeError,
        RecursionError,
    ):
        # Never infer results from a partial, foreign or damaged archive.
        return [], live.digest, "rejected", None
