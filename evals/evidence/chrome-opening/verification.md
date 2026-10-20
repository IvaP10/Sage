# Direct browser opening and actual Chrome latency

Status: implementation and component measurements; **the real new-tab outcome
and one-second end-to-end target are not yet qualified**.

## The actual requested task

Typed into the installed Sage window through computer use:

> open a new tab in chrome and open youtube.com

The original app returned its unavailable-model error. It had neither a literal
browser-opening grammar nor an enabled unpaired new-tab operation. Manually
opening Chrome through the inspection tool would not establish Sage behavior.

The first rebuilt app recognized that same sentence as one local action, with
no model account, page pairing or provider call. Its approval showed the exact
HTTPS URL, installed Chrome path, Google signing team and code identity.
After approval, Sage refused before URL dispatch because its own Accessibility
access was absent. This is a failed live task, not native acceptance.

Its encrypted task journal records:

| Stage | Measured duration |
| --- | ---: |
| Task acceptance to approval request | 4.8667 s |
| Approval resolution to action failure | 9.5317 s |
| Executor round trip, failed attempt | 9.5065 s |

Human approval time is excluded from those stage durations. This run used
`qa/chrome-live/package/Sage Development.app`, whose development requirement is
`00119341fb56657108ef7d196724178d5e8be7f3`.

macOS displayed this copy of Sage Development switched off in Device Control
and Data Access. Its stale Sage-only permission record was reset and a new
request opened. The user was asked to grant access. The computer-use tool then
reported that the Mac was locked. No successful URL dispatch, newly observed
YouTube tab, Notes insertion, page-render measurement or one-second claim is
recorded at this checkpoint.

The optimized copy was subsequently launched and the exact sentence was tested
again through Sage. macOS still refused Accessibility: its log explicitly
compared the saved `00119341…` requirement with the running `7d69a701…` build.
The new run reached approval after 5.004 seconds (cold validation) and failed
47.3 ms after approval resolution. This faster refusal does not prove a browser
operation. Its task ID is `7c15c15f-25a5-4c37-85e8-aa86249ab446`; it has no browser
receipt or verification evidence. The permission mismatch was later resolved
for this unchanged optimized build; the next live attempt is recorded below.

## Implementation

`open_browser_tab` uses the normal registry, policy preview, approval digest,
signed application target, native session, one-use grant and exclusive
`desktop:foreground` ownership. The literal grammar consumes the entire request
and compiles one action. It cannot execute from partial speech. Older native
clients without `browser_tab_opening_v1` cannot receive the operation.

The native adapter uses the installed app's HTTPS URL handler through
NSWorkspace, with no shell, AppleScript, coordinates, website-specific workflow
or page-content read. The browser companion retains its separate paired-page
authority. This action does not grant control of existing pages.

A volatile receipt retains the pre-dispatch accessibility tab objects. A fresh
observation must find exactly one additional, selected tab absent from that
baseline, in the same signed process, at the requested address. Only adding
`www` is an admitted redirect. Existing tab URLs remain native. Browser chrome
inspection skips web content and is bounded by windows, nodes, depth and time.
The receipt is single use, expires, and polling never redispatches the URL.
App exclusions and Accessibility are checked. URL dispatch and page rendering
remain different outcomes. An already-running browser is the intended live
acceptance case; cold startup/restored tabs and other browsers remain untested.

## Measured signature work

Three real, strict, nested Chrome bundle validations took 5.129, 4.624 and
4.628 seconds. The original adapter repeated this work before dispatch and
observation.

The new volatile validation cache retains at most four full-validation results
for 60 seconds. Reuse requires a complete bounded local APFS metadata scan of
every bundle entry, including hidden entries, inode/device, ownership, mode,
size, flags, link count, birth time, modification time and change time at
nanosecond precision. A change, expiry, failed read, external symlink,
unsupported filesystem or bound invokes the ordinary full validator. Stamps
before and after full validation must agree before a result can be cached.
Dynamic signed-process validation remains fresh. No signature-validation flags
or Apple signing requirements were removed. Apple documents full static
validation and its concurrent-modification limit in
[SecStaticCode.h](https://github.com/apple-oss-distributions/Security/blob/main/OSX/libsecurity_codesigning/lib/SecStaticCode.h).

An actual Chrome bundle run with this cache measured:

| Call | Full validations so far | Duration |
| --- | ---: | ---: |
| First | 1 | 5.433 s |
| Second | 1 | 34.111 ms |
| Third | 1 | 33.411 ms |
| Fourth | 1 | 33.908 ms |

After adding the same-volume guard, the current-source rerun measured a 5.509 s
first validation followed by 26.112, 25.981 and 25.874 ms calls, still with only
one full validation. The final cache and URL contracts, SDK build/package,
strict Clippy, formatting and repository checks pass. Current workspace tests
have 744 passing entries and 53 ignored; optional Core suites have 506 passing
entries and 9 ignored. These suites overlap.

These are signature-component measurements, not complete app-task timings.
First validation and revalidation after a change/expiry remain slow. Cache
fixtures check same-size writes with restored mtime, replacements, hidden-file
changes, additions/removals, failed validation, external links, expiry and
bounds. They do not establish immunity to a privileged attacker or atomicity
against concurrent filesystem edits.

## Evidence and next live check

`manifest.json` binds source, logs and external packages. Failed runs are kept.
`task_latency_report` opens an existing encrypted profile read-only and reports
only the named task's event times, browser receipt/evidence and executor
aggregate. It neither connects as a native UI nor changes task state.

Authorization was completed for the unchanged optimized copy, and the exact
Sage task was attempted again. See the live acceptance result below; the next
live run requires a stable signing identity so the changed build can retain one
macOS permission identity.

## Live acceptance attempt — 2026-10-19

The user approved the macOS prompt, and the exact unchanged optimized Sage
build appeared enabled in Device Control and Data Access. Sage then reported
Accessibility as allowed. The task
`open a new tab in chrome and open youtube.com` produced the intended single
local action and the user approved it in Sage.

The attempt **failed**. Sage reported: “A new selected browser tab at the
requested address could not be verified; the URL was dispatched once.” The
read-only task report has zero browser receipts and zero verification
evidence; a subsequent Chrome accessibility snapshot still showed its existing
single selected tab and no YouTube tab. No page rendering was verified.

| Stage | Duration |
| --- | ---: |
| Task start to Sage approval request | 0.724 s |
| Sage approval wait | 6.378 s |
| Adapter action start to failure | 6.186 s |
| Task start to failure | 13.317 s |

The adapter action still used the previously installed six-second tab verifier.
Current source now bounds verification to 0.85 seconds **after URL dispatch**,
with focused deadline contracts and a passing SDK build. This is only a faster
failure bound; it has not made URL dispatch succeed or been installed into the
permission-granted app. This Mac has no valid code-signing identity available,
so a new ad hoc build would change Sage's macOS permission identity again.
There is no one-second live success claim.

## Current-source follow-up — 2026-10-19

Inspection found that the 0.85-second loop deadline was not applied to each
individual `AXUIElementCopyAttributeValue` call. Those synchronous IPC calls
could retain Accessibility's longer default timeout and overrun the loop's
deadline. The current source now sets a timeout on each queried element, capped
at 50 ms and further reduced to the action's remaining time. It also traverses
the bounded queue with a cursor rather than repeatedly shifting its front, and
rejects more than 1,024 enqueued elements per window.

The standalone native contract runner checks timeout clamping, short remaining
budgets, expired and non-finite values, the 0.85-second overall cap, and public
URL matching. The browser verifier's duration is now measured from a monotonic
timestamp recorded when URL dispatch returns, rather than from preparation
before the user approves. The SDK 26.5 `SageMac` product build passes. The Mac is locked in
the current computer-use snapshot, and this source has not been installed into
the permission-granted app; therefore no live Chrome action or one-second
end-to-end result was run. The captured task remains a failed browser-verification
attempt until a current installed build creates and verifies its own tab.

The next live acceptance requires a stable signing identity, then a build using
that identity and a single in-place permission grant. Repeat the same Sage task
once, recording Sage's own verified new-tab result and visible YouTube page
separately. Do not open YouTube through inspection tooling as a substitute.

## Current-source follow-up — direct request authority and isolated warmup

The Core now treats the exact, complete one-step local request as the one-use
authorization for opening that exact URL in the named signed browser. This is
accepted only when the active action is still present in the broker-owned
`IntentState`, its user provenance and compiler marker match, and reparsing the
stored user request produces the identical action. A focused Core test passes
for the direct request and rejects a model proposal, changed URL and removed
compiler marker. This source check removes the redundant in-app approval for
the user's exact tab-opening request. It does not satisfy macOS Accessibility,
prove URL dispatch or tab verification, or allow arbitrary model-suggested
navigation to skip approval.

Development profiles are now derived from the canonical app-bundle path, so
debug and QA copies cannot share the same Core socket/database accidentally.
App startup schedules full strict Chrome identity inspection on a utility task.
The first smoke measured scheduling at 0.075 ms, full validation at 13,547 ms,
and the warmed lookup at 29.9 ms. A rerun in a fresh process after the OS file
cache had been primed measured scheduling at 0.083 ms, full validation at
5,953 ms, and the warmed lookup at 27.1 ms. The background result is not a
task-latency result and a task submitted before warmup finishes may still wait
for the cold identity validation.

Current-source checks: `cargo test --locked -p sage-core --lib` passes with 495
passed and 9 ignored. `sh scripts/test-native-control.sh` passes the native
contract suite; that run reports the test runner's Accessibility status but
dispatches no UI action. The SDK 26.5 `SageMac` build and macOS-only repository,
Rust format and whitespace checks pass. The Mac was still locked in the latest
computer-use snapshot after the user approved Touch ID, so the current-source
Sage app could not be selected or driven. No successful new tab or one-second
end-to-end result is claimed.

The complete redesign and all release gates remain open.

## Follow-up after user-reported Touch ID approval — 2026-10-19

The user authorized selecting Sage after approving the visible Touch ID prompt.
The next computer-use state reported that the Mac was locked and could not be
automatically unlocked. No Sage entry was selected, no additional permission
prompt was opened, and the Chrome command was not run. The current native
contract suite passes its URL and deadline checks without performing a browser
action; it does not replace the requested live Chrome check or establish a
sub-second result.

## Source latency optimization — 2026-10-19

The native browser snapshot now batches accessibility role/children queries
and selected-tab state queries, retaining the bounded single-attribute path
when a batch result is unavailable. The browser smoke verifies selected-state
interpretation and the existing URL/deadline contracts, and the full native
contract script passes. This reduces IPC round trips in source; no live Chrome
measurement or under-one-second end-to-end result was captured.
