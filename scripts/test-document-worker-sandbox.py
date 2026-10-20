#!/usr/bin/env python3
"""Exercise document parsing and resource guards in a real signed Mac sandbox."""
from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import struct
import subprocess
import tempfile
import time
import zipfile

ROOT = Path(__file__).resolve().parents[1]


def fixture() -> bytes:
    stream = io.BytesIO()
    with zipfile.ZipFile(stream, "w", zipfile.ZIP_DEFLATED) as archive:
        archive.writestr("[Content_Types].xml", (
            '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
            '<Override PartName="/word/document.xml" '
            'ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>'
            "</Types>"
        ))
        archive.writestr("word/document.xml", (
            '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
            "<w:body><w:p><w:r><w:t>Sage packaged worker fixture.</w:t></w:r></w:p>"
            "</w:body></w:document>"
        ))
    return stream.getvalue()


def packet(source: bytes, nonce: bytes, format_code: int = 1) -> bytes:
    return (
        b"SAGEDOC1" + nonce + bytes([format_code]) + struct.pack(">I", len(source))
        + hashlib.sha256(source).digest() + source
    )


def invoke(worker: Path, source: bytes = b"", arguments: tuple[str, ...] = ()) -> subprocess.CompletedProcess:
    return subprocess.run(
        [str(worker), *arguments], input=source, capture_output=True,
        cwd="/", env={}, timeout=20, check=False,
    )


def response(result: subprocess.CompletedProcess, nonce: bytes) -> tuple[int, bytes]:
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    raw = result.stdout
    assert len(raw) >= 45 and raw[:8] == b"SAGEDOR1" and raw[8:40] == nonce
    assert len(raw) == 45 + struct.unpack(">I", raw[41:45])[0]
    return raw[40], raw[45:]


def run(worker: Path) -> dict:
    if os.uname().sysname != "Darwin":
        raise RuntimeError("This check requires macOS")
    with tempfile.TemporaryDirectory(prefix="sage-document-sandbox-") as directory:
        root = Path(directory)
        read = root / "read.txt"
        read.write_text("public canary for sandbox validation")
        with socket.socket() as server:
            server.bind(("127.0.0.1", 0))
            server.listen(4)
            arguments = (
                "--sandbox-probe", str(read), str(root / "write.txt"),
                f"127.0.0.1:{server.getsockname()[1]}",
            )
            control_result = invoke(worker, arguments=arguments)
            assert control_result.returncode == 0, control_result.stderr.decode(errors="replace")
            control = json.loads(control_result.stdout)
            assert control == {
                "read": "allowed", "write": "allowed", "network": "allowed",
                "subprocess": "denied", "heap_budget": "denied", "virtual_growth": "denied",
            }, control

            app = root / "SageDocumentWorker.app"
            contents = app / "Contents"
            binary = contents / "MacOS/sage-document-worker"
            binary.parent.mkdir(parents=True)
            shutil.copyfile(worker, binary)
            binary.chmod(0o755)
            shutil.copyfile(ROOT / "apps/macos/SageDocumentWorker-Info.plist", contents / "Info.plist")
            subprocess.run([
                "codesign", "--force", "--sign", "-", "--entitlements",
                # Packaging uses the same minimal entitlement for both workers.
                str(ROOT / "apps/macos/SageInferenceWorker.entitlements"), str(app),
            ], check=True, capture_output=True)
            subprocess.run(["codesign", "--verify", "--deep", "--strict", str(app)], check=True, capture_output=True)
            confined_result = invoke(binary, arguments=arguments)
            assert confined_result.returncode == 0, confined_result.stderr.decode(errors="replace")
            confined = json.loads(confined_result.stdout)
            assert confined == dict.fromkeys(control, "denied"), confined

        source = fixture()
        nonce = secrets.token_bytes(32)
        request = packet(source, nonce)
        start = time.monotonic()
        status, payload = response(invoke(binary, request), nonce)
        elapsed = time.monotonic() - start
        extraction = json.loads(payload)
        assert status == 0 and extraction["source_sha256"] == hashlib.sha256(source).hexdigest()
        assert extraction["format"] == "docx" and extraction["complete"] is True
        assert extraction["sections"] == [{"location": "paragraph:1", "text": "Sage packaged worker fixture."}]
        rejected = {}
        requests = {
            "digest_mismatch": request[:45] + bytes(32) + request[77:],
            "trailing_bytes": request + b"x",
            "unknown_format": packet(source, nonce, 255),
            "oversized_source": b"SAGEDOC1" + nonce + b"\x01" + struct.pack(">I", 16 * 1024 * 1024 + 1),
        }
        for name, malformed in requests.items():
            result = invoke(binary, malformed)
            assert result.returncode != 0 and not result.stdout, name
            rejected[name] = "rejected"
        bad_status, _ = response(invoke(binary, packet(b"not an Office ZIP", nonce)), nonce)
        assert bad_status == 1
        rejected["malformed_document"] = "rejected"
        return {
            "unconfined": control, "sandboxed": confined,
            "docx_round_trip": "passed", "docx_process_seconds": round(elapsed, 6),
            "invalid_requests": rejected,
        }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help="An already built sandbox-probe executable")
    arguments = parser.parse_args()
    if arguments.worker is None:
        environment = dict(os.environ)
        environment.setdefault("CARGO_INCREMENTAL", "0")
        environment.setdefault("CARGO_PROFILE_DEV_DEBUG", "line-tables-only")
        build = subprocess.run([
            str(ROOT / "scripts/with-build-cache.sh"), "cargo", "build", "--locked",
            "-p", "sage-document-worker", "--features", "sandbox-probe",
            "--message-format=json-render-diagnostics",
        ], cwd=ROOT, env=environment, stdout=subprocess.PIPE, text=True, check=True)
        artifacts = [
            item for line in build.stdout.splitlines()
            if (item := json.loads(line)).get("reason") == "compiler-artifact"
            and item.get("target", {}).get("name") == "sage-document-worker"
            and item.get("executable")
            and "sandbox-probe" in item.get("features", [])
        ]
        if len(artifacts) != 1:
            raise RuntimeError("Cargo did not identify exactly one document probe executable")
        worker = Path(artifacts[0]["executable"])
    else:
        worker = arguments.worker
    print(json.dumps(run(worker.resolve(strict=True)), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
