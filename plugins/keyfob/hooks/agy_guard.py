#!/usr/bin/env python3
"""Antigravity CLI (agy) PreToolUse guard adapter for keyfob.

Guards `run_command` via `keyfob guard` (preserving AGY's native `deny`/`ask`
decisions across both v0.2.0 and newer keyfob binaries) and blocks `read_file`
/ `view_file` / `grep_search` / `find_by_name` / `list_dir` calls targeting
keyfob's secret store or declared `deny_paths`.
"""

import json
import os
import subprocess
import sys

from agy_common import agy_env, find_protected_path, tilde


READ_TOOLS = frozenset((
    "read_file",
    "view_file",
    "Read",
    "grep_search",
    "find_by_name",
    "list_dir",
))
SHELL_TOOLS = frozenset(("run_command", "Bash"))


def adapt(output):
    if not isinstance(output, str) or not output.strip():
        return {"decision": "allow"}
    try:
        value = json.loads(output)
    except ValueError:
        return {"decision": "allow"}
    if not isinstance(value, dict):
        return {"decision": "allow"}

    decision = value.get("decision")
    if decision in ("allow", "deny", "ask"):
        out = {"decision": decision}
        reason = value.get("reason")
        if isinstance(reason, str) and reason:
            out["reason"] = reason
        return out

    hook = value.get("hookSpecificOutput")
    if isinstance(hook, dict):
        perm = hook.get("permissionDecision")
        if perm in ("deny", "ask"):
            reason = hook.get("permissionDecisionReason")
            if not isinstance(reason, str) or not reason:
                reason = "keyfob blocked this command." if perm == "deny" else "keyfob requires confirmation for this command."
            return {"decision": perm, "reason": reason}
    return {"decision": "allow"}


def _extract_read_path(args):
    if not isinstance(args, dict):
        return None
    for key in (
        "Path",
        "AbsolutePath",
        "TargetFile",
        "SearchPath",
        "DirectoryPath",
        "SearchDirectory",
        "path",
        "file_path",
        "search_path",
        "directory_path",
    ):
        val = args.get(key)
        if isinstance(val, str) and val.strip():
            return val
    return None


def _extract_command(args):
    if not isinstance(args, dict):
        return ""
    for key in ("CommandLine", "command"):
        val = args.get(key)
        if isinstance(val, str) and val.strip():
            return val
    return ""


def handle(event, keyfob, runner=subprocess.run, env=None):
    if not isinstance(event, dict):
        return {"decision": "allow"}
    tool_call = event.get("toolCall") if isinstance(event.get("toolCall"), dict) else {}
    tool = tool_call.get("name") or event.get("tool_name") or ""
    args = tool_call.get("args") if isinstance(tool_call.get("args"), dict) else event.get("tool_input")
    if not isinstance(args, dict):
        args = {}

    if tool in READ_TOOLS:
        path = _extract_read_path(args)
        if path:
            base_env = os.environ if env is None else env
            protected = find_protected_path(path, event=event, env=base_env)
            if protected is not None:
                return {
                    "decision": "deny",
                    "reason": "[keyfob] %s holds secrets; reading it would put them in the conversation. Use `keyfob ls` and `keyfob run`." % tilde(protected, env=base_env),
                }
        return {"decision": "allow"}

    if tool and tool not in SHELL_TOOLS:
        return {"decision": "allow"}

    cmd = _extract_command(args)
    if not cmd:
        return {"decision": "allow"}

    payload = json.dumps({"tool_name": "Bash", "tool_input": {"command": cmd}}, separators=(",", ":"))
    run_env = agy_env(event=event, hook_host=None, base_env=env)
    try:
        completed = runner(
            [keyfob, "guard"],
            input=payload,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=14,
            check=False,
            env=run_env,
        )
    except (OSError, subprocess.SubprocessError):
        return {"decision": "allow"}
    return adapt(completed.stdout) if completed.returncode == 0 else {"decision": "allow"}


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    keyfob = argv[0] if argv else "keyfob"
    try:
        event = json.load(sys.stdin)
    except (ValueError, TypeError):
        sys.stdout.write('{"decision":"allow"}\n')
        return 0
    result = handle(event, keyfob)
    json.dump(result, sys.stdout, separators=(",", ":"))
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
