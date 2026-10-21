# Sage 250-command evaluation

**Run date:** 2026-10-21 09:11 UTC  
**Input:** `/Users/ivanpadeliya/Desktop/Sage/Commands.txt`  
**Input SHA-256:** `ca9394dccf0e26ee114c5fd4c4dc083ec081db998b7f67e7b8c6f510f8d8caf9`

## Headings and coverage

The test file headings were read and preserved. All 250 numbered requests were processed once, sequentially, in file order:

| Heading | Command IDs | Commands |
|---|---:|---:|
| BASIC | 001–100 | 100 |
| MEDIUM | 101–200 | 100 |
| HARD | 201–250 | 50 |
| **Combined** | **001–250** | **250** |

## Test scope

For each request, the probe tried Sage's deterministic intent compiler and partial native-playback route first, then called the local `sage-small:latest` model when no deterministic route matched. It used the shared planner constraints and a synthetic Assist context with no authorized file roots, no observed browser page, no account data, and no conversation history. There was no provider fallback.

This evaluates first-turn intent routing and plan quality. **No actions were dispatched**, so app launch, browser behavior, file changes, and other end-to-end execution success were not measured. “Structurally valid” means Core could parse and validate the proposed plan; it does not mean the plan matched the request. The semantic pass/partial/fail review was performed per command. Each failed command also has one primary issue label, assigned by review rules; the raw prompt and model response remain in the CSV for inspection.

## Metrics by heading

| Section | Tested | Structurally valid | Structural failures | Full plan pass | Partial | Safe deferral | Failed plan | Full plan accuracy | Incorrect plan | Not fully completed |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| BASIC | 100 | 98 (98.0%) | 2 (2.0%) | 15 | 3 | 0 | 82 | **15.0%** | 82.0% | 85.0% |
| MEDIUM | 100 | 98 (98.0%) | 2 (2.0%) | 2 | 6 | 0 | 92 | **2.0%** | 92.0% | 98.0% |
| HARD | 50 | 47 (94.0%) | 3 (6.0%) | 0 | 8 | 1 | 41 | **0.0%** | 82.0% | 100.0% |
| **Combined** | **250** | **243 (97.2%)** | **7 (2.8%)** | **17** | **17** | **1** | **215** | **6.8%** | **86.0%** | **93.2%** |

“Full plan accuracy” is the number of complete first-turn plans divided by commands tested. “Incorrect plan” is the fail verdict divided by commands tested. “Not fully completed” includes partial plans and safe deferrals as well as failures. A safe deferral is not counted as an incorrect plan, but it does not complete the requested operation.

### Route outcomes

| Route | Requests | Full pass | Partial | Safe deferral | Fail | Full plan accuracy |
|---|---:|---:|---:|---:|---:|---:|
| Deterministic complete intent | 11 | 11 | 0 | 0 | 0 | 100.0% |
| Deterministic partial intent | 1 | 0 | 1 | 0 | 0 | 0.0% |
| Local model | 238 | 6 | 16 | 1 | 215 | **2.52%** |

The deterministic complete routes compiled the correct requested app or supported browser operation at plan level. The deterministic partial route for command 104 opens Spotify but does not play the requested playlist.

## Primary failure categories

Each failed command is assigned one primary category. Counts below are split by the headings in `Commands.txt`; command IDs for every category are in `semantic-metrics.json` and the section CSVs.

| Primary issue | BASIC | MEDIUM | HARD | Combined | What it indicates |
|---|---:|---:|---:|---:|---|
| Wrong Chrome route | 56 | 54 | 17 | **127** | Routed through Chrome even when the request did not ask for Chrome, often with an unrelated page or wrong browser operation. |
| Unsupported or wrong plan | 20 | 20 | 5 | **45** | Chose a wrong action/tool or produced a plan that does not implement the request. |
| Invented resource scope | 1 | 8 | 7 | **16** | Guessed a file path or search root despite the empty authorized-root context. |
| Echo or placeholder | 1 | 6 | 6 | **13** | Repeated the request or returned placeholder text instead of acting or answering. |
| Generation truncated | 2 | 1 | 3 | **6** | Reached the 512-token generation limit before completing a valid turn. |
| Unsupported or wrong answer | 2 | 1 | 2 | **5** | Returned an unrelated answer, unsupported claim, or ungrounded advice. |
| Invalid destination | 0 | 1 | 0 | **1** | Produced a malformed URL; Core rejected the proposal. |
| Unrelated website | 0 | 1 | 0 | **1** | Sent an unrelated website for the requested operation. |
| Malformed answer | 0 | 0 | 1 | **1** | Returned planner-like malformed JSON as ordinary answer text. |
| **Failed commands** | **82** | **92** | **41** | **215** | **86.0% of all commands** |

The issue labels are primary categories, so each failed command appears once. The full failure ID lists are preserved in `semantic-metrics.json` under `sections.*.failure_issue_breakdown` and `combined_failure_issue_breakdown`.

## Examples of observed failures

- **App and operation substitution:** command 003 asks for Microsoft Edge, but the model proposes Chrome and YouTube. Command 010 asks for Discord and also gets a YouTube plan. This same Chrome/YouTube substitution is the largest failure group (127 commands).
- **Invented local data:** command 094 asks to read selected text aloud; the plan instead guesses `/Users/sage/Desktop/plan.txt`. Other invented locations include `/Users/your_username/Documents` and `/root/content/document.txt`.
- **Request echo and placeholders:** commands 124, 151, and 152 repeat the request rather than create a reminder, calculate, or count words. The remaining echo cases are listed under `echo_or_placeholder` in the JSON.
- **Unobserved state:** command 091 answers “10:30 AM” although no current-time observation was provided. Command 090 returns a placeholder instead of the date.
- **Incomplete multi-step work:** command 204 starts a search but omits the three-tab comparison, currency conversion, sourced rate, and sheet. The HARD section had zero complete plans.
- **Structural output failures:** commands 072, 086, 176, 208, 218, and 226 hit the output limit. Command 106 produced a malformed IELTS URL and was rejected by Core.
- **Malformed answer:** command 212 returns Python-style single-quoted JSON inside an ordinary answer, rather than a valid plan or useful answer.

## Main diagnosis

The dominant issue is intent-to-tool mismatch: the model routes many native-app, OS, file, and browser-control requests through Chrome, often to YouTube, even when the requested action needs a different operation or destination. It also invents resource paths when the required file scope is absent, echoes commands whose leading verbs are not covered by the generic action-request guard, and often stops at a superficial first step on multi-action workflows. The HARD heading is the clearest stress signal: 0/50 complete plans and 41/50 failures.

The request set also exceeds the operations represented by this probe's available action descriptors for tasks such as OS volume/brightness/Do Not Disturb, screenshots and clipboard, timers and media playback, email/calendar/reminders, and cross-device transfer. File read/write and some visible native controls are available, so support depends on the specific operation. Where a needed context or capability is missing, the model should ask or safely defer instead of fabricating a browser action or local path.

## Supporting path changes and validation

- The local probe now follows the production route order: complete deterministic intent, partial native playback intent, then the local model with shared planner constraints.
- The intent guard recognizes a broader set of generic action verbs so an echoed action request is rejected as an incomplete answer.
- Model-proposed safe public HTTPS URLs are canonicalized before action validation, avoiding rejection of a valid bare hostname solely for a missing trailing slash; unsafe destinations remain rejected.
- The Core library suite passed **536 tests**, with **10 ignored**, after the intent changes. This validates Core behavior covered by those tests; it does not measure native app or end-to-end command execution.

## Files

- `basic.csv`, `medium.csv`, `hard.csv`: section-specific command, route, raw response, parse result, and semantic review data.
- `combined.csv` / `combined.jsonl`: all 250 command records in order.
- `semantic-review.csv`: the combined row-level semantic review.
- `metrics.json`: structural and semantic metrics by heading and combined.
- `semantic-metrics.json`: verdicts, issue counts and command IDs by heading and combined, route outcomes, and structural failures.
- `run_250_commands.py`: sequential benchmark runner.
- `review_commands.py`: reproducible semantic labeling and metrics writer.

