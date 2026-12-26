#!/usr/bin/env python3
"""Benchmark Tandrio startup latency and memory footprint (including multi-instance marginal cost).

Pure Python standard library script; does not modify any repository source files.

Usage:
  python3 scripts/bench_startup_memory.py --suite startup
  python3 scripts/bench_startup_memory.py --suite memory
  python3 scripts/bench_startup_memory.py --suite all --json-out /tmp/tandrio_bench.json

Methodology:
  - Startup latency (PTY-driven, TERM=xterm-256color, 120x40, TMUX unset):
      * t_alt_screen_ms: process spawn -> first "\\x1b[?1049h" emitted (TuiView::enter).
      * t_first_frame_ms: process spawn -> initial status/footer markers ("bench-model" and
        "Enter send") rendered on the PTY.
      * t_first_input_ms: process spawn -> unique keystroke ('Z') written immediately after
        first frame and raw-mode ECHO=off verification appears rendered in PTY output.
      * Cold start: copies the release binary
        using F_NOCACHE (48) into per-run files and uses fresh TANDRIO_HOME/workspace dirs.
        Only --purge invokes sudo -n purge before each run (system-wide, macOS).
  - Memory footprint:
      * RSS via `ps -o pid=,rss=` (1024-byte KiB blocks -> MiB = bytes / 2^20, MB = bytes / 10^6).
      * Physical footprint via `footprint -j` (`phys_footprint` in bytes; closest macOS
        equivalent to private/PSS dirty memory).
      * Turn progression via local mock OpenAI Chat Completions SSE server:
        idle -> Turn 1 (plain text) -> Turn 2 (Rust code block triggering syntect lazy init).
      * Multi-instance marginal cost: 1, 2, and 4 concurrent PTY instances sampled together.
"""

from __future__ import annotations

import argparse
import fcntl
import http.server
import json
import os
import pty
import re
import select
import shutil
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
from pathlib import Path
from typing import Any

ANSI_RE = re.compile(
    rb"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]"
)
F_NOCACHE = 48
MIB = 1024 * 1024
MB = 1000 * 1000


def strip_ansi(raw: bytes) -> str:
    return ANSI_RE.sub(b" ", raw).decode("utf-8", errors="replace")


def summarize(values: list[float]) -> dict[str, Any]:
    if not values:
        return {"n": 0}
    s = sorted(values)
    n = len(s)

    def pct(p: float) -> float:
        idx = min(n - 1, max(0, int(round((p / 100.0) * (n - 1)))))
        return round(s[idx], 3)

    return {
        "n": n,
        "min": round(s[0], 3),
        "median": round(statistics.median(s), 3),
        "mean": round(statistics.mean(s), 3),
        "p90": pct(90),
        "p95": pct(95),
        "max": round(s[-1], 3),
        "values": [round(v, 3) for v in values],
    }


def write_bench_config(
    home_dir: Path,
    trusted_root: Path,
    base_url: str,
    skills_enabled: bool,
) -> Path:
    home_dir.mkdir(parents=True, exist_ok=True)
    cfg_path = home_dir / "config.toml"
    cfg_path.write_text(
        f"""provider = "bench"
model = "bench-model"

[[providers]]
id = "bench"
api = "chat_completions"
base_url = "{base_url}"
api_key = "bench-key"
model_discovery = false

[[providers.models]]
id = "bench-model"
context_window = 128000
max_completion_tokens = 4096

[workspace]
trusted_roots = [{str(trusted_root)!r}]

[skills]
enabled = {"true" if skills_enabled else "false"}
""",
        encoding="utf-8",
    )
    return cfg_path


def copy_nocache(src: Path, dst: Path) -> None:
    """Copy file to dst with macOS F_NOCACHE enabled on both descriptors."""
    src_fd = os.open(src, os.O_RDONLY)
    try:
        try:
            fcntl.fcntl(src_fd, F_NOCACHE, 1)
        except OSError:
            pass
        dst_fd = os.open(dst, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o755)
        try:
            try:
                fcntl.fcntl(dst_fd, F_NOCACHE, 1)
            except OSError:
                pass
            while True:
                chunk = os.read(src_fd, 1024 * 1024)
                if not chunk:
                    break
                os.write(dst_fd, chunk)
        finally:
            os.close(dst_fd)
    finally:
        os.close(src_fd)


def clean_env(home_base: Path, tandrio_home: Path, rust_log: str | None = None) -> dict[str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin"),
        "HOME": str(home_base),
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
        "TANDRIO_HOME": str(tandrio_home),
    }
    if rust_log:
        env["RUST_LOG"] = rust_log
    return env


def graceful_close_pty(
    proc: subprocess.Popen[bytes], master_fd: int, timeout: float = 2.0
) -> int:
    if proc.poll() is None:
        try:
            # Clear any typed test characters before issuing /exit.
            os.write(master_fd, b"\x15/exit\r")
        except OSError:
            pass
        deadline = time.perf_counter() + timeout
        while time.perf_counter() < deadline:
            if proc.poll() is not None:
                break
            r, _, _ = select.select([master_fd], [], [], 0.02)
            if r:
                try:
                    os.read(master_fd, 65536)
                except OSError:
                    break
            time.sleep(0.01)
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    try:
        os.close(master_fd)
    except OSError:
        pass
    return proc.returncode if proc.returncode is not None else -1


def run_single_startup_probe(
    binary: Path,
    cwd: Path,
    home_base: Path,
    tandrio_home: Path,
    early_input: bool = False,
    log_file: Path | None = None,
    rust_log: str | None = None,
) -> dict[str, float]:
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
    cmd = [str(binary)]
    if log_file is not None:
        cmd.extend(["--log-file", str(log_file)])
    env = clean_env(home_base, tandrio_home, rust_log=rust_log)

    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        cwd=str(cwd),
        env=env,
        start_new_session=True,
    )
    os.close(slave)

    buf = b""
    t_alt: float | None = None
    t_frame: float | None = None
    t_send: float | None = None
    t_input: float | None = None
    sent = False
    frame_complete = False
    deadline = t0 + 8.0

    try:
        while time.perf_counter() < deadline:
            r, _, _ = select.select([master], [], [], 0.01)
            if r:
                try:
                    data = os.read(master, 65536)
                except OSError:
                    break
                if not data:
                    break
                now = time.perf_counter()
                buf += data

                if t_alt is None and b"\x1b[?1049h" in buf:
                    t_alt = (now - t0) * 1000.0

                if not frame_complete:
                    plain_buf = strip_ansi(buf)
                    if "bench-model" in plain_buf and ("help" in plain_buf or "Enter" in plain_buf):
                        t_frame = (now - t0) * 1000.0
                        frame_complete = True

                if not sent:
                    trigger = (t_alt is not None) if early_input else frame_complete
                    if trigger:
                        attrs = termios.tcgetattr(master)
                        if not (attrs[3] & termios.ECHO):
                            t_send = (time.perf_counter() - t0) * 1000.0
                            os.write(master, b"Z")
                            sent = True
                            # This chunk was read before the key was sent.
                            continue

                if sent and t_input is None:
                    if "Z" in strip_ansi(data):
                        t_input = (now - t0) * 1000.0

                if frame_complete and sent and t_input is not None:
                    break

            if proc.poll() is not None:
                break
    finally:
        graceful_close_pty(proc, master)

    if t_alt is None or t_frame is None or t_input is None or t_send is None:
        plain = strip_ansi(buf)[-400:]
        raise RuntimeError(
            f"Startup probe incomplete: alt={t_alt} frame={t_frame} send={t_send} input={t_input} tail={plain!r}"
        )
    return {
        "t_alt_screen_ms": t_alt,
        "t_first_frame_ms": t_frame,
        "t_send_ms": t_send,
        "t_first_input_ms": t_input,
        "input_after_frame_ms": max(0.0, t_input - t_frame),
    }


def bench_version_baseline(binary: Path, warmup: int = 3, runs: int = 15) -> dict[str, Any]:
    for _ in range(warmup):
        subprocess.run([str(binary), "--version"], check=True, capture_output=True)
    times = []
    for _ in range(runs):
        t0 = time.perf_counter()
        subprocess.run([str(binary), "--version"], check=True, capture_output=True)
        times.append((time.perf_counter() - t0) * 1000.0)
    return summarize(times)


def bench_startup_warm(
    binary: Path,
    workspace: Path,
    skills_enabled: bool,
    warmup: int = 3,
    runs: int = 15,
    early_input: bool = False,
) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix="tandrio_warm_"))
    try:
        home = tmp / "home"
        write_bench_config(home, workspace, "http://127.0.0.1:9/v1", skills_enabled)
        for _ in range(warmup):
            run_single_startup_probe(binary, workspace, tmp, home, early_input=early_input)
        samples = [
            run_single_startup_probe(binary, workspace, tmp, home, early_input=early_input)
            for _ in range(runs)
        ]
        return {
            "workspace": str(workspace),
            "skills_enabled": skills_enabled,
            "early_input": early_input,
            "t_alt_screen_ms": summarize([s["t_alt_screen_ms"] for s in samples]),
            "t_first_frame_ms": summarize([s["t_first_frame_ms"] for s in samples]),
            "t_first_input_ms": summarize([s["t_first_input_ms"] for s in samples]),
            "input_after_frame_ms": summarize([s["input_after_frame_ms"] for s in samples]),
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def bench_startup_cold(
    binary: Path,
    skills_enabled: bool = False,
    runs: int = 10,
    *,
    purge: bool = False,
) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix="tandrio_cold_"))
    try:
        samples = []
        for i in range(runs):
            run_dir = tmp / f"run_{i}"
            home = run_dir / "home"
            ws = run_dir / "ws"
            ws.mkdir(parents=True)
            write_bench_config(home, ws, "http://127.0.0.1:9/v1", skills_enabled)
            bin_copy = run_dir / "tandrio"
            copy_nocache(binary, bin_copy)
            if purge:
                subprocess.run(["sudo", "-n", "purge"], check=True, timeout=5)
            samples.append(run_single_startup_probe(bin_copy, ws, run_dir, home, early_input=False))
        return {
            "method": "sudo purge + fresh copy" if purge else "F_NOCACHE binary copy + fresh TANDRIO_HOME/ws (no root purge; dyld shared cache warm)",
            "skills_enabled": skills_enabled,
            "t_alt_screen_ms": summarize([s["t_alt_screen_ms"] for s in samples]),
            "t_first_frame_ms": summarize([s["t_first_frame_ms"] for s in samples]),
            "t_first_input_ms": summarize([s["t_first_input_ms"] for s in samples]),
            "input_after_frame_ms": summarize([s["input_after_frame_ms"] for s in samples]),
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def measure_pids_memory(pids: list[int], include_categories: bool = False) -> dict[str, Any]:
    ps_out = subprocess.check_output(
        ["ps", "-o", "pid=,rss=", "-p", ",".join(map(str, pids))],
        text=True,
    )
    rss_by_pid: dict[int, int] = {}
    for line in ps_out.strip().splitlines():
        parts = line.split()
        if len(parts) == 2:
            rss_by_pid[int(parts[0])] = int(parts[1]) * 1024  # KiB -> bytes

    fp_fd, fp_path = tempfile.mkstemp(prefix="tandrio_fp_", suffix=".json")
    os.close(fp_fd)
    try:
        subprocess.run(
            ["footprint", "-j", fp_path, *map(str, pids)],
            check=True,
            capture_output=True,
            text=True,
        )
        with open(fp_path, encoding="utf-8") as f:
            fp_data = json.load(f)
    finally:
        if os.path.exists(fp_path):
            os.unlink(fp_path)

    fp_by_pid: dict[int, int] = {}
    cats_by_pid: dict[int, dict[str, Any]] = {}
    for p in fp_data.get("processes", []):
        pid = int(p["pid"])
        fp_by_pid[pid] = int(p["footprint"])
        if include_categories:
            cats_by_pid[pid] = p.get("categories", {})

    total_rss = sum(rss_by_pid.get(pid, 0) for pid in pids)
    total_fp = int(fp_data.get("total footprint", sum(fp_by_pid.values())))

    child_pids: list[int] = []
    for pid in pids:
        r = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True)
        if r.returncode == 0 and r.stdout.strip():
            child_pids.extend(int(x) for x in r.stdout.strip().splitlines())

    res: dict[str, Any] = {
        "pids": pids,
        "child_pids": child_pids,
        "per_pid_rss_bytes": rss_by_pid,
        "per_pid_footprint_bytes": fp_by_pid,
        "total_rss_bytes": total_rss,
        "total_rss_mib": round(total_rss / MIB, 3),
        "total_rss_mb": round(total_rss / MB, 3),
        "total_footprint_bytes": total_fp,
        "total_footprint_mib": round(total_fp / MIB, 3),
        "total_footprint_mb": round(total_fp / MB, 3),
        "footprint_shared": fp_data.get("shared"),
    }
    if include_categories:
        res["categories_by_pid"] = cats_by_pid
    return res


def capture_vmmap_summary(pid: int) -> str:
    r = subprocess.run(["vmmap", "--summary", str(pid)], capture_output=True, text=True)
    return r.stdout


class MockOpenAIServer:
    def __init__(self) -> None:
        self.mode = "text"
        self.turn_done = threading.Event()
        self.requests: list[str] = []
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:
                pass

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                _ = self.rfile.read(length)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.end_headers()
                if parent.mode == "text":
                    txt = (
                        "Hello! This is a plain text response from the local mock server "
                        "used to measure Tandrio memory usage after completing one full turn "
                        "without triggering syntax highlighting. TEXT_DONE."
                    )
                else:
                    txt = (
                        "Here is a Rust example:\n"
                        "```rust\n"
                        "use std::collections::HashMap;\n\n"
                        "pub fn word_count(text: &str) -> HashMap<&str, usize> {\n"
                        "    let mut map = HashMap::new();\n"
                        "    for word in text.split_whitespace() {\n"
                        "        *map.entry(word).or_insert(0) += 1;\n"
                        "    }\n"
                        "    map\n"
                        "}\n"
                        "```\n"
                        "SYNTAX_DONE."
                    )
                chunks = [
                    {
                        "id": "chatcmpl-bench",
                        "object": "chat.completion.chunk",
                        "choices": [
                            {
                                "index": 0,
                                "delta": {"role": "assistant", "content": txt},
                                "finish_reason": None,
                            }
                        ],
                    },
                    {
                        "id": "chatcmpl-bench",
                        "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                        "usage": {
                            "prompt_tokens": 32,
                            "completion_tokens": 48,
                            "total_tokens": 80,
                        },
                    },
                ]
                for c in chunks:
                    self.wfile.write(f"data: {json.dumps(c)}\n\n".encode("utf-8"))
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
                parent.requests.append(self.path)
                parent.turn_done.set()

        self._srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self._srv.server_address[1]
        self._thread = threading.Thread(target=self._srv.serve_forever, daemon=True)

    def __enter__(self) -> "MockOpenAIServer":
        self._thread.start()
        return self

    def __exit__(self, *args: Any) -> None:
        self._srv.shutdown()
        self._srv.server_close()


def spawn_pty_session(
    binary: Path, cwd: Path, home_base: Path, tandrio_home: Path
) -> tuple[subprocess.Popen[bytes], int]:
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
    proc = subprocess.Popen(
        [str(binary)],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        cwd=str(cwd),
        env=clean_env(home_base, tandrio_home),
        start_new_session=True,
    )
    os.close(slave)
    return proc, master


def drain_pty(master_fd: int, marker: bytes | None = None, timeout: float = 3.0) -> bytes:
    end = time.perf_counter() + timeout
    buf = b""
    while time.perf_counter() < end:
        r, _, _ = select.select([master_fd], [], [], 0.05)
        if r:
            try:
                data = os.read(master_fd, 65536)
            except OSError:
                break
            if not data:
                break
            buf += data
            if marker and marker in buf:
                return buf
    return buf


def require_running(proc: subprocess.Popen[bytes]) -> None:
    code = proc.poll()
    if code is not None:
        raise RuntimeError(f"Tandrio exited with status {code} before memory sampling")


def require_render(
    proc: subprocess.Popen[bytes], master: int, marker: bytes, timeout: float
) -> None:
    output = drain_pty(master, marker, timeout=timeout)
    require_running(proc)
    if marker not in output:
        raise RuntimeError(f"Tandrio did not render {marker!r} within {timeout}s")


def bench_conversation_memory(binary: Path, repo_root: Path) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix="tandrio_conv_"))
    try:
        with MockOpenAIServer() as srv:
            home = tmp / "home"
            write_bench_config(
                home, repo_root, f"http://127.0.0.1:{srv.port}/v1", skills_enabled=True
            )
            proc, master = spawn_pty_session(binary, repo_root, tmp, home)
            try:
                require_render(proc, master, b"bench-model", timeout=4.0)
                time.sleep(3.0)
                drain_pty(master, timeout=0.1)
                require_running(proc)
                idle_mem = measure_pids_memory([proc.pid], include_categories=True)
                idle_vmmap = capture_vmmap_summary(proc.pid)

                def run_turn(mode: str, prompt: bytes, marker: bytes) -> dict[str, Any]:
                    srv.mode = mode
                    srv.turn_done.clear()
                    os.write(master, prompt + b"\r")
                    # The TUI writes frames while consuming keystrokes. Drain the
                    # PTY while waiting so a full output buffer cannot stall input.
                    output = drain_pty(master, marker, timeout=5.0)
                    require_running(proc)
                    if not srv.turn_done.wait(timeout=0.5):
                        raise RuntimeError(f"{mode} request did not complete within 5s")
                    if marker not in output:
                        raise RuntimeError(f"Tandrio did not render the {mode} response")
                    time.sleep(2.0)
                    drain_pty(master, timeout=0.1)
                    require_running(proc)
                    return measure_pids_memory([proc.pid], include_categories=True)

                turn1_mem = run_turn("text", b"Say hello briefly", b"TEXT_DONE")
                turn2_mem = run_turn("code", b"Show a rust function", b"SYNTAX_DONE")
                turn2_vmmap = capture_vmmap_summary(proc.pid)

                return {
                    "requests_completed": len(srv.requests),
                    "idle": idle_mem,
                    "after_turn1_text": turn1_mem,
                    "after_turn2_code": turn2_mem,
                    "idle_vmmap_summary": idle_vmmap,
                    "turn2_vmmap_summary": turn2_vmmap,
                }
            finally:
                graceful_close_pty(proc, master)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def bench_multi_instance(
    binary: Path,
    workspace: Path,
    skills_enabled: bool,
    counts: tuple[int, ...] = (1, 2, 4),
    repeats: int = 3,
) -> dict[str, Any]:
    by_count: dict[str, Any] = {}
    for n in counts:
        runs = []
        for rep in range(repeats):
            tmp = Path(tempfile.mkdtemp(prefix=f"tandrio_multi_{n}_{rep}_"))
            sessions: list[tuple[subprocess.Popen[bytes], int]] = []
            try:
                for i in range(n):
                    home = tmp / f"home_{i}"
                    write_bench_config(
                        home, workspace, "http://127.0.0.1:9/v1", skills_enabled=skills_enabled
                    )
                    proc, master = spawn_pty_session(binary, workspace, tmp, home)
                    sessions.append((proc, master))
                for proc, master in sessions:
                    require_render(proc, master, b"bench-model", timeout=4.0)
                time.sleep(3.0)
                for proc, master in sessions:
                    drain_pty(master, timeout=0.1)
                    require_running(proc)
                pids = [proc.pid for proc, _ in sessions]
                runs.append(measure_pids_memory(pids, include_categories=(rep == 0 and n == 1)))
            finally:
                for proc, master in sessions:
                    graceful_close_pty(proc, master)
                shutil.rmtree(tmp, ignore_errors=True)

        rss_mibs = [r["total_rss_mib"] for r in runs]
        fp_mibs = [r["total_footprint_mib"] for r in runs]
        by_count[str(n)] = {
            "total_rss_mib": summarize(rss_mibs),
            "total_footprint_mib": summarize(fp_mibs),
            "runs": runs,
        }

    med_rss = {int(k): v["total_rss_mib"]["median"] for k, v in by_count.items()}
    med_fp = {int(k): v["total_footprint_mib"]["median"] for k, v in by_count.items()}

    def marginal(m: dict[int, float]) -> dict[str, float]:
        out: dict[str, float] = {}
        if 1 in m and 2 in m:
            out["1_to_2_mib"] = round(m[2] - m[1], 3)
        if 1 in m and 4 in m:
            out["1_to_4_avg_mib"] = round((m[4] - m[1]) / 3.0, 3)
        if 2 in m and 4 in m:
            out["2_to_4_avg_mib"] = round((m[4] - m[2]) / 2.0, 3)
        return out

    return {
        "workspace": str(workspace),
        "skills_enabled": skills_enabled,
        "repeats": repeats,
        "by_count": by_count,
        "marginal_rss": marginal(med_rss),
        "marginal_footprint": marginal(med_fp),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Tandrio startup and memory benchmark")
    parser.add_argument(
        "--suite",
        choices=["all", "startup", "memory", "diag"],
        default="all",
        help="Benchmark suite to run",
    )
    parser.add_argument("--binary", default="target/release/tandrio")
    parser.add_argument("--warm-runs", type=int, default=15)
    parser.add_argument("--cold-runs", type=int, default=10)
    parser.add_argument(
        "--purge", action="store_true",
        help="Run sudo -n purge before each cold start (clears system-wide macOS caches)",
    )
    parser.add_argument("--mem-repeats", type=int, default=3)
    parser.add_argument("--json-out", default="")
    args = parser.parse_args()

    repo_root = Path.cwd().resolve()
    binary = (repo_root / args.binary).resolve()
    if not binary.exists():
        print(f"Binary not found: {binary}", file=sys.stderr)
        return 1

    results: dict[str, Any] = {
        "binary": str(binary),
        "binary_bytes": binary.stat().st_size,
        "repo_root": str(repo_root),
    }

    if args.suite in ("all", "startup"):
        clean_ws = Path(tempfile.mkdtemp(prefix="tandrio_clean_ws_"))
        try:
            results["startup"] = {
                "version_baseline_ms": bench_version_baseline(binary, warmup=3, runs=args.warm_runs),
                "warm_clean_minimal": bench_startup_warm(
                    binary, clean_ws, skills_enabled=False, warmup=3, runs=args.warm_runs
                ),
                "warm_repo_default": bench_startup_warm(
                    binary, repo_root, skills_enabled=True, warmup=3, runs=args.warm_runs
                ),
                "warm_repo_early_input": bench_startup_warm(
                    binary, repo_root, skills_enabled=True, warmup=3, runs=10, early_input=True
                ),
                "cold_clean_minimal": bench_startup_cold(
                    binary, skills_enabled=False, runs=args.cold_runs, purge=args.purge
                ),
            }
        finally:
            shutil.rmtree(clean_ws, ignore_errors=True)

    if args.suite in ("all", "memory"):
        clean_ws = Path(tempfile.mkdtemp(prefix="tandrio_mem_clean_"))
        try:
            results["memory"] = {
                "conversation_repo": bench_conversation_memory(binary, repo_root),
                "multi_repo": bench_multi_instance(
                    binary, repo_root, skills_enabled=True, counts=(1, 2, 4), repeats=args.mem_repeats
                ),
                "multi_clean": bench_multi_instance(
                    binary, clean_ws, skills_enabled=False, counts=(1, 2, 4), repeats=args.mem_repeats
                ),
            }
        finally:
            shutil.rmtree(clean_ws, ignore_errors=True)

    if args.suite == "diag":
        tmp = Path(tempfile.mkdtemp(prefix="tandrio_diag_"))
        try:
            home = tmp / "home"
            write_bench_config(home, repo_root, "http://127.0.0.1:9/v1", skills_enabled=True)
            log_path = tmp / "tandrio.log"
            timing = run_single_startup_probe(
                binary, repo_root, tmp, home, log_file=log_path, rust_log="debug"
            )
            log_lines = log_path.read_text(encoding="utf-8", errors="replace").splitlines()
            results["diag"] = {
                "timing": timing,
                "log_line_count": len(log_lines),
                "log_lines": log_lines[:80],
            }
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    text = json.dumps(results, indent=2, ensure_ascii=False)
    if args.json_out:
        Path(args.json_out).write_text(text, encoding="utf-8")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
