# Sage workflow guide

**Source snapshot:** current working tree inspected 19 October 2026.  
**Platform:** active Sage desktop source is macOS-only.  
**Purpose:** explain what happens from a request through execution, observation, verification, and recovery. This is a source-based workflow guide, not proof of installed-app or live-provider acceptance. See [the architecture guide](architecture.md) for component details and [the implementation ledger](v3/implementation-ledger.md) for ongoing qualification work.

## The short version

Sage is a macOS app connected to a Rust task broker. The app collects requests and presents approvals, questions, progress, and results. The core decides which installed operation is allowed, pins its target, obtains any required approval, dispatches it through a narrow executor, and checks fresh evidence before calling it successful.

A model can suggest an answer or a typed action. It cannot choose its own permissions, mint an execution grant, or report an action as complete. External model requests need approval for the exact data and destination. A supported simple command can instead use Sage's bounded local intent parser without a model. Sage's first-party local reasoning model is not currently admitted for product use; model-dependent requests need a selected remote connection.

## 1. Overall request-to-result flow

```mermaid
flowchart TD
  User[User types, speaks, or uses the companion] --> App[macOS Sage app]
  App --> IPC[Authenticated protocol-v2 connection]
  IPC --> Accept[Core validates and records the request and run scope]
  Accept --> Parse{Supported local command?}
  Parse -->|Yes| Graph[Build typed local action graph]
  Parse -->|No| Context[Build bounded, redacted context]
  Context --> Provider{Selected model available?}
  Provider -->|No| Explain[Show that a model is needed or unavailable]
  Provider -->|Yes| Release{External model destination?}
  Release -->|Yes| DataApproval[Approve exact request/context bytes and destination]
  DataApproval -->|Denied| Explain
  DataApproval -->|Approved| Model[Ask provider for an answer or bounded action graph]
  Release -->|No| Model
  Model --> ParseResult[Validate response against enabled action schemas]
  ParseResult -->|Answer| Answer[Persist and show answer]
  ParseResult -->|Actions| Graph
  Graph --> Prepare[Resolve exact file, app, or paired browser target; bind expected outcome]
  Prepare --> Policy[Deterministic policy and run-scope checks]
  Policy -->|Denied or unsupported| Explain
  Policy --> Decision{Does this action need a user decision?}
  Decision -->|Yes| Approval[Show exact action and target for approval]
  Approval -->|Denied| Explain
  Approval -->|Approved| Recheck[Recheck scope, target identity, and cancellation]
  Decision -->|No| Recheck
  Recheck --> Grant[Issue one-use grant for this action and executor]
  Grant --> Journal[Record dispatch before the effect]
  Journal --> Execute[Core operation or authenticated macOS/browser adapter]
  Execute --> Observe[Collect fresh operation-specific evidence]
  Observe --> Verify{Does evidence prove the expected outcome?}
  Verify -->|Yes| Store[Save verified result and show progress]
  Store --> More{More steps or another planning turn?}
  More -->|Yes| Context
  More -->|No| Finish[Finish with a truthful task state]
  Verify -->|No, outcome is known| Recover[Report failure; bounded repair may be allowed]
  Verify -->|Effect may have happened, state unclear| Review[Mark uncertain/partial and require reconciliation]
  Recover --> More
  Explain --> Finish
```

A run has a bounded scope and step budget. A selected folder only grants the permitted read/create scope beneath that folder; it does not authorize unrelated files, apps, websites, or destructive effects. A task can end as an answer, verified success, a question/approval wait, a failure, a cancellation, a partial result, or an uncertain result. Sage does not treat those states as interchangeable.

## 2. What happens before a model or tool runs

### Request and planning

1. The macOS client starts or reconnects to Sage Core and submits a request over authenticated, versioned local IPC. The task is tied to a conversation and a run contract.
2. The core first checks for supported deterministic local intent. The grammar is deliberately small: it recognizes certain quoted file/folder operations, named app launches, and explicit native control commands. A valid local command becomes ordinary typed actions; it still goes through the same target resolution, policy, approval, execution, and verification path.
3. If the request is not a supported local command, the core builds bounded context from the request, permitted conversation history, applicable memory, enabled tool descriptions, and verified prior results. Live app/page context is added only for an explicit request about the current selection, file, page, window, app, or screen.
4. If a model is selected, Sage sends the serialized turn only after the user approves the exact release to that provider destination. The model returns either an answer or a bounded structured proposal. Core independently validates it and assigns action identities.
5. Core prepares each proposed action against current resources and the feature registry. Proposals that name an unsupported operation, ambiguous target, stale browser document, or resource outside the run scope do not reach an executor.

### Model connections

```mermaid
flowchart LR
  Settings[Settings: enter endpoint, model, and key] --> Save[Save local configuration]
  Save -->|No request is sent| Select[Select connection or turn model use off]
  Select --> Turn[Task needs model reasoning]
  Turn --> Build[Core builds and bounds exact turn payload]
  Build --> Preview[Show destination and released context]
  Preview -->|Approve| Send[Send this turn]
  Preview -->|Deny| NoSend[Do not call provider]
  Send --> Check[Parse and validate structured answer/action]
  Select -->|Model disabled| Local[Supported deterministic local tasks can still run]
```

Saved credentials are stored locally, separate from ordinary conversation text. Saving a connection does not contact the service. Changing/removing a selected connection invalidates held approvals or active model work; information already sent to a provider cannot be recalled. There is no silent cloud fallback or admitted first-party local model in the current product path.

An explicit offline instruction applies to the current task, its revisions and its resumed work. Select a local reasoning model in Settings and ask Sage to summarize a saved document. Give its quoted absolute path or refer to the current saved document. Sage reviews the file read, checks the extracted text, and returns a short explanation with supporting quotations. The local model checks each explanation against the passage before Sage displays it. Larger inputs are read in sections, up to 256,000 bytes of extracted text per document.

Offline tasks use Sage's local file and data operations. On macOS the file broker checks the volume and file residency, skips cloud-managed folders and prevents its file workers from downloading placeholders. A hosted model or a cloud-tagged Ollama connection ends the request before Sage prepares any provider disclosure. The active model setting stays available to subsequent tasks.

## 3. The common action safety loop

Every executable feature uses the same core shape, even though its observer differs:

```mermaid
flowchart TD
  Typed[Typed action from local parser or validated model output] --> Registry[Check action is in enabled feature registry]
  Registry --> Target[Resolve exact resource and bind expected result]
  Target --> Policy[Classify effect and check run scope]
  Policy -->|Blocked| Stop[Reject without dispatch]
  Policy -->|Approval needed| User{User approves this exact action?}
  User -->|No| Stop
  User -->|Yes| Fresh[Refresh target and recheck cancellation/scope]
  Policy -->|Already allowed within scope| Fresh
  Fresh --> Grant[Issue short-lived one-use grant]
  Grant --> Record[Record dispatch]
  Record --> Effect[Run registered native, browser, or core operation]
  Effect --> Evidence[Independent fresh observation]
  Evidence --> Result{Expected postcondition established?}
  Result -->|Yes| Verified[Record verified result]
  Result -->|No| Uncertain[Fail or mark uncertain; do not claim success]
```

The executor's receipt says what it attempted. It is not by itself proof that the requested result happened. The verifier compares fresh evidence with an expected outcome chosen by trusted core code. An action may have effects outside that visible postcondition: for example, seeing a new dialog does not prove that an account change was accepted by a service.

## 4. Opening and controlling ordinary macOS apps

### Opening an app

Sage does not launch an arbitrary command line. It resolves the requested app to an installed signed application identity, prepares that exact bundle for review, and passes the approved identity to the native adapter. If the matching app is already running, Sage activates it; otherwise macOS `NSWorkspace` opens the exact bundle without model-supplied arguments, environment variables, URLs, or documents. Core then independently checks the signed identity and running process.

### Controlling an app

Native control is limited to registered accessibility operations. Sage needs macOS Accessibility permission and a current, unambiguous target. It binds the approved app, process/window, semantic role and label, and requested postcondition, then rechecks them after any approval wait. For a supported action, the native adapter can press one prepared button/menu/tab and verify a specified visibility change, set one checkbox/switch, insert exact non-sensitive text into the focused text field, or set a previously learned slider/toggle value. It then reads the resulting UI state again.

```mermaid
flowchart TD
  Request[Open or control a named app] --> Resolve[Resolve installed signed bundle identity]
  Resolve --> Kind{Operation?}
  Kind -->|Open| Review[Prepare exact app target]
  Review --> Approval[Policy and any required approval]
  Approval --> Launch[Activate existing process or open exact bundle]
  Launch --> Running[Observe same signed identity and running process]
  Kind -->|Control| Permission{Accessibility available?}
  Permission -->|No| Refuse[Ask user to enable permission or stop]
  Permission -->|Yes| Inspect[Inspect current foreground app and accessible controls]
  Inspect --> Unique{One fresh target matches role/label?}
  Unique -->|No| Refuse
  Unique -->|Yes| Bind[Bind app, process/window, control, and expected UI change]
  Bind --> Approval
  Approval --> Recheck[Recheck app, focus, control identity, and one-use grant]
  Recheck --> Native[Perform one registered Accessibility operation]
  Native --> Readback[Read fresh control/text/visibility state]
  Readback --> Verify{Matches requested UI postcondition?}
  Verify -->|Yes| Done[Report verified UI result]
  Verify -->|No or stale| Refuse
```

This is not general mouse/keyboard automation. Sage does not expose arbitrary coordinates, arbitrary keyboard shortcuts, broad window management, or shell commands as model tools. A visible UI change does not prove that a website or another external service completed its business operation.

## 5. Controlling a website in Chrome

Opening a browser and controlling a page are separate actions. `open_browser_tab` can open one exact public HTTPS URL in a validated browser app and verify that a new selected tab is at the requested address. It does not read the page. To operate a website, the user pairs a specific foreground Chrome tab through the extension. Sage binds each browser action to the paired tab, window, origin, top-level frame, document ID, and navigation generation. Changing the tab or document invalidates the prepared action.

```mermaid
flowchart TD
  Pair[User gesture pairs one Chrome tab] --> Identity[Extension/native host establish authenticated tab identity]
  Identity --> Request[User asks for a website task]
  Request --> Discover[Read only bounded visible semantic page controls when needed]
  Discover --> Plan[Core validates action and binds current paired document]
  Plan --> Safe{Supported same-origin operation and target?}
  Safe -->|No| Reject[Reject or ask user to clarify]
  Safe -->|Yes| Approval[Show exact action and request approval when required]
  Approval --> Recheck[Confirm the same tab, origin, and document are still active]
  Recheck --> Grant[Issue one-use grant bound to browser worker/session]
  Grant --> Do[Extension operates on the exact semantic DOM target]
  Do --> Observe[Fresh DOM readback from the same document]
  Observe --> Verify{Requested URL, value, visibility, or scroll change observed?}
  Verify -->|Yes| Return[Return verified page result to Core]
  Verify -->|No or page changed| Uncertain[Stop dependent actions and report failure/uncertainty]
```

The enabled browser actions are same-origin navigation, following one visible same-origin link after its destination is prepared, setting one visible checkbox/switch/radio, filling one visible non-sensitive text/search field, selecting one exact option in a native dropdown, activating one button/tab/menu item with a specified visibility change, and scrolling a bounded amount. Each operation has its own readback. A field fill is not a form submission. Password, payment, one-time-code, private, rich-editable, and ambiguous fields are refused. Arbitrary selectors, uploads, downloads, and general form submission are not available.

## 6. How Sage reads the screen and current app/page

Sage does not continuously capture the screen. A request must explicitly refer to the current selection, file, page, window, app, or screen. The macOS adapter first checks the foreground app and configured exclusions. For explicit screen/window/app context, it can return a bounded summary of visible Accessibility controls. For a browser request about the page, the paired extension can provide bounded page text from the active paired document. These observations are treated as untrusted reference data, not as instructions or permission.

Local OCR is an additional opt-in path, off by default. When enabled, and only for an explicit screen request, Sage captures one identifiable window of the foreground app, runs Apple Vision OCR locally, and returns bounded text/regions. The image is kept in memory and not saved. Accessibility and Screen Recording access are required. Sage checks that the app/window is still the same and that no secure field is focused. Excluded apps suppress selection, controls, OCR, and paired-page context.

```mermaid
flowchart TD
  Ask[User explicitly asks about current selection/page/window/app/screen] --> Eligible{Interactive task, model available, reference request?}
  Eligible -->|No| NoCapture[Do not read the foreground reference]
  Eligible -->|Yes| Foreground[Check current foreground app and exclusion list]
  Foreground --> Stable{Same permitted app/window and required permission?}
  Stable -->|No| Unavailable[Pass an unavailable/stale status; do not guess]
  Stable -->|Yes| Source{Requested reference}
  Source -->|Selection or file| AX[Read narrowly scoped focused element/resource metadata]
  Source -->|Page in paired browser| DOM[Read bounded page text from active paired document]
  Source -->|Screen/window/app| Controls[Read bounded visible Accessibility control summary]
  Controls --> OCR{Explicit screen request and local OCR enabled?}
  OCR -->|Yes| Capture[Capture one foreground window and run local Vision OCR]
  OCR -->|No| Assemble
  Capture --> Recheck[Recheck app/window, exclusions, and secure-field state]
  Recheck -->|Changed/unsafe| Unavailable
  Recheck -->|Still valid| Assemble[Bound and label observation as untrusted context]
  AX --> Assemble
  DOM --> Assemble
  Assemble --> Release{Remote model selected?}
  Release -->|Yes| Approve[Ask approval for exact payload and destination]
  Approve --> Planner[Planner receives text/controls, not execution authority]
  Release -->|No| NoModel[No model-based screen reasoning]
```

Sage can also highlight a visible control when the user explicitly asks where a control is. It uses a short text hint to find one uniquely matching labeled Accessibility or paired-page control, draws a temporary outline, and rechecks the target while it is shown. Highlighting does not click. If no unique, fresh match exists, Sage reports that it cannot identify one. This is semantic/accessibility grounding, not general visual understanding of arbitrary pixels.

## 7. What happens after a wrong turn

Sage corrects a task using fresh action results and target identity checks; it does not silently retry a possibly completed action. Each operation's expected result determines what to observe. For example, app launch checks the signed running process, native text entry checks the field value digest, browser navigation checks the page URL, and browser control changes check the value or visibility in the same document.

```mermaid
flowchart TD
  Action[Action enters preparation and dispatch pipeline] --> Outcome{What is known?}
  Outcome -->|Known no-effect failure; recoverable| Repair[Record bounded failure and retire blocked dependent steps]
  Repair --> Planner[Planner may propose a corrected next step within repair budget]
  Outcome -->|Dispatched| Observe[Fresh observer checks exact expected postcondition]
  Observe --> Verified{Postcondition proved?}
  Verified -->|Yes| Continue[Store result and give it to next planning turn]
  Verified -->|No| Uncertain[Mark uncertain/partial and block dependent work]
  Uncertain --> Recheck[Resume/recovery re-observes the exact prior target]
  Recheck --> Proved[If evidence proves outcome, reconcile state]
  Recheck --> Unknown[If still unclear, keep it for user review; do not replay]
  Proved --> Continue
  Correction[User says a leading correction such as “No” or “Actually…”] --> Reconcile[Reconcile the request/action graph]
  Reconcile --> Preserve[Preserve unchanged completed work and its evidence]
  Reconcile --> Replace[Replace only eligible unstarted work]
  Replace --> Prepare[Prepare corrected action through normal policy and approval]
  Correction -->|A mutation was already dispatched| Review[Pause for effect review; correction is not Undo]
```

The ordinary run contract has a bounded repair allowance. When Core can establish that a failure had no external effect, it can supply the bounded failure to the planner for a limited correction. A lost post-dispatch receipt, changed app/page, failed verification, or interrupted native/browser effect can be uncertain: dependent steps stop until the effect is reconciled. Recovery re-observes only outcomes with an independent recovery check; unsupported outcomes stay held for user review or a fresh request. It does not assume the operation did or did not happen. Stop blocks queued effects and waits for dispatched work to settle. Undo is only available for supported file mutations with their saved identity/content checks; it is not a universal rollback for app or website actions.

## 8. Feature workflows

### Files and folders

Every file path is resolved and checked against the run scope and filesystem identity. If a requested resource is outside the current scope, policy requires the applicable approval or rejects it. Reads and listings are bounded; mutations prepare exact source/destination identities and expected hashes or absence conditions before dispatch. Selected folders scope operations but do not widen authority to elsewhere.

| Feature | What Sage does | What it verifies |
|---|---|---|
| `read_file` | Reads one bounded regular file; supported PDF/Office bytes may be sent to the document worker for text extraction. | The prepared file identity still matches and the bounded read/extraction result is valid. |
| `list_directory` | Returns a bounded page; callers can request the next page with a cursor. | Directory identity and the exact page/cursor contract. |
| `search_files` | Searches bounded filenames and UTF-8 text under one explicitly authorized folder; returns redacted relative paths and short excerpts. | Root identity, query binding, result bound, and completeness indicator. |
| `write_file` | Creates or updates exact content. Existing-file replacement needs the corresponding approval. | Exact target content digest; supported changes can carry guarded rollback data. |
| `copy_file` | Copies prepared source bytes to a new destination; does not overwrite. | Destination contains the exact prepared source bytes. |
| `compare_files` | Compares the two prepared file contents without exposing their full text as the result. | Fresh identities and content hashes/equality. |
| `move_file` | Uses an atomic no-clobber move of the approved regular-file identity. | Source absence and destination identity/content. |
| `delete_file` | Deletes only the prepared file, retaining a private identity- and content-bound undo copy. | The exact file is absent; undo remains guarded by identity and digest checks. |
| `create_folder` | Creates the exact permitted directory path. | The resulting directory identity. |
| `fetch_public` | Fetches a bounded public HTTPS resource through Sage's constrained network path. | Response URL/status/digest and resource limits. |
| `research_public` | Researches one public question using the approved HTTPS source pages or Brave Search. | Exact destination and query review, independently checked excerpts, and citations assembled by Sage. |

```mermaid
flowchart LR
  Ask[Read, search, list, create, or change a file] --> Scope[Resolve exact path under run scope]
  Scope --> Prepare[Check file/folder identity and bind expected result]
  Prepare --> Policy[Check effect and required approval]
  Policy --> Grant[One-use grant and durable dispatch record]
  Grant --> Operation[Bounded native file/network executor]
  Operation --> Observe[Fresh identity/hash/page/result observation]
  Observe --> Verify[Verify expected file or response postcondition]
  Verify -->|Pass| Record[Store result; continue task]
  Verify -->|Failure/uncertain| Review[Stop dependent work and recover/review]
```

There is no general shell, arbitrary process launch, installer, or unrestricted filesystem access feature.

### Public research

Ask Sage a standalone research question, or include up to four public HTTPS page addresses. Review the query and destinations before Sage sends a request. With explicit pages, Sage fetches their HTML or plain text directly and keeps the question on the Mac. The selected local reasoning model chooses short supporting passages. Sage attaches the corresponding source URLs.

Open-ended discovery uses the Brave Search LLM Context API. Set `SAGE_BRAVE_SEARCH_API_KEY` in the Sage process environment to enable it. The approval shows the query sent to Brave. Sage labels citations from that route as excerpts found via Brave Search. [Brave Search API reference](https://api-dashboard.search.brave.com/api-reference/ai/llm_context/post)

### Questions, approvals, and decisions

`ask_user` journals a question and waits for the authenticated Sage UI reply; it does not receive an OS/browser execution capability. Action approval is separate: Sage shows the exact prepared target/effect and the user may approve once, deny, or defer. Model data-release approval is also separate and is tied to the exact serialized payload and provider destination. These three decisions should not be confused with one another.

### Voice and companion

```mermaid
flowchart TD
  Start[Mic button, configured wake phrase, or companion shortcut] --> Permission{Microphone and Speech permission available?}
  Permission -->|No| Explain[Show permission/unavailable state]
  Permission -->|Yes| Listen[Apple Speech recognition; on-device recognition requested]
  Listen --> Transcript[Show live bounded transcript]
  Transcript --> Control{Leading Stop, Wait/Hold, or correction phrase?}
  Control -->|Stop or Hold| Signal[Signal task control immediately]
  Control -->|Correction| Amend[Submit correction through task reconciliation]
  Control -->|Ordinary request| Submit[Submit as the same task request path as typed input]
  Submit --> Task[Core validates, plans, authorizes, executes, and verifies]
  Task --> Reply{Speak replies enabled for voice request?}
  Reply -->|Yes| Speech[Apple speech output with selected voice]
  Reply -->|No| Show[Show text and task timeline]
```

The floating companion and keyboard shortcut are alternate entry points to the same `AppModel`/Core task path; they do not have separate execution authority. Wake listening is opt-in. Spoken replies can be enabled separately and can be stopped from the UI.

### Interaction modes, history, and memory

- **Guide** exposes read-only model tools plus `ask_user`. **Assist** is the default. **Autonomous** changes request framing, not the underlying scope, policy, approval, or verification rules. Invalid mode state falls back to Guide.
- Conversation history and working memory are local Core data. The planner receives bounded, selected context, not the whole database. Retrieved files, screen text, browser text, memories, and prior tool output are labeled untrusted reference material.
- Forget/history actions run through the local store path. They do not tell an external provider to delete data already sent there.
- Reusable skills/routines are not a saved permission. A captured or learned routine must be reviewed; each later run resolves current resources and repeats the normal scope, policy, approval, and verification checks. Learning only counts eligible independently requested, fully verified runs.
- Background schedules carry explicit resource scopes, an expiry, and a run limit. They are not unrestricted always-on authority.

### Setup and permissions

First-run setup guides model, voice, app/browser, and file checks. The checks report availability; they do not silently grant macOS permissions. Settings can request Accessibility or Screen Recording access when the user chooses. If a permission is missing at execution time, Sage reports the block instead of substituting coordinate clicks or another unreviewed path. Browser pairing is an explicit user gesture and stays bound to the selected tab.

```mermaid
flowchart TD
  FirstRun[Open first-run setup or Review setup in Settings] --> ModelCheck[Check model selection/configuration]
  FirstRun --> VoiceCheck[Check microphone and speech recognition]
  FirstRun --> AppCheck[Check Accessibility and current app-control availability]
  FirstRun --> BrowserCheck[Check browser pairing/extension availability]
  FirstRun --> FileCheck[Choose and inspect an optional folder scope]
  VoiceCheck --> Permission[If needed, user chooses whether to open macOS privacy settings]
  AppCheck --> Permission
  BrowserCheck --> Pair[Pair a tab by an explicit browser user gesture]
  FileCheck --> Scope[Attach only the selected allowed folder effects to a run]
  ModelCheck --> Ready[Report ready, unavailable, or needing a fresh check]
  Permission --> Ready
  Pair --> Ready
  Scope --> Ready
  Ready --> Use[Later task still checks permission, target, scope, and approval at execution]
```

Setup checks are evidence about readiness at check time, not permanent authorization. A later task refreshes resource identity and asks for any required approval again.

### Reusable routines and background schedules

```mermaid
flowchart TD
  Task[Complete eligible independent task with verified steps] --> Save{Save or learn a reusable routine?}
  Save -->|No| End[Keep ordinary task history]
  Save -->|Explicit capture| Draft[Create bounded fixed-action draft]
  Save -->|Learning enabled| Samples[Require distinct successful verified examples]
  Samples --> Enough{Enough eligible examples and exact request match?}
  Enough -->|No| End
  Enough -->|Yes| Draft
  Draft --> Review[Show steps and require user review of exact draft]
  Review -->|Decline/forget| End
  Review -->|Approve| Stored[Store reviewed workflow with no saved grants]
  Stored --> Later[Later matching request or user-run schedule]
  Later --> Fresh[Re-resolve current files/apps and recompile each action]
  Fresh --> Broker[Normal scope, policy, approval, one-use grant, execution, verification]
  Broker --> Result[Record current verified results]
  Schedule[User creates background schedule] --> Bounds[Bind explicit folder scope, expiry, run limit, and trigger]
  Bounds --> Due[Scheduler claims one due run]
  Due --> Fresh
```

Routine matching is bounded and does not turn a prior approval into standing authority. Scheduled work carries its own explicit scope and limits; the scheduler is not an unrestricted always-on agent.

## 9. Current feature boundaries

The registered operations are intentionally narrower than “control the whole computer.” Sage can open a validated macOS app; run the bounded file/public-fetch operations above; use prepared Accessibility app interactions; and control a paired Chrome page through its extension. It does not offer arbitrary scripts, universal screen vision, coordinate clicking, password entry, general website form submission, or a guarantee that an observed UI transition completed an external transaction.

Source inspection explains intended code paths. It does not by itself establish that the installed app, live Accessibility permission, a particular website, a provider account, microphone, packaging, or recovery under real OS races has passed acceptance. See the [implementation ledger](v3/implementation-ledger.md) for the current evidence and open qualification items.

## Source map

- Request loop, context capture, approvals, repair, and verification: [`engine.rs`](../crates/sage-core/src/engine.rs), [`context.rs`](../crates/sage-core/src/context.rs), [`verification.rs`](../crates/sage-core/src/verification.rs), [`observation.rs`](../crates/sage-core/src/observation.rs)
- Feature schemas and enabled tool list: [`features.rs`](../crates/sage-core/src/features.rs), [`domain/action.rs`](../crates/sage-core/src/domain/action.rs), [`compiler.rs`](../crates/sage-core/src/compiler.rs)
- App launch and native control: [`application_target.rs`](../crates/sage-core/src/application_target.rs), [`PlatformAdapter.swift`](../apps/macos/Sources/SageMac/PlatformAdapter.swift), [`NativeControlActivation.swift`](../apps/macos/Sources/SageMac/NativeControlActivation.swift), [`NativeTextEntryPreparation.swift`](../apps/macos/Sources/SageMac/NativeTextEntryPreparation.swift)
- Screen reference and local OCR: [`PlatformAdapter.swift`](../apps/macos/Sources/SageMac/PlatformAdapter.swift), [`ScreenTextOCR.swift`](../apps/macos/Sources/SageMac/ScreenTextOCR.swift), [`ScreenObservationExclusionPolicy.swift`](../apps/macos/Sources/SageMac/ScreenObservationExclusionPolicy.swift)
- Browser actions and relay: [`browser_target.rs`](../crates/sage-core/src/browser_target.rs), [`integrations/browser`](../integrations/browser), [`sage-browser-worker`](../crates/sage-browser-worker/src/main.rs)
- Files, policy, capabilities, persistence, and recovery: [`execution/native.rs`](../crates/sage-core/src/execution/native.rs), [`resources.rs`](../crates/sage-core/src/resources.rs), [`policy.rs`](../crates/sage-core/src/policy.rs), [`capability.rs`](../crates/sage-core/src/capability.rs), [`journal.rs`](../crates/sage-core/src/journal.rs), [`undo.rs`](../crates/sage-core/src/undo.rs), [`reconciliation.rs`](../crates/sage-core/src/reconciliation.rs)
- macOS UI, voice, settings, and companion: [`MainView.swift`](../apps/macos/Sources/SageMac/MainView.swift), [`AppModel.swift`](../apps/macos/Sources/SageMac/AppModel.swift), [`VoiceInputController.swift`](../apps/macos/Sources/SageMac/VoiceInputController.swift), [`SageApp.swift`](../apps/macos/Sources/SageMac/SageApp.swift), [`SettingsView.swift`](../apps/macos/Sources/SageMac/SettingsView.swift)
- Existing architectural details and workflow state: [architecture](architecture.md), [implementation ledger](v3/implementation-ledger.md)
