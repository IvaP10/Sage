# 250-command route evaluation

The evaluator read the headings and all 250 numbered commands in `Commands.txt` (BASIC 100, MEDIUM 100, HARD 50). It evaluated each command independently against Sage's deterministic intent compiler and bounded direct-answer rules, then validated compiled actions against the registered feature schemas. Section-specific and combined rows and metrics are in the CSV and JSON files beside this report.

## Results

| Section | Commands | Full routes | Direct answers | Partial routes | Unsupported | Route success | Route failure |
|---|---:|---:|---:|---:|---:|---:|---:|
| BASIC | 100 | 51 | 3 | 0 | 46 | 54/100 (54.0%) | 46/100 (46.0%) |
| MEDIUM | 100 | 1 | 0 | 1 | 98 | 1/100 (1.0%) | 99/100 (99.0%) |
| HARD | 50 | 0 | 0 | 0 | 50 | 0/50 (0.0%) | 50/50 (100.0%) |
| Combined | 250 | 52 | 3 | 1 | 194 | 55/250 (22.0%) | 195/250 (78.0%) |

A route succeeds only when it produces a full valid action plan or a bounded direct answer. The partial MEDIUM route is counted as a failure. No proposed action failed feature-schema validation.

## Route latency

| Section | p50 | p95 | Maximum | Route decisions under 500 ms |
|---|---:|---:|---:|---:|
| BASIC | 30 µs | 126 µs | 291 µs | 100/100 |
| MEDIUM | 36 µs | 68 µs | 160 µs | 100/100 |
| HARD | 34 µs | 58 µs | 64 µs | 50/50 |
| Combined | 34 µs | 72 µs | 291 µs | 250/250 |

These figures time only local parsing, deterministic route selection, direct-answer matching, and feature-schema validation. In the production engine, `submit_run` tries the same deterministic intent compiler before falling through to model planning, so commands covered by a deterministic route can skip the model-planning round trip. The route stage is below 500 ms for every row. This does not show that every BASIC command is supported: 46/100 BASIC commands have no deterministic route. It also does not measure approval time, app launch, browser IPC, OS actions, verification, or end-to-end command completion. No action-completion time under 500 ms has been established.

## Improvements in this pass

Seven BASIC browser commands now compile to typed tab controls: zoom in, reset zoom, mute, unmute, enter fullscreen, exit fullscreen, and scroll to the top. The Chrome companion binds each action to the active paired tab, checks prepared state before dispatch, consumes one control grant, and independently reads the state back. The scroll operation preserves horizontal position and verifies vertical position reaches zero. The deterministic path recognizes operation and target concepts across phrasing variants; it does not match whole benchmark sentences.

The fixed Chrome pages for a new tab, history, downloads, and bookmarks remain allowlisted. They require control authority without network authority and do not inspect the private contents of those pages.

The explicit BASIC request to create a folder on the desktop also uses the existing verified `CreateFolder` action. Its path is derived from the current user's home directory and its name rejects path separators and traversal components.

## Stored prior one-model probe

The checkout also contains an earlier sequential probe for the same command-file hash using model ID `sage-small:latest`. That tag is no longer installed, so these are historical results and are kept separate from the current route metrics.

| Section | Structurally valid | Structural failure | Model requests | Mean inference | p50 | p95 |
|---|---:|---:|---:|---:|---:|---:|
| BASIC | 99/100 (99.0%) | 1/100 (1.0%) | 72 | 4,337 ms | 4,003 ms | 5,882 ms |
| MEDIUM | 95/100 (95.0%) | 5/100 (5.0%) | 98 | 6,529 ms | 6,059 ms | 8,931 ms |
| HARD | 43/50 (86.0%) | 7/50 (14.0%) | 50 | 8,063 ms | 6,768 ms | 16,079 ms |
| Combined | 237/250 (94.8%) | 13/250 (5.2%) | 220 | 6,160 ms | 5,882 ms | 9,885 ms |

This is parse/schema success, not command accuracy: the original probe ran no actions and had no semantic labels. A posthoc static review found 10 clear mismatches in parse-valid plans; the other 240 rows remain semantically unreviewed. The saved files are under `evals/evidence/2026-10-21-commands-250-sage-small-routed/`. The only installed model now is `qwen3.5:0.8b-q8_0`; it was not invoked for this route evaluation.

Structural failures and the specific truncation/URL issues are summarized in `HISTORICAL_MODEL_FAILURES.md`; `historical_model_failures.csv` contains the 13 raw structural failure rows. `historical_semantic_failure_examples.csv` contains the 10 manually reviewed, clearly mismatched plans.

## Evidence limits

This run made zero model calls and zero action executions. The JSON therefore records `command_accuracy_percent`, `execution_success_percent`, and `execution_failure_percent` as `null`; there is no model accuracy or live action success rate to report. Unsupported routes are compiler coverage gaps. They are not attributed to a model. The local Ollama inventory showed one model (`qwen3.5:0.8b-q8_0`) and no running inference process. The latency field is explicitly named `route_decisions_under_500ms`; it must not be read as action-completion latency.

The current pass compiled and re-ran the evaluator for all 250 commands. The focused Rust browser-control intent test passed 1/1; the prior broader Rust intent run passed 34/34. The browser companion suite passed 51/51 tests (about 143 ms), and `node --check integrations/browser/background.js` passed. A separate Rust browser lifecycle integration test remains unverified after its reconnect case was interrupted during a CPU-intensive run. No live browser action was performed.

## Files

- `basic.csv`, `medium.csv`, `hard.csv`: one row per command for each section.
- `combined.csv`: all 250 command results.
- `basic_metrics.json`, `medium_metrics.json`, `hard_metrics.json`: section metrics.
- `combined_metrics.json`: combined metrics.
- `metrics.json`: all sections, including combined.
- `FAILURE_ANALYSIS.md`: remaining coverage gaps and evidence limits.
- `HISTORICAL_MODEL_FAILURES.md`, `historical_model_failures.csv`: prior one-model structural failures, kept separate from current routing results.
- `historical_semantic_failure_examples.csv`: 10 posthoc static semantic mismatches from that historical model run; not a complete accuracy sample.
