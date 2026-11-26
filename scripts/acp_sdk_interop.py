"""Typed SDK subprocess driver with an isolated synthetic loopback fixture.

This driver owns and waits for both the agent and the reference client. Reports retain no wire bodies, stderr, paths or credentials.
"""
import argparse
from dataclasses import asdict, dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time

from acp_interop import LocalChat, _config, _sse


_SCENARIO_TIMEOUT = 45
_CLEANUP_TIMEOUT = 5


@dataclass
class SDKReport:
    protocol: int
    scenario: str
    status: str = "FAIL"
    completed_steps: int = 0
    client_exit_code: int | None = None
    agent_exit_code: int | None = None
    cancelled_terminal_observed: bool = False
    resumed_without_reexecution: bool = False


class SDKFixture:
    """Fresh listener, a single append effect, and actual HTTP arrival marker."""
    def __init__(self, arrival):
        self.arrival = arrival
        self.stop = threading.Event()
        self.lock = threading.Lock()
        self.calls = 0
        self.slow_arrived = threading.Event()

    def __enter__(self):
        try:
            self.server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        except PermissionError as error:
            if error.errno in (1, 13):
                print(f"SDK_FIXTURE_BIND_DENIED errno={error.errno}", file=sys.stderr)
            raise
        self.server.fixture = self
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        return self

    def __exit__(self, *_args):
        self.stop.set()
        self.server.shutdown()
        self.thread.join(timeout=2)
        self.server.server_close()

    def response(self, body):
        messages = json.loads(body).get("messages", [])
        users = [m.get("content") for m in messages if m.get("role") == "user"]
        latest = users[-1] if users else None
        slow = latest == "SDK_FIXTURE_SLOW" or latest == [{"type": "text", "text": "SDK_FIXTURE_SLOW"}]
        with self.lock:
            self.calls += 1
            first = self.calls == 1
        if slow:
            # Created only after the slow HTTP request arrived; never a timer.
            with self.arrival.open("xb") as marker:
                marker.write(b"arrived")
            self.slow_arrived.set()
            self.stop.wait(35)
            return LocalChat._text("done")
        if first:
            return _sse(json.dumps({"choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0, "id": "sdk-fixture-append", "type": "function", "function": {
                    "name": "bash", "arguments": json.dumps({"command": "printf 'fixture\\n' >> sdk-effect.txt"})}}]},
                "finish_reason": "tool_calls"}]}))
        return LocalChat._text("done")


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def do_POST(self):
        try:
            length = int(self.headers.get("Content-Length", "0"))
            if self.path != "/v1/chat/completions" or not 0 < length <= 1024 * 1024:
                self.send_error(400)
                return
            payload = self.server.fixture.response(self.rfile.read(length)).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)
        except (OSError, ValueError):
            self.close_connection = True


def _client_report(raw, protocol):
    value = json.loads(raw)
    if type(value) is not dict or set(value) != {
        "protocol", "status", "completed_steps", "session_updates", "agent_exit_code",
        "cancelled_terminal_observed", "resumed_without_reexecution"
    }:
        raise ValueError("invalid client report")
    if type(value["protocol"]) is not int or value["protocol"] != protocol:
        raise ValueError("invalid protocol")
    if value["status"] not in ("stdio_external_completed", "stdio_external_failed"):
        raise ValueError("invalid status")
    for key in ("completed_steps", "session_updates"):
        if type(value[key]) is not int or not 0 <= value[key] <= 100000:
            raise ValueError("invalid count")
    if value["agent_exit_code"] is not None and type(value["agent_exit_code"]) is not int:
        raise ValueError("invalid exit")
    for key in ("cancelled_terminal_observed", "resumed_without_reexecution"):
        if type(value[key]) is not bool:
            raise ValueError("invalid flag")
    return value


def _kill_and_wait(child):
    # A signal is not an exit observation. Even if kill fails, still try wait.
    try:
        child.kill()
    except OSError:
        pass
    try:
        return child.wait(timeout=_CLEANUP_TIMEOUT)
    except (OSError, subprocess.TimeoutExpired):
        return None


def _run_owned_pair(agent_command, client_command, workspace, state, report):
    agent = client = None
    deadline = time.monotonic() + _SCENARIO_TIMEOUT
    env = {"PATH": os.defpath, "HOME": str(state), "TMPDIR": str(state),
           "XDG_CONFIG_HOME": str(state), "XDG_STATE_HOME": str(state)}
    try:
        agent = subprocess.Popen(agent_command, cwd=workspace, env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        try:
            client = subprocess.Popen(client_command, cwd=workspace, env=env,
                stdin=agent.stdout, stdout=agent.stdin, stderr=subprocess.DEVNULL)
        finally:
            # Only the children retain the cross-connected pipe endpoints.
            # Keeping the parent's copies open would hide client/agent EOF.
            agent.stdin.close()
            agent.stdout.close()
        report.client_exit_code = client.wait(timeout=max(0, deadline - time.monotonic()))
        if report.client_exit_code != 0:
            return False
        report.agent_exit_code = agent.wait(timeout=max(0, deadline - time.monotonic()))
        return report.agent_exit_code == 0
    finally:
        # Also covers partial launch, client failure, timeout, and interruption.
        # These are only handles returned by our own successful Popen calls.
        for child, field in ((client, "client_exit_code"), (agent, "agent_exit_code")):
            if child is not None and getattr(report, field) is None:
                setattr(report, field, _kill_and_wait(child))


def run_sdk_scenario(agent: Path, client: Path, protocol: int, scenario: str, output: Path) -> int:
    if type(protocol) is not int or protocol not in (1, 2) or scenario not in ("lifecycle", "cancel"):
        raise ValueError("invalid scenario")
    if any(not isinstance(p, Path) or not p.is_absolute() for p in (agent, client, output)):
        raise ValueError("explicit absolute paths required")
    report = SDKReport(protocol, scenario)
    try:
        with tempfile.TemporaryDirectory(prefix="acp-sdk-") as temporary:
            root = Path(temporary)
            workspace, state = root / "workspace", root / "state"
            workspace.mkdir()
            state.mkdir()
            arrival = workspace / "slow-arrived"
            effect = workspace / "sdk-effect.txt"

            def prompt(text):
                return {"method": "session/prompt", "params": {"sessionId": "$session",
                    "prompt": [{"type": "text", "text": text}]}}

            second = prompt("SDK_FIXTURE_SLOW" if scenario == "cancel" else "SDK_FIXTURE_NEXT")
            if scenario == "cancel":
                second["cancelWhenFile"] = str(arrival)
            steps = [{"method": "authenticate", "params": {"methodId": "configured_credentials"}},
                     {"method": "session/new"}, prompt("SDK_FIXTURE_APPEND"), second,
                     {"method": "session/close", "params": {"sessionId": "$session"}, "effectFile": str(effect)},
                     {"method": "session/resume", "params": {"sessionId": "$session"}, "effectFile": str(effect)},
                     prompt("SDK_FIXTURE_AFTER_RESUME"),
                     {"method": "session/close", "params": {"sessionId": "$session"}, "effectFile": str(effect)}]
            script, config = root / "steps.json", root / "config.toml"
            script.write_text(json.dumps(steps))
            with SDKFixture(arrival) as fixture:
                config.write_text(_config(fixture.port))
                config_dir = state / ".nanobuild"
                config_dir.mkdir()
                (config_dir / "config.toml").write_text(config.read_text())
                client_output = workspace / "client-report.json"
                command = [str(client), "--protocol", str(protocol), "--workspace", str(workspace),
                    "--state-root", str(state), "--state-dir", str(state), "--script", str(script),
                    "--permission", "allow_once", "--stdio-report", str(client_output)]
                completed = _run_owned_pair(
                    [str(agent), "--acp", "--acp-state-dir", str(state)], command,
                    workspace, state, report)
                # Separate, bounded report channel; stdout carries SDK protocol only.
                with client_output.open("rb") as result_file:
                    raw = result_file.read(16385)
                if len(raw) > 16384:
                    raise ValueError("oversized client report")
                value = _client_report(raw, protocol)
                for key in ("completed_steps", "cancelled_terminal_observed", "resumed_without_reexecution"):
                    setattr(report, key, value[key])
                # The fixed reference client shares this workspace with the agent.
                # Check observable effects in addition to its step report.
                def matches(path, expected):
                    if not path.is_file():
                        return False
                    with path.open("rb") as observed:
                        return observed.read(len(expected) + 1) == expected

                if (completed and fixture.calls > 0 and matches(effect, b"fixture\n")
                    and (scenario != "cancel" or (fixture.slow_arrived.is_set() and matches(arrival, b"arrived")))
                    and value["agent_exit_code"] is None
                    and value["status"] == "stdio_external_completed" and value["completed_steps"] == len(steps)
                    and value["resumed_without_reexecution"]
                    and (scenario == "lifecycle" or value["cancelled_terminal_observed"])):
                    report.status = "PASS"
    except (OSError, ValueError, subprocess.TimeoutExpired):
        # Unobserved child exits remain null.
        pass
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(asdict(report), sort_keys=True) + "\n")
    return 0 if report.status == "PASS" else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", required=True, type=Path)
    parser.add_argument("--reference-client", required=True, type=Path)
    parser.add_argument("--protocol", required=True, type=int, choices=(1, 2))
    parser.add_argument("--scenario", required=True, choices=("lifecycle", "cancel"))
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    try:
        return run_sdk_scenario(args.agent, args.reference_client, args.protocol, args.scenario, args.output)
    except ValueError:
        parser.error("explicit absolute paths required")


if __name__ == "__main__":
    raise SystemExit(main())
