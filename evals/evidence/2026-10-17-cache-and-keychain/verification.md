# Document extraction reuse and native Keychain authorization

This is a macOS development checkpoint. The complete redesign remains active;
the release manifest still contains unfinished gates.

## Document cache

`sage-core` now reuses document extraction for exact bytes freshly read through
the file broker. The key also binds the resource boundary, pathname, file
identity and format. Neither lookup nor a hit grants access. File reads and
search execution share the cache; the independent search observer does not.

Retention is volatile and bounded to 16 entries, 8 MiB charged allocation
capacity, 1 MiB per entry and five minutes from insertion. Hits do not extend
expiry. Idle expiry uses a weak owner, and clear rotates an epoch before
removing entries, fencing old queued/in-flight parses. Context revocation and
chat archival clear it. The final owner zeroizes retained extraction text and
locations. Allocation charges are not RSS; active callers can outlive eviction,
and copies already delivered to callers or OS buffers are outside that claim.

Fixtures cover identity/content/path/scope/format changes, grant denial before
lookup, real file changes, invalid and failed parses, concurrent miss
coalescing, unrelated warm hits, LRU/byte bounds, expiry, owner release and
clear during queued/running parses. Integration fixtures use a fake parser;
they do not establish DOCX parsing quality.

The separate `document_cache_benchmark` uses an owned DOCX and the actual
signed App Sandbox worker, temporary SQLCipher databases and an in-memory
vault. Each new Core performs one cold and one cached authorized read. The
comparison checks complete, nontruncated extracted text and metadata, excluding
only the fresh per-task artifact reference. The initial harness incorrectly
compared those randomized references; its failure is retained alongside the
corrected run. This is Core submission to verified terminal state, including
fresh file reads and normal observation. It excludes GUI/IPC, real OS vault
authorization, model calls and final owner settlement. It is not a general PDF,
Office or service-latency benchmark.

Three final debug runs each used 21 ordered cold-cache/cached pairs on the same
small DOCX; the OS file cache was not flushed. All 126 reads were verified and
their normalized complete extraction outputs matched. Across-run median p50
was 15.292 ms cold and 8.289 ms cached; the median within-run p50 reduction was
45.3%. These repeated measurements qualify this fixture and scope only.

| Run | Cold p50 / p95 (ms) | Cached p50 / p95 (ms) | p50 reduction |
| --- | --- | --- | --- |
| 1 | 15.292 / 17.541 | 8.783 / 9.333 | 42.6% |
| 2 | 15.472 / 16.763 | 8.251 / 9.191 | 46.7% |
| 3 | 15.158 / 18.637 | 8.289 / 8.759 | 45.3% |

## Keychain authorization

Bootstrap-launched Core now delegates protected item operations to the
foreground Mac app through private `native_keychain_v1` frames. The real
`SecItem` query carries an authentication context and lets macOS request access
for Sage. No unrelated authentication prompt, ACL edit, plaintext fallback or
credential migration was introduced. Headless Core retains its direct OS vault.

Both ends check the exact profile namespace and closed accounts. Requests bind
the authenticated native session, fresh identity, operation, expiry and 16 KiB
value bound. The native lane retains ownership through the OS call. Core
accepts a private response for up to 90 seconds; late/replayed results cannot
satisfy later requests. Existing ten-second settings response deadlines remain
independent. The frame reader handles replies before the UI command queue, so
an accepted settings request cannot block its own credential response. Audit
checkpoints run on blocking workers and retain fresh OS anchor reads.

Bridge fixtures cover exact-session routing, write/delete acknowledgements,
disconnect, replacement, late replies, cancellation and bounds. The native
policy smoke check accesses no OS credential. An authenticated IPC fixture
drives save/removal through a fake native vault while a separately authenticated
browser remains connected; public frames contain neither private vault frames
nor the credential canary. Protocol Debug redaction and the presence of Rust
credential drop handlers are checked separately. Diagnostic clients cannot authenticate; browser clients
cannot negotiate the native feature.

The real development app was rebuilt, signed ad hoc, launched and connected.
Clicking **Load saved connections** reached `NativeKeychainAccess` and
`SecItemCopyMatching`; macOS launched SecurityAgent. The computer-use tool
refused access to that protected system process. User approval is therefore
required in macOS itself. The settings deadline returns control without
dismissing that OS request. No real API key, credential save/removal or remote
account/service request has been exercised in this checkpoint.

After the automated checks, computer use reported the Mac locked before a
fresh settings refresh could be attempted. Completion of OS authorization and
the protected settings/editor flow remain unverified. The app was left open;
no protected prompt was operated or dismissed by the assistant.

## Evidence boundaries

Exact source, binary and external log hashes, commands, measured results and
validation totals are recorded in `manifest.json`. Failed fixture/compile runs
are retained with the passing reruns. The running package predates later
test/example/documentation edits; its hashes are recorded separately. It is not
represented as an exact-current-source release.

Final default workspace tests: **717 passed, 0 failed, 53 ignored**. Combined
optional Core tests (`qwen35-worker-generate,qwen35-evaluation`): **477 passed,
0 failed, 9 ignored**. These overlap and must not be summed as unique tests.
Strict all-target Clippy passes for both configurations. Rust formatting,
patch whitespace, repository checks and release-manifest validation pass;
**22 qualification gates remain unfinished**. The native policy/contract script
passes, including a fail-closed result when Accessibility is absent, and the
full Mac source build and deep/strict ad-hoc signature verification pass.

The package is arm64 development output, ad hoc signed and not notarized.
Native Accessibility/microphone flows, a qualified local checkpoint, 16 GiB
hardware acceptance, distribution and the remaining redesign are still open.
