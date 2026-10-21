# Failure analysis

## Coverage

The evaluator found 250 numbered commands under the expected headings: BASIC 100, MEDIUM 100, and HARD 50. BASIC has 39 complete action routes and 3 direct answers, for 42/100 (42%) deterministic resolution. MEDIUM has 1 complete action route, 1 partial route, and 98 unsupported prompts. HARD has 50 unsupported prompts. Combined, there are 40 complete action routes, 3 direct answers, 1 partial route, 206 unsupported prompts, and 0 action-schema failures. Deterministic resolution is 43/250 (17.2%).

The added generic `open_user_folder` route now handles Downloads, Documents, and Trash/Recycle Bin. It accepts only a typed standard-folder enum and binds execution to signed Finder; it grants no folder-content read access. Commands 018, 019, and 076 now pass route and schema validation without inference.

The remaining route failures cluster around browser tab/window/history/download controls, screenshots and clipboard, desktop/window actions, system settings and audio, app-specific media/calendar/mail/chat operations, document editing, and multi-app workflows. Those actions need registered brokered tools and trusted verification. Adding more prompt-specific phrase cases would not supply those missing execution capabilities.

## Latency

All 100 BASIC route decisions are below 500 microseconds. BASIC p95 is 142 microseconds and its maximum is 470 microseconds. Combined p95 is 77 microseconds and maximum is 470 microseconds. These are route-selection measurements only; they do not establish that Finder or another external operation completes under 500 ms.

## Single-model diagnostic before the folder capability

The earlier one-command check used only `qwen3.5:0.8b-q8_0` for command 018. It returned a structurally valid answer with no actions, speculated about missing path authorization, and took 11,487 ms. That failure identified a missing tool contract, not a need to switch models. After adding the folder capability, the same command compiles and validates in 22 microseconds without a model request. No further inference was run.
