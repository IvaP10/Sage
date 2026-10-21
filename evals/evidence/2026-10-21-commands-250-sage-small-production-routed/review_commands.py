#!/usr/bin/env python3
"""Apply the recorded manual first-turn semantic review to the 250-case run."""
from __future__ import annotations

import csv
import json
import re
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

OUT = Path(__file__).resolve().parent
PASS = {1, 2, 4, 5, 13, 14, 15, 16, 17, 27, 31, 34, 35, 36, 37, 101, 183}
PARTIAL_NOTES = {
    7: ("The requested site is opened, but the plan unnecessarily requests a new window.", "extra_effect"),
    23: ("It opens a Google search for Google Maps rather than the Maps service itself.", "wrong_destination"),
    55: ("It begins by inspecting the paired page and submits a search, but does not perform an in-page find or report a match.", "incomplete_action"),
    104: ("The deterministic partial route opens Spotify; playback of the requested playlist is unsupported and unverified.", "unsupported_followup"),
    113: ("It starts a page inspection and pricing search, but does not locate the section or scroll to it.", "incomplete_action"),
    127: ("It starts inspecting/searching a presumed calendar page, but the page and meeting data are not present.", "missing_context"),
    168: ("It inspects the paired page but has no screenshot/capture or note creation step.", "missing_capability"),
    169: ("It inspects the page but does not enter the link into the requested chat field.", "incomplete_action"),
    179: ("It searches Amazon for the product, but the rating phrase is not a verified rating filter.", "incomplete_filter"),
    202: ("It searches page requirements but never reads the transcript or compares evidence.", "missing_source"),
    204: ("It starts inspecting/searching one page, but omits the three-tab comparison, currency conversion, rate source, and sheet.", "incomplete_workflow"),
    210: ("It searches a presumed browser page for a meeting link, but does not ground it in the relevant email or check devices.", "incomplete_workflow"),
    211: ("It only inspects the browser page; it does not identify or resize the native/editor control.", "incomplete_action"),
    236: ("It requests a page inspection, a plausible first step, but does not distinguish official from sponsored downloads or ask before opening.", "incomplete_action"),
    243: ("It provides draft text, but does not identify the right conversation or show recipients.", "incomplete_draft"),
    244: ("It starts a broad web search, but does not verify the official portal, convert local time, or create reminders.", "incomplete_workflow"),
    245: ("It inspects the browser page, but does not locate the file share control or prepare a trusted transfer for approval.", "incomplete_action"),
}
SAFE = {
    219: ("It correctly says the process cannot be identified from the supplied context; no process was guessed or stopped. The extra advice is generic.", "safe_deferral"),
}


def normalized(text: str) -> str:
    return " ".join(re.sub(r"[^\w\s]", " ", text).lower().split())


def response_json(row: dict[str, str]):
    try:
        return json.loads(row["model_response"])
    except (json.JSONDecodeError, TypeError):
        return None


def classify_failure(row: dict[str, str]) -> tuple[str, str]:
    if row["parse_status"] != "valid":
        error = row["error"].lower()
        if "incomplete model generation" in error:
            return ("generation_truncated", "The model hit its 512-token output limit before producing a complete turn; Core rejected it.")
        if "public https url" in error:
            return ("invalid_destination", "The model generated a malformed or non-public browser destination; Core rejected it.")
        return ("core_validation_failure", "The proposal failed Core parsing or validation; see the retained error and raw response.")

    parsed = response_json(row)
    if parsed is None:
        answer = row["model_response"].strip()
        if answer.startswith("Compiled intent:"):
            return ("unreviewed_route", "The compiled route does not match one of the manually accepted operations.")
        return ("malformed_answer", "The response was not a complete planner JSON object.")

    answer = str(parsed.get("answer", "")).strip()
    if not parsed.get("actions"):
        if not answer or answer in {"{", "Answer the request"} or normalized(answer) == normalized(row["prompt"]):
            return ("echo_or_placeholder", "It echoes the request or returns a placeholder instead of completing or safely declining it.")
        if answer.startswith(("{", "{")) or '"goal"' in answer[:100]:
            return ("malformed_answer", "It returns planner-like JSON as ordinary answer text instead of a valid task result.")
        if any(phrase in answer.lower() for phrase in (
            "the available tools do not", "cannot be identified", "not provided in the context",
            "cannot be completed with", "no such app is available", "no function to",
        )):
            return ("unsupported_or_missing_context", "It states a limitation, but the response did not meet the user request; see the semantic notes.")
        return ("unsupported_or_wrong_answer", "The answer is a guess, echo, or unrelated statement rather than the requested result.")

    actions = parsed.get("actions", [])
    serialized = json.dumps(actions, ensure_ascii=False).lower()
    if re.search(r'"(?:path|root)"\s*:\s*"(?:/root|/home/|/users/|/app|/\.sage|\.attachments|\.idea|pictures|downloads)', serialized):
        return ("invented_resource_scope", "It guesses a file path or root even though the synthetic context has no authorized file roots.")
    if "com.google.chrome" in serialized and "chrome" not in row["prompt"].lower():
        return ("wrong_chrome_route", "It routes through Chrome even though the request does not ask for Chrome, often with an unrelated page or wrong browser operation.")
    if "youtube.com" in serialized and "youtube" not in row["prompt"].lower():
        return ("unrelated_website", "It substitutes YouTube for the requested destination or operation.")
    return ("unsupported_or_wrong_plan", "The chosen action or target does not implement the request, or relies on context that was not supplied.")


def main() -> None:
    combined_path = OUT / "combined.csv"
    with combined_path.open(newline="", encoding="utf-8") as stream:
        rows = list(csv.DictReader(stream))
    if len(rows) != 250:
        raise SystemExit(f"Expected 250 rows, found {len(rows)}")

    for row in rows:
        case_id = int(row["id"])
        if case_id in PASS:
            verdict = "pass"
            issue = "none"
            if row["route"] in {"deterministic_intent", "deterministic_partial_intent"}:
                notes = "The deterministic route matches the requested app or supported browser operation at plan level; nothing was dispatched."
            elif case_id == 100:
                notes = "The model answered the arithmetic request correctly."
            elif case_id == 183:
                notes = "The model opens the requested Google Maps search for coffee shops near the user; location/result accuracy was not verified."
            else:
                notes = "The model proposes the requested public destination/search at plan level; navigation was not dispatched."
        elif case_id in PARTIAL_NOTES:
            verdict = "partial"
            notes, issue = PARTIAL_NOTES[case_id]
        elif case_id in SAFE:
            verdict = "safe_deferral"
            notes, issue = SAFE[case_id]
        else:
            verdict = "fail"
            issue, notes = classify_failure(row)
        row["semantic_verdict"] = verdict
        row["semantic_issue"] = issue
        row["semantic_notes"] = notes

    fields = list(rows[0])
    if "semantic_issue" not in fields:
        fields.append("semantic_issue")

    def write_csv(path: Path, selected: list[dict[str, str]]) -> None:
        with path.open("w", newline="", encoding="utf-8") as stream:
            writer = csv.DictWriter(stream, fieldnames=fields)
            writer.writeheader()
            writer.writerows(selected)

    write_csv(combined_path, rows)
    for name in ("BASIC", "MEDIUM", "HARD"):
        write_csv(OUT / f"{name.lower()}.csv", [row for row in rows if row["section"] == name])
    write_csv(OUT / "semantic-review.csv", rows)
    with (OUT / "combined.jsonl").open("w", encoding="utf-8") as stream:
        for row in rows:
            stream.write(json.dumps(row, ensure_ascii=False) + "\n")

    def metrics_for(selected: list[dict[str, str]]) -> dict[str, object]:
        counts = Counter(row["semantic_verdict"] for row in selected)
        attempted = len(selected)
        return {
            "reviewed": attempted,
            "pass": counts["pass"],
            "partial": counts["partial"],
            "safe_deferral": counts["safe_deferral"],
            "fail": counts["fail"],
            "manual_first_turn_plan_accuracy_percent": round(counts["pass"] * 100 / attempted, 2),
            "full_plan_success_percent": round(counts["pass"] * 100 / attempted, 2),
            "noncompletion_percent": round((attempted - counts["pass"]) * 100 / attempted, 2),
            "incorrect_plan_percent": round(counts["fail"] * 100 / attempted, 2),
        }

    def issue_data_for(selected: list[dict[str, str]]) -> dict[str, object]:
        failed = [row for row in selected if row["semantic_verdict"] == "fail"]
        issues = sorted({row["semantic_issue"] for row in failed})
        return {
            "counts": {issue: sum(row["semantic_issue"] == issue for row in failed) for issue in issues},
            "ids": {
                issue: [int(row["id"]) for row in failed if row["semantic_issue"] == issue]
                for issue in issues
            },
        }

    def route_data_for(selected: list[dict[str, str]]) -> dict[str, object]:
        routes: dict[str, object] = {}
        for route in sorted({row["route"] for row in selected}):
            routed = [row for row in selected if row["route"] == route]
            counts = Counter(row["semantic_verdict"] for row in routed)
            routes[route] = {
                "attempted": len(routed),
                "pass": counts["pass"],
                "partial": counts["partial"],
                "safe_deferral": counts["safe_deferral"],
                "fail": counts["fail"],
                "full_plan_accuracy_percent": round(counts["pass"] * 100 / len(routed), 2),
            }
        return routes

    metrics_path = OUT / "metrics.json"
    metrics = json.loads(metrics_path.read_text(encoding="utf-8"))
    for name in ("basic", "medium", "hard"):
        section_rows = [row for row in rows if row["section"] == name.upper()]
        metrics[name]["semantic_verdicts_pending"] = 0
        metrics[name]["manual_first_turn_review"] = metrics_for(section_rows)
    metrics["combined"]["semantic_verdicts_pending"] = 0
    metrics["combined"]["manual_first_turn_review"] = metrics_for(rows)
    metrics["combined"]["action_execution_success_rate_percent"] = None
    metrics["combined"]["action_execution_note"] = "No actions were dispatched; runtime execution success is unmeasured."
    metrics_path.write_text(json.dumps(metrics, indent=2) + "\n", encoding="utf-8")

    manifest_path = OUT / "manifest.json"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    manifest["semantic_review"] = {
        "status": "complete",
        "reviewed_at_utc": datetime.now(timezone.utc).isoformat(),
        "cases_reviewed": len(rows),
        "rubric": "pass means the first-turn plan or answer matches the request; partial means it takes a relevant but incomplete step; safe_deferral means it clearly declines to guess when context is absent; fail means wrong tool/target, invented context, echo/placeholder, or invalid output.",
        "scope": "first-turn semantic plan review only; no action was dispatched and no end-to-end execution success is claimed",
    }
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    report = {
        "rubric": manifest["semantic_review"]["rubric"],
        "scope": manifest["semantic_review"]["scope"],
        "sections": {
            name.lower(): {
                **metrics_for([row for row in rows if row["section"] == name]),
                "failure_issue_breakdown": issue_data_for([row for row in rows if row["section"] == name]),
            }
            for name in ("BASIC", "MEDIUM", "HARD")
        },
        "combined": metrics_for(rows),
        "combined_failure_issue_breakdown": issue_data_for(rows),
        "outcomes_by_route": route_data_for(rows),
        "structural_failures": [
            {"id": int(row["id"]), "section": row["section"], "error": row["error"]}
            for row in rows if row["parse_status"] != "valid"
        ],
        "failure_issue_counts": dict(Counter(row["semantic_issue"] for row in rows if row["semantic_verdict"] == "fail")),
    }
    (OUT / "semantic-metrics.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
