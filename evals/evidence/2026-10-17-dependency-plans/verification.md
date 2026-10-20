# Structured planning and bounded Keychain responses — 17 October 2026

This checkpoint advances specification §§2.3 and 7.1 and addresses a native settings stall found after the user unlocked the Mac. It does not complete the full redesign or qualify a production release.

## Structured plans in the ordinary task path

The canonical closed turn format now admits an answer or up to 32 actions. Each action declares `depends_on` as unique zero-based indices of earlier actions; roots use `[]`. Core rejects cycles/forward references, duplicate or non-integer indices, explicit null, mixed legacy/explicit formats, unknown fields and disabled/invalid action inputs. It assigns fresh action IDs and provenance and maps indices to those IDs. The old single-action/eight-independent-read format remains compatible only when every action omits dependencies.

The existing whole-run step limit also bounds every new turn: a graph that would exceed the remaining budget is refused before any of its actions dispatch. Context includes remaining steps and bounded plan-progress counts. Ready steps proceed through fresh target resolution, policy, applicable exact approval, one-use grants and independent verification. The scheduler pipelines up to four compatible scoped local reads; mutations and reviewed operations remain serial. Ordering indices confer no permission and do not establish that the model's interpretation of the user's goal is correct.

A recoverable failure known to precede effects now skips its pending transitive dependents before repair. Already dispatched states, independent work, evidence and spent budget are preserved. Denial, Stop and uncertain effects retain their existing fail-closed settlement rules. The unused older `Task::install_replan` method was removed after checking references.

The optional local schema-prefix decoder accepts the same 32-action format. Factored array suffixes keep only current alternatives active rather than expanding all possible plan lengths. Dependency indices are restricted to earlier actions without broadening supplied schema bounds; completed output still receives Core's independent validation, including uniqueness. The canonical schema remains within the worker's existing 16 KiB schema limit. This adds no local-model admission or execution authority to the decoder.

### Functional and performance evidence

A production Core fixture creates a folder, writes known text, reads an independent input and reads the created text through the normal scoped filesystem and verifier. All four actions are confirmed with **two model calls**: one plan and one final answer. No model call occurs between those known steps. A second fixture holds one independent read's verification and observes a newly ready successor finish before it releases. These establish reduced reasoning round trips and read pipelining in controlled fixtures; no end-to-end service-latency percentage or real-model quality claim is made.

Other cases cover malformed graphs, Core-owned identities, pre-effect failure recovery without dispatching descendants, approval denial, Stop, and refusing an oversized later turn without resetting the run budget or partially executing it. Ordinary drafts still have no result-value bindings or conditional branches. Interpreting future document contents requires another reasoning turn; semantic success criteria, richer per-node deadlines/recovery and complete autonomous planning remain open.

## Native Keychain diagnosis and response ownership

After unlock, computer use visibly inspected the graphite home window and **Model answers** card from the saved-connections checkpoint. **Load saved connections** remained on its loading indicator. A sample of that owned development Core located the blocking worker in `unlock_storage` → `secrets::keychain_get` → `SecKeychainFindGenericPassword`, waiting in the legacy Security/CSSM path. The home window was restored before packaging. No key was entered, no service was contacted and no Keychain permission was changed.

The macOS SecretStore backend now calls Security framework `SecItem` functions through the safe `security-framework` crate, preserving existing service/account names and base64 values. Deletion no longer first retrieves the password. The obsolete `keyring` dependency was removed. Apple's references distinguish the [deprecated legacy lookup](https://developer.apple.com/documentation/security/seckeychainfindgenericpassword%28_%3A_%3A_%3A_%3A_%3A_%3A_%3A_%3A%29) from [SecItemCopyMatching](https://developer.apple.com/documentation/security/secitemcopymatching); changing APIs is not proof of successful authorization on this Mac.

The protected-storage load phase and the accepted model-settings-update phase each have a ten-second response deadline; a command requiring both phases can take longer overall. Accepted work retains its ownership and may finish in the background. Storage hydration remains single-flight through timeout or disconnect. Only one settings update is accepted at a time, preventing additional credential jobs from accumulating behind a stalled OS operation. A timed-out change instructs the user to refresh before retrying. No OS job is force-cancelled, ACL changed or plaintext fallback added.

Two bounded fixture cases verify timeout behavior: accepted storage hydration finishes after its waiter times out while priority intents remain responsive; an accepted settings save retains its lane, refuses another change, then commits one connection after the instrumented vault releases. Core unit-test construction now defaults to a fresh in-memory SecretStore. Earlier checkpoints cannot establish that every older test used an isolated vault; existing Keychain entries were left intact.

## Checks on the final source

| Check | Result | Evidence boundary |
|---|---|---|
| Locked/offline default Rust workspace tests | **699 passed, 0 failed, 53 ignored** | Includes the structured-plan, recovery, Stop/denial, budget and bounded credential-response fixtures. |
| Core all-target tests with `qwen35-worker-generate,qwen35-evaluation` | **460 passed, 0 failed, 9 ignored** | Optional source and fixture contracts; no real checkpoint or generation acceptance. |
| Strict all-target Clippy, default workspace and optional Core features | Passed | `-D warnings`; installed Rust 1.98 toolchain. |
| Native control/theme contract script | Passed | Includes both-appearance contrast and existing field/history/runtime contracts; no new OS permission was granted. |
| Full SDK 26.5/native SwiftPM build and development package | Passed | Ad-hoc package with current Core and sandboxed helpers. |
| Deep/strict signature verification | Passed | Does not establish Developer ID, notarization or distribution. |
| Format, patch whitespace and repository checks | Passed | Static checks. |
| Release-gate definitions | Valid; **22 unfinished** | Not release acceptance. |

The first combined optional run found one old worker-output fixture with an empty goal. The goal is now required to be nonempty for answers as well as plans. The two preview/output fixtures were corrected, and a new test retains the goal and answer bounds. The failed log is preserved alongside the successful complete rerun rather than being presented as a passing checkpoint.

## Native and release limits

The home-window placement and settings card were observed in the prior package. After the final rebuild, computer use launched and raised the current package and displayed its graphite home screenshot: simplified navigation, **Load previous chats** in the sidebar, centered composer and **Connected** state were present. The app was left on that home window as requested. The editor, real Keychain save/removal, authorization prompt and revised credential backend remain unqualified; they were not exercised in this final display. No permission was bypassed. Historical source and binary hashes remain in their original manifests, with follow-up notes in the [UI](../2026-10-17-graphite-ui/verification.md) and [saved-connections](../2026-10-17-model-connections/verification.md) checkpoints.

No real account, external model service, admitted local checkpoint, general application control, microphone flow, cross-device behavior or signed distribution is qualified by these tests. All 22 release gates remain unfinished. macOS is the only current platform target. Build artifacts and full logs stay in the external cache; the source checkout remains about 36 MiB including Git history.

The accompanying `manifest.json` records exact test totals, build/signature checks, toolchain, source/binary hashes and external log locations. The installed Rust 1.98 and Swift 6.4 toolchains were used; these checks do not establish the declared Rust 1.89 minimum or full Xcode/XCTest acceptance. Packaging is ad hoc and unnotarized.
