#!/usr/bin/env python3
"""
Verify prompt caching in tandrio against a live provider using the Python 3 standard library.

Usage
1. Edit the defaults below and run the script.
   export TANDRIO_API_KEY="sk-..."
   python3 scripts/verify_prompt_cache_live.py

2. Override the defaults on the command line.
   export TANDRIO_API_KEY="sk-..."
   python3 scripts/verify_prompt_cache_live.py \
     --api responses \
     --base-url https://api.openai.com/v1 \
     --model gpt-5.6 \
     --mode explicit \
     --compact

3. Reuse your existing ~/.tandrio/config.toml.
   python3 scripts/verify_prompt_cache_live.py \
     --use-existing-config \
     --route my_provider/my_model \
     --mode explicit \
     --compact
"""

from __future__ import annotations

import argparse
import fcntl
import glob
import json
import os
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
from collections import Counter, defaultdict
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Optional

# ==============================================================================
# Defaults can be overridden on the command line.
# ==============================================================================
DEFAULT_BIN = Path(__file__).resolve().parents[1] / "target/debug/tandrio"
DEFAULT_API = "responses"  # "responses" | "chat_completions" | "messages"
DEFAULT_BASE_URL = "https://api.openai.com/v1"
DEFAULT_MODEL = "gpt-5"
DEFAULT_API_KEY_ENV = "TANDRIO_API_KEY"
DEFAULT_MODE = "implicit"  # "implicit" | "explicit" | "both"
DEFAULT_TTL = "30m"  # "30m" | "12h" (12h requires Responses)
DEFAULT_CONTEXT_WINDOW = 256000
DEFAULT_MAX_COMPLETION_TOKENS = 256
DEFAULT_PROMPT_ITEMS = 160  # About 1,800–2,200 tokens per reference block in pre1 and post1.
DEFAULT_TIMEOUT_SECS = 120
# ==============================================================================

KV_RE = re.compile(r'(\w+)=("([^"]*)"|[^\s]+)')


@dataclass
class StageRow:
    mode: str
    stage: str
    request_id: str
    input_tokens: Optional[int]
    cached_input_tokens: Optional[int]
    prompt_cache_key: Optional[str]
    result: str


def make_reference_block(label: str, count: int = DEFAULT_PROMPT_ITEMS) -> str:
    topics = [
        "distributed consensus protocols, quorum intersections, leader lease timers, and snapshotting invariants",
        "virtual memory paging tables, TLB shootdowns, copy-on-write page faults, and NUMA allocation policies",
        "compaction-friendly LSM-tree manifests, SSTable bloom filters, write-ahead log recovery, and fenced tokens",
        "zero-copy ring buffers, epoll edge triggers, backpressure watermarks, and deterministic timer wheels",
        "typed AST lowering passes, monomorphization caches, borrow checker regions, and alias-free IR slices",
        "TLS handshake transcripts, X.509 certificate chains, ALPN negotiation, and session ticket rotation",
        "columnar parquet encoding, dictionary bit-packing, predicate pushdown, and late materialization",
        "incremental build graphs, content-addressed artifact stores, hermetic sandboxes, and remote cache keys",
    ]
    parts = [f"[Reference {label}]"]
    for i in range(1, count + 1):
        topic = topics[(i - 1) % len(topics)]
        parts.append(
            f"Item {label}-{i:03d}: Analyze checkpoint {i * 7 + 3} covering {topic}."
        )
    return " ".join(parts)


def parse_optional_int(raw: Optional[str]) -> Optional[int]:
    if raw is None or raw in ("", "None", "null", "<redacted>"):
        return None
    try:
        return int(raw)
    except ValueError:
        return None


def parse_cache_events_text(text: str) -> list[dict[str, str]]:
    events: list[dict[str, str]] = []
    for line in text.splitlines():
        if "tandrio::prompt_cache" not in line:
            continue
        fields: dict[str, str] = {}
        for m in KV_RE.finditer(line):
            key = m.group(1)
            val = m.group(3) if m.group(3) is not None else m.group(2)
            fields[key] = val
        if "kind" in fields:
            fields["_raw"] = line.strip()
            events.append(fields)
    return events


def parse_cache_events(log_path: str) -> list[dict[str, str]]:
    if not os.path.exists(log_path):
        return []
    with open(log_path, "r", encoding="utf-8", errors="replace") as f:
        return parse_cache_events_text(f.read())


def render_config_toml(
    *,
    api: str,
    base_url: str,
    model: str,
    api_key_env: str,
    mode: str,
    ttl: str,
    context_window: int,
    max_completion_tokens: int,
) -> str:
    if api == "messages" and mode != "explicit":
        raise ValueError("Messages only supports explicit prompt caching")
    lines = [
        'provider = "live_test"',
        f'model = "{model}"',
        "auto_compact_threshold_percent = 95",
        "",
        "[[providers]]",
        'id = "live_test"',
        f'api = "{api}"',
        f'base_url = "{base_url}"',
        f'api_key_env = "{api_key_env}"',
    ]
    if api == "chat_completions":
        lines.append("include_stream_options = true")
    if api != "messages":
        lines.append("supports_prompt_cache_key = true")

    lines.extend([
        "", "[[providers.models]]", f'id = "{model}"',
        f"context_window = {context_window}",
        f"max_completion_tokens = {max_completion_tokens}",
    ])
    if api != "messages":
        if mode == "explicit":
            lines.append("supports_prompt_cache_breakpoints = true")
            lines.append('prompt_cache_mode = "explicit"')
            lines.append(f'prompt_cache_ttl = "{ttl}"')
        else:
            lines.append("supports_prompt_cache_breakpoints = false")
    else:
        lines.append("prompt_cache = true")
    lines.append("")
    return "\n".join(lines)


def set_winsize(fd: int, rows: int = 40, cols: int = 160) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def write_chunked(master_fd: int, text: str, submit: bool = True) -> None:
    data = text.encode("utf-8")
    step = 180
    for i in range(0, len(data), step):
        os.write(master_fd, data[i : i + step])
        time.sleep(0.015)
    if submit:
        time.sleep(0.1)
        os.write(master_fd, b"\r")


def drain_pty(master_fd: int, pty_chunks: list[bytes], stop_flag: dict[str, bool]) -> None:
    while not stop_flag["stop"]:
        r, _, _ = select.select([master_fd], [], [], 0.1)
        if master_fd in r:
            try:
                chunk = os.read(master_fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            pty_chunks.append(chunk)
            if b"\x1b[6n" in chunk:
                try:
                    os.write(master_fd, b"\x1b[1;1R")
                except OSError:
                    pass


def find_session_meta(
    home_dir: str,
    session_id: str,
) -> tuple[Optional[str], Optional[dict[str, Any]]]:
    pattern = os.path.join(home_dir, ".tandrio", "sessions", "**", "*.meta.json")
    name = f"{session_id}.jsonl.meta.json"
    for path in glob.iglob(pattern, recursive=True):
        if os.path.basename(path) == name:
            with open(path, "r", encoding="utf-8") as f:
                return path, json.load(f)
    return None, None


def wait_for_event_count(
    *,
    log_path: str,
    kind: str,
    target_count: int,
    proc: subprocess.Popen[Any],
    pty_chunks: list[bytes],
    timeout: int,
    session_id: Optional[str] = None,
) -> list[dict[str, str]]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        events = [
            event for event in parse_cache_events(log_path)
            if event.get("kind") == kind
            and (session_id is None or event.get("session_id") == session_id)
        ]
        if len(events) >= target_count:
            return events
        rc = proc.poll()
        if rc is not None:
            pty_tail = b"".join(pty_chunks[-30:]).decode("utf-8", errors="replace")
            log_tail = ""
            if os.path.exists(log_path):
                with open(log_path, "r", encoding="utf-8", errors="replace") as f:
                    log_tail = f.read()[-2000:]
            raise RuntimeError(
                f"tandrio exited early (exit={rc}).\n"
                f"--- stderr log ---\n{log_tail}\n"
                f"--- PTY tail ---\n{pty_tail[-1500:]}"
            )
        time.sleep(0.3)
    pty_tail = b"".join(pty_chunks[-30:]).decode("utf-8", errors="replace")
    raise TimeoutError(
        f"Timed out after {timeout}s waiting for {target_count} log entries with kind={kind}.\n"
        f"--- PTY tail ---\n{pty_tail[-1500:]}"
    )


def require_compaction_commit(
    event: dict[str, str], before: dict[str, Any], after: Optional[dict[str, Any]],
) -> None:
    status = event.get("status")
    if status != "completed":
        raise RuntimeError(f"/compact did not complete (status={status})")
    before_epoch = before.get("history_epoch", 0)
    after_epoch = (after or {}).get("history_epoch", 0)
    if after_epoch <= before_epoch:
        raise RuntimeError("The history epoch did not advance after /compact completed.")


def completed_prompt_requests(
    events: list[dict[str, str]], stage: str, count: int, session_id: str,
) -> list[dict[str, str]]:
    events = [event for event in events if event.get("session_id") == session_id]
    finished = [event for event in events if event.get("kind") == "prompt_finished"]
    main = [event for event in events if event.get("kind") == "main"]
    if len(finished) != count or finished[-1].get("status") != "completed":
        raise RuntimeError(f"{stage} did not complete successfully.")
    if len(main) != count:
        raise RuntimeError(f"Expected {count} main requests through {stage}, got {len(main)}.")
    return main


def evaluate_stage(
    mode: str,
    stage: str,
    event: Optional[dict[str, str]],
) -> StageRow:
    if event is None:
        return StageRow(mode, stage, "—", None, None, None, "Pending")
    request_id = event.get("request_id") or "—"
    input_tokens = parse_optional_int(event.get("input_tokens"))
    cached_tokens = parse_optional_int(event.get("cached_input_tokens"))
    cache_key = event.get("prompt_cache_key")

    if request_id == "—" or input_tokens is None or cached_tokens is None:
        result = "Pending"
    elif stage in ("pre1", "post1"):
        result = "Passed"
    else:
        result = "Passed" if cached_tokens > 0 else "Cache miss"

    return StageRow(
        mode=mode,
        stage=stage,
        request_id=request_id,
        input_tokens=input_tokens,
        cached_input_tokens=cached_tokens,
        prompt_cache_key=cache_key,
        result=result,
    )


@dataclass
class RequestEvidence:
    requests: list[dict[str, str]]
    errors: list[str]
    key_consistent: Optional[bool]


def check_request_evidence(
    events: list[dict[str, str]], *, session_id: str, route: str,
    expected_backend: Optional[str], mode: str,
) -> RequestEvidence:
    # Sampler policy records have no session ID. Index the whole log so a
    # reused request ID cannot borrow another session's successful send.
    policies: dict[str, list[dict[str, str]]] = defaultdict(list)
    completion_counts: Counter[str] = Counter()
    requests = []
    for event in events:
        request_id = event.get("request_id", "")
        if event["kind"] == "request_policy":
            policies[request_id].append(event)
        elif event["kind"] in ("main", "compaction"):
            completion_counts[request_id] += 1
            if event.get("session_id") == session_id:
                requests.append(event)

    errors = []
    provider, _, model = route.partition("/")
    if not provider or not model:
        errors.append("The selected route must identify a provider/model")
    if not session_id.strip() or session_id == "<redacted>":
        errors.append("Missing usable session ID")

    required_keys: set[str] = set()
    expectations: set[str] = set()
    key_errors = []
    for event in requests:
        request_id = event.get("request_id", "")
        label = f"{event['kind']} {request_id or '(missing ID)'}"
        backend = event.get("backend")
        if event.get("model") != model or model == "<redacted>":
            errors.append(f"{label}: model does not match {route}")
        if expected_backend is None:
            expected_backend = backend  # Existing config supplies the backend at runtime.
        if backend not in ("responses", "chat_completions", "messages") or backend != expected_backend:
            errors.append(f"{label}: missing or mismatched backend")
        if backend == "messages" and mode != "explicit":
            errors.append(f"{label}: Messages requires explicit mode")
        if not request_id.strip() or request_id == "<redacted>" or completion_counts[request_id] != 1:
            errors.append(f"{label}: missing or reused request ID")
            continue
        matches = policies[request_id]
        if len(matches) != 1:
            errors.append(f"{label}: expected one request_policy record, found {len(matches)}")
            continue
        policy = matches[0]
        sent_mode = policy.get("cache_mode")
        if sent_mode != mode or sent_mode not in ("implicit", "explicit"):
            errors.append(f"{label}: sent cache_mode={sent_mode!r}, expected {mode!r}")
        expected = policy.get("cache_key_expected")
        key = event.get("prompt_cache_key")
        if expected not in ("true", "false"):
            errors.append(f"{label}: missing or invalid cache_key_expected")
            continue
        expectations.add(expected)
        if expected == "true":
            if backend == "messages" or not key or not key.strip() or key == "<redacted>":
                key_errors.append(f"{label}: expected key cannot be verified for this backend")
            else:
                required_keys.add(key)
        elif key is not None:
            key_errors.append(f"{label}: key present despite cache_key_expected=false")

    if len(expectations) > 1:
        key_errors.append("Key policy changed on the selected route")
    if len(required_keys) > 1:
        key_errors.append("Cache keys differ across requests")
    key_consistent = None
    if key_errors or required_keys:
        key_consistent = not key_errors
    return RequestEvidence(requests, errors + key_errors, key_consistent)


def build_report(
    *,
    mode: str,
    events: list[dict[str, str]],
    run_compact: bool,
    pre_usage: Optional[dict[str, Any]],
    post_usage: Optional[dict[str, Any]],
    session_id: str,
    route: str,
    expected_backend: Optional[str],
) -> tuple[list[StageRow], dict[str, Any]]:
    evidence = check_request_evidence(events, session_id=session_id, route=route,
                                      expected_backend=expected_backend, mode=mode)
    main_events = [e for e in evidence.requests if e["kind"] == "main"]
    compact_events = [e for e in evidence.requests if e["kind"] == "compaction"]

    stage_names = ["pre1", "pre2", "pre3"] + (["post1", "post2"] if run_compact else [])
    rows: list[StageRow] = []
    for idx, stage in enumerate(stage_names):
        ev = main_events[idx] if idx < len(main_events) else None
        rows.append(evaluate_stage(mode, stage, ev))

    sidecar_check: dict[str, Any] = {"checked": False}
    if run_compact and pre_usage is not None and post_usage is not None:
        post_rows = [r for r in rows if r.stage in ("post1", "post2")]
        counters = ("total_input_tokens", "total_cached_input_tokens")
        if all(isinstance(usage.get(key), int)
               for usage in (pre_usage, post_usage) for key in counters) and all(
            r.input_tokens is not None and r.cached_input_tokens is not None for r in post_rows
        ):
            delta_in = post_usage["total_input_tokens"] - pre_usage["total_input_tokens"]
            delta_cached = (
                post_usage["total_cached_input_tokens"] - pre_usage["total_cached_input_tokens"]
            )
            sum_in = sum(r.input_tokens or 0 for r in post_rows)
            sum_cached = sum(r.cached_input_tokens or 0 for r in post_rows)
            sidecar_check = {
                "checked": True,
                "pre_total_input": pre_usage.get("total_input_tokens"),
                "post_total_input": post_usage.get("total_input_tokens"),
                "delta_input": delta_in,
                "expected_post_input": sum_in,
                "input_match": delta_in == sum_in,
                "pre_total_cached": pre_usage.get("total_cached_input_tokens"),
                "post_total_cached": post_usage.get("total_cached_input_tokens"),
                "delta_cached": delta_cached,
                "expected_post_cached": sum_cached,
                "cached_match": delta_cached == sum_cached,
            }

    summary = {
        "key_consistent": evidence.key_consistent,
        "evidence_errors": evidence.errors,
        "keys": [e.get("prompt_cache_key") for e in evidence.requests],
        "compaction_events": compact_events,
        "compaction_required": run_compact,
        "stage_count_match": len(main_events) == len(stage_names),
        "sidecar_check": sidecar_check,
    }
    return rows, summary


def report_passes(rows: list[StageRow], summary: dict[str, Any]) -> bool:
    if not rows or any(row.result != "Passed" for row in rows):
        return False
    if not summary["stage_count_match"] or summary["evidence_errors"]:
        return False
    if not summary["compaction_required"]:
        return True
    sidecar = summary["sidecar_check"]
    return bool(
        summary["compaction_events"] and sidecar["checked"]
        and sidecar["input_match"] and sidecar["cached_match"]
    )


def run_single_mode(args: argparse.Namespace, mode: str, run_compact: bool) -> dict[str, Any]:
    ts = time.strftime("%Y%m%d-%H%M%S")
    log_path = f"/tmp/tandrio-pc-live-{mode}-{ts}.log"

    temp_root: Optional[str] = None
    if args.use_existing_config:
        home_dir = os.path.expanduser("~")
        route = args.route
        cwd = os.getcwd()
    else:
        temp_root = tempfile.mkdtemp(prefix=f"tandrio-pc-{mode}-")
        os.chmod(temp_root, 0o700)
        home_dir = os.path.join(temp_root, "home")
        cwd = os.path.join(temp_root, "cwd")
        os.makedirs(os.path.join(home_dir, ".tandrio"), mode=0o700, exist_ok=True)
        os.makedirs(cwd, exist_ok=True)
        cfg_text = render_config_toml(
            api=args.api,
            base_url=args.base_url,
            model=args.model,
            api_key_env=args.api_key_env,
            mode=mode,
            ttl=args.ttl,
            context_window=args.context_window,
            max_completion_tokens=args.max_completion_tokens,
        )
        cfg_path = os.path.join(home_dir, ".tandrio", "config.toml")
        with open(cfg_path, "w", encoding="utf-8") as f:
            f.write(cfg_text)
        route = f"live_test/{args.model}"

    if args.dry_run:
        print(f"[dry-run][{mode}] route={route} compact={run_compact} log={log_path}")
        if not args.use_existing_config:
            print(cfg_text)
        if temp_root and not args.keep_temp:
            shutil.rmtree(temp_root, ignore_errors=True)
        return {"rows": [], "summary": {}, "log_path": log_path}

    master_fd, slave_fd = pty.openpty()
    set_winsize(slave_fd, 40, 160)

    env = os.environ.copy()
    env["HOME"] = home_dir
    env["RUST_LOG"] = "tandrio::prompt_cache=info"
    env["TERM"] = "xterm-256color"

    log_fd, log_path = tempfile.mkstemp(prefix=f"tandrio-pc-live-{mode}-{ts}-", suffix=".log")
    log_file = os.fdopen(log_fd, "w", encoding="utf-8")
    proc = subprocess.Popen(
        [args.bin, "--model", route],
        stdin=slave_fd,
        stdout=slave_fd,
        stderr=log_file,
        cwd=cwd,
        env=env,
        close_fds=True,
        preexec_fn=os.setsid,
    )
    os.close(slave_fd)

    pty_chunks: list[bytes] = []
    stop_flag = {"stop": False}
    reader = threading.Thread(
        target=drain_pty, args=(master_fd, pty_chunks, stop_flag), daemon=True
    )
    reader.start()

    compacted_usage: Optional[dict[str, Any]] = None
    post_usage: Optional[dict[str, Any]] = None
    session_id: Optional[str] = None
    expected_backend = None if args.use_existing_config else args.api

    def validate_requests(events: list[dict[str, str]], stage: str) -> RequestEvidence:
        if not session_id:
            raise RuntimeError(f"{stage}: missing session ID")
        evidence = check_request_evidence(events, session_id=session_id, route=route,
                                          expected_backend=expected_backend, mode=mode)
        if evidence.errors:
            raise RuntimeError(f"{stage}: " + "; ".join(evidence.errors))
        return evidence

    def submit(stage: str, text: str, count: int) -> None:
        nonlocal session_id
        print(f"[{mode}] Sending {stage} (chars={len(text)}) ...", flush=True)
        write_chunked(master_fd, text)
        finished = wait_for_event_count(
            log_path=log_path,
            kind="prompt_finished",
            target_count=count,
            proc=proc,
            pty_chunks=pty_chunks,
            timeout=args.timeout,
            session_id=session_id,
        )
        session_id = finished[-1].get("session_id")
        if not session_id:
            raise RuntimeError(f"The completion log for {stage} is missing the session ID.")
        events = parse_cache_events(log_path)
        completed_prompt_requests(events, stage, count, session_id)
        validate_requests(events, stage)

    try:
        time.sleep(2.5)
        ref_a = make_reference_block("ALPHA", args.prompt_items)
        submit("pre1", f"{ref_a} Reply with OK1 only, do not call any tool.", 1)

        submit(
            "pre2",
            "Based on Reference ALPHA above, reply with OK2 only and do not call any tool.",
            2,
        )
        submit(
            "pre3",
            "Continuing from Reference ALPHA above, reply with OK3 only and do not call any tool.",
            3,
        )

        if run_compact:
            _, before = find_session_meta(home_dir, session_id)
            if before is None:
                raise RuntimeError("Could not find the session sidecar before compaction.")
            prior_compactions = sum(
                e["kind"] == "compaction" and e.get("session_id") == session_id
                for e in parse_cache_events(log_path)
            )
            print(f"[{mode}] Sending /compact ...", flush=True)
            write_chunked(master_fd, "/compact")
            compaction = wait_for_event_count(
                log_path=log_path,
                kind="manual_compaction",
                target_count=1,
                proc=proc,
                pty_chunks=pty_chunks,
                timeout=args.timeout,
                session_id=session_id,
            )[0]
            compacted_path, compacted = find_session_meta(home_dir, session_id)
            require_compaction_commit(compaction, before, compacted)
            evidence = validate_requests(parse_cache_events(log_path), "/compact")
            if sum(e["kind"] == "compaction" for e in evidence.requests) <= prior_compactions:
                raise RuntimeError("/compact: missing compaction request evidence")
            compacted_usage = compacted.get("usage")
            print(
                f"[{mode}] sidecar_at_compaction={compacted_path} usage={json.dumps(compacted_usage)}",
                flush=True,
            )

            ref_b = make_reference_block("BRAVO", args.prompt_items)
            submit("post1", f"{ref_b} Reply with POST1 only, do not call any tool.", 4)
            submit(
                "post2",
                "Based on Reference BRAVO above, reply with POST2 only and do not call any tool.",
                5,
            )

            post_meta_path, post_meta = find_session_meta(home_dir, session_id)
            if post_meta and post_meta.get("history_epoch") == compacted.get("history_epoch"):
                post_usage = post_meta.get("usage")
            print(
                f"[{mode}] sidecar_after_compaction={post_meta_path} usage={json.dumps(post_usage)}",
                flush=True,
            )

        print(f"[{mode}] Sending /exit ...", flush=True)
        write_chunked(master_fd, "/exit")
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
            proc.wait(timeout=5)
    finally:
        stop_flag["stop"] = True
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGTERM)
                proc.wait(timeout=5)
            except ProcessLookupError:
                proc.wait()
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
        try:
            os.close(master_fd)
        except OSError:
            pass
        log_file.close()
        if temp_root and not args.keep_temp:
            shutil.rmtree(temp_root, ignore_errors=True)
        elif temp_root:
            print(f"[{mode}] Kept temporary directory {temp_root}", flush=True)

    rows, summary = build_report(
        mode=mode,
        events=parse_cache_events(log_path),
        session_id=session_id,
        route=route,
        expected_backend=expected_backend,
        run_compact=run_compact,
        pre_usage=compacted_usage,
        post_usage=post_usage,
    )
    return {"rows": rows, "summary": summary, "log_path": log_path}


def run_self_test() -> int:
    sample_log = "\n".join(
        [
            "tandrio_trace INFO tandrio::prompt_cache kind=main request_id=req-1 session_id=s1 model=gpt-5 backend=responses prompt_cache_key=k1 input_tokens=1800 cached_input_tokens=0 cache_hit_percent=0",
            "tandrio_trace INFO tandrio::prompt_cache kind=main request_id=req-2 session_id=s1 model=gpt-5 backend=responses prompt_cache_key=k1 input_tokens=1850 cached_input_tokens=1536 cache_hit_percent=83.0",
            "tandrio_trace INFO tandrio::prompt_cache kind=main request_id=req-3 session_id=s1 model=gpt-5 backend=responses prompt_cache_key=k1 input_tokens=1900",
            "tandrio_trace INFO tandrio::prompt_cache kind=compaction request_id=req-c session_id=s1 model=gpt-5 backend=responses prompt_cache_key=k1 input_tokens=1950 cached_input_tokens=1536",
            "tandrio_trace INFO tandrio::prompt_cache kind=main request_id=req-4 session_id=s1 model=gpt-5 backend=responses prompt_cache_key=k1 input_tokens=2000 cached_input_tokens=0",
            "tandrio_trace INFO tandrio::prompt_cache kind=main request_id=req-5 session_id=s1 model=gpt-5 backend=responses prompt_cache_key=k1 input_tokens=2050 cached_input_tokens=1792",
        ]
    )
    completions = parse_cache_events_text(sample_log)
    # A sampler policy has no session ID. Only the request ID ties it to a completion.
    policies = parse_cache_events_text("\n".join(
        f"INFO tandrio::prompt_cache kind=request_policy request_id={event['request_id']} "
        "cache_mode=explicit cache_key_expected=true" for event in completions
    ))
    other_session = [
        dict(completions[0], session_id="s2", request_id="unrelated", model="other-model"),
        dict(policies[0], request_id="unrelated", cache_mode="disabled"),
    ]
    events = policies + other_session + completions
    rows, summary = build_report(
        mode="explicit",
        events=events,
        run_compact=True,
        pre_usage={"total_input_tokens": 5550, "total_cached_input_tokens": 1536},
        post_usage={"total_input_tokens": 9600, "total_cached_input_tokens": 3328},
        session_id="s1", route="example/gpt-5", expected_backend=None,
    )
    results = {r.stage: r.result for r in rows}
    assert results == {
        "pre1": "Passed",
        "pre2": "Passed",
        "pre3": "Pending",
        "post1": "Passed",
        "post2": "Passed",
    }, f"Unexpected stage results: {results}"
    assert summary["key_consistent"] is True, "All required keys should match"
    assert summary["sidecar_check"]["input_match"], "Post-compaction input delta should match"
    assert summary["sidecar_check"]["cached_match"], "Post-compaction cached delta should match"
    assert not report_passes(rows, summary), "Missing metrics cannot pass acceptance"

    miss = dict(completions[2], cached_input_tokens="0")
    assert evaluate_stage("explicit", "pre3", miss).result == "Cache miss"
    completions[2]["cached_input_tokens"] = "1536"
    report_args = dict(
        mode="explicit", events=events, run_compact=True, session_id="s1",
        route="example/gpt-5", expected_backend=None,
        pre_usage={"total_input_tokens": 5550, "total_cached_input_tokens": 1536},
        post_usage={"total_input_tokens": 9600, "total_cached_input_tokens": 3328},
    )

    def passes(records: list[dict[str, str]], **changes: Any) -> bool:
        return report_passes(*build_report(**{**report_args, "events": records, **changes}))

    assert passes(events), "Complete joined evidence should pass"
    assert not passes(events, mode="implicit"), "The CLI mode must match the sent mode"
    assert not passes(events, route="example/other-model"), "The selected model must match"
    assert not passes(events, expected_backend="messages"), "The configured API must match"
    for i in (0, 2, 3, 5):  # First, subsequent, compaction, and post-compaction requests.
        rest = policies[:i] + policies[i + 1:] + completions
        assert not passes(rest), "Missing successful policy evidence must fail"
        assert not passes(events + [policies[i]]), "Duplicate policy records are ambiguous"
        for field, value in (("request_id", "wrong-id"), ("cache_mode", "disabled"),
                             ("cache_mode", "implicit"), ("cache_key_expected", "unknown")):
            assert not passes(rest + [{**policies[i], field: value}]), f"Invalid {field} passed"
        for field in ("cache_mode", "cache_key_expected"):
            assert not passes(rest + [{k: v for k, v in policies[i].items() if k != field}]), (
                f"A policy missing {field} must fail"
            )
        before = policies + completions[:i]
        after = completions[i + 1:]
        for field, value in (("request_id", "  "), ("request_id", "req-2"), ("model", "wrong"),
                             ("backend", "chat_completions"), ("prompt_cache_key", "other-key"),
                             ("prompt_cache_key", "<redacted>")):
            assert not passes(before + [{**completions[i], field: value}] + after), (
                f"Invalid {field} passed"
            )
        for field in ("request_id", "model", "backend", "prompt_cache_key"):
            missing = {k: v for k, v in completions[i].items() if k != field}
            assert not passes(before + [missing] + after), (
                f"A completion missing {field} must fail"
            )
        blank_id = policies[:i] + [dict(policies[i], request_id="  ")] + policies[i + 1:]
        assert not passes(blank_id + completions[:i] + [dict(completions[i], request_id="  ")] + after), (
            "A blank ID cannot link records, even if both report it"
        )
    assert not passes(events + [dict(completions[0], session_id="s2")]), (
        "A request ID reused across sessions makes the policy join ambiguous"
    )
    for backend in ("responses", "chat_completions", "messages"):
        mode = "explicit" if backend == "messages" else "implicit"
        no_keys = [dict(event, cache_mode=mode, cache_key_expected="false") for event in policies]
        requests = [dict(event, backend=backend, model="org/model") for event in completions]
        for event in requests:
            del event["prompt_cache_key"]
        options = {"route": "example/org/model", "mode": mode}
        assert passes(requests + no_keys, **options), f"A keyless {backend} route should pass"
        requests[-1]["prompt_cache_key"] = "unexpected"
        assert not passes(requests + no_keys, **options), "A key contradicting policy must fail"
        del requests[-1]["prompt_cache_key"]
        if backend == "messages":
            no_keys[0]["cache_mode"] = "disabled"
            assert not passes(requests + no_keys, **options), "Messages fallback disabled caching"
            assert not passes([dict(event, backend=backend) for event in completions] + policies), (
                "Messages cannot send a prompt cache key"
            )

    config = render_config_toml(api="responses", base_url="https://example.invalid", model="m",
                                api_key_env="TEST_KEY", mode="explicit", ttl="30m",
                                context_window=16384, max_completion_tokens=127)
    provider, model_table = config.split("[[providers.models]]")
    for limit in ("context_window = 16384", "max_completion_tokens = 127"):
        assert limit in model_table.splitlines() and limit not in provider, (
            f"{limit} must be on the selected model"
        )

    checkout_binary = Path(__file__).resolve().parents[1] / "target/debug/tandrio"
    original_cwd = Path.cwd()
    with tempfile.TemporaryDirectory() as caller:
        child_cwd = Path(caller) / "child"
        child_cwd.mkdir()
        (Path(caller) / "test-binary").symlink_to(sys.executable)
        try:
            os.chdir(caller)
            binary = parse_args(["--bin", "./test-binary"]).bin
            subprocess.run([binary, "-V"], cwd=child_cwd, check=True, capture_output=True)
            assert parse_args([]).bin == checkout_binary, "The default binary belongs to this checkout"
        finally:
            os.chdir(original_cwd)
    report_args["post_usage"] = {"total_input_tokens": 0, "total_cached_input_tokens": 0}
    assert not report_passes(*build_report(**report_args)), "Wrong sidecar totals cannot pass"
    report_args["post_usage"] = None
    assert not report_passes(*build_report(**report_args)), "Missing sidecar cannot pass"

    require_compaction_commit({"status": "completed"}, {"history_epoch": 4}, {"history_epoch": 5})
    for event, epoch in (({"kind": "compaction"}, 5), ({"status": "failed"}, 5),
                         ({"status": "completed"}, 4)):
        try:
            require_compaction_commit(event, {"history_epoch": 4}, {"history_epoch": epoch})
        except RuntimeError:
            pass
        else:
            raise AssertionError("A request trace or unchanged history cannot confirm compaction")

    main_event = {"kind": "main", "session_id": "s1"}
    finished_event = {"kind": "prompt_finished", "session_id": "s1", "status": "completed"}
    assert completed_prompt_requests([main_event, finished_event], "pre1", 1, "s1") == [main_event]
    try:
        completed_prompt_requests([main_event, main_event, finished_event], "pre1", 1, "s1")
    except RuntimeError:
        pass
    else:
        raise AssertionError("Extra requests within a turn must fail acceptance")
    print("self-test passed")
    return 0


def parse_args(argv: Optional[list[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify prompt caching in tandrio against a live provider and print a results table."
    )
    parser.add_argument("--bin", type=Path, default=DEFAULT_BIN, help="Path to the tandrio binary")
    parser.add_argument(
        "--api",
        choices=["responses", "chat_completions", "messages"],
        default=DEFAULT_API,
        help="API to use with an isolated configuration",
    )
    parser.add_argument("--base-url", default=DEFAULT_BASE_URL, help="API base URL")
    parser.add_argument("--model", default=DEFAULT_MODEL, help="Model ID")
    parser.add_argument(
        "--api-key-env",
        default=DEFAULT_API_KEY_ENV,
        help="Name of the environment variable containing the API key",
    )
    parser.add_argument(
        "--mode",
        choices=["implicit", "explicit", "both"],
        default=DEFAULT_MODE,
        help="Use 'both' to run explicit mode followed by implicit mode. Messages supports only explicit mode.",
    )
    parser.add_argument(
        "--ttl",
        choices=["30m", "12h"],
        default=DEFAULT_TTL,
        help="Cache TTL for explicit mode",
    )
    parser.add_argument(
        "--context-window",
        type=int,
        default=DEFAULT_CONTEXT_WINDOW,
        help="Model context window in tokens",
    )
    parser.add_argument(
        "--max-completion-tokens",
        type=int,
        default=DEFAULT_MAX_COMPLETION_TOKENS,
        help="Maximum output tokens per turn",
    )
    parser.add_argument(
        "--prompt-items",
        type=int,
        default=DEFAULT_PROMPT_ITEMS,
        help="Items per ALPHA or BRAVO reference block. Increase to reach the model's minimum cacheable length.",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=DEFAULT_TIMEOUT_SECS,
        help="Seconds to wait for log entries per turn",
    )
    compact_group = parser.add_mutually_exclusive_group()
    compact_group.add_argument(
        "--compact",
        action="store_true",
        help="Run /compact and check cache reuse in post1 and post2",
    )
    compact_group.add_argument(
        "--no-compact",
        action="store_true",
        help="Skip /compact and run only pre1, pre2 and pre3",
    )
    parser.add_argument(
        "--use-existing-config",
        action="store_true",
        help="Use ~/.tandrio/config.toml (requires --route)",
    )
    parser.add_argument(
        "--route",
        default=None,
        help="Pass provider/model to --model when using the existing configuration",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Keep the temporary directory. The generated config.toml references the API key by environment variable.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print the plan and any generated config.toml without starting tandrio",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline tests for log parsing and verification, then exit",
    )
    args = parser.parse_args(argv)
    args.bin = args.bin.expanduser().resolve()
    return args


def main() -> int:
    args = parse_args()
    if args.self_test:
        return run_self_test()

    if not args.dry_run and not os.path.exists(args.bin):
        print(f"Could not find the tandrio binary at {args.bin}", file=sys.stderr)
        print("Build it first with 'cargo build --offline -p tandrio --bin tandrio'.", file=sys.stderr)
        return 2

    if args.use_existing_config:
        if not args.route or not all(args.route.partition("/")):
            print("--use-existing-config requires --route provider/model", file=sys.stderr)
            return 2
    elif not args.dry_run and not os.environ.get(args.api_key_env):
        print(f"The {args.api_key_env} environment variable is not set.", file=sys.stderr)
        return 2

    modes = ["explicit", "implicit"] if args.mode == "both" else [args.mode]
    if args.use_existing_config and len(modes) > 1:
        print("With --use-existing-config, run --mode explicit and --mode implicit separately for their respective routes.", file=sys.stderr)
        return 2
    if not args.use_existing_config and args.api == "messages" and modes != ["explicit"]:
        print("Messages supports only --mode explicit.", file=sys.stderr)
        return 2

    all_rows: list[StageRow] = []
    summaries: list[tuple[str, dict[str, Any]]] = []
    all_passed = True

    for mode in modes:
        if args.compact:
            run_compact = True
        elif args.no_compact:
            run_compact = False
        else:
            run_compact = mode == "explicit"

        try:
            out = run_single_mode(args, mode, run_compact)
        except (RuntimeError, OSError, ValueError) as error:
            print(f"[{mode}] Verification failed. {error}", file=sys.stderr)
            return 1
        all_rows.extend(out["rows"])
        summaries.append((mode, {"summary": out["summary"], "log_path": out["log_path"]}))
        if not args.dry_run:
            all_passed &= report_passes(out["rows"], out["summary"])

    if args.dry_run:
        return 0

    print("\n=== Live provider results ===")
    print("| Mode | Stage | request_id | input_tokens | cached_input_tokens | Result |")
    print("| --- | --- | --- | ---: | ---: | --- |")
    for row in all_rows:
        in_tok = str(row.input_tokens) if row.input_tokens is not None else "—"
        cached_tok = (
            str(row.cached_input_tokens) if row.cached_input_tokens is not None else "—"
        )
        print(
            f"| {row.mode} | {row.stage} | {row.request_id} | {in_tok} | {cached_tok} | {row.result} |"
        )

    print("\n=== Additional checks ===")
    for mode, info in summaries:
        summary = info["summary"]
        print(f"- [{mode}] log={info['log_path']}")
        for error in summary["evidence_errors"]:
            print(f"  {error}")
        print(f"  key_consistent={summary.get('key_consistent')} (keys={summary.get('keys')})")
        if not summary["stage_count_match"]:
            print("  The number of main requests does not match the number of verification stages.")
        comp_events = summary.get("compaction_events") or []
        if comp_events:
            for c in comp_events:
                print(
                    f"  compaction request_id={c.get('request_id')} "
                    f"input_tokens={c.get('input_tokens')} "
                    f"cached_input_tokens={c.get('cached_input_tokens')} "
                    f"prompt_cache_key={c.get('prompt_cache_key')}"
                )
        sidecar = summary.get("sidecar_check") or {}
        if sidecar.get("checked"):
            print(
                f"  Sidecar input delta={sidecar['delta_input']} (expected {sidecar['expected_post_input']}, match={sidecar['input_match']}), "
                f"cached input delta={sidecar['delta_cached']} (expected {sidecar['expected_post_cached']}, match={sidecar['cached_match']})"
            )
        elif summary["compaction_required"]:
            print("  Insufficient data to verify sidecar deltas.")

    return 0 if all_passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
