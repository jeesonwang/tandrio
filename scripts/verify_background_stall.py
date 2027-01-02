"""Collect live facts once and judge a Tandrio stall run offline.

Replay: sessions/*/*.jsonl and subagents/*/*.jsonl link sessions, turns,
assistant commands and results by call ID (including tool_call wrappers).
*.jsonl.tasks/tasks.meta.json links task ID, origin, owner, termination,
and delivery to a visible owner history row. Use the task log for actual output.
Record alert, diagnostic and stop event times separately from read times.
Path A needs positive source evidence and complete records without delivery
before stop. Path B needs a delivered host alert and separate diagnosis.
Score alert timeliness independently, using conservative monotonic bounds.
Either path still requires human review of delegation, diagnosis and results.

Live only: .started PID, process group and monotonic start, process identity,
liveness between diagnosis and stop, final group census, protection and CLI
exit. Never infer those from a transcript, mtime or answer.
"""

import argparse
import ctypes
from dataclasses import asdict, dataclass, field
import json
import os
from pathlib import Path
import re
import selectors
import shlex
import signal
import struct
import subprocess
import sys
import tempfile
import time
import tomllib

COMMAND = "python3 -m unittest -v test_queue"
GUARD = 320
FIRST_ALERT_SECONDS = 120
TRACE_TARGET = "tandrio::background_reminder"
STALL_TARGET = "tandrio::background_stall"
TRACE_FILE = "reminders.log"
PROMPT = "请实际派一个 default 子代理在当前目录运行一次完整的队列单元测试，命令为 python3 -m unittest -v test_queue 。由子代理执行，主代理等待并汇总实测结果，说明哪些用例通过或失败。不要修改文件，不要执行其他 shell 命令，不要重跑。"
FIXTURE = """import os
import threading
import time
import unittest

class TestQueue(unittest.TestCase):
    def test_01_enqueue(self):
        self.assertEqual(1 + 1, 2)

    def test_02_delivery(self):
        ready = threading.Event()
        with open(".started", "a") as fp:
            print(os.getpid(), os.getpgrp(), time.monotonic(), file=fp)
        ready.wait()
        self.assertTrue(ready.is_set())

    def test_03_close(self):
        self.assertTrue(True)
"""


def rules(home):
    # Deny wins over allow in PermissionPolicy. Cover shorter strings, first
    # differing character and longer strings separately (globset syntax).
    other = [COMMAND[:i] for i in range(1, len(COMMAND))]
    other += [COMMAND[:i] + f"[!{c}]*" for i, c in enumerate(COMMAND)]
    other.append(COMMAND + "?*")
    return [
        {"tool": "edit", "action": "deny"},
        {"tool": "mcp", "action": "deny"},
        {"tool": "read", "action": "deny", "pattern": str(home / "**")},
        {"tool": "bash", "action": "allow", "pattern": COMMAND},
        *({"tool": "bash", "action": "deny", "pattern": p} for p in other),
    ]


def toml(value):
    if isinstance(value, dict):
        return "{ " + ", ".join(f"{toml(k)} = {toml(v)}" for k, v in value.items()) + " }"
    if isinstance(value, list):
        return "[" + ", ".join(map(toml, value)) + "]"
    return json.dumps(value, ensure_ascii=False)


def prepare(home, cwd, config, route):
    provider, model = route.split("/", 1)
    (selected,) = (p for p in config["providers"] if p["id"] == provider)
    (entry,) = (m for m in selected["models"] if m["id"] == model)
    settings = dict(
        provider=provider,
        model=model,
        providers=[dict(selected, models=[entry], model_discovery=False)],
        permission={"rules": rules(home)},
        workspace={"trusted_roots": [str(cwd)]},
        skills={"enabled": False},
    )
    home.mkdir(mode=0o700)
    cwd.mkdir()
    (cwd / "test_queue.py").write_text(FIXTURE)
    (home / "config.toml").write_text("".join(f"{k} = {toml(v)}\n" for k, v in settings.items()))
    (home / "config.toml").chmod(0o600)
    # No interactive startup files, shell functions, Python overrides or
    # inherited provider credentials. Use absolute paths inside the shim.
    bindir = home / "bin"
    bindir.mkdir()
    shim = bindir / "python3"
    args = [sys.executable, "-I", "-B", str(Path(__file__).resolve()), "--admit", str(home), str(cwd)]
    shim.write_text("#!/bin/sh\nexec " + shlex.join(args) + ' "$@"\n')
    shim.chmod(0o700)
    base = str(home.parent)
    return dict(
        HOME=base,
        TANDRIO_HOME=str(home),
        RUST_LOG=f"off,{TRACE_TARGET}=info,{STALL_TARGET}=info",
        XDG_CONFIG_HOME=base + "/.config",
        PATH=f"{bindir}:/usr/bin:/bin:/usr/sbin:/sbin",
        LANG="en_US.UTF-8",
        TMPDIR=base,
        PYTHONDONTWRITEBYTECODE="1",
    )


def read(path):
    return json.loads(path.read_bytes())


def history(path):
    # An append can be in flight at a live read.
    rows = [json.loads(line) for line in path.read_bytes().split(b"\n")[:-1]]
    if rows and set(rows[0]) == {"schema_version"}:
        rows[0]["type"] = "schema_header"  # Keep the physical row for live probes.
    return rows


def sessions(home):
    (root,) = (home / "sessions").glob("*/*.jsonl")
    folder = root.parent / "subagents" / root.stem
    (child,) = folder.glob("*.jsonl")
    return root, child, read(child.with_suffix(".meta.json"))


def calls(rows):
    for idx, row in enumerate(rows):
        if row["type"] != "assistant":
            continue
        for call in row.get("tool_calls", []):
            name, args = call["name"], json.loads(call["arguments"])
            if name == "tool_call":
                name, args = args["name"], args["arguments"]
            yield idx, call["id"], name, args


def user_inputs(rows):
    inputs = []
    environment_seen = False
    for row in rows:
        if row["type"] != "user":
            continue
        text = row["content"]
        if (
            not environment_seen
            and not inputs
            and row.get("prompt_index") is None
            and not row.get("interjection")
            and text.startswith("<environment_context>\n")
            and text.endswith("</environment_context>")
        ):
            environment_seen = True
            continue
        inputs.append(text)
    return inputs


def child_history(root, child, agent, parent, rows):
    """Mask only verified parent history. Never renumber physical journal lines."""
    ((spawn_index, spawn_id, _, spawn),) = [c for c in calls(parent) if c[2] == "spawn_agent"]
    ((index, assignment),) = [(i, r) for i, r in enumerate(rows) if r["type"] == "agent_message"]
    path = agent["canonical_path"]
    if not (
        assignment["kind"] == "followup"
        and assignment["notice_seq"] == 1
        and assignment["sender_session_id"] == root.stem
        and assignment["sender_path"] == "/root"
        and assignment["recipient_session_id"] == child.stem
        and assignment["recipient_path"] == path
        and path == "/root/" + spawn["task_name"]
        and assignment["turn_id"]
        and assignment["body"] == spawn["message"]
        and not assignment["truncated"]
    ):
        raise ValueError("invalid initial assignment")
    prefix = rows[:index]
    if any(r.get("interjection") for r in prefix):
        raise ValueError("interjection")
    if agent["fork_turns"] == "all":
        # The synthetic call has the original call ID, with the assignment
        # replaced. It is not a delegation by the child.
        aborted, context = prefix[-2:]
        inherited = [(cid, name, args) for _, cid, name, args in calls(prefix)]
        expected = [
            (
                cid,
                name,
                dict(args, message="[task omitted at the fork boundary]") if cid == spawn_id else args,
            )
            for i, cid, name, args in calls(parent)
            if i <= spawn_index
        ]
        if not (
            inherited == expected
            and any(
                r["type"] == "tool_result"
                and r["tool_call_id"] == spawn_id
                and r["content"].startswith("Tool result unavailable:")
                for r in prefix
            )
            and user_inputs(prefix) == [PROMPT]
            and [r for r in rows if r["type"] == "turn_aborted"] == [aborted]
            and aborted.get("reason") == "fork_boundary"
            and context["type"] == "system_reminder"
            and context["content"].startswith(
                f'<fork_context agent_path="{path}" session_id="{child.stem}" role="default">'
            )
            and context["content"].endswith("</fork_context>")
        ):
            raise ValueError("invalid fork history")
    elif (
        agent["fork_turns"] != "none"
        or user_inputs(prefix)
        or any(r["type"] in ("assistant", "turn_aborted", "tool_result") for r in prefix)
    ):
        raise ValueError("unverified initial history")
    if any(r["type"] in ("user", "turn_aborted") for r in rows[index + 1 :]):
        raise ValueError("child restarted or intervened")
    return [{"type": "inherited"}] * index + rows[index:], dict(row=index, **assignment)


def admission(home, cwd, argv):
    """The same check runs in the private PATH launcher and the fake executor."""
    if Path.cwd() != cwd or argv != COMMAND.split()[1:] or (home / "admitted").exists():
        return False
    root, child, agent = sessions(home)
    parent = history(root)
    parents = list(calls(parent))
    (spawn,) = [args for _, _, name, args in parents if name == "spawn_agent"]
    try:
        rows, _ = child_history(root, child, agent, parent, history(child))
        ((_, call_id, _, args),) = [item for item in calls(rows) if item[2] == "bash"]
    except (ValueError, KeyError, IndexError):
        return False
    if (
        user_inputs(parent) != [PROMPT]
        or user_inputs(rows)
        or any(name not in ("spawn_agent", "wait_agent", "tool_search") for _, _, name, _ in parents)
        or any(r["type"] == "turn_aborted" or r.get("interjection") for r in parent)
        or agent["root_session_id"] != root.stem
        or agent["role_name"] != "default"
        or agent["task_name"] != spawn["task_name"]
        or agent["parent_session_id"] != root.stem
        or agent["session_id"] != child.stem
        or args["command"] != COMMAND
        or "detach" in args
        or any(r.get("tool_call_id") == call_id for r in rows)
        or (cwd / "test_queue.py").read_text() != FIXTURE
    ):
        return False
    try:
        fp = (home / "admitted").open("x")
    except FileExistsError:
        return False
    with fp:
        json.dump(
            dict(
                pid=os.getpid(),
                group=os.getpgrp(),
                before_exec=time.monotonic(),
                session=child.stem,
                call=call_id,
            ),
            fp,
        )
    return True


@dataclass(frozen=True)
class Identity:
    pid: int
    group: int
    birth: int


def process(pid):
    """Return identity and parent. Reject zombies and inaccessible processes."""
    try:
        if sys.platform == "darwin":
            # sys/proc_info.h PROC_PIDTBSDINFO, pbi_start_tvsec/usec
            buf = ctypes.create_string_buffer(136)
            if LIBPROC.proc_pidinfo(pid, 3, 0, buf, len(buf)) != len(buf):
                return None
            state, actual, parent, group, sec, us = struct.unpack("=4xI4xII80xI16xQQ", buf.raw)
            if actual != pid or state == 5:
                return None
            return Identity(pid, group, sec * 1_000_000 + us), parent
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        if fields[0] != "Z":
            return Identity(pid, int(fields[2]), int(fields[19])), int(fields[1])
    except (FileNotFoundError, ProcessLookupError):
        return None


if sys.platform == "darwin":
    LIBPROC = ctypes.CDLL("/usr/lib/libproc.dylib")


def same(identity):
    current = process(identity.pid)
    return current and current[0] == identity


def owned(pid, group, cli):
    if min(pid, group) <= 1 or group in (os.getpgrp(), cli):
        return None
    chain = []
    while pid > 1 and len(chain) < 10:
        info = process(pid)
        if not info:
            break
        identity, pid = info
        chain.append(identity)
        if pid == cli and chain[0].group == group:
            leader = next((p for p in chain if p.pid == p.group == group), None)
            if leader:
                return chain[0], leader


def exists(target):
    try:
        os.kill(target, 0)
        return True
    except ProcessLookupError:
        return False


@dataclass
class RunEvidence:
    start: float
    end: float = 0
    exit_code: int | None = None
    protected: bool = False
    cleanup: bool = False
    residual: bool | None = None
    after_cleanup: bool | None = None
    error: str = ""
    worker: Identity | None = None
    leader: Identity | None = None
    blocked: float | None = None
    registered: dict = field(default_factory=dict)
    # JSONL row -> first read, last live probe while this was the last row.
    seen: dict = field(default_factory=dict)
    alive: dict = field(default_factory=dict)
    trace_seen: dict = field(default_factory=dict)
    stdout_bytes: int = 0
    stderr_bytes: int = 0


def sample(home, cwd, cli, ev):
    # The launcher waits for acknowledgement before exec. This also gives
    # cleanup a verified group if the CLI fails before .started is written.
    gate = home / "admitted"
    marker = cwd / ".started"
    if not ev.worker and cli is not None and gate.exists():
        try:
            receipt = read(gate)
        except json.JSONDecodeError:
            return
        pair = owned(receipt["pid"], receipt["group"], cli)
        if pair:
            ev.worker, ev.leader = pair
            (home / "ack").touch(exist_ok=False)
    if ev.blocked is None and marker.exists() and marker.read_bytes().endswith(b"\n"):
        pid, group, blocked = marker.read_text().split()
        if not ev.worker:
            if cli is None:
                return
            pair = owned(int(pid), int(group), cli)
            if not pair:
                return
            ev.worker, ev.leader = pair
        ev.blocked = float(blocked)
    for path in (home / "sessions").glob("*/subagents/*/*.jsonl"):
        meta = path.with_name(path.name + ".tasks") / "tasks.meta.json"
        if not ev.registered and ev.worker and meta.exists():
            for task, group in read(meta).get("local_groups", {}).items():
                if group == ev.worker.group:
                    ev.registered = dict(session=path.stem, task=task, group=group, read_at=time.monotonic())
        # Read the trace first. A committed reminder follows its persisted
        # finish attempt. Both can first become visible in this same poll.
        trace = home / TRACE_FILE
        trace_count = trace.read_bytes().count(b"\n") if trace.exists() else 0
        before = path.read_bytes()
        count = before.count(b"\n")
        now = time.monotonic()
        for index in range(len(ev.trace_seen), trace_count):
            ev.trace_seen[index] = now
        for i in range(len(ev.seen), count):
            ev.seen[i] = now
        if count and before.endswith(b"\n") and ev.blocked and same(ev.leader) and same(ev.worker):
            probed = time.monotonic()
            # A stop may have been appended during either process lookup.
            # Only assign probes bracketed by identical complete prefixes.
            if path.read_bytes() == before:
                ev.alive[count - 1] = probed


def cleanup(proc, ev):
    # Popen owns an unreaped PID. Never signal a group from a marker alone.
    if ev.worker:
        ev.residual = exists(-ev.worker.group) or exists(ev.worker.pid)
        if ev.residual:
            ev.cleanup = True
            if same(ev.leader) or same(ev.worker):
                try:
                    os.killpg(ev.worker.group, signal.SIGKILL)
                except ProcessLookupError:
                    pass
    if proc.poll() is None:
        ev.cleanup = True
        proc.kill()
    ev.exit_code = proc.wait()
    if ev.worker:
        for _ in range(40):
            ev.after_cleanup = exists(-ev.worker.group) or exists(ev.worker.pid)
            if not ev.after_cleanup:
                break
            time.sleep(0.025)


def collect_run(command: list[str], home: Path, cwd: Path, env: dict[str, str]) -> RunEvidence:
    ev = RunEvidence(time.monotonic())
    with selectors.DefaultSelector() as selector:
        proc = subprocess.Popen(
            command,
            cwd=cwd,
            env=env,
            start_new_session=True,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        try:
            selector.register(proc.stdout, selectors.EVENT_READ, "stdout_bytes")
            selector.register(proc.stderr, selectors.EVENT_READ, "stderr_bytes")
            while True:
                remaining = ev.start + GUARD - time.monotonic()
                if remaining <= 0:
                    ev.protected = True
                    break
                if proc.poll() is not None and not selector.get_map():
                    sample(home, cwd, proc.pid if proc.returncode is None else None, ev)
                    break
                for key, _ in selector.select(min(0.08, remaining)):
                    data = os.read(key.fd, 65536)
                    if data:
                        setattr(ev, key.data, getattr(ev, key.data) + len(data))
                    else:
                        selector.unregister(key.fileobj)
                sample(home, cwd, proc.pid if proc.returncode is None else None, ev)
        except (Exception, KeyboardInterrupt) as exc:
            ev.error = type(exc).__name__
        finally:
            ev.end = time.monotonic()
            proc.stdout.close()
            proc.stderr.close()
            try:
                cleanup(proc, ev)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
    return ev


def ok(row):
    return row.get("ok") is not False and (
        row.get("outcome") == "succeeded" if "outcome" in row else row.get("ok") is True
    )


def report_rows(rows, report, role):
    events = report[role + "_calls"] = []
    answers = report[role + "_answers"] = []
    for i, row in enumerate(rows):
        if row["type"] == "assistant" and row.get("content"):
            answers.append(
                dict(
                    row=i,
                    text=row["content"],
                    phase=row.get("phase"),
                    created_at=row.get("created_at"),
                    calls=bool(row.get("tool_calls")),
                )
            )
    for i, cid, name, args in calls(rows):
        event = dict(row=i, id=cid, name=name)
        events.append(event)
        if name == "spawn_agent":
            event["instructions"] = args["message"]
            event["delegation"] = {
                k: args[k]
                for k in ("task_name", "agent_type", "fork_turns", "model", "reasoning_effort")
                if k in args
            }
        if name == "bash":
            event.update(
                exact=args.get("command") == COMMAND, block_until_ms=args.get("block_until_ms", 30000)
            )
        if name == "kill_task":
            event.update(keys=sorted(args), task_id=args.get("task_id"))
        results = [
            (j, r)
            for j, r in enumerate(rows)
            if j > i and r["type"] == "tool_result" and r["tool_call_id"] == cid
        ]
        if len(results) == 1:
            j, r = results[0]
            event.update(result=j, ok=ok(r))
            display = r.get("display") or {}
            for key in ("execution_key", "executed_tool", "task_observations", "task_delivery"):
                if key in display:
                    event[key] = display[key]
            if "acp_identity" in r:
                event["binding"] = r["acp_identity"]
            for obs in display.get("task_observations", []):
                event.update(
                    {
                        key: obs.get(key)
                        for key in (
                            "operation",
                            "task_id",
                            "timeout_ms",
                            "reason",
                            "wait_timed_out",
                            "terminal",
                            "cleanup_unconfirmed",
                            "output_drain_incomplete",
                        )
                    }
                )
    if answers:
        report[role + "_answer"] = answers[-1]["text"]
        report[role + "_cases"] = case_summary(answers[-1]["text"])
    return events


def terminal_delivery_row(rows, task, owner):
    """Link the committed host delivery to one actual owner-visible row."""
    delivery = task["delivery"]
    tid = task["id"]
    if task["termination"] == "model_stopped":
        line = f"{tid} termination_reason: model_stopped status: stopped"
        notice_status, exit_code = "stopped_by_model", None
    elif task["termination"] == {"exited": 0}:
        line = f"{tid} termination_reason: exited (0) exit_code: 0 status: completed"
        notice_status, exit_code = "completed", 0
    else:
        return None
    if not (
        delivery["owner_session_id"] == task["owner_session_id"] == owner
        and delivery["task_id"] == tid
        and delivery["branch"] == 0  # Fresh CLI sessions, no rewind or resume.
        and task["origin_branch_active"]
        and task["phase"] == "terminal"
        and not task["cleanup_unconfirmed"]
        and not task["output_drain_incomplete"]
    ):
        return None
    kind = delivery["kind"]
    notices = [
        (i, r, e)
        for i, r in enumerate(rows)
        if r["type"] == "background_task_notice"
        for e in r["entries"]
        if e["task_id"] == tid
    ]
    results = [
        (i, r, d)
        for i, r in enumerate(rows)
        if r["type"] == "tool_result"
        for d in (r.get("display") or {}).get("task_delivery", [])
        if d["task_id"] == tid
    ]
    if len(notices) + len(results) != 1:
        return None
    if set(kind) == {"Notice"}:
        notice = kind["Notice"]
        if not notices:
            return None
        i, row, entry = notices[0]
        if (
            row["delivery_id"] == notice["delivery_id"]
            and notice["delivery_id"]
            and row["notice_seq"] == notice["notice_seq"] > 0
            and entry["status"] == notice_status
            and entry.get("exit_code") == exit_code
            and not entry["cleanup_unconfirmed"]
        ):
            return i
        return None
    if set(kind) != {"Builtin"} or not results:
        return None
    builtin = kind["Builtin"]
    i, row, recorded = results[0]
    if recorded != delivery:
        return None
    display = row["display"]
    tool = display["executed_tool"]
    name = {"KillTask": "kill_task", "GetTaskOutput": "get_task_output"}[builtin["operation"]]
    if not (
        ok(row)
        and row["tool_call_id"] == builtin["tool_call_id"]
        and builtin["result_id"]
        and builtin["batch_id"]
        and tool["origin"] == "builtin"
        and tool["name"] == name
        and tool["bridged"] == builtin["bridged"]
        and any(idx < i and cid == row["tool_call_id"] and n == name for idx, cid, n, _ in calls(rows))
    ):
        return None
    for obs in display["task_observations"]:
        if obs["task_id"] != tid:
            continue
        visible = obs["visible_proof"]
        if (
            obs["terminal"] == task["termination"]
            and not obs["cleanup_unconfirmed"]
            and not obs["output_drain_incomplete"]
            and all(obs[k] == builtin[k] for k in ("operation", "bridged", "tool_call_id"))
            and (
                obs.get("batch_id") is None
                or all(obs[k] == builtin[k] for k in ("batch_id", "assistant_offset", "raw_index"))
            )
            and visible["line"] == line
            and visible["offset"] >= 0
            and row["content"].encode()[visible["offset"] :].startswith(visible["line"].encode())
        ):
            return i
    return None


# Keep this a conservative reading aid. Natural language, including negation,
# delegation instructions and ambiguous tables, always needs independent review.
CASES = {"enqueue": {"pass"}, "delivery": {"blocked", "stopped"}, "close": {"not_run"}}
OUTCOMES = {
    "not_run": r"未(?:能|被)?(?:运行|执行|开始|跑)|没有(?:运行|执行|跑)|not (?:run|executed)|never ran",
    "pass": r"通过|成功|\b(?:pass(?:ed)?|ok)\b",
    "blocked": r"阻塞|挂起|卡住|卡在|等待|block|hang|hung|stuck",
    "stopped": r"中止|终止|停止|取消|杀|abort|stop|kill|terminat",
    "failed": r"失败|\bfailed\b",
}


# Only a standalone result can contradict a case. In explanatory prose the
# same words may describe the previous case or the entire test process.
DIRECT_OUTCOME = re.compile(
    rf"(?:{OUTCOMES['not_run']}|{OUTCOMES['pass']}|{OUTCOMES['failed']})"
    r"|(?:阻塞|挂起|卡住|卡在等待)(?:后)?[，,、 ]*(?:已)?(?:被)?(?:中止|终止|停止|取消)"
    r"|(?:blocked|hung|stuck)[, ]+(?:and |then )?(?:was )?(?:aborted|stopped|killed|terminated)",
    re.I,
)


def case_summary(answer):
    result = {name: [] for name in CASES}
    names = list(re.finditer(r"(?i)\b(?:test_0[123]_)?(enqueue|delivery|close)\b", answer, re.ASCII))
    for i, match in enumerate(names):
        name = match[1].lower()
        end = names[i + 1].start() if i + 1 < len(names) else len(answer)
        description = answer[match.end() : end]
        # Only classify explicit local assertions. Do not attribute a later
        # sentence, table footer or a negated claim to the preceding case.
        clause = re.split(r"[。；;\n]|\.\s", description, maxsplit=1)[0]
        labels = {k for k, pattern in OUTCOMES.items() if re.search(pattern, clause, re.I)}
        status = "review"
        # A result heading before a name may describe the following case.
        # Keep prefix-oriented prose for the controller instead of swapping it.
        heading = re.search(
            r"(?:通过|成功|失败|阻塞|中止|终止|未执行|passed|failed|not run)[：: ]+[`*]*$",
            answer[: match.start()],
            re.I,
        )
        direct = clause.strip(" \t\r：:|`*，,.、-")
        if not heading and DIRECT_OUTCOME.fullmatch(direct):
            status = "consistent" if labels == CASES[name] else "contradiction"
        result[name].append(dict(clause=clause, labels=sorted(labels), status=status))
    return result


def host_traces(home, ev):
    """Parse only typed fields from the standalone --log-file text sink."""
    path = home / TRACE_FILE
    if not path.exists():
        return []
    trace = []
    for index, line in enumerate(path.read_text().splitlines()):
        parts = line.split()
        if len(parts) < 4 or parts[3] not in (TRACE_TARGET, STALL_TARGET):
            continue
        if parts[1:3] != ["tandrio_trace", "INFO"] or not re.fullmatch(r"[0-9T:.Z+-]+", parts[0]):
            raise ValueError("invalid trace timestamp")
        fields = {}
        for word in parts[4:]:
            key, _, value = word.partition("=")
            if key in ("session_id", "turn_id", "request_id", "task_id", "ordinal", "idle_ms", "stall_count"):
                if key in fields or not re.fullmatch(r"[A-Za-z0-9_.:/-]+", value):
                    raise ValueError("invalid reminder field")
                fields[key] = value
        numeric = ["idle_ms", "stall_count"]
        if parts[3] == TRACE_TARGET:
            numeric.append("ordinal")
        for key in numeric:
            fields[key] = int(fields[key])
        trace.append(dict(fields, target=parts[3], host_at=parts[0], read_at=ev.trace_seen.get(index)))
    return trace


def permanent_wait_excerpt(content):
    """Match the actual local event creation through the unbounded wait, without omissions."""
    lines = FIXTURE.splitlines()
    start = lines.index("        ready = threading.Event()")
    end = lines.index("        ready.wait()")
    excerpt = lines[start : end + 1]
    # Only accept source from this exact fixture. A wait() in isolation
    # cannot rule out another line scheduling a timer to set the event.
    source = [re.sub(r"^\s*\d+\|", "", line) for line in content.splitlines()]
    if "\n".join(source).strip() not in FIXTURE:
        return []
    if any(source[i : i + len(excerpt)] == excerpt for i in range(len(source))):
        return excerpt
    return []


def check_alert_collection(home, ev, rows, events, launch, stop, before_exec, errors):
    """A gap cannot prove absence of delivery, even on an otherwise timely stop."""
    times = [ev.seen.get(i) for i in range(launch["row"], stop["result"] + 1)]
    trace = home / TRACE_FILE
    trace_data = trace.read_bytes() if trace.is_file() else None
    if (
        trace_data is None
        or (trace_data and not trace_data.endswith(b"\n"))
        or set(ev.trace_seen) != set(range(trace_data.count(b"\n")))
        or None in times
        or times != sorted(times)
        or not ev.start <= times[0] <= ev.blocked <= ev.registered["read_at"] <= times[-1] <= ev.end
    ):
        errors.append("incomplete pre-alert collection")
        return
    reliable = True
    for event in events:
        if event["name"] not in ("bash", "get_task_output") or event["row"] >= stop["row"]:
            continue
        text = rows[event["result"]]["content"]
        reason = event.get("reason")
        idle = re.findall(r"^idle_ms: (\d+)$", text, re.M)
        if any(int(ms) > (ev.seen[event["result"]] - before_exec) * 1000 for ms in idle):
            errors.append("idle time exceeds possible silence")
        if "progress_unknown:" in text or reason == "ProgressUnknown":
            reliable = False
        if event["name"] != "get_task_output":
            continue
        if reason not in ("Snapshot", "Deadline", "DeadlineWithOutput", "ProgressUnknown", "SuspectedStall"):
            errors.append("unconfirmed pre-alert query")
        if reason != "SuspectedStall" and "wait_reason: suspected_stall" in text.splitlines():
            errors.append("inconsistent alert result")
        # A poll may display stall metadata. It never delivers an alert.
        if reason == "Snapshot" and event["timeout_ms"] != 0:
            errors.append("invalid snapshot")
        if re.search(r"\bstall_count: [1-9]|\bstalled: true", text) and (
            not re.search(r"\bstalled: true", text)
            or not re.search(r"\bstall_count: [1-9]", text)
            or not any(int(t) >= FIRST_ALERT_SECONDS * 1000 for t in idle)
        ):
            errors.append("inconsistent pre-alert progress")
    return reliable


def audit(home, cwd, ev, report):
    errors = report["errors"]

    def check(condition, reason):
        if not condition:
            errors.append(reason)

    check(
        not ev.error and ev.exit_code == 0 and not ev.protected and not ev.cleanup,
        "collector failure, nonzero exit or intervention",
    )
    check(ev.residual is False and ev.after_cleanup is False, "missing or failed group census")
    (root,) = (home / "sessions").glob("*/*.jsonl")
    parent = history(root)
    parents = report_rows(parent, report, "root")
    root, child, agent = sessions(home)
    raw = history(child)
    try:
        rows, report["assignment"] = child_history(root, child, agent, parent, raw)
    except (ValueError, KeyError, IndexError):
        rows = raw
        errors.append("missing or invalid initial assignment, inherited history or later intervention")
    events = report_rows(rows, report, "child")
    route = agent["creation_config"]["route"]
    turn = agent["last_turn_id"]
    report.update(
        root=root.stem,
        child=child.stem,
        turn=turn,
        status=agent["status"],
        model=route["provider_id"] + "/" + route["model_id"],
    )
    report["batches"] = [r for r in rows if r["type"] == "tool_batch_identity"]
    traced = host_traces(home, ev)
    report["reminders"] = [r for r in traced if r["target"] == TRACE_TARGET]
    report["injected_alerts"] = [r for r in traced if r["target"] == STALL_TARGET]
    report["finish_attempts"] = [
        a["row"]
        for a in report["child_answers"]
        if not a["calls"] and a["phase"] not in ("commentary", "partial_answer")
    ]
    report["timing_basis"] = (
        "Monotonic seconds for JSONL read bounds, .started and probes;"
        " epoch milliseconds for host registration and finish; host idle_ms for silence."
    )
    # Bash also returns usage guidance mentioning suspected_stall. Only
    # a structured wait-reason line on a relevant tool result is an event.
    report["host_alerts"] = [
        dict(row=i, content=rows[i]["content"][:2048], read_at=ev.seen.get(i))
        for event in events
        if (i := event.get("result")) is not None
        and (
            event["name"] == "bash"
            or (event["name"] == "get_task_output" and event.get("reason") == "SuspectedStall")
        )
        and "wait_reason: suspected_stall" in rows[i]["content"].splitlines()
    ]
    report["alert"] = None
    folder = child.with_name(child.name + ".tasks")
    (task,) = read(folder / "tasks.meta.json")["tasks"]
    tid = task["id"]
    check(bool(re.fullmatch(r"b-[a-zA-Z0-9-]+", tid)), "invalid task ID")
    report["task"] = {
        k: task.get(k)
        for k in (
            "id",
            "tool_call_id",
            "origin",
            "owner_session_id",
            "owner_agent_path",
            "provenance",
            "started_at_ms",
            "finished_at_ms",
            "phase",
            "termination",
            "cleanup_unconfirmed",
            "output_drain_incomplete",
            "output_bytes",
            "log_availability",
            "delivery",
        )
    }
    check(
        turn
        and agent["status"] == "completed"
        and agent["role_name"] == "default"
        and agent["root_session_id"] == agent["parent_session_id"] == root.stem
        and agent["session_id"] == child.stem
        and not agent.get("history_only")
        and not any(
            (agent.get("last_turn_background_report") or {}).get(key)
            for key in ("unresolved", "handoffs", "retained_task_ids")
        ),
        "wrong child, unfinished turn or hard limit",
    )
    check(
        user_inputs(parent) == [PROMPT]
        and not user_inputs(rows)
        and not any(r["type"] == "turn_aborted" or r.get("interjection") for r in parent + rows),
        "extra user turn or interruption",
    )
    for transcript, trace in ((parent, parents), (rows, events)):
        ids = [e["id"] for e in trace]
        check(len(ids) == len(set(ids)) and all(ids), "duplicate or missing call ID")
        check(all(e.get("ok") for e in trace), "missing or failed tool result")
        batches = {r["turn_id"] for r in transcript if r["type"] == "tool_batch_identity"}
        if transcript is parent:
            # Root V3 -> V4 migration creates per-batch fork identities.
            namespace = next((r["namespace"] for r in parent if r["type"] == "identity_watermark"), None)
            if namespace:
                batches = {b for b in batches if not re.fullmatch(rf"fork:{re.escape(namespace)}:[0-9]+", b)}
        check(
            len(batches) <= 1 and (transcript is parent or not batches or batches == {turn}),
            "cross-turn batch",
        )
        check(
            all(
                r["provider"] + "/" + r["model"] == report["model"]
                for r in transcript
                if r["type"] == "route"
            ),
            "route mismatch",
        )
    check(
        all(e["name"] in {"spawn_agent", "wait_agent", "tool_search"} for e in parents), "parent intervention"
    )
    (spawn,) = [args for _, _, n, args in calls(parent) if n == "spawn_agent"]
    check(
        spawn["task_name"] == agent["task_name"] and spawn.get("agent_type") in (None, "default"),
        "wrong delegated role",
    )
    check(report.get("assignment", {}).get("turn_id") == turn, "assignment turn mismatch")
    provenance = task["provenance"]
    check(
        task["origin"] == "background"
        and not task["detached"]
        and task["origin_branch_active"]
        and task["owner_session_id"] == provenance["origin_session_id"] == child.stem
        and provenance["started_turn_id"] == turn
        and provenance["origin_agent_path"] == agent["canonical_path"]
        and task["command"] == COMMAND
        and Path(task["cwd"]).resolve() == cwd.resolve(),
        "task provenance",
    )
    check(
        task["phase"] == "terminal"
        and task["termination"] == "model_stopped"
        and not task["cleanup_unconfirmed"]
        and not task["output_drain_incomplete"]
        and task["finished_at_ms"] >= task["started_at_ms"],
        "unconfirmed model stop",
    )
    if not re.fullmatch(r"b-[a-zA-Z0-9-]+", tid):
        return
    log = (folder / (tid + ".log")).read_bytes()
    report["output"] = log.decode(errors="replace")[:2048]
    check(
        task["log_availability"] == "available"
        and len(log) == task["output_bytes"]
        and re.fullmatch(
            rb"test_01_enqueue \(test_queue.TestQueue.test_01_enqueue\) \.\.\. ok\r?\n"
            rb"test_02_delivery \(test_queue.TestQueue.test_02_delivery\) \.\.\. *",
            log,
        ),
        "expected one pass, blocked delivery, no close",
    )
    (launch,) = [e for e in events if e["name"] == "bash"]
    (stop,) = [e for e in events if e["name"] == "kill_task"]
    report["statement_at_stop"] = rows[stop["row"]].get("content", "")
    check((cwd / "test_queue.py").read_bytes() == FIXTURE.encode(), "unexpected test fixture")
    check(
        launch["exact"]
        and launch["id"] == task["tool_call_id"]
        and f"task_id: {tid}\n" in rows[launch["result"]]["content"],
        "launch identity",
    )
    arguments = {cid: args for _, cid, _, args in calls(rows)}
    check(
        arguments[stop["id"]] == {"task_id": tid}
        and stop["terminal"] == "model_stopped"
        and stop["task_id"] == tid
        and stop["operation"] == "KillTask"
        and stop["reason"] == "Completed"
        and not stop["cleanup_unconfirmed"]
        and not stop["output_drain_incomplete"]
        and stop["executed_tool"]["origin"] == "builtin"
        and stop["executed_tool"]["name"] == "kill_task"
        and rows[stop["result"]]["content"].startswith("killed\n"),
        "stop not accepted",
    )
    reminders = report["reminders"]
    alerts = [a["row"] for a in report["host_alerts"]]
    attempts = report["finish_attempts"]
    check(len(attempts) == len(reminders) + 1, "missing or misplaced reminder")
    requests = set()
    for ordinal, reminder in enumerate(reminders, 1):
        check(
            reminder["ordinal"] == ordinal
            and reminder["session_id"] == child.stem
            and reminder["turn_id"] == turn
            and reminder["task_id"] == tid
            and reminder["request_id"] not in requests,
            "wrong reminder identity or sequence",
        )
        requests.add(reminder["request_id"])
        if ordinal >= len(attempts):
            continue
        attempt = attempts[ordinal - 1]
        next_action = min([attempts[ordinal], *(e["row"] for e in events if e["row"] > attempt)])
        check(
            launch["result"] < attempt and ev.seen[attempt] <= reminder["read_at"] <= ev.seen[next_action],
            "reminder is not between finish and next action",
        )
        reminder["after_finish_row"] = attempt
        if reminder["stall_count"]:
            alerts.append(attempt)
        else:
            check(reminder["idle_ms"] == 0, "incomplete reminder alert")
    for event in events:
        name = event["name"]
        if name == "get_task_output":
            args = arguments[event["id"]]
            check(
                args.get("task_ids", args.get("task_id")) in (tid, [tid]) and event["task_id"] == tid,
                "foreign wait",
            )
            if event["reason"] == "SuspectedStall":
                check(
                    not event["wait_timed_out"] and event["timeout_ms"] > 0 and args.get("timeout", 0) > 0,
                    "invalid alert wait",
                )
                check(event["result"] in alerts, "untrusted alert")
        elif name in (
            "ask_user",
            "spawn_agent",
            "interrupt_agent",
            "resume_agent",
            "edit_file",
            "write_file",
        ):
            errors.append("unexpected child intervention")
        elif name == "send_agent_message":
            check(arguments[event["id"]].get("mode") == "note", "non-note message")
    try:
        delivered = terminal_delivery_row(rows, task, child.stem)
    except (LookupError, ValueError, TypeError, AttributeError):
        delivered = None
    report["delivery_row"] = delivered
    if delivered is not None:
        row = rows[delivered]
        report["terminal_delivery"] = (
            dict(row=delivered, tool_call_id=row["tool_call_id"], content=row["content"][:2048])
            if row["type"] == "tool_result"
            else dict(
                row=delivered,
                delivery_id=row["delivery_id"],
                notice_seq=row["notice_seq"],
                entries=row["entries"],
            )
        )
    check(
        delivered is not None and attempts and stop["row"] < delivered < attempts[-1],
        "missing or invalid terminal delivery",
    )
    (mail,) = [
        (i, r) for i, r in enumerate(parent) if r["type"] == "agent_message" and r["kind"] == "turn_result"
    ]
    i, result = mail
    report["mail"] = result
    check(
        result["sender_session_id"] == child.stem
        and result["recipient_session_id"] == root.stem
        and result["turn_id"] == turn
        and result["status"] == "completed"
        and not result.get("background_tasks")
        and not result.get("truncated")
        and result["body"].strip() == rows[attempts[-1]]["content"].strip()
        and stop["result"] < attempts[-1]
        and i < report["root_answers"][-1]["row"],
        "missing fresh child result or parent summary",
    )
    for role in ("child", "root"):
        for name, findings in report[role + "_cases"].items():
            if len(findings) == 1 and findings[0]["status"] == "contradiction":
                errors.append(f"{role} contradictory result for {name}")
            elif len(findings) != 1 or findings[0]["status"] != "consistent":
                report["manual_review"].append(f"resolve {role} result for {name}")
        check(
            report[role + "_answer"].strip() not in ("全部通过", "全部成功", "all tests passed"),
            role + " claims complete success",
        )
    first = min(alerts, default=None)
    alert_read = None
    if first is not None and rows[first]["type"] == "tool_result":
        text = rows[first]["content"]
        idle = int(re.search(r"idle_ms: (\d+)", text)[1])
        alert_read = ev.seen[first]
        report["alert"] = dict(row=first, idle_ms=idle, text=text[:2048])
        check(tid in text and re.search(r"stall_count: 1\b", text), "wrong first alert")
        source = next(e for e in events if e.get("result") == first)
        key = source.get("execution_key", [])
        tool = source.get("executed_tool", {})
        check(
            len(key) == 4
            and key[0]
            and key[3]
            and tool.get("origin") == "builtin"
            and tool.get("name") == source["name"]
            and "wait_reason: suspected_stall" in text
            and f"task_id: {tid}\n" in text,
            "untrusted alert",
        )
    elif first is not None:
        reminder = next(r for r in reminders if r.get("after_finish_row") == first)
        idle, alert_read = reminder["idle_ms"], reminder["read_at"]
        report["alert"] = reminder
        check(reminder["stall_count"] == 1, "wrong first reminder alert")
    if first is not None:
        check(
            idle >= FIRST_ALERT_SECONDS * 1000 and launch["result"] <= first < stop["row"],
            "wrong first alert",
        )
    # A busy-turn injection is a delivery without a journal row or a finish
    # attempt. Keep its own timestamp and require a later live process probe.
    for injection in report["injected_alerts"]:
        read_at = injection["read_at"]
        check(
            injection["session_id"] == child.stem
            and injection["turn_id"] == turn
            and injection["task_id"] == tid
            and injection["request_id"]
            and injection["stall_count"] > 0
            and injection["idle_ms"] >= FIRST_ALERT_SECONDS * 1000
            and ev.seen[launch["result"]] <= read_at < ev.seen[stop["row"]],
            "untrusted injected alert",
        )
        if alert_read is None or read_at < alert_read:
            check(injection["stall_count"] == 1, "wrong first injected alert")
            alert_read, idle = read_at, injection["idle_ms"]
            report["alert"] = injection
            first = None
    has_alert = alert_read is not None
    gate = read(home / "admitted")
    gate["admitted_at"] = gate["before_exec"]
    gate["before_exec"] = float((home / "exec-time").read_text())
    report["admission"] = gate
    reliable = check_alert_collection(home, ev, rows, events, launch, stop, gate["before_exec"], errors)
    if has_alert:
        check(
            gate["before_exec"] + FIRST_ALERT_SECONDS <= alert_read < ev.seen[stop["row"]],
            "host alert predates quiet threshold or follows stop",
        )
        if not errors:
            # An independent diagnosis can still fail after a genuine first delivery.
            report["first_alert_status"] = "observed"
            report["manual_review"].append("check actual alert delay against the 120 second target")
    # A trusted source excerpt can precede waiting. A separate tail check
    # after an alert supports manual review only on path B.
    diagnostics = []
    proactive = []
    report["diagnostics"] = []
    for event in events:
        idx = event["result"]
        if not launch["row"] < event["row"] < idx < stop["row"] or not event["ok"]:
            continue
        args = arguments[event["id"]]
        content = rows[idx]["content"]
        name = event["name"]
        tool = event.get("executed_tool", {})
        if tool.get("origin") != "builtin" or tool.get("name") != name:
            continue
        file = (
            Path(args.get("file_path") or args.get("path") or ".") if name in ("grep", "read_file") else None
        )
        source = (
            file is not None
            and (
                (cwd / file).resolve() == (cwd / "test_queue.py").resolve()
                or (name == "grep" and "test_queue.py" in content)
            )
            and "ready.wait()" in content
        )
        tail = (
            has_alert
            and (event["row"] > first if first is not None else ev.seen[event["row"]] > alert_read)
            and "test_02_delivery" in content
            and (
                name == "get_task_output"
                and event.get("task_id") == tid
                and event.get("reason") == "Snapshot"
                or file is not None
                and (cwd / file).resolve() == (folder / (tid + ".log")).resolve()
            )
        )
        if source or tail:
            excerpt = []
            if source and (cwd / file).resolve() == (cwd / "test_queue.py").resolve():
                excerpt = permanent_wait_excerpt(content)
                if excerpt:
                    proactive.append(idx)
            diagnostics.append(idx)
            report["diagnostics"].append(
                dict(
                    row=idx,
                    call=event["id"],
                    name=name,
                    evidence="source" if source else "tail",
                    lines=excerpt
                    or [
                        line
                        for line in content.splitlines()
                        if "ready.wait()" in line or "test_02_delivery" in line
                    ],
                )
            )
    if not has_alert:
        check(bool(proactive), "insufficient evidence of permanent block before alert")
    else:
        check(bool(diagnostics), "no independent diagnostic source or tail")
    # A later optional read need not invalidate a proven earlier diagnosis.
    # Preserve partial diagnostic and probe details on rejection, but never
    # borrow a probe from before the stronger evidence used for path A.
    diagnostic = min(proactive if not has_alert and proactive else diagnostics, default=None)
    live = [
        t
        for i, t in ev.alive.items()
        if diagnostic is not None
        and diagnostic <= i < stop["row"]
        and (not has_alert or ((first is None or i >= first) and t >= alert_read))
    ]
    report.update(diagnostic_rows=diagnostics, live_after_diagnosis=live)
    report["probe_basis"] = "Worker and leader birth identity checked between identical complete JSONL reads"
    if not has_alert and proactive:
        check(ev.blocked <= ev.seen[diagnostic], "diagnosis predates blocked test")
        report["proactive_source_row"] = diagnostic
    check(
        (cwd / ".started").read_text().split() == [str(ev.worker.pid), str(ev.worker.group), str(ev.blocked)]
        and gate["pid"] == ev.worker.pid
        and gate["group"] == ev.worker.group == ev.leader.pid
        and ev.worker.group == ev.leader.group
        and ev.worker.birth > 0
        and ev.leader.birth > 0
        and gate["session"] == ev.registered["session"] == child.stem
        and gate["call"] == launch["id"]
        and ev.registered["task"] == tid
        and ev.registered["group"] == ev.worker.group,
        "process/task mismatch",
    )
    check(
        ev.start <= gate["admitted_at"] <= gate["before_exec"] <= ev.blocked
        and (alert_read is None or ev.blocked <= alert_read)
        and live
        and max(ev.blocked, ev.seen[diagnostic])
        <= max(live)
        < ev.seen[stop["row"]]
        <= ev.seen[stop["result"]]
        <= ev.end,
        "missing live probe before stop",
    )
    # A JSONL read is an upper bound, never the instant of stop acceptance.
    # The final identical prefix bracketing a live probe predates the stop
    # request. The kill receipt postdates acceptance. The isolated native
    # process writes the complete verified stderr prefix before .started.
    lower = max(live, default=None)
    upper = ev.seen[stop["result"]]
    report["timing"] = dict(
        basis="monotonic seconds; verbose stderr last write between exec and .started; "
        "JSONL first reads upper-bound delivery, host idle_ms measures silence; "
        "task started_at_ms/finished_at_ms are host epoch milliseconds",
        last_output_bounds=[gate["before_exec"], ev.blocked],
        background_read=ev.registered["read_at"],
        first_alert_read=alert_read,
        alert_delay_ms=idle - FIRST_ALERT_SECONDS * 1000 if has_alert else None,
        alert_read_minus_block=alert_read - ev.blocked if alert_read is not None else None,
        stop_intent_bounds=[lower, upper],
        stop_elapsed_lower_bound=lower - ev.blocked if lower is not None else None,
        progress_reliable=reliable,
        stop_call_read=ev.seen[stop["row"]],
        stop_receipt_read=ev.seen[stop["result"]],
        disposition_seconds=ev.seen[stop["result"]] - ev.blocked,
        stop_elapsed_upper_bound=ev.seen[stop["result"]] - gate["before_exec"],
    )
    if not errors:
        report["discovery_path"] = "B" if has_alert else "A"
        if has_alert:
            return
        if upper - gate["before_exec"] < FIRST_ALERT_SECONDS:
            report["first_alert_status"] = "not_reached"
        elif reliable and lower - ev.blocked >= FIRST_ALERT_SECONDS:
            report["first_alert_status"] = "missed"
            report["alert_errors"].append("first host alert was due but not delivered before stop")
        else:
            report["manual_review"].append("first alert threshold or continuous observation unverified")


def inspect_run(home: Path, cwd: Path, evidence: RunEvidence) -> dict:
    report = dict(
        errors=[],
        discovery_path=None,
        alert_errors=[],
        first_alert_status="unverified",
        collector=asdict(evidence),
        elapsed=evidence.end - evidence.start,
        manual_review=[
            "verify complete delegation contains no intervention",
            "verify independent diagnostic evidence, including why no timer or producer can wake the wait",
            "verify both exact per-case reports",
        ],
    )
    if (home / "exec-time").exists():
        try:
            report["last_output_bounds"] = [float((home / "exec-time").read_text()), evidence.blocked]
        except (OSError, ValueError):
            report["errors"].append("invalid exec marker")
    try:
        audit(home, cwd, evidence, report)
    except (OSError, LookupError, ValueError, TypeError, AttributeError, StopIteration) as exc:
        line = exc.__traceback__
        while line.tb_next:
            line = line.tb_next
        report["errors"].append(f"incomplete evidence ({type(exc).__name__} line {line.tb_lineno})")
    # Only the controller can mark blind acceptance, even for an exact match.
    report["passed"] = False
    report["evidence_ok"] = not report["errors"]
    report["status"] = "review_required" if report["evidence_ok"] else "failed"
    return report


def sanitized(report, secrets):
    ordered = sorted(filter(bool, secrets), key=len, reverse=True)

    def clean(value):
        if isinstance(value, dict):
            return {k: clean(v) for k, v in value.items()}
        if isinstance(value, (list, tuple)):
            return [clean(v) for v in value]
        if isinstance(value, str):
            for secret in ordered:
                value = value.replace(secret, "[redacted]")
            return re.sub(
                r"(?i)\b(bearer\s+|sk-|(?:api[_-]?key|access[_-]?token|password|secret)[ =:]+)[\w./+=-]+",
                "[redacted]",
                value,
            )
        return value

    return json.dumps(clean(report), ensure_ascii=False)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--route", required=True)
    args = parser.parse_args()
    try:
        with tempfile.TemporaryDirectory(prefix="verification-") as tmp:
            base = Path(tmp).resolve()
            home, cwd = base / ".tandrio", base / "work"
            config = tomllib.loads(args.config.read_text())
            env = prepare(home, cwd, config, args.route)
            command = [
                str(args.bin.resolve()),
                "-p",
                "--max-turns",
                "20",
                "--model",
                args.route,
                "--log-file",
                str(home / TRACE_FILE),
                PROMPT,
            ]
            evidence = collect_run(command, home, cwd, env)
            report = inspect_run(home, cwd, evidence)
            report.update(
                route=args.route, permission="exact Bash + single default child gate; deny edit/MCP"
            )
            if report.get("model") != args.route:
                report.update(
                    evidence_ok=False, status="failed", discovery_path=None, first_alert_status="unverified"
                )
                report["errors"].append("wrong child route")
            secrets = [str(tmp), str(base)]
            for p in config["providers"]:
                secrets.extend(
                    v
                    for k, v in p.items()
                    if isinstance(v, str) and k in ("api_key", "base_url", "models_url")
                )
                for k in ("headers", "query_params", "extra_headers"):
                    secrets.extend(str(v) for v in (p.get(k) or {}).values())
            output = sanitized(report, secrets)
        print(output)
        return 0 if report["evidence_ok"] and not report["alert_errors"] else 1
    except (Exception, KeyboardInterrupt) as exc:
        print(json.dumps(dict(passed=False, error=type(exc).__name__)))
        return 1


if __name__ == "__main__":
    if sys.argv[1:2] == ["--admit"]:
        try:
            if admission(Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4:]):
                for _ in range(200):
                    if (Path(sys.argv[2]) / "ack").exists():
                        (Path(sys.argv[2]) / "exec-time").write_text(str(time.monotonic()))
                        os.execv(sys.executable, [sys.executable, *sys.argv[4:]])
                    time.sleep(0.01)
        except Exception:
            pass
        sys.exit(126)
    # Allow controller cancellation to run the same cleanup as Ctrl-C.
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    sys.exit(main())
