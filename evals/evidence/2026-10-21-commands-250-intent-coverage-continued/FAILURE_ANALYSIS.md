# Failure analysis

## What this run establishes

The evaluator processed every numbered command under the `BASIC`, `MEDIUM`, and `HARD` headings, preserving the section labels and writing one CSV row per command plus separate section and combined JSON metrics. It tested deterministic routing and feature schemas only. It did not ask a model to plan, inspect the desktop, or execute an action.

## Section results

- BASIC: 54/100 route successes (54%); 46 unsupported (46%). This includes 51 full plans and 3 direct answers.
- MEDIUM: 1/100 route success (1%), 1 partial plan, and 98 unsupported. Counting the partial plan as incomplete gives 99/100 route failures (99%).
- HARD: 0/50 route successes; all 50 are unsupported.
- Combined: 55/250 route successes (22.0%) and 195/250 route failures (78.0%). The latter includes one partial plan. There were zero feature-schema errors.

## Improvements made

The deterministic browser-control family now also supports scrolling to the top. It parses the scroll verb with a destination concept, prepares the paired tab's current scroll coordinates, rejects a stale starting position, preserves horizontal position, and verifies the new vertical position independently. The same typed action path supports zoom, mute, and fullscreen controls; phrases are mapped by operation/target concepts rather than whole-sentence examples. JavaScript tests cover every operation and refuse stale scroll state.

The command to create `Sage Tests` on the Desktop now compiles to the existing verified `CreateFolder` action. The destination comes from the current user's home directory; names with path separators, `.` or `..` are rejected.

Four fixed local Chrome pages remain supported: new tab, history, downloads, and bookmarks. These routes do not read the displayed page contents.

## Remaining deterministic route gaps

- BASIC browser actions still unsupported: close/reopen/switch tabs, refresh, back/forward, add a bookmark, find-in-page, copy a link, and paste clipboard content (commands 042–046, 051–053, 055–057). Relative scroll down (047) and scroll-to-top (048) are supported. The remaining gaps need tab/session history, find/clipboard, or DOM capabilities with precise target binding and readback.
- Screenshots and editor shortcuts remain unsupported (BASIC 062–070). They need native capture/clipboard/editor capabilities, app or window identity, and a readback path.
- File-manager commands remain unsupported (BASIC 071, 073–075, and 077–078, plus opening the latest screenshot in 064). Creating a specifically named Desktop folder (072) and opening Trash (076) are supported. Other prompts need selected-item identity, ordering/search behavior, or an exact destination; the compiler must not guess these.
- System controls, media, and window management remain unsupported (BASIC 079–089 and 094–099). Volume, brightness, focus, appearance, lock, speech, media playback, and broader window controls do not have the corresponding registered, verified action routes in this evaluation.
- Questions about current on-screen content or the foreground app lack a fresh observation route (BASIC 092–093).
- Showing the desktop has no verified macOS window-management route (BASIC 020).
- Date, time, and arithmetic questions are handled by bounded direct answers (BASIC 090, 091, and 100).
- Most MEDIUM workflows (102–200) and all HARD workflows (201–250) need multi-step app/browser operations, external services, local search or editing, user decisions, and recovery paths that are not yet represented as complete verified plans.
- MEDIUM 104 is still partial: it opens Spotify but does not play the requested playlist.

## Model and execution metrics

No model outputs were collected. `model_evaluation_count` is zero and `command_accuracy_percent` is `null`; the current failure rows identify deterministic compiler coverage gaps and are not model-specific failures. Execution attempts are also zero, so execution success and failure percentages are `null`. The prior local inventory showed one Ollama model, `qwen3.5:0.8b-q8_0`, with no active inference process. No model was run for this pass.

An older, separate one-model artifact for the same `Commands.txt` hash used `sage-small:latest`, which is no longer installed. It reports 237/250 structurally valid outputs (94.8%). A posthoc static review found 10 clearly mismatched plans among the parse-valid outputs; the other 240 commands remain semantically unreviewed, so this is not a complete accuracy or task-success rate. No actions ran. That probe's p50 inference latency was 5,882 ms combined (BASIC 4,003 ms, MEDIUM 6,059 ms, HARD 6,768 ms). Keep these historical model timings separate from the current deterministic route timings; the currently installed Qwen model has not been benchmarked here.

The 13 structural failures in that older run were 11 outputs cut off at the 512-token limit and two browser URLs rejected by validation (one malformed absolute URL, one relative URL). They are listed with exact command IDs in `HISTORICAL_MODEL_FAILURES.md` and preserved in `historical_model_failures.csv`. Ten additional parse-valid but clearly wrong plans are documented in `historical_semantic_failure_examples.csv`; examples include a tab-close request that opened YouTube, an email search that searched YouTube, and an ungrounded claim about which audio was playing.

## Latency

All 250 route decisions completed below 500 ms. BASIC p50/p95/max was 30/126/291 µs; MEDIUM was 36/68/160 µs; HARD was 34/58/64 µs; combined was 34/72/291 µs. In the production engine, deterministic intent compilation is attempted before model planning, so covered requests can skip that planner round trip. However, 46 BASIC requests remain unsupported by deterministic routes. This measures local routing and schema checks only; it does not measure action completion, and no end-to-end action time under 500 ms has been established. The JSON uses `route_decisions_under_500ms` to make that scope explicit.

## Verification record

- Evaluator compile check passed with `cargo check --offline -p sage-core --example intent_coverage`; a fresh run processed all 250 numbered commands under their headings.
- Targeted Rust intent test for generalized browser tab-control phrasing/state: 1 passed, 0 failed. A prior broader intent run passed 34 tests.
- Browser companion JavaScript tests: 51 passed, 0 failed (about 143 ms); browser background syntax check passed.
- No model inference or live browser action was run.
- A separate browser lifecycle reconnect test from the previous pass remains unverified after it was interrupted during a CPU-intensive reconnect case.
