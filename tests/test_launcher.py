import os
import re
import shutil
import subprocess
import tempfile
import unittest


ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LAUNCHER = os.path.join(ROOT, "plugins", "keyfob", "bin", "keyfob")
SHELLS = [s for s in (["dash"], ["bash"], ["bash", "--posix"]) if shutil.which(s[0])]
OFFLINE = "echo 'curl: (6) Could not resolve host' >&2; exit 6"
BAD_CHECKSUM = 'while [ "$1" != -o ]; do shift; done; echo junk >"$2"'
# a release whose binary lists what the launcher left in the temp folder
RELEASE = r"""while [ "$1" != -o ]; do shift; done
case "$2" in
*.sha256) { sha256sum 2>/dev/null || shasum -a 256; } <"${2%.sha256}.tar.gz" >"$2" ;;
*)
    printf '#!/bin/sh\nls -d "$TMPDIR"/tmp.* 2>/dev/null\necho "ran $1"\n' >"${2%/*}/keyfob"
    tar -czf "$2" -C "${2%/*}" keyfob ;;
esac"""
# between two folders mv may copy, and another launcher would then see half a binary
RENAME_ONLY = r"""if [ "$1" = -f ]; then shift; fi
case "$2" in */bin/*/keyfob) if [ "${1%/*}" != "${2%/*}" ]; then echo "not a rename" >&2; exit 1; fi ;; esac
exec /bin/mv "$1" "$2" """


class LauncherWithoutBinaryCase(unittest.TestCase):
    def launch(self, shell, sub, unset=(), cached=None, **fakes):
        """Run a copy outside the checkout, with an empty cache and stand-ins for the named commands."""
        with tempfile.TemporaryDirectory() as tmp:
            if cached is not None:
                with open(LAUNCHER, encoding="utf-8") as handle:
                    version = re.search(r"(?m)^VERSION=(\S+)", handle.read()).group(1)
                folder = os.path.join(tmp, "keyfob", "bin", version)
                os.makedirs(folder)
                with open(os.path.join(folder, "keyfob"), "w", encoding="utf-8") as handle:
                    handle.write(cached)
                os.chmod(handle.name, 0o755)
            for name, body in fakes.items():
                path = os.path.join(tmp, name)
                with open(path, "w", encoding="utf-8") as handle:
                    handle.write("#!/bin/sh\n%s\n" % body)
                os.chmod(path, 0o755)
            launcher = shutil.copy(LAUNCHER, os.path.join(tmp, "launcher"))
            env = {"PATH": tmp + os.pathsep + os.environ["PATH"], "HOME": tmp, "XDG_CACHE_HOME": tmp, "TMPDIR": tmp}
            env = {k: v for k, v in env.items() if k not in unset}
            return subprocess.run(shell + [launcher, sub], env=env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, universal_newlines=True)

    def test_guard_lets_the_call_through_and_other_commands_fail(self):
        for shell in SHELLS:
            for fakes in ({"curl": OFFLINE}, {"curl": BAD_CHECKSUM}, {"uname": "echo Plan9"}):
                with self.subTest(shell=shell, fakes=fakes):
                    guard = self.launch(shell, "guard", **fakes)
                    self.assertEqual(guard.returncode, 1, guard.stderr)  # 2 would block the tool call
                    self.assertEqual(len(guard.stderr.splitlines()), 1, guard.stderr)
                    self.assertEqual(self.launch(shell, "ls", **fakes).returncode, 2)

    def test_guard_without_a_home_lets_the_call_through(self):
        for shell in SHELLS:
            with self.subTest(shell=shell):
                guard = self.launch(shell, "guard", unset=("HOME", "XDG_CACHE_HOME"), curl=OFFLINE)
                self.assertEqual(guard.returncode, 1, guard.stderr)
                self.assertIn("HOME is not set", guard.stderr)

    def test_the_binary_is_renamed_into_place_and_no_temp_folder_stays(self):
        for shell in SHELLS:
            with self.subTest(shell=shell):
                done = self.launch(shell, "guard", curl=RELEASE, mv=RENAME_ONLY)
                self.assertEqual((done.returncode, done.stdout), (0, "ran guard\n"), done.stderr)

    def test_an_empty_cached_binary_is_fetched_again(self):
        for shell in SHELLS:
            with self.subTest(shell=shell):
                self.assertEqual(self.launch(shell, "guard", cached="", curl=RELEASE).stdout, "ran guard\n")
                self.assertEqual(self.launch(shell, "guard", cached="#!/bin/sh\necho kept\n", curl=OFFLINE).stdout, "kept\n")


if __name__ == "__main__":
    unittest.main()
