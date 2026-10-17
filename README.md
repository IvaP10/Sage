# Sage

Sage is a local-first macOS desktop agent with a SwiftUI/AppKit client and a Rust authority broker. macOS is the only supported desktop platform while the native runtime rebuild is in progress. **This checkout is not a qualified production release.** The [implementation ledger](docs/v3/implementation-ledger.md) tracks current work and evidence.

Every executable request follows the same authority path. The first-party local model remains unavailable until its package and isolated worker pass admission. Users can explicitly configure the OpenAI Responses API provider; each outbound model request pauses for exact data-release approval:

```text
Native intent and explicit scope
  → permission-filtered context → supported local intent or explicitly configured model
  → typed action proposal → prepared target and preview → policy/approval
  → single-use execution grant → execution → independent observation
  → verification and encrypted journal → next conversation turn
```

Models are untrusted planners. They cannot grant access, install policies, supply their own success test or silently send local data to a provider.

## Current capabilities

- Bounded model-free local intent paths, iterative verified tool results, cancellation and task continuation.
- Explicit file read/create scopes, bounded directory discovery and recursive filename/text search, file copy/move/content comparison, protected internal assets, handle-based operations, exact approval for deletion, move and overwrite, and guarded Undo. Search stays inside a selected folder and skips protected paths and symlinks. Supported PDFs and Office documents are parsed for embedded text; scanned-document OCR and image interpretation are unavailable. Atomic no-clobber moves use the macOS filesystem primitive.
- `read_file` and bounded folder search extract PDF page text, Word paragraphs, PowerPoint slides, and Excel/OpenDocument spreadsheet cells through a separate helper. The macOS helper uses App Sandbox and process limits. Results keep page/paragraph/slide/sheet-cell locations and remain untrusted reference text. Scanned-page OCR, PDF bounding boxes, and image/chart interpretation are unavailable.
- Explicit screen questions can include native accessibility controls and, when a default-off setting is enabled, one foreground-window capture processed by local macOS Vision OCR. The capture is bounded, skipped when the focused field is marked secure, and the same app/window/focus are rechecked before the OCR result is returned. Images are never saved. OCR regions are untrusted and require Accessibility plus Screen Recording access. Visual semantics and general screen highlighting are unavailable.
- Public HTTPS fetch with bounded bodies, public-address validation and DNS pinning.
- User-paired same-origin navigation and exact-label link following, plus checkbox, switch, radio, textbox, searchbox, and native dropdown changes with fresh browser verification.
- Application launches are bound to a prepared Mac bundle path and code signature.
- Prepared Mac accessibility-control activation binds the signed application, process, window/document, focused element and actual control object before approval. The approval includes bringing that app forward. Dispatch rechecks the same target, presses it once and separately observes the requested visibility transition; it does not verify external commitments. Live native activation still requires platform acceptance with Accessibility permission.
- SQLCipher history and recovery artifacts, scoped FTS memory, lineage-aware forgetting, reviewed skill drafts and scoped durable schedules.
- Protocol v2 with role-separated mutual authentication, exact approvals, worker-bound grants, first-party fail-closed authorization and protected audit checkpoints.

Product startup selects `OpenAIResponsesProvider` only when `SAGE_OPENAI_API_KEY` is explicitly present in the Core process environment; otherwise it selects `UnconfiguredModelProvider`. The remote provider uses the Responses API with `store:false`, and Sage requires a fresh exact data-release approval before each request. The approval preview and digest cover the same serialized request body sent to the endpoint; the API key is excluded. Setup is currently through environment variables, not the settings UI. The Qwen3.5 implementation remains an offline evaluation candidate: no real checkpoint has been admitted, and its persistent generation lane is still in-process rather than an isolated worker. General-purpose native UI automation, structured browser submission/upload/download operations, arbitrary code execution, privileged operations, WASM/MCP tools and full voice qualification remain unavailable. Paired-browser support includes same-origin URL navigation, exact-label link following, Boolean control changes, bounded text entry, exact-option selection, bounded scrolling and prepared activation of buttons, tabs and menu items. Exact approval binds the origin, document and action details. A control activation also binds the actual DOM node and requires an independently observed visibility transition. Page handlers can submit data or cause other website effects; verifying a UI change does not prove an external commitment succeeded. Broker/model/network/native process isolation is unfinished.

## Build and run

Build requirements: macOS 14+, Rust **1.89.0**, Swift 6.1+, `protoc`, Clang/libclang for SQLCipher pre-update bindings, Python 3 and Node.js. XCTest requires a full Xcode installation. If libclang is outside the toolchain's search paths, set `LIBCLANG_PATH` to its containing directory.

```sh
make build-dev
make run-macos
```

The development launcher supplies the built core path. It passes IPC bootstrap material over an anonymous pipe. Startup does not prompt for Keychain access; protected history is unlocked when explicitly requested. See [model setup](docs/model_setup.md) for the optional remote provider, its approval behavior, and the unadmitted first-party local model.

### Build cache size

Make targets and Mac packaging keep Rust artifacts and Swift dependencies outside the checkout, under `~/Library/Caches/Sage/build/<checkout-id>/` on Mac or `${XDG_CACHE_HOME:-~/.cache}/Sage/build/<checkout-id>/` on Linux. Set `SAGE_BUILD_CACHE_ROOT` to choose another location; existing `CARGO_TARGET_DIR` and `SAGE_SWIFT_SCRATCH_PATH` overrides are respected. Release packages are generated only when packaging is requested.

Use the wrapper for individual build commands:

```sh
./scripts/with-build-cache.sh cargo check --workspace --locked
./scripts/with-build-cache.sh swift build --package-path apps/macos
```

`make clean` clears this checkout's compiled artifacts. A build after cleaning recompiles them. Plain Cargo and Swift commands use their own default cache paths unless explicitly configured; use the wrapper to keep generated output outside the source folder.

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

State lives under `~/Library/Application Support/Sage/`. SQLCipher stores history, memory, task state, audit records and private recovery artifacts. Keys use macOS Keychain; legacy provider credentials may remain there but product inference does not read them. Mac transport credentials are separate owner-only `ipc-auth-v2.key` and `browser-ipc-v2.key` files; signed IPC component identity is still a production gate.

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
