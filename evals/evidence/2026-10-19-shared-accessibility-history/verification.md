# Shared one-time Accessibility request history

## Change

Sage now records an Accessibility request attempt in a small private file under
`~/Library/Application Support/Sage/permission-history`, shared by Sage
Development and release builds. The marker is claimed with exclusive file
creation, uses mode `0600` in a `0700` directory, and contains no credential or
permission grant. Existing app-preference history is migrated to the shared
marker. If the shared marker cannot be persisted or read, Sage fails closed and
does not issue another system prompt.

The marker only suppresses repeated prompts from Sage. Every native operation
still checks the current macOS Accessibility grant. Revoked or unavailable
access stays unavailable, and Settings directs the user to System Settings.
A changed ad hoc signature can still cause macOS to treat a rebuilt app as a
different TCC identity; a stable signing identity is needed to retain the OS
grant across app updates.

## Checks

- `./scripts/test-native-control.sh` passed. Its permission smoke test covers
  status-only checks, the first request, denied retries, relaunch, a distinct
  simulated build preferences domain, migration from an existing grant,
  revocation checks, and private marker permissions. It opened no OS prompt.
- `./scripts/with-build-cache.sh swift build --package-path apps/macos --sdk
  /Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk --build-system native
  -c debug --product SageMac` passed.
- `cargo fmt --all -- --check` and `git diff --check` passed.
- `./scripts/check-repository.sh` passed; no Windows target was reintroduced.

The default installed SwiftPM SDK targets macOS 27 and lacks the SwiftUI macro
plugin in this environment. That invocation failed at `SwiftUIMacros.StateMacro`;
the configured SDK 26.5/native build above compiles the product successfully.

## Acceptance limits

These checks do not prove behavior of a signed installed update or a live TCC
grant. This turn's computer-use snapshot reported that the Mac was locked, so I
could not select Sage in System Settings or run a visible native app flow. No
new OS permission prompt was opened. Browser/Notes execution latency and the
remaining release gates are not established by this work.
