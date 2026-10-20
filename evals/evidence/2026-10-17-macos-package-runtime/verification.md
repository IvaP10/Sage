# Packaged macOS runtime checks — 17 October 2026

## Fixed live failures

The first packaged task probes authenticated but timed out before acceptance. A sample of the actual Core showed `unlock_storage` blocked in its production-service Keychain read. Development profile data and transport keys had been separated, but protected credentials had not. Debug Core now requires an explicit development flag, validates the owner-only profile and marker without following the final directory or marker symlink, and selects a canonical-path-derived Keychain service. Release parsing rejects the flag. Production credentials have no fallback into a development profile. A native history-open action completed in two fresh development sessions without granting access to production credentials.

The original probe also used unquoted filesystem paths, which the deliberately strict deterministic grammar refuses. The probe now quotes and validates literal fixture paths and requires successful local compilation before submission. That harness correction does not broaden the grammar or bypass policy.

The packaged document helper initially exited with `EINVAL` while applying an absolute 512 MiB address-space limit. The real macOS process already had much larger virtual mappings at launch. The helper now applies a baseline-relative growth bound, a 384 MiB requested-live-allocation budget, 12/15-second CPU limits and a no-subprocess limit. Core samples the same child's resident/physical footprint every 10 ms with a 512 MiB threshold and retains its parse slot through termination/reaping. This sampled monitor can allow transient overshoot and is not an instantaneous physical-memory ceiling.

## Actual execution

`native-package-results.json` records two authenticated, fixture-scoped tasks against the running, ad-hoc-signed packaged Core. Listing returned the three expected names, and reading the DOCX returned the exact canary text and paragraph location. Both tasks independently verified one action. Task acceptance took 6 ms and 1 ms; completion took 705 ms and 795 ms. These are two debug fixtures, not latency percentiles or general document performance. The command-line probe does not operate the desktop UI. Separately, the native client displayed the DOCX canary and **Actions verified, 1 of 1**.

`document-sandbox-results.json` records a real signed App Sandbox helper using the production entitlement file. The unconfined control could read/write the fixture and connect to loopback; the sandboxed helper could do none of those. Both refused subprocess creation and oversized heap/virtual growth. A DOCX protocol round trip passed in 6.772 ms, and malformed, oversized, digest-mismatched, trailing-byte and unknown-format requests were refused. The probe feature is excluded from normal packages. Cargo's artifact stream locates the executable, including on a clean checkout without legacy cache symlinks.

## Native state and limits

Explicit history access admits one pending request and correlates failures by request ID. A locked snapshot does not falsely complete the request; an unlocked snapshot or disconnect settles it. The client coalesces lifecycle invalidations into authoritative task refreshes and settles terminal task presentation from snapshots as well as compatibility task updates. Reference/text deltas do not create a snapshot storm.

The native contract script passes, including profile safety, bounded IPC-key reads, FIFO/symlink/hardlink refusal, history request settlement, lifecycle refresh coalescing, voice-start cancellation and field geometry. The final workspace run passed **663** tests with **53 ignored** and no failures, including **405** Core library tests and **2** launch-argument tests. Strict workspace/all-target Clippy and separate probe-feature Clippy passed. The actual Rust 1.98 and Apple Swift 6.4 toolchain versions and summaries are in `checks.json`; this is not a pinned Rust 1.89 run. Logs are retained in the external build cache's `qa/package-runtime` directory.

This is a development package, not Developer ID signing, notarization or installation qualification. No microphone or Accessibility permission was granted; real speech, native control, full XCTest, model quality, broad hardware/performance acceptance and the complete redesign remain open.
