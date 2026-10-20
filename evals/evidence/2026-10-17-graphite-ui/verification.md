# Graphite macOS interface — 17 October 2026

The user's follow-up replaces the teal main-window treatment with a restrained neutral design. Persistent **Goal builder** and **Copy a file** sidebar entries were removed. Their existing reviewed flows remain available from native File-menu commands. The sidebar now contains the brand, New chat, search, conversations and Settings. Secondary completed-task actions use an overflow menu.

The main window uses neutral graphite surfaces, a darker sidebar, tonal cards, quiet borders, a raised brand mark, clearer typography and a centered two-row composer on the start page. Primary send controls use a light neutral fill. Cyan is reserved for focus/active accents; floating notification glass retains its earlier texture and palette. Background visuals are static, and interactive hover animations honor Reduce Motion. Settings describes user-visible availability without the tokenizer/kernel implementation details.

Saved history is loaded through **Load previous chats** in the sidebar. The composer no longer has a persistent protected-history action above the input. A task waiting for protected storage still shows meaningful progress. The placeholder is **Describe a task…**, preserving the distinction between supported local tasks and unavailable local model answers.

## Checks

- The full native source builds with the installed macOS 26.5 SDK and SwiftPM native build engine. The final development app was packaged and passed deep/strict ad-hoc signature verification.
- The production theme passed contrast checks in both Aqua and Dark Aqua: muted text against main/card surfaces and the accent against the canvas meet 4.5:1; primary action text meets 7:1. The checks also require neutral main surfaces and preserve the floating notification accent. They do not qualify every accessibility state or replace native review.
- Native computer use inspected the graphite home screen and a populated, verified DOCX task. The first graphite build still showed the old history link above its composer. The final source moves it to the sidebar and builds successfully; the Mac locked before the last window check. Current inspection status and exact source/binary digests are in `manifest.json`.

Build logs and larger visual artifacts stay under the external build cache's `qa/graphite-ui` directory. The checkout remains about 34 MiB including Git history. Full redesign/release qualification remains open.

## Follow-up after the user's unlock — 17 October 2026

Computer use launched the saved-model-connections checkpoint package and visibly inspected its graphite home window. The final **Load previous chats** placement in the sidebar, simplified navigation, raised brand mark and centered composer were present. The **Model answers** settings card was also inspected. The app executable was unchanged from the saved-connections manifest (`61e78e9df2ba3aa001e43be5cc53620d332478b14295ae38c7efffae262916a2`). This advances the home-window inspection boundary without changing the original checkpoint's hashes.

Loading protected model settings stalled in the older Keychain backend, so the editor and credential flow were not accepted. The app was returned to its home window. The later rebuilt Core uses a revised backend and bounded responses; its native recheck remains pending because the Mac locked again. See [the planning and Keychain follow-up](../2026-10-17-dependency-plans/verification.md).

The final planning/Keychain package was subsequently launched and raised successfully. Computer use displayed the current graphite home screenshot with the final sidebar layout and connected Core. Sage was left on that window for the user; the new credential backend was not exercised during this final display. Exact final package hashes are in the follow-up manifest.
