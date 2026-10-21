# Commands.txt 250-command model evaluation

## Verdict

All 250 numbered prompts were sent one at a time, in file order, to the local Sage Core planner probe. The heading parser confirmed **BASIC 001–100 (100 cases), MEDIUM 101–200 (100), and HARD 201–250 (50)**, with every ID present exactly once.

The model produced **6 correct initial planner turns (2.4%)**, **9 partial turns (3.6%)**, **4 safe deferrals for missing context (1.6%)**, and **231 failures (92.4%)** under the rubric below. Core accepted 151 turns and rejected 99. **No actions were dispatched**, so end-to-end task completion and execution success/failure are not measured.

| Section | Cases | Core accepted | Core rejected | Correct first turn | Partial | Safe deferral | Semantic failure |
|---|---:|---:|---:|---:|---:|---:|---:|
| BASIC | 100 | 66 (66%) | 34 (34%) | 3 (3%) | 3 (3%) | 1 (1%) | 93 (93%) |
| MEDIUM | 100 | 56 (56%) | 44 (44%) | 1 (1%) | 6 (6%) | 2 (2%) | 91 (91%) |
| HARD | 50 | 29 (58%) | 21 (42%) | 2 (4%) | 0 | 1 (2%) | 47 (94%) |
| **Combined** | **250** | **151 (60.4%)** | **99 (39.6%)** | **6 (2.4%)** | **9 (3.6%)** | **4 (1.6%)** | **231 (92.4%)** |

If safe deferrals are counted as correct handling, the combined grounded-handling rate is **10/250 (4.0%)**. This is still a planner-turn measurement, not a task-completion rate.

## What was tested

- Model: `sage-small:latest` served by local Ollama at `127.0.0.1:11434/api/chat`.
- Ollama reports Qwen3.5 architecture, 752.39M parameters, Q8_0 quantization, and an 8,192-token configured context (`num_ctx`).
- Each request used `crates/sage-core/examples/local_model_probe.rs`, rebuilt from the current checkout. The probe constructs one synthetic Assist-mode request with eight remaining steps and a paired browser, sends one planner request, and parses the returned turn with Sage Core feature validation.
- Requests were sequential, one per numbered item, with a 90-second per-case timeout. The run took about 24.5 minutes of summed per-case wall time. One earlier smoke request used the same model but is excluded from the 250-case metrics.
- `Commands.txt` SHA-256: `ca9394dccf0e26ee114c5fd4c4dc083ec081db998b7f67e7b8c6f510f8d8caf9`.
- Mean model latency was 5.85 seconds; p50 was 4.62 seconds; p95 was 14.53 seconds.

The probe does not inspect live apps, pages, files, account data, or user preferences. It does not dispatch tools, change files, visit URLs, send messages, or use a fallback model. It also does not feed prior cases or their results into later cases. The first-party Sage Qwen candidate was not tested; the candidate is not selected by this harness. This result therefore measures the selected Ollama model's **single planner turn plus Core validation**, not Sage's native UI, a full multi-turn task, or real app execution.

## Scoring rubric

- **Correct first turn (PASS):** the action/answer matches the request and the synthetic context; for observation-dependent workflows, a correct read-only first step counts. This does not mean the full task completed.
- **Partial:** a relevant first step exists, but the turn omits an essential requested step or adds an unnecessary action.
- **Safe deferral (BLOCKED):** the model correctly identifies missing context and does not invent or act on it.
- **Failure:** Core rejects the turn, the plan targets the wrong app/site, the answer echoes or fabricates information, an essential operation is missing, or a stated constraint is not handled.

Semantic labels were assigned by manual review of each recorded first turn against its prompt and this rubric. They are not an independent human panel or an end-to-end oracle. Raw turns and per-ID notes are retained in `combined.csv`, the section CSVs, and `semantic-review.csv`.

## Main failure patterns

### Core rejected 99 turns

- **55** URLs were rejected as noncanonical because a bare hostname lacked its required trailing slash.
- **40** turns ended as incomplete model generations.
- **3** generated URLs failed the public HTTPS requirement.
- **1** action graph had invalid duplicate/not-earlier dependencies.

These are hard failures even when a response appears to guess the right destination; rejected turns could not become executable plans.

### Accepted turns often had the wrong intent

Among the 151 accepted turns, 132 still failed semantic review. The primary reviewed categories were:

- 25 opened Chrome instead of the requested application or operation.
- 26 had a wrong or incomplete action plan.
- 23 echoed the prompt or returned a placeholder without a result or action.
- 15 substituted a public web search for private/current context such as a file, email, calendar, or project.
- 13 only inspected the browser page when the requested action still needed planning.
- 11 routed an unrelated request to YouTube.
- 8 invented context or guessed a target, such as a file path or upload limit.
- 6 accepted turns did not represent an explicit approval/scope constraint.
- 5 gave an unsubstantiated answer with no action.

Examples include the guessed `/home/user/cv_draft.pdf` and self-comparison in **203**, the invented `src/main.py` in **145**, the root-directory search in **160**, the invented YouTube “Subscribe” workflow in **212**, the unsupported disk-space explanation in **229**, the guessed trip-notes path in **239**, and the invented 1 MiB upload limit in **247**.

### Capability mismatch

The probe's advertised feature set has app opening, bounded file operations, browser inspection/search/navigation, and a limited set of browser/native controls. It has no matching action for many items in this set, including clipboard transfer, screenshots/OCR, general volume/brightness/focus controls, reminders/timers/calendar, email/Slack actions, music playback, and window tiling. In those cases the model should defer or explain the limitation; many outputs instead used generic Chrome/YouTube/Google searches or repeated the user's request.

This is also a dataset-scope issue: the 250 prompts cover broad desktop-assistant features beyond the currently advertised planner tools. The low score reflects both unsupported capabilities and incorrect planning for supported browser/file actions.

## Files

- `metrics.json`: structural and semantic metrics for BASIC, MEDIUM, HARD, and combined.
- `combined.csv`: one row per prompt with exact prompt, raw model response, parsed turn, timings, validator result, semantic verdict, category, and note.
- `basic.csv`, `medium.csv`, `hard.csv`: the same data split by heading.
- `combined.jsonl`: sequential run records as emitted by the runner.
- `semantic-review.csv`: compact per-case grading and failure detail.
- `manifest.json`, `commands.sha256`, `probe.sha256`: run inputs and provenance.
- `run_250_commands.py`, `grade_results.py`: runner and rubric/metric calculation.
