#!/usr/bin/env python3
"""Exercise signing preflight without signing or replacing an application."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parent.parent


class SigningPreflightTests(unittest.TestCase):
    def environment(self, **settings):
        environment = os.environ.copy()
        for name in (
            "SAGE_MACOS_CONFIGURATION", "SAGE_MACOS_SIGN_IDENTITY",
            "SAGE_NOTARY_PROFILE", "SAGE_MACOS_PACKAGE_FORMAT",
        ):
            environment.pop(name, None)
        environment.update(settings)
        return environment

    def check(self, succeeds, **settings):
        result = subprocess.run(
            ["sh", str(ROOT / "scripts/check-macos-signing.sh")],
            env=self.environment(**settings), capture_output=True, text=True,
            timeout=5,
        )
        self.assertEqual(result.returncode == 0, succeeds, result.stderr)
        return result

    def test_release_requires_persistent_identity(self):
        self.check(False)
        for identity in ("", "-", "   ", "\t"):
            self.check(False, SAGE_MACOS_SIGN_IDENTITY=identity)
        self.check(True, SAGE_MACOS_SIGN_IDENTITY="Developer ID Application: Fixture")

    def test_ad_hoc_is_explicit_development_only(self):
        for settings in ({}, {"SAGE_MACOS_SIGN_IDENTITY": "-"}):
            result = self.check(True, SAGE_MACOS_CONFIGURATION="debug", **settings)
            self.assertIn("rebuilding changes its macOS permission identity", result.stderr)
        self.check(False, SAGE_MACOS_CONFIGURATION="unknown")

    def test_notary_profile_never_allows_ad_hoc(self):
        self.check(False, SAGE_MACOS_CONFIGURATION="debug", SAGE_NOTARY_PROFILE="fixture")
        self.check(
            True, SAGE_MACOS_SIGN_IDENTITY="Developer ID Application: Fixture",
            SAGE_NOTARY_PROFILE="fixture",
        )

    @unittest.skipUnless(os.uname().sysname == "Darwin", "Mac package preflight")
    def test_rejected_release_leaves_existing_app_and_skips_build(self):
        with tempfile.TemporaryDirectory(prefix="sage-signing-preflight-") as temporary:
            root = Path(temporary)
            application = root / "Existing.app"
            application.mkdir()
            sentinel = application / "keep.txt"
            sentinel.write_text("existing app", encoding="utf-8")
            tools = root / "tools"
            tools.mkdir()
            cargo = tools / "cargo"
            cargo.write_text('#!/bin/sh\n: > "$SAGE_TEST_BUILD_MARKER"\nexit 99\n', encoding="utf-8")
            cargo.chmod(0o700)
            environment = self.environment(
                SAGE_MACOS_SIGN_IDENTITY="-",
                SAGE_BUILD_CACHE_WRAPPER=str(ROOT / "scripts/with-build-cache.sh"),
                SAGE_MACOS_APP_DIR=str(application),
                SAGE_MACOS_OUTPUT_ROOT=str(root / "output"),
                SAGE_TEST_BUILD_MARKER=str(root / "build-started"),
                PATH=str(tools) + os.pathsep + os.environ["PATH"],
            )
            result = subprocess.run(
                ["sh", str(ROOT / "scripts/package-macos.sh")],
                env=environment, capture_output=True, text=True, timeout=5,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Release packaging requires", result.stderr)
            self.assertFalse((root / "build-started").exists())
            self.assertEqual(sentinel.read_text(encoding="utf-8"), "existing app")
            self.assertFalse((root / "output").exists())


if __name__ == "__main__":
    unittest.main()
