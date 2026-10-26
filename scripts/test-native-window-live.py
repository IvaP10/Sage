#!/usr/bin/env python3
"""Check the native window actor with one disposable background app.

This is a component check, not a corpus execution or full Sage IPC benchmark.
The fixture closes on request or a 15 second watchdog.
"""
import argparse
import os
from pathlib import Path
import plistlib
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--sdk", default=os.environ.get("SAGE_MACOS_SDK"))
    parser.add_argument("--module-cache", default=os.environ.get("SAGE_MACOS_SWIFT_MODULE_CACHE"))
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    report = args.report.resolve()
    report.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="sage-native-window-background-") as temporary:
        scratch = Path(temporary)
        runner = scratch / "runner"
        command = ["nice", "-n", "10", "swiftc", "-j", "1", "-swift-version", "6", "-parse-as-library"]
        if args.sdk:
            command.extend(["-sdk", args.sdk])
        if args.module_cache:
            command.extend(["-module-cache-path", args.module_cache])
        command.extend([str(root / "apps/macos/Sources/SageMac/NativeWindowPreparation.swift"),
                        str(root / "scripts/native-window-live.swift"), "-o", str(runner)])
        subprocess.run(command, check=True, timeout=60)
        app = scratch / "Sage Window Fixture.app"
        executable = app / "Contents/MacOS/Fixture"
        executable.parent.mkdir(parents=True)
        fixture_command = command[:command.index(str(root / "apps/macos/Sources/SageMac/NativeWindowPreparation.swift"))]
        fixture_command.remove("-parse-as-library")
        fixture_command.extend([str(root / "scripts/native-window-fixture.swift"), "-o", str(executable)])
        subprocess.run(fixture_command, check=True, timeout=60)
        (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
            "CFBundleIdentifier": "com.ivanpadeliya.sage.disposable-window-fixture",
            "CFBundleName": "Sage Window Fixture", "CFBundleExecutable": "Fixture",
            "CFBundleVersion": "1", "CFBundlePackageType": "APPL",
            "NSHighResolutionCapable": True,
        }))
        subprocess.run(["codesign", "--force", "--sign", "-", str(app)], check=True, capture_output=True, timeout=10)
        result = subprocess.run(["nice", "-n", "10", str(runner), str(executable), str(scratch / "stop"), str(report)],
                                capture_output=True, text=True, timeout=25)
        report.with_suffix(".log").write_text(result.stdout + result.stderr)
        print(result.stdout, end="")
        if result.stderr:
            print(result.stderr, end="")
        return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
