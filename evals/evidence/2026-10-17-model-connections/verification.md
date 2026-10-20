# Saved Mac model connections — 17 October 2026

## Implemented

Mac **Settings → Model answers** now manages up to eight Responses-compatible connections, with one explicit selection, off/reconnect, editing, removal and retry of unused key removal. The existing graphite interface and simplified sidebar are preserved. The editor uses a secure key field and captures its initial configuration revision. Saving performs local validation and no service request.

Core owns the manager in `model_configuration.rs`. Bounded metadata and monotonic revisions live in SQLCipher; generated Keychain accounts contain a versioned connection/endpoint-bound key envelope. New key generations are staged durably before the vault write and committed before old-key cleanup. Failed cleanup remains retryable. Removing the active connection revokes it before vault deletion. A malformed configuration disables model use without selecting a fallback.

Saved credentials load lazily on a blocking worker. Accepted jobs retain a shared vault lane across cancellation; warm turns reuse the provider. Changing the selected binding invalidates an identity-bound model lease, cancels a held release decision and drops an active model future. Stop also releases the task while a slow accepted OS read finishes. Already transmitted data cannot be recalled. Inactive connection edits preserve the current lease. Each remote turn retains exact-body destination/approval binding.

Native-only `model_configuration_v1` negotiation gates the new typed IPC commands before dispatch. Configuration events contain metadata only. Credential-bearing Rust messages redact Debug output and clear the key on drop; raw Rust frame buffers are zeroizing. Legacy save/test messages remain disabled. No account probe, credential import, silent fallback or first-party local admission was added.

## Checks on the current source

| Check | Result | Evidence boundary |
|---|---|---|
| `cargo test --workspace --locked --offline` through the external-cache wrapper | **683 passed, 0 failed, 53 ignored** | Includes 19 model-configuration/storage/Core/IPC cases and a protocol Debug-redaction case. Temporary encrypted databases, an instrumented memory vault and loopback HTTP are fixtures. |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | Passed | Default workspace and all targets; does not qualify live providers or OS permissions. |
| `sh scripts/test-native-control.sh` | Passed | Includes neutral theme/contrast, profile-marker FIFO refusal, history, dictation cancellation and existing native contracts. Accessibility remains denied in this runner. |
| Full Mac SwiftPM SDK 26.5/native build | Passed | Installed Swift 6.4 toolchain; full Xcode/XCTest was not used. |
| Debug app packaging and `codesign --verify --deep --strict` | Passed | Ad-hoc development bundle only; no Developer ID/notarization or distribution qualification. |
| Format, patch whitespace and repository architecture/credential checks | Passed | Static checks. |
| Release-gate definition check | Valid; **22 gates unfinished** | Full redesign and production qualification remain open. |

The new functional cases cover persistence without raw keys, lazy loading and warm reuse, endpoint and identity substitution, stale edits, rotation failure, pending removal/retry, cleanup quotas, active/off selection, held and in-flight model cancellation, serialized credential waits, Stop during a blocked key read, feature negotiation, bounded input and redacted IPC events. A complete Core fixture saves a connection, holds dispatch until approval, compares the received HTTP body with the exact approval preview and returns the parsed answer to the task. This demonstrates that production code path against a mock service.

## Unfinished acceptance

Computer use reported that the Mac was locked. The rebuilt settings card/editor was not inspected or exercised in the native window, and no new live Keychain save/removal was performed. Earlier graphite home/chat inspection is recorded separately in the [UI checkpoint](../2026-10-17-graphite-ui/verification.md).

No real credential, OpenAI account, API availability, billing, model-quality or native credential-prompt behavior was qualified. Malformed-metadata repair/reset UI, automatic task/cost/privacy/resource-aware routing, isolated remote egress and admitted local inference remain open. The API contract reference is the official [Responses structured-output guide](https://developers.openai.com/api/docs/guides/structured-outputs), not evidence of a live service call.

The package and full logs are under the external build cache; `manifest.json` records their locations, source/binary hashes, toolchain and exact check outcomes. The source checkout remains about 35 MiB including Git history. macOS is the only current platform target.

## Native follow-up after unlock — 17 October 2026

The checkpoint package's graphite home window and **Model answers** card were visibly inspected through computer use. Clicking **Load saved connections** left the loading indicator active. A sample of the owned development Core located the blocked worker in `unlock_storage` → `secrets::keychain_get` → `SecKeychainFindGenericPassword`, waiting in the legacy Security/CSSM path. No new key was entered, no service was contacted and no Keychain permission was changed. The editor, save, removal and actual OS prompt behavior remain unqualified.

The subsequent source uses direct `SecItem` operations, ten-second response deadlines and single accepted settings-update ownership. Core unit tests now default to a fresh in-memory vault; this corrects the earlier constructor's possibility of using the real login Keychain in tests and does not retrospectively establish that every older test was isolated. Existing entries were not deleted. The old manifest remains a historical checkpoint; [the current evidence](../2026-10-17-dependency-plans/verification.md) records the follow-up source, tests and native limits.
