# Setup cancellation after a lost acceptance reply

## Source change

An optional setup check could be accepted by Core before its TaskAccepted reply
was lost. The old UI withdrew its pending payload and cleared cancellation
markers on reconnect, leaving no durable way to stop that accepted check.

`setup_checks_v2` adds a private, priority-lane `cancel_setup_check` command.
It carries only the original UUID and SHA-256 submission digest. Core serializes
it with admission, atomically records a cancellation fence, audit entry and
existing task's scope Stop, then signals the ordinary cancellation path. A late
first submission cannot start; a known accepted check is stopped without
resubmitting its original payload. Conflicting bindings and ordinary tasks are
refused. The acknowledgement means Stop was saved; already dispatched effects
retain their ordinary settlement rules.

The Mac client persists at most 16 request identities and hashes before sending
a check. No request text, folder path, credential or proof is stored there.
Unresolved records become cancellation requests after restart. Cancelled records
retry independently of setup visibility and clear only after a matching saved
Stop acknowledgement. Terminal task evidence clears completed checks. Reconnect
does not replay setup payloads, and the current UI requires v2 to start checks.
Core bounds fences for never accepted requests at 16,384 and refuses further
unknown cancellation admissions when full; existing accepted checks remain
cancellable. Fences are not silently expired into replayable requests.

## What was checked

- Cancellation before acceptance prevents both model and folder checks from
  creating a task, even with no available model.
- Cancellation after acceptance stops an in-flight local model check and a
  remote check awaiting release approval. Remote call count remains zero.
- Duplicate requests are idempotent; changed bindings and ordinary tasks fail.
- Encrypted-store reopen retains the fence and scope Stop. Storage also refuses
  an admission that bypasses the engine check.
- A saturated ordinary command lane does not reject setup cancellation.
- Swift contracts cover persistent recovery, matching acknowledgements, malformed
  records, capacity, session changes and late receipts.
- The current generated Swift model and folder SubmitTask encoders produce the
  same bytes and cancellation digests as Rust fixtures, including the nested
  read scope and a Unicode path.
- Full native SDK 26.5 compilation and native contract scripts pass.

Logs, source hashes, failed intermediate checks and the unchanged live artifact
are recorded in `manifest.json`. The wire harness uses generated SwiftProtobuf
code and built SwiftProtobuf objects; it performs no UI or application action.
Workspace validation has 751 passing tests and 53 ignored; the optional Core
configuration has 513 passing entries and 9 ignored across overlapping suites.

## Acceptance limits

This source was built separately while the previous Chrome package remained
unchanged. It has not been installed over the app waiting for Accessibility
authorization. An actual app kill/relaunch with a lost acceptance reply has not
been exercised. The live Chrome new-tab check is still blocked by the locked
desktop and pending macOS authorization; no successful tab or one-second result
is claimed. The full redesign and 22 release gates remain open.
