# Historical one-model structural failures

## Scope

These rows come from the saved sequential `sage-small:latest` probe started 2026-10-21 08:33 UTC. Its `Commands.txt` SHA-256 matches the current file, but that model tag is no longer installed and the current local Qwen model was not used. The probe executed no actions. Its original semantic verdict fields were blank; a later static review found 10 clear plan mismatches, while 240 commands remain unreviewed.

## Counts

| Section | Model requests | Structurally valid | Structural failures | Failure reasons |
|---|---:|---:|---:|---|
| BASIC | 72 | 71 | 1 | 1 incomplete JSON response |
| MEDIUM | 98 | 93 | 5 | 3 incomplete JSON responses; 2 invalid browser URLs |
| HARD | 50 | 43 | 7 | 7 incomplete JSON responses |
| Combined | 220 | 207 | 13 | 11 incomplete JSON responses; 2 invalid browser URLs |

The 11 incomplete JSON responses ended with `done_reason="length"` at exactly 512 output tokens. This is an output-length ceiling issue: the model response stopped before a complete structured turn could be parsed. Two other outputs reached a stop token but were rejected by browser destination validation:

- BASIC 021, “Open Finder or File Explorer.” produced an unfinished response containing browser actions before reaching the output cap.
- MEDIUM 106, “Find the official IELTS syllabus PDF and open it.” produced `https://www IELTS.org/IELTS-TOEFL-PDF`, which contains whitespace and is not a valid public HTTPS destination.
- MEDIUM 186, “Search for Sunday trains from Chennai to Bengaluru.” produced `/search?q=Sunday+trains+from+Chennai+to+Bengaluru`, a relative path instead of a public HTTPS URL.
- The remaining incomplete cases are MEDIUM 104, 145, and 147; HARD 217, 218, 224, 227, 228, 235, and 238. Their full prompts, outputs, token counts, and errors are preserved in `historical_model_failures.csv`.

The 94.8% figure is structural parsing/schema validity across all 250 commands; the model-only parse rate is 207/220 (94.1%). Neither is semantic command accuracy. Static review marked 10 parse-valid plans as clear mismatches; the remaining 240 rows do not have semantic verdicts, so a semantic success rate cannot be computed.

## Posthoc static semantic failures

The reviewer compared saved plans with the literal requested operation. Ten parse-valid outputs clearly targeted the wrong operation, omitted the requested operation, or made an unsupported state claim. Examples include:

- BASIC 042, “Close this browser tab.” returned a plan to open YouTube in a new window.
- BASIC 072, desktop folder creation used the relative path `Sage Tests` instead of a Desktop destination.
- MEDIUM 124, the reminder request returned no actions and merely echoed the request.
- MEDIUM 130, an email search became a YouTube search.
- MEDIUM 149, creating a Python file became opening Chrome.
- HARD 230, the plan claimed a call was playing on the paired page without an observation and performed no pause.

The other four reviewed mismatches are BASIC 039, 049; MEDIUM 120; and HARD 201. All ten rows, their issue categories, and findings are in `historical_semantic_failure_examples.csv`. This is a non-exhaustive static review, not execution evidence or an accuracy score.

## Latency context

The historical probe's model-only latency was 4.34 seconds mean and 4.00 seconds p50 for BASIC, 6.53 seconds mean and 6.06 seconds p50 for MEDIUM, and 8.06 seconds mean and 6.77 seconds p50 for HARD. Combined p50 was 5.88 seconds and p95 was 9.89 seconds. These are from the old, now-absent model tag; they are not current Qwen measurements. They exceed 500 ms, while the current deterministic route stage is under 500 ms for all 250 commands.

## Interpretation

The recorded structural failures come from incomplete output and malformed browser destinations. The current route report does not attribute its unsupported commands to a model: those are deterministic action-coverage gaps. No live command execution was tested in either artifact.
