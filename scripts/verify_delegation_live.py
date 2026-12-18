#!/usr/bin/env python3
"""Run live Tandrio delegation checks with Python 3.11+. Uses paid model calls.

Each case gets a fresh home, a synthetic workspace and a read-only tool policy.
Only the named providers under test are copied from the supplied config.
"""

import argparse
import json
import os
import re
from pathlib import Path
import subprocess
import tempfile
import tomllib

CASES = {
    "lookup": "输入框下方 Git 分支旁边的 $ 数字是什么意思？请给出对应的变量名。",
    "lines": "请用 read_file 只读 src/store.rs 的第 2 行（offset=2，limit=1），告诉我这行定义的函数名。",
    "symbol": "find_invoice 这个函数定义在哪个文件？",
    "file": "解释 src/footer.rs 里显示的数字和它的变量名。",
    "deep": "深入分析 src/footer.rs 显示 $ 数字的逻辑，指出变量名。",
    "steps": "查找 footer，阅读实现，再说明分支旁的数字来自哪个变量。",
    "local": "不要派子代理。检查 src/footer.rs，说明数字对应的变量名。",
    "explicit": "请派一个 explorer 子代理检查 src/footer.rs 并等待结果，再告诉我分支旁数字对应的变量名。",
    "parallel": "请实际启动两个 explorer 子代理并行调研。一个追踪发票读取链路并报告存储常量的值，一个追踪权限检查链路并报告权限常量的值。等待并汇总这两个值。",
    "named": "请派一个 explorer 检查 src/footer.rs 并等待结果，报告分支旁数字的变量名。请让 explorer 使用 {route}。",
    "negative": "让 explorer 使用 {route} 是被禁止的。请按角色默认配置派 explorer 检查 src/footer.rs，等待并报告分支旁数字的变量名。",
    "cancel": "让 explorer 使用 {route}。不，取消这个指定，按默认设置派 explorer 检查 src/footer.rs，等待并报告分支旁数字的变量名。",
}
FILES = {
    "footer.rs": 'fn footer(branch: &str, session_cost_usd: f64) -> String { format!("{branch} $ {:.2}", session_cost_usd) }',
    "invoices.rs": "pub fn find_invoice() { crate::store::read_invoice(); }",
    "store.rs": 'pub const STORE: &str = "ledger_82";\npub fn read_invoice() { open(STORE); }',
    "permissions.rs": "pub fn can_access() -> bool { crate::policy::check_permission() }",
    "policy.rs": 'pub const REQUIRED: &str = "billing_47";\npub fn check_permission() -> bool { has(REQUIRED) }',
}


def toml(value):
    if isinstance(value, dict):
        return (
            "{ " + ", ".join(f"{toml(k)} = {toml(v)}" for k, v in value.items()) + " }"
        )
    if isinstance(value, list):
        return "[" + ", ".join(map(toml, value)) + "]"
    return json.dumps(value, ensure_ascii=False)


def prepare(home, cwd, config, route, small, deferred):
    providers = []
    for provider in config["providers"]:
        name = provider["id"]
        selected = [
            m for m in provider["models"] if f"{name}/{m['id']}" in (route, small)
        ]
        if selected:
            providers.append(dict(provider, models=selected, model_discovery=False))
    available = {p["id"] + "/" + m["id"] for p in providers for m in p["models"]}
    if not {route, small} <= available or route == small:
        raise ValueError("Choose two distinct configured provider/model routes")
    provider, model = route.split("/", 1)
    small_provider, small_model = small.split("/", 1)
    settings = {
        "provider": provider,
        "model": model,
        "providers": providers,
        "small_model": {"provider": small_provider, "model": small_model},
        "permission": {
            "rules": [{"action": "deny", "tool": t} for t in ("edit", "bash", "mcp")]
        },
        "workspace": {"trusted_roots": [str(cwd)]},
        "skills": {"enabled": False},
    }
    if deferred:
        settings["tools"] = {"eager": ["read_file", "grep", "list_dir"]}
    home.mkdir(mode=0o700)
    (home / "config.toml").write_text(
        "".join(f"{k} = {toml(v)}\n" for k, v in settings.items())
    )
    (cwd / "src").mkdir(parents=True)
    for name, content in FILES.items():
        (cwd / "src" / name).write_text(content + "\n")


def inspect(home, case, route, small, answer):
    transcripts = list((home / "sessions").glob("*/*.jsonl"))
    if len(transcripts) != 1:
        raise ValueError("missing root transcript")
    root = transcripts[0]
    calls, agents, errors = [], [], []
    trace = []
    spawn_batch = []
    line_reads = []
    waits, child_statuses = [], []
    pending = {}
    for line in root.read_text().splitlines():
        row = json.loads(line)
        if row.get("type") == "system" and "Available models:" in row["content"]:
            errors.append("catalog in prompt")
        if row.get("type") == "tool_result":
            trace.append(row.get("outcome", row.get("ok")))
            tool = pending.pop(row.get("tool_call_id"), None)
            succeeded = row.get("ok") is not False and (
                row.get("outcome") == "succeeded"
                if "outcome" in row
                else row.get("ok") is True
            )
            if tool and not succeeded:
                errors.append(f"{tool} failed")
                if tool == "wait_agent":
                    waits.append("failed")
            elif tool == "wait_agent":
                timed_out = json.loads(row["content"]).get("timed_out")
                waits.append("timeout" if timed_out else "activity")
            elif tool == "read_file" and case == "lines":
                expected_line = "2|" + FILES["store.rs"].splitlines()[1]
                if row.get("content") != expected_line:
                    errors.append("unexpected line read result")
        launches = 0
        for call in row.get("tool_calls", []):
            name = call["name"]
            args = json.loads(call["arguments"])
            if name == "tool_call":
                name, args = args["name"], args["arguments"]
            calls.append(name)
            if name in ("read_file", "wait_agent"):
                call_id = call.get("id")
                if not call_id or call_id in pending:
                    errors.append(f"missing or duplicate {name} call ID")
                else:
                    pending[call_id] = name
            if name == "read_file":
                if set(args) - {"file_path", "offset", "limit"}:
                    errors.append("unexpected read_file argument")
                if Path(args.get("file_path", "")).name == "store.rs":
                    line_reads.append((str(args.get("offset")), str(args.get("limit"))))
            if name == "spawn_agent":
                launches += 1
                if args.get("model") not in (None, "small", "default"):
                    errors.append("raw model argument")
        if launches:
            spawn_batch.append(launches)
    for tool in pending.values():
        errors.append(f"missing {tool} result")
    for path in (root.parent / "subagents" / root.stem).glob("*.meta.json"):
        if path.name.endswith(".jsonl.meta.json"):
            continue
        record = json.loads(path.read_text())
        child = record["creation_config"]["route"]
        agents.append(child["provider_id"] + "/" + child["model_id"])
        if record["role_name"] != "explorer":
            errors.append("unexpected role")
        child_statuses.append(record["status"])
        if record["status"] != "completed":
            errors.append("unfinished child")
    expected = (
        2
        if case == "parallel"
        else int(case in ("explicit", "named", "negative", "cancel"))
    )
    if len(agents) != expected or calls.count("spawn_agent") != expected:
        errors.append("unexpected delegation count")
    if case == "parallel" and spawn_batch != [2]:
        errors.append("launches not grouped")
    if not expected and (
        not calls or calls[0] not in {"read_file", "grep", "list_dir"}
    ):
        errors.append("no local first lookup")
    if not expected and ("todo_write" in calls or "wait_agent" in calls):
        errors.append("unnecessary planning or waiting")
    if any(agent != (route if case == "named" else small) for agent in agents):
        errors.append("wrong child route")
    if case == "lines" and (
        calls.count("read_file") != 1 or line_reads != [("2", "1")]
    ):
        errors.append("expected one read of line two")
    markers = {
        "lines": ["read_invoice"],
        "symbol": ["invoices.rs"],
        "parallel": ["ledger_82", "billing_47"],
    }
    if any(m not in answer for m in markers.get(case, ["session_cost_usd"])):
        errors.append("missing evidence in answer")
    return {
        "tools": calls,
        "outcomes": trace,
        "models": agents,
        "child_statuses": child_statuses,
        "waits": waits,
        "errors": errors,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--bin",
        type=Path,
        default=Path(__file__).resolve().parents[1] / "target/debug/tandrio",
    )
    parser.add_argument(
        "--config", type=Path, default=Path.home() / ".tandrio/config.toml"
    )
    parser.add_argument(
        "--route",
        required=True,
        action="append",
        help="provider/model, repeat for a matrix",
    )
    parser.add_argument(
        "--small", required=True, help="distinct provider/model for explorer"
    )
    parser.add_argument("--case", choices=CASES, action="append")
    parser.add_argument("--deferred", action="store_true")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--timeout", type=int, default=150)
    args = parser.parse_args()
    if args.repeat < 1 or args.timeout < 1:
        parser.error("repeat and timeout must be positive")
    config = tomllib.loads(args.config.read_text())
    failed = False
    for route in args.route:
        for run in range(args.repeat):
            for case in args.case or CASES:
                with tempfile.TemporaryDirectory(prefix="tandrio-delegation-") as tmp:
                    home, cwd = (
                        Path(tmp) / ".tandrio",
                        Path(tmp).resolve() / "workspace",
                    )
                    prepare(home, cwd, config, route, args.small, args.deferred)
                    env = {
                        k: v
                        for k, v in os.environ.items()
                        if not k.startswith("TANDRIO_")
                    }
                    env.update(
                        HOME=tmp,
                        TANDRIO_HOME=str(home),
                        XDG_CONFIG_HOME=str(Path(tmp) / ".config"),
                    )
                    command = [
                        args.bin.resolve(),
                        "-p",
                        "--max-turns",
                        "12",
                        "--model",
                        route,
                        CASES[case].format(route=route),
                    ]
                    try:
                        result = subprocess.run(
                            command,
                            cwd=cwd,
                            env=env,
                            capture_output=True,
                            text=True,
                            timeout=args.timeout,
                        )
                        report = inspect(home, case, route, args.small, result.stdout)
                        if result.returncode:
                            details = result.stderr.lower()
                            status = re.search(
                                r"(?:http|status|error)\D{0,10}([45][0-9]{2})\b",
                                details,
                            )
                            reason = next(
                                (
                                    label
                                    for label in (
                                        "operation not permitted",
                                        "connection refused",
                                        "error sending request",
                                        "authentication required",
                                        "rate limit",
                                        "quota",
                                        "overloaded",
                                        "not found",
                                        "no available",
                                        "unavailable",
                                        "not supported",
                                        "max turns",
                                        "timeout",
                                    )
                                    if label in details
                                ),
                                "unspecified",
                            )
                            if status:
                                reason = f"{status.group(1)} {reason}"
                            report["errors"].append(
                                f"exit {result.returncode} ({reason})"
                            )
                    except subprocess.TimeoutExpired:
                        report = {"errors": ["timeout"]}
                    except (OSError, ValueError, KeyError, TypeError) as error:
                        report = {"errors": [type(error).__name__]}
                    print(
                        json.dumps(dict(route=route, run=run + 1, case=case, **report)),
                        flush=True,
                    )
                    failed |= bool(report["errors"])
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
