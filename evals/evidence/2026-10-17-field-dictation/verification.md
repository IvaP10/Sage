# Field dictation control — 17 October 2026

Source digest: `df84925c4e9aae42f8f02dc7fcc2425c1f57478b2a27b9ba425fa3ba80f7bb7d`. Local compiler: Apple Swift 6.4, arm64 macOS host. The app builds with the installed MacOSX26.5 SDK and the native Swift build system.

## Implementation

- Settings → Universal dictation now offers **Show microphone beside editable fields**, off by default. A nonactivating frosted teal panel starts dictation without taking keyboard focus. Its next press finishes listening; its menu offers Cancel and Hide.
- The field control reads focused-element roles, safety/settable flags and bounds. It never reads text, selection, labels, window titles or screenshots. Missing Accessibility permission and observation app exclusions suppress it.
- Focus notifications trigger a coalesced 20 ms refresh. One background inspection may run at a time; a pending focus change invalidates its old result and requests a fresh inspection. Calls use a 40 ms AX timeout and a 120 ms cooperative total deadline. A 750 ms timer with tolerance covers geometry and hosts lacking focus notifications; supported hosts avoid hidden-field polling. Disabled controls have no timer or observers.
- An immutable AX element/process binding expires after two seconds. Capture checks the exact field identity before reading its initial text. Owner-application and element processes are separate to support accessibility proxies. Existing insertion checks still bind text, selection and current focus.
- Dictation requests require on-device speech and enable the punctuation option. Queued startup is canceled with the dictation session; the speech entry point checks task cancellation before requesting permissions and again after awaiting authorization.
- An Instruments signpost marks native field eligibility inspection. Geometry checks use primary-display coordinate conversion, visible bounds and an outside-field preference.

## Checks

- Complete Mac package build: passed:

  ```sh
  ./scripts/with-build-cache.sh swift build --package-path apps/macos --sdk /Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk --build-system native --quiet
  ```

- `sh scripts/test-native-control.sh`: passed. Includes the existing transport, submission, cancellation, refresh and native activation checks plus field geometry, multiple display origins, malformed/offscreen bounds, secure roles, exclusions, CF element/process binding, expiry and canceled speech startup. See [native-checks.txt](native-checks.txt).
- The production field inspector refused an untrusted runner without asking for permission. The production speech startup entry point stayed idle when its task was canceled before admission; no microphone/speech access was requested by that check.
- An optimized run validated 10,000 geometry cases in 0.004791166 seconds, including 3853 visible placements. This is a geometry validation loop, excluding AX IPC, microphone authorization, recognition, insertion, rendering and end-to-end latency. It establishes no before/after improvement.
- Repository architecture/credential checks, Rust formatting and `git diff --check`: passed. Mac release gate definitions remain valid with 22 unfinished gates.

## Remaining acceptance

Live permission-enabled field appearance, button focus behavior, real speech/automatic punctuation, insertion and selection fidelity across native apps and browsers, permissions changing during capture, display/Space transitions, and CPU/battery/end-to-end latency remain unqualified. Native XCTest and installed/signed distribution are separate gates. This checkpoint implements one part of the complete Mac redesign and does not close the overall feature goal.
