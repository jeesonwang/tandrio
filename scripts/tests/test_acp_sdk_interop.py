"""No-network SDK subprocess contract tests; fake listener, real process."""
from contextlib import contextmanager
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


class SDKDriverContract(unittest.TestCase):
    def setUp(self):
        self.assertIsNotNone(importlib.util.find_spec("acp_sdk_interop"), "SDK subprocess driver is absent")
        import acp_sdk_interop
        self.driver = acp_sdk_interop
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.agent = self.root / "agent with spaces"
        self.client = self.root / "client with spaces"
        self.output = self.root / "report.json"
        self.agent.write_text("#!/bin/sh\nexit 0\n")
        self.agent.chmod(0o700)

    def run_case(self, changes=None, exit_code=0, scenario="cancel", missing=None):
        report = {"protocol": 2, "status": "stdio_external_completed", "completed_steps": 8,
                  "session_updates": 3, "agent_exit_code": None,
                  "cancelled_terminal_observed": True, "resumed_without_reexecution": True}
        report.update(changes or {})
        self.client.write_text("#!" + sys.executable + "\nimport pathlib, sys\n"
            + "assert '--' not in sys.argv\n"
            + "pathlib.Path(sys.argv[sys.argv.index('--stdio-report')+1]).write_text("
            + repr(json.dumps(report)) + ")\nraise SystemExit(" + str(exit_code) + ")\n")
        self.client.chmod(0o700)
        real_fixture = self.driver.SDKFixture

        @contextmanager
        def simulated_listener(arrival):
            fixture = real_fixture(arrival)
            fixture.port = 12345
            fixture.stop.set()  # Direct calls need no blocking listener.
            if missing != "requests":
                response = fixture.response(b'{"messages":[{"role":"user","content":"SDK_FIXTURE_APPEND"}]}')
                event = next(json.loads(line[6:]) for line in response.splitlines() if line.startswith("data: {"))
                tool = event["choices"][0]["delta"]["tool_calls"][0]["function"]
                command = json.loads(tool["arguments"])["command"]
                self.assertEqual(command, "printf 'fixture\\n' >> sdk-effect.txt")
                if missing != "effect":
                    repeats = 2 if missing == "duplicate" else 1
                    self.agent.write_text("#!/bin/sh\n" + (command + "\n") * repeats)
                if scenario == "cancel" and missing != "slow":
                    fixture.response(b'{"messages":[{"role":"user","content":"SDK_FIXTURE_SLOW"}]}')
                    if missing == "marker":
                        arrival.unlink()
            if missing == "requests":
                # Independent synthetic append with zero requests to the fixture.
                self.agent.write_text("#!/bin/sh\nprintf 'fixture\\n' >> sdk-effect.txt\n")
            if missing == "slow":
                arrival.write_bytes(b"arrived")  # A file alone cannot prove slow request arrival.
            yield fixture

        with patch.object(self.driver, "SDKFixture", simulated_listener):
            result = self.driver.run_sdk_scenario(self.agent, self.client, 2, scenario, self.output)
        return result, json.loads(self.output.read_text())

    def test_explicit_paths_and_closed_report(self):
        code, report = self.run_case()
        self.assertEqual(code, 0)
        self.assertEqual(report["client_exit_code"], 0)
        self.assertEqual(report["agent_exit_code"], 0)
        self.assertEqual(set(report), {"protocol", "scenario", "status", "completed_steps",
            "client_exit_code", "agent_exit_code", "cancelled_terminal_observed", "resumed_without_reexecution"})

    def test_missing_observations_fail(self):
        for missing in ("requests", "slow", "marker", "effect", "duplicate"):
            with self.subTest(missing=missing):
                self.agent.write_text("#!/bin/sh\nexit 0\n")
                code, report = self.run_case(scenario="lifecycle" if missing == "requests" else "cancel", missing=missing)
                self.assertEqual(code, 1)
                self.assertEqual(report["status"], "FAIL")

    def test_invalid_inputs_spawn_nothing(self):
        with patch.object(self.driver.subprocess, "Popen") as spawn:
            for protocol, scenario, agent in [(0, "cancel", self.agent), (True, "cancel", self.agent),
                    (2, "unknown", self.agent), (2, "cancel", Path("relative"))]:
                with self.assertRaises(ValueError):
                    self.driver.run_sdk_scenario(agent, self.client, protocol, scenario, self.output)
            spawn.assert_not_called()

    def test_child_failure_never_passes(self):
        for changes, code in [({}, 7), ({"agent_exit_code": 9}, 0), ({"agent_exit_code": 0}, 0)]:
            with self.subTest(changes=changes, code=code):
                result, report = self.run_case(changes, code)
                self.assertNotEqual(result, 0)
                self.assertEqual(report["status"], "FAIL")
                self.assertEqual(report["client_exit_code"], code)
                self.assertEqual(report["agent_exit_code"], 0)

    def test_closed_typed_report_rejects_untrusted_client(self):
        for changes in [{"protocol": True}, {"completed_steps": True}, {"agent_exit_code": False},
                {"cancelled_terminal_observed": "true"}, {"resumed_without_reexecution": 1},
                {"secret": "never retain this body"}]:
            with self.subTest(changes=changes):
                result, report = self.run_case(changes)
                self.assertNotEqual(result, 0)
                self.assertNotIn("never retain", self.output.read_text())
                self.assertIs(type(report["completed_steps"]), int)
                self.assertIs(type(report["cancelled_terminal_observed"]), bool)

    def test_cancel_requires_terminal_and_lifecycle_does_not(self):
        for scenario, code in (("lifecycle", 0), ("cancel", 1)):
            result, report = self.run_case({"cancelled_terminal_observed": False}, scenario=scenario)
            self.assertEqual(result, code)
            self.assertFalse(report["cancelled_terminal_observed"])

    def test_missing_resume_effect_is_failure(self):
        result, report = self.run_case({"resumed_without_reexecution": False})
        self.assertEqual(result, 1)
        self.assertEqual(report["status"], "FAIL")

    def test_fixture_arrival_barrier_and_non_idempotent_effect(self):
        import threading
        import time
        arrival = self.root / "arrived"
        fixture = self.driver.SDKFixture(arrival)
        first = fixture.response(b'{"messages":[{"role":"user","content":"SDK_FIXTURE_APPEND"}]}')
        self.assertIn("bash", first)
        self.assertIn(">> sdk-effect.txt", first)
        self.assertFalse(arrival.exists())
        worker = threading.Thread(target=fixture.response, args=(b'{"messages":[{"role":"user","content":"SDK_FIXTURE_SLOW"}]}',))
        worker.start()
        try:
            deadline = time.monotonic() + 1
            while (not arrival.exists() or arrival.read_bytes() != b"arrived") and time.monotonic() < deadline:
                time.sleep(0.001)
            self.assertEqual(arrival.read_bytes(), b"arrived")
            self.assertTrue(worker.is_alive(), "slow request must remain pending until cancellation")
        finally:
            fixture.stop.set()
            worker.join(timeout=1)

    def test_listener_failure_does_not_invent_child_exits(self):
        with patch.object(self.driver, "SDKFixture") as fixture:
            fixture.return_value.__enter__.side_effect = PermissionError(1, "blocked")
            result = self.driver.run_sdk_scenario(self.agent, self.client, 2, "cancel", self.output)
        report = json.loads(self.output.read_text())
        self.assertEqual(result, 1)
        self.assertIsNone(report["client_exit_code"])
        self.assertIsNone(report["agent_exit_code"])


class OwnedSDKProcesses(unittest.TestCase):
    """Both helpers are real direct children; only their handles are cleaned up."""
    def setUp(self):
        import acp_sdk_interop
        self.driver = acp_sdk_interop
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.agent = self.root / "agent helper"
        self.client = self.root / "client helper"
        self.output = self.root / "report.json"
        self.handshake = self.root / "handshake"
        self.eof = self.root / "agent-eof"
        self.children = []
        self.observed = {"agent": [], "client": []}
        self.addCleanup(self.reap_helpers)

    def reap_helpers(self):
        for role, child, wait in self.children:
            if child.returncode is None:
                child.kill()
            wait(timeout=2)

    def run_pair(self, mode="normal", unconfirmed=None, client_path=None):
        import subprocess
        agent_code = r"""import pathlib, sys, time
print('READY', flush=True)
assert sys.stdin.readline() == 'GO\n'
print('ACK', flush=True)
"""
        if mode == "stderr":
            agent_code += "sys.stderr.write('x' * 131072)\nsys.stderr.flush()\n"
        if mode == "agent_failure":
            agent_code += "raise SystemExit(9)\n"
        else:
            agent_code += "sys.stdin.read()\npathlib.Path(" + repr(str(self.eof)) + ").write_text('eof')\n"
            if mode == "agent_hang":
                agent_code += "time.sleep(10)\n"
        value = {"protocol": 2, "status": "stdio_external_completed", "completed_steps": 8,
                 "session_updates": 3, "agent_exit_code": None,
                 "cancelled_terminal_observed": True, "resumed_without_reexecution": True}
        client_code = r"""import json, pathlib, sys, time
if '--stdio-report' not in sys.argv:
    raise SystemExit(6)
assert sys.stdin.readline() == 'READY\n'
print('GO', flush=True)
assert sys.stdin.readline() == 'ACK\n'
"""
        client_code += "pathlib.Path(" + repr(str(self.handshake)) + ").write_text('ready')\n"
        if mode == "stderr":
            client_code += "sys.stderr.write('y' * 131072)\nsys.stderr.flush()\n"
        if mode == "outer_timeout":
            client_code += "time.sleep(10)\n"
        if mode == "client_failure":
            client_code += "raise SystemExit(7)\n"
        elif mode == "agent_failure":
            client_code += "assert sys.stdin.read() == ''\nraise SystemExit(8)\n"
        else:
            client_code += "pathlib.Path(sys.argv[sys.argv.index('--stdio-report') + 1]).write_text(" + repr(json.dumps(value)) + ")\n"
        for path, code in ((self.agent, agent_code), (self.client, client_code)):
            compile(code, "owned-helper", "exec")
            path.write_text("#!" + sys.executable + "\n" + code)
            path.chmod(0o700)
        original = subprocess.Popen

        def spawn(command, **kwargs):
            child = original(command, **kwargs)
            role = "agent" if command[0] == str(self.agent) else "client"
            wait = child.wait
            self.children.append((role, child, wait))

            def observed_wait(*args, **kw):
                if role == unconfirmed:
                    raise subprocess.TimeoutExpired(command, kw.get("timeout", 0))
                code = wait(*args, **kw)
                self.observed[role].append(code)
                return code
            child.wait = observed_wait
            return child

        with patch.object(self.driver, "SDKFixture") as fixture, \
                patch.object(self.driver.subprocess, "Popen", side_effect=spawn), \
                patch.object(self.driver, "_SCENARIO_TIMEOUT", 4, create=True), \
                patch.object(self.driver, "_CLEANUP_TIMEOUT", 0.5, create=True):
            fixture.return_value.__enter__.return_value.port = 12345
            fixture.return_value.__enter__.return_value.calls = 0
            code = self.driver.run_sdk_scenario(self.agent, client_path or self.client, 2, "cancel", self.output)
        return code, json.loads(self.output.read_text())

    def assert_waits_match(self, report):
        self.assertEqual({role for role, _, _ in self.children}, {"client", "agent"})
        for role in ("client", "agent"):
            self.assertTrue(self.observed[role], role + " must have an actual successful wait")
            self.assertEqual(report[role + "_exit_code"], self.observed[role][-1])

    def test_report_only_pair_fails_with_clean_eof(self):
        code, report = self.run_pair()
        self.assertEqual(code, 1)
        self.assertEqual(report["status"], "FAIL")
        self.assertEqual((report["client_exit_code"], report["agent_exit_code"]), (0, 0))
        self.assertEqual(self.handshake.read_text(), "ready")
        self.assertEqual(self.eof.read_text(), "eof")
        self.assert_waits_match(report)
        self.assertEqual(set(report), {"protocol", "scenario", "status", "completed_steps",
            "client_exit_code", "agent_exit_code", "cancelled_terminal_observed", "resumed_without_reexecution"})

    def test_client_failure_waits_for_both(self):
        code, report = self.run_pair("client_failure")
        self.assertEqual(code, 1)
        self.assertEqual(report["client_exit_code"], 7)
        self.assert_waits_match(report)

    def test_agent_failure_waits_for_both(self):
        code, report = self.run_pair("agent_failure")
        self.assertEqual(code, 1)
        self.assertEqual(report["agent_exit_code"], 9)
        self.assert_waits_match(report)

    def test_outer_deadline_waits_for_both_owned_helpers(self):
        code, report = self.run_pair("outer_timeout")
        self.assertEqual(code, 1)
        self.assertEqual(self.handshake.read_text(), "ready")
        self.assertNotEqual(report["client_exit_code"], 0)
        self.assert_waits_match(report)

    def test_agent_deadline_after_client_success_cannot_pass(self):
        code, report = self.run_pair("agent_hang")
        self.assertEqual(code, 1)
        self.assertEqual(report["client_exit_code"], 0)
        self.assertNotEqual(report["agent_exit_code"], 0)
        self.assert_waits_match(report)

    def test_cleanup_wait_unconfirmed_keeps_null(self):
        for role in ("agent", "client"):
            with self.subTest(role=role):
                code, report = self.run_pair(unconfirmed=role)
                self.assertEqual(code, 1)
                self.assertEqual(report["status"], "FAIL")
                self.assertIsNone(report[role + "_exit_code"])
                self.assertIsNotNone(report[("client" if role == "agent" else "agent") + "_exit_code"])
                self.reap_helpers()
                self.children.clear()

    def test_stderr_cannot_fill_a_parent_pipe(self):
        code, report = self.run_pair("stderr")
        self.assertEqual(code, 1)
        self.assertEqual(report["status"], "FAIL")
        self.assertEqual((report["agent_exit_code"], report["client_exit_code"]), (0, 0))
        self.assertEqual(self.eof.read_text(), "eof")
        self.assert_waits_match(report)

    def test_agent_spawn_failure_keeps_both_exits_unknown(self):
        with patch.object(self.driver, "SDKFixture") as fixture:
            fixture.return_value.__enter__.return_value.port = 12345
            fixture.return_value.__enter__.return_value.calls = 0
            code = self.driver.run_sdk_scenario(self.root / "missing-agent", self.client, 2, "cancel", self.output)
        report = json.loads(self.output.read_text())
        self.assertEqual(code, 1)
        self.assertIsNone(report["agent_exit_code"])
        self.assertIsNone(report["client_exit_code"])

    def test_client_spawn_failure_reaps_only_started_agent(self):
        code, report = self.run_pair(client_path=self.root / "missing-client")
        self.assertEqual(code, 1)
        self.assertIsNone(report["client_exit_code"])
        self.assertIsNotNone(report["agent_exit_code"])
        self.assertEqual([role for role, _, _ in self.children], ["agent"])
        self.assertEqual(report["agent_exit_code"], self.observed["agent"][-1])


class ReferenceStdioContract(unittest.TestCase):
    def test_actual_sdk_stdio_mode_closes_pipes_and_separates_report(self):
        import os
        import acp_sdk_interop as driver
        binary = os.environ.get("ACP_REFERENCE_CLIENT")
        if not binary:
            self.skipTest("set ACP_REFERENCE_CLIENT to the current built example")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            state = root / "state"
            state.mkdir()
            script = root / "steps.json"
            script.write_text("[]")
            peer = root / "peer helper"
            eof = root / "eof"
            for version in (1, 2):
                with self.subTest(version=version):
                    client_report = root / ("report-" + str(version) + ".json")
                    code = r"""import json, pathlib, sys
request = json.loads(sys.stdin.readline())
assert request['method'] == 'initialize'
response = {'jsonrpc':'2.0', 'id':request['id'], 'result': {
    'protocolVersion': VERSION, 'agentCapabilities': {}, 'authMethods': [],
    ('info' if VERSION == 2 else 'agentInfo'): {'name':'owned-helper', 'version':'1'}}}
print(json.dumps(response), flush=True)
assert sys.stdin.read() == ''
pathlib.Path(EOF_PATH).write_text('clean')
""".replace("VERSION", str(version)).replace("EOF_PATH", repr(str(eof)))
                    compile(code, "owned-sdk-peer", "exec")
                    peer.write_text("#!" + sys.executable + "\n" + code)
                    peer.chmod(0o700)
                    report = driver.SDKReport(version, "lifecycle")
                    command = [binary, "--protocol", str(version), "--workspace", str(root),
                        "--state-root", str(state), "--script", str(script),
                        "--stdio-report", str(client_report)]
                    with patch.object(driver, "_SCENARIO_TIMEOUT", 5):
                        completed = driver._run_owned_pair([str(peer)], command, root, state, report)
                    self.assertTrue(completed)
                    self.assertEqual((report.client_exit_code, report.agent_exit_code), (0, 0))
                    self.assertEqual(eof.read_text(), "clean")
                    eof.unlink()
                    value = driver._client_report(client_report.read_bytes(), version)
                    self.assertEqual(value["status"], "stdio_external_completed")
                    self.assertIsNone(value["agent_exit_code"])
                    self.assertEqual(value["completed_steps"], 0)


class TerminalRouteContract(unittest.TestCase):
    def setUp(self):
        import hashlib
        self.sha = lambda data: hashlib.sha256(data).hexdigest()
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.here = self.root / "evidence/acp-acceptance-20261105/task-8B"
        self.here.mkdir(parents=True)
        route_path = Path(__file__).resolve().parents[2] / "evidence/acp-acceptance-20261105/task-8B/user_terminal_route.py"
        if not route_path.is_file():
            self.skipTest(f"acceptance harness not checked into repo: {route_path}")
        spec = importlib.util.spec_from_file_location("terminal_route_test", route_path)
        self.route = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.route)
        names = ["Cargo.toml", "Cargo.lock", "crates/acp/examples/reference_client.rs",
                 "scripts/acp_sdk_interop.py", "scripts/tests/test_acp_sdk_interop.py",
                 "evidence/acp-acceptance-20261105/task-8B/user_terminal_route.py",
                 "evidence/acp-acceptance-20261105/task-8B/run_checks.py"]
        self.sources = {}
        for name in names:
            p = self.root / name
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(b"ordinary fixture input")
            self.sources[name] = self.sha(p.read_bytes())
        self.agent = self.root / "agent"
        self.client = self.root / "client"
        self.agent.write_bytes(b"agent fixture")
        self.client.write_bytes(b"client fixture")
        self.binary_hashes = {"tandrio": self.sha(self.agent.read_bytes()),
                              "reference_client": self.sha(self.client.read_bytes())}

    def invoke(self, sources, changes=None, repin=True):
        import acp_sdk_interop
        import contextlib
        import io
        raw = json.dumps(sources).encode()
        original = json.dumps(self.sources).encode()
        identities = {"source_map_file_sha256": self.sha(raw if repin else original),
                      "source_count": len(sources), "binary_sha256": self.binary_hashes}
        identities.update(changes or {})
        (self.here / "rust-final-source.sanitized.json").write_bytes(raw)
        (self.here / "identities.sanitized.json").write_text(json.dumps(identities))
        args = ["route", "--agent", str(self.agent), "--reference-client", str(self.client),
                "--output", str(self.root / "report.json")]
        with patch.object(self.route, "ROOT", self.root), patch.object(self.route, "HERE", self.here), \
                patch.object(sys, "argv", args), patch.object(acp_sdk_interop, "run_sdk_scenario", return_value=0) as start, \
                contextlib.redirect_stderr(io.StringIO()):
            code = self.route.main()
        return code, start.call_count

    def test_valid_manifest_reaches_scenario_boundary(self):
        self.assertEqual(self.invoke(self.sources), (0, 1))

    def test_incomplete_or_corrupt_manifest_never_starts_scenario(self):
        missing = dict(self.sources)
        missing.pop("crates/acp/examples/reference_client.rs")
        cases = [({}, None, True), (missing, None, True), (missing, None, False),
                 (self.sources, {"source_count": 0}, True),
                 (self.sources, {"source_count": True}, True),
                 (self.sources, {"source_map_file_sha256": "0" * 64}, True),
                 (self.sources, {"source_map_file_sha256": None}, True)]
        for sources, changes, repin in cases:
            with self.subTest(size=len(sources), changes=changes, repin=repin):
                self.assertEqual(self.invoke(sources, changes, repin), (2, 0))


if __name__ == "__main__":
    unittest.main()
