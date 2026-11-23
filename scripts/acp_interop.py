"""ACP process driver and the real-agent `full` scenario.

`driver/mock` evidence is only the in-process peer used by unit tests.
`real-agent` evidence is this script speaking NDJSON to the supplied binary.
It is not an SDK reference client and not a real IDE. Payloads, stderr text,
paths, and credentials are never written into the report.
"""

import argparse
import asyncio
import json
import os
import signal
import threading
from dataclasses import asdict, dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class WireError(Exception):
    """Sanitized transport failure; never embeds remote message or data."""


_STATUSES = {
    "driver/mock": {"not_run", "driver_pass", "driver_fail"},
    "real-agent": {"agent_pass", "agent_fail"},
}
_BUFFERS = {"unsaved", "disk", "not_observed"}


@dataclass(frozen=True)
class ScenarioReport:
    protocol_version: int
    evidence: str = "driver/mock"
    status: str = "not_run"
    request_count: int = 0
    notification_count: int = 0
    exit_code: int | None = None
    unsaved_buffer_seen: bool = False
    prompt_reexecuted_after_resume: bool = False
    unconfirmed_cleanup: int = 0
    buffer_source: str = "not_observed"
    fs_reads: int = 0
    chat_requests: int = 0
    rpc_error: int | None = None

    def to_json(self):
        # Closed schema: no arbitrary traffic, method strings, paths, env or secrets.
        if self.protocol_version not in (1, 2):
            raise ValueError("invalid report protocol")
        if (
            self.evidence not in _STATUSES
            or self.status not in _STATUSES[self.evidence]
        ):
            raise ValueError("invalid report status")
        if any(
            type(value) is not int or value < 0
            for value in (
                self.request_count,
                self.notification_count,
                self.unconfirmed_cleanup,
                self.fs_reads,
                self.chat_requests,
            )
        ):
            raise ValueError("invalid report counts")
        if self.exit_code is not None and type(self.exit_code) is not int:
            raise ValueError("invalid report exit code")
        if self.rpc_error is not None and type(self.rpc_error) is not int:
            raise ValueError("invalid report error code")
        if (
            type(self.unsaved_buffer_seen) is not bool
            or type(self.prompt_reexecuted_after_resume) is not bool
        ):
            raise ValueError("invalid report flags")
        if self.buffer_source not in _BUFFERS:
            raise ValueError("invalid buffer source")
        if self.status == "agent_pass":
            if self.prompt_reexecuted_after_resume or self.unconfirmed_cleanup != 0:
                raise ValueError("invalid passing report")
            if self.protocol_version == 1:
                if (
                    not self.unsaved_buffer_seen
                    or self.buffer_source != "unsaved"
                    or self.fs_reads < 1
                ):
                    raise ValueError("invalid passing report")
            elif (
                self.unsaved_buffer_seen
                or self.buffer_source != "disk"
                or self.fs_reads != 0
            ):
                raise ValueError("invalid passing report")
        return json.dumps(asdict(self), sort_keys=True)


_AUTO = object()


def _key(value):
    if type(value) not in (int, str):
        raise ValueError("request ID must be an integer or string")
    return type(value), value


class ProcessClient:
    """One subprocess, one reader, independently scheduled reverse requests.

    The caller supplies an isolated workspace and state directory. A minimal
    environment excludes inherited user credentials; this driver does not infer
    a product-specific state-dir flag or inject credentials into the child.
    """

    @classmethod
    async def start(
        cls,
        command,
        *,
        workspace,
        state_dir,
        on_request=None,
        frame_limit=2 * 1024 * 1024,
        queue_limit=256,
        capture_stderr=False,
    ):
        workspace, state_dir = Path(workspace), Path(state_dir)
        if not workspace.is_absolute() or not workspace.is_dir():
            raise ValueError(
                "workspace must be an explicit existing absolute directory"
            )
        if not state_dir.is_absolute():
            raise ValueError("state_dir must be explicit and absolute")
        if frame_limit < 128 or queue_limit < 1:
            raise ValueError("invalid transport limits")
        state_dir.mkdir(parents=True, exist_ok=True)
        self = cls()
        self.on_request = on_request
        self.frame_limit = frame_limit
        self.queue_limit = queue_limit
        self.pending = {}
        self.used_ids = set()
        self.callbacks = {}
        self.notifications = asyncio.Queue(maxsize=queue_limit)
        self.write_lock = asyncio.Lock()
        self.failure = None
        self.closed = False
        self.serial = 0
        self.last_error_code = None
        self.stderr_text = ""
        # HOME and TMPDIR point only at the caller-owned sandbox, never real HOME.
        self.process = await asyncio.create_subprocess_exec(
            *command,
            cwd=workspace,
            env={"PATH": os.defpath, "HOME": str(state_dir), "TMPDIR": str(state_dir)},
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE
            if capture_stderr
            else asyncio.subprocess.DEVNULL,
            limit=frame_limit + 1,
            start_new_session=(os.name == "posix"),
        )
        self.reader = asyncio.create_task(self._read())
        self.stderr_task = (
            asyncio.create_task(self._read_stderr()) if capture_stderr else None
        )
        return self

    def _check(self):
        if self.failure is not None:
            raise WireError(self.failure)
        if self.closed:
            raise WireError("transport closed")

    def _fail(self, reason):
        if self.failure is None:
            self.failure = reason
        for future in tuple(self.pending.values()):
            if not future.done():
                future.set_exception(WireError(self.failure))

    async def _send(self, value):
        self._check()
        try:
            frame = (
                json.dumps(value, ensure_ascii=False, allow_nan=False).encode() + b"\n"
            )
        except (ValueError, TypeError):
            raise ValueError("outbound frame is not JSON") from None
        if len(frame) > self.frame_limit:
            raise WireError("outbound frame limit exceeded")
        async with self.write_lock:
            self._check()
            try:
                self.process.stdin.write(frame)
                await asyncio.wait_for(self.process.stdin.drain(), 5)
            except (OSError, TimeoutError, ConnectionError):
                self._fail("write failed")
                raise WireError("write failed") from None

    async def notify(self, method, params):
        await self._send({"jsonrpc": "2.0", "method": method, "params": params})

    async def request(self, method, params, *, request_id=_AUTO, timeout=5):
        self._check()
        if request_id is _AUTO:
            while True:
                self.serial += 1
                request_id = f"driver-{self.serial}"
                if _key(request_id) not in self.used_ids:
                    break
        key = _key(request_id)
        # Never reuse an ID: a delayed response must not resolve a newer request.
        if key in self.used_ids:
            raise ValueError("request ID has already been used")
        if len(self.pending) >= self.queue_limit:
            raise WireError("pending request limit exceeded")
        self.used_ids.add(key)
        future = asyncio.get_running_loop().create_future()
        self.pending[key] = future
        try:
            await self._send(
                {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}
            )
            return await asyncio.wait_for(future, timeout)
        except (TimeoutError, asyncio.CancelledError):
            # Schema 1.11 protocol-level cancellation, separate from session/cancel.
            if not self.closed and self.failure is None:
                await self.notify("$/cancel_request", {"requestId": request_id})
            raise
        finally:
            self.pending.pop(key, None)
            if not future.done():
                future.cancel()
            elif not future.cancelled():
                future.exception()  # consume failure even if sending failed first

    async def next_notification(self, timeout=5):
        # Do not wait the whole timeout after the reader has already failed.
        deadline = asyncio.get_running_loop().time() + timeout
        while self.notifications.empty():
            self._check()
            remaining = deadline - asyncio.get_running_loop().time()
            if remaining <= 0:
                raise TimeoutError("notification timeout")
            await asyncio.sleep(min(0.01, remaining))
        return self.notifications.get_nowait()

    async def _callback(self, key, message):
        try:
            if self.on_request is None:
                response = {
                    "error": {"code": -32601, "message": "Unsupported client method"}
                }
            else:
                try:
                    result = await self.on_request(
                        message["method"], message.get("params", {})
                    )
                    response = {"result": result}
                except asyncio.CancelledError:
                    response = {
                        "error": {"code": -32800, "message": "Request cancelled"}
                    }
                except Exception:
                    response = {
                        "error": {"code": -32603, "message": "Client callback failed"}
                    }
            await self._send({"jsonrpc": "2.0", "id": message["id"], **response})
        except (WireError, asyncio.CancelledError):
            pass
        finally:
            self.callbacks.pop(key, None)

    async def _read(self):
        try:
            while True:
                line = await self.process.stdout.readline()
                if not line:
                    raise WireError("peer EOF")
                if len(line) > self.frame_limit or not line.endswith(b"\n"):
                    raise WireError("invalid frame boundary")
                try:
                    message = json.loads(
                        line,
                        parse_constant=lambda _: (_ for _ in ()).throw(ValueError()),
                    )
                except (ValueError, UnicodeError):
                    raise WireError("invalid JSON frame") from None
                if not isinstance(message, dict) or message.get("jsonrpc") != "2.0":
                    raise WireError("invalid JSON-RPC envelope")
                if "method" in message:
                    if (
                        not isinstance(message["method"], str)
                        or "result" in message
                        or "error" in message
                    ):
                        raise WireError("invalid request envelope")
                    if "id" in message:
                        key = _key(message["id"])
                        if (
                            key in self.callbacks
                            or len(self.callbacks) >= self.queue_limit
                        ):
                            raise WireError("reverse request limit or duplicate ID")
                        self.callbacks[key] = asyncio.create_task(
                            self._callback(key, message)
                        )
                    elif message["method"] == "$/cancel_request":
                        key = _key(message.get("params", {}).get("requestId"))
                        task = self.callbacks.get(key)
                        if task:
                            task.cancel()
                    else:
                        self.notifications.put_nowait(
                            (message["method"], message.get("params", {}))
                        )
                else:
                    if "id" not in message or ("result" in message) == (
                        "error" in message
                    ):
                        raise WireError("invalid response envelope")
                    key = _key(message["id"])
                    future = self.pending.get(key)
                    if future is None:
                        if key in self.used_ids:  # late response to a timed-out request
                            continue
                        raise WireError("unsolicited response")
                    if future.done():
                        raise WireError("duplicate response")
                    if "error" in message:
                        error = message["error"]
                        code = error.get("code") if isinstance(error, dict) else None
                        if type(code) is int and self.last_error_code is None:
                            self.last_error_code = code
                        future.set_exception(WireError("peer RPC error"))
                    else:
                        future.set_result(message["result"])
        except asyncio.CancelledError:
            pass
        except Exception:
            # Never propagate parser repr, remote payload, or callback data.
            self._fail("peer transport failed")

    async def _read_stderr(self):
        # Keep only the shutdown line. Other stderr can contain paths or errors.
        kept = []
        try:
            while True:
                line = await self.process.stderr.readline()
                if not line:
                    return
                if line.startswith(b"acp_shutdown ") and len(kept) < 4:
                    kept.append(line.decode("utf-8", "replace").strip())
        except asyncio.CancelledError:
            pass
        finally:
            self.stderr_text = "\n".join(kept)

    async def finish(self):
        """Close stdin and wait for a clean exit. Kill the process group on timeout."""
        if self.process.stdin is not None and not self.process.stdin.is_closing():
            self.process.stdin.close()
        if self.process.returncode is None:
            try:
                await asyncio.wait_for(self.process.wait(), 20)
            except TimeoutError:
                await self._kill()
        self.closed = True
        self.reader.cancel()
        tasks = [self.reader, *self.callbacks.values()]
        if self.stderr_task is not None:
            tasks.append(self.stderr_task)
        await asyncio.gather(*tasks, return_exceptions=True)
        return self.process.returncode

    async def _kill(self):
        try:
            if os.name == "posix":
                os.killpg(self.process.pid, signal.SIGTERM)
            else:
                self.process.terminate()
        except ProcessLookupError:
            return
        try:
            await asyncio.wait_for(self.process.wait(), 0.5)
        except TimeoutError:
            try:
                if os.name == "posix":
                    os.killpg(self.process.pid, signal.SIGKILL)
                else:
                    self.process.kill()
            except ProcessLookupError:
                return
            await self.process.wait()

    async def close(self):
        if self.closed:
            return
        self.closed = True
        self._fail("transport closed")
        self.reader.cancel()
        tasks = tuple(self.callbacks.values())
        for task in tasks:
            task.cancel()
        if self.stderr_task is not None:
            self.stderr_task.cancel()
            tasks = (*tasks, self.stderr_task)
        await asyncio.gather(self.reader, *tasks, return_exceptions=True)
        self.process.stdin.close()
        if self.process.returncode is None:
            try:
                await asyncio.wait_for(self.process.wait(), 0.25)
            except TimeoutError:
                try:
                    if os.name == "posix":
                        os.killpg(self.process.pid, signal.SIGTERM)
                    else:
                        self.process.terminate()
                except ProcessLookupError:
                    pass
                try:
                    await asyncio.wait_for(self.process.wait(), 0.5)
                except TimeoutError:
                    try:
                        if os.name == "posix":
                            os.killpg(self.process.pid, signal.SIGKILL)
                        else:
                            self.process.kill()
                    except ProcessLookupError:
                        pass
                    await self.process.wait()


_DISK = "DISK-ORIGINAL-MARKER"
_UNSAVED = "UNSAVED-BUFFER-MARKER"


class LocalChat:
    """Stdlib chat-completions fixture. Bodies are scanned, never stored or logged."""

    def __init__(self, scripts=None):
        self.chat = 0
        self.saw_unsaved = False
        self.saw_disk = False
        self._scripts = (
            scripts if scripts is not None else [self._read_tool(), self._text("done")]
        )
        self._lock = threading.Lock()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), _ChatHandler)
        self.server.fixture = self
        self._thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self._thread.start()

    @property
    def port(self):
        return self.server.server_address[1]

    def close(self):
        self.server.shutdown()
        self._thread.join(timeout=2)
        self.server.server_close()

    def accept(self, body):
        with self._lock:
            self.chat += 1
            if _UNSAVED.encode() in body:
                self.saw_unsaved = True
            if _DISK.encode() in body:
                self.saw_disk = True
            script = self._scripts.pop(0) if self._scripts else self._text("done")
        return script

    def _read_tool(self):
        payload = {
            "choices": [
                {
                    "index": 0,
                    "delta": {
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_read",
                                "type": "function",
                                "function": {
                                    "name": "read_file",
                                    "arguments": json.dumps(
                                        {"target_file": "note.txt"}
                                    ),
                                },
                            }
                        ]
                    },
                    "finish_reason": "tool_calls",
                }
            ]
        }
        return _sse(json.dumps(payload))

    @staticmethod
    def _text(text):
        first = json.dumps(
            {
                "choices": [
                    {
                        "index": 0,
                        "delta": {"content": text},
                        "finish_reason": None,
                    }
                ]
            }
        )
        done = json.dumps(
            {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}
        )
        return _sse(first, done)


def _sse(*chunks):
    body = "".join(f"data: {chunk}\n\n" for chunk in chunks)
    return body + "data: [DONE]\n\n"


class _ChatHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        return

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0") or "0")
        body = self.rfile.read(length) if length else b""
        if not self.path.endswith("/chat/completions"):
            self._send(b'{"data":[]}', "application/json")
            return
        self._send(self.server.fixture.accept(body).encode(), "text/event-stream")

    def _send(self, payload, content_type):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(payload)


def _shutdown_counts(text):
    line = next(
        (
            item
            for item in reversed(text.splitlines())
            if item.startswith("acp_shutdown ")
        ),
        None,
    )
    if line is None:
        return None
    fields = line.split()[1:]
    live_fields = [field.removeprefix("live_owned_resources=") for field in fields if field.startswith("live_owned_resources=")]
    if len(live_fields) != 1 or not live_fields[0].isdigit():
        return None
    live = int(live_fields[0])
    stdio_fields = [field.removeprefix("stdio_unconfirmed=") for field in fields if field.startswith("stdio_unconfirmed=")]
    if len(stdio_fields) > 1:
        return None
    stdio_count = 0
    if stdio_fields:
        stdio = stdio_fields[0].split(",")
        if len(stdio) != 3 or any(not item for item in stdio):
            return None
        stdio_count = sum(item != "-" for item in stdio)
    starts = [index for index, field in enumerate(fields) if field.startswith("unconfirmed=")]
    if len(starts) > 1:
        return None
    names = []
    if starts:
        index = starts[0]
        first = fields[index].removeprefix("unconfirmed=")
        if first:
            names.append(first)
        for field in fields[index + 1 :]:
            if "=" in field:
                break
            names.append(field)
        if not names:
            return None
    if live < len(names) + stdio_count:
        return None
    return live, len(names)


def _config(port):
    return (
        'api = "chat_completions"\n'
        f'base_url = "http://127.0.0.1:{port}/v1"\n'
        'auth_scheme = "none"\n'
        'model = "interop-model"\n'
        "model_discovery = false\n"
        "context_window = 8000\n"
        "max_completion_tokens = 256\n"
        "include_stream_options = false\n"
    )


async def _drain(client, bucket):
    while True:
        try:
            method, params = await client.next_notification(timeout=0.2)
        except TimeoutError:
            if client.closed or client.failure is not None:
                return
            continue
        except (WireError, asyncio.CancelledError):
            return
        bucket.append(method)
        update = params.get("update") if isinstance(params, dict) else None
        if (
            isinstance(update, dict)
            and update.get("sessionUpdate") == "state_update"
            and update.get("state") == "idle"
        ):
            reason = update.get("stopReason")
            if isinstance(reason, str):
                bucket.append("idle:" + reason)


async def _on_request(method, params, state):
    if method == "fs/read_text_file":
        state["fs_reads"] += 1
        path = params.get("path") if isinstance(params, dict) else ""
        if isinstance(path, str) and path.endswith("note.txt"):
            return {"content": _UNSAVED + "\n"}
        return {"content": ""}
    if method == "fs/write_text_file":
        return {}
    if method == "session/request_permission":
        options = params.get("options") if isinstance(params, dict) else None
        chosen = None
        if isinstance(options, list):
            for option in options:
                if isinstance(option, dict) and option.get("kind") == "allow_once":
                    chosen = option.get("optionId")
                    break
        if not isinstance(chosen, str):
            return {"outcome": {"outcome": "cancelled"}}
        return {"outcome": {"outcome": "selected", "optionId": chosen}}
    if method == "elicitation/create":
        return {"action": "decline"}
    raise RuntimeError("unsupported client method")


async def _agent_turn(
    binary, workspace, state_dir, protocol, session, chat, counts, resume
):
    notes = []

    async def callback(method, params):
        return await _on_request(method, params, counts)

    client = await ProcessClient.start(
        [str(binary), "--acp", "--acp-state-dir", str(state_dir)],
        workspace=workspace,
        state_dir=state_dir,
        on_request=callback,
        capture_stderr=True,
        queue_limit=1024,
    )
    drainer = asyncio.create_task(_drain(client, notes))
    requests = 0
    try:
        if protocol == 1:
            init_params = {
                "protocolVersion": 1,
                "clientInfo": {"name": "nanobuild-interop", "version": "0"},
                "clientCapabilities": {
                    "fs": {"readTextFile": True, "writeTextFile": True}
                },
            }
            auth_method = "authenticate"
        else:
            init_params = {
                "protocolVersion": 2,
                "info": {"name": "nanobuild-interop", "version": "0"},
                "capabilities": {},
            }
            auth_method = "auth/login"
        init = await client.request("initialize", init_params, timeout=20)
        requests += 1
        observed = init.get("protocolVersion") if isinstance(init, dict) else None
        await client.request(
            auth_method, {"methodId": "configured_credentials"}, timeout=20
        )
        requests += 1
        if resume:
            before = chat.chat
            params = {
                "sessionId": session,
                "cwd": str(workspace),
                "mcpServers": [],
            }
            if protocol == 2:
                params["replayFrom"] = {"type": "start"}
            await client.request("session/resume", params, timeout=20)
            requests += 1
            for _ in range(20):
                if chat.chat != before:
                    break
                await asyncio.sleep(0.1)
            reexecuted = chat.chat != before
        else:
            opened = await client.request(
                "session/new",
                {"cwd": str(workspace), "mcpServers": []},
                timeout=20,
            )
            requests += 1
            session = opened.get("sessionId") if isinstance(opened, dict) else None
            if not isinstance(session, str) or not session:
                raise WireError("session was not opened")
            prompt = await client.request(
                "session/prompt",
                {
                    "sessionId": session,
                    "prompt": [{"type": "text", "text": "read note.txt"}],
                },
                timeout=40,
            )
            requests += 1
            if protocol == 1:
                if (
                    not isinstance(prompt, dict)
                    or prompt.get("stopReason") != "end_turn"
                ):
                    raise WireError("prompt did not end")
            else:
                deadline = asyncio.get_running_loop().time() + 20
                while "idle:end_turn" not in notes:
                    if asyncio.get_running_loop().time() >= deadline:
                        raise WireError("prompt did not end")
                    await asyncio.sleep(0.05)
            reexecuted = False
        code = await client.finish()
        return {
            "observed": observed,
            "session": session,
            "requests": requests,
            "notes": len(notes),
            "exit": code,
            "stderr": client.stderr_text,
            "reexecuted": reexecuted,
            "rpc_error": client.last_error_code,
        }
    except Exception:
        code = client.last_error_code
        try:
            exit_code = await client.finish()
        except Exception:
            exit_code = None
        raise _TurnFailed(code, exit_code, client.stderr_text) from None
    finally:
        drainer.cancel()
        await asyncio.gather(drainer, return_exceptions=True)


class _TurnFailed(Exception):
    def __init__(self, rpc_error, exit_code, stderr):
        self.rpc_error = rpc_error
        self.exit_code = exit_code
        self.stderr = stderr


async def _full(binary, protocol, output):
    import tempfile

    binary = Path(binary)
    if not binary.is_absolute():
        binary = (Path.cwd() / binary).resolve()
    if not binary.is_file():
        raise ValueError("binary must be an existing file")
    root = Path(tempfile.mkdtemp(prefix="acp-interop-"))
    chat = None
    try:
        workspace = root / "workspace"
        state_dir = root / "state"
        workspace.mkdir()
        state_dir.mkdir()
        (workspace / "note.txt").write_text(_DISK + "\n", encoding="utf-8")
        chat = LocalChat()
        config_dir = state_dir / ".nanobuild"
        config_dir.mkdir()
        (config_dir / "config.toml").write_text(_config(chat.port), encoding="utf-8")
        observed = protocol
        version_ok = False
        requests = 0
        notes = 0
        exits = []
        reexecuted = False
        rpc_error = None
        shutdowns = []
        counts = {"fs_reads": 0}
        try:
            first = await _agent_turn(
                binary, workspace, state_dir, protocol, None, chat, counts, False
            )
            second = await _agent_turn(
                binary,
                workspace,
                state_dir,
                protocol,
                first["session"],
                chat,
                counts,
                True,
            )
        except _TurnFailed as failed:
            rpc_error = failed.rpc_error
            if failed.exit_code is not None:
                exits.append(failed.exit_code)
            parsed = _shutdown_counts(failed.stderr)
            shutdowns.append(parsed)
        else:
            observed = (
                first["observed"]
                if type(first["observed"]) is int and first["observed"] in (1, 2)
                else protocol
            )
            version_ok = all(
                type(turn["observed"]) is int and turn["observed"] == protocol
                for turn in (first, second)
            )
            requests = first["requests"] + second["requests"]
            notes = first["notes"] + second["notes"]
            exits = [first["exit"], second["exit"]]
            reexecuted = second["reexecuted"]
            rpc_error = second["rpc_error"] or first["rpc_error"]
            for item in (first["stderr"], second["stderr"]):
                shutdowns.append(_shutdown_counts(item))
    finally:
        try:
            if chat is not None:
                chat.close()
        finally:
            import shutil

            shutil.rmtree(root, ignore_errors=True)
    if chat.saw_unsaved and not chat.saw_disk:
        source = "unsaved"
    elif chat.saw_disk and not chat.saw_unsaved:
        source = "disk"
    else:
        source = "not_observed"
    fs_reads = counts["fs_reads"]
    unsaved = source == "unsaved" and fs_reads >= 1
    shutdown_ok = len(shutdowns) == 2 and all(
        item is not None and item[0] == 0 and item[1] == 0 for item in shutdowns
    )
    cleanup = 0
    if not shutdown_ok:
        cleanup = 1
        for item in shutdowns:
            if item is not None:
                cleanup = max(cleanup, item[1], item[0])
    exits_ok = exits == [0, 0]
    if protocol == 1:
        buffer_ok = unsaved and source == "unsaved"
    else:
        buffer_ok = (not unsaved) and source == "disk" and fs_reads == 0
    passed = (
        version_ok
        and buffer_ok
        and not reexecuted
        and shutdown_ok
        and exits_ok
        and rpc_error is None
    )
    report = ScenarioReport(
        protocol_version=observed if observed in (1, 2) else protocol,
        evidence="real-agent",
        status="agent_pass" if passed else "agent_fail",
        request_count=requests,
        notification_count=notes,
        exit_code=exits[-1] if exits else None,
        unsaved_buffer_seen=unsaved,
        prompt_reexecuted_after_resume=reexecuted,
        unconfirmed_cleanup=0 if shutdown_ok else cleanup,
        buffer_source=source,
        fs_reads=fs_reads,
        chat_requests=chat.chat,
        rpc_error=rpc_error,
    )
    output = Path(output)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(report.to_json() + "\n", encoding="utf-8")
    return report


def run_scenario(
    binary: Path, protocol: int, scenario: str, output: Path
) -> ScenarioReport:
    """Run one real-agent scenario. Unknown names do not start a process."""
    if protocol not in (1, 2):
        raise ValueError("protocol must be 1 or 2")
    if scenario != "full":
        raise ValueError("unknown scenario")
    return asyncio.run(_full(binary, protocol, output))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--protocol", type=int, choices=(1, 2), required=True)
    parser.add_argument("--scenario", required=True)
    parser.add_argument("--output", type=Path, default=Path("interop-report.json"))
    args = parser.parse_args()
    try:
        report = run_scenario(args.binary, args.protocol, args.scenario, args.output)
    except ValueError:
        parser.exit(2, "invalid scenario\n")
    except Exception:
        parser.exit(1, "scenario failed\n")
    if report.status != "agent_pass":
        parser.exit(1, "scenario failed\n")


if __name__ == "__main__":
    main()
