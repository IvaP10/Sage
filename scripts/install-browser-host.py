#!/usr/bin/env python3
"""Developer CLI for the same compiled browser registration used by Sage setup."""
import argparse
from pathlib import Path
import platform
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("extension_id", help="Exact ID shown for the installed Sage Browser Companion")
    parser.add_argument("--executable", type=Path, required=True, help="Packaged sage-browser-worker")
    parser.add_argument("--data-dir", type=Path, required=True, help="Exact profile shown by the running Sage app")
    parser.add_argument("--browser", choices=["chrome", "edge", "brave"], default="chrome")
    args = parser.parse_args()
    if platform.system() != "Darwin":
        parser.error("This installer supports macOS only")
    try:
        executable = args.executable.resolve(strict=True)
        result = subprocess.run([str(executable), "--register", "--data-dir", str(args.data_dir),
                                 "--extension-id", args.extension_id, "--browser", args.browser], check=False)
    except OSError as error:
        parser.error(str(error))
    raise SystemExit(result.returncode)


if __name__ == "__main__":
    main()
