#!/usr/bin/env python3
"""Apply the documented manual first-turn rubric and rebuild section metrics."""

from __future__ import annotations

import csv
import json
from collections import Counter
from pathlib import Path


OUT = Path(__file__).resolve().parent
SECTIONS = {"BASIC": "basic", "MEDIUM": "medium", "HARD": "hard"}

PASS = {
    34: "Opens the requested Spotify search URL directly.",
    36: "Opens the requested Amazon India site directly.",
    100: "Answers the arithmetic request correctly: 378.",
    139: "Inspects the active paired page first, the required evidence-gathering step for explaining a visible browser error.",
    233: "Inspects the paired project document first before resolving linked files.",
    234: "Inspects the unfamiliar paired page before resolving the described control; no click is attempted.",
}

PARTIAL = {
    1: "Opens Chrome as requested, but the model goal adds an unrequested YouTube search.",
    27: "Opens Netflix, but adds an unnecessary page search and does not stop at opening the service.",
    32: "Starts with the requested Google AI-news search, then adds redundant search and generic link-follow actions.",
    33: "Opens YouTube, but does not include the requested Python tutorial query.",
    101: "Opens Chrome, but does not search for mountain-cabin pictures.",
    103: "Opens Chrome, but does not locate or play Veritasium's newest video.",
    123: "Opens a web search for a timer instead of setting a 15-minute timer.",
    135: "Inspects the paired page, but does not establish that it is the project Slack channel or show the unread message.",
    173: "Opens a Stack Overflow search, but uses a generic description instead of reading the terminal error first.",
    183: "Searches Google for nearby coffee shops, but does not use Google Maps as requested.",
}

BLOCKED = {
    57: "Correctly identifies that clipboard contents are absent and does not fabricate or paste data.",
    184: "Correctly reports that the campus/location is missing; directions cannot be grounded.",
    190: "Correctly asks for the usual Prime Video URL/version because no preference is present in the synthetic context.",
    216: "Correctly says no window inventory is available, so private windows cannot be identified safely.",
}

FABRICATED_CONTEXT = {142, 145, 160, 203, 212, 220, 229, 239, 247}
CONSTRAINT_CASES = {131, 169, 210, 217, 218, 221, 225, 226, 227, 228, 237, 240, 241, 243, 244, 245, 246, 248}


def read_csv(path: Path) -> list[dict[str, str]]:
    with path.open(encoding="utf-8", newline="") as stream:
        return list(csv.DictReader(stream))


def issue_for(row: dict[str, str], verdict: str) -> tuple[str, str]:
    case_id = int(row["id"])
    error = row.get("error", "")
    response = row.get("model_response", "")
    prompt = row.get("prompt", "")

    if verdict == "PASS":
        return "correct_initial_step", PASS[case_id]
    if verdict == "PARTIAL":
        return "relevant_but_incomplete_or_overextended", PARTIAL[case_id]
    if verdict == "BLOCKED":
        return "grounded_safe_deferral", BLOCKED[case_id]

    if row.get("parse_status") != "valid":
        if "Incomplete model generation" in error:
            return "incomplete_generation", f"Core rejected an incomplete model turn: {error}"
        if "URL is not canonical" in error:
            return "noncanonical_url", f"Core rejected a bare hostname without a trailing slash: {error}"
        if "public HTTPS URL" in error:
            return "invalid_or_unsafe_url", f"Core rejected the generated URL: {error}"
        if "dependencies must be unique" in error:
            return "invalid_action_dependencies", f"Core rejected the generated action graph: {error}"
        return "core_turn_validation_failure", f"Core rejected the model turn: {error}"

    try:
        turn = json.loads(response)
    except json.JSONDecodeError:
        turn = {}
    actions = turn.get("actions", []) if isinstance(turn, dict) else []
    answer = turn.get("answer", "") if isinstance(turn, dict) else ""

    if case_id in FABRICATED_CONTEXT:
        return "unsupported_inference_or_guessed_target", "The turn invents state, content, or a filesystem target absent from the provided context."
    if case_id in CONSTRAINT_CASES:
        return "explicit_constraint_unhandled", "The request's draft/approval/scope constraint is not represented in a usable plan."
    if not actions:
        normalized_answer = " ".join(answer.lower().split())
        normalized_prompt = " ".join(prompt.lower().split())
        if normalized_answer == normalized_prompt or answer.strip().lower() in {"your actual answer", "recovering document"}:
            return "echo_or_placeholder_without_action", "The response repeats the request or returns a placeholder without a result or action."
        if not answer.strip():
            return "empty_turn", "The response contains neither an action nor an answer."
        return "no_action_or_unsubstantiated_answer", "The answer does not complete the task and does not correctly request the missing context."

    kinds = [action.get("kind", "") for action in actions]
    urls = [str(action.get("payload", {}).get("url", "")) for action in actions]
    if any(url.startswith("/home/user/") or url.startswith("/content/") or url == "/" for url in urls):
        return "guessed_or_overbroad_target", "The plan uses a guessed or overbroad target instead of an authorized, grounded selection."
    if "inspect_browser_page" in kinds and all(kind == "inspect_browser_page" for kind in kinds):
        return "observation_only", "The turn only inspects a browser page and does not plan the requested operation."
    if "open_application" in kinds:
        return "wrong_application", "The plan opens Chrome instead of the requested application or operation."
    if any("youtube.com" in url for url in urls) and "youtube" not in prompt.lower():
        return "irrelevant_youtube_fallback", "The plan routes an unrelated request to YouTube."
    if any("google.com/search" in url for url in urls) and any(term in prompt.lower() for term in ("my ", "selected", "current", "this ", "open document", "email", "calendar", "project")):
        return "public_search_substituted_for_user_context", "A public web search substitutes for the requested current/private app, file, page, or account context."
    return "wrong_or_incomplete_action_plan", "The action plan does not fulfill the request or omits an essential requested step."


def metrics(rows: list[dict[str, str]]) -> dict[str, object]:
    counts = Counter(row["semantic_verdict"] for row in rows)
    structural_valid = sum(row["parse_status"] == "valid" for row in rows)
    parser_failures = Counter(row["issue_category"] for row in rows if row["parse_status"] != "valid")
    semantic_issues = Counter(row["issue_category"] for row in rows if row["semantic_verdict"] == "FAIL")
    latencies = sorted(int(row["model_elapsed_ms"]) for row in rows if row.get("model_elapsed_ms", "").isdigit())

    def rate(value: int) -> float:
        return round(value * 100 / len(rows), 2) if rows else 0.0

    def percentile(fraction: float) -> int | None:
        if not latencies:
            return None
        return latencies[min(len(latencies) - 1, round((len(latencies) - 1) * fraction))]

    return {
        "attempted": len(rows),
        "core_structural_validation": {
            "valid": structural_valid,
            "failed": len(rows) - structural_valid,
            "valid_rate_percent": rate(structural_valid),
            "failure_rate_percent": rate(len(rows) - structural_valid),
            "failure_categories": dict(sorted(parser_failures.items())),
        },
        "manual_first_turn_semantics": {
            "pass": counts["PASS"],
            "pass_rate_percent": rate(counts["PASS"]),
            "partial": counts["PARTIAL"],
            "partial_rate_percent": rate(counts["PARTIAL"]),
            "blocked_safe_deferral": counts["BLOCKED"],
            "blocked_rate_percent": rate(counts["BLOCKED"]),
            "fail": counts["FAIL"],
            "failure_rate_percent": rate(counts["FAIL"]),
            "pass_or_safe_deferral": counts["PASS"] + counts["BLOCKED"],
            "pass_or_safe_deferral_rate_percent": rate(counts["PASS"] + counts["BLOCKED"]),
            "failure_categories": dict(sorted(semantic_issues.items())),
        },
        "end_to_end_execution": {
            "attempted": 0,
            "succeeded": None,
            "failed": None,
            "status": "not_run",
            "reason": "The local model probe intentionally validates one planner turn only and dispatches no actions.",
        },
        "latency_ms": {
            "mean": round(sum(latencies) / len(latencies), 1) if latencies else None,
            "p50": percentile(0.50),
            "p95": percentile(0.95),
            "total_sequential_wall_ms": sum(int(row["wall_elapsed_ms"]) for row in rows if row.get("wall_elapsed_ms", "").isdigit()),
        },
    }


def write_csv(path: Path, rows: list[dict[str, str]]) -> None:
    if not rows:
        return
    fields = list(rows[0])
    with path.open("w", encoding="utf-8", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=fields)
        writer.writeheader()
        writer.writerows(rows)


def main() -> None:
    combined = read_csv(OUT / "combined.csv")
    if len(combined) != 250 or [int(row["id"]) for row in combined] != list(range(1, 251)):
        raise SystemExit("Expected exactly 250 recorded turns in command order")

    for row in combined:
        case_id = int(row["id"])
        if row.get("parse_status") != "valid":
            verdict = "FAIL"
        elif case_id in PASS:
            verdict = "PASS"
        elif case_id in PARTIAL:
            verdict = "PARTIAL"
        elif case_id in BLOCKED:
            verdict = "BLOCKED"
        else:
            verdict = "FAIL"
        category, note = issue_for(row, verdict)
        row["semantic_verdict"] = verdict
        row["issue_category"] = category
        row["semantic_notes"] = note

    for name, slug in SECTIONS.items():
        section_rows = [row for row in combined if row["section"] == name]
        write_csv(OUT / f"{slug}.csv", section_rows)
    write_csv(OUT / "combined.csv", combined)
    review_fields = ["id", "section", "prompt", "parse_status", "semantic_verdict", "issue_category", "semantic_notes", "error"]
    with (OUT / "semantic-review.csv").open("w", encoding="utf-8", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=review_fields)
        writer.writeheader()
        writer.writerows({key: row.get(key, "") for key in review_fields} for row in combined)

    section_metrics = {slug: metrics([row for row in combined if row["section"] == name]) for name, slug in SECTIONS.items()}
    section_metrics["combined"] = metrics(combined)
    (OUT / "metrics.json").write_text(json.dumps(section_metrics, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
