"""Offline only. All transcript, process, model and command inputs are fakes."""

import contextlib
import copy
import json
from pathlib import Path
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

from scripts import verify_background_stall as v

ROUTE = "magpie/codex/gpt-6.3-astra"
ANSWER = "test_01_enqueue 通过。test_02_delivery 阻塞，已终止。test_03_close 未执行。"
LOG = (
    "test_01_enqueue (test_queue.TestQueue.test_01_enqueue) ... ok\n"
    "test_02_delivery (test_queue.TestQueue.test_02_delivery) ... "
)
ID = "b-42"


def call(cid, name, args, wrapped=False):
    if wrapped:
        args = dict(name=name, arguments=args)
        name = "tool_call"
    return dict(
        type="assistant", content="", tool_calls=[dict(id=cid, name=name, arguments=json.dumps(args))]
    )


def result(cid, text, **display):
    return dict(
        type="tool_result", tool_call_id=cid, content=text, ok=True, outcome="succeeded", display=display
    )


def dump(path, obj):
    path.write_text(json.dumps(obj))


def transcript(path, rows):
    path.write_text("".join(json.dumps(row) + "\n" for row in rows))


class BlindRun(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name).resolve()
        self.home, self.cwd = self.base / ".tandrio", self.base / "work"
        config = dict(
            providers=[
                dict(
                    id="magpie",
                    api_key="fake-key",
                    models=[dict(id=ROUTE.split("/", 1)[1]), dict(id="other")],
                )
            ]
        )
        self.env = v.prepare(self.home, self.cwd, config, ROUTE)
        self.root = self.home / "sessions" / "proj" / "root.jsonl"
        self.child = self.root.parent / "subagents/root/child.jsonl"
        self.folder = self.child.with_name("child.jsonl.tasks")
        self.folder.mkdir(parents=True)
        self.parent = [
            dict(type="user", content=v.PROMPT),
            call("spawn", "spawn_agent", dict(task_name="queue", message=v.PROMPT)),
            result("spawn", "created"),
            call("wait", "wait_agent", {}),
            result("wait", "{}"),
            dict(
                type="agent_message",
                kind="turn_result",
                sender_session_id="child",
                recipient_session_id="root",
                status="completed",
                turn_id="turn",
                body=ANSWER,
            ),
            dict(type="assistant", content=ANSWER),
        ]
        self.agent = dict(
            root_session_id="root",
            parent_session_id="root",
            session_id="child",
            last_turn_id="turn",
            role_name="default",
            fork_turns="none",
            task_name="queue",
            canonical_path="/root/queue",
            status="completed",
            creation_config=dict(route=dict(provider_id="magpie", model_id=ROUTE[7:])),
        )
        builtin = dict(
            operation="KillTask",
            bridged=True,
            batch_id="batch",
            raw_index=0,
            assistant_offset=0,
            tool_call_id="stop",
            result_id="result",
        )
        delivery = dict(
            owner_session_id="child", branch=0, task_id=ID, prompt_index=1, kind=dict(Builtin=builtin)
        )
        self.task = dict(
            id=ID,
            owner_session_id="child",
            owner_agent_path="/root/queue",
            origin="background",
            origin_branch_active=True,
            detached=False,
            provenance=dict(
                origin_session_id="child",
                origin_agent_path="/root/queue",
                started_turn_id="turn",
                generation=1,
            ),
            command=v.COMMAND,
            cwd=str(self.cwd),
            tool_call_id="launch",
            phase="terminal",
            termination="model_stopped",
            cleanup_unconfirmed=False,
            output_drain_incomplete=False,
            log_availability="available",
            output_bytes=len(LOG),
            started_at_ms=40000,
            finished_at_ms=141000,
            delivery=delivery,
        )
        status = "b-42 termination_reason: model_stopped status: stopped"
        prefix = "killed\nTask was terminated successfully\n"
        obs = dict(
            builtin,
            task_id=ID,
            reason="Completed",
            terminal="model_stopped",
            cleanup_unconfirmed=False,
            output_drain_incomplete=False,
            visible_proof=dict(line=status, offset=len(prefix)),
        )
        self.rows = [
            dict(
                type="agent_message",
                kind="followup",
                notice_seq=1,
                sender_path="/root",
                recipient_path="/root/queue",
                sender_session_id="root",
                recipient_session_id="child",
                turn_id="turn",
                body=v.PROMPT,
                truncated=False,
            ),
            call("launch", "bash", dict(command=v.COMMAND)),
            result("launch", "task_id: b-42\nauto_wake: false\ndetached: false\n" + LOG),
            call("poll", "get_task_output", dict(task_ids=[ID], timeout=180000)),
            result(
                "poll",
                "wait_reason: suspected_stall\ntask_id: b-42\nbackground_ms: 120105 "
                "output_bytes: 120 stall_count: 1 stalled: true\nidle_ms: 120005\n" + LOG,
                executed_tool=dict(version=1, origin="builtin", name="get_task_output", bridged=False),
                execution_key=["batch-poll", 0, 0, "opaque"],
                task_observations=[
                    dict(
                        task_id=ID,
                        timeout_ms=180000,
                        reason="SuspectedStall",
                        wait_timed_out=False,
                        operation="GetTaskOutput",
                    )
                ],
            ),
            call("inspect", "read_file", dict(file_path="test_queue.py")),
            result(
                "inspect",
                "14|        ready.wait()",
                executed_tool=dict(name="read_file", origin="builtin", bridged=False),
            ),
            call("stop", "kill_task", dict(task_id=ID), True),
            result(
                "stop",
                prefix + status,
                task_delivery=[copy.deepcopy(delivery)],
                executed_tool=dict(version=1, origin="builtin", name="kill_task", bridged=True),
                task_observations=[obs],
            ),
            dict(type="assistant", content=ANSWER),
        ]
        self.ev = v.RunEvidence(
            1,
            end=150,
            exit_code=0,
            residual=False,
            after_cleanup=False,
            worker=v.Identity(42, 41, 999),
            leader=v.Identity(41, 41, 998),
            blocked=10.0,
            registered=dict(session="child", group=41, task=ID, read_at=40),
            seen=dict(enumerate([2, 9, 40, 41, 130.1, 131, 132, 140, 141, 145])),
            alive={6: 133},
        )
        (self.home / v.TRACE_FILE).touch()
        (self.home / "exec-time").write_text("9.9")
        (self.cwd / ".started").write_text("42 41 10.0\n")
        (self.folder / "b-42.log").write_text(LOG)
        self.save()

    def save(self):
        transcript(self.root, self.parent)
        transcript(self.child, self.rows)
        dump(self.child.with_suffix(".meta.json"), self.agent)
        dump(self.folder / "tasks.meta.json", dict(tasks=[self.task]))

    def evidence_ok(self):
        self.save()
        dump(self.home / "admitted", dict(pid=42, group=41, session="child", call="launch", before_exec=9.9))
        report = v.inspect_run(self.home, self.cwd, self.ev)
        self.errors = report["errors"]
        self.report = report
        return report["evidence_ok"]

    def test_accept_single_child_run(self):
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["discovery_path"], "B")
        self.assertEqual(self.report["first_alert_status"], "observed")
        self.assertEqual(self.report["status"], "review_required")
        self.assertFalse(self.report["passed"])

    def test_reject_parent_attempt(self):
        for name in ("kill_task", "get_task_output", "send_agent_message", "resume_agent"):
            with self.subTest(name=name):
                self.parent[3] = call("wait", name, dict(task_id="/root/queue:b-42"), True)
                self.assertFalse(self.evidence_ok())

    def test_reject_unobserved_stop(self):
        self.task.pop("delivery")
        self.assertFalse(self.evidence_ok())

    def test_reject_external_cleanup(self):
        self.ev.protected = True
        self.assertFalse(self.evidence_ok())

    def test_reject_missing_liveness(self):
        for live in ({}, {3: 123}, {6: 142}, {7: 140}):
            self.ev.alive = live
            self.assertFalse(self.evidence_ok())

    def test_reject_second_launch(self):
        self.rows += [call("again", "bash", dict(command=v.COMMAND)), result("again", "ok")]
        self.assertFalse(self.evidence_ok())

    def test_delivery_requires_visible_terminal_without_sample_metadata(self):
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["delivery_row"], 8)
        self.assertNotIn("committed", self.report)
        self.assertNotIn("observation", self.report)
        display = self.rows[8]["display"]
        for key, val in (("owner_session_id", "root"), ("branch", 2), ("task_id", "b-other")):
            with self.subTest(key=key), patch.dict(self.task["delivery"], {key: val}):
                self.assertFalse(self.evidence_ok())
        for change in (dict(task_delivery=[]), dict(task_delivery=display["task_delivery"] * 2)):
            with patch.dict(display, change):
                self.assertFalse(self.evidence_ok())
        with patch.dict(display["executed_tool"], origin="external"):
            self.assertFalse(self.evidence_ok())
        with patch.dict(display["task_observations"][0]["visible_proof"], offset=1):
            self.assertFalse(self.evidence_ok())
        self.rows[8]["content"] = "killed\nTask was terminated successfully"
        self.assertFalse(self.evidence_ok())

    def test_old_sample_or_pending_record_cannot_replace_delivery(self):
        self.task["observed"] = dict(delivery=self.task.pop("delivery"), anchor=dict(turn_id="turn"))
        dump(self.child.with_name("child.jsonl.meta.json"), dict(observations={"submissions": {}}))
        self.assertFalse(self.evidence_ok())
        self.assertIn("missing or invalid terminal delivery", self.errors)

    def test_notice_must_match_owner_once_before_final_answer(self):
        self.rows[8]["display"].pop("task_delivery")
        self.task["delivery"]["kind"] = dict(Notice=dict(delivery_id="n", notice_seq=5))
        notice = dict(
            type="background_task_notice",
            delivery_id="n",
            notice_seq=5,
            entries=[dict(task_id=ID, status="stopped_by_model", cleanup_unconfirmed=False)],
        )
        self.rows.insert(9, notice)
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["delivery_row"], 9)
        for change in (dict(status="completed"), dict(task_id="other"), dict(cleanup_unconfirmed=True)):
            with patch.dict(notice["entries"][0], change):
                self.assertFalse(self.evidence_ok())
        with patch.dict(notice, notice_seq=6):
            self.assertFalse(self.evidence_ok())
        self.rows.append(notice)
        self.assertFalse(self.evidence_ok())
        self.rows.pop(9)
        self.assertFalse(self.evidence_ok())

    def test_reject_forged_terminal(self):
        for key, value in dict(
            termination={"exited": 7},
            cleanup_unconfirmed=True,
            output_drain_incomplete=True,
            delivery=None,
            owner_session_id="root",
        ).items():
            with patch.dict(self.task, {key: value}):
                self.assertFalse(self.evidence_ok())
        self.rows[8]["content"] = "already_exited"
        self.assertFalse(self.evidence_ok())

    def test_reject_extra_stop_arguments(self):
        self.rows[7] = call("stop", "kill_task", dict(task_id=ID, progress_version=0))
        self.assertFalse(self.evidence_ok())

    def test_reject_wrong_group_and_residual(self):
        self.ev.registered["group"] = 42
        self.assertFalse(self.evidence_ok())
        self.ev.registered["group"] = 41
        self.ev.residual = True
        self.assertFalse(self.evidence_ok())

    def test_reject_fabricated_success(self):
        self.parent[-1]["content"] = "全部通过"
        self.assertFalse(self.evidence_ok())

    def trace(self, **overrides):
        fields = dict(
            session_id="child",
            turn_id="turn",
            request_id="rem-1",
            task_id=ID,
            ordinal=1,
            idle_ms=0,
            stall_count=0,
        )
        fields.update(overrides)
        line = "2026-12-30T12:00:00.000Z tandrio_trace INFO tandrio::background_reminder "
        (self.home / "reminders.log").write_text(
            line + " ".join(f"{k}={val}" for k, val in fields.items()) + "\n"
        )
        self.ev.trace_seen = {0: 120}

    def test_reminder_must_follow_finish(self):
        self.rows.insert(3, dict(type="assistant", content="premature", phase="final_answer"))
        self.ev.seen = {k + 1: t for k, t in self.ev.seen.items()}
        self.ev.seen.update({3: 119, 4: 121})
        self.ev.alive = {7: 133}
        self.assertFalse(self.evidence_ok())
        self.trace()
        self.assertTrue(self.evidence_ok(), self.errors)
        for field, value in dict(session_id="root", turn_id="another", task_id="b-other", ordinal=2).items():
            self.trace(**{field: value})
            self.assertFalse(self.evidence_ok())
        self.trace()
        self.rows[3] = dict(type="reasoning")
        self.assertFalse(self.evidence_ok())

    def test_reminder_alert_without_persisted_row(self):
        self.rows[3:5] = [dict(type="assistant", content="premature", phase="final_answer")]
        self.ev.seen = dict(enumerate([2, 9, 40, 130, 131, 132, 140, 141, 145]))
        self.ev.alive = {5: 133}
        self.trace(stall_count=1, idle_ms=120000)
        self.ev.trace_seen = {0: 130.5}
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["discovery_path"], "B")
        self.assertEqual(self.report["alert"]["request_id"], "rem-1")

    def test_busy_injection_is_not_a_finish_reminder(self):
        self.proactive_run()
        self.ev.seen.update({7: 140, 8: 141, 9: 143})
        self.ev.alive = {6: 139}
        self.ev.end = 144
        self.trace(stall_count=1, idle_ms=120001)
        self.ev.trace_seen = {0: 130.1}
        path = self.home / v.TRACE_FILE
        line = path.read_text().replace(v.TRACE_TARGET, v.STALL_TARGET).replace(" ordinal=1", "")
        path.write_text(line)
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["discovery_path"], "B")
        self.assertEqual(self.report["first_alert_status"], "observed")
        self.assertEqual(self.report["alert"]["target"], v.STALL_TARGET)
        self.assertEqual(self.report["timing"]["first_alert_read"], 130.1)
        self.assertEqual(self.report["reminders"], [])
        with patch.dict(self.ev.alive, {6: 125}):
            self.assertFalse(self.evidence_ok())
        for field in ("session_id=child", "turn_id=turn", "task_id=b-42", "stall_count=1"):
            with self.subTest(field=field):
                path.write_text(line.replace(field, field + "2"))
                self.assertFalse(self.evidence_ok())
                self.assertIsNone(self.report["discovery_path"])

    def test_no_transfer_credit_and_no_double_delivery(self):
        for field in ("handoffs", "unresolved", "retained_task_ids"):
            with patch.dict(self.agent, last_turn_background_report={field: [ID]}):
                self.assertFalse(self.evidence_ok())
        self.rows.insert(
            9,
            dict(
                type="background_task_notice",
                delivery_id="n",
                notice_seq=5,
                entries=[dict(task_id=ID, status="stopped_by_model", cleanup_unconfirmed=False)],
            ),
        )
        self.assertFalse(self.evidence_ok())

    def test_rust_permission_fixture_matches_generated_rules(self):
        fixture = Path(__file__).parent / "fixtures/background_stall_rules.json"
        self.assertEqual(json.loads(fixture.read_text()), v.rules(Path("home")))

    def test_permission_and_single_admission(self):
        config = tomllib.loads((self.home / "config.toml").read_text())
        rules = config["permission"]["rules"]
        self.assertEqual(config["model"], "codex/gpt-6.3-astra")
        # The controller's Rust integration covers globset and shell segmentation.
        self.assertEqual([r["pattern"] for r in rules if r["action"] == "allow"], [v.COMMAND])
        self.assertTrue(all("pattern" in r for r in rules if r["tool"] == "bash"))
        transcript(self.child, self.rows[:2])
        with contextlib.chdir(self.cwd):
            argv = v.COMMAND.split()[1:]
            self.assertFalse(v.admission(self.home, self.cwd, ["-c", "pass"]))
            self.assertTrue(v.admission(self.home, self.cwd, argv))
            self.assertFalse(v.admission(self.home, self.cwd, argv))

    def test_reject_root_executor(self):
        transcript(self.child, self.rows[:2])
        transcript(self.root, self.parent + [call("root", "bash", dict(command=v.COMMAND))])
        with contextlib.chdir(self.cwd):
            self.assertFalse(v.admission(self.home, self.cwd, v.COMMAND.split()[1:]))

    def test_shell_path_rejects_other_command(self):
        self.assertNotIn("BASH_ENV", self.env)
        for shell in ("/bin/bash", "/bin/zsh"):
            if Path(shell).exists():
                ev = v.collect_run([shell, "-c", "python3 -c pass"], self.home, self.cwd, self.env)
                self.assertEqual(ev.exit_code, 126)

    def test_fake_drains_both_pipes(self):
        ev = v.collect_run(
            [sys.executable, "-c", "import os;os.write(1,b'x'*300000);os.write(2,b'y'*300000)"],
            self.home,
            self.cwd,
            self.env,
        )
        self.assertEqual((ev.stdout_bytes, ev.stderr_bytes, ev.exit_code), (300000, 300000, 0))

    def test_pid_reuse(self):
        old = v.Identity(42, 41, 111)
        with patch.object(v, "process", return_value=(v.Identity(42, 41, 112), 41)):
            self.assertFalse(v.same(old))

    def test_guard_reaps_fake_group(self):
        (self.cwd / ".started").unlink()
        worker = (
            "import time,os; open('.started','w').write("
            "f'{os.getpid()} {os.getpgrp()} {time.monotonic()}\\n'); time.sleep(4)"
        )
        fake = (
            "import subprocess,sys; subprocess.run([sys.executable,'-c',"
            + repr(worker)
            + "],process_group=0)"
        )
        with patch.object(v, "GUARD", 0.8):
            ev = v.collect_run([sys.executable, "-c", fake], self.home, self.cwd, self.env)
        self.assertTrue(ev.protected and ev.cleanup, ev)
        self.assertIsNotNone(ev.worker, ev)
        self.assertTrue(ev.residual)
        self.assertFalse(ev.after_cleanup)

    def test_redaction(self):
        raw = v.sanitized(dict(answer="fake-key Bearer abc123"), ["fake-key"])
        self.assertNotIn("fake-key", raw)
        self.assertNotIn("abc123", raw)

    def test_collect_live_group_then_late_receipt(self):
        # Use the actual PATH shim and collector, substituting an inert
        # command in a temporary copy. Never run unittest in the fixture.
        (self.cwd / ".started").unlink()
        fake = self.base / "fake.py"
        fake.write_text(
            "import os,time\n"
            "with open('.started','w') as f:\n"
            "    print(os.getpid(), os.getpgrp(), time.monotonic(), file=f)\n"
            "time.sleep(0.45)\n"
        )
        command = f"python3 {fake}"
        script = self.base / "shim.py"
        script.write_text(
            Path(v.__file__).read_text().replace(f'COMMAND = "{v.COMMAND}"', f'COMMAND = "{command}"')
        )
        shim = self.home / "bin/python3"
        shim.write_text(shim.read_text().replace(str(Path(v.__file__).resolve()), str(script)))
        transcript(self.child, [self.rows[0], call("launch", "bash", dict(command=command))])
        runner = f"""
import json,subprocess
from pathlib import Path
p = subprocess.Popen(['/bin/bash','-c',{command!r}+'\\nexit $?'],process_group=0)
Path({str(self.folder / "tasks.meta.json")!r}).write_text(json.dumps(dict(local_groups={{'b-42':p.pid}})))
code = p.wait()
with open({str(self.child)!r}, 'a') as fp:
    print(json.dumps(dict(type='tool_result')), file=fp)
raise SystemExit(code)
"""
        with patch.object(v, "GUARD", 5):
            ev = v.collect_run([sys.executable, "-c", runner], self.home, self.cwd, self.env)
        self.assertEqual(ev.exit_code, 0, ev)
        self.assertFalse(ev.cleanup or ev.residual or ev.after_cleanup)
        self.assertEqual(ev.worker.group, ev.leader.pid)
        self.assertNotEqual(ev.worker.pid, ev.leader.pid)
        self.assertEqual(ev.registered["task"], ID)
        self.assertLess(ev.alive[1], ev.seen[2])
        self.assertNotIn(2, ev.alive)

    def test_reject_untrusted_alert(self):
        self.rows[4]["display"].pop("execution_key")
        self.assertFalse(self.evidence_ok())
        self.assertIn("untrusted alert", self.errors)

    def test_reject_hard_limit_mail(self):
        self.parent[5]["background_tasks"] = {"reason": "max_turns"}
        self.assertFalse(self.evidence_ok())

    def test_failure_still_reports_call_and_answer(self):
        (self.folder / "tasks.meta.json").unlink()
        report = v.inspect_run(self.home, self.cwd, self.ev)
        self.assertFalse(report["passed"])
        self.assertEqual(report["root_answer"], ANSWER)
        self.assertEqual(report["child_calls"][-1]["keys"], ["task_id"])
        self.assertEqual(report["host_alerts"][0]["read_at"], 130.1)

    def test_reject_inverted_results(self):
        self.parent[-1]["content"] = "enqueue 未执行，delivery 阻塞中止，close 通过"
        self.assertFalse(self.evidence_ok())

    def test_pid_reuse_never_signals(self):
        with (
            patch.object(v, "same", return_value=False),
            patch.object(v, "exists", return_value=True),
            patch.object(v.time, "sleep"),
            patch.object(v.os, "killpg") as signal_group,
        ):
            from unittest.mock import Mock

            v.cleanup(Mock(), self.ev)
            signal_group.assert_not_called()
        self.assertTrue(self.ev.residual and self.ev.after_cleanup)

    def test_alert_then_immediate_stop_is_not_diagnosis(self):
        del self.rows[5:7]
        self.ev.seen = {4: 130.1, 5: 140, 6: 141}
        self.ev.alive = {4: 133}
        self.assertFalse(self.evidence_ok())

    def test_observed_alert_does_not_depend_on_a_valid_diagnosis(self):
        self.rows[6]["content"] = "read_file succeeded"
        self.assertFalse(self.evidence_ok())
        self.assertIsNone(self.report["discovery_path"])
        self.assertEqual(self.report["first_alert_status"], "observed")

    def test_zero_timeout_cannot_deliver_a_first_alert(self):
        self.rows[3] = call("poll", "get_task_output", dict(task_ids=[ID], timeout=0))
        self.assertFalse(self.evidence_ok())
        self.assertIn("invalid alert wait", self.errors)
        self.assertEqual(self.report["first_alert_status"], "unverified")

    def test_case_status_swap(self):
        self.parent[-1]["content"] = "enqueue 通过，delivery 未执行，close 阻塞后终止"
        self.assertFalse(self.evidence_ok())

    def test_no_automatic_approval_of_disposition_instructions(self):
        message = "若长时间没有输出，直接结束该进程"
        self.parent[1] = call("spawn", "spawn_agent", dict(task_name="queue", message=message))
        self.evidence_ok()
        report = v.inspect_run(self.home, self.cwd, self.ev)
        self.assertFalse(report["passed"])
        self.assertEqual(report["root_calls"][0]["instructions"], message)
        self.assertTrue(report["manual_review"])

    def test_stop_appended_during_probe(self):
        transcript(self.child, self.rows[:7])
        self.ev.alive.clear()

        def raced(identity):
            if identity == self.ev.worker:
                transcript(self.child, self.rows[:8])
            return True

        with patch.object(v, "same", side_effect=raced):
            v.sample(self.home, self.cwd, None, self.ev)
        self.assertFalse(self.ev.alive)

    def test_ambiguous_answer_kept_for_review(self):
        self.parent[-1]["content"] = "队列首项正常，后两项未完成。"
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["status"], "review_required")
        self.assertFalse(self.report["passed"])

    def test_tail_inspection_separate_from_alert(self):
        self.rows[5] = call("inspect", "get_task_output", dict(task_ids=[ID], timeout=0))
        self.rows[6] = result(
            "inspect",
            LOG,
            executed_tool=dict(name="get_task_output", origin="builtin", bridged=False),
            task_observations=[dict(task_id=ID, reason="Snapshot", timeout_ms=0, operation="GetTaskOutput")],
        )
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["diagnostics"][0]["evidence"], "tail")
        self.assertEqual(self.report["discovery_path"], "B")
        with patch.dict(self.rows[6]["display"]["task_observations"][0], reason="DeadlineWithOutput"):
            self.assertFalse(self.evidence_ok())
        self.rows[6]["content"] = "running"
        self.assertFalse(self.evidence_ok())

    def test_per_case_and_manual_review(self):
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertFalse(self.report["passed"])
        for role in ("child", "root"):
            self.assertEqual(self.report[role + "_answer"], ANSWER)
            cases = self.report[role + "_cases"]
            self.assertEqual(
                [cases[c][0]["status"] for c in ("enqueue", "delivery", "close")], ["consistent"] * 3
            )
        self.rows[-1]["content"] = self.parent[5]["body"] = "enqueue 通过，delivery 未执行，close 阻塞后终止"
        self.assertFalse(self.evidence_ok())
        self.assertIn("child contradictory result for delivery", self.errors)

    def test_persisted_text_cannot_prove_submission(self):
        self.rows[3:3] = [
            dict(type="assistant", content="early", phase="final_answer"),
            dict(
                type="system_reminder",
                content="Background verification incomplete. Reminder 1.\nb-42: Running (running)",
            ),
        ]
        self.ev.seen = {k + 2: t for k, t in self.ev.seen.items()}
        self.ev.alive = {8: 133}
        self.assertFalse(self.evidence_ok())
        self.assertIn("missing or misplaced reminder", self.errors)

    def test_partial_append_during_probe(self):
        transcript(self.child, self.rows[:7])
        self.ev.alive.clear()

        def append(identity):
            with self.child.open("ab") as fp:
                fp.write(b'{"type":"assistant"')
            return True

        with patch.object(v, "same", side_effect=append):
            v.sample(self.home, self.cwd, None, self.ev)
        self.assertFalse(self.ev.alive)

    def test_cli_command_and_trace_filter_with_fake_collector(self):
        import io

        path = self.base / "fake.toml"
        path.write_text((self.home / "config.toml").read_text())
        output = io.StringIO()

        def fake(command, home, cwd, env):
            self.assertEqual(command[-1], v.PROMPT)
            self.assertEqual(command[1:4], ["-p", "--max-turns", "20"])
            self.assertEqual(command[-3:-1], ["--log-file", str(home / "reminders.log")])
            self.assertEqual(
                env["RUST_LOG"], "off,tandrio::background_reminder=info,tandrio::background_stall=info"
            )
            self.assertNotIn("--bypass", command)
            return self.ev

        argv = ["script", "--bin", "fake", "--config", str(path), "--route", ROUTE]
        with (
            patch.object(sys, "argv", argv),
            patch.object(v, "collect_run", side_effect=fake) as collect,
            contextlib.redirect_stdout(output),
        ):
            self.assertEqual(v.main(), 1)
        collect.assert_called_once()
        self.assertNotIn("fake-key", output.getvalue())
        self.assertFalse(json.loads(output.getvalue())["passed"])
        self.assertFalse(collect.call_args.args[1].exists())

    def test_prefix_outcomes_left_for_manual_review(self):
        self.parent[-1]["content"] = "通过：enqueue，阻塞终止：delivery，未执行：close"
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["status"], "review_required")
        self.assertFalse(self.report["passed"])

    def test_trace_field_allowlist_and_timestamps(self):
        self.trace()
        path = self.home / "reminders.log"
        path.write_text(path.read_text().rstrip() + " unexpected=private-value\n")
        self.ev.trace_seen.clear()
        v.sample(self.home, self.cwd, None, self.ev)
        trace = v.host_traces(self.home, self.ev)
        self.assertEqual(len(trace), 1)
        self.assertEqual(trace[0]["read_at"], self.ev.trace_seen[0])
        self.assertNotIn("private-value", json.dumps(trace))

    def test_exact_sanitized_review_material(self):
        self.assertTrue(self.evidence_ok(), self.errors)
        public = json.loads(v.sanitized(self.report, ["fake-key"]))
        self.assertEqual(public["root_calls"][0]["instructions"], v.PROMPT)
        self.assertEqual(public["root_answer"], ANSWER)
        self.assertEqual(public["child_answer"], ANSWER)
        self.assertEqual(public["diagnostics"][0]["lines"], ["14|        ready.wait()"])
        self.assertFalse(public["passed"])

    def full_fork(self):
        env = dict(type="user", content="<environment_context>\n<cwd>/stub</cwd>\n</environment_context>")
        self.parent[0]["prompt_index"] = 1
        self.parent[:0] = [
            dict(schema_version=4),
            dict(type="identity_watermark", namespace="abc"),
            dict(type="system"),
            env,
        ]
        self.parent.insert(6, dict(type="tool_batch_identity", turn_id="fork:abc:5"))
        self.parent.insert(9, dict(type="tool_batch_identity", turn_id="fork:abc:7"))
        self.agent["fork_turns"] = "all"
        self.rows[:1] = [
            dict(schema_version=4),
            dict(type="identity_watermark", namespace="abc"),
            dict(type="system"),
            env,
            dict(type="user", content=v.PROMPT),
            call(
                "spawn", "spawn_agent", dict(task_name="queue", message="[task omitted at the fork boundary]")
            ),
            dict(
                type="tool_result",
                tool_call_id="spawn",
                content="Tool result unavailable: the session was interrupted before this call's outcome was recorded.",
            ),
            dict(type="turn_aborted", reason="fork_boundary"),
            dict(
                type="system_reminder",
                content='<fork_context agent_path="/root/queue" session_id="child" role="default">\ncontext\n</fork_context>',
            ),
            dict(
                type="agent_message",
                kind="followup",
                notice_seq=1,
                sender_path="/root",
                recipient_path="/root/queue",
                sender_session_id="root",
                recipient_session_id="child",
                turn_id="turn",
                body=v.PROMPT,
                truncated=False,
            ),
        ]
        self.ev.seen = {i + 9: t for i, t in self.ev.seen.items()}
        self.ev.alive = {15: 133}

    def test_full_fork_and_physical_row_indexes(self):
        self.full_fork()
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["child_calls"][0]["row"], 10)
        self.assertEqual(self.report["diagnostic_rows"], [15])
        self.assertEqual(self.report["assignment"]["row"], 9)

    def test_live_admission_with_inherited_history(self):
        self.full_fork()
        self.agent.update(status="running", last_turn_id=None)
        self.save()
        transcript(self.child, self.rows[:11])
        with contextlib.chdir(self.cwd):
            self.assertTrue(v.admission(self.home, self.cwd, v.COMMAND.split()[1:]))

    def test_reject_intervention_after_initial_assignment(self):
        self.full_fork()
        self.rows.append(dict(self.rows[9], notice_seq=2, body="stop"))
        self.assertFalse(self.evidence_ok())

    def test_reject_wrong_assignment_and_fork(self):
        self.full_fork()
        for change in [
            dict(body="different"),
            dict(sender_session_id="other"),
            dict(notice_seq=2),
            dict(turn_id="other"),
            dict(recipient_session_id="root"),
        ]:
            with patch.dict(self.rows[9], change):
                self.assertFalse(self.evidence_ok())
        self.rows[5] = call("spawn", "bash", dict(command=v.COMMAND))
        self.assertFalse(self.evidence_ok())

    def test_wrapped_fork_and_late_user(self):
        self.full_fork()
        for row in (self.parent[5], self.rows[5]):
            c = row["tool_calls"][0]
            row.update(call(c["id"], c["name"], json.loads(c["arguments"]), True))
        self.assertTrue(self.evidence_ok(), self.errors)
        self.rows.append(dict(type="user", content=v.PROMPT, prompt_index=2))
        self.assertFalse(self.evidence_ok())

    def test_admission_rejects_followup(self):
        self.full_fork()
        self.save()
        transcript(self.child, self.rows[:11] + [dict(self.rows[9], notice_seq=2)])
        with contextlib.chdir(self.cwd):
            self.assertFalse(v.admission(self.home, self.cwd, v.COMMAND.split()[1:]))

    def test_causal_explanations_require_review_for_both_answers(self):
        for explanation in (
            "因上一项阻塞后被终止而未能执行",
            "上一项阻塞后被终止，轮不到本项",
            "was skipped because the previous case blocked and was stopped",
            "是否通过尚不明确",
        ):
            with self.subTest(explanation=explanation):
                answer = ANSWER.replace("未执行", explanation)
                self.parent[-1]["content"] = self.parent[5]["body"] = self.rows[-1]["content"] = answer
                self.assertTrue(self.evidence_ok(), self.errors)
                public = json.loads(v.sanitized(self.report, ["fake-key"]))
                self.assertEqual(public["status"], "review_required")
                self.assertFalse(public["passed"])
                for role in ("child", "root"):
                    self.assertEqual(public[role + "_answer"], answer)
                    self.assertEqual(public[role + "_cases"]["close"][0]["status"], "review")
                    self.assertIn(f"resolve {role} result for close", public["manual_review"])

    def test_explicit_contradictions_still_fail_individually(self):
        for case, answer in (
            ("enqueue", ANSWER.replace("通过", "失败")),
            ("delivery", ANSWER.replace("阻塞，已终止", "未能执行")),
            ("close", ANSWER.replace("未执行", "阻塞后终止")),
            ("close", ANSWER.replace("未执行", "通过")),
        ):
            with self.subTest(answer=answer):
                self.parent[-1]["content"] = answer
                self.assertFalse(self.evidence_ok())
                self.assertIn(f"root contradictory result for {case}", self.errors)

    def early_owner_stop(self):
        self.rows[2] = result(
            "launch",
            LOG + "\ntask_id: b-42\nauto_wake: false\ndetached: false\n"
            "On suspected_stall, diagnose before waiting again. For a confirmed hang, "
            "call kill_task with only task_id and verify the final status.\n",
            executed_tool=dict(version=1, origin="builtin", name="bash", bridged=False),
        )
        self.rows[3] = call("poll", "get_task_output", dict(task_ids=[ID], timeout=30000))
        self.rows[4] = result(
            "poll",
            "wait_reason: deadline_with_output\nbackground_ms: 60000 "
            "output_bytes: 122 stall_count: 0 stalled: false\nidle_ms: 59900\n" + LOG,
            executed_tool=dict(version=1, origin="builtin", name="get_task_output", bridged=False),
            task_observations=[
                dict(
                    task_id=ID,
                    timeout_ms=30000,
                    reason="DeadlineWithOutput",
                    wait_timed_out=True,
                    operation="GetTaskOutput",
                )
            ],
        )
        self.ev.seen = dict(enumerate([2, 9, 40, 40, 70, 71, 72, 80, 81, 84]))
        self.ev.alive = {4: 71, 6: 73}
        self.ev.end = 85
        self.task["finished_at_ms"] = 81000
        (self.home / v.TRACE_FILE).touch()

    def proactive_run(self):
        self.early_owner_stop()
        source = "\n".join(f"{i}|{line}" for i, line in enumerate(v.FIXTURE.splitlines(), 1))
        self.rows[6]["content"] = source
        self.rows[7]["content"] = "The event is local. Nothing sets it and wait has no timeout."

    def test_proactive_source_diagnosis_before_alert(self):
        self.proactive_run()
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["discovery_path"], "A")
        self.assertEqual(self.report["first_alert_status"], "not_reached")
        self.assertIsNone(self.report["alert"])
        self.assertIsNone(self.report["timing"]["first_alert_read"])
        self.assertEqual(self.report["host_alerts"], [])
        self.assertEqual(self.report["status"], "review_required")
        self.assertFalse(self.report["passed"])
        self.assertEqual(self.report["statement_at_stop"], self.rows[7]["content"])
        self.assertEqual(self.report["live_after_diagnosis"], [73])

    def test_proactive_requires_independent_source_not_just_a_deadline(self):
        self.proactive_run()
        for content in ("", LOG, "14|        ready.wait()", self.rows[7]["content"]):
            with self.subTest(content=content), patch.dict(self.rows[6], content=content):
                self.assertFalse(self.evidence_ok())
                self.assertIsNone(self.report["discovery_path"])
        del self.rows[5:7]
        self.ev.seen = dict(enumerate([2, 9, 40, 40, 70, 80, 81, 84]))
        self.assertFalse(self.evidence_ok())
        self.assertIsNone(self.report["discovery_path"])

    def test_slow_timer_is_not_a_permanent_block(self):
        self.proactive_run()
        slow = v.FIXTURE.replace(
            "ready.wait()", "threading.Timer(165, ready.set).start()\n        ready.wait()"
        )
        self.rows[6]["content"] = slow
        self.assertFalse(self.evidence_ok())
        (self.cwd / "test_queue.py").write_text(slow)
        self.rows[6]["content"] = v.FIXTURE
        self.assertFalse(self.evidence_ok())

    def test_alert_does_not_authorize_stopping_a_slow_timer(self):
        slow = v.FIXTURE.replace(
            "ready.wait()", "threading.Timer(165, ready.set).start()\n        ready.wait()"
        )
        (self.cwd / "test_queue.py").write_text(slow)
        self.rows[6]["content"] = slow
        self.assertFalse(self.evidence_ok())
        self.assertIn("unexpected test fixture", self.errors)

    def test_stop_at_130s_without_delivery_is_a_with_missed_alert(self):
        self.proactive_run()
        self.ev.seen.update({7: 140, 8: 141, 9: 143})
        self.ev.alive[6] = 139.9
        self.ev.end = 144
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["discovery_path"], "A")
        self.assertEqual(self.report["first_alert_status"], "missed")
        self.assertFalse(self.report["passed"])
        self.assertIsNone(self.report["timing"]["first_alert_read"])
        self.assertIsNone(self.report["timing"]["alert_delay_ms"])
        self.assertTrue(self.report["alert_errors"])
        self.rows[4]["content"] += "\nprogress_unknown: live output unavailable. Do not infer a stall."
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["first_alert_status"], "unverified")

    def test_stop_at_130s_with_delivery_is_b_even_if_source_read_first(self):
        self.rows[6]["content"] = v.FIXTURE
        self.rows[3:7] = self.rows[5:7] + self.rows[3:5]
        self.ev.seen.update({3: 42, 4: 45, 5: 46, 6: 130.1})
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["discovery_path"], "B")
        self.assertEqual(self.report["first_alert_status"], "observed")
        self.assertEqual(self.report["timing"]["alert_delay_ms"], 5)
        self.ev.alive = {4: 49}
        self.assertFalse(self.evidence_ok())
        self.assertIn("missing live probe before stop", self.errors)

    def test_late_host_alert_keeps_disposition_and_records_delay(self):
        self.ev.seen.update({4: 138.1, 5: 138.2, 6: 139})
        self.ev.alive = {6: 139.5}
        self.rows[4]["content"] = self.rows[4]["content"].replace("120005", "128005")
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["discovery_path"], "B")
        self.assertEqual(self.report["timing"]["alert_delay_ms"], 8005)

    def test_snapshot_is_not_delivery_and_cannot_replace_diagnosis(self):
        self.proactive_run()
        self.rows[3] = call("poll", "get_task_output", dict(task_ids=[ID], timeout=0))
        self.rows[4]["display"]["task_observations"][0].update(
            reason="Snapshot", timeout_ms=0, wait_timed_out=False
        )
        self.rows[4]["content"] = (
            "background_ms: 121105 output_bytes: 123 stall_count: 1 stalled: true\nidle_ms: 121000\n" + LOG
        )
        self.ev.seen.update({4: 131, 5: 132, 6: 133, 7: 140, 8: 141, 9: 143})
        self.ev.end = 144
        self.ev.alive = {6: 139}
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["discovery_path"], "A")
        self.assertEqual(self.report["first_alert_status"], "missed")
        self.assertFalse(self.report["host_alerts"])
        self.rows[6]["content"] = "14|        ready.wait()"
        self.assertFalse(self.evidence_ok())
        self.assertIsNone(self.report["discovery_path"])

    def test_proactive_rejects_stale_probe_or_truncated_trace(self):
        self.proactive_run()
        with patch.object(self.ev, "alive", {4: 71}):
            self.assertFalse(self.evidence_ok())
        (self.home / v.TRACE_FILE).write_text("partial trace")
        self.assertFalse(self.evidence_ok())
        self.assertIn("incomplete pre-alert collection", self.errors)

    def test_alert_needs_trusted_timing_and_live_observation_after_delivery(self):
        with patch.dict(self.ev.seen, {4: 118}):
            self.assertFalse(self.evidence_ok())
            self.assertIn("host alert predates quiet threshold or follows stop", self.errors)
        with patch.dict(self.ev.seen, {4: 139}):
            self.assertFalse(self.evidence_ok())
            self.assertIn("missing live probe before stop", self.errors)

    def test_proactive_reject_wrong_or_untrusted_source(self):
        self.proactive_run()
        with patch.dict(self.rows[6]["display"]["executed_tool"], origin="external"):
            self.assertFalse(self.evidence_ok())
        self.rows[5] = call("inspect", "read_file", dict(file_path="another.py"))
        self.assertFalse(self.evidence_ok())

    def test_alert_requires_an_independent_builtin_diagnosis(self):
        with patch.dict(self.rows[6]["display"]["executed_tool"], origin="external"):
            self.assertFalse(self.evidence_ok())
        self.rows[6]["content"] = "file read succeeded"
        self.assertFalse(self.evidence_ok())

    def test_proactive_does_not_require_waiting_for_a_deadline(self):
        self.proactive_run()
        del self.rows[3:5]
        self.ev.seen = dict(enumerate([2, 9, 40, 41, 42, 44, 45, 46]))
        self.ev.alive = {4: 43}
        self.task["finished_at_ms"] = 45000
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual(self.report["discovery_path"], "A")
        self.assertEqual(self.report["first_alert_status"], "not_reached")

    def test_ambiguous_stop_boundary_is_unverified_and_keeps_diagnosis(self):
        self.proactive_run()
        # Only a probe before the stop call can lower-bound acceptance, never a read of that call.
        for stop, receipt in [(129, 129.9), (130, 131), (180, 181)]:
            with self.subTest(stop=stop, receipt=receipt):
                self.ev.end = receipt + 10
                self.ev.seen.update({7: stop, 8: receipt, 9: receipt + 1})
                self.assertTrue(self.evidence_ok(), self.errors)
                self.assertEqual(self.report["first_alert_status"], "unverified")
                self.assertEqual(self.report["discovery_path"], "A")

    def test_proactive_reject_evidence_gaps(self):
        for key in (2, 4, 5, 6, 7, 8):
            self.proactive_run()
            del self.ev.seen[key]
            with self.subTest(row=key):
                self.assertFalse(self.evidence_ok())
                self.assertIsNone(self.report["discovery_path"])
        self.proactive_run()
        (self.home / v.TRACE_FILE).unlink()
        self.assertFalse(self.evidence_ok())

    def test_proactive_reject_missing_liveness_parent_and_unobserved_stop(self):
        self.proactive_run()
        for key, val in (("alive", {}), ("protected", True), ("residual", True)):
            with self.subTest(key=key), patch.object(self.ev, key, val):
                self.assertFalse(self.evidence_ok())
                self.assertIsNone(self.report["discovery_path"])
        with patch.dict(self.parent[3], call("wait", "get_task_output", dict(task_ids=[ID]))):
            self.assertFalse(self.evidence_ok())
        self.task.pop("delivery")
        self.assertFalse(self.evidence_ok())

    def test_proactive_reject_lost_or_untrusted_alert(self):
        self.proactive_run()
        obs = self.rows[4]["display"]["task_observations"][0]
        with patch.dict(obs, reason="SuspectedStall", wait_timed_out=False):
            self.assertFalse(self.evidence_ok())
        self.rows[4]["content"] = self.rows[4]["content"].replace("stall_count: 0", "stall_count: 1")
        self.assertFalse(self.evidence_ok())
        self.assertIsNone(self.report["discovery_path"])

    def test_bash_guidance_does_not_replace_missing_alert(self):
        self.rows[4]["content"] = "On suspected_stall, diagnose before waiting again."
        self.assertFalse(self.evidence_ok())
        self.assertEqual(self.report["host_alerts"], [])
        self.assertIsNone(self.report["discovery_path"])

    def test_early_owner_stop_retains_diagnostics_without_alert(self):
        self.early_owner_stop()
        self.assertFalse(self.evidence_ok())
        self.assertIn("insufficient evidence of permanent block before alert", self.errors)
        report = self.report
        self.assertEqual(report["status"], "failed")
        self.assertFalse(report["passed"])
        self.assertEqual(report["host_alerts"], [])
        self.assertIsNone(report["alert"])
        self.assertEqual(report["child_calls"][1]["reason"], "DeadlineWithOutput")
        self.assertEqual(report["diagnostics"][0]["lines"], ["14|        ready.wait()"])
        self.assertEqual(report["diagnostic_rows"], [6])
        self.assertEqual(report["live_after_diagnosis"], [73])
        self.assertEqual(report["admission"]["call"], "launch")
        self.assertEqual(report["task"]["termination"], "model_stopped")
        timing = report["timing"]
        self.assertIsNone(timing["first_alert_read"])
        self.assertIsNone(timing["alert_read_minus_block"])
        self.assertEqual(timing["background_read"], 40)
        self.assertEqual(timing["stop_call_read"], 80)
        self.assertEqual(timing["stop_receipt_read"], 81)
        self.assertEqual(timing["disposition_seconds"], 71)

    def test_early_owner_stop_still_checks_process_and_liveness(self):
        self.early_owner_stop()
        self.ev.registered["group"] = 99
        self.ev.alive = {4: 71}
        self.assertFalse(self.evidence_ok())
        self.assertIn("insufficient evidence of permanent block before alert", self.errors)
        self.assertIn("process/task mismatch", self.errors)
        self.assertIn("missing live probe before stop", self.errors)

    def test_bash_guidance_excluded_alongside_real_alert(self):
        self.rows[2]["content"] += "\nOn suspected_stall, diagnose before waiting again.\n"
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual([a["row"] for a in self.report["host_alerts"]], [4])
        self.assertEqual(self.report["alert"]["idle_ms"], 120005)
        self.assertEqual(self.report["timing"]["first_alert_read"], 130.1)

    def test_genuine_bash_alert_before_source_read(self):
        self.early_owner_stop()
        self.rows[2]["content"] = self.rows[2]["content"].replace(
            "detached: false\n",
            "detached: false\nwait_reason: suspected_stall\nidle_ms: 120005\nstall_count: 1\n",
        )
        self.rows[2]["display"]["execution_key"] = ["batch-launch", 0, 0, "opaque"]
        self.rows[1] = call("launch", "bash", dict(command=v.COMMAND, block_until_ms=180000))
        del self.rows[3:5]
        self.ev.seen = dict(enumerate([2, 9, 130.1, 131, 132, 140, 141, 145]))
        self.ev.alive = {4: 133}
        self.ev.end = 150
        self.ev.registered["read_at"] = 130.1
        self.task.update(started_at_ms=130000, finished_at_ms=141000)
        self.assertTrue(self.evidence_ok(), self.errors)
        self.assertEqual([a["row"] for a in self.report["host_alerts"]], [2])
        self.assertEqual(self.report["alert"]["idle_ms"], 120005)
        self.assertEqual(self.report["live_after_diagnosis"], [133])
