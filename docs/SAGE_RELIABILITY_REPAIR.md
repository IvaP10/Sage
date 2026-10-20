# Sage practical reliability repair

User objective: fix the failures identified in the October 19 audit, use one
explicitly selected on-device LLM API, perform real operations, and report
failures without provider, protocol, execution, or success fallbacks.

Current worktree, including the pre-existing uncommitted changes, is the source
baseline. This document is a work ledger, not a completion or release claim.

## Requirements and acceptance

| ID | Requirement | Evidence needed | State |
| --- | --- | --- | --- |
| R01 | A usable selected local model, with truthful unavailable state | Real configured server completes an answer and a tool-driven task | Ollama `sage-small` installed; native API diagnostic answered correctly; installed Sage check pending |
| R02 | Ordinary browser search wording | Parser regression plus installed Sage completes `open chrome and search youtube` | Parser and Core/native-adapter contract cover the exact request; installed run pending |
| R03 | Effective Accessibility access for the installed build | Sage reports allowed and performs its own native action | New copy installed in ~/Applications; its explicit Accessibility grant is pending |
| R04 | Installed app matches tested source | Package source/binary manifest and live build identity | Source 1288a6d7dec2 packaged, signed ad hoc, six installed binaries hash-verified |
| R05 | Working browser companion registration | Selected extension authenticates to this core | Compiled registration and Setup UI shipped with companion files; live pairing pending |
| R06 | One profile across app, core, browser relay and keys | Profile-routing tests plus live pairing | Four worker contracts pass, including exact profile/shim routing and unsafe registration rejection |
| R07 | Normal browser URLs including search queries | Rust/Swift policy tests and live query navigation | Rust and standalone Swift URL contracts pass; installed query run pending |
| R08 | Complete browser search/control flow | Inspect page, fill/search, verify results with the active document | Explicit inspection, editable combobox entry and prepared same-origin GET search implemented; 42 browser contracts pass |
| R09 | Reliable, bounded navigation verification | Cold/warm Chrome opens; wrong URL and timeout fail honestly | Verification window corrected; real Chrome check pending |
| R10 | Real OS readiness, not socket availability | Permission denial prevents advertising/dispatching controls | Readiness, live revocation and legacy-client refusal regressions pass; socket presence never grants AX tools |
| R11 | Grounded observe-act-observe planning | Model can request scoped live app/page observations | Named app and paired page inspection tools implemented; installed acceptance pending |
| R12 | Specific failures and accurate dispatch settlement | Pre-dispatch denial stays failed; uncertain dispatch is never retried | Specific UI errors and correlated no-dispatch settlement/restart regressions pass |
| R13 | Local-server API compatibility | Keyless loopback Chat/Responses tests and real server | Native Ollama, Chat Completions and Responses are explicit routes; loopback keyless and complete-response contracts pass |
| R14 | Compact bounded model requests | Measured payload reduction; only available tools in schema | Same 27-tool context reduced from 61,373 to 34,570 bytes, with model-visible argument signatures retained |
| R15 | Inspectable diagnostics and honest acceptance | Private runtime log, native checks, source tests, live workflow evidence | Core log capture implemented; full XCTest requires Xcode |

The custom first-party candidate runtime remains experimental. Normal startup
must not spawn a health-only inference worker or imply a bundled model is ready.
Local dictation and synthesis remain optional OS features; no external STT/TTS
service is introduced.

## Current external constraints

- The user unlocked the Mac and authorized a small Ollama download. It locked again before the corrected build could launch. A fresh unlock and access-confirmation request is pending.
- Ollama is listening only on 127.0.0.1:11434 with cloud disabled, one loaded model and one inference request at a time. `qwen3.5:0.8b-q8_0` is 1,019,201,423 bytes. `sage-small` references the same weights and stores an 8,192-token context configuration; other existing models were preserved.
- The Mac has no persistent signing certificate. The old app's Accessibility
  record approves a different ad hoc code hash from the running package.
- The active toolchain is Command Line Tools. `swift test` fails because XCTest
  is absent; standalone native contracts and the SDK 26.5 product build can run.

These constraints do not justify skipping independent source repairs. Completion
requires the installed real workflows, not just a build, mocks, a shorter timeout,
or a successful operation performed by Computer Use outside Sage.

## Validation record

- Baseline audit: Rust workspace, 35 browser contracts, native contract runner,
  repository guard and native product build passed; all 22 release gates pending.
- Initial model changes: 502 Core tests passed, one old loopback test expected
  a remote data-release approval. That test was updated for the selected local
  provider contract; hosted approval coverage remains separate.
- Protobuf generator was built in the external build cache. The new adapter
  effect-state field is generated from the v2 schema, not hand-edited.

Further results must name the source state and distinguish mocked API/native
contracts from a real local model, installed Accessibility, paired Chrome,
page rendering, and final task verification.

## Installed build and real model checkpoint

- Installed app: `/Users/ivanpadeliya/Applications/Sage Development.app`.
- Runtime source ID: `1288a6d7dec26727be3484fc063b8201b4a48f39bc36f16e72ec6aa5a0dd55bf`.
- The package and installed copy both pass deep, strict code-signature verification;
  hashes of all six executables match the external package manifest.
- The first build's runtime feature used a colon, which the authenticated feature
  syntax rejects. Its real launch failed. This was corrected to a period and a
  full authenticated-handshake regression was added. The corrected build has not
  yet had an unlocked GUI launch; do not count the failed build as acceptance.
- A standalone real model diagnostic with default thinking produced a poor
  structured answer. A separately prompted native Ollama call with thinking off
  answered `17 × 23 = 391` in 0.96 seconds (69 prompt tokens, 35 output tokens).
  This demonstrates that API configuration can work; it is not a Sage UI/tool-loop
  acceptance result or a controlled isolation of the effect of thinking alone.
- Sage's explicitly selected `/api/chat` route now sends `think:false`, an 8,192
  context-token limit, 2,048 output-token limit, and a two-minute idle unload.
  It never retries via Chat Completions or Responses. Those remain separately
  configured protocols.
- Current Core suite: 514 passed, 0 failed, 10 ignored. Browser suite: 42 passed.
  Standalone native contracts and SDK 26.5 app build pass. The final workspace run
  with the actual package build identity passed (780 tests, zero failures). XCTest remains unavailable
  in this Command Line Tools installation.
- Direct Chrome opening/search, effective Accessibility, installed model answers,
  model-driven tool loops, browser registration/pairing, and page search remain
  live acceptance work. No release gate or workflow benchmark was marked complete.

## Installed UI checkpoint

- The corrected installed app launched and authenticated to its matching Core.
  Settings displays build `1288a6d7dec2`, Assist mode and the exact private profile.
- In the installed Setup UI, saved `Ollama · Qwen3.5 0.8B`, endpoint
  `http://127.0.0.1:11434/api/chat`, model `sage-small`, with an empty key.
  The selected-model check reached **Checked — The selected model answered the
  test request**, and the chat receipt is **Answered**.
- Effective Accessibility still reports Not granted while System Settings lists
  the stale Sage record as On. The user authorized replacing it and installing
  the companion. System Settings has requested Touch ID to remove the old record;
  the authentication handoff is pending. No OS protection was bypassed.
