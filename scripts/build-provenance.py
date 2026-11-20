#!/usr/bin/env python3
"""Fingerprint runtime sources and record the binaries of one finished package."""
import argparse
import hashlib
import json
from pathlib import Path
import plistlib
import subprocess


def runtime_sources(root):
    files = {root / "Cargo.toml", root / "Cargo.lock", root / "apps/macos/Package.swift"}
    for directory in ["crates", "proto", "apps/macos/Sources", "apps/ios/Bridge", "apps/ios/Sources",
                      "apps/ios/Resources", "apps/ios/SageCompanion.xcodeproj", "integrations/browser", "assets"]:
        files.update(path for path in (root / directory).rglob("*") if path.is_file())
    files.update(path for path in (root / "apps/macos").glob("*") if path.suffix in [".plist", ".entitlements"])
    files.update(root / "apps" / "ios" / name for name in ["build-rust.sh", "Companion.xcconfig"])
    files.update(root / "scripts" / name for name in ["package-macos.sh", "check-macos-signing.sh", "with-build-cache.sh", "install-browser-host.py", "build-provenance.py"])
    return sorted(path for path in files if path.is_file()
                  and not {"__pycache__", "xcuserdata"}.intersection(path.parts)
                  and path.name != ".DS_Store")


def fingerprint(root):
    digest = hashlib.sha256()
    for path in runtime_sources(root):
        relative = str(path.relative_to(root)).encode()
        digest.update(len(relative).to_bytes(8, "big"))
        digest.update(relative)
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-id", action="store_true")
    parser.add_argument("--package", type=Path)
    parser.add_argument("--expected-source-id")
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    source = fingerprint(root)
    if args.expected_source_id and args.expected_source_id != source:
        parser.error("Runtime source changed during packaging; build again from one source state")
    if args.source_id:
        print(source)
        return
    if not args.package:
        parser.error("Specify --source-id or --package")
    package = args.package.resolve(strict=True)
    info_plist = package / "Contents" / "Info.plist"
    try:
        with info_plist.open("rb") as stream:
            package_source = plistlib.load(stream).get("SageCoreBuildIdentifier")
    except (OSError, plistlib.InvalidFileException) as error:
        parser.error(f"Could not read the package's embedded build identifier: {error}")
    if not isinstance(package_source, str) or len(package_source) != 64:
        parser.error("Package has no valid embedded SageCoreBuildIdentifier")
    if args.expected_source_id and package_source != args.expected_source_id:
        parser.error("Package does not embed the expected runtime source ID")
    binaries = sorted(path for path in (package / "Contents").rglob("*") if path.is_file()
                      and (path.parent.name == "MacOS" or path.name in ["sage-core", "sage-browser-worker"]))
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    dirty = bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=root))
    print(json.dumps({"source_id": package_source, "checkout_source_id": source,
                      "matches_current_source": package_source == source,
                      "commit": commit, "dirty": dirty,
                      "application": str(package), "binaries": {
                          str(path.relative_to(package)): hashlib.sha256(path.read_bytes()).hexdigest()
                          for path in binaries}}, indent=2))


if __name__ == "__main__":
    main()
