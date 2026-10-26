#!/usr/bin/env python3
"""Report the current plain command corpus without conflating model plans and effects.

Only explicitly supplied evidence is accepted, and its hash/order must match
Commands.txt. Historical corpora and fixed command counts are not supported.
"""
import argparse
from collections import Counter
from datetime import datetime, timedelta, timezone
from decimal import Decimal, InvalidOperation
import hashlib
import json
import math
from pathlib import Path
import re

LIMIT_US = 500_000


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_json(path):
    return json.loads(path.read_text())


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n")


def percent(numerator, denominator):
    return 100.0 * numerator / denominator if denominator else None


def quantile(values, fraction):
    return sorted(values)[max(0, math.ceil(len(values) * fraction) - 1)] if values else None


def numeric_latency(value):
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def verify_direct_answer(row):
    """An independent, deliberately narrow oracle; never calls Sage's parser."""
    if row.get("status") != "answered" or row.get("actions_created") != 0 or row.get("tool_results_created") != 0:
        return False
    command = row["command"].strip().rstrip("?.!").lower()
    answer = row.get("answer") or ""
    date_question = re.fullmatch(r"(?:what(?:'s| is) (?:today's|the current) date|what date is it(?: today)?|(?:tell me|show) (?:today's|(?:the )?current) date)", command)
    time_question = re.fullmatch(r"(?:what time is it(?: right now)?|what(?:'s| is) the current time|tell me the current time)", command)
    if date_question or time_question:
        before, after = (datetime.fromisoformat(row[key]) for key in ("clock_before", "clock_after"))
        if before.tzinfo is None or after.tzinfo is None or not 0 <= (after - before).total_seconds() <= 15:
            return False
        instant = before.replace(microsecond=0)
        while instant <= after:
            offset = instant.strftime("%z")
            expected = (instant.strftime("Today is %A, %Y-%m-%d.") if date_question else
                        instant.strftime("It is %H:%M:%S local time (UTC offset ") + offset[:3] + ":" + offset[3:] + ").")
            if answer == expected:
                return True
            instant += timedelta(seconds=1)
        return False
    expression = re.fullmatch(r"what(?:'s| is) (-?\d+(?:\.\d+)?) (times|\*|plus|\+|minus|-|divided by|/) (-?\d+(?:\.\d+)?)", command)
    result = re.fullmatch(r"The result is (-?\d+(?:\.\d+)?)\.", answer)
    if expression is None or result is None:
        return False
    try:
        left, right, observed = Decimal(expression[1]), Decimal(expression[3]), Decimal(result[1])
        operator = expression[2]
        if operator in ("times", "*"):
            expected = left * right
        elif operator in ("plus", "+"):
            expected = left + right
        elif operator in ("minus", "-"):
            expected = left - right
        else:
            if right == 0:
                return False
            expected = left / right
        return abs(observed - expected) <= Decimal("0.0000000001")
    except InvalidOperation:
        return False


def corpus_rows(source):
    rows = []
    for source_line, raw in enumerate(source.lstrip("\ufeff").splitlines(), 1):
        command = raw.strip()
        if not command:
            continue
        require(not command.startswith("===") and not re.match(r"^\d+\.(?:\s|$)", command),
                f"Retired corpus format on line {source_line}; use the current plain command file")
        rows.append({"number": len(rows) + 1, "source_line": source_line,
                     "section": "COMMANDS", "command": command})
    require(bool(rows), "No commands found")
    return rows


def execution_rows(corpus, live):
    known = {row["number"]: row for row in corpus}
    measured = {}
    for row in live["corpus_rows"]:
        number = row["number"]
        require(number in known and number not in measured, "Unknown or duplicate live command number")
        require(all(row[key] == known[number][key] for key in ("section", "command")), "Live command differs from the corpus")
        require(isinstance(row.get("verified"), bool), "Missing boolean verification result")
        require(not row["verified"] or row.get("status") in ("succeeded", "answered"), "Inconsistent verified task status")
        require(not row["verified"] or numeric_latency(row.get("total_us")), "Verified result lacks a measured duration")
        measured[number] = row
    result = []
    for command in corpus:
        row = measured.get(command["number"])
        verified = row is not None and row["verified"]
        latency = row.get("total_us") if row else None
        status = "not_run" if row is None else "passed" if verified else "failed"
        latency_status = "not_measured" if not numeric_latency(latency) else "passed" if latency < LIMIT_US else "failed"
        result.append({
            **command, "execution_status": status, "verified": verified,
            "total_us": latency, "submit_to_approval_us": row.get("submit_to_approval_us") if row else None,
            "approval_to_terminal_us": row.get("approval_to_terminal_us") if row else None,
            "latency_status": latency_status,
            "verified_under_500ms": verified and latency_status == "passed",
            "response": row.get("answer", "") if row else "",
            "source_evidence": row.get("source_evidence", "") if row else "",
            "measured_stage": row.get("measured_stage", "") if row else "",
            "issue": (row.get("error", "") if row else "No original-command live execution evidence"),
        })
    return result


def execution_metrics(section, rows, stage):
    attempted = [row for row in rows if row["execution_status"] != "not_run"]
    passed = [row for row in attempted if row["verified"]]
    measured = [row["total_us"] for row in attempted if numeric_latency(row["total_us"])]
    fast = sum(row["verified_under_500ms"] for row in rows)
    return {
        "section": section, "total_commands": len(rows), "attempted": len(attempted),
        "succeeded": len(passed), "failed": len(attempted) - len(passed), "not_run": len(rows) - len(attempted),
        "success_rate_among_attempted_percent": percent(len(passed), len(attempted)),
        "failure_rate_among_attempted_percent": percent(len(attempted) - len(passed), len(attempted)),
        "execution_coverage_percent": percent(len(attempted), len(rows)),
        "whole_section_accuracy_percent": percent(len(passed), len(rows)) if len(attempted) == len(rows) else None,
        "latency_p50_us": quantile(measured, .50), "latency_p95_us": quantile(measured, .95),
        "latency_max_us": max(measured) if measured else None,
        "under_500ms_count": fast, "at_or_above_500ms_count": sum(v >= LIMIT_US for v in measured),
        "latency_unmeasured_attempts": len(attempted) - len(measured),
        "verified_under_500ms_rate_among_attempted_percent": percent(fast, len(attempted)),
        "verified_under_500ms_coverage_percent": percent(fast, len(rows)),
        "all_commands_verified_under_500ms": fast == len(rows) and bool(rows),
        "latency_limit_us": LIMIT_US, "latency_comparison": "strictly_less_than",
        "model_calls": 0, "human_approval_time_included": False,
        "app_ui_or_ipc_included": False, "profile_startup_included": False, "measured_stage": stage,
    }


def window_metrics(report):
    rows = []
    for index, row in enumerate(report["measurements"], 1):
        require(numeric_latency(row.get("totalUS")), "Missing native-window duration")
        verified = row["observedMinimized"] == row["expectedMinimized"]
        rows.append({"request": index, "operation": row["operation"], "state_change_attempted": row["attempted"],
                     "verified": verified, "total_us": row["totalUS"], "prepare_us": row["prepareUS"],
                     "refresh_us": row["refreshUS"], "execute_us": row["executeUS"], "verify_us": row["verifyUS"],
                     "verified_under_500ms": verified and row["totalUS"] < LIMIT_US})
    changed = [row for row in rows if row["state_change_attempted"]]
    return rows, {
        "corpus_commands_executed": report["corpusCommandsExecuted"], "requests_dispatched": report["requestsDispatched"],
        "verified_count": sum(row["verified"] for row in rows), "unverified_count": report["requestsDispatched"] - sum(row["verified"] for row in rows),
        "verified_under_500ms_count": sum(row["verified_under_500ms"] for row in rows),
        "state_change_attempt_count": report["writesAttempted"],
        "state_changes_verified_under_500ms_count": sum(row["verified_under_500ms"] for row in changed),
        "state_change_latency_max_us": max((row["total_us"] for row in changed), default=None),
        "state_change_latency_min_us": min((row["total_us"] for row in changed), default=None),
        "latency_limit_us": LIMIT_US, "foreground_unchanged": report["foregroundUnchanged"],
        "fixture_stopped": report["fixtureStopped"], "measured_stage": report["measuredStage"],
        "source": "native_window_live.json",
    }


def check_order(actual, expected, partial=False):
    require(len(actual) <= len(expected) if partial else len(actual) == len(expected),
            "Evidence row count differs from corpus")
    for row, case in zip(actual, expected):
        require(int(row["number"]) == case["number"] and row.get("command", case["command"]) == case["command"]
                and int(row["source_line"]) == case["source_line"], "Evidence differs from source order")


def aggregate(command_file, directory, model_dir=None, routing_dir=None, audio_file=None,
              answers_file=None, window_file=None):
    source = command_file.read_bytes()
    digest = hashlib.sha256(source).hexdigest()
    corpus = corpus_rows(source.decode())
    model_rows, live_rows = [], []
    routing = None
    model_identity = None
    if model_dir:
        manifest = read_json(model_dir / "manifest.json")
        model_identity = manifest["identity"]
        require(model_identity["command_file_sha256"] == digest, "Model corpus hash mismatch")
        require(model_identity["mode"] == "model_only", "Routing is not model evaluation")
        model_rows = [json.loads(line) for line in (model_dir / "results.jsonl").read_text().splitlines()]
        check_order(model_rows, corpus, partial=True)
        require(all(row["model_called"] is True for row in model_rows), "A model row bypassed the model")
    if routing_dir:
        manifest = read_json(routing_dir / "manifest.json")
        require(manifest["command_file_sha256"] == digest, "Routing corpus hash mismatch")
        routing = read_json(routing_dir / "metrics.json")
        require(routing["total_commands"] == len(corpus), "Routing count differs from corpus")
    audio_restored = None
    if audio_file:
        audio = read_json(audio_file)
        require(audio["corpus_sha256"] == digest and audio["model_calls"] == 0,
                "Audio evidence corpus hash or model count mismatch")
        audio_restored = audio["starting_state_restored"]
        live_rows.extend({**row, "source_evidence": str(audio_file), "measured_stage": audio["corpus_stage"]}
                         for row in audio["corpus_rows"])
    if answers_file:
        answers = read_json(answers_file)
        require(answers["corpus_sha256"] == digest and answers["model_calls"] == 0,
                "Answer evidence corpus hash or model count mismatch")
        for row in answers["corpus_rows"]:
            verified = verify_direct_answer(row)
            live_rows.append({**row, "verified": verified,
                              "error": "" if verified else row.get("error") or "Independent answer verification failed",
                              "source_evidence": str(answers_file), "measured_stage": answers["measured_stage"]})
    rows = execution_rows(corpus, {"corpus_rows": live_rows})
    stage = "Original commands in isolated Core profiles; includes hardware readback or independently checked answers; excludes app UI, IPC, startup and human approval time"
    execution = execution_metrics("COMMANDS", rows, stage)
    components = {}
    if window_file:
        _, window = window_metrics(read_json(window_file))
        require(window["corpus_commands_executed"] == 0, "Component evidence is not original-command execution")
        components["native_window"] = window
    report = {
        "recorded_at_utc": datetime.now(timezone.utc).isoformat(),
        "command_file": str(command_file.resolve()), "command_file_sha256": digest,
        "total_commands": len(corpus), "model_identity": model_identity,
        "model_evaluated": len(model_rows), "model_remaining": len(corpus) - len(model_rows),
        "model_run_complete": len(model_rows) == len(corpus),
        "model_status_counts": dict(Counter(row["planner_status"] for row in model_rows)),
        "model_accuracy_percent": None,
        "routing": routing,
        "execution": execution, "components": components, "audio_state_restored": audio_restored,
        "all_commands_work": execution["succeeded"] == len(corpus) and audio_restored is not False,
        "packaged_or_deployed": False,
    }
    directory.mkdir(parents=True, exist_ok=True)
    write_json(directory / "report.json", report)
    (directory / "README.md").write_text(
        f"# Current command results\n\n"
        f"Source: `{command_file.resolve()}`. SHA-256: `{digest}`.\n\n"
        f"{len(corpus):,} commands in source order. Actual model requests: {len(model_rows):,}; "
        f"remaining: {len(corpus)-len(model_rows):,}.\n\n"
        f"Live original commands: {execution['succeeded']} verified, {execution['failed']} failed, "
        f"{execution['not_run']:,} not run. All commands working: {report['all_commands_work']}.\n\n"
        "A valid plan, safe refusal, and deterministic route are not successful desktop execution. "
        "Model semantic accuracy is unmeasured. Detailed model results are indexed by source line in the evaluation cache. "
        "Native component fixtures are reported separately. Changes have not been packaged or deployed.\n")
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command_file", type=Path)
    parser.add_argument("evidence_directory", type=Path)
    for option in ("model-dir", "routing-dir", "audio-file", "answers-file", "window-file"):
        parser.add_argument("--" + option, type=Path)
    parser.add_argument("--require-all-work", action="store_true")
    args = parser.parse_args()
    report = aggregate(args.command_file, args.evidence_directory, args.model_dir, args.routing_dir,
                       args.audio_file, args.answers_file, args.window_file)
    print(json.dumps({key: report[key] for key in ("total_commands", "model_evaluated", "model_remaining",
          "model_run_complete", "all_commands_work")}, indent=2))
    return int(args.require_all_work and not report["all_commands_work"])


if __name__ == "__main__":
    raise SystemExit(main())
