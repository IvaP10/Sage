#!/usr/bin/env python3
"""Run one bounded batch through Sage's local intent or planner route.

Direct intents are compiled and Core-validated before any model request, as in
production. Unmatched requests use the explicitly selected local model. Nothing
is executed and no live app/page/file observations or fallback provider are used.
Each invocation is limited to ten commands, refuses a preloaded Ollama model,
checkpoints after every command, and unloads/verifies the selected model at exit.
"""

from __future__ import annotations

import csv
import argparse
import hashlib
import json
import re
import signal
import shutil
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
COMMAND_FILE = ROOT / "Commands.txt"
PROBE = ROOT / "target/debug/examples/local_model_probe"

HEADER_RE = re.compile(r"^===\s*(.*?)\s*\((\d+)–(\d+)\)\s*===$")
ITEM_RE = re.compile(r"^(\d{3})\.\s+(.+)$")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def read_cases() -> tuple[list[dict[str, object]], dict[str, dict[str, int]]]:
    section = None
    ranges: dict[str, dict[str, int]] = {}
    cases: list[dict[str, object]] = []
    for line_number, raw in enumerate(COMMAND_FILE.read_text().splitlines(), 1):
        line = raw.strip()
        header = HEADER_RE.match(line)
        if header:
            section = header.group(1)
            ranges[section] = {"first": int(header.group(2)), "last": int(header.group(3))}
            continue
        item = ITEM_RE.match(line)
        if item:
            if section is None:
                raise ValueError(f"Numbered item before a section heading at line {line_number}")
            cases.append({"id": int(item.group(1)), "section": section, "prompt": item.group(2)})
    expected = [
        ("BASIC", 1, 100, 100),
        ("MEDIUM", 101, 200, 100),
        ("HARD", 201, 250, 50),
    ]
    if len(cases) != 250 or [case["id"] for case in cases] != list(range(1, 251)):
        raise ValueError("Commands.txt must contain exactly 250 sequential numbered prompts")
    for name, first, last, count in expected:
        selected = [case for case in cases if case["section"] == name]
        if len(selected) != count or ranges.get(name) != {"first": first, "last": last}:
            raise ValueError(f"Unexpected {name} heading/count: {ranges.get(name)}, {len(selected)}")
    return cases, ranges


def extract_response(stdout: str) -> str:
    compiled = re.search(r"^Compiled intent: (.*)$", stdout, re.MULTILINE)
    if compiled:
        return compiled.group(1).strip()
    marker = re.search(r"done_reason=[^\n]*\n", stdout)
    if marker is None:
        return ""
    response_start = marker.end()
    ends = [
        match.start()
        for pattern in (r"\nParsed model turn:", r"\nError:")
        if (match := re.search(pattern, stdout[response_start:])) is not None
    ]
    response_end = response_start + min(ends) if ends else len(stdout)
    return stdout[response_start:response_end].strip()


def extract_effective_response(stdout: str, raw_response: str) -> str:
    effective = re.search(r"^effective_response_json=(.*)$", stdout, re.MULTILINE)
    return effective.group(1).strip() if effective else raw_response


def make_row(case: dict[str, object], process: subprocess.CompletedProcess[str] | None,
             wall_ms: int, model: str, timeout_seconds: int,
             timeout: bool = False) -> dict[str, object]:
    stdout = process.stdout if process else ""
    stderr = process.stderr if process else ""
    route_match = re.search(r"^route=([a-z_]+)", stdout, re.MULTILINE)
    route = route_match.group(1) if route_match else "unreported"
    metadata = re.search(
        r"elapsed_ms=(\d+) prompt_tokens=(\S+) output_tokens=(\S+) done_reason=(\S+)",
        stdout,
    )
    parsed_output = "Parsed model turn:" in stdout or "Compiled intent:" in stdout
    parsed = parsed_output and process is not None and process.returncode == 0
    error = ""
    if timeout:
        error = f"timeout after {timeout_seconds}s"
    elif process is not None and process.returncode != 0:
        error = (stderr.strip() or stdout.split("\nError:")[-1].strip())[-2000:]
    elif not parsed:
        error = "probe did not report a parsed turn"
    raw_response = extract_response(stdout)
    return {
        "id": case["id"],
        "section": case["section"],
        "prompt": case["prompt"],
        "model_id": model,
        "route": route,
        "parse_status": "valid" if parsed else "failure",
        "return_code": process.returncode if process else None,
        "model_elapsed_ms": int(metadata.group(1)) if metadata else None,
        "wall_elapsed_ms": wall_ms,
        "prompt_tokens": metadata.group(2) if metadata else "",
        "output_tokens": metadata.group(3) if metadata else "",
        "done_reason": metadata.group(4) if metadata else "",
        "raw_model_response": raw_response,
        "model_response": extract_effective_response(stdout, raw_response),
        "parsed_turn": next((line for line in stdout.splitlines()
                              if line.startswith(("Parsed model turn:", "Compiled intent:"))), ""),
        "error": error,
        "semantic_verdict": "",
        "semantic_notes": "",
    }


def write_csv(path: Path, rows: list[dict[str, object]]) -> None:
    fields = list(rows[0]) if rows else []
    with path.open("w", newline="", encoding="utf-8") as stream:
        writer = csv.DictWriter(stream, fieldnames=fields)
        writer.writeheader()
        writer.writerows(rows)


def metrics(rows: list[dict[str, object]]) -> dict[str, object]:
    parsed = [row for row in rows if row["parse_status"] == "valid"]
    direct = [row for row in rows if row["route"] == "deterministic_intent"]
    partial_intent = [row for row in rows if row["route"] == "deterministic_partial_intent"]
    model_rows = [row for row in rows if row["route"] == "local_model"]
    latencies = sorted(row["model_elapsed_ms"] for row in rows if isinstance(row["model_elapsed_ms"], int))
    def percentile(fraction: float) -> int | None:
        if not latencies:
            return None
        return latencies[min(len(latencies) - 1, round((len(latencies) - 1) * fraction))]
    return {
        "attempted": len(rows),
        "structurally_valid": len(parsed),
        "structural_failures": len(rows) - len(parsed),
        "structural_success_rate_percent": round(len(parsed) * 100 / len(rows), 2) if rows else 0,
        "structural_failure_rate_percent": round((len(rows) - len(parsed)) * 100 / len(rows), 2) if rows else 0,
        "deterministic_intent_compiled": len(direct),
        "deterministic_partial_intent_compiled": len(partial_intent),
        "local_model_attempted": len(model_rows),
        "local_model_structurally_valid": sum(row["parse_status"] == "valid" for row in model_rows),
        "local_model_structural_failures": sum(row["parse_status"] != "valid" for row in model_rows),
        "actions_executed": 0,
        "semantic_verdicts_pending": sum(not row["semantic_verdict"] for row in rows),
        "mean_model_elapsed_ms": round(sum(latencies) / len(latencies), 1) if latencies else None,
        "p50_model_elapsed_ms": percentile(0.50),
        "p95_model_elapsed_ms": percentile(0.95),
    }


def ollama_models() -> list[str]:
    if shutil.which("ollama") is None:
        raise RuntimeError("Ollama CLI is unavailable; refusing to start an unmonitored model batch")
    result = subprocess.run(["ollama", "ps"], capture_output=True, text=True, timeout=5, check=False)
    if result.returncode != 0:
        raise RuntimeError(f"Could not inspect running Ollama models: {result.stderr.strip()}")
    lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    return [line.split()[0] for line in lines[1:] if line.split()]


def unload_model(model: str) -> None:
    stopped = subprocess.run(["ollama", "stop", model], capture_output=True, text=True, timeout=15, check=False)
    still_running = model in ollama_models()
    if stopped.returncode != 0 or still_running:
        detail = stopped.stderr.strip() or stopped.stdout.strip() or "model still appears in `ollama ps`"
        raise RuntimeError(f"Could not verify that {model} unloaded: {detail}")


def main() -> int:
    def cooperative_stop(_signum: int, _frame: object) -> None:
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, cooperative_stop)
    if hasattr(signal, "SIGHUP"):
        signal.signal(signal.SIGHUP, cooperative_stop)
    parser = argparse.ArgumentParser(description="Run one bounded Sage command-evaluation batch; never runs all 250 at once.")
    parser.add_argument("--start-id", type=int, required=True, help="First command number, from 1 through 250")
    parser.add_argument("--count", type=int, required=True, help="Batch size, from 1 through 10")
    parser.add_argument("--model", required=True, help="Exact installed Ollama model tag to evaluate")
    parser.add_argument("--output-dir", type=Path, required=True, help="New, empty run directory; existing evidence is never overwritten")
    parser.add_argument("--cooldown-seconds", type=float, default=2.0, help="Pause after each local model request (default: 2 seconds)")
    parser.add_argument("--timeout-seconds", type=int, default=30, help="Per-request deadline, from 5 through 60 seconds")
    args = parser.parse_args()

    if not PROBE.is_file():
        raise SystemExit(f"Probe executable not found: {PROBE}")
    if not 1 <= args.count <= 10:
        raise SystemExit("Batch size must be between 1 and 10 to keep local inference bounded")
    if not 1 <= args.start_id <= 250 or args.start_id + args.count - 1 > 250:
        raise SystemExit("The selected batch must fit within command IDs 1–250")
    if not 5 <= args.timeout_seconds <= 60:
        raise SystemExit("Per-request timeout must be between 5 and 60 seconds")
    if not 0 <= args.cooldown_seconds <= 30:
        raise SystemExit("Cooldown must be between 0 and 30 seconds")
    output = args.output_dir.expanduser().resolve()
    if output.exists():
        raise SystemExit(f"Output path already exists; refusing to overwrite evidence: {output}")

    active = ollama_models()
    if active:
        raise SystemExit(f"Ollama already has a model loaded ({', '.join(active)}); refusing to interfere with it")

    cases, ranges = read_cases()
    cases = cases[args.start_id - 1:args.start_id + args.count - 1]
    output.mkdir(parents=True)
    started = datetime.now(timezone.utc).isoformat()
    (output / "commands.sha256").write_text(sha256(COMMAND_FILE) + "  Commands.txt\n", encoding="utf-8")
    (output / "probe.sha256").write_text(sha256(PROBE) + "  local_model_probe\n", encoding="utf-8")
    manifest = {
        "started_at_utc": started,
        "command_file": str(COMMAND_FILE),
        "command_file_sha256": sha256(COMMAND_FILE),
        "headings": ranges,
        "model_id": args.model,
        "model_route": "Ollama loopback /api/chat via sage_core::openai_provider::OpenAIResponsesProvider",
        "probe": str(PROBE),
        "probe_sha256": sha256(PROBE),
        "execution_scope": "production-order complete or partial deterministic intent compilation, or local planner inference and Core validation only; no actions, live app/page inspection, account data, or fallback provider",
        "intent_compiler_source": "sage_core::intent::compile and native_playback_request, called before model inference as in engine.rs",
        "planner_guidance_source": "sage_core::context::planner_constraints, shared with production context::build_context",
        "synthetic_context": {
            "remaining_steps": 8,
            "interaction_mode": "assist",
            "browser_paired": True,
            "paired_page_observed": False,
            "authorized_file_roots": [],
            "conversation_history": [],
            "personalization_hints": {"interaction_mode": "assist"},
        },
        "timeout_seconds_per_case": args.timeout_seconds,
        "batch": {"first_id": args.start_id, "last_id": args.start_id + args.count - 1, "size": args.count},
        "resource_limits": {
            "max_commands_per_invocation": 10,
            "requests_are_sequential": True,
            "cooldown_seconds_after_local_model_request": args.cooldown_seconds,
            "refuses_preloaded_ollama_models": True,
            "stops_and_verifies_model_unloaded_after_batch": True,
        },
        "case_order": "one bounded batch in Commands.txt order; direct intents skip model inference, unmatched requests use one local model request",
    }
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    jsonl = output / "combined.jsonl"
    jsonl.write_text("", encoding="utf-8")
    rows: list[dict[str, object]] = []
    try:
        for index, case in enumerate(cases, 1):
            begin = time.monotonic()
            try:
                process = subprocess.run(
                    [str(PROBE), str(case["prompt"]), args.model],
                    cwd=ROOT,
                    capture_output=True,
                    text=True,
                    timeout=args.timeout_seconds,
                    check=False,
                )
                row = make_row(case, process, round((time.monotonic() - begin) * 1000), args.model, args.timeout_seconds)
            except subprocess.TimeoutExpired as exc:
                process = subprocess.CompletedProcess([], 124, exc.stdout or "", exc.stderr or "")
                row = make_row(case, process, round((time.monotonic() - begin) * 1000), args.model, args.timeout_seconds, timeout=True)
            rows.append(row)
            with jsonl.open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(row, ensure_ascii=False) + "\n")
                stream.flush()
            write_csv(output / "combined.csv", rows)
            sectioned = {name: [row for row in rows if row["section"] == name] for name in ranges}
            for name, selected in sectioned.items():
                if selected:
                    write_csv(output / f"{name.lower()}.csv", selected)
            partial_metrics = {name.lower(): metrics(selected) for name, selected in sectioned.items() if selected}
            partial_metrics["combined"] = metrics(rows)
            partial_metrics["run_complete"] = index == len(cases)
            partial_metrics["batch"] = {"first_id": args.start_id, "last_id": args.start_id + len(rows) - 1}
            (output / "metrics.json").write_text(json.dumps(partial_metrics, indent=2) + "\n", encoding="utf-8")
            print(
                f"[{index:02d}/{len(cases):02d}] {case['section']} {case['id']:03d} "
                f"{row['parse_status']} model_ms={row['model_elapsed_ms']} wall_ms={row['wall_elapsed_ms']}",
                flush=True,
            )
            if row["route"] == "local_model" and index < len(cases):
                time.sleep(args.cooldown_seconds)
    except KeyboardInterrupt:
        print("Batch interrupted; completed rows remain checkpointed.", file=sys.stderr, flush=True)
        return 130
    finally:
        try:
            if args.model in ollama_models():
                unload_model(args.model)
        except Exception as error:
            print(f"WARNING: model unload could not be verified: {error}", file=sys.stderr, flush=True)

    print(f"Batch complete; results saved to {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
