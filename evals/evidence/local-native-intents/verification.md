# Literal native commands and focused text integrity

## Implemented route

The local intent compiler now accepts general quoted application names or bundle
identifiers, named focused text fields/areas, Boolean checkbox/switch assignments
and button/menu-item activation with an explicit show/hide postcondition. The
entire request must match: the 4 KiB/eight-step bound, quoted data preservation,
dependency barriers and ordinary feature-input validation remain in effect.
Unsupported qualifiers or incomplete clauses do not execute a recognized prefix.
Native mutations do not enter the partial-speech execution allowlist.

These commands create typed user proposals with fresh action IDs. They carry no
prepared bindings or authority. Signed target preparation, exact approval,
exclusive foreground ownership, one-use capabilities and independent native
observation remain the production route. No model account or provider call is
needed for this grammar.

Focused native text entry now canonicalizes a display name to the complete
signed identity without comparing it incorrectly to the original display name.
Preparation, post-approval refresh, execution and observation bind the same
authenticated native session. A replacement session cannot receive an old text
effect. Old pending proposals without the new session metadata require fresh
preparation and approval. Activation and toggle refresh also reject a changed
session before requesting a native refresh.

The native text actor retains the actual field and focused window, requires the
field to belong to that window, and binds available title/document metadata plus
a random binding nonce into its opaque control identity. A permit seals the
complete anchor and approved-text digest. It is consumed before final checks or
OS writes, including failed and cancelled attempts; independent observation is
still allowed afterward. The serial actor caps bindings at 64 and expires them
after five minutes while idle. It checks cancellation and the minimum grant/
request deadline before value and cursor writes. UTF-16 selection boundaries
inside a surrogate pair are rejected; selecting a whole emoji remains valid.

Shared adapter checks now apply configured app exclusions and the current
external application/signed process contract to text, activation and toggles.
Sage can cover the external app while its focused field remains the target.
Field contents remain native; Core receives only hashes, selection and identity.
Text actions declare possible external commitments, and approval no longer
promises that an application's text handler cannot send or submit data. Fresh
field/cursor readback proves neither those external effects nor task intent.

Settings has an explicit **Enable Accessibility…** action and refreshes native
permission status when Sage becomes active. Rendering, ordinary observation and
execution do not request OS permission. This uses the same native prompt helper
as an explicit dictation gesture.

## Automated validation

- Final default workspace/all-target tests: **725 passed, 0 failed, 53 ignored**.
- Optional Core (`qwen35-worker-generate,qwen35-evaluation`): **486 passed,
  0 failed, 9 ignored**. These suites overlap.
- Both strict all-target Clippy configurations pass.
- Native standalone contracts, full SDK 26.5/native SwiftPM build, final Mac
  package and deep/strict ad-hoc signature verification pass.
- Formatting, patch whitespace and repository checks pass. Release definitions
  are valid; **22 qualification gates remain unfinished**.

Six parser tests cover generic quoted apps, literal values, bounds, unsafe
selectors, all-or-nothing parsing, show/hide conditions, authority absence and
speech-prefix exclusions. The real Core activation/toggle fixture runs five
activation and ten toggle cases through both its mocked model path and the new
literal path, asserting **zero model calls** for the latter. It retains exact
approval-before-effect, one dispatch and independent observation assertions.

A new Core text integration test uses `UnconfiguredModelProvider` and a display
name target. Its nine cases cover success, wrong text hash, changed field during
refresh, denied approval, wrong process, a disconnected/replaced native session,
wrong cursor, wrong role and substituted signed identity. Only success verifies;
the replacement native session receives no old text effect.

Native contracts check sealed text/anchor identity, expiry, one-use attempt
consumption, Unicode selections and sensitive-field refusal. The standalone
runner lacks Accessibility and the production actors refuse before an effect.
That refusal is distinct from permission-enabled native acceptance.

Retained failed runs include two Core fixture defects (canonical identifier
expectation and replacement-session registration without disconnect), a Clippy
`question_mark` finding and an invalid fixture compiler option. Each was fixed
with passing reruns. A native assertion also exposed that Swift's
`Range(NSRange,in:)` accepted a middle-surrogate boundary; production code now
checks surrogate boundaries explicitly, and the final rerun passes. Failed logs
remain alongside final results rather than being replaced.

## Installed native acceptance

The final package was launched with a fresh Core. Existing local fixture history
restored, Settings reported local-file storage, and the new permission action was
visible. No Keychain request, real credential entry or provider call occurred.

An independently signed owned AppKit fixture is running outside the checkout.
It contains an empty focused **Draft** text field, **Show grid** checkbox,
**Preferences** button and hidden **Fixture settings** group with **Cancel**.
Its callbacks only change that window and an in-memory counter; no files or
network services are used. Baseline state has an empty field, checkbox off and
zero changes.

The user explicitly authorized opening Sage's Accessibility request. Invoking
the app action did not display an OS dialog. Through the computer-use tool,
System Settings was opened to the installed OS's **Device Control and Data
Access** page. It lists **Sage Development** switched **off**. The user has been
asked to enable that switch and approve authentication themselves. No permission
switch or protected prompt was operated by the agent. The actual Sage text,
checkbox and button flow remains pending that approval.

The inspection tool's separate ability to read or operate the fixture does not
qualify Sage's own actor. Even a successful owned-fixture flow will not establish
unfamiliar-app behavior, general menu support, live dictation, Stop/race recovery,
multiple-display acceptance or external-effect verification. AX read/write is
not an atomic compare-and-set against human edits, and window metadata may be
incomplete. Ad-hoc development signing is not distribution signing/notarization.

## Follow-up: model-free open-and-write request — 2026-10-19

The literal request `Open Apple Notes and write exactly: Sage live verification`
now compiles to two sequential typed actions: open the resolved app, then type
the exact suffix into that app's currently focused field. The parser does not
select a Notes-specific field or click a note; if the focused control is not a
labeled writable text field/area, native preparation fails before typing. The
existing app signature, field value and cursor binding, explicit one-use text
approval and independent readback are retained.

The new Core test confirms the Notes alias, exact text preservation, action
ordering and the same behavior for an explicitly named unfamiliar app. All 17
intent tests pass. This is source-level evidence only. The installed permission-
granted app predates this grammar; the recent live Notes request reached the
unavailable inference worker before dispatch, and no note was changed. A live
Notes success remains unverified.

[`open-write-follow-up-2026-10-19.json`](open-write-follow-up-2026-10-19.json)
binds the current source digest and exact test logs. The older `manifest.json`
remains the record for its earlier packaged binaries and test run. Large logs,
screenshots, binaries and build products stay outside the source checkout. The
full redesign goal remains active.
