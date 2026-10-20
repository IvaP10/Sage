# Ordinary local storage checkpoint

## Implemented behavior

Following the user's instruction, Sage uses ordinary owner-only credential
files. Runtime Keychain item calls, the native credential bridge, retired
protocol messages and the Rust credential-service dependency were removed.
Retired wire numbers/names are reserved. A repository regression check rejects
the removed runtime access paths.

`FileSecretStore` anchors file operations to private directory descriptors,
refuses symlinks/hardlinks/shared permissions/wrong owners/oversized values,
serializes across independent instances, and publishes synchronized complete
files atomically. Database and IPC initialization never replace a concurrent
winner. Reads and zeroizing in-memory buffers do not expose credentials in
settings, history, audit payloads or model context. The native launcher uses
the same atomic create-if-absent rule for its transport key.

The SQLCipher database is now `local-state.db`, with `local-recovery/` for
recovery. Earlier `sage.db`, recovery files and their OS credentials are kept
separately; they are neither imported nor consulted. A real SQLCipher fixture
reopens with the file backend and checks that its legacy canary is unchanged.
Live metadata inspection confirms both database paths exist; there was no
pre-change live database checksum, so this does not assert a byte comparison
of the user's older history.

Credential files contain actual key material. Account and file permissions
provide their protection; the encrypted database and local audit anchors do
not create an independent OS trust boundary against an attacker who can edit
both files and keys. No OS permission or credential ACL was modified.

## Native and packaged acceptance

The arm64 development package was built with SDK 26.5, signed ad hoc and
verified with deep/strict signature validation. The actual Mac client loaded
saved model settings, displayed **Local files**, and opened/cancelled the model
connection editor without entering a key or contacting a provider.

After the startup change, both the UI and its settled development Core were
stopped, and the final package was opened again. A new Core process connected
and automatically restored the two verified fixture chats and the exact DOCX
canary. The settings card loaded without a manual credential-load step. No
Keychain prompt appeared. The production profile was not opened.

The final packaged Core then accepted two deterministic requests through
authenticated development IPC: an exact-scoped two-file directory listing
and extraction of the owned DOCX fixture through the real signed worker.
Both succeeded with one independently verified action each. This final single
run measured 74 ms and 91 ms respectively, including task settlement polling;
it is functional evidence, not a calibrated latency benchmark. Those requests
were submitted by the repository's package-check example, not by the UI.

The editor acceptance preceded the final two-line startup change; the final
package's automatic history load and settings state were inspected separately.
A later computer-use observation returned `noWindowsAvailable`, ending further
UI inspection. No real credential save/removal, account/provider response,
Accessibility, microphone or screen-capture flow is qualified by this record.

## Automated validation

- Default workspace: **715 passed, 0 failed, 53 ignored**.
- Optional Core (`qwen35-worker-generate,qwen35-evaluation`): **476 passed,
  0 failed, 9 ignored**. This overlaps the default suite.
- Seven local-store tests cover private initialization, restart/rotation/
  deletion, bounds, profile isolation, hostile files/directories, database
  reopen and legacy preservation. Twenty-four fresh profiles each race twelve
  independent stores over database and transport initialization.
- Native contracts pass, including 24 simultaneous native IPC initializers,
  local profile guards, load-state settlement, UI contrast and existing
  fail-closed native control/dictation checks.
- Workspace checking, both strict all-target Clippy configurations, Rust
  formatting, patch whitespace, repository checks, full Mac build/package and
  deep/strict ad-hoc signature verification pass.
- Release manifest definitions are valid; **22 qualification gates remain
  unfinished**. This checkpoint does not complete the redesign.

Initial failures are preserved with their fixes: the debug development-profile
module needed public visibility for the binary; temporary test profiles needed
explicit 0700 permissions; an early fixture failure stranded barrier waiters;
and simultaneous first lock opens exposed an actual creation/open race. The
barrier now runs before fallible setup and all workers settle before assertion.
Lock initialization now attempts exclusive creation, then opens an existing
lock without `O_CREAT`; repeated stress and both full suites pass. Permission
guards were not weakened. The hung owned test process was sampled and stopped.

`manifest.json` records source/binary hashes, external logs (including failures),
file metadata without contents, commands, totals and acceptance boundaries.
Builds and large logs stay in the OS cache; source plus Git history remains
about 38 MiB. Native toggle work in this source is still incomplete and is not
negotiated or advertised to the running planner. It is not qualified here.
