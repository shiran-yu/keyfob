import json
import os
import re
import subprocess
import sys
import tempfile
import unittest


ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PLUGIN = os.path.join(ROOT, "plugins", "keyfob")
HOOKS = os.path.join(PLUGIN, "hooks")
if HOOKS not in sys.path:
    sys.path.insert(0, HOOKS)

import agy_capture as AGY_CAPTURE  # noqa: E402
import agy_guard as AGY_GUARD  # noqa: E402
import codex_capture as CODEX_CAPTURE  # noqa: E402


class Completed:
    def __init__(self, stdout, returncode=0):
        self.stdout = stdout if isinstance(stdout, str) else json.dumps(stdout)
        self.returncode = returncode


class ManifestAndHooksLayoutCase(unittest.TestCase):
    def test_plugin_json_has_sibling_openai_and_google_extensions(self):
        with open(os.path.join(PLUGIN, "plugin.json"), "r", encoding="utf-8") as handle:
            manifest = json.load(handle)
        self.assertNotIn("$schema", manifest)  # with it Codex registers none of the hooks
        extensions = manifest.get("extensions")
        self.assertIsInstance(extensions, dict)
        self.assertIn("com.openai", extensions)
        self.assertIn("com.google", extensions)
        self.assertNotIn("com.google", extensions["com.openai"])
        self.assertEqual(extensions["com.openai"]["hooks"], "./hooks/codex.json")
        self.assertEqual(extensions["com.google"]["hooks"], "./hooks.json")

    def test_all_manifests_and_readme_share_version(self):
        with open(os.path.join(ROOT, "Cargo.toml"), "r", encoding="utf-8") as handle:
            match = re.search(r'(?m)^version\s*=\s*"([^"]+)"', handle.read())
        self.assertIsNotNone(match)
        version = match.group(1)

        for rel in (
            "plugin.json",
            os.path.join(".claude-plugin", "plugin.json"),
            os.path.join(".codex-plugin", "plugin.json"),
        ):
            with open(os.path.join(PLUGIN, rel), "r", encoding="utf-8") as handle:
                self.assertEqual(json.load(handle)["version"], version, rel)

        with open(os.path.join(ROOT, "README.md"), "r", encoding="utf-8") as handle:
            self.assertIn("badge/version-%s-blue" % version, handle.read())

    def test_agy_hooks_json_registers_guard_and_preinvocation_capture(self):
        with open(os.path.join(PLUGIN, "hooks.json"), "r", encoding="utf-8") as handle:
            raw = handle.read()
        self.assertNotIn("${PLUGIN_ROOT}", raw)
        hooks = json.loads(raw)

        guard_groups = hooks["keyfob-guard"]["PreToolUse"]
        self.assertEqual(len(guard_groups), 1)
        matcher = re.compile(guard_groups[0]["matcher"])
        for tool_name in ("run_command", "read_file", "view_file", "grep_search", "find_by_name", "list_dir"):
            self.assertIsNotNone(matcher.fullmatch(tool_name), tool_name)
        guard_cmd = guard_groups[0]["hooks"][0]["command"]
        self.assertTrue(guard_cmd.startswith("python3 -S -B ./hooks/agy_guard.py"), guard_cmd)

        capture_handlers = hooks["keyfob-capture"]["PreInvocation"]
        self.assertIsInstance(capture_handlers, list)
        self.assertEqual(len(capture_handlers), 1)
        self.assertEqual(capture_handlers[0]["type"], "command")
        capture_cmd = capture_handlers[0]["command"]
        self.assertTrue(capture_cmd.startswith("python3 -S -B ./hooks/agy_capture.py"), capture_cmd)


class AgyCaptureHookCase(unittest.TestCase):
    def test_reuses_codex_capture_patterns_without_duplication(self):
        self.assertIs(AGY_CAPTURE.looks_sensitive, CODEX_CAPTURE.looks_sensitive)
        self.assertIs(AGY_CAPTURE.capture_reason, CODEX_CAPTURE.capture_reason)

    def test_ordinary_prompt_passes_through_without_running_keyfob(self):
        def unexpected(*args, **kwargs):
            self.fail("runner should not be called")

        event = {"invocationNum": 0, "lastUserInput": "please run the tests"}
        self.assertIsNone(AGY_CAPTURE.handle(event, "keyfob", unexpected))

    def test_followup_invocation_skips_recheck(self):
        token = "ghp_" + "a" * 36

        def unexpected(*args, **kwargs):
            self.fail("runner should not be called on invocationNum > 0")

        event = {"invocationNum": 1, "lastUserInput": "use " + token}
        self.assertIsNone(AGY_CAPTURE.handle(event, "keyfob", unexpected))

    def test_named_secret_paste_terminates_turn_with_error_message(self):
        token = "sk-" + "a" * 32

        def capture(argv, **kwargs):
            self.assertEqual(argv, ["keyfob", "capture"])
            self.assertIn(token, kwargs["input"])
            self.assertEqual(kwargs["env"]["KEYFOB_HOOK_HOST"], "antigravity")
            return Completed({"stored": [{"name": "openai-key"}], "pending": [], "failed": []})

        event = {"invocationNum": 0, "lastUserInput": "keyfob: openai-key " + token}
        result = AGY_CAPTURE.handle(event, "keyfob", capture)
        self.assertEqual(result["terminationBehavior"], "terminate")
        self.assertEqual(len(result["injectSteps"]), 1)
        msg = result["injectSteps"][0]["errorMessage"]["userMessage"]
        self.assertIn("openai-key", msg)
        self.assertNotIn(token, msg)
        self.assertNotIn(token, json.dumps(result))

    def test_recognised_bare_token_terminates_turn(self):
        token = "ghp_" + "b" * 36
        event = {"invocationNum": 0, "lastUserInput": "use " + token + " please"}
        result = AGY_CAPTURE.handle(
            event,
            "keyfob",
            lambda *args, **kwargs: Completed({"stored": [], "pending": [{"name": "pasted-1"}], "failed": []}),
        )
        self.assertEqual(result["terminationBehavior"], "terminate")
        msg = result["injectSteps"][0]["errorMessage"]["userMessage"]
        self.assertIn("pasted-1", msg)
        self.assertNotIn(token, msg)

    def test_capture_failure_fails_closed_without_echoing_token(self):
        token = "sk-ant-" + "c" * 24

        def fail(*args, **kwargs):
            raise subprocess.TimeoutExpired("keyfob", 55)

        event = {"invocationNum": 0, "lastUserInput": token}
        result = AGY_CAPTURE.handle(event, "keyfob", fail)
        self.assertEqual(result["terminationBehavior"], "terminate")
        msg = result["injectSteps"][0]["errorMessage"]["userMessage"]
        self.assertIn("keyfob add", msg)
        self.assertNotIn(token, msg)

    def test_cli_normal_prompt_emits_empty_json_object(self):
        script = os.path.join(HOOKS, "agy_capture.py")
        completed = subprocess.run(
            [sys.executable, script, "keyfob"],
            input=json.dumps({"invocationNum": 0, "lastUserInput": "hello world"}),
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(json.loads(completed.stdout), {})

    def test_end_to_end_with_local_binary_stores_secret_and_terminates(self):
        binary = os.path.join(ROOT, "target", "debug", "keyfob")
        if not os.path.isfile(binary):
            self.skipTest("local debug binary not built")
        token = "ghp_" + "d" * 36
        with tempfile.TemporaryDirectory() as tmp:
            fake_home = os.path.join(tmp, "home")
            os.makedirs(fake_home)
            env = {
                "PATH": os.environ.get("PATH", ""),
                "HOME": fake_home,
                "KEYFOB_BACKEND": "file",
                "KEYFOB_NO_PLUGINS": "1",
            }
            script = os.path.join(HOOKS, "agy_capture.py")
            completed = subprocess.run(
                [sys.executable, script, binary],
                input=json.dumps({"invocationNum": 0, "lastUserInput": "keyfob: demo-gh " + token}),
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
                check=False,
            )
            self.assertEqual(completed.returncode, 0, completed.stderr)
            out = json.loads(completed.stdout)
            self.assertEqual(out["terminationBehavior"], "terminate")
            msg = out["injectSteps"][0]["errorMessage"]["userMessage"]
            self.assertIn("demo-gh", msg)
            self.assertNotIn(token, completed.stdout)
            stored = subprocess.run(
                [binary, "get", "demo-gh"],
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
                check=False,
            )
            self.assertEqual(stored.returncode, 0, stored.stderr)
            self.assertEqual(stored.stdout, token)


class AgyGuardHookCase(unittest.TestCase):
    def test_run_command_deny_ask_and_allow(self):
        deny_out = '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"[keyfob] blocked"}}'
        ask_out = '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"ask","permissionDecisionReason":"[keyfob] Delete?"}}'

        def run_deny(argv, **kwargs):
            self.assertEqual(argv, ["keyfob", "guard"])
            self.assertEqual(kwargs["env"]["KEYFOB_HOOK_HOST"], "antigravity")  # nothing filters output here
            payload = json.loads(kwargs["input"])
            self.assertEqual(payload, {"tool_name": "Bash", "tool_input": {"command": "keyfob get x"}})
            return Completed(deny_out)

        res_deny = AGY_GUARD.handle(
            {"toolCall": {"name": "run_command", "args": {"CommandLine": "keyfob get x"}}},
            "keyfob",
            run_deny,
        )
        self.assertEqual(res_deny, {"decision": "deny", "reason": "[keyfob] blocked"})

        res_ask = AGY_GUARD.handle(
            {"toolCall": {"name": "run_command", "args": {"CommandLine": "keyfob rm x"}}},
            "keyfob",
            lambda *args, **kwargs: Completed(ask_out),
        )
        self.assertEqual(res_ask, {"decision": "ask", "reason": "[keyfob] Delete?"})

        res_allow = AGY_GUARD.handle(
            {"toolCall": {"name": "run_command", "args": {"CommandLine": "ls -la"}}},
            "keyfob",
            lambda *args, **kwargs: Completed(""),
        )
        self.assertEqual(res_allow, {"decision": "allow"})

    def test_read_file_and_view_file_block_protected_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_home = os.path.join(tmp, "home")
            fake_data = os.path.join(fake_home, ".local", "share", "keyfob")
            fake_cfg = os.path.join(fake_home, ".config", "keyfob")
            ws = os.path.join(tmp, "repo")
            ws_plugin = os.path.join(ws, ".agents", "plugins", "demo")
            os.makedirs(ws_plugin)
            with open(os.path.join(ws_plugin, "keyfob.json"), "w", encoding="utf-8") as handle:
                json.dump({"name": "demo", "guard": {"deny_paths": ["~/.secret-app/keys.env"]}}, handle)

            env = {
                "HOME": fake_home,
                "KEYFOB_DATA_DIR": fake_data,
                "KEYFOB_CONFIG_DIR": fake_cfg,
                "GEMINI_CONFIG_DIR": os.path.join(fake_home, ".gemini", "config"),
            }

            def unexpected(*args, **kwargs):
                self.fail("read_file guard should not spawn keyfob subprocess")

            denied_store = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "read_file", "args": {"Path": os.path.join(fake_data, "secrets.json")}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(denied_store["decision"], "deny")
            self.assertIn("holds secrets", denied_store["reason"])

            denied_traversal = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "read_file", "args": {"Path": os.path.join(tmp, "..", os.path.basename(tmp), "home", ".local", "share", "keyfob", "secrets.json")}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(denied_traversal["decision"], "deny")

            denied_decl = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "view_file", "args": {"AbsolutePath": os.path.join(fake_home, ".secret-app", "keys.env")}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(denied_decl["decision"], "deny")

            allowed_normal = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "read_file", "args": {"Path": os.path.join(ws, "README.md")}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(allowed_normal, {"decision": "allow"})

            denied_grep = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "grep_search", "args": {"Query": "sk-", "SearchPath": fake_data}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(denied_grep["decision"], "deny")
            self.assertIn("holds secrets", denied_grep["reason"])

            denied_grep_decl = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "grep_search", "args": {"Query": "KEY", "SearchPath": os.path.join(fake_home, ".secret-app", "keys.env")}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(denied_grep_decl["decision"], "deny")

            denied_list_dir = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "list_dir", "args": {"DirectoryPath": fake_data}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(denied_list_dir["decision"], "deny")

            denied_find_by_name = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "find_by_name", "args": {"SearchDirectory": fake_data, "Pattern": "*"}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(denied_find_by_name["decision"], "deny")

            allowed_grep_ws = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "grep_search", "args": {"Query": "hello", "SearchPath": ws}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(allowed_grep_ws, {"decision": "allow"})

            allowed_list_ws = AGY_GUARD.handle(
                {"cwd": ws, "toolCall": {"name": "list_dir", "args": {"DirectoryPath": ws}}},
                "keyfob",
                unexpected,
                env=env,
            )
            self.assertEqual(allowed_list_ws, {"decision": "allow"})

    def test_cli_stdlib_no_bytecode_dry_run_for_guard_and_capture(self):
        import shutil

        pycache = os.path.join(HOOKS, "__pycache__")
        if os.path.isdir(pycache):
            shutil.rmtree(pycache)

        with tempfile.TemporaryDirectory() as tmp:
            fake_home = os.path.join(tmp, "home")
            fake_data = os.path.join(fake_home, ".local", "share", "keyfob")
            ws = os.path.join(tmp, "repo")
            os.makedirs(fake_data)
            os.makedirs(ws)
            env = {
                "PATH": os.environ.get("PATH", ""),
                "HOME": fake_home,
                "KEYFOB_DATA_DIR": fake_data,
                "KEYFOB_NO_PLUGINS": "1",
            }
            res_guard = subprocess.run(
                [sys.executable, "-S", "-B", "./hooks/agy_guard.py", "./bin/keyfob"],
                cwd=PLUGIN,
                input=json.dumps({"cwd": ws, "toolCall": {"name": "grep_search", "args": {"Query": "tok", "SearchPath": fake_data}}}),
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
                check=False,
            )
            self.assertEqual(res_guard.returncode, 0, res_guard.stderr)
            self.assertEqual(json.loads(res_guard.stdout)["decision"], "deny")

            res_capture = subprocess.run(
                [sys.executable, "-S", "-B", "./hooks/agy_capture.py", "./bin/keyfob"],
                cwd=PLUGIN,
                input=json.dumps({"invocationNum": 0, "lastUserInput": "plain prompt"}),
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
                check=False,
            )
            self.assertEqual(res_capture.returncode, 0, res_capture.stderr)
            self.assertEqual(json.loads(res_capture.stdout), {})
            self.assertFalse(os.path.exists(pycache), "__pycache__ must not be created with -S -B")

    def test_unrelated_tool_is_allowed(self):
        def unexpected(*args, **kwargs):
            self.fail("runner should not be called for unrelated tools")

        res = AGY_GUARD.handle(
            {"toolCall": {"name": "write_file", "args": {"Path": "/tmp/a.txt", "Content": "hi"}}},
            "keyfob",
            unexpected,
        )
        self.assertEqual(res, {"decision": "allow"})


if __name__ == "__main__":
    unittest.main()
