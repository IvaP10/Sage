# Guided macOS setup checkpoint

Implements the six optional in-window setup pages from redesign section 11.4:
welcome, model connection, voice, app/browser checks, selected-folder access and
review. Existing settings and ordinary approval UI are reused. Existing users
are not forced through setup; dismissal is profile specific. Green results are
volatile, expiring and bound to the checked configuration/session.

`setup_checks_v1` gates the closed submission flags and private observation
operations. A model check receives only a random task nonce and no history,
memory, files, screen context or tools. Remote checks require the ordinary
exact-request approval. Config changes, wrong replies and tool requests cannot
pass. A folder check uses one selected read-only scope and one independently
verified directory page of at most 16 names. It reads no file contents. Setup
outcomes remain visible in their own history but are excluded from reusable
memory, skills and learned routines.

Native and browser checks use fresh bounded read-only adapter observations,
signed/native or paired-document identity and session validation. They do not
click, type, change apps or retain authority. Voice uses the existing on-device
recorder, explicit permission, a 30-second bound and a local transcript. Leaving
setup, cancellation, lock/sleep and late startup generations stop recording.

Automated evidence includes real Core model/folder flows, remote approval and
Stop cases, 16 native/browser observation variants, closed-wire negotiation,
memory exclusion, receipt replay and Swift freshness/cancellation contracts.
The initial workspace pass had 741 passing tests and 53 ignored; the optional
Core pass had 503 passing entries and 9 ignored across overlapping suites.
Later browser work has its own current-source validation record. Full Mac
SDK 26.5 compilation, packaging and strict ad-hoc signature checks passed.

Actual app observations established that the existing profile was not
interrupted by setup, all pages were reachable, the missing model was described
honestly, and the unpaired-browser check failed clearly. The folder picker
selected the owned fixture directory; the following listing was not confirmed
through the UI. No microphone permission or actual recording was requested.
The app-control read returned an adapter timeout and did not pass.

The host's previous Accessibility entry had a stale code requirement. Exact
macOS logs showed its old cdhash differed from the running build. Resetting
only Sage's record and obtaining a fresh macOS grant made Sage itself report
Allowed. Separate real text-entry attempts exposed and fixed null optional
selector decoding and already-active/cooperative app activation handling.
Actual text insertion, checkbox and button acceptance remains incomplete.
The later Chrome build again needs its own development-signature grant.

The original checkpoint exposed a cancellation gap when TaskAccepted was lost
before disconnect. The later source adds a durable cancellation fence and a
profile-specific identity/hash outbox, covered by both arrival orders, encrypted
store reopen, model Stop, priority-lane and current generated-wire checks.
See [the follow-up record](../setup-cancellation/verification.md). That source
has been built separately; the exact Chrome app waiting for its macOS grant
has not been replaced. A live app-restart cancellation check remains open.

No Keychain backend or request was added. Current storage remains ordinary
owner-only local files and SQLCipher. `manifest.json` records source hashes,
external build/log paths, failed runs and qualification boundaries. The full
redesign and all 22 release gates remain open.
