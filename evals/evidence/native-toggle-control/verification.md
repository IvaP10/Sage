# Prepared native Boolean control

## Implemented route

`set_application_toggle` accepts an exact semantic checkbox/switch role and
label in a prepared signed Mac application. Its schema and independent input
validation bound the application identifier to 256 bytes and the label to 160
bytes; raw selectors and automation IDs are refused.

The existing serial native control actor now handles activation and Boolean
controls with distinct binding types and a shared 64-record bound. A two-minute
record retains the actual AX element, focused window, window title/document
digest, focused element and initial value. Toggle scans are restricted to the
focused window, with the existing 512-node, depth and time bounds. Hidden,
covered, disabled, protected, ambiguous and incompletely scanned controls are
refused. A CFBoolean or numeric 0/1 is accepted; mixed/unknown values, strings,
nonfinite numbers and an already-satisfied request are refused.

Exact action approval includes the signed bundle, process/window/control
bindings, desired value and bringing the app forward. It remains mandatory
under a scoped task. Core foreground ownership serializes agent control across
applications. Both the grant and the native permit are consumed before the
control press; failures cannot replay the same permission. After a final
identity/focus/window/object/value check, the native actor issues one AXPress.

A separate observation uses a two-second settlement deadline, checked after
each bounded AX read; scan/API time can extend the wall-clock duration. It
never repeats the press. It requires the retained object and window/document context, exact
selector and live signed process. Core separately checks process, binding,
control, selector and Boolean type. A distinct expected-outcome/evidence type
preserves those identities through the verifier. A success receipt is never
the value evidence. A changed document/window during readback can therefore
leave a real effect unconfirmed; no automatic compensation is claimed.

The registry describes application control and possible external commitments.
The Boolean readback verifies the control only, not handler effects such as a
service update. Guide mode excludes the action. Only a Mac native session can
negotiate `application_toggle_v1`; old adapters cannot receive any part of its
prepare/refresh/execute/observe route. The actor checks Accessibility without
requesting access or changing OS permissions.

## Validation

- Final workspace tests: **718 passed, 0 failed, 53 ignored**.
- Optional Core (`qwen35-worker-generate,qwen35-evaluation`): **479 passed,
  0 failed, 9 ignored**. This overlaps the workspace suite.
- Strict all-target workspace and optional Core Clippy pass.
- Native contracts and the SDK 26.5/native SwiftPM Mac build pass.
- Formatting, patch whitespace, repository checks and release definitions pass;
  **22 qualification gates remain unfinished**.

The real Core integration fixture covers five activation and ten toggle cases.
It asserts zero dispatch before approval, one dispatch on an admitted effect,
and separate readback. Toggle cases include success, unchanged value, replaced
window during approval, denied approval, wrong process, wrong binding, wrong
control, wrong selector, non-Boolean value and wrong typed signed identity.
Only the successful case is marked verified. Unit checks also cover malformed/
expired/unnecessary anchors, input bounds, external-effect classification,
Guide mode, exact approval digests and typed-verifier substitutions.

Native smoke checks exercise Codable fields, cross-operation decode refusal,
exact permit identity, expiry, one-use consumption and Boolean/mixed-state
decoding. The runner has no Accessibility permission; invoking the production
toggle actor refuses preparation before any UI effect. These are not live
checkbox/switch, focus restoration, Stop, multiple-display or application
generalization acceptance. No provider or model account was contacted.

The initial Swift smoke compile failed because a throwing decode was placed
inside `precondition`'s nonthrowing autoclosure. It was moved before the
assertion. The failed log and passing reruns are retained externally.

## Final package UI inspection

The development app was rebuilt and its deep/strict ad-hoc signature verified.
A new Core process restored the saved fixture history automatically. The actual
model settings and blank connection editor opened without a Keychain prompt;
the editor was cancelled without entering a credential or contacting a service.

This inspection exposed a separate Command-N defect: the old `WindowGroup`
opened another Settings window. Chat commands were attached only to the pairing
scene, after the default New group. The main scene now uses a single `Window`,
and shared commands replace the New group in both scenes. Menu-bar open/new
actions explicitly reopen that same window. The package was rebuilt again.
Command-N then left Settings for an empty chat while preserving window ID
`main`. The File menu has one New chat entry and no duplicate New Window command.
The current connected graphite home window was captured and left open.

The Rust and native-actor checks precede this Swift scene/command-only fix;
their source is unchanged. The subsequent full package build and native UI
inspection cover the changed scene. Inspector-driven settings/keyboard actions
are separate from Sage's own native action execution. Permission-enabled toggle
acceptance remains open. External artifacts retain the initial extra-window
state, final menu, final editor state and actual home screenshot.

`manifest.json` records source/binary hashes, commands, logs, native package
inspection and its exact evidence boundary. The earlier [ordinary local
storage checkpoint](../local-file-storage/verification.md) records the removed
Keychain backend and cold Core history restoration. The full feature goal
remains active.
