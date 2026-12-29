"""Independent child-process wire tests; these do not prove ACP agent interop."""

import asyncio
import os
import json
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from acp_interop import (
    ProcessClient,
    ScenarioReport,
    WireError,
    _PromptTurn,
    _full,
    run_scenario,
)

# Deliberately independent wire peer: it knows no agent event encoder.
PEER = r"""
import json,sys
mode=sys.argv[1]
def send(v):
 print(json.dumps(v),flush=True)
if mode=='bad': print('SECRET malformed',flush=True)
if mode=='eof': sys.exit(7)
if mode=='oversize': print('x'*4096,flush=True)
if mode=='invalid_id': send({'jsonrpc':'2.0','id':True,'result':{}})
if mode=='partial': sys.stdout.write('{'); sys.stdout.flush(); sys.exit(0)
if mode=='error': send({'jsonrpc':'2.0','id':'driver-1','error':{'code':-1,'message':'SECRET','data':'SECRET'}})
if mode=='stubborn':
 import signal,time
 signal.signal(signal.SIGTERM,signal.SIG_IGN)
 time.sleep(30)
for line in sys.stdin:
 v=json.loads(line)
 if 'method' not in v:
  if v.get('id')=='callback': send({'jsonrpc':'2.0','method':'callback/done','params':{'ok':v.get('result')=={'accepted':True},'cancelled':v.get('error',{}).get('code')==-32800}})
  continue
 m=v['method']
 if m=='hang': continue
 if m=='reverse_cancel':
  send({'jsonrpc':'2.0','id':'callback','method':'client/wait','params':{}}); continue
 if m=='entered':
  send({'jsonrpc':'2.0','method':'$/cancel_request','params':{'requestId':'callback'}}); continue
 if m=='notice':
  send({'jsonrpc':'2.0','method':'noticed','params':{}}); continue
 if m=='$/cancel_request':
  send({'jsonrpc':'2.0','method':'cancelled','params':v['params']}); continue
 if m=='callbacks':
  send({'jsonrpc':'2.0','id':'callback','method':'client/check','params':{}})
  send({'jsonrpc':'2.0','method':'tick','params':{}})
 if 'id' in v: send({'jsonrpc':'2.0','id':v['id'],'result':{'accepted':True}})
"""


class DriverTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.clients = []

    async def asyncTearDown(self):
        for client in self.clients:
            await client.close()
        self.tmp.cleanup()

    async def client(self, mode="normal", **kwargs):
        client = await ProcessClient.start(
            [sys.executable, "-u", "-c", PEER, mode],
            workspace=self.root,
            state_dir=self.root / "state",
            **kwargs,
        )
        self.clients.append(client)
        return client

    async def test_real_process_roundtrip_and_notification(self):
        c = await self.client()
        self.assertEqual(await c.request("hello", {}, request_id=1), {"accepted": True})
        self.assertEqual(
            await c.request("hello", {}, request_id="1"), {"accepted": True}
        )
        await c.notify("notice", {})
        self.assertEqual((await c.next_notification())[0], "noticed")

    async def test_callback_can_wait_for_response_without_blocking_reader(self):
        done = asyncio.Event()

        async def callback(method, params):
            self.assertEqual(method, "client/check")
            result = await c.request("nested", {})
            done.set()
            return result

        c = await self.client(on_request=callback)
        self.assertEqual(await c.request("callbacks", {}), {"accepted": True})
        self.assertEqual((await c.next_notification())[0], "tick")
        await asyncio.wait_for(done.wait(), 1)
        self.assertEqual(
            await c.next_notification(),
            ("callback/done", {"ok": True, "cancelled": False}),
        )

    async def test_reverse_request_cancellation(self):
        cancelled = asyncio.Event()

        async def callback(method, params):
            await c.notify("entered", {})
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                cancelled.set()
                raise

        c = await self.client(on_request=callback)
        await c.notify("reverse_cancel", {})
        await asyncio.wait_for(cancelled.wait(), 1)
        self.assertEqual(
            await c.next_notification(),
            ("callback/done", {"ok": False, "cancelled": True}),
        )

    async def test_timeout_cancel_and_id_validation(self):
        c = await self.client()
        for value in [True, None, 1.2, [], {}]:
            with self.assertRaises(ValueError):
                await c.request("hello", {}, request_id=value)
        with self.assertRaises(TimeoutError):
            await c.request("hang", {}, timeout=0.03)
        task = asyncio.create_task(c.request("hang", {}, request_id="waiting"))
        await asyncio.sleep(0.03)
        with self.assertRaises(ValueError):
            await c.request("hello", {}, request_id="waiting")
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertEqual(
            await c.next_notification(), ("cancelled", {"requestId": "driver-1"})
        )
        self.assertEqual(
            await c.next_notification(), ("cancelled", {"requestId": "waiting"})
        )

    async def test_bad_frame_eof_and_redacted_diagnostics(self):
        for mode in ["bad", "eof", "oversize", "invalid_id", "partial", "error"]:
            c = await self.client(mode, frame_limit=1024)
            with self.assertRaises(WireError) as caught:
                await c.request("hello", {})
            self.assertNotIn("SECRET", str(caught.exception))

    async def test_close_reaps_and_rejects_new_requests(self):
        c = await self.client()
        await c.close()
        self.assertIsNotNone(c.process.returncode)
        with self.assertRaises(WireError):
            await c.request("hello", {})

    async def test_stubborn_process_is_killed_and_reaped(self):
        c = await self.client("stubborn")
        await asyncio.sleep(0.03)
        await asyncio.wait_for(c.close(), 2)
        self.assertIsNotNone(c.process.returncode)

    async def test_report_rejects_freeform_metadata(self):
        with self.assertRaises(ValueError):
            ScenarioReport(1, request_count="SECRET").to_json()

    async def test_report_whitelist_and_unknown_scenario_does_not_start(self):
        report = ScenarioReport(protocol_version=1)
        self.assertNotIn("traffic", report.to_json())
        self.assertIn('"unsaved_buffer_seen": false', report.to_json())
        with self.assertRaises(ValueError):
            run_scenario(
                Path("/not/run"), 1, "not-a-scenario", self.root / "report.json"
            )
        self.assertFalse((self.root / "report.json").exists())
        with self.assertRaises(ValueError):
            ScenarioReport(
                2,
                evidence="real-agent",
                status="agent_pass",
                unsaved_buffer_seen=True,
                buffer_source="unsaved",
                fs_reads=1,
            ).to_json()


class FullScenarioTests(unittest.IsolatedAsyncioTestCase):
    """Run the real report/cleanup path without sockets or an agent process."""

    async def run_full(self, protocol, observations):
        chat = SimpleNamespace(
            port=1,
            chat=2,
            saw_unsaved=protocol == 1,
            saw_disk=protocol == 2,
            close=lambda: None,
        )

        async def turn(
            binary, workspace, state_dir, requested, session, fixture, counts, resume
        ):
            counts["fs_reads"] = 1 if requested == 1 else 0
            return {
                "observed": observations[int(resume)],
                "session": "offline-session",
                "requests": 3 if resume else 4,
                "notes": 1,
                "exit": 0,
                "stderr": "acp_shutdown live_owned_resources=0 stdio_unconfirmed=-,-,-",
                "reexecuted": False,
                "rpc_error": None,
            }

        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "report.json"
            with patch("acp_interop.LocalChat", return_value=chat), patch(
                "acp_interop._agent_turn", side_effect=turn
            ):
                report = await _full(Path(__file__).resolve(), protocol, output)
            stored = json.loads(output.read_text())
        self.assertEqual(stored["status"], report.status)
        self.assertEqual(stored["request_count"], 7)
        self.assertEqual(stored["unconfirmed_cleanup"], 0)
        return report

    async def test_matching_versions_can_pass_in_both_processes(self):
        for protocol in (1, 2):
            with self.subTest(protocol=protocol):
                report = await self.run_full(protocol, (protocol, protocol))
                self.assertEqual(report.status, "agent_pass")

    async def test_wrong_version_in_either_process_cannot_pass(self):
        for protocol, observations in (
            (1, (1, 2)),
            (2, (2, 1)),
            (1, (2, 1)),
            (2, (1, 2)),
        ):
            with self.subTest(protocol=protocol, observations=observations):
                report = await self.run_full(protocol, observations)
                self.assertEqual(report.status, "agent_fail")

    async def test_invalid_version_in_either_process_cannot_pass(self):
        for protocol in (1, 2):
            for invalid in (None, 3, "1", True, float(protocol)):
                for observations in ((invalid, protocol), (protocol, invalid)):
                    with self.subTest(protocol=protocol, observations=observations):
                        report = await self.run_full(protocol, observations)
                        self.assertEqual(report.status, "agent_fail")

    async def test_fixture_construction_failure_removes_task_owned_files(self):
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            output = parent / "report.json"
            original_mkdtemp = tempfile.mkdtemp
            owned = []

            def create_owned(*args, **kwargs):
                root = Path(original_mkdtemp(*args, dir=parent, **kwargs))
                owned.append(root)
                return str(root)

            def fail_fixture():
                self.assertTrue((owned[0] / "workspace" / "note.txt").is_file())
                raise OSError("offline fixture construction failure")

            with patch("tempfile.mkdtemp", side_effect=create_owned), patch(
                "acp_interop.LocalChat", side_effect=fail_fixture
            ):
                with self.assertRaises(OSError):
                    await _full(Path(__file__).resolve(), 1, output)
            self.assertEqual(len(owned), 1)
            self.assertFalse(owned[0].exists())
            self.assertFalse(output.exists())


class OfflinePeerTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.peer = self.root / "peer"
        self.output = self.root / "report.json"
        self.started = asyncio.Event()
        self.clients = []
        start = ProcessClient.start

        async def track(command, **kwargs):
            client = await start([sys.executable, "-IS", *command], **kwargs)
            self.clients.append(client)
            self.started.set()
            return client

        self.enterContext(patch("acp_interop.ProcessClient.start", side_effect=track))
        self.chat = SimpleNamespace(port=1, chat=0, saw_disk=True, saw_unsaved=False, close=lambda: None)
        self.enterContext(patch("acp_interop.LocalChat", return_value=self.chat))
        self.addAsyncCleanup(self.reap)

    async def reap(self):
        for client in self.clients:
            await asyncio.wait_for(client.close(), 3)

    def write_peer(self, mode):
        self.peer.write_text("mode = " + repr(mode) + "\n" + """
import json, signal, sys, time
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
def send(**fields):
    print(json.dumps(dict(jsonrpc="2.0", **fields)), flush=True)
resumed = False
for line in sys.stdin:
    msg = json.loads(line)
    method = msg["method"]
    result = {}
    if method == "initialize":
        if mode == "block":
            time.sleep(6)
        result = {"protocolVersion": 2}
    if method == "session/new":
        result = {"sessionId": "offline"}
    if method == "session/prompt":
        def state(session, value, reason=None):
            update = {"sessionUpdate": "state_update", "state": value}
            if reason:
                update["stopReason"] = reason
            send(method="session/update", params={"sessionId": session, "update": update})
        if mode == "child_first":
            state("offline", "idle", "end_turn")  # stale initial idle
        state("offline", "running")
        if mode == "child_first":
            state("child", "idle", "end_turn")
            send(id=msg["id"], result=result)
            time.sleep(0.25)
            state("offline", "idle", "end_turn")
            continue
        if mode == "cancelled_turn":
            state("offline", "idle", "cancelled")
        state("offline", "idle", "end_turn")
    if method == "session/resume":
        resumed = True
    if resumed and mode == "early_error":
        from pathlib import Path
        Path(__file__).with_name("replayed").touch()
    if resumed and mode in {"fail", "cancel_finish", "early_error"}:
        send(id=msg["id"], error={"code": -32000, "message": "offline"})
        continue
    send(id=msg["id"], result=result)
print("acp_shutdown live_owned_resources=0", file=sys.stderr, flush=True)
if resumed and mode == "late_replay":
    from pathlib import Path
    Path(__file__).with_name("replayed").touch()
if resumed and mode in {"descendant", "stderr"}:
    import subprocess
    from pathlib import Path
    # The descendant reports completion outside the scenario's transient state.
    done = Path(__file__).with_name("done")
    ready = done.with_name("ready")
    child = "import time,sys; from pathlib import Path; Path(sys.argv[2]).touch(); time.sleep(1.5); Path(sys.argv[1]).touch()"
    subprocess.Popen([sys.executable, "-IS", "-c", child, str(done), str(ready)],
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                     stderr=None if mode == "stderr" else subprocess.DEVNULL)
    deadline = time.monotonic() + 2
    while not ready.exists() and time.monotonic() < deadline:
        time.sleep(0.01)
    assert ready.exists()
if mode in {"slow", "cancel_finish"} and resumed:
    time.sleep(6)
""")

    async def report(self, mode):
        self.write_peer(mode)
        return await asyncio.wait_for(_full(self.peer, 2, self.output), 10)

    async def test_cancelled_scenario_reaps_before_propagating(self):
        task = asyncio.create_task(self.report("block"))
        try:
            await asyncio.wait_for(self.started.wait(), 2)
        finally:
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
        self.assertIsNotNone(self.clients[0].process.returncode)

    async def test_cancel_during_failed_rpc_shutdown(self):
        entered = asyncio.Event()
        finish = ProcessClient.finish

        async def observed_finish(client):
            if client.last_error_code is not None:
                entered.set()
            return await finish(client)

        with patch.object(ProcessClient, "finish", observed_finish):
            task = asyncio.create_task(self.report("cancel_finish"))
            try:
                await asyncio.wait_for(entered.wait(), 3)
            finally:
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(task, 2)
        self.assertIsNotNone(self.clients[-1].process.returncode)

    async def check_descendant(self, mode):
        finish = ProcessClient.finish

        async def after_leader_exit(client):
            client.process.stdin.close()
            async with asyncio.timeout(2):
                while client.process.returncode is None:
                    await asyncio.sleep(0.01)
            return await finish(client)

        try:
            with patch("acp_interop._DRAIN_TIMEOUT", 0.2, create=True), patch.object(ProcessClient, "finish", after_leader_exit):
                report = await self.report(mode)
            self.assertTrue((self.root / "ready").exists())
            if mode == "stderr":
                self.assertFalse((self.root / "done").exists())
                self.assertTrue(report.exit_timed_out)
                self.assertEqual(report.status, "agent_fail")
                self.assertGreater(report.unconfirmed_cleanup, 0)
            else:
                self.assertEqual(report.status, "agent_pass")
                self.assertEqual(report.descendant_cleanup, "not_observed")
        finally:
            async with asyncio.timeout(5):
                while not (self.root / "done").exists():
                    await asyncio.sleep(0.02)

    @unittest.skipUnless(os.name == "posix", "requires POSIX process groups")
    async def test_descendant_with_closed_pipes(self):
        await self.check_descendant("descendant")

    @unittest.skipUnless(os.name == "posix", "requires POSIX process groups")
    async def test_descendant_with_inherited_stderr(self):
        await self.check_descendant("stderr")

    async def check_peer_replay(self, mode):
        marker = self.root / "replayed"

        class Chat:
            port = 1
            saw_disk = True
            saw_unsaved = False

            @property
            def chat(self):
                return int(marker.exists())

            def close(self):
                pass

        with patch("acp_interop.LocalChat", return_value=Chat()):
            report = await self.report(mode)
        self.assertTrue(marker.exists())
        self.assertTrue(report.prompt_reexecuted_after_resume)
        self.assertEqual(report.status, "agent_fail")
        if mode == "early_error":
            self.assertEqual(report.rpc_error, -32000)

    async def test_replay_before_rpc_error(self):
        await self.check_peer_replay("early_error")

    async def test_replay_after_stdin_eof(self):
        await self.check_peer_replay("late_replay")

    async def test_cancel_with_pipe_error_reaps_and_exposes_error(self):
        with patch.object(ProcessClient, "_close_pipes", side_effect=OSError("synthetic")):
            self.write_peer("block")
            task = asyncio.create_task(_full(self.peer, 2, self.output))
            try:
                await asyncio.wait_for(self.started.wait(), 2)
            finally:
                task.cancel()
                async with asyncio.timeout(3):
                    with self.assertRaises(asyncio.CancelledError) as caught:
                        await task
        self.assertIsNotNone(self.clients[0].process.returncode)
        self.assertIsInstance(caught.exception.__cause__, WireError)

    async def test_pipe_error_in_resume_finish_remains_unconfirmed(self):
        close_pipes = ProcessClient._close_pipes

        def fail_resume(client):
            close_pipes(client)
            if len(self.clients) == 2:
                raise OSError("synthetic")

        with patch.object(ProcessClient, "_close_pipes", fail_resume):
            report = await self.report("normal")
        self.assertEqual(report.status, "agent_fail")
        self.assertGreater(report.unconfirmed_cleanup, 0)

    async def test_handled_caller_cancellation_is_not_this_scenarios(self):
        self.write_peer("normal")
        try:
            raise asyncio.CancelledError("caller handled")
        except asyncio.CancelledError:
            # Direct await in the same task deliberately preserves exception context.
            async with asyncio.timeout(10):
                report = await _full(self.peer, 2, self.output)
        self.assertEqual(report.status, "agent_pass")
        self.assertTrue(all(client.process.returncode == 0 for client in self.clients))

    async def test_repeated_cancel_waits_for_owned_cleanup(self):
        entered = asyncio.Event()
        release = asyncio.Event()
        close = ProcessClient.close

        async def gated_close(client):
            entered.set()
            await release.wait()
            await close(client)

        self.write_peer("block")
        with patch.object(ProcessClient, "close", gated_close):
            task = asyncio.create_task(_full(self.peer, 2, self.output))
            try:
                await asyncio.wait_for(self.started.wait(), 3)
                task.cancel()
                await asyncio.wait_for(entered.wait(), 3)
                task.cancel()
                await asyncio.sleep(0)
                self.assertFalse(task.done())
            finally:
                release.set()
                if not task.cancelling():
                    task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(task, 3)
        self.assertIsNotNone(self.clients[0].process.returncode)

    async def test_turn_notifications_count_once(self):
        report = await self.report("normal")
        self.assertFalse(report.prompt_reexecuted_after_resume)
        self.assertEqual(report.notification_count, 2)

    async def test_missing_parent_idle_is_a_wire_error(self):
        turn = _PromptTurn()
        turn.session_id = "root"
        turn.observe(
            {
                "sessionId": "root",
                "update": {"sessionUpdate": "state_update", "state": "running"},
            }
        )
        with self.assertRaisesRegex(WireError, "^prompt did not end$"):
            await turn.wait_for_end(timeout=0)

    async def test_prompt_wait_propagates_cancellation(self):
        turn = _PromptTurn()
        task = asyncio.create_task(turn.wait_for_end())
        await asyncio.sleep(0)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task

    async def test_child_idle_does_not_finish_parent_prompt(self):
        observed = []
        finish = ProcessClient.finish

        async def record_finish(client):
            observed.append(client.notification_count)
            return await finish(client)

        with patch.object(ProcessClient, "finish", record_finish):
            report = await self.report("child_first")
        self.assertEqual(observed, [4, 0])
        self.assertEqual(report.notification_count, 4)

    async def test_later_idle_cannot_replace_parent_cancellation(self):
        report = await self.report("cancelled_turn")
        self.assertEqual(report.status, "agent_fail")
        self.assertEqual(report.request_count, 4)

    async def test_resume_failure_preserves_observations(self):
        report = await self.report("fail")
        self.assertEqual(report.status, "agent_fail")
        self.assertEqual(report.request_count, 6)
        self.assertEqual(report.notification_count, 2)
        self.assertEqual(report.rpc_error, -32000)

    async def test_enforced_exit_zero_is_a_failure(self):
        real_wait = asyncio.wait_for

        async def short_wait(awaitable, timeout):
            return await real_wait(awaitable, 0.2 if timeout == 20 and getattr(awaitable, "__qualname__", "") == "Process.wait" else timeout)

        request = ProcessClient.request

        async def observe_request(client, method, *args, **kwargs):
            reply = await request(client, method, *args, **kwargs)
            if method == "session/resume":
                self.chat.chat += 1
            return reply

        with patch("acp_interop.asyncio.wait_for", side_effect=short_wait), patch.object(ProcessClient, "request", observe_request):
            report = await self.report("slow")
        self.assertTrue(report.prompt_reexecuted_after_resume)
        self.assertEqual(report.exit_code, 0)
        self.assertEqual(report.status, "agent_fail")
        self.assertGreater(report.unconfirmed_cleanup, 0)
        self.assertTrue(report.exit_timed_out)


class ShutdownReportTests(unittest.TestCase):
    def test_shutdown_fields_do_not_confuse_stdio_with_unconfirmed_resources(self):
        from acp_interop import _shutdown_counts

        self.assertEqual(_shutdown_counts("acp_shutdown live_owned_resources=0 stdio_unconfirmed=-,-,-"), (0, 0))
        self.assertEqual(_shutdown_counts("acp_shutdown live_owned_resources=2 unconfirmed=owner-a owner-b stdio_unconfirmed=-,-,-"), (2, 2))
        self.assertEqual(_shutdown_counts("acp_shutdown live_owned_resources=1 stdio_unconfirmed=stdio:stdin,-,-"), (1, 0))
        self.assertIsNone(_shutdown_counts("acp_shutdown live_owned_resources=0 stdio_unconfirmed=stdio:stdin,-,-"))
        self.assertIsNone(_shutdown_counts("acp_shutdown live_owned_resources=broken stdio_unconfirmed=-,-,-"))


if __name__ == "__main__":
    unittest.main()
