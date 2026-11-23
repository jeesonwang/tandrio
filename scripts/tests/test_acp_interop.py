"""Independent child-process wire tests; these do not prove ACP agent interop."""

import asyncio
import json
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from acp_interop import ProcessClient, ScenarioReport, WireError, _full, run_scenario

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
