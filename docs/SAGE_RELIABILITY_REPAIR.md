# Sage practical reliability repair

User objective: fix the failures identified in the October 19 audit, use one
explicitly selected on-device LLM API, perform real operations, and report
failures without provider, protocol, execution, or success fallbacks.

Current worktree, including the pre-existing uncommitted changes, is the source
baseline. This document is a work ledger, not a completion or release claim.

## Requirements and acceptance

| ID | Requirement | Evidence needed | State |
| --- | --- | --- | --- |
| R01 | A usable selected local model, with truthful unavailable state | Real configured server completes an answer and a tool-driven task | The final candidate profile has the keyless local Ollama endpoint and `sage-small:latest` selected; Sage returned `2 + 2 = 4`. The small model's free-form browser planning remains unqualified and failed real probes. |
| R02 | Ordinary browser search wording | Parser regression plus installed Sage completes `open chrome and search youtube` | The exact request completed in candidate and installed source `96b25e3c`, with both launch and search verified and visible Google results. Current source `d453a6ce` additionally completed explicit YouTube-window, YouTube site-search and GitHub site-search requests. These recognized intents bypass inference. |
| R03 | Effective Accessibility access for the installed build | Sage reports allowed and performs its own native action | No Settings or permission changes were made. The final candidate's Settings panel reports Accessibility not granted for its ad-hoc identity. Calculator still opened without Accessibility; native UI inspection remains unavailable. |
| R04 | Built package matches source | Embedded package source ID, binary manifest and live build identity | The candidate and installed `~/Applications/Sage Development.app` embed source ID `d453a6ce7dd34cebaed919674ee2abae633c5fcea2c00682c53a874dfc69e4bc`. This is the current dirty source state. The package passes deep/strict signature verification and the installed copy completed the three advanced browser requests recorded below. |
| R05 | Working browser companion registration | Selected extension authenticates to this core | Chrome shows companion 1.0.3 enabled, ID `jgkkibfanakjakblialhcgficfekllbe`. It is registered to the installed app's exact `b01077964ffd9a0b` profile. The authenticated `browser_tab_opening_v2` connection completed real window/tab operations and reconnected after a Sage restart. |
| R06 | One profile across app, core, browser relay and keys | Profile-routing tests plus live pairing | Eight worker contracts pass, including a real Core/native-worker handshake. The installed app and current Chrome relay use the same exact profile; real requests completed through that connection before and after restarting Sage. Page pairing remains separate. |
| R07 | Normal browser URLs including search queries | Rust/Swift policy tests and live query navigation | Current live YouTube and GitHub query navigation completed through the companion. Each operation uses a one-use origin grant and created-tab/window readback; Accessibility is not required. The signed-app launcher never receives the URL. Wrong URL, tab, window or binding regressions fail without redispatch. |
| R08 | Complete browser search/control flow | Inspect page, fill/search, verify results with the active document | Public-site URL search completed live on YouTube and GitHub. Page inspection previously completed on the historical build. The 48 current companion contracts cover DOM search/controls, but current live DOM form entry and general model-directed page interaction remain unqualified. A URL search is not evidence of operating an arbitrary page form. |
| R09 | Reliable, bounded navigation verification | Cold/warm Chrome opens; wrong URL and timeout fail honestly | Warm Chrome tab/window operations and Sage restart recovery passed live. Wrong URL/window/tab and one-shot readback contracts pass. Real cold Chrome startup is not yet qualified; the user's open browser work was preserved. |
| R10 | Real OS readiness, not socket availability | Permission denial prevents advertising/dispatching controls | Readiness, live revocation and legacy-client refusal regressions pass; socket presence never grants AX tools |
| R11 | Grounded observe-act-observe planning | Model can request scoped live app/page observations | Installed 0.8B local model completed a paired-page read and answered its title with independent verification; native app inspection remains unqualified |
| R12 | Specific failures and accurate dispatch settlement | Pre-dispatch denial stays failed; uncertain dispatch is never retried | Specific UI errors and correlated no-dispatch settlement/restart regressions pass |
| R13 | Local-server API compatibility | Keyless loopback Chat/Responses tests and real server | Native Ollama, Chat Completions and Responses are explicit routes; loopback keyless and complete-response contracts pass; Ollama options are now capped at 6,144 context and 512 output tokens |
| R14 | Compact bounded model requests | Measured payload reduction; only available tools in schema | Final 27-tool comparison: 61,385 to 35,010 bytes (43% smaller), retaining model-visible argument signatures; the exact search request bypasses the LLM |
| R15 | Inspectable diagnostics and honest acceptance | Private runtime log, native checks, source tests, live workflow evidence | Core log capture and embedded-source provenance implemented; current package is signature/provenance verified; XCTest remains unavailable without full Xcode |
| R16 | No duplicate approval for a direct app launch | Direct-intent Calculator test, prepared-action integration test and live app flow | The final packaged build completed a fresh literal “Open Calculator” request without an approval step; Calculator was running afterward. |
| R17 | Never treat malformed model output as completed work | Provider regression plus real local model probe | Tool-name answers and exact echoed imperative requests cannot finish a task; the 1.7B model still fails browser-search planning, so general free-form tool planning is unqualified |
| R18 | No provider or execution fallback | Failure tests plus trace of selected endpoint and worker result | Model endpoint selection is explicit; provider failures do not switch providers, and action failures do not try another executor. The old native URL-dispatch route is removed; the extension is the sole tab-opening executor. Live full-flow acceptance remains incomplete |
| R19 | Ordinary filenames in a selected folder | Real scoped read without a model, ambiguity/traversal rejection, live app read | Passed live on installed source `d453a6ce`: selecting `/private/tmp/sage-scope-live-20261020`, then sending `Read sample.txt`, returned the exact 39 fixture bytes and Completed without another approval. Parser/core ambiguity and traversal refusals also pass. |
| R20 | Responsive folder selection | Chooser accepts a folder, returns to the same chat and applies only its selected folder | The retained native chooser accepted the exact fixture folder twice after Go to Folder selected the directory. Sage displayed only that folder in its draft scope. CUA timed out when observing the dismissed standalone panel; Cmd+N returned to the existing draft without losing its selection. This establishes folder acceptance and scope handoff, while automatic focus restoration after dismissal still needs separate qualification. The earlier disabled button does not establish an app freeze. |
| R21 | Manual retry keeps its selected read scope | Retry the same failed scoped task without losing its folder contract | Passed live across a full app restart: `Read retry-missing.txt` first failed because the scoped file was absent. After the restart and creation of that test file, Try again completed a fresh scoped read of its exact 46 bytes without reselection or approval. The original failure remained in history. Broker-derived read roots survive in encrypted task state and wire updates; write scopes, action grants and provider releases are not reused. |
| R22 | Accurate browser setup and status | Setup distinguishes new-tab connection from optional page pairing and shows current capability status | Verified in installed Sage: its own Settings shows `Connected for new tabs`, a check time and Refresh connection. Setup separates opening a destination from optional page pairing and no longer says Accessibility is required for opening. The status reads only broker connection metadata. |
| R23 | Native companion authenticates with current Core | The real worker registers its capability against a real Core server, then Chrome completes the flow | Live diagnosis found that the worker declared capabilities while signing the legacy empty-feature transcript. Core correctly rejected it. Both directions now bind the actual feature lists; missing, extra or unsigned negotiated capabilities are rejected. The real-Core regression failed before the fix, all eight worker tests pass, and real installed companion operations now complete. |
| R24 | Immediate search after restarting Sage | Keep Chrome open, restart Sage and send a request immediately | The prior installed build reproduced the eight-second versus thirty-second reconnect failure. Current source waits up to 35 seconds before its first URL dispatch and remains cancellable. Immediately after restarting the current installed Sage, the combined YouTube window/search request began while disconnected, waited for the existing companion, then completed with both actions verified and visible results. No extension reload or extra approval was used in this recovery test. |
| R25 | Requested new Chrome window is a real separate window | Real installed `Open YouTube in a new Chrome window` plus combined site search; wrong placement fails | Passed live on source `d453a6ce`: YouTube opened in a separate one-tab window; a combined Rust tutorial search opened another requested window; a GitHub query opened a new tab. Each request completed with 2/2 broker-verified actions. `new_window` is preserved through the compiler/broker/verifier, companion 1.0.3 calls the specified creation API once, and capability v2 excludes stale companions. All 48 JS contracts and the full 803-test Rust run pass. |
| R26 | Routine opening should not request consequential-action approval | Policy tests, model-proposed opening integration and installed Music flow | Installed source `402ab4f6` treats opening an identity-checked app or validated public browser destination as routine scope. The model-proposed opening test retains a one-use native grant and independent observation without an approval; external-content proposals and incomplete voice prefixes retain their boundaries. |
| R27 | Native Music requests must open Music and report unsupported playback accurately | Exact installed screenshot request, starting with Music closed | The exact request opens `com.apple.Music`, verifies the native launch and reports Partially completed inline. There is no approval dialog, browser action or failure alert. Native track playback remains unsupported and is explicitly reported. |
| R28 | Show plain action results without backend details | Installed old interrupted/partial/success chats, a normal answer and fresh success/failure | Installed source `99d59c2f` shows only `Action completed` or `Action not completed` for terminal action results. Technical disclosures, execution cards, verification warnings and Activity are removed. Saved replies use the same presentation; ordinary answered questions keep their answer. |

## Current October 21 plain action results

Installed source: `99d59c2fd51f19aa25be7052ae225169340f13bd8a2c59243be3ed40804b176f`
at `/Users/ivanpadeliya/Applications/Sage Development.app`. The installed package
matches the current runtime source and all six packaged executable hashes, with
deep/strict signature verification.

At the user's explicit request, terminal action replies now show one plain line:
`Action completed` or `Action not completed`. Partial, failed, cancelled,
interrupted and unconfirmed results never become completed results. The main
chat no longer renders the execution status card, duplicate summaries, raw errors,
Technical details disclosures, verification warnings, action counts or Activity.
Saved messages are presented through the same task-state mapping, and task
errors no longer also trigger a modal. The companion uses the same result labels.
This presentation supersedes the descriptive partial-result UI in R27; native
track playback remains unsupported.

Live installed checks covered the exact old interrupted Music chat from the
screenshot, a saved partial Music request, a saved successful launch and the
normal question whose answer remains `Paris`. A fresh missing-app request showed
only `Action not completed`, without an error dialog. A fresh `Open Apple Music`
request showed only `Action completed`. The old interrupted chat was also
visually inspected: the diagnostics, cards and disclosure controls are absent.
The native app build, native contract runner, 48 companion JavaScript contracts,
repository guard and diff checks passed. XCTest was not run with this Command
Line Tools installation. This change alters presentation; saved execution facts
and verification remain authoritative.

## October 21 routine opening and native Music correction

Installed app: `/Users/ivanpadeliya/Applications/Sage Development.app`.
Installed source: `402ab4f6106bff021c25f9fcffb1926bb11f7e31a29a7e7512e6d4e04d5572e0`.
The package and installed copy match the current runtime sources and all six
executable hashes, and pass deep/strict code-signature verification.

The screenshot exposed two independent defects: `open_browser_tab` inherited
the catch-all consequential risk and mandatory approval, while the native
application aliases omitted Music. The compound request therefore reached the
model, which substituted `music.apple.com`. Routine opening now uses ordinary
task scope for both literal and model-proposed openings. Signed identities,
validated destinations, expiring one-use grants and independent observation
remain required. This does not authorize generic UI gestures, submission,
destructive operations, file reads or provider data release. Untrusted external
content still cannot directly propose executable actions, and an unfinished
voice prefix does not inherit routine opening scope.

Music, Apple Music and Spotify have native aliases. A bounded native music-app
opening followed by a playback request opens that app and preserves the missing
playback portion as an explicit incomplete outcome. This is separate from the
all-or-nothing executable grammar. No track is hardcoded, and no website is
substituted. The planner also receives the native-app preference. Native track
playback is not implemented by this repair.

The first installed live launch exposed another defect: Launch Services started
Music, but the client failed after one second without explicitly transferring
activation. The native launcher now waits for launch readiness, transfers
activation from Sage and checks the actual foreground process within the grant,
request and five-second activation deadlines. There is still one launch dispatch.
A subsequent cold native opening completed successfully, and an already-running
Music opening also passed.

On the final installed source, with Music confirmed closed, sending
`open apple music and play a coldplay by kid laroi` through Sage opened Music
without an approval or error dialog. Activity shows exactly one verified action,
`Open com.apple.Music`, and the final task status is **Partially completed**. Its
inline response states that the music app is open and Sage did not start or
verify the requested track. An incomplete closure retains verified effects and
cleans up authority atomically; it does not claim the full task succeeded or emit
a modal-triggering error event. Tests also retain Interrupted status for any
unsettled effects and prevent duplicate final replies.

Validation: 536 Core tests passed, 10 explicitly ignored; strict all-target Core
Clippy, formatting, repository and diff checks passed. The native contract
runner and all 48 companion JavaScript tests passed. The runner now exercises
the current companion contracts instead of referencing the deleted native
Accessibility tab-opening implementation; its obsolete smoke test was removed.
These results do not qualify native media playback or a general music-control
integration. The earlier failed launch remains in history as Interrupted.

## Chrome companion repair in progress

- The failure had two independent causes: the old route sent a URL through
  Launch Services and then tried to inspect Chrome with Accessibility; that
  could dispatch without creating a verifiable tab. After changing the route,
  the first core integration test exposed a second mismatch: effect ownership
  still expected an application target although the approved capability is
  origin-scoped. Both paths are corrected in source.
- `open_browser_tab` now compiles only to the Browser executor, does not depend
  on Accessibility, retains the signed Chrome identity check, and uses a
  one-use browser-origin grant. The companion opens the exact approved URL,
  then reads back the created tab ID and address. It never reads the old page
  for this action. The old native execute/observe implementation and feature
  advertisement are removed.
- A direct browser request now includes a separate prerequisite signed-app
  launch. After that verified launch, Core waits up to 35 seconds for the
  same companion capability before the first URL dispatch. It never sends a
  URL through the native launcher. Opening installed apps and validated public
  browser destinations now uses routine task scope, including model-proposed
  openings, as recorded in the October 21 correction above. Other operations
  retain their policy and approval requirements.
- The MV3 worker connects whenever it starts and schedules a Chrome alarm after
  disconnection. Reconnection uses only the registered native host, restores no
  page pairing and replays no action. This fixes the Chrome-before-Sage order.
- The extension sends a protocol hello before the native host advertises its
  capability. The host intersects that claim with Core's supported features,
  so a stale extension cannot make the tool appear available. Sage's setup
  text now discloses Chrome's `tabs` permission: the permission includes tab
  URL/title metadata, while the companion code uses it only for Sage-created
  tabs and pages explicitly paired through its toolbar action; there are no
  host-wide content scripts or host permissions.
- Live deployment exposed an additional authentication mismatch: the native
  worker declared `browser_tab_opening_v1` but signed the old empty-feature
  transcript. Core rejected every connection. The worker now signs its exact
  feature list and verifies Core's signed negotiated list, requiring an exact
  match. A real private-socket Core/worker regression reproduced the failure
  before the fix and passes afterward. This test closes a gap in the earlier
  isolated hello/relay tests, which did not exercise the full handshake.
- Source evidence: 48 companion JavaScript tests pass, including exact URL,
  capability scope, one-use behavior, address mismatch, and no redispatch.
  The Core route test covers warm/cold connection, failed launch and wrong-tab
  outcomes; all eight native-worker tests pass. The latest full workspace run has
  803 passed and 55 explicitly ignored tests across 33 suites. Real current
  installed window/search and Sage restart checks are recorded below. General
  model-directed page controls and real cold Chrome startup remain separate.

## Current installed browser acceptance, October 20

Installed source: `d453a6ce7dd34cebaed919674ee2abae633c5fcea2c00682c53a874dfc69e4bc`.
App: `/Users/ivanpadeliya/Applications/Sage Development.app`. Companion 1.0.3
was reloaded in Chrome using the already authorized permissions; no macOS
Settings or permission changes were made.

| Request sent through Sage | Broker result | Independent visible result |
| --- | --- | --- |
| Open YouTube in a new Chrome window | Completed, 2 of 2 actions verified | Separate Chrome window with one browser tab at YouTube |
| Open YouTube in a new Chrome window and search for Rust ownership tutorials | Completed, 2 of 2 actions verified, immediately after restarting Sage with the companion initially disconnected | Another requested window; YouTube's search field contains the query and relevant ownership/borrowing videos are visible |
| Search GitHub for local LLM in a new Chrome tab | Completed, 2 of 2 actions verified | New tab with repository search results for `local LLM`; GitHub subsequently adds its default `type=repositories` filter |

These exact requests produced no redundant Sage approval. They are supported
literal intents compiled before inference. This evidence does not qualify the
0.8B model for arbitrary planning or prove generic DOM form control. Cold
Chrome startup, native Accessibility controls and picker focus restoration
remain explicit limits. Installed relative-file reading and persisted scoped
retry subsequently passed on October 21, as recorded in R19-R21.

The custom first-party candidate runtime remains experimental. Normal startup
must not spawn a health-only inference worker or imply a bundled model is ready.
Local dictation and synthesis remain optional OS features; no external STT/TTS
service is introduced.

## Current external constraints

- The user authorized Ollama, Accessibility and companion installation for testing, then explicitly instructed us not to repeat permission requests. The Mac was unlocked for the final live checks. No System Settings or permission changes were made.
- The inspected Ollama listener is restricted to 127.0.0.1:11434 with cloud disabled and one inference request at a time. The selected `sage-small` remains on `qwen3.5:0.8b-q8_0`; the separately downloaded `qwen3:1.7b` is 1.36 GB on disk and exposed as `sage-text-small` with a 6,144-token context and 512-token output cap. Loaded-model state varies during tests; other existing models were preserved.
- The Mac has no persistent signing certificate. The user-authorized build
  `1288a6d7dec2` reported Accessibility Allowed. Rebuilding with ad hoc signing
  changed the app identity; the later `fae772372a2b` copy reports Not granted.
  A current keychain check found zero valid code-signing identities. The installed
  and rebuilt app designate different code hashes, so a rebuilt app cannot inherit
  the old Accessibility grant. A stable signing identity is required to preserve
  this permission across updates.
- The selected toolchain is Command Line Tools. `xcodebuild` is unavailable and
  `swift test` cannot find XCTest. The default macOS 27 SDK build lacks the
  `SwiftUIMacros` plugin, but SageMac and the packaged development app now build
  successfully with the installed macOS 26.5 SDK and Swift's native build system.
  Live native acceptance remains separate.

These constraints do not justify skipping independent source repairs. Completion
requires the installed real workflows, not just a build, mocks, a shorter timeout,
or a successful operation performed by Computer Use outside Sage.

## Validation record

- Baseline audit: Rust workspace, 35 browser contracts, native contract runner,
  repository guard and native product build passed; all 22 release gates pending.
- Initial model changes: 502 Core tests passed, one old loopback test expected
  a remote data-release approval. That test was updated for the selected local
  provider contract; hosted approval coverage remains separate.
- Protobuf generator was built in the external build cache. The new adapter
  effect-state field is generated from the v2 schema, not hand-edited.

Further results must name the source state and distinguish mocked API/native
contracts from a real local model, installed Accessibility, paired Chrome,
page rendering, and final task verification.

## Installed build and real model checkpoint

- Installed app: `/Users/ivanpadeliya/Applications/Sage Development.app`.
- Runtime source ID: `1288a6d7dec26727be3484fc063b8201b4a48f39bc36f16e72ec6aa5a0dd55bf`.
- The package and installed copy both pass deep, strict code-signature verification;
  hashes of all six executables match the external package manifest.
- The first build's runtime feature used a colon, which the authenticated feature
  syntax rejects. Its real launch failed. This was corrected to a period and a
  full authenticated-handshake regression was added. The corrected build then
  launched and authenticated successfully. The failed first build is not acceptance.
- A standalone real model diagnostic with default thinking produced a poor
  structured answer. A separately prompted native Ollama call with thinking off
  answered `17 × 23 = 391` in 0.96 seconds (69 prompt tokens, 35 output tokens).
  This demonstrates that API configuration can work; it is not a Sage UI/tool-loop
  acceptance result or a controlled isolation of the effect of thinking alone.
- Sage's explicitly selected `/api/chat` route now sends `think:false`, an 8,192
  context-token limit, 2,048 output-token limit, and a two-minute idle unload.
  It never retries via Chat Completions or Responses. Those remain separately
  configured protocols.
- Current Core suite: 514 passed, 0 failed, 10 ignored. Browser suite: 42 passed.
  Standalone native contracts and SDK 26.5 app build pass. The final workspace run
  with the actual package build identity passed (780 tests, zero failures). XCTest remains unavailable
  in this Command Line Tools installation.
- This section records the `1288a6d7dec2` checkpoint. Later installed evidence is
  recorded below; no release gate or workflow benchmark was marked complete.

## Installed UI checkpoint

- The corrected installed app launched and authenticated to its matching Core.
  Settings displays build `1288a6d7dec2`, Assist mode and the exact private profile.
- In the installed Setup UI, saved `Ollama · Qwen3.5 0.8B`, endpoint
  `http://127.0.0.1:11434/api/chat`, model `sage-small`, with an empty key.
  The selected-model check reached **Checked — The selected model answered the
  test request**, and the chat receipt is **Answered**.
- Accessibility subsequently reported Allowed for this build. The user then
  instructed us to stop changing System Settings. No further permission changes
  were made; a later rebuild exposed the ad hoc identity limitation described above.

## October 20 live failure investigation

- Installed diagnostic source: `fae772372a2bb71a2bb2ab64bf291990510ee25220a5fafea759bf56ba5f089b`.
  The installed copy matches all six packaged executable hashes and passes deep,
  strict code-signature verification. Further window-read repairs are newer source.
- `open chrome and search youtube` compiled to one encoded Google search URL.
  The first attempts failed because Chrome 155.0.8059.80 was still running while
  the installed bundle had updated to 155.0.8059.85. macOS returned its old signed
  `code_sign_clone`, with a different executable path and CDHash. After a normal
  Chrome relaunch, the exact dynamic identity check passed. The new error explains
  quitting and reopening the changed app; the identity checks remain intact.
- Read-only inspection of the encrypted development journal showed that the next
  two URL requests **were dispatched**, to Chrome PID 11089, in 253 and 41 ms.
  Their execution replies were successful with `effect_state=DISPATCHED`.
  The later window-read observation failed, so Interrupted/Uncertain was correct.
  This corrects the initial inference that the generic window error happened
  before dispatch. The earlier signature failures stayed Failed with
  `NOT_DISPATCHED`, including after restart.
- `BrowserTabOpening.snapshot` previously allowed only 50 ms per AX call and
  `observe` abandoned the whole check if its first snapshot threw. New source
  allows a bounded 250 ms AX message and polls only `cannotComplete`/`noValue`
  reads until the existing deadline. Permission, process and structural errors
  still fail directly. No URL dispatch is retried. Errors now retain the AX
  status and distinguish unsupported window information from a read failure.
- Unverified receipts retain their actual failure detail in the conversation.
  Non-permission errors no longer offer Open Settings as their default remedy.
- A real installed math request answered **17 multiplied by 23 equals 391**.
  At that build, `open calculator` asked for a redundant Sage approval, then
  launched the signed system app and reached Completed. A scoped local file
  read returned the fixture's exact 58 bytes and reached Completed.
- The bundled Chrome extension was loaded from the installed app and registered
  through Sage's own UI, extension ID `jgkkibfanakjakblialhcgficfekllbe`. Its Setup
  check returned **Checked — The paired page returned a fresh connection binding**.
- On `fae772372a2b`, the local model proposed `inspect_browser_page` for
  **What's the title of this page?**. Exact approval, real DOM read and independent
  verification completed; the final answer was **Wikipedia, the free encyclopedia**.
  This proves this model/tool loop and does not prove native AX navigation.
- The 0.8B model also produced invalid answer/plan combinations, reasoning instead
  of an answer, and an echoed search request without action. Native Ollama now
  receives an exclusive answer-or-plan schema. The prompt includes a grounded
  inspection example, and paired-page wording is recognized as an explicit page
  reference. General tool selection remains a model-quality acceptance issue.
- A text-only `qwen3:1.7b` candidate (official registry download 1,359,292,957 bytes)
  is being downloaded under the user's small-model authorization. It is not yet
  selected or qualified. The same local Ollama endpoint and one-loaded-model limit
  remain in effect; no provider/model fallback or external speech service is used.
- The post-readback/schema regression checkpoint passed 781 Rust workspace tests,
  zero failures, 55 ignored, across 33 suites. The subsequent paired-reference
  language regression passed. Final source/package checks are still being collected.
- Final package source `c26dfdb525a6a47f6d72068f95a4742e7ee6ba46c5a37ef07759fcd3ef48eaa3`
  passes the same complete 781-test workspace run, SDK 26.5 app build, repository
  guard and whitespace checks. Its deep/strict signatures and six executable
  hashes are verified. The package is in the external `reliability-window-final`
  cache directory; installation and native acceptance await the unlocked Mac.

## Redundant app-launch approval correction

- Root cause: the policy classifies app launches as consequential, while the
  one-step direct-user authorization exception covered browser URLs only. This
  made Sage ask again after the user had already said `open calculator`.
- The Core now treats only a single exact, locally compiled user request to open
  a prepared signed app as its own one-shot authorization. Model-proposed,
  routine-based, and multi-step app launches continue through approval. The
  one-use executor grant, signed application identity and independent running
  process verification remain required. Partial speech prefixes are explicitly
  marked and continue waiting for approval until the request is finalized.
- The Core suite passes 516 tests with zero failures and 10 ignored, including
  direct app launch, signed-target mismatch, model proposal, multi-step and
  streamed-prefix checks.
- Source `5ce78d828a90e27dc786ce29e5ccf2f678db1436098a2bb1c8f932582a77d0dd`
  is packaged at
  `~/Library/Caches/Sage/build/4277986387/packages/macos/arm64/app-launch-approval/Sage Development.app`;
  provenance, all six binary hashes and deep/strict signature checks pass.
  The currently installed copy predates this fix. Live UI retest is pending:
  Computer Use timed out while reading Sage's open folder picker. No system
  permissions were changed.

## Small Ollama planner candidate

- The user-authorized `qwen3:1.7b` pull completed at 1.4 GB on disk. A separate
  `sage-text-small` alias uses Q4_K_M, 8,192 context, 2,048 output tokens and
  temperature 0.2. The pre-existing `sage-small` and its source tag are intact.
- Three synthetic probes produced a valid page-inspection plan for a title
  question, a valid search-field plan for “Search for Alan Turing,” and the
  answer `391` for 17 × 23. A synthetic request using the exact phrase “open
  chrome and search youtube” instead proposed inspecting the current page, so
  model tool choice remains imperfect. The deterministic intent regression for
  that exact phrase passes and yields one encoded Google search URL without a
  model call.
- During probes Ollama loaded 2.4 GB at an 8K context; reported free memory moved
  from 46% before the run to 22% during generation. After explicitly stopping
  the model, Ollama had no loaded model and free memory returned to 65%. The
  candidate has not been selected in Sage's saved connection because the app
  window is currently inaccessible to Computer Use.
- Follow-up probes after adding explicit web-search routing and the canonical
  Chrome bundle identifier still returned `Answer("open_browser_tab")` instead
  of an action graph. This is schema-valid but task-invalid, so the small model
  is not dependable for free-form browser planning. A new provider guard now
  rejects an exact tool identifier returned as plain text; the exact literal
  request remains handled by the deterministic intent compiler.
- Sage previously overrode the Ollama alias with `num_ctx=8192` and
  `num_predict=2048`, which defeated smaller alias settings and loaded 2.4 GB.
  The local request now caps context at 6,144 and output at 512 tokens; the
  `sage-text-small` alias uses the same limits. The actual load fell to 2.1 GB.
  After stopping it, `ollama ps` was empty and memory later returned to 47% free.
  No model is left loaded by this audit.

## Current package and native verification status

- The refreshed package at
  `~/Library/Caches/Sage/build/4277986387/packages/macos/arm64/source-id-verified/Sage Development.app`
  embeds runtime source `05c44bd810c8f9de47af530365c384487a1efed361657d618a1ff156b040211c`.
  The macOS product build, repository guard, provenance check and deep/strict
  signature verification pass. The full Rust workspace passes 783 tests, zero
  failed, 54 ignored.
- The installed copy is still source
  `fae772372a2bb71a2bb2ab64bf291990510ee25220a5fafea759bf56ba5f089b`; it does
  not contain the app-launch approval fix or the current browser observation
  fix. The corrected provenance helper reads these IDs from each bundle and
  reports `matches_current_source=false` for the installed app and `true` for
  the fresh package. The current Computer Use state says the Mac is locked, so
  the rebuilt package was not installed or live-tested.
- `python3 scripts/check-v2-release.py --require-ready` still reports 22
  production-evidence gates pending, including native macOS and browser live
  acceptance, local-model quality/offline evaluation, quantization, security,
  crash recovery, 16 GB performance, signed distribution, updates and supply
  chain review. Passing the Rust workspace does not satisfy those gates.
- This machine has zero valid code-signing identities. Its development package
  is ad hoc signed, and rebuilding changes the macOS permission identity. Do
  not replace the installed copy expecting its Accessibility grant to survive;
  doing so would recreate the permission prompt the user asked us to stop
  repeating. No Settings or permission state was changed in this follow-up.

## October 20 follow-up: Calculator approval and browser inspection bound

- The duplicate Calculator approval occurs because the installed
  `/Users/ivanpadeliya/Applications/Sage Development.app` still embeds source
  ID `fae772372a2bb71a2bb2ab64bf291990510ee25220a5fafea759bf56ba5f089b`.
  The direct-app authorization correction is present in the working source and
  current uninstalled `c8c5e2...` package, but not in that installed copy.
  Current tests pass for the exact `open Calculator` intent and the prepared
  app execution path without an approval click. Model-proposed, multi-step and
  unfinished streamed requests retain approval.
- Current runtime source ID is
  `c8c5e259b284d6c3d4f2c1e11fb12a7126e427eecf74aa7707b5a7a01d0c79f9`.
  The latest full offline Rust workspace run passed 788 tests, zero failed,
  55 ignored; formatting, whitespace and repository checks passed. The prepared
  integration now exercises “Can you open Calculator?” through a signed target,
  one-use grant, dispatch and fresh observation without a redundant approval.
  A regression also checks that an invalid model browser URL reports its action
  and canonical-URL requirement, while the corresponding canonical URL parses.
- The latest browser source now allows up to 32 windows, 2,048 accessibility
  nodes per window, 4,096 queued nodes, and a 2-second snapshot attempt window,
  while retaining per-message and total verification deadlines. Transient
  `cannotComplete` reads propagate to bounded retry instead of being treated as
  missing children. No browser URL is retried. The standalone browser contracts
  pass; the screenshot failure is not live-verified.
- The first package attempt using the default macOS 27 SDK failed because its
  SwiftUI macro plugin is missing. Building with the installed macOS 26.5 SDK
  and `--build-system native` succeeded. The resulting app at
  `dist/macos/arm64/source-c8c5e259/Sage Development.app` embeds the exact
  current source ID, matches all six recorded executable hashes and passes deep,
  strict code-signature verification. It is ad hoc signed and remains separate
  from the installed app. The last Computer Use check reported the Mac locked;
  no permission or Settings changes were made.

## October 20 follow-up: model echo and ordinary phrasing

- A real, side-effect-free Ollama provider probe sent **open Chrome and search
  YouTube** to `sage-text-small` (`qwen3:1.7b`, Q4_K_M, 1.4 GB). The response
  completed in 8.6 seconds after a 3,760-token prompt, but returned the original
  request as `answer` and an empty action list. No browser operation was
  dispatched. This is direct evidence that the candidate cannot be trusted to
  choose browser tools from free-form language. Ollama was stopped afterward;
  `ollama ps` was empty and system free-memory reported 52% on the later check.
- Core now rejects an exact normalized echo of an imperative request at the
  common answer-finalization boundary. An integration test submits an
  unsupported polite browser command to an echoing fixture provider and proves
  the task ends Failed with zero actions rather than Completed. It performs no
  retry or provider fallback.
- The bounded intent compiler now recognizes polite prefixes and terminal
  question punctuation for direct app opening and browser search. Regressions
  cover **Can you open Calculator?** and **Can you open Chrome and search
  YouTube?**; these become typed, single-step actions without an LLM call. The
  prepared signed target, one-use grant and post-launch verification remain in
  force.
- The installed bundle still embeds `fae772...`, so these current-source fixes
  have not reached the running app. A source-matched development package now
  exists, but it has not been launched or live-paired; the Mac is locked and its
  ad hoc signing identity differs from the installed copy.
- A further no-side-effect Ollama probe sent **Could you launch Chrome to look
  up YouTube and summarize the results?** to `sage-text-small`. After 13.0
  seconds (3,866 prompt and 187 output tokens), the 1.7B model proposed three
  actions: open the YouTube homepage without its canonical trailing slash, use
  `search_browser_page` on an assumed active page, then scroll. Sage rejected
  the first action before execution, and no browser request was dispatched.
  This confirms the small model still does not follow the explicit search-tool
  guidance for free-form plans. Core now reports the invalid action and the
  trailing-slash rule instead of a generic schema error; direct literal search
  requests continue through the deterministic intent compiler.
- The probe loaded about 2.1 GB of model memory on this 8 GB Mac and lowered
  system free memory from 59% to 22%. Ollama was stopped immediately afterward;
  `ollama ps` was empty and the next memory check reported 26% free. This was a
  parser-only diagnostic, not a live Sage or browser workflow test.

## October 20 installed Chrome live test (intermediate behavior, superseded)

- The actual browser failure was in the verification contract. `open_browser_tab`
  did not merely ask Chrome to open a URL: Sage also required Accessibility to
  enumerate Chrome windows and prove the selected tab address changed. That
  second operation could hit the supported AX window/time bound after Chrome had
  already accepted the URL, producing the screenshot's inspection error and an
  uncertain task. A rebuilt ad-hoc app also has a different macOS TCC identity,
  so an older Accessibility grant does not establish access for the new build.
- An intermediate build separated public URL dispatch from tab-address
  inspection. It validated and sent the URL to signed Chrome, then recorded only
  a process dispatch receipt. This path did not require Accessibility, but it
  also could not establish that the selected tab opened; the later live test
  showed that the UI still called it Completed. The strict no-fallback section
  below supersedes this behavior.
- From the installed source `44c95887ac795fd96ed794b89c1d2d71156ea66aab030b71999a453fd4039188`,
  **Open Chrome and search YouTube** completed in Sage. Chrome visibly showed
  Google results for `YouTube` at `google.com/search?q=YouTube`, including the
  official YouTube result. This is the Google search interpretation; it is not
  an internal YouTube video search. The final installed bundle adds the
  companion-status correction and embeds source
  `4cd8cf0f620025c3636974b0fc388b1cdd1f6b3b253b3d94be937a45e96b9ae3`.
- Chrome already had the unpacked Sage Browser Companion loaded from the app's
  `Contents/Resources/BrowserCompanion` folder and registered to the matching
  Sage profile with extension ID `jgkkibfanakjakblialhcgficfekllbe`. Its
  manifest requests `activeTab`, `scripting`, and `nativeMessaging`; clicking
  its toolbar action granted temporary access to that test tab, and the native
  host process opened a local connection to the Sage broker. The toolbar had a
  stale “Native host has exited” title because reconnection did not reset the
  old error. The bundled extension now resets to “Pairing this tab with Sage…”
  and reports connected only after a Sage request. Chrome reload and live
  status verification remain pending because the Mac locked during the final
  check. A Sage page-read approval appeared during the follow-up; it was stopped
  because authorization covered binding the tab, not reading its page content.
- The Calculator approval correction remains in the installed package and the
  exact one-step Calculator path passes Core policy/integration tests. Its final
  installed UI retest is pending the Mac being unlocked.
- The final app at `/Users/ivanpadeliya/Applications/Sage Development.app`
  passes deep/strict signature and package-provenance checks for source
  `4cd8cf0f620025c3636974b0fc388b1cdd1f6b3b253b3d94be937a45e96b9ae3`. The
  package used the installed macOS 26.5 SDK with Swift's native build system;
  the default 27 SDK on Command Line Tools cannot load `SwiftUIMacros`. The
  offline workspace suite, repository guard, Rust formatting, extension JS
  syntax, manifest JSON, and whitespace checks pass. The production release
  checker still reports 22 incomplete evidence gates.
- The current Settings view showed local Ollama `sage-small` (`Qwen3.5 0.8B`)
  selected. `ollama list` shows the existing 1.0 GB model and the separate
  1.4 GB `sage-text-small` candidate; `ollama ps` was empty. The 1.7B planner's
  earlier real probes returned echoed requests or invalid browser plans and
  used about 2.1 GB while loaded on this 8 GB Mac. This is why ordinary literal
  open/search commands now use the deterministic parser, while free-form
  browser planning is still not qualified. No external TTS or STT service was
  introduced.

## October 20 final installed verification

This section supersedes earlier statements that the latest package was still
uninstalled or awaiting the Mac to be unlocked.

- The installed app at `/Users/ivanpadeliya/Applications/Sage Development.app`
  now embeds source `289b3b293fc7e9fbde05a4f775f8e43ca03157f08063c2b3262dad84d87e940a`.
  It matches the current source fingerprint, all six executable hashes, and
  passes deep/strict ad hoc signature verification. The build uses the local
  macOS 26.5 SDK and Swift's native build system.
- In that installed build, **Open Calculator** showed “Ready to open,” then
  finished as **Completed** without another approval. Computer Use's app
  inventory showed Calculator running. The same flow was run once before the
  final packaging and once from the installed package.
- The former Calculator failure had two contributing defects. A direct literal
  open was incorrectly sent through the model-proposed-action approval path;
  that exact compiled one-step request now carries its own single-use authority.
  The macOS executor also treated `NSRunningApplication.activate(from:)`'s
  request result as proof the foreground switch had failed. The executor now
  asks Launch Services to open the exact signed bundle with activation enabled,
  then verifies its signed process and foreground identity. Apple's API docs
  distinguish whether an activation request is allowed from a guarantee of
  activation, which Sage now checks independently. See [NSRunningApplication activation](https://developer.apple.com/documentation/appkit/nsrunningapplication/activate%28from%3Aoptions%3A%29)
  and [OpenConfiguration.activates](https://developer.apple.com/documentation/appkit/nsworkspace/openconfiguration/activates).
- The browser dialog **“Browser windows could not be inspected within the
  supported bound”** identifies the bounded macOS Accessibility read that can
  fail after dispatch. The intermediate implementation avoided this read and
  falsely marked a process-only dispatch as success. The current source removes
  that fallback: it requires tab-readiness before sending the URL, then verifies
  the new selected tab address. Companion page-read and page-control operations
  remain separately scoped and can still fail if inspection is unsupported or
  times out.
- An earlier installed build visibly opened Google results for `YouTube` from
  **Open Chrome and search YouTube**. This is a Google web search, not a search
  inside YouTube. The latest installed build was not sent to Chrome during this
  final check because Chrome was showing an active dictation session. The Sage
  companion remained loaded under ID `jgkkibfanakjakblialhcgficfekllbe`; its
  user-approved toolbar click on the YouTube test tab previously opened a
  native host connection to Sage. That pairing was not repeated after the
  final Core restart, and no page text was read during that test.
- After this lifecycle update, `cargo test --locked --offline --workspace`
  passed. Rust formatting, the repository guard, all 42 browser contracts,
  `git diff --check`, package provenance and deep/strict signature checks also
  passed; the packaging run compiled the installed Core and macOS UI.
- The follow-up `scripts/test-native-control.sh` run also passed its isolated
  Swift contracts for permission-request suppression, setup checks, ordered IPC
  writes, cancellation, native activation/text preparation, signed process
  identity, browser tab bounds, protected history, and runtime paths. It
  reported no dispatched UI effect. The runner emitted non-fatal warnings for
  `unsafeBitCast` downcasts in optional Accessibility dictation code and the
  macOS 27-deprecated local audio tap API; neither affected the macOS 26.5
  build or the tested non-voice flows.
- Core version mismatch root cause: Sage intentionally left `sage-core`
  running after the UI quit so active tasks could continue. The UI's
  authentication then required an exact build fingerprint, so an idle Core
  from the previous build caused the new UI to show an error and required a
  manual process stop. Sage now stops a Core process it owns only after it has
  received an unlocked task snapshot and confirms there are no active tasks,
  approvals, setup checks, or in-flight model/world/peer operations. If work is
  still active, Core is preserved. Live quit/reopen testing confirmed an idle
  Core exited and the same installed build launched a fresh matching Core.
- A final text-only request in installed Sage completed **What is the capital of
  France? → Paris**. `ollama ps` showed the selected `sage-small:latest` on GPU
  at 1.1 GB and a 6,144-token context; Ollama reported about one minute before
  idle unload. The 1.0 GB `sage-small` and 1.4 GB `sage-text-small` local tags
  are present; larger pre-existing model tags were left untouched. Real probes
  of the 1.7B planner showed echoed requests and invalid browser plans and used
  about 2.1 GB of RAM on this 8 GB laptop. Sage handles exact open/search
  wording with a deterministic compiler and no LLM fallback. General free-form
  planning remains a model-quality blocker, not an API-key or TTS/STT problem.
  No external speech service was added.
- No System Settings or permission state was changed. The direct Calculator
  path does not need Accessibility. Browser tab opening now requires it so Sage
  can verify the selected address; the app reports a pre-dispatch failure if
  readiness is absent. Other operations that inspect or control native UI also
  depend on macOS Accessibility. The ad hoc development signing identity cannot
  preserve a TCC grant across rebuilt binaries, and this Mac has no valid stable
  code-signing identity; stable signed distribution remains an open gate.
- `python3 scripts/check-v2-release.py --require-ready` still reports 22 open
  release gates: regression/authority and isolation evidence, native/browser
  live acceptance, local-model offline quality, handoff and recovery, memory
  and performance qualification, signing/update support, and supply-chain
  review. Passing the local tests and these two live flows does not close them.

## October 20 unverified-action answer guard

- A remaining completion gap was found after the installed verification: when
  the model returned a plain answer for an effectful imperative without
  proposing any actions, the exact-echo guard could leave the task pending, and
  a paraphrased claim such as “I searched YouTube” could reach finalization.
- Sage now closes those no-plan runs as **Failed** with a system-authored
  explanation that no operation was completed. It does not display the
  model's unsupported claim. Exact request echoes also settle as failures.
  Evidence-backed continuations remain allowed, and cognitive requests such as
  comparisons can still receive direct answers.
- The updated source fingerprint at that point was
  `9eaa8b81c9d9814ec412f4880ab2bd9a17bfc0d3e3ae82c6faea847882cfea42`. Core
  tests pass (526 passed, 10 ignored), the full offline workspace suite passes,
  and all 42 browser companion contracts pass. Formatting, repository
  architecture/credential checks, and `git diff --check` pass.
- The first candidate build used that intermediate fingerprint. It was later
  rebuilt with the browser verification correction described below. The latest
  `/Users/ivanpadeliya/Applications/Sage Development candidate.app` embeds
  source fingerprint
  `9119b6547d5d852f7b7b719086e0716b130e5a16369d8bdb4029cc56abe78493`, matches
  the current checkout and all six executable hashes, and passes deep/strict
  signature checks. The installed
  `/Users/ivanpadeliya/Applications/Sage Development.app` remains at fingerprint
  `289b3b293fc7e9fbde05a4f775f8e43ca03157f08063c2b3262dad84d87e940a`; the
  candidate is a separate app/profile and has not replaced it.
- The candidate was launched and its exact **Open Calculator** request completed
  without an approval prompt. The Calculator process was present afterward.
  Its isolated profile was configured to use the existing keyless local Ollama
  endpoint with `sage-small:latest`. A text-only capital-of-France request
  returned **Paris**. At the follow-up `ollama ps` check the model occupied
  1.1 GB of GPU memory with a 6,144-token context. Voice response was turned off
  in the candidate profile; no TTS/STT connection was configured or used.
- No System Settings or permission state was changed. The candidate's Settings
  panel says Accessibility is not granted for this separate app identity, yet
  the verified direct Calculator path worked without it. Features that inspect
  or control native UI still need Accessibility. The original app and Chrome
  page were left in place; the candidate's separate profile does not own the
  already-registered Chrome companion connection, so live companion re-pairing
  on this candidate remains untested.
- Release remains blocked by the same 22 open gates. In particular, the local
  `sage-small` model is suitable for a basic text answer but is not qualified
  for reliable free-form browser planning; deterministic commands cover the
  verified basic routes, while broader model planning still needs separate
  quality evidence.

## October 20 browser verification integrity follow-up

- A live request on the intermediate candidate for **Open Chrome and search
  YouTube** showed Sage prepared the correct public query URL,
  `https://www.google.com/search?q=YouTube`, and sent it to signed Chrome. Sage
  then reported that the tab URL was not inspectable, but still showed
  **Completed / 1 action verified**. That status was false: the native route
  uses `NSWorkspace` to dispatch the URL and confirm Chrome's process, but does
  not read the selected tab or establish that Google results appeared.
- The fixed intermediate source treated `BrowserUrlDispatched` as insufficient
  verification and left the task **Interrupted** with a clear instruction to
  check Chrome before retrying. The current source goes further and removes
  that execution route entirely. Unit and integration tests cover dispatch-only
  metadata, missing Accessibility/readiness, unavailable readback, wrong URL,
  stale binding, and successful tab verification.
- The 9119 candidate was rebuilt and launched. A fresh **Open Calculator**
  request completed without an approval prompt, and the Calculator UI was
  visibly open. A fresh text-only local-model request returned **The capital of
  France is Paris**; `ollama ps` showed `sage-small:latest` at 1.1 GB and 6,144
  context tokens. No TTS/STT service was configured or used.
- Chrome was not inspected or retested on the fixed candidate, so whether the
  selected Chrome tab displays the search results remains unknown. The
  candidate uses a separate profile without the existing companion pairing;
  the existing local companion had been loaded and registered to the original
  app profile, but it has not been publicly deployed through the Chrome Web
  Store. No System Settings or permission state was changed.
- `cargo fmt --all -- --check`, `sh scripts/check-repository.sh`, and
  `git diff --check` pass. Deep/strict code-signature verification and package
  provenance pass for the candidate. The release checker still reports 22 open
  gates, including `browser_live`, `local_model_offline`, `native_macos`, and
  `signed_distribution`; this candidate is a development build, not a release.

## October 20 strict no-fallback follow-up

- Core no longer writes `browser_tab_verification_mode=url_dispatch`; the
  bridge no longer requests a process-only observation, and the macOS adapter
  no longer has a dispatch-only branch. It now prepares a bounded Accessibility
  snapshot before opening Chrome, dispatches once, then requires fresh evidence
  for exactly one new selected tab at the requested address.
- Core checks both the native readiness contract and the live Accessibility
  result before advertising the browser-open tool. A direct browser request
  fails with **No URL was sent** when either is unavailable. If inspection
  fails after dispatch, Sage records an uncertain/interrupted result and never
  retries through another route. Legacy `BrowserUrlDispatched` records remain
  readable but cannot satisfy verification or be generated by current code.
- The full offline Rust workspace suite passes, as do all 42 browser companion
  contracts, `cargo fmt --all -- --check`, `sh scripts/check-repository.sh`,
  and `git diff --check`. The macOS Swift build and package completed; the
  native-control smoke suite also passes its permission suppression, IPC,
  browser bounds, and signed identity contracts without dispatching a UI effect
  or opening a macOS permission prompt. The package embeds current source ID
  `3e3f792a2ffa0cfdd7c1a2e929bce4d40255c62e29dbc147bc3d74aa3aa3c2b3`, matches
  the checkout and all six executable hashes, and passes deep/strict signature
  verification. A package-script bug that skipped creating a custom output
  directory before writing build provenance was also fixed and reproduced with
  a fresh output path.
- The fresh package is at `/tmp/Sage Reliability Candidate 20261020.app` and
  has not been launched because the Mac locked before UI testing. Chrome was
  not touched. `security find-identity -v -p codesigning` reports zero valid
  signing identities; packages therefore use ad-hoc signing, whose changed
  executable hash resets the macOS permission identity on each rebuild. No
  System Settings or permission state was changed.

## October 20 final browser-preview and package verification

- The streaming preview now checks the negotiated native browser-tab feature
  and live Accessibility readiness before it says the Chrome action is ready.
  Without both, it marks the action unavailable and says **No URL will be sent**;
  a readiness timeout remains preparing. A focused regression test exercises
  both denied and ready states, and the full offline workspace suite passes
  with that test included.
- The final development app is `/tmp/Sage Reliability Candidate 20261020 final.app`.
  Its provenance source ID is
  `0a806e12974bb84623e88816978f3acba6d4d1cac668f7408dc7f6bda9d72926`, which
  matches the current checkout and all six packaged executable hashes. Deep
  and strict signature verification passes. The first build attempt with the
  active Command Line Tools macOS 27.0 SDK failed because its SwiftUI macro
  plugin was missing; an explicit installed macOS 26.5 SDK built the package.
- The native-control smoke suite passes without dispatching a desktop effect
  or opening a permission prompt. The browser companion suite passes all 42
  tests. Formatting, `git diff --check`, and the repository architecture and
  credential guard pass. Production readiness still reports 22 open gates.
- A live Ollama request to `sage-small:latest` returned **4** for `2 + 2`.
  Ollama reported 1.2 GB of GPU memory in use on this 8 GB Mac, with 28% free
  system memory at the measurement. This is a direct local-model probe; the
  final Sage UI was not available to verify model routing. The small model
  still emits verbose reasoning despite a number-only instruction, and prior
  free-form browser-planning probes failed. It handles a basic text answer but
  is not qualified to plan browser work. No TTS/STT service was configured.
- Computer Use still reported the Mac locked after the user said it was
  unlocked. The final package therefore has not been launched. The previously
  verified 9119 candidate did open Calculator without a Sage approval prompt;
  this final candidate's live Calculator flow is unverified. Chrome was not
  opened or inspected, and the final candidate profile has no live companion
  pairing. The bundled companion is not publicly published in the Chrome Web
  Store. No permission settings were opened or changed.

## Earlier October 20 native-route live follow-up (superseded)

- The final candidate was launched at
  `/tmp/Sage Reliability Candidate 20261020 final.app`. Its embedded source ID
  `52a7dda9f10b9729ba90b68404f25d8e1400bc6151d260c99777638b7379f464` matches
  the current dirty checkout and all six packaged executable hashes. The app
  passed the existing deep/strict signature verification.
- A fresh **Open Calculator** request on this final package completed with no
  Sage approval prompt, and Calculator was running afterward. This verifies
  the direct application launch path; Calculator does not require Accessibility.
  The candidate profile also has the saved local Ollama connection (`sage-small:latest` at
  `http://127.0.0.1:11434/api/chat`, no API key); a Sage text-only arithmetic
  request returned **2 + 2 = 4**. Voice output and wake-word input remain off,
  and no TTS/STT service is configured.
- For **Open Chrome and search YouTube**, the latest live preview now shows
  the exact destination `https://www.google.com/search?q=YouTube`, marks the
  action unavailable, and states that no URL will be sent because this app
  identity lacks Accessibility/readiness for the native browser-tab verifier.
  Submitting the same request on this final package produced the matching alert:
  **Couldn't complete that action … No URL was sent.** No existing Chrome tab
  or page content was inspected, and no search result was opened.
- The bundled extension does not currently supply a fallback for this action:
  it only handles an explicitly paired active page, its manifest does not
  declare broad tab-read permissions, and its worker rejects `new_tab`; it has
  no operation to create and independently verify a new tab. This candidate's
  profile also has no registered extension ID/pairing. The extension remains
  a local unpacked companion and has not been published to the Chrome Web
  Store.
- The root distinction is confirmed live: opening an app such as Calculator is
  a direct launch and works without Accessibility or an approval prompt;
  inspecting the resulting browser tab is a separate capability that currently
  requires Accessibility plus the native readiness contract. The small local
  model answers basic text requests, while free-form browser planning remains
  unqualified; the requested fixed search command is compiled deterministically
  and does not need the LLM. The 22 release gates remain open.
