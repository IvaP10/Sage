#!/usr/bin/env python3
"""Check build admission with fake compilers; no application is built or replaced."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent


@unittest.skipUnless(os.uname().sysname == "Darwin", "Mac package admission")
class BuildJobTests(unittest.TestCase):
    def run_package(self, jobs=None, reach_swift=False):
        with tempfile.TemporaryDirectory(prefix="sage-build-jobs-") as directory:
            root = Path(directory)
            tools = root / "tools"
            tools.mkdir()
            for name, exit_status in [("cargo", 0 if reach_swift else 99), ("swift", 99)]:
                executable = tools / name
                executable.write_text(
                    '#!/bin/sh\nprintf "%s\\n" "$@" > "$SAGE_TEST_LOG_' + name.upper() + '"\n'
                    + f'exit {exit_status}\n', encoding="utf-8"
                )
                executable.chmod(0o700)
            app = root / "Existing.app"
            app.mkdir()
            sentinel = app / "keep.txt"
            sentinel.write_text("existing build")
            environment = os.environ.copy()
            for key in ["SAGE_MACOS_BUILD_JOBS", "SAGE_NOTARY_PROFILE", "SAGE_BUILD_ID", "CARGO_BUILD_TARGET"]:
                environment.pop(key, None)
            environment.update({
                "SAGE_MACOS_CONFIGURATION": "debug", "SAGE_MACOS_SIGN_IDENTITY": "-",
                "SAGE_BUILD_CACHE_WRAPPER": str(ROOT / "scripts/with-build-cache.sh"),
                "SAGE_BUILD_CACHE_ROOT": str(root / "cache"), "CARGO_TARGET_DIR": str(root / "rust"),
                "SAGE_SWIFT_SCRATCH_PATH": str(root / "swift"), "CARGO_BUILD_JOBS": "32",
                "SAGE_MACOS_APP_DIR": str(app), "SAGE_MACOS_OUTPUT_ROOT": str(root / "output"),
                "SAGE_MACOS_SWIFT_MODULE_CACHE": str(root / "module cache"),
                "SAGE_TEST_LOG_CARGO": str(root / "cargo.log"), "SAGE_TEST_LOG_SWIFT": str(root / "swift.log"),
                "PATH": str(tools) + os.pathsep + environment["PATH"],
            })
            if jobs is not None:
                environment["SAGE_MACOS_BUILD_JOBS"] = jobs
            result = subprocess.run(["sh", str(ROOT / "scripts/package-macos.sh")], env=environment,
                                    capture_output=True, text=True, timeout=10)
            logs = {name: (root / (name + ".log")).read_text().splitlines()
                    if (root / (name + ".log")).exists() else [] for name in ["cargo", "swift"]}
            self.assertEqual(sentinel.read_text(), "existing build")
            return result, logs

    def test_default_and_explicit_jobs_reach_both_compilers(self):
        for value, expected in [(None, "1"), ("2", "2")]:
            result, logs = self.run_package(value, reach_swift=True)
            self.assertEqual(result.returncode, 99, result.stderr)
            for name in ["cargo", "swift"]:
                args = logs[name]
                self.assertEqual(args[args.index("--jobs") + 1], expected)
            args = logs["swift"]
            index = args.index("-module-cache-path")
            self.assertEqual(args[index + 1], "-Xswiftc")
            self.assertTrue(args[index + 2].endswith("module cache"))

    def test_invalid_job_counts_never_start_compilers(self):
        for value in ["0", "65", "-1", "one", "1;exit 0", "9" * 100]:
            result, logs = self.run_package(value)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("SAGE_MACOS_BUILD_JOBS", result.stderr)
            self.assertEqual(logs, {"cargo": [], "swift": []})


if __name__ == "__main__":
    unittest.main()
