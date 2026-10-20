# Permission requests at first use

## Cause observed during native checks

Different ad hoc signed development packages were used during testing. Exact
TCC diagnostics show a stored grant for the earlier code hash and rejection of
the later app. Repeated unlock requests were a separate consequence of the Mac
locking during checks. Neither establishes normal installed-update behavior.

The current optimized app is being kept unchanged. After the user reported
approval, System Settings showed no Sage entry in Device Control and Data
Access. Clicking Add opened a protected Touch ID authentication sheet before
the app picker. The final desktop check then reported that the Mac had locked
again; no app picker or completed grant was observed. No credentials or
protected authentication control were operated by the agent. The existing
pending question remains sufficient; no duplicate approval question is needed.

## Source changes

- Accessibility request history stores one Boolean in ordinary preferences.
  The first explicit request records and flushes the attempt before calling the
  prompt-capable OS API. An already observed OS grant also records that access
  was previously requested. Denial, revocation, retry and relaunch do not repeat
  the prompt. Actual access is always checked afresh with macOS.
- Setup hides its request button after the first attempt. Settings then offers
  System Settings. The saved Boolean cannot authorize an operation.
- Dictation, initial supported native text/control preparation, and an approved
  browser opening can request on first use. Native requests are checked for
  cancellation and expiry before prompting. Passive observation, refresh,
  readback and startup do not request Accessibility. Existing microphone/speech
  code already requests only from the OS `notDetermined` state.
- Release packaging requires a configured persistent certificate identity and
  refuses the missing/ad hoc configuration before compilation or app replacement.
  The Universal release job has the same preflight and no ad hoc fallback.
  Explicit debug packaging retains ad hoc signing with an explanation of its
  unstable permission identity. Signing requirements are described by
  [Apple TN3127](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements).

The preflight checks configuration. It neither provides a certificate nor proves
its availability, validity, installed-update permission persistence or release
readiness. No signing credential was created, imported or requested here.

## Checks

The production permission helper is exercised without opening an OS prompt:
status-only observation; first request; denied retries; a separate child process
loading the saved attempt; prior-grant migration; asynchronous/immediate grant
handling; and fresh checks after revocation. The stored history never substitutes
for the injected OS result.

Four signing tests cover required release identity, explicit ad hoc development,
notarization configuration and an actual rejected package invocation. That last
test preserves an owned existing-app sentinel and proves the build tool was not
called. Full native contracts and the SDK 26.5 build pass. Source hashes, logs and
the unchanged live app hashes are recorded in `manifest.json`.

## Acceptance limits

These source changes were compiled separately, without replacing the app waiting
for authentication. A signed installed update retaining access has not been
exercised. The user granted Accessibility once for the unchanged optimized Sage
build; Sage reported the grant as allowed. The Chrome task then failed after
dispatch because no new selected YouTube tab could be verified. The Notes
fallback stopped before opening Notes because Sage's local inference worker and
model runtime were unavailable. Neither flow is counted as accepted, and no
one-second completion is claimed.

The repeated OS prompts in earlier development runs came from ad hoc builds
whose code signatures changed, so macOS treated each build as a different
permission identity. The request helper now prompts only on first use and sends
later denied or revoked states to Settings. Keeping OS approval across updates
still requires a stable signing identity; this Mac currently has no valid
code-signing identity configured. No additional permission prompt was opened.

The full redesign and 22 release gates remain open.

## Follow-up: current access list and missing package — 2026-10-19

After the user reported approving Touch ID and asked to select Sage, System
Settings was reopened to **Privacy & Security → Device Control and Data Access**.
The visible list contained ChatGPT, Codex Computer Use, Ollama and Visual Studio
Code; it contained no Sage entry. The previously recorded optimized package path
is absent from the build cache, and a search of the checkout and build cache found
only the separately signed **Sage Controls Fixture.app**. That fixture is not Sage
and was not selected. No new permission prompt was opened and no entry was added.

The current source has not been packaged into a Sage app, and the Mac has no
persistent code-signing identity configured. Selecting a newly built ad hoc app
would create a different TCC identity from the older package and risks repeating
the permission request after the next rebuild. The current-source app therefore
still has no verified Accessibility grant; native UI checks remain blocked until
a stable app identity and package are available. This follow-up does not change
the earlier grant observation for the now-missing unchanged package.

## Follow-up after user-reported Touch ID approval — 2026-10-19

The user reported that Touch ID had been approved and asked to select Sage. The
next native-control snapshot still reported that the Mac was locked and automatic
unlock had failed, so no app list was available to operate. A targeted package
search found only `Sage Controls Fixture.app`, not the Sage product, and local
code-signing identity inspection returned zero valid identities. Sage could not
be selected or checked, and no additional permission prompt was opened. This is
an access-state observation; it does not establish whether the user's approval
was applied to an app entry.
