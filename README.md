# Sage

Sage is a local-first macOS desktop agent with a SwiftUI/AppKit client and a Rust authority broker. macOS is the only supported desktop platform while the native runtime rebuild is in progress. **This checkout is not a qualified production release.** The [implementation ledger](docs/v3/implementation-ledger.md) tracks current work and evidence.

Every executable request follows the same authority path. Connect one explicitly selected on-device LLM through Chat Completions or Responses; keyless exact loopback is supported. Hosted endpoints require approval of each exact data release. Normal runs stop on failure without changing models, protocols or executors. The first-party candidate remains experimental and is not started by the app:

```text
Native intent and explicit scope
  → permission-filtered context → supported local intent or explicitly configured model
  → typed action proposal → prepared target and preview → policy/approval
  → single-use execution grant → execution → independent observation
  → verification and encrypted journal → next conversation turn
```

Models are untrusted planners. They cannot grant access, install policies, supply their own success test or silently send local data to a provider.

## Current capabilities

- Bounded model-free local commands for files, website opening, explicit Mac controls, and exact text insertion into the focused field of an opened app; iterative verified tool results, cancellation and task continuation.
- Structured plans of up to 32 actions with validated prerequisite indices and a shared run budget. Ready steps reuse the plan; compatible local reads can pipeline. A later file write can concatenate literal parts and full text from verified reads in that plan, without an intermediate model call. Each step still receives fresh preparation, policy and verification; interpreting new results requires reasoning.
- Explicit file read/create scopes, bounded directory discovery and recursive filename/text search, file copy/move/content comparison, protected internal assets, handle-based operations, exact approval for deletion, move and overwrite, and guarded Undo. Search stays inside a selected folder and skips protected paths and symlinks. Supported PDFs and Office documents are parsed for embedded text; scanned-document OCR and image interpretation are unavailable. Atomic no-clobber moves use the macOS filesystem primitive.
- `read_file` and bounded folder search extract PDF page text, Word paragraphs, PowerPoint slides, and Excel/OpenDocument spreadsheet cells through a separate helper. The macOS helper uses App Sandbox and process limits. Results keep page/paragraph/slide/sheet-cell locations and remain untrusted reference text. Scanned-page OCR, PDF bounding boxes, and image/chart interpretation are unavailable.
- Explicit screen questions can include native accessibility controls and, when a default-off setting is enabled, one foreground-window capture processed by local macOS Vision OCR. The capture is bounded, skipped when the focused field is marked secure, and the same app/window/focus are rechecked before the OCR result is returned. Images are never saved. OCR regions are untrusted and require Accessibility plus Screen Recording access. Visual semantics and general screen highlighting are unavailable.
- Public HTTPS fetch with bounded bodies, public-address validation and DNS pinning.
- User-paired same-origin navigation and exact-label link following, plus checkbox, switch, radio, textbox, searchbox, and native dropdown changes with fresh browser verification.
- Explicit on-demand inspection of a named signed foreground app or active paired page. Paired GET search resolves one uniquely labeled search field, approves its exact same-origin query URL and verifies navigation; a later inspection is needed to describe results.
- Application launches are bound to a prepared Mac bundle path and code signature.
- A complete direct request to open one browser tab authorizes only its exact URL and signed browser, without a duplicate Sage confirmation. Model-proposed navigation and page interactions keep their existing exact approvals; macOS Accessibility is checked separately.
- Successful task completions and terminal task failures show the existing frosted teal notification overlay. It displays generic copy and keeps responses and error details inside Sage's conversation.
- Prepared Mac text entry binds the signed process, authenticated native session, labeled focused field, window, existing value digest and UTF-16 selection. The model-free `open <app> and write exactly: <text>` command uses this same path. Exact approval permits one insertion attempt; an independent read must confirm the resulting digest and cursor. Field contents stay in the native adapter. App handlers may cause external effects beyond that readback.
- Prepared Mac checkbox and switch changes bind an exact semantic label to the signed process, focused window and retained accessibility object. Exact approval permits one press; a separate Boolean readback must match the same binding. Mixed states, changed targets and already-satisfied values are refused. Permission-enabled native acceptance remains open.
- Prepared Mac accessibility-control activation binds the signed application, process, window/document, focused element and actual control object before approval. The approval includes bringing that app forward. Dispatch rechecks the same target, presses it once and separately observes the requested visibility transition; it does not verify external commitments. Live native activation still requires platform acceptance with Accessibility permission.
- SQLCipher history and recovery artifacts, scoped FTS memory, typed reviewed memory search/save/correction/forget, lineage-aware forgetting, reviewed skill drafts and scoped durable schedules. See [memory management](docs/SAGE_MEMORY_MANAGEMENT.md) for scope, pagination and retention boundaries.
- Protocol v2 with role-separated mutual authentication, exact approvals, worker-bound grants, first-party fail-closed authorization and protected audit checkpoints.

Mac Settings now supports up to eight saved Chat Completions or Responses model connections, explicit selection/off/reconnect, editing and key removal. Metadata lives in SQLCipher; endpoint-bound keys live in private local files and load lazily. Saving contacts no service. Each remote request still needs approval of its exact serialized bytes, excluding the key; changing the active connection revokes held approvals and model futures. An explicit environment-configured startup connection remains available for development. See [model setup](docs/model_setup.md) for recovery and evidence limits. The Qwen3.5 stack remains an unadmitted evaluation candidate; no first-party local model is selected by product startup. General-purpose native UI automation, structured browser submission/upload/download operations, arbitrary code execution, privileged operations, WASM/MCP tools and full voice qualification remain unavailable. Paired-browser support includes same-origin URL navigation, exact-label link following, Boolean control changes, bounded text entry, exact-option selection, bounded scrolling and prepared activation of buttons, tabs and menu items. Exact approval binds the origin, document and action details. A control activation also binds the actual DOM node and requires an independently observed visibility transition. Page handlers can submit data or cause other website effects; verifying a UI change does not prove an external commitment succeeded. Broker/model/network/native process isolation is unfinished.

## Build and run

Build requirements: macOS 14+, Rust **1.89.0**, Swift 6.1+, `protoc`, Clang/libclang for SQLCipher pre-update bindings, Python 3 and Node.js. XCTest requires a full Xcode installation. If libclang is outside the toolchain's search paths, set `LIBCLANG_PATH` to its containing directory.

```sh
make build-dev
make run-macos
```

The development launcher supplies the built core path and passes IPC bootstrap material over an anonymous pipe. Settings, model credentials and database keys use ordinary local files owned by your account; opening saved chats or settings does not call Keychain. See [model setup](docs/model_setup.md) for provider configuration and storage details.

### Build cache size

Make targets and Mac packaging keep Rust artifacts and Swift dependencies outside the checkout, under `~/Library/Caches/Sage/build/<checkout-id>/` on Mac or `${XDG_CACHE_HOME:-~/.cache}/Sage/build/<checkout-id>/` on Linux. Set `SAGE_BUILD_CACHE_ROOT` to choose another location; existing `CARGO_TARGET_DIR` and `SAGE_SWIFT_SCRATCH_PATH` overrides are respected. Release packages are generated only when packaging is requested.

Use the wrapper for individual build commands:

```sh
./scripts/with-build-cache.sh cargo check --workspace --locked
./scripts/with-build-cache.sh swift build --package-path apps/macos
```

`make clean` clears this checkout's compiled artifacts. A build after cleaning recompiles them. Plain Cargo and Swift commands use their own default cache paths unless explicitly configured; use the wrapper to keep generated output outside the source folder.

## Explicit local Mac commands

These local commands use no reasoning model:

```text
open application "TextEdit"
quit application "TextEdit"
open a new tab in chrome and open youtube.com
open https://example.com in chrome
open chrome and search youtube
search "café & C++ tutorials" in chrome
type "Hello" into text field "Draft" in "My Editor"
set checkbox "Show grid" in "My Editor" to on
click button "Preferences" in "My Editor" to show group "Settings"
press button "Cancel" in "My Editor" to hide group "Settings"
```

Use the actual application name or bundle identifier and exact accessible control labels. Quitting requires approval for the exact signed process, uses a normal quit request, and verifies that the app exited. Sage leaves save prompts open and never force-quits. The text field must already be focused in the current external application. Control activation requires an explicit visible/hidden result. Commands still need ordinary target preparation, required OS permission and independent verification. Native text/control changes and model-proposed browser actions still need their exact action approval. Settings → Permissions offers **Enable Accessibility…**; approve any macOS permission yourself and return to Sage to refresh the status.

Website opening uses the installed signed browser and verifies a newly selected tab at the requested public HTTPS address. The exact direct request authorizes that one tab without a second Sage prompt; macOS Accessibility is still required. It does not require the browser extension or a reasoning model. Page controls still use the separately paired companion. Opening a tab does not establish that the website finished rendering. The [real Chrome task and latency checkpoint](evals/evidence/chrome-opening/verification.md) records the current permission/lock blocker and distinguishes measured signature work from complete task time.

The literal grammar accepts at most 4 KiB and eight steps. `and` joins independent steps; `then` adds a dependency barrier. Quoted values remain literal, with no escape expansion. An unsupported clause or qualifier rejects the entire local parse instead of executing a recognized prefix. Requests outside this grammar require an explicitly configured model. Native mutations never execute from an unfinished speech prefix. General application compatibility remains under qualification.

## Reusable skills and task controls

Sage can draft reusable skills from fully verified tasks in the current conversation. The native Inputs editor and a connected planner can propose typed text, number, integer and Boolean parameters bound to existing action fields. Review the recorded steps, parameter uses and defaults in Settings before enabling a draft. Saved versions contain no execution grants; changing or deleting a referenced skill stops further skill dispatch. Improved drafts keep earlier reviewed versions available.

Reviewed skills appear in the planner's current catalog. The planner can select skills with arguments and dependencies; Core expands them into the same bounded action graph used for ordinary tasks. Settings also supports ordered saved compositions with per-skill inputs. **Preview steps** substitutes the supplied values without performing actions. This is a proposed-step preview, not an isolated simulation of application behavior.

The default assistant shortcut is a quick tap and release of **⌘ + ⌥**. Additional keys, modifiers, mouse actions and long holds cancel activation. Existing saved shortcut preferences are retained, and regular hotkeys provide a fallback when global event monitoring is unavailable. An optional animated desktop companion is available in Settings. Weekly schedules use the Mac's local calendar time. **Stop all** in the main window or menu bar signals every active run, fences pending submissions and saves the stopped control scopes; completed effects remain in their task records.

A configured planner can search conversation titles and propose exact rename, pin, archive or restore changes using the returned record IDs and digests. These tools read metadata; messages remain separate. It can also inspect saved model connection metadata and request explicit selection of an existing connection or disabled mode. Each operation follows normal broker approval and fresh storage verification. Model selection finishes that management request and applies to future requests; saving a selection does not test model readiness or prove offline inference.

The planner can propose a background task with a once, interval, weekly, folder-change or file-condition trigger. Approval shows the exact instructions, future folder access, expiry and run limit. Saving it creates a separate future task; it does not run the instructions immediately. Each firing checks its remaining authority, and additional access pauses for approval. Creation and a one-run condition-triggered read have been exercised in an isolated native preview using a scripted provider; real-model schedule planning remains under qualification.

Successful read-only requests display their answer after all actions are independently verified; mutation requests retain the concise execution result. The selected Qwen 3.5 2B model has completed native saved-connection inspection. Its schedule planning currently fails validation, so schedule creation with that model is not yet qualified.

Local planners now discover a bounded set of argument schemas before proposing operations. Schema selection creates no permission or execution result. Structural errors can receive at most two correction turns; transport failures and unoffered operations fail explicitly. The current 2B model still has planning and ordinary-chat failures under this protocol; successful schema parsing is not task accuracy.

**File → Devices…** stores explicit device types, names, sharing routes and defaults in encrypted local storage. Names come from each user's profile; the app ships without a saved recipient. **File → Send to iPhone…** prepares a file or HTTPS link for the system AirDrop picker and displays the saved iPhone's chooser hint. The current flow requires choosing the recipient and reports only the completion macOS actually returns. The iPhone companion and remote Mac control remain under implementation; see the [device companion boundary](docs/SAGE_DEVICE_COMPANION.md).

The shared [companion transfer core](crates/sage-companion/README.md) has authenticated file/link packets, explicit reviews, bounded streaming, replay protection, Stop and durable readback receipts. Core retains paired streams for feature-negotiated native owners, with shared quotas and disconnect/revocation settlement. **File → Share with paired device…** presents exact sender/receiver reviews and receipt outcomes. Its **Received items** view loads committed records after relaunch, with bounded revision-checked pages, separate link review/opening and verified file-copy export. Items can be moved to **Recently deleted**, restored, or permanently deleted after an exact review; replay tombstones remain. Encrypted loopback, storage recovery and presentation checks pass; native interface acceptance, protected storage policy and physical iPhone acceptance are tracked separately.

The [84-capability ledger](docs/SAGE_FEATURE_ROADMAP_84.md) tracks the full requested scope and the work that remains.

## Mac dictation

Use the dictation shortcut shown in Settings → Universal dictation after focusing a supported text field. You can also enable **Show microphone beside editable fields** there; Accessibility permission is required for that control. Click it to start dictation and click again to finish. Its menu offers Cancel and Hide. The field microphone respects screen-observation app exclusions. Recognition stays on device, and Sage refuses insertion if the original field, text or cursor selection changed. Live app/microphone compatibility remains under qualification.

## Checks and evidence

With full Xcode:

```sh
make verify
```

Individual checks:

```sh
./scripts/with-build-cache.sh cargo fmt --all -- --check
./scripts/with-build-cache.sh cargo clippy --workspace --all-targets --locked -- -D warnings
./scripts/with-build-cache.sh cargo test --workspace --locked
./scripts/with-build-cache.sh swift build --package-path apps/macos
./scripts/with-build-cache.sh swift test --package-path apps/macos
node --test integrations/browser/background.test.mjs
python3 -m unittest discover -s scripts -p 'test_*.py'
./scripts/check-repository.sh
python3 scripts/check-v2-release.py
```

On a Mac with Command Line Tools but no XCTest, `python3 scripts/check-macos-signatures.py` exercises read-only signing checks against the compiled production adapter. It does not launch applications or qualify the full native flow. Full XCTest and platform acceptance remain separate requirements.

If the selected SDK reports a missing `SwiftUIMacros.StateMacro` plugin, choose an installed SDK compatible with the toolchain. On the current development host the complete Mac app builds with the installed 26.5 SDK and SwiftPM's native build engine:

```sh
./scripts/with-build-cache.sh swift build --package-path apps/macos --sdk /Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk --build-system native
```

Packaging accepts the same choice through `SAGE_MACOS_SDK` and `SAGE_MACOS_SWIFT_BUILD_SYSTEM=native`. The native build engine is deprecated upstream; this is a host workaround, and it does not supply the missing XCTest framework.

To package an ad hoc signed debug `.app` for native checks without generating a disk image:

```sh
SAGE_MACOS_CONFIGURATION=debug SAGE_MACOS_PACKAGE_FORMAT=app ./scripts/package-macos.sh
```

This creates `dist/macos/<architecture>/development/Sage Development.app`. Its separate bundle identifier keeps preferences apart, and its data is stored in `~/Library/Application Support/Sage Development/<bundle-path-id>/`. Each installed copy has a separate profile so QA bundles or stale Core processes cannot share its database or IPC socket. A debug build can select an empty private directory with `SAGE_DEVELOPMENT_DATA_DIRECTORY`; a profile marker prevents accidental reuse of unrelated folders. Each profile has its own private credential directory for database keys, audit anchors, model keys and peer keys. Production files are never copied or used as a fallback. Release builds reject development-profile overrides. App-only packaging cannot be notarized; signed distribution and live feature qualification remain separate checks.

An ad hoc development signature changes when the executable changes. macOS can then reject the previous build's Accessibility grant. Keep the same packaged app throughout a native check. At startup, Sage now warms Chrome's signed bundle identity on a low-priority background task; this does not launch Chrome, read page content or request Accessibility. A ready cache entry is still checked against current bundle metadata before reuse, and the running process is validated again. Release packaging requires `SAGE_MACOS_SIGN_IDENTITY` to name a persistent signing certificate, and fails before building or replacing an app when it is missing. Use the same certificate identity and bundle identifier across updates. Debug packages can also use that configured identity. This preflight checks configuration; actual certificate availability, signing, notarization and permission persistence across installed updates still require qualification. See [Apple's signing requirements](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements).

Sage requests Accessibility at first use of a supported control feature or explicit setup. It records the attempt, checks the OS grant on every use, and offers System Settings after denial or revocation. That history never grants access. Startup, passive observations and readback do not open permission prompts. Microphone and speech requests use their OS `notDetermined` states.

`python3 scripts/test-document-worker-sandbox.py` exercises a real signed sandboxed helper on macOS. It checks a DOCX round trip, malformed requests, memory limits and denials for host-file access, network and subprocess creation. The optional probe feature is absent from ordinary packaged workers.

The fixed [100-workflow specification](evals/workflows.json) requires five measured runs per workflow. `scripts/evaluate-v2-report.py` validates measured reports; it does not fabricate missing results. A passing build or fixture test does not establish actual model inference, Chrome pairing, microphone behavior or production security.

## Source map

| Path | Role |
|---|---|
| `apps/macos` | Native macOS client and platform adapter |
| `crates/sage-core` | Conversation, authority, context, storage, scheduling and execution routing |
| `crates/sage-protocol`, `proto/sage/ipc/v2/sage.proto` | Canonical protobuf v2 contract |
| `crates/sage-browser-worker`, `integrations/browser` | Role-separated browser host and paired extension |
| `docs`, `evals`, `scripts` | Architecture, implementation records, evaluation and release checks |

VM execution and privileged installation remain unavailable; Sage does not package placeholder helper binaries for those capabilities.

Rust bindings are build-generated. The matching Swift binding is checked in. Regenerate it with protoc-gen-swift **1.38.1**:

```sh
PROTOC_GEN_SWIFT=/absolute/path/to/protoc-gen-swift make protocol
```

The v2 schema is the only protocol source used by the current build. Clients and core must ship together; a protocol mismatch must refuse execution.

## Local state and release

State lives under `~/Library/Application Support/Sage/`. SQLCipher stores history, memory, task state, audit records and private recovery artifacts. Keys use owner-only files in the profile’s `credentials/` directory. The current database is `local-state.db`; earlier `sage.db` files and their recovery data are preserved separately and are not opened through Keychain. New saved model keys are bound to their connection identity and full endpoint; older legacy provider entries are not imported or read. Mac transport credentials are separate owner-only `ipc-auth-v2.key` and `browser-ipc-v2.key` files; signed IPC component identity is still a production gate.

Interrupted effects are reconciled before retry. Old grants are revoked on restart. Audit checkpoints detect anchored tampering and truncation; they do not protect against a compromised OS or administrator.

Local preview packages can be built with `make package-macos`. Signing, notarization, installation acceptance and safe updates are separate requirements. No current test result authorizes publication:

```sh
make release-ready
```

This intentionally fails while the [qualification gates](evals/release-gates.json) remain pending. Public tag releases require current evidence; manual development packaging cannot invoke the publication job.

- [Sage architecture and source map](docs/architecture.md)
- [Implementation ledger](docs/v3/implementation-ledger.md)
- [Threat model](docs/v2/threat-model.md)
- [Migration and evaluation](docs/v2/migration-and-evaluation.md)
- [Model setup](docs/model_setup.md)
- [Troubleshooting](docs/troubleshooting.md)
