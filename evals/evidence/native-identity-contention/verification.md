# Application identity preparation under contention

## Change

Full Chrome bundle validation held the cache lock and its preparation actor for
about five seconds. A previously validated app could wait for that unrelated
inspection. The cache now separates its short metadata lock from one full
validation lane. Preparation first tries a metadata-verified existing entry
without entering the occupied actor. Duplicate misses still coalesce and only
one full validator runs. A changed or unreadable post-validation snapshot is
rejected when an initial snapshot was available.

Full nested/resource/architecture validation, Apple signature requirements,
per-slice identity checks and fresh dynamic process validation remain intact.
The volatile cache still permits four entries for at most 60 seconds, only on
supported local APFS bundles within the existing scan bounds. It supplies no
execution grant or running-process identity.

## Measured component result

The standalone harness uses production identity and preparation code against
installed signed Chrome and Calculator bundles. It prepares Calculator, starts
a cold Chrome inspection, waits for a barrier immediately before the full
system signature check, then requests Calculator through the same preparation
actor. Both inspections must return the expected signed identities. No app is
opened and no browser action is performed.

Three interleaved baseline/current pairs ran on this Mac15,3, Apple M3, 8 GiB
host. Times are milliseconds.

| Pair | Baseline ready Calculator | Current ready Calculator | Baseline cold Chrome | Current cold Chrome |
|---|---:|---:|---:|---:|
| 1 | 4,811.366 | 1.449 | 4,868.233 | 5,610.212 |
| 2 | 4,669.828 | 1.392 | 4,695.227 | 4,741.508 |
| 3 | 4,799.745 | 2.077 | 4,825.244 | 4,855.629 |

Median ready lookup improved from **4,799.745 ms to 1.449 ms**. Cold Chrome
validation still takes roughly five seconds. An instrumented cold run attributed
4,708.983 ms to the full nested check and about 41.603 ms to both slice checks.
Its total was 4,849.518 ms; unchanged later inspections were about 24–25 ms.

The baseline cache and identity files match the previous setup-cancellation
source manifest byte-for-byte. The old private preparation actor was extracted
with visibility relaxed for the standalone harness. Timing instrumentation only
adds a barrier callback before full validation. Archived sources and hashes,
raw JSON results, compiler logs, and failed initial harness compilations are in
`manifest.json`. The initial harness used a blocking semaphore wait in an async
context; it was corrected to await a checked continuation before measured runs.

## Other checks and limits

Native cache contracts cover unrelated ready lookups while a validator is held,
duplicate miss coalescing, a single full-validation lane, rejected concurrent
bundle mutation, stable recovery, hidden/resource changes, replacement, failure,
external links, expiry and bounds. The SDK 26.5 Mac app build passes.

This is component evidence. It does not establish a successful Chrome task,
YouTube rendering or one-second end-to-end completion. The running Chrome-check
app is the unchanged older optimized package, without these contention or later
permission-request changes. Its separate source/binary provenance remains in the
[Chrome record](../chrome-opening/verification.md). All 22 release gates and the
remaining redesign are open.
