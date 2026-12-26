"""Regression tests for the PTY probes. Never purge caches or start real processes."""

from pathlib import Path
import sys
import unittest
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
if sys.platform != "win32":
    import bench_startup_memory as bench


@unittest.skipIf(sys.platform == "win32", "requires POSIX PTYs")
class BenchmarkTests(unittest.TestCase):
    def test_cold_start_requires_explicit_purge(self):
        with (
            patch.object(bench.subprocess, "run") as run,
            patch.object(bench, "copy_nocache"),
            patch.object(
                bench,
                "run_single_startup_probe",
                return_value={
                    "t_alt_screen_ms": 1,
                    "t_first_frame_ms": 2,
                    "t_first_input_ms": 3,
                    "input_after_frame_ms": 1,
                },
            ),
        ):
            bench.bench_startup_cold(Path("test"), runs=1)
            run.assert_not_called()
            bench.bench_startup_cold(Path("test"), runs=1, purge=True)
            run.assert_called_once_with(["sudo", "-n", "purge"], check=True, timeout=5)

    def test_first_input_ignores_preexisting_z(self):
        proc = MagicMock()
        proc.poll.return_value = None
        with (
            patch.object(bench.pty, "openpty", return_value=(51, 52)),
            patch.object(bench.fcntl, "ioctl"),
            patch.object(bench.os, "close"),
            patch.object(bench.subprocess, "Popen", return_value=proc),
            patch.object(bench, "graceful_close_pty"),
            patch.object(bench.termios, "tcgetattr", return_value=[0] * 4),
            patch.object(bench.select, "select", return_value=([51], [], [])),
            patch.object(bench.os, "write"),
            patch.object(
                bench.os,
                "read",
                side_effect=[
                    b"\x1b[?1049h bench-model help Z",
                    b"Z",
                ],
            ) as read,
        ):
            timing = bench.run_single_startup_probe(*([Path(".")] * 4))
            self.assertEqual(read.call_count, 2)
            self.assertGreaterEqual(timing["t_first_input_ms"], timing["t_send_ms"])

    def conversation(self, *, done=True, rendered=True, exited=False):
        srv = MagicMock(port=12345)
        srv.turn_done.wait.return_value = done
        srv.requests = ["text", "code"] if done else []
        proc = MagicMock(pid=99)
        proc.poll.return_value = 1 if exited else None

        def drain(_fd, marker=None, timeout=None):
            if marker == b"bench-model" or rendered:
                return marker or b""
            return b""

        with (
            patch.object(bench, "MockOpenAIServer") as server,
            patch.object(bench, "spawn_pty_session", return_value=(proc, 51)),
            patch.object(bench, "graceful_close_pty"),
            patch.object(bench, "drain_pty", side_effect=drain),
            patch.object(bench, "measure_pids_memory", return_value={}),
            patch.object(bench, "capture_vmmap_summary"),
            patch.object(bench.time, "sleep"),
            patch.object(bench.os, "write"),
        ):
            server.return_value.__enter__.return_value = srv
            return bench.bench_conversation_memory(Path("test"), Path.cwd())

    def test_conversation_samples_rendered_turns(self):
        result = self.conversation()
        self.assertEqual(result["requests_completed"], 2)
        for key in ("idle", "after_turn1_text", "after_turn2_code"):
            self.assertIn(key, result)

    def test_conversation_rejects_missing_request(self):
        with self.assertRaisesRegex(RuntimeError, "request"):
            self.conversation(done=False)

    def test_conversation_rejects_missing_render(self):
        with self.assertRaisesRegex(RuntimeError, "render"):
            self.conversation(rendered=False)

    def test_conversation_rejects_dead_process(self):
        with self.assertRaisesRegex(RuntimeError, "exited"):
            self.conversation(exited=True)
