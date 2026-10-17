# Native control activation — 16 October 2026

The source adds `activate_application_control` to the closed feature registry, compiler, preparation, exact approval, worker capability, native execution, independent observation and verification path. Only Mac clients that negotiate `application_activation_v1` can receive the tool. Windows signed application identity and native execution remain unavailable.

## Contracts and limits

- Selectors contain an exact semantic role and normalized label of at most 160 UTF-8 bytes. Raw DOM selectors and arbitrary automation IDs are rejected. Guide mode does not expose the tool.
- The adapter retains the actual AX control, focused window and focused element. An opaque two-minute binding includes the signed process, a digest of window title/document context, the requested transition and the initial visibility state. At most 64 records and expiry tasks exist. Neither a replacement node nor an already-satisfied condition can authorize a press.
- Preparation and refresh can tolerate Sage's own review UI covering the target. The exact approval previews bringing the named app forward. Immediately before pressing, the adapter requires that app to be foreground, the original window/document/focus and control to match, and the control to be enabled, unprotected, uncovered and support `AXPress`. It does not inject pointer events or keyboard shortcuts.
- The permit is consumed before final validation and the single AX press. A separate observation polls for up to two seconds without repeating the press. It requires the same signed application process and binding, then returns the requested selector, observed visibility and a fresh timestamp. An unchanged UI or readback from another process cannot complete the action. This proves only UI visibility, not a send, purchase, deletion or other external commitment.
- Native UI operations share foreground ownership across Sage tasks. Independent filesystem work retains its own resource ownership and can overlap. User focus changes, observation exclusions, permission revocation and cancellation are checked separately.
- AX traversal refuses incomplete scans and is bounded to 32 windows, 512 nodes, depth 16 and a cooperative 1.5-second scan deadline, with short AX message timeouts. Unsupported/private subtrees are excluded. A synchronous OS call is still not preemptible.

## Evidence

The Core integration fixture uses a scripted provider and mocked native adapter. Its cases cover approval before dispatch, a verified transition, an unchanged UI despite a claimed successful execution receipt, a changed prepared window, rejected approval and wrong-process readback. These are Core contract checks, not native operating-system acceptance.

The standalone Swift smoke runner compiles the production native actor and permit code. It checks semantic inputs, wire field names, process/intent/window substitution, expiry, one-use consumption and observation after consumption. On this host the runner reports **Accessibility permission: false**, and the production actor refuses preparation with `permissionRequired` before any AX effect. No permission was changed and no UI press was dispatched.

The complete Mac source builds with the installed 26.5 SDK and the native SwiftPM build engine. The default SDK/compiler and XCTest limitations are separate from this source build.

| Command | Observed result |
| --- | --- |
| `cargo test --locked -p sage-core --lib native_activation --quiet` | 7 passed; includes the five-case Core integration fixture and foreground ownership across different apps. |
| `cargo test --locked -p sage-core --lib --quiet` | 398 passed, 8 ignored. |
| `cargo clippy --locked -p sage-core --all-targets --quiet -- -D warnings` | Passed. |
| `cargo check --locked --workspace --quiet` | Passed. |
| `sh scripts/test-native-control.sh` | All standalone Swift checks passed, including the production actor's permission refusal. |
| `swift build --package-path apps/macos --sdk /Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk --build-system native --quiet` | Complete app build passed. |
| `cargo fmt --all -- --check` and `git diff --check` | Passed. |

Cargo and Swift commands used `scripts/with-build-cache.sh`; Rust validation disabled incremental artifacts and used line-table debug information to keep cached output small. Build outputs are in the external OS cache; the source checkout remains about 33 MiB.

## Remaining acceptance

Actual native buttons, menus, tabs, sheets, multiple windows/displays, target replacement, foreground transitions, permission revocation and Stop must still be exercised through the built client with Accessibility permission. No installed-client, real-site, external-commitment or Windows native acceptance is claimed. These changes do not close the full feature specification or release gates.
