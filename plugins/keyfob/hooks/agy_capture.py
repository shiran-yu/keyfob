#!/usr/bin/env python3
"""Antigravity CLI (agy) PreInvocation secret-paste capture hook for keyfob.

Reuses the secret-detection patterns and capture logic from `codex_capture`.
When `lastUserInput` contains a `keyfob:` line or a recognised raw token on
turn entry (`invocationNum == 0`), stores it with `keyfob capture` and returns
AGY's `PreInvocationHookResult` terminating the turn before the model is called.
"""

import json
import subprocess
import sys

from agy_common import agy_env
from codex_capture import capture_reason, looks_sensitive


def blocked(reason):
    return {
        "injectSteps": [{"errorMessage": {"userMessage": reason}}],
        "terminationBehavior": "terminate",
    }


def handle(event, keyfob, runner=subprocess.run, env=None):
    if not isinstance(event, dict):
        return None
    inv = event.get("invocationNum")
    if isinstance(inv, int) and not isinstance(inv, bool) and inv > 0:
        return None
    prompt = event.get("lastUserInput")
    if not isinstance(prompt, str) or not looks_sensitive(prompt):
        return None
    run_env = agy_env(event=event, hook_host="antigravity", base_env=env)
    return blocked(capture_reason(prompt, keyfob, runner=runner, env=run_env))


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    keyfob = argv[0] if argv else "keyfob"
    try:
        event = json.load(sys.stdin)
    except (ValueError, TypeError):
        sys.stdout.write("{}\n")
        return 0
    result = handle(event, keyfob)
    json.dump(result if result is not None else {}, sys.stdout, separators=(",", ":"))
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
