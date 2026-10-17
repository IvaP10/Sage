# Sage codebase functionality and file audit

**Audit date:** 2026-10-11

**Historical scope note (17 October 2026):** this report describes the earlier cross-platform source snapshot named below. The product is now macOS only; Windows client code, target-specific runtime branches, CI and packaging have been removed. Use [the current architecture guide](architecture.md) for the live source map.

**Audited checkout:** branch main at commit ee36a78f2b26ec371f6d4e9dcb9335106130e995
**Scope:** all 136 paths tracked by Git in this checkout. `origin/main` is two commits ahead and those commits change hundreds of paths; this report describes the checked-out source at the SHA above only. It is a source/configuration review, not a build, test, live-provider, native-device, or release acceptance report.

## Follow-up documentation consolidation

After the audited SHA, the duplicate `docs/current-architecture.md` source map was removed and the detailed design from `docs/v2/architecture.md` was consolidated into the single canonical `docs/architecture.md`. Links in the README, security overview, and migration/evaluation guide now point to the surviving guides. The README's protocol, action-loop, and storage descriptions were corrected. No runtime source changed in this documentation cleanup. Section 8 remains a historical inventory of the audited SHA, so it records the Markdown files that existed at that commit.

After that consolidation, `product.toml` was removed after a repository-wide reference check found no runtime or packaging consumer. The repository and release-evidence checks no longer require it. This report remains a source snapshot of the audited commit above, not an inventory of the later runtime rebuild.

## 1. What Sage is in this checkout

Sage is a native desktop agent shell and execution broker. It is not a single Sage-trained neural network and it does not contain a bundled general-purpose reasoning model. The model is a replaceable provider behind a Rust trait. In ordinary configuration the provider is an OpenAI Chat Completions-compatible endpoint; a separate, opt-in local inference prototype can launch a user-supplied runtime and model after signature and asset checks.

The model is deliberately only a planner. It receives the user's request, selected conversation context, allowed tool descriptions, and verified results from earlier steps. It can return a text answer or propose a typed action. It does not mint identities, choose capabilities, approve its own actions, or directly call the operating system. Sage's Rust core validates the proposal, resolves its target, computes policy, obtains any required user approval, issues a short-lived capability, dispatches through a registered executor, obtains a new observation, and independently verifies the expected outcome.

In one sentence, the workflow is:

1. The user gives Sage a request and optional read-folder scope.
2. The provider reasons over bounded context and proposes one supported action or a final answer.
3. The core validates the typed proposal and binds it to a concrete resource and expected result.
4. Policy determines whether the action is denied, covered by the run's narrow scope, or needs one-time approval.
5. The broker issues an expiring one-use grant only after those checks.
6. A native file/network executor, a native OS adapter, a paired browser adapter, or the question UI performs the operation.
7. A fresh observer and verifier determine whether the result actually happened.
8. The result is labeled and stored, then supplied to the next model turn.

That design is substantially implemented in the working tree, but it is not the full target production architecture. The broker, provider/network client, retrieval, scheduler, and native IPC authority still share the sage-core process. The local reasoning-model route has no admitted runtime or model in the repository. The sandbox and privileged helpers are fail-closed stubs. The browser integration supports same-origin navigation and a narrowly scoped, verified checkbox/switch/radio state setter, not general browser automation.

## 2. What “the model” means here

### 2.1 Provider choices

The entry point is crates/sage-core/src/main.rs. With no model-profile command-line options it constructs OpenAICompatibleProvider with no settings yet. Provider settings are loaded from protected storage and supplied to the provider when storage is unlocked. Until a reasoning provider has been configured, model turns fail with an explicit configuration error.

| Route | Selection | Source behavior | Qualification boundary |
|---|---|---|---|
| OpenAI or OpenAI-compatible endpoint | Choose provider in Settings and save endpoint/model/credential | Sends bounded JSON-schema requests to a Chat Completions-compatible endpoint. OpenAI needs a credential; a compatible service may use no key, but is still treated as an external destination. | Provider and connection-test paths exist. This audit made no network request and validated no account/model. |
| Supervised local CPU prototype | Start core with both --model-profile and --model-trust-key | Verifies an Ed25519-signed profile, digests runtime/model/dependencies, reserves memory, and runs a model process under a macOS sandbox-exec profile. | No signed profile, runtime, or reasoning weights are bundled or admitted. Candidate metadata is explicitly not admitted. No real local inference run is evidenced here. |

Only one route can be selected when the core process starts. Supplying only one local-profile argument is rejected. The local route is currently macOS CPU only. There is no automatic switch from local inference to cloud inference when memory is low or local execution fails.

The files in assets/wake are not the reasoning model. Their encoder, decoder, joiner, token, and BPE assets are also not loaded by any tracked runtime source. The current Mac voice implementation uses Apple Speech with on-device recognition requested; it does not use those ONNX files.

### 2.2 Remote model request and response

The normal provider implementation lives in crates/sage-core/src/model.rs, with endpoint enforcement in network.rs and streaming parsing in streaming.rs.

For each ordinary turn:

1. Core asks the provider for its exact destination, including normalized endpoint and model identity.
2. Core serializes the complete turn context and shows approval for the exact serialized bytes and destination. This approval is required on every externally managed inference call. A configured URL, saved key, and loopback HTTP endpoint do not count as local processing or consent to release conversation data.
3. The provider checks that the destination still matches the route approved for this turn. A changed route is rejected.
4. The request contains task/context JSON, a system instruction that labels the model untrusted, temperature 0, a maximum output token setting, and a strict JSON-schema response contract. The prompt says the model may answer or propose one next action; it must not claim permissions, invent observations, or treat retrieved material as instructions.
5. Responses are size-bounded. A successful response must parse as the Sage structured draft. Ordinary incremental turns reject an answer combined with actions, an empty answer, or more than one action.
6. Sage assigns action UUIDs and model provenance locally. A provider cannot select action identity or issue permission.

Streaming sends cumulative answer prefixes to the UI. The parser accepts only the expected completion stream and rejects malformed or incomplete protocol endings. Prefixes are presentation only: a partial action is never dispatched. The complete response must pass parsing and feature validation before an action enters the task.

The provider also retains create_plan and replan trait methods. Those methods and the older graph parser can represent larger plans, but the active task loop calls next_turn_stream; its schema sets actions.maxItems to one. The core advances by asking again after each verified tool result. A Rust CoreConfig.maximum_replans field is initialized but has no reader, and no active call to ModelProvider::replan was found. These are legacy/interface remnants, not a configured retry policy.

The provider connection test is separate from task inference. It sends a synthetic minimal structured-output request and does not serialize conversation history. A successful connection test therefore proves only that the configured endpoint responded to that synthetic request; it does not demonstrate task quality, privacy, or correct execution.

### 2.3 Local model admission and execution

inference.rs defines:

- A signed profile with model/runtime paths, SHA-256 digests, quantization, context/output limits, memory envelope, license, evaluation digest, expiration, and platform identifier.
- Strict profile validation, an Ed25519 public-key check, and verification of installed file bytes.
- A shared reservation object that limits one heavy generation at a time and rejects insufficient available memory while preserving system headroom.
- A process launcher restricted to macOS CPU through /usr/bin/sandbox-exec. It clears the environment, limits readable files, denies general network/process creation, bounds prompt/output size and generation duration, and kills the child on timeout/cancellation.
- Parsing the resulting output through the same structured turn parser used by the remote provider.

Important limitations are visible in the code and status documents: no tokenizer-specific accounting, warm resident worker, platform-enforced RSS limit, admitted trust root/catalog, bundled runtime, bundled reasoning weights, or demonstrated model-quality evaluation. The resource-governor comment refers to model and VM sharing, but no VM reservation caller was found. The prototype is an optional development path, not evidence that Sage is offline-ready.

### 2.4 Model interfaces that do not imply features

model.rs declares role names and provider traits for reasoning, vision, speech recognition, speech synthesis, and embeddings. In this checkout, concrete remote and local providers implement reasoning only. The Mac app has its own Apple Speech input implementation, but there is no model speech-synthesis service, general vision provider, or embedding/vector retrieval implementation. The role enums and traits are extension points, not active user-facing model features.

## 3. The task pipeline in detail

### End-to-end stages and owners

| Stage | What happens | Main source owners | Result / next stage |
|---|---|---|---|
| 1. Start and transport | The native app starts or reconnects to `sage-core`; the client authenticates on the versioned local channel. Typed and Mac voice requests enter as user requests. | macOS/Windows `CoreSupervisor`, `SageCoreClient`, `proto/sage/ipc/v2/sage.proto`, `crates/sage-core/src/ipc/{auth,codec,server}.rs` | Authenticated command reaches core. |
| 2. Accept and scope | Core unlocks protected storage when required, validates the request and selected roots, creates task/conversation identities, and persists an expiring run contract. Scheduled runs enter through the durable scheduler with schedule-bound resources. | `engine.rs`, `contracts.rs`, `domain/task.rs`, `storage.rs`, `vault.rs`, `secrets.rs`, `workflows.rs` | Bounded task state with explicit scope and budgets. |
| 3. Build context | Core selects same-conversation history, bounded summary/working memory, permitted memories/preferences, tool descriptors, and verified prior results. It sanitizes and bounds the serialized context. | `context.rs`, `knowledge.rs`, `redaction.rs`, `engine.rs` | Untrusted, size-bounded planning input. Foreground app/browser state is not implicitly collected. |
| 4. Choose and call provider | Core obtains the configured provider destination. External destinations require approval tied to the exact serialized turn context and destination; the managed-local prototype goes through signed-profile admission and its restricted process route. | `engine.rs`, `model.rs`, `network.rs`, `streaming.rs`, `inference.rs` | One complete, parsed model turn; an incomplete stream is never executable. |
| 5. Finish or prepare action | A final answer is redacted, persisted, and published. An action is independently checked against the closed registry, resolved to a concrete target, bound to a verifiable outcome, and journaled as prepared. | `features.rs`, `domain/action.rs`, `resources.rs`, `verification.rs`, `compiler.rs`, `journal.rs`, `engine.rs` | Either a terminal answer or a prepared typed action. |
| 6. Decide authority | Policy classifies the effect using core-computed facts. A covered low-risk action can continue; an exact approval or native authentication is requested where required; prohibited actions stop. Core rechecks scope and identity after waiting. | `policy.rs`, `authorization.rs`, `policies/dispatch.cedar`, `engine.rs`, native approval UI | Allow, deny, or a fresh user decision for the exact action. |
| 7. Dispatch | For machine operations, the compiler resolves an implementation and the broker requires a registered executor. Core then issues a grant bound to that executor, binds a connected worker session when applicable, journals dispatch, and calls the executor. `ask_user` instead journals and waits for the native question UI without an OS/browser grant. | `capability.rs`, `journal.rs`, `execution/mod.rs`, `execution/native.rs`, `execution/bridge.rs`, browser worker and extension, `engine.rs` | One scoped operation or a pending user reply. |
| 8. Observe and verify | The receipt is treated as a claim. A fresh observer obtains operation-specific evidence; deterministic verification decides whether the required outcome is established. | `observation.rs`, `verification.rs`, `execution/files.rs`, native adapters, browser extension, `engine.rs` | Verified result, or an uncertain dispatched effect that interrupts the run. Pre-dispatch failures are handled before this stage. |
| 9. Loop or finalize | Verified results and private artifacts are stored with labels and bounded output. The core starts another model turn or records/publishes the final answer. | `storage.rs`, `journal.rs`, `knowledge.rs`, `events.rs`, `engine.rs` | Another bounded planning turn or completed task. |
| 10. Recover or control | Stop revokes task grants and clears waits; restart marks unfinished work interrupted; resume re-observes prior effects; step-budget continuation creates a fresh run; Undo consumes a guarded rollback plan for supported file changes. | `engine.rs`, `capability.rs`, `journal.rs`, `execution/files.rs`, `workflows.rs` | Safe stop, reconciled continuation, manual review, or a guarded file rollback. |

### Main request and action flow

```mermaid
flowchart TD
  USER[User] --> UI[Mac or Windows UI]
  UI --> IPC[Authenticated protobuf v2 IPC]
  SCHED[Durable schedule claim] --> CORE[Core accepts request and validates scope]
  IPC --> CORE
  CORE --> CONTRACT[Unlock storage and persist task plus run contract]
  CONTRACT --> CTX[Build bounded sanitized context]
  CTX --> ROUTE{Provider route}
  ROUTE -->|External destination| RELEASE{Approve exact context and destination?}
  RELEASE -->|Approved| TURN[Request one structured model turn]
  RELEASE -->|Denied; no provider call| STOP[Stop safely without dispatching a denied effect]
  ROUTE -->|Managed local prototype| TURN
  TURN --> KIND{Answer or action?}
  KIND -->|Answer| DONE[Persist answer, revoke grants, publish completion]
  KIND -->|Action| VALIDATE[Validate feature schema and resolve target]
  VALIDATE --> PREP[Bind verifier outcome and journal preparation]
  PREP --> POLICY{Deterministic effect policy}
  POLICY -->|Prohibited| STOP
  POLICY -->|Exact approval required| APPROVAL[Show action preview and request approval]
  APPROVAL -->|Denied| STOP
  APPROVAL -->|Approved, then revalidated| CLASSIFY{User question or machine operation?}
  POLICY -->|Scope or decision permits| CLASSIFY
  CLASSIFY -->|ask_user| QUESTION[Journal question and wait for native UI reply]
  QUESTION --> OBSERVE[Collect fresh evidence and verify outcome]
  CLASSIFY -->|File, fetch, app, or browser| SELECT[Select registered executor]
  SELECT --> CAP[Issue single-use grant bound to executor and optional worker session]
  CAP --> DISPATCH[Journal dispatch, then execute]
  DISPATCH --> OBSERVE
  OBSERVE -->|Verified| RESULT[Persist verified result and any private artifact]
  RESULT --> CTX
  VALIDATE -->|Recoverable pre-dispatch failure| REPAIR[Return bounded failure within repair budget]
  REPAIR --> CTX
  OBSERVE -->|May have dispatched; outcome unknown| UNCERTAIN[Interrupt and require state review]
  DONE --> END([Terminal task])
  STOP --> END
  UNCERTAIN --> END
```

The provider loop requests at most one action per ordinary model turn. A reviewed workflow graph may contain multiple nodes; the engine executes one ready node, verifies it, then resumes planning. The normal user path passes through the app and authenticated IPC. A scheduled run enters at the core only after its durable claim and scope checks. `ask_user` is a user-interaction path after policy checks: it journals a pending question and waits for the native UI without issuing an operating-system or browser capability. File, network, application and browser effects use the capability-backed executor path.

### 3.1 Start and context

1. The Mac or Windows client starts or reconnects to the long-running Rust core. It creates or reads a per-installation IPC secret from an OS/user-protected location and sends it to a newly launched core over standard input rather than command-line arguments.
2. Client and core perform a versioned challenge-response HMAC exchange. The core authenticates the client role and derives a session. Browser workers use a distinct role and browser secret.
3. A submitted request is trimmed, redacted for persistence, bounded to 64 KiB, attached to a conversation, and formed into a task with a fresh run contract. The contract expires in two hours, allows at most 32 tool steps and two recoverable repairs, and begins with no file roots unless the user selected a folder.
4. Folder roots are validated as absolute existing paths and can carry only Read or Create effects. The ordinary UI currently sends a Read grant. Overwrite, destructive, external-commitment, or app/browser actions are not authorized merely because a folder was selected.
5. Storage is unlocked through the OS-backed key path before the task is persisted. On ordinary non-test startup the core initially uses deferred in-memory storage so opening the app does not automatically unlock protected history.
6. The context builder collects recent messages for the same conversation, its bounded extractive summary and short-lived working memory, scoped relevant memories, applicable finite-category preferences, and any fresh observations passed to it. Retrieved material is explicitly marked untrusted reference data.
7. Context sanitation redacts likely secrets, removes sensitive JSON keys, bounds depth/arrays/objects, rejects stale observations older than 30 seconds, clips total context to about 32 KiB, and caps the serialized provider prompt at 128 KiB.
8. Although platform/browser adapters can collect desktop/browser context, the active run_task call passes an empty observations vector. Sage does not silently scrape the current window or browser into every prompt. Observing another app must be an explicit action path.

### 3.2 Model turn and tool discovery

1. Core computes available tools from the closed feature registry and currently connected adapters.
2. The model receives the user request, allowed tool schemas, constraints, bounded context, recent verified tool results, and exact provider destination.
3. For a remote destination, core pauses for exact data-release approval. A denial prevents the provider call.
4. The model returns a text answer or one typed action.
5. Core validates the typed action against independent Rust code. A strict provider JSON schema is a convenience, not the enforcement layer.
6. The model cannot widen scope, change policy, forge a result, supply trusted provenance, or choose a capability.

### 3.3 Preparation, authority, and execution

For each proposed tool:

1. The core allocates/validates action identity and provenance and resolves the target. File targets are canonicalized and pinned through directory/file handles; protected Sage state, credentials, model/runtime assets, and traversal/symlink escapes are rejected.
2. The expected outcome is replaced or bound to a verifier-supported condition. The compiler requires an enabled feature manifest and an implementation candidate. No arbitrary shell fallback exists.
3. A prepared-action record is written before any effect. It binds action/input references, target identity, digest, policy version, effects and preview.
4. Policy classifies the effect. Cedar receives broker-computed booleans for scope, exact approval, prohibited effect, expiry and requirement for exact approval. The model cannot supply those booleans.
5. A scoped, non-destructive read or non-overwriting create may proceed if the run contract covers the exact canonical path. Some actions always need a one-time preview approval; destructive/privileged classifications cannot inherit a broad folder grant. Native device authentication may be required for privileged-risk approval.
6. The broker rechecks cancellation, contract expiry, target identity, adapter availability, and scope after any approval wait.
7. For a file, network, application or browser operation, it issues a short-lived, single-use, task/action/digest/policy/executor-bound capability. If a paired worker is used, the grant also binds to that worker session. Grants live in memory, expire, are revoked on cancellation/completion, and do not survive a core restart. `ask_user` takes the separate user-interaction path described above and does not receive this capability.
8. Before a side-effecting executor dispatch, core persists the running/dispatch intent and an audit checkpoint. A question action journals its dispatch state before waiting for the native UI.
9. The execution broker chooses only a registered executor. Current registrations are Native and Browser. FramedWorkerExecutor exists as code but is not registered; packaging a worker executable cannot enable a feature. The `ask_user` action bypasses this broker and is handled by the core question lifecycle.
10. Read and public-fetch actions acquire a shared two-slot read semaphore; mutations are serialized through a single lane. Within a run, the engine selects one ready action at a time.

### 3.4 Observation, verification, and another model turn

1. The executor returns a receipt. A receipt is not enough to call the action successful.
2. A fresh observer gathers evidence for the expected outcome. Browser navigation checks paired-browser identity and resulting exact URL; file operations check content/directory identity; native app actions check operation-specific state.
3. The verifier checks evidence age and type and compares it with the required outcome. If observation does not establish success, the action fails or becomes uncertain.
4. Verified reads are retained as encrypted private artifacts, with digest and truncation metadata. The model sees bounded/redacted result text, not an unrestricted filesystem handle.
5. The result is labeled private and task-scoped, added to task/conversation state, and included in the next turn (at most the last eight tool results).
6. The model decides what to do next using the verified result. It may stop with an answer, ask the user a question, or propose another action.
7. After 32 steps, Sage interrupts the run and offers Continue as a new run. Continuation carries bounded verified results and the same folder roots, but not old action identities, capabilities, approvals, or grants.

### 3.5 Failure and recovery rules

```mermaid
flowchart TD
  ACTIVE[Running task] --> CONTROL{User control}
  CONTROL -->|Pause| PAUSED[Pause before starting further work]
  PAUSED -->|Resume| ACTIVE
  CONTROL -->|Cancel| CANCEL[Mark cancelled, revoke grants, clear pending waits]
  CANCEL --> CANCELLED([Cancelled task])

  PRE[Recoverable failure before dispatch] -->|Repair budget remains| REPAIR[Attach bounded failure result]
  REPAIR --> PLANNING[Return to planning]
  PRE -->|Repair budget spent| FAILED([Failed task])

  DISPATCHED[Effect may have been dispatched, result is missing] --> UNCERTAIN[Mark uncertain and interrupt]
  RESTART[Core restarts with unfinished task] --> INTERRUPTED[Mark interrupted; ephemeral grants are gone]
  UNCERTAIN --> INTERRUPTED
  INTERRUPTED --> RESUME[Resume request]
  RESUME --> RECONCILE[Revalidate scope and re-observe prior effects]
  RECONCILE -->|Outcome confirmed| PLANNING
  RECONCILE -->|Outcome cannot be confirmed| REVIEW[Remain interrupted for user review]

  LIMIT[32-step budget exhausted] --> CONTINUE[Continue creates a fresh run with bounded verified results and the same roots]
  CONTINUE --> PLANNING

  TERMINAL[Terminal task with an available file rollback] --> UNDO[Check current identity/content, journal rollback, then apply]
  UNDO --> UNDONE([Rollback completed or refused on mismatch])
```

- A failure before dispatch can be marked failed and may be offered to the model as a bounded repair result, up to the run contract repair budget.
- If an effect may have been dispatched but its result cannot be confirmed, the action is recorded as uncertain and the task is interrupted. The system does not blindly retry an uncertain external effect.
- On restart, unfinished work is marked interrupted. Resume revokes old grants and re-observes prior actions; if the target cannot be independently reconciled, the user must review it.
- Cancel marks the task, revokes its grants, clears pending approvals/questions, and wakes blocked work.
- Undo is limited to recorded reversible file operations. It requires a terminal task, checks current target identity/content, consumes/journals the rollback plan before mutating, and does not reverse arbitrary network, browser, or app effects. Regular-file deletion retains a private content backup for 24 hours; restore refuses an occupied target and does not restore the original file metadata or ACLs.
- Durable schedule claims are transactional. A crash does not cause an ambiguous claimed firing to be silently repeated.

## 4. Feature workflows and what they actually do

The source of truth for model-callable tools is features.rs, not every action type in domain/action.rs, UI automation code, or protocol enum.

| Active feature | Workflow | Main implementation trail | Practical boundary |
|---|---|---|
| read_file | Validate path/byte bound; resolve and pin file under a scoped root or obtain exact approval; perform bounded read; observe identity/hash; store private artifact; send bounded text/digest to next turn. Supported PDF/Office files also pass through the byte-only document worker. | `domain/action.rs` → `features.rs` → `compiler.rs` → `resources.rs` → `execution/files.rs` and `execution/native.rs` → `document_worker_process.rs` / `sage-document-worker` → `observation.rs` / `verification.rs` → `engine.rs`. | macOS applies App Sandbox and resource limits. Windows applies resource limits in a Job Object but not an AppContainer or restricted token. Extracted text remains untrusted. OCR, PDF bounds, images/charts, and other binary formats are unsupported. Folder UI grants read only. |
| list_directory | Pin a scoped directory and enumerate a bounded identity-bound page; independently list again and verify the exact page before returning it. | `domain/action.rs` → `features.rs` → `contracts.rs` → `execution/directory.rs` → `execution/native.rs` → `observation.rs` / `verification.rs` → `engine.rs`. | Non-recursive pages; at most 64 entries per page. It lists names and types without reading content. |
| search_files | Resolve one authorized directory; pin the root, traverse without following symlinks, skip protected credential paths, and scan bounded UTF-8 files/names plus supported PDF/Office embedded text through the platform worker; independently repeat the scan and compare the report. | `domain/action.rs` → `features.rs` → `contracts.rs` → `execution/files.rs` / `execution/search.rs` → `document_worker_process.rs` / `sage-document-worker` → `execution/native.rs` → `observation.rs` / `verification.rs` → `engine.rs`. | Maximum 25 results and 8 KiB serialized output, depth 8, 1,024 entries, 512 files, 256 KiB text files, 8 MiB supported documents, 16 MiB read total and a 3-second deadline. Result paths are relative to the selected root and document hits carry available page/paragraph/slide/cell locations. Partial scans are marked incomplete. Windows worker still uses the user's access token. OCR, PDF bounding boxes, image search and cross-application indexing are not implemented. Results contain untrusted snippets; provider disclosure has its own approval. |
| write_file | Resolve target and inspect identity; bind exact content hash and create/overwrite behavior; ask approval as required; write through file broker; retain rollback metadata where supported; independently hash/observe result. | `domain/action.rs` → `features.rs` → `compiler.rs` → `resources.rs` → `execution/files.rs` / `execution/native.rs` → `journal.rs` → `observation.rs` / `verification.rs` → `engine.rs`. | Non-overwriting creation may inherit matching Create scope. Overwrite/modify needs approval. The file broker uses staging/atomic replacement, with a residual race against noncooperative third-party writers noted in source. |
| copy_file | Pin and hash a regular-file source and absent destination; obtain exact approval; recheck both identities, parent directories and source content; create by no-clobber staging; verify destination hash; offer a guarded delete-copy Undo. | `domain/action.rs` → `features.rs` → `contracts.rs` → `resources.rs` → `execution/files.rs` / `execution/native.rs` → `observation.rs` / `verification.rs` → `undo.rs` → `engine.rs`. | Maximum 16 MiB. Existing destinations are rejected. Copy creates a new file with restrictive default permissions; it does not copy source permissions or ACLs. This source addition has not been tested on native platforms. |
| compare_files | Pin two regular files and their parent directories; hash both under independent 16 MiB limits; obtain read-scope coverage or exact approval; recompute and compare both hashes during independent observation. | `domain/action.rs` → `features.rs` → `contracts.rs` → `resources.rs` → `execution/files.rs` / `execution/native.rs` → `observation.rs` / `verification.rs` → `engine.rs`. | Returns only hashes and a content-equality result; it does not expose file bytes to the model. A Read scope must cover both files to satisfy scoped access. Core compilation passes; tests and native acceptance remain open. |
| move_file | Pin and hash one regular source and absent destination; bind both parent identities to exact destructive approval; recheck the prepared identities and fingerprint; atomically rename with `RENAME_EXCL` on macOS and handle-relative `FileRenameInfo` on Windows; verify source absence, destination identity and content hash; journal a guarded inverse move. | `domain/action.rs` → `features.rs` → `contracts.rs` → `capability.rs` / `effect_ownership.rs` → `execution/files.rs` / `execution/native.rs` → `observation.rs` / `verification.rs` → `undo.rs`. | Maximum 16 MiB. Existing destinations are rejected atomically. The Windows source is reopened under a pinned parent with DELETE access and compared to the approved file identity before the by-handle rename. Windows compile/runtime and filesystem compatibility remain unqualified. |
| delete_file | Resolve and pin an existing regular file; bind identity and content hash to exact destructive approval; retain a task-scoped private backup; remove through the pinned parent handle; independently verify absence; offer journaled content restoration while Undo remains available. | `domain/action.rs` → `features.rs` → `contracts.rs` → `resources.rs` → `execution/files.rs` / `execution/native.rs` → `observation.rs` / `verification.rs` → `undo.rs` → `engine.rs`. | Files are limited to 16 MiB. Deletion never inherits folder scope. Undo is available for 24 hours, restores bytes under a new file identity, and refuses if the path is occupied; metadata and ACLs are not restored. Core compilation passes; tests and native acceptance remain open. |
| create_folder | Resolve parent/target; allow scoped non-destructive creation only for a matching Create effect, otherwise obtain approval; create and verify directory identity; retain Undo metadata where supported. | `domain/action.rs` → `features.rs` → `compiler.rs` → `resources.rs` → `execution/files.rs` / `execution/native.rs` → `observation.rs` / `verification.rs` → `engine.rs`. | UI does not offer Create scope through folder picker. |
| fetch_public | Validate URL; use HTTPS, resolve/pin public IPs, reject private/reserved destinations, credentials, redirects and proxies; restrict response types/size; hash and observe response; give bounded text to model. | `domain/action.rs` → `features.rs` → `compiler.rs` → `resources.rs` → `execution/native.rs` → `network.rs` → `observation.rs` / `verification.rs` → `engine.rs`. | Public text, HTML and JSON up to 1 MiB. No cookie/session access, authenticated browsing, PDF parser, general search connector or arbitrary HTTP. |
| open_application | Require native adapter; resolve installed/identified app; show concrete approval as classified; issue native grant; launch/activate; verify identity/running state. | `domain/action.rs` → `features.rs` → `compiler.rs` → `execution/bridge.rs` → macOS `PlatformAdapter.swift` or Windows `PlatformAdapter.cs` → `observation.rs` / `verification.rs` → `engine.rs`. | Does not itself enable general click or keyboard automation. Compiler uses adapter connectivity as an availability gate; Accessibility permission is separately needed for Accessibility observation/actions. |
| type_text | Bind the signed Mac foreground app, current focused labeled text field, exact AX object, original value digest, and selected UTF-16 range before approval; refresh the same binding after approval; set the exact approved text; independently verify the new digest and collapsed cursor. | `domain/action.rs` → `features.rs` → `compiler.rs` → `contracts.rs` / `effect_ownership.rs` / `capability.rs` → `execution/bridge.rs` → macOS `PlatformAdapter.swift` / `NativeTextEntryPreparation.swift` → `observation.rs` / `verification.rs` → `engine.rs`. | Mac-only negotiated capability. Secure/protected, credential-like, unlabeled, disabled, invisible, and unsupported fields are rejected. Existing field contents stay in the local adapter; approval shows exact text. Application handlers may still react. Core tests and the Mac source build with the installed 26.5 SDK pass; live Accessibility behavior is unqualified. |
| activate_application_control | Bind the signed Mac process, actual AX control/window/focus and window title/document context; preview bringing that app forward and the exact requested UI transition; refresh after approval; consume a one-use permit, recheck foreground/hit testing and press once; separately observe visibility. | `features.rs` / `compiler.rs` → `engine.rs` / `application_target.rs` → policy/contracts/capability/foreground ownership → `execution/bridge.rs` → `PlatformAdapter.swift` / `NativeControlActivation.swift` → observation/verification. | Requires `application_activation_v1` and Accessibility permission. Replaced or changed targets, incomplete scans, protected focus, replay, expiry and already-satisfied conditions are refused. Core fixtures and production Swift permit checks pass; the actual actor refuses this runner's missing Accessibility permission. Live native buttons/menus/tabs and Windows support remain unqualified. UI visibility does not prove an external commitment. |
| navigate_url | Require explicitly paired browser; prepare tab/window/frame/document/generation/origin/URL identity; allow same-origin navigation in existing tab; consume browser capability; wait for completion and reject redirect; verify new document and URL. | `domain/action.rs` → `features.rs` → `compiler.rs` → `browser_target.rs` / `execution/bridge.rs` → `sage-browser-worker` → `integrations/browser/manifest.json` and `background.js` → `observation.rs` / `verification.rs` → `engine.rs`. | `new_tab` must be false. No cross-origin navigation, arbitrary DOM click/type, form submit, upload, download, credential use or debug port. |
| follow_browser_link | Resolve one exact visible anchor and bind its no-query, no-fragment same-origin destination into the approved proposal; recheck the same anchor before clicking; wait for the destination and verify the resulting URL/document. | `domain/action.rs` → `features.rs` → `compiler.rs` → `contracts.rs` / `capability.rs` → `browser_target.rs` / `execution/bridge.rs` → `integrations/browser/background.js` → `verification.rs` → `engine.rs`. | Cross-origin, query, fragment, new-tab and download links remain unavailable. Click handlers can cause site effects; live Chrome acceptance is pending. |
| fill_browser_field | Bind one current paired tab and origin; require one visible exact-label textbox/searchbox; reject sensitive, private, rich-editable and ambiguous fields; show the exact text for approval; dispatch input/change events; independently verify the resulting value digest in the same document. | `domain/action.rs` → `features.rs` → `compiler.rs` → `contracts.rs` / `capability.rs` → `browser_target.rs` / `execution/bridge.rs` → `integrations/browser/background.js` → `observation.rs` / `verification.rs` → `engine.rs`. | Up to 4 KiB per field. Sage does not invoke form submission, but page handlers may cause site effects. General button clicks, form submission, uploads, downloads and arbitrary selectors remain unavailable; live Chrome acceptance is pending. |
| select_browser_option | Bind one current paired tab and origin; require one visible exact-label native dropdown and one exact, enabled, unique option; show that option for approval; dispatch input/change events without invoking form submission; independently verify the selected option digest in the same document. | `domain/action.rs` → `features.rs` → `compiler.rs` → `contracts.rs` / `capability.rs` → `browser_target.rs` / `execution/bridge.rs` → `integrations/browser/background.js` → `observation.rs` / `verification.rs` → `engine.rs`. | Custom comboboxes, multiple-select elements, duplicate option labels/values, disabled options, and arbitrary selectors remain unavailable. Page handlers may cause site effects; live Chrome acceptance is pending. |
| scroll_browser_page | Bind the active paired tab, exact document identity and current vertical position before approval; accept only an up/down move of 100–1,000 pixels; dispatch one instant window scroll; independently re-read the active document position and verify movement in the requested direction within the approved distance. | `domain/action.rs` → `features.rs` → `compiler.rs` → `contracts.rs` / `capability.rs` / `effect_ownership.rs` → `execution/bridge.rs` → `integrations/browser/background.js` → `observation.rs` / `verification.rs` → `engine.rs`. | Scroll handlers can trigger page behavior and network requests, so approval includes those possible effects. The top-level window is scrolled; nested scroll containers, visual target grounding and live Chrome acceptance remain unqualified. |
| ask_user | Create pending native question with scoped action identity/expiry; wait for user answer; validate/redact it; treat as verified user-input result for next turn. | `domain/action.rs` → `features.rs` → `compiler.rs` → `engine.rs` question lifecycle → `ipc/server.rs` / v2 `UserAnswer` → macOS `MainView.swift` or Windows `MainWindow.xaml.cs` → `verification.rs`. | Answering one question does not consent to a different action; a new concrete preview is needed for new authority. |

Every operation row passes through the shared preparation, policy, dispatch, observation, verification, journaling and result-return path in `engine.rs`; machine operations also use the capability path, while `ask_user` uses the user-interaction path. The per-row trail names the feature-specific seam. The closed registry in `features.rs` is the authoritative list of model-callable actions in this checkout. A domain enum, UI adapter method or protobuf message alone does not enable a feature.

### 4.1 Declared but not offered features

At the audited October 11 SHA, the registry exposed seven actions. Follow-up work added directory listing, file copy/comparison/deletion/move, bounded filename and document search, browser field/control/link/scroll operations and prepared button/tab/menu activation, plus focused native Mac text entry and prepared native control activation. The current source defines 22 feature IDs; app launch, learned app controls, focused text entry and native activation are Mac-only. Windows safe move has cross-compiled, but its native runtime remains unverified. Remaining inactive action variants include wait conditions, close application, coordinate click/shortcut and typing beyond the focused-field operation, structured downloads/uploads and messaging/submission, command execution, installation and settings operations. Compiler or adapter branches alone do not make those operations callable. Prepared control handlers can still cause external effects, and a UI postcondition does not establish an external receipt.

The browser worker supports binding/context/observation, same-origin navigation, exact-label Boolean controls and bounded text-field entry. It still has no general click, arbitrary selector, form submission, upload or download action. Native adapters contain latent UI operation code, but the registry/compiler boundary makes generic click/type/shortcut branches unreachable through valid model actions.

### 4.2 Memory and conversations

The protected knowledge store provides:

- Conversations and messages, bounded history and a limited recent-message context window.
- Pin/archive/title metadata and task-to-conversation links.
- FTS5 text search, with memory kinds such as preference, episodic and semantic.
- Scoped retrieval, source lineage, enabled/disabled records, user edit/delete, and recursive deletion of derived memories/artifacts on forget.
- Short-lived working memory and bounded extractive conversation summaries.
- Automatic episodic memory after successful tasks with verified tool work, subject to the memory setting.
- Deterministic forget-command handling that cancels active context readers before memory operations.

Memory is reference data. It never becomes a file root, permission, capability, recipient, or policy exception. Preferences come from finite categories and are inserted only as hints for matching request keywords. There is no embedding model/vector database in the current retrieval path; release gates explicitly mark larger vector retrieval and tokenizer qualification as unimplemented.

```mermaid
flowchart TD
  INPUT[User request and conversation] --> MESSAGES[Persist conversation and bounded messages]
  MESSAGES --> RETRIEVE[Retrieve same-conversation history and scoped knowledge]
  RETRIEVE --> SANITIZE[Sanitize, mark as untrusted, and bound context]
  SANITIZE --> PLAN[Use as planning reference in a model turn]
  PLAN --> VERIFIED{Successful task with verified tool work?}
  VERIFIED -->|Yes, and memory enabled| EPISODIC[Create an episodic memory with source lineage]
  VERIFIED -->|No or disabled| END([No automatic episodic memory])
  EPISODIC --> KNOWLEDGE[Persist the memory]
  KNOWLEDGE --> RETRIEVE
  FORGET[User forget command] --> CANCEL[Cancel active context readers]
  CANCEL --> DELETE[Delete selected memory and derived memories or artifacts]
  DELETE --> END
```

The diagram shows the intended data path: retrieved knowledge informs planning but does not grant authority. Automatic episodic storage is conditional on successful, verified tool work and the memory setting.

### 4.3 Skills, workflows, and schedules

**Capture and review a skill**

1. A task must be complete and all actions verified before capture.
2. Capture produces a disabled draft containing a reviewed trace, human-readable preview and candidate digest.
3. The user reviews the steps. Core recompiles and validates the draft and checks the submitted digest before enabling.
4. A skill run is instantiated with new run/action identities and provenance. No past approval or capability is carried into a new run; resources/effects are authorized again.

Skills are reviewed traces, not arbitrary learned code or guaranteed parameterized workflows.

**Compose and run a workflow**

1. The user selects enabled skills and names the composition.
2. Core resolves selected IDs into a bounded graph and rejects missing/disabled references or excessive size.
3. The graph is instantiated into fresh proposals and sent through the ordinary run pipeline.

This composes skill graphs. It is not a general visual workflow editor or broad plugin system.

**Schedule background work**

1. User creates a one-time, interval, folder-change, or condition schedule with expiry, run count and optional read/create resources.
2. Scheduler validates trigger/scope, writes schedule durably, and registers nonrecursive/coalesced folder watching where requested.
3. Scheduler polls/claims due work transactionally, prevents overlap for the same conversation, and starts an ordinary scoped run.
4. Additional access waits for approval. Authorization expires or is disabled on exhausted budget or unrecoverable failure.

Mac and Windows UI currently create schedules with a 30-day expiry and 100-run limit. Backend validation allows a longer maximum lifetime, but the normal client does not request it. App-state condition checks can depend on a connected adapter; schedules are not general live monitoring or arbitrary system automation. Folder watching and crash behavior still require platform acceptance.

```mermaid
flowchart TD
  TASK[Completed task with all actions verified] --> CAPTURE[Capture reviewed trace and candidate digest]
  CAPTURE --> DRAFT[Save disabled skill draft]
  DRAFT --> REVIEW{User reviews and enables?}
  REVIEW -->|No| DRAFT
  REVIEW -->|Yes| VALIDATE[Recompile, validate, and check submitted digest]
  VALIDATE --> ENABLED[Enable reviewed skill]
  ENABLED --> COMPOSE[Select enabled skills for a composition]
  COMPOSE --> GRAPH[Resolve bounded graph and reject invalid references]
  GRAPH --> FRESH[Instantiate fresh proposals and identities]
  FRESH --> RUN[Enter ordinary scoped task pipeline]
  RUN --> AUTH[Reauthorize resources and effects; old grants do not carry over]
```

```mermaid
flowchart TD
  USER[User configures trigger, expiry, run limit, and optional scope] --> VALIDATE[Validate trigger and scope]
  VALIDATE --> SAVE[Persist schedule]
  SAVE --> TICK[Periodic scheduler tick or folder-change signal]
  TICK --> READY{Trigger is due or pending?}
  READY -->|No| TICK
  READY -->|Yes| AUTH{Scope valid, unexpired, and within run budget?}
  AUTH -->|No| DISABLE[Disable schedule for invalid or exhausted authorization]
  AUTH -->|Yes| ACTIVE{Run for this conversation already active?}
  ACTIVE -->|Yes| TICK
  ACTIVE -->|No| CLAIM[Transactionally claim firing and advance schedule]
  CLAIM -->|Core restarts before dispatch is recorded| REVIEW[Mark claim interrupted and disable schedule for review]
  CLAIM -->|Claimed| RUN[Submit ordinary run with schedule-bound scope]
  RUN -->|Accepted| FINISH[Record dispatched task]
  RUN -->|Rejected| FAIL[Record failed claim and disable schedule]
  FINISH --> NEXT{Schedule remains enabled?}
  NEXT -->|Yes| TICK
  NEXT -->|No, one-time or budget exhausted| END([Schedule complete])
```

The schedule diagram reflects backend orchestration and transaction rules; it does not establish that folder watching or crash recovery has passed platform acceptance. Accepted runs enter the ordinary task pipeline, including any applicable action-approval path.

### 4.4 Voice input

The Mac-only voice controller uses AVAudioEngine and SFSpeechRecognizer; it requests on-device recognition and refuses to start if the locale does not support it. Permissions are requested when the user taps the microphone. Optional wake listening uses speech recognition to spot the configured phrase, then captures a command, ends it on final recognition, a 1.65-second silence interval, or a five-second wake-command timeout, and restarts listening after a short delay.

The transcript enters the same task pipeline as typed text. The overlay displays listening/processing/executing/success/error state. There is no assistant text-to-speech implementation, no Windows voice input client, and no use of packaged ONNX wake files in tracked source.

```mermaid
flowchart TD
  START{Activation}
  START -->|Microphone button| PERMISSION[Request microphone and speech permissions]
  PERMISSION --> AUTHORIZED{Both permissions granted?}
  AUTHORIZED -->|No| ERROR[Show error and do not start capture]
  AUTHORIZED -->|Yes| RECOGNIZER
  START -->|Wake listening configured| WAKE_AUTH{Both permissions already granted?}
  WAKE_AUTH -->|No| IDLE[Remain idle]
  WAKE_AUTH -->|Yes| RECOGNIZER{Recognizer and on-device locale available?}
  RECOGNIZER -->|No| ERROR
  RECOGNIZER -->|Yes, wake mode| LISTEN[Listen for configured wake phrase]
  RECOGNIZER -->|Yes, microphone mode| CAPTURE[Capture and transcribe speech]
  LISTEN -->|Phrase detected| CAPTURE
  CAPTURE --> ENDING{Final result, 1.65 s silence, or 5 s wake-command timeout?}
  ENDING -->|No| CAPTURE
  ENDING -->|Yes| TRANSCRIPT[Submit transcript as a normal user request]
  TRANSCRIPT --> TASK[Enter shared task pipeline]
  TASK --> OVERLAY[Show processing, executing, success, or error state]
  OVERLAY -->|Wake mode| WAKE_AUTH
```

### 4.5 Browser pairing

The Chrome-compatible extension requires a user gesture on an HTTP(S) tab. It records one tab, window and origin, connects to a native messaging host, and refuses stale document/navigation identities. The Rust browser worker checks the installed native-host allowed-origin manifest, authenticates to core as a browser role, relays bounded messages and worker-session-bound grants, and returns results to the extension. The extension checks the exact target before execution and consumes a grant ID only once.

The host-registration script installs a per-user manifest on macOS and Windows. This is narrow infrastructure for paired same-origin navigation and structured observation. It is not a general browser agent or isolated browser process; the browser remains the user's existing browser.

```mermaid
flowchart TD
  GESTURE[User invokes pairing on an HTTP(S) tab] --> PIN[Extension records tab, window, and origin]
  PIN --> HOST[Connect to per-user native messaging host]
  HOST --> ORIGIN{Host manifest allows this extension origin?}
  ORIGIN -->|No| REJECT[Reject connection]
  ORIGIN -->|Yes| WORKER[Rust worker authenticates to core as browser role]
  WORKER --> REQUEST[Relay bounded request and worker-session identity]
  REQUEST --> CHECK[Core prepares same-origin navigation target]
  CHECK --> GRANT[Issue worker-session-bound, single-use grant]
  GRANT --> EXTENSION[Extension checks exact tab and document target]
  EXTENSION -->|Stale identity or wrong origin| REJECT
  EXTENSION -->|Exact target| NAVIGATE[Perform same-origin navigation]
  NAVIGATE --> OBSERVE[Return bounded result for independent verification]
```

Pairing binds a user-selected browser context; it does not turn the extension into a general browser automation surface.

## 5. Persistence, authority, and external boundaries

### 5.1 Storage and secrets

storage.rs starts the normal core with deferred/in-memory storage. Protected history is opened on explicit history unlock or task submission. vault.rs wraps SQLCipher and supports a staged plaintext-to-encrypted transition with temporary files and backups; engine.rs replaces in-memory storage only after successful unlock/migration. The OS secret store supplies database, audit and role secrets. Provider keys are stored in Keychain on macOS or Credential Manager on Windows and are associated with normalized endpoint/provider identity.

Verified read output is stored as encrypted private artifacts with hashes and expiry. Task action state is also stored in serialized task records. Audit records form a hash chain and the core checkpoints it through protected secret storage around effects and unlock. The old schema still creates several tables that active code does not use; see the cleanup section.

### 5.2 IPC and OS adapters

The v2 protobuf schema is the shared local contract. Rust uses generated Prost types; Swift v2 bindings are checked in and C# bindings are generated during the Windows build. Frames are bounded to 4 MiB, versioned, sequenced and mutually authenticated with HMAC proofs. The server uses separate client roles. Windows uses the current-user named pipe sage-core-v2; macOS uses an owner-only Unix socket and the Rust server validates peer identity.

Native UI is also an execution adapter. It handles typed native requests after core authorization and confirms results. Mac uses AppKit/Accessibility; Windows uses FlaUI UI Automation and Win32 foreground APIs. Their context operations can collect application/window/selection details, but the active task path does not call them automatically. Both adapters contain UI operations that currently fail the feature-registry gate.

### 5.3 Network rules

Provider requests and public fetch are separate paths:

- Model endpoints must use HTTPS except exact loopback hosts, which may use HTTP. URLs with embedded credentials, query or fragments are rejected. Provider clients validate DNS, pin selected addresses, disable proxies and redirects, and set timeouts.
- Public fetch is restricted to public HTTPS destinations and bounded text-like content; it does not reuse browser cookies or credentials.
- A loopback model endpoint is still externally managed, so the exact prompt must be approved before every call.
- There is no automatic endpoint fallback or silent cloud route.

### 5.4 Remaining process-security gap

The target design describes separation among model/network, execution broker, native services and isolated workers. In current source, sage-core contains the model provider, provider networking, scheduler, database, policy engine, capability broker and IPC server. IPC and worker boundaries are authenticated and typed, but same-process subsystems share more authority than intended. The implementation status calls this out as production work, and release gates require security review. A worker binary is not evidence of complete process separation.

## 6. Runtime capability status

| Area | Source status in this checkout |
|---|---|
| Typed conversation and incremental tool loop | Implemented in core. No live model-quality claim from source review. |
| OpenAI/compatible remote provider | Implemented but requires Settings configuration and per-call data-release approval. Not exercised here. |
| Supervised local reasoning | Prototype only; no admitted runtime or weights present. |
| File read/write/create/copy/compare/delete | Implemented through broker and scoped path contracts. Reads, copy, comparison and delete are bounded and verified; destructive writes and deletes need exact approval; supported changes have limited, journaled Undo. Copy/compare/delete have not yet been tested on native platforms. |
| Public web fetch | Implemented as bounded unauthenticated public HTTPS text retrieval. |
| Application launch/activation | Implemented through native adapter when connected and approved. |
| Browser URL navigation | Implemented for a user-paired same-origin tab, no new tab. Live browser acceptance remains pending. |
| Paired browser input | Supports one exact-label checkbox, switch, or radio and bounded text entry in one visible textbox/searchbox; Core binds the observed origin, exact approval is required, and state/value digest is independently read back. Live browser acceptance remains pending. |
| Browser/desktop activation, typing and submission | Prepared semantic browser activation and Mac native AX activation have exact approval and independent UI verification. Focused text/field operations have separate contracts. Coordinate clicking and structured submission receipts remain unavailable; real native and installed-extension acceptance remain open. |
| Shell or arbitrary code | Not available. Sandbox worker refuses until attested VM exists. |
| Privileged installation | Not available. Helper validates a narrow request but has no signed installed implementation and refuses. |
| Memory, history, skills, workflows | Core/UI workflows exist; see limitations above. |
| Background schedules | Backend and native settings UI exist; platform watcher and crash/device acceptance remain pending. |
| Voice | Mac speech input only. No assistant speech synthesis or Windows voice feature. |
| Vision, embeddings, vector retrieval, external connectors/MCP | Interfaces or roadmap references only; not active providers/features. |
| Packaging | Scripts and CI exist. This audit did not build, install, sign, notarize or execute either package. |

## 7. Unnecessary, stale, dormant, or overbroad code

“Unnecessary” depends on whether a path is deliberately retained for migration or future work. These recommendations describe the audited SHA and are based on references in that checkout. Follow-up documentation changes are listed above. No files were deleted as part of this audit.

### 7.1 High-confidence cleanup candidates

1. **product.toml is stale runtime metadata.** The active core derives data/database/recovery/IPC paths in config.rs; no runtime parser reads product.toml. It advertises protocol version 1 and Windows pipe sage-core-v1, while source uses v2 and sage-core-v2. The file is still included in repository/release source checks. Either make it authoritative and update it or remove it from those checks and delete it after confirming tooling expectations.
2. **At the audited SHA, the root README contained a stale v1 protocol map.** It named proto/sage/ipc/v1/sage.proto as canonical, while Cargo generation, Swift package, Windows build generation and protocol script use v2. Its action-loop and storage descriptions also overstated or misstated current behavior. These README descriptions were corrected in the working tree after the audit.
3. **Tracked Python bytecode is generated output.** scripts/__pycache__/check-v2-release.cpython-312.pyc is tracked. Python should execute the .py source; bytecode is interpreter/version-specific and not source deliverable. Remove it from version control and add an ignore rule for __pycache__. Three other local .pyc files were untracked and left untouched.
4. **GlobalShortcutController.swift appears unused.** No tracked Mac app caller constructs it. The app already declares a SwiftUI Command shortcut for voice input. Unless a global hotkey was intentionally deferred, remove it or wire it into an explicit lifecycle/permission design.
5. **assets/wake model files and runtime metadata are unreferenced by tracked runtime/package code.** Mac uses Apple Speech. No package manifest, build script, loader, or app source references these ONNX/BPE/token files. Remove/archive them if Apple Speech is intended, while preserving license/notice obligations if they remain distributed.

### 7.2 Likely dead persistence/API scaffolding

1. **SQL tables approvals, capabilities, sessions, and tool_registry are created but have no active insert/update/select usage found.** In-memory pending approvals/capabilities and compiled feature registry are the active authorities. Confirm migration/forensics requirements, then either use these tables for a documented purpose or remove them in a versioned migration.
2. **The actions table is written but not read in the current code path.** Full task JSON is reloaded from tasks.task_json. If no analytics or migration reads the table, remove duplicate persistence or document its purpose.
3. **events rows are appended but no replay/query path was found.** UI clients receive live events and state snapshots; task state is loaded separately. Decide whether replay is required, then implement retention/replay or stop writing a table that grows with every event.
4. **permissions and UpdatePermission currently store a Boolean that is not read by policy, scope checks, or capability issuance.** Do not treat this as a working permission grant. Connect it to a narrow contract or deprecate/remove the API.
5. **RunContract.data_destinations is defined but no code reads or populates it.** Current remote inference instead asks for exact one-time approval per call. Remove the dead field or implement a deliberate consent model; do not assume it stores consent today.
6. **CoreConfig.maximum_replans is initialized but never used.** Retries are bounded by RunContract.max_repairs. Remove the misleading field or route a defined setting through the live contract.
7. **Several ModelProvider methods and roles are future-facing.** create_plan/replan are not the active task loop; speech/vision/embedding roles have no concrete Sage model provider. Keep them only if the interface transition is intentional and document that the UI cannot select these roles.

### 7.3 Dormant operation code and redundant packaged helpers

1. **Action variants/compiler branches exceed the feature manifest.** Native and browser code contains click/type/close/shortcut and other cases, but independent validation blocks them. This is safe as a gate but creates misleading maintenance surface. Delete dormant branches until a complete feature contract lands, or add each only alongside schema, effect classification, approval UX, independent observation/verifier and platform acceptance.
2. **FramedWorkerExecutor is exported but not registered in ExecutionBroker.** Sandbox and privileged helper binaries are copied into Mac and Windows preview packages, but neither is an active execution route: the sandbox refuses, and privileged helper has no signed implementation. Stop packaging them if compatibility does not require them, or label as refusal stubs.
3. **AdapterBridge.context and native/browser context collectors are not called by the ordinary task path.** This may be intentional privacy hardening. If so, document an explicit action that invokes them before expanding context; otherwise remove unused collection code and reduce data surface.
4. **Candidate local-model metadata is not an installed model.** evals/models/qwen3.5-4b-candidate.json has null runtime/conversion/weights/evaluation/signature values and status candidate-not-admitted. Keep it as a planning record, but do not present it as supported offline inference.
5. **The v1 protocol schema and generated Swift v1 bindings are excluded from active build.** They are historical migration artifacts, not runtime dependencies. Retain only for a named compatibility/history need; otherwise remove both after confirming no external consumer depends on the schema.

### 7.4 Do not remove without a migration or design decision

- Migration docs, v1 protocol and preserved migration records may be necessary historical evidence.
- Contracts, journal, audit, rollback and encrypted migration can look elaborate, but protect recovery and uncertain-effect boundaries. Removing them changes security/recovery behavior.
- icon-source.png and icon-source-bg.png differ in use. Current Mac app and Windows build use the background variant, while the other source may serve branding/history; compare references first.
- worker-common is used by both refusal sandbox and privileged helper, so it is not orphaned even though the sandbox has no enabled capability.

## 8. Complete tracked-file inventory

This inventory covers every path returned by git ls-files in the audited checkout. Generated protobuf output is described as generated output rather than hand-maintained logic. Ignored local build directories such as apps/macos/.build and Rust target are build artifacts, not tracked source and are excluded.

### Repository root, CI, and build configuration

| File | Responsibility and assessment |
|---|---|
| .github/workflows/ci.yml | CI runs Rust format/lint/tests and Mac Swift build on macOS; Windows CI checks/tests Rust and builds WinUI. Workflow existence is not evidence it ran for this checkout. |
| .github/workflows/release.yml | Builds unsigned preview artifacts, assembles Mac universal DMG, builds Windows x64 installer, and publishes prerelease on matching tags. It explicitly warns signature/device acceptance remain missing. |
| .gitignore | Excludes Rust/Swift/.NET build output, packages, databases and local secrets. Add Python bytecode/cache rule because one .pyc remains tracked. |
| Cargo.lock | Pins the Rust dependency graph; not Sage feature logic. |
| Cargo.toml | Defines Rust workspace, shared metadata/toolchain compatibility and common async, database, policy, filesystem and crypto dependencies. |
| Makefile | Developer targets for generation, format/check/test/lint/verify/build/run/package/clean. verify would run tests; it was not run here. |
| README.md | Overview/setup/package instructions, but canonical protocol path still says v1 and some claims exceed active tool registry. Update for v2. |
| product.toml | Declares product/runtime metadata but runtime does not parse it. Protocol/socket values are stale v1; cleanup candidate. |
| rust-toolchain.toml | Pins Rust 1.89.0 and format/lint components. |

### macOS application

| File | Responsibility and assessment |
|---|---|
| apps/macos/Info.plist | Bundle identity, display metadata and microphone/speech privacy usage strings; copied during packaging. |
| apps/macos/Package.swift | Builds SwiftUI executable, pins SwiftProtobuf 1.38.1 and excludes generated v1 bindings. Does not declare Sherpa/ONNX wake dependencies. |
| apps/macos/Sage.entitlements | App sandbox/hardened runtime entitlements used by packaging; review with signing changes. |
| apps/macos/Sources/SageMac/AppModel.swift | Mac presentation coordinator: launches/reconnects client, tracks tasks/events, provider settings, voice, approvals/questions, undo, memory/workflows and UserDefaults task metadata. |
| apps/macos/Sources/SageMac/CoreSupervisor.swift | Starts sage-core with bootstrap secret on stdin, locates bundled/development executable, detaches on UI close so tasks can finish. |
| apps/macos/Sources/SageMac/Generated/sage/ipc/v1/sage.pb.swift | Generated old protocol binding; excluded from active target and not part of v2 transport. Historical artifact. |
| apps/macos/Sources/SageMac/Generated/sage/ipc/v2/sage.pb.swift | Generated Swift model for canonical v2 schema. Regenerate from proto/sage/ipc/v2/sage.proto; do not hand-edit. |
| apps/macos/Sources/SageMac/GlobalShortcutController.swift | Global key-event monitor helper; no tracked caller constructs it. Likely unused unlike app-scoped SwiftUI shortcuts. |
| apps/macos/Sources/SageMac/IPCSecretStore.swift | Creates/loads 32-byte IPC key in owner-only Application Support using no-follow open and owner/permission checks. Provider API keys use Keychain. |
| apps/macos/Sources/SageMac/KnowledgeModels.swift | Decodable conversation/message/memory/skill/workflow/schedule models and snake-case snapshot decoder. |
| apps/macos/Sources/SageMac/MainView.swift | Main chat layout, recent sidebar, timeline, composer, folder scope, stop/undo/resume, voice overlay, approval/question UI, skill capture and Settings navigation. |
| apps/macos/Sources/SageMac/MemorySettingsView.swift | Memory toggle/search/edit/delete/create; also workflow, skill review/composition/run and schedule UI. |
| apps/macos/Sources/SageMac/NativeAuthentication.swift | Uses LocalAuthentication/device-owner authentication for sensitive provider credential writes and privileged approvals. |
| apps/macos/Sources/SageMac/OverlayWindowController.swift | Nonactivating floating voice status overlay with phase text/icons and timed hide. |
| apps/macos/Sources/SageMac/PlatformAdapter.swift | AppKit/Accessibility context and signed application preparation, launch, learned value controls, focused text entry and prepared AX activation under typed one-use grants. Coordinate clicks, closing and keyboard shortcuts remain unavailable. |
| apps/macos/Sources/SageMac/NativeControlActivation.swift | Bounded semantic AX lookup, retained window/control/focus identity and document-context digest, expiring one-use activation permits, foreground/hit-test checks, one native press and independent visibility readback. |
| apps/macos/Sources/SageMac/SageApp.swift | SwiftUI entry, dark window, menu bar extra, new chat/voice commands and app lifecycle hookup. |
| apps/macos/Sources/SageMac/SageCoreClient.swift | Unix-socket v2 client: challenge/HMAC, bounded protobuf framing, commands/events, adapter callback and authenticated worker-session check. |
| apps/macos/Sources/SageMac/SageLogo.swift | Loads bundled/development logo and creates small template menu-bar icon; presentation-only. |
| apps/macos/Sources/SageMac/SageTheme.swift | Shared cyan accent, adaptive teal app surfaces, frosted notification/companion material, opaque reduced-transparency fallback and static dot texture. |
| apps/macos/Sources/SageMac/SageNotificationView.swift | Stateless native notification content, phase labels/icons and display duration definitions. |
| apps/macos/Sources/SageMac/SettingsView.swift | Provider/model/endpoint/key, synthetic connection test, wake phrase, permission/storage status, memory and workflow settings. Labels are not device acceptance evidence. |
| apps/macos/Sources/SageMac/VoiceInputController.swift | Apple audio capture/on-device Speech, permission flow, wake phrase and transcript timing/cancel/restart. Input-only; no assistant TTS or ONNX loader. |

### Windows application

| File | Responsibility and assessment |
|---|---|
| apps/windows/Sage.Windows.sln | Visual Studio solution for WinUI application. |
| apps/windows/Sage.Windows/App.xaml | WinUI resources and controls initialization. |
| apps/windows/Sage.Windows/App.xaml.cs | Creates/activates MainWindow; logs unhandled UI exceptions to Debug. |
| apps/windows/Sage.Windows/CoreSupervisor.cs | Starts sibling/development sage-core.exe and writes base64 IPC secret to stdin. |
| apps/windows/Sage.Windows/IpcSecretStore.cs | Creates/loads installation key in Windows Credential Manager via Win32 APIs and clears temporary byte arrays. |
| apps/windows/Sage.Windows/KnowledgeUi.cs | Parses core snapshots and builds UI for memory, skills, workflow composition, schedules and review/run/delete actions. |
| apps/windows/Sage.Windows/MainWindow.xaml | WinUI recent chats, timeline, composer, folder picker, stop/undo/resume/save-skill and Settings layout. |
| apps/windows/Sage.Windows/MainWindow.xaml.cs | Window/task state, event updates, cancel/undo, read folder scope, pin/rename/archive, provider Settings, approval/auth and question dialogs. |
| apps/windows/Sage.Windows/NativeAuthentication.cs | Calls Windows UserConsentVerifier for device authentication. |
| apps/windows/Sage.Windows/PlatformAdapter.cs | Win32/FlaUI UIA3 context, observation and capability-bound app activation; dormant click/type/close/shortcut branches are behind disabled action contracts. |
| apps/windows/Sage.Windows/Sage.Windows.csproj | .NET 8 WinUI self-contained build, dependencies, and build-time C# generation from v2 protobuf. |
| apps/windows/Sage.Windows/SageCoreClient.cs | Current-user named-pipe v2 client with HMAC, frame bounds, commands, event loop and native adapter relay. |
| apps/windows/Sage.Windows/SageTheme.cs | Shared accent and floating-surface brushes backed by App.xaml resources; high-contrast surface fallback. |
| apps/windows/Sage.Windows/app.manifest | Windows compatibility declarations and as-invoker execution level; no blanket administrator request. |

### Rust browser worker

| File | Responsibility and assessment |
|---|---|
| crates/sage-browser-worker/Cargo.toml | Binary/dependency definition for authenticated native messaging relay. |
| crates/sage-browser-worker/src/main.rs | Validates extension against allowed-origin manifest, authenticates to core as browser role, relays bounded browser requests/results and typed grant/target. Active only when installed and paired. |

### Rust core

| File | Responsibility and assessment |
|---|---|
| crates/sage-core/Cargo.toml | Core dependencies: runtime, provider networking, SQLCipher, Cedar, capability filesystem, crypto, serialization and memory reporting. |
| crates/sage-core/src/audit.rs | Verifies hash chain, detects tampering/truncation and checkpoints protected audit state. |
| crates/sage-core/src/authorization.rs | Converts broker facts into Cedar dispatch request and enforces allow/deny invariants independent of model output. |
| crates/sage-core/src/browser_target.rs | Typed browser target identity and validation for tab/window/frame/document/generation/origin/URL. |
| crates/sage-core/src/capability.rs | Issues/revokes exact one-use expiring grants bound to run/action/digest/policy/domain and optional worker session. |
| crates/sage-core/src/compiler.rs | Validates feature manifest, checks adapter availability and selects typed implementation. Some branches are dormant behind validator. |
| crates/sage-core/src/config.rs | Derives data/database/recovery/socket/pipe paths and protected model paths. maximum_replans appears unused. |
| crates/sage-core/src/context.rs | Builds bounded sanitized context from history, memory, preferences, observations and tool descriptors; marks recalled material untrusted. |
| crates/sage-core/src/contracts.rs | Typed run scopes, effects, data labels, prepared action/result/verification contracts and validation. data_destinations appears unused. |
| crates/sage-core/src/domain/action.rs | Typed action/outcome definitions, provenance, proposals, risk/effect/domain helpers and redacted summaries. Broader than active registry. |
| crates/sage-core/src/domain/mod.rs | Domain module declarations and re-exports. |
| crates/sage-core/src/domain/provenance.rs | Trust/provenance classes for user, model, OS, browser, files and other inputs. |
| crates/sage-core/src/domain/task.rs | Task/action graph and state machine, dependencies, statuses, budget, cancellation/recovery and validation. |
| crates/sage-core/src/engine.rs | Main orchestration: storage unlock, submit/continue/pause/cancel, model turns, data-release prompts, approvals/questions, execution, verification, Undo, memory/workflows and scheduler. |
| crates/sage-core/src/error.rs | Typed core error categories and conversions for policy, provider, storage, timeout and recovery failures. |
| crates/sage-core/src/events.rs | Event types/hub for state, model response, approvals, questions, action progress and task completion. |
| crates/sage-core/src/execution/bridge.rs | In-process native/browser adapter bridge, request-response sessions, timeouts and pending request IDs. |
| crates/sage-core/src/execution/files.rs | Handle-based file broker: pinned identity, no-follow traversal, safe reads, staged writes, exclusive creation, hashing and rollback artifacts. |
| crates/sage-core/src/execution/search.rs | Bounded, independently repeatable recursive search over authorized UTF-8 text and filenames. |
| crates/sage-core/src/execution/mod.rs | Executor trait/module exports, broker selection/registration, Native/Browser wiring; worker executor code is exported but not registered. |
| crates/sage-core/src/execution/native.rs | Native core execution of public fetch/file operations and delegation of app actions to native adapter. |
| crates/sage-core/src/execution/worker.rs | Framed worker-process executor and protocol handling. Not registered in active broker. |
| crates/sage-core/src/features.rs | Closed source of tool descriptors, schemas and independent validation. Currently defines 22 feature IDs, with platform-specific availability. |
| crates/sage-core/src/inference.rs | Signed local profile admission, digest checks, memory governor and restricted macOS CPU subprocess. Prototype only. |
| crates/sage-core/src/ipc/auth.rs | Challenge-response HMAC authentication, role-bound proof/session and replay checks. |
| crates/sage-core/src/ipc/codec.rs | Length-prefixed bounded protobuf frame reader/writer and version checks. |
| crates/sage-core/src/ipc/mod.rs | IPC module organization and public exports. |
| crates/sage-core/src/ipc/server.rs | Unix/Windows listeners, role auth, UI command routing, native/browser adapter sessions and event delivery. |
| crates/sage-core/src/journal.rs | Durable encrypted intent/preparation/dispatch/verification state for crash recovery and uncertain effects. |
| crates/sage-core/src/knowledge.rs | Conversation/message/memory APIs, FTS retrieval, validation, summary/working memory, lineage and forgetting. |
| crates/sage-core/src/lib.rs | Public core module surface and exports. |
| crates/sage-core/src/main.rs | CLI/bootstrap, OS secret setup, optional signed model launch, browser secret, provider/core construction and scheduler/IPC startup. |
| crates/sage-core/src/model.rs | Provider contracts, OpenAI-compatible implementation, JSON schema, response parsing, route checks and synthetic connection test. |
| crates/sage-core/src/network.rs | Endpoint parsing, DNS/public-address checks, pinned clients, no proxy/redirect and bounded public fetch. |
| crates/sage-core/src/observation.rs | Fresh post-action observation selection from core or platform/browser adapter; records evidence and provenance. |
| crates/sage-core/src/policy.rs | Risk/effect classification, approval digest and preview using fixed Cedar policy below the model. |
| crates/sage-core/src/redaction.rs | Persistence/context redaction for likely credentials and sensitive text. Not a semantic secret classifier. |
| crates/sage-core/src/resources.rs | Canonical target/root validation, protected internal path exclusions and resource resolution. |
| crates/sage-core/src/secrets.rs | OS secret-store abstraction, protected DB/audit/IPC/browser secrets and zeroizing wrappers. |
| crates/sage-core/src/storage.rs | Deferred/in-memory and encrypted SQLite store, migrations, tasks/events/settings/artifacts/workflows/schedules/audit/knowledge. Some created tables have no active access path. |
| crates/sage-core/src/streaming.rs | Bounded SSE/completion parser and safe answer-prefix extraction. Never authorizes partial calls. |
| crates/sage-core/src/vault.rs | SQLCipher open, key canary, staged encrypted migration and recovery/backup swap. |
| crates/sage-core/src/verification.rs | Binds supported outcomes to actions and verifies fresh deterministic evidence. |
| crates/sage-core/src/workflows.rs | Skill capture/review, fresh workflow instantiation, durable schedules, trigger validation, folder events and claims/recovery. |

### Rust helper crates and protocol

| File | Responsibility and assessment |
|---|---|
| crates/sage-privileged-helper/Cargo.toml | Privileged helper binary dependency definition. |
| crates/sage-privileged-helper/src/main.rs | Validates a single typed allowlisted request, then refuses because no signed implementation is installed. Not a working installer. |
| crates/sage-protocol/Cargo.toml | Prost/build dependency definition for protocol types. |
| crates/sage-protocol/build.rs | Generates Rust protobuf binding from v2 schema during Cargo build. |
| crates/sage-protocol/src/lib.rs | Exports generated v2 types and protocol/frame constants. |
| crates/sage-sandbox-worker/Cargo.toml | Sandbox refusal binary dependency definition. |
| crates/sage-sandbox-worker/src/main.rs | Always refuses until signed VM isolation is qualified; host command execution disabled. |
| crates/sage-worker-common/Cargo.toml | Shared worker framing/type dependency definition. |
| crates/sage-worker-common/src/lib.rs | Bounded request/response framing and common receipt/failure structures used by helper binaries. |
| proto/sage/ipc/v1/sage.proto | Historical v1 IPC schema; not active code-generation input. |
| proto/sage/ipc/v2/sage.proto | Canonical v2 frame, command, event, scope, grant, browser target and adapter schema. |

### Browser extension and policy

| File | Responsibility and assessment |
|---|---|
| integrations/browser/manifest.json | Extension manifest with activeTab, scripting and nativeMessaging permissions; pairs one selected tab through user action. |
| integrations/browser/background.js | Pairing service worker, document identity, stale/replay checks, limited DOM context/observation, same-origin navigation and verified boolean control changes. |
| integrations/browser/background.test.mjs | Node fixtures for stale identity, valid one-use navigation and unsupported/mismatched grant rejection. Tests not run in this audit. |
| policies/dispatch.cedar | Minimal Cedar allow/forbid rules using broker-computed scope, exact approval, prohibited and expired facts. |

### Documentation, evaluations, and assets

| File | Responsibility and assessment |
|---|---|
| docs/architecture.md | Short architecture pointer to current source map, v2 status, threat model and migration/evaluation. |
| docs/current-architecture.md | Best concise source map; correctly says migration is in progress and full process separation is incomplete. |
| docs/model_setup.md | Provider/local prototype setup with no-bundled-model and no-qualification boundaries. |
| docs/provider_development.md | Contract for provider additions and untrusted planning/data-release limits. |
| docs/security.md | Security overview; read alongside implementation and threat model, not as device acceptance proof. |
| docs/troubleshooting.md | Build/protocol/storage/credential/unsupported-action/recovery guidance. |
| docs/v2/architecture.md | Current/target design, ownership, features, context, inference, workflows and research direction. |
| docs/v2/implementation-status.md | Migration status, source/test evidence and required production work. |
| docs/v2/migration-and-evaluation.md | Preserved baseline, migration stages, data transition, evaluations and evidence handling. |
| docs/v2/threat-model.md | Assets, adversaries, controls, authority/recovery invariants and threat-model limits. |
| evals/models/qwen3.5-4b-candidate.json | Candidate local model metadata with null runtime/weights/evaluation/signature; not admitted. |
| evals/release-gates.json | Fixed release gate list; gates are pending in source, not completed acceptance. |
| evals/workflows.json | Fixed 100-case acceptance specification and independent verification requirements; not measured results. |
| assets/icon-source-bg.png | Background logo source used by Mac packaging and Windows resources. |
| assets/icon-source.png | Alternate artwork; Mac logo code has development fallback lookup, so compare references before removal. |
| assets/icon.icns | macOS application icon copied during packaging. |
| assets/icon.ico | Windows icon asset; inspect installer/project references before pruning. |
| assets/wake/LICENSE | License for imported wake-word artifacts; relevant if retained/distributed. |
| assets/wake/MODEL.md | Upstream wake model description; no tracked Sage loader references it. |
| assets/wake/NOTICE.md | Notices for imported model/runtime; obligations matter if assets stay. |
| assets/wake/bpe.model | Imported BPE model; no tracked runtime consumer found. |
| assets/wake/decoder.onnx | Imported wake decoder; no tracked runtime consumer found. |
| assets/wake/encoder.onnx | Imported wake encoder; no tracked runtime consumer found. |
| assets/wake/joiner.onnx | Imported wake joiner; no tracked runtime consumer found. |
| assets/wake/tokens.txt | Imported wake-model token table; no tracked runtime consumer found. |

### Scripts and release helper files

| File | Responsibility and assessment |
|---|---|
| scripts/Sage.iss | Inno Setup recipe that packages published Windows directory and creates shortcuts; unsigned preview. |
| scripts/check-repository.sh | Guards against old Electron files/references and basic credential patterns. Does not ensure architecture prose matches v2. |
| scripts/check-v2-release.py | Validates release gates and source/evidence digests; current gates remain pending. |
| scripts/evaluate-v2-report.py | Evaluates recorded v2 report against fixed spec; not runtime workflow engine. |
| scripts/generate-protocol.sh | Regenerates Swift v2 binding from schema with protoc and pinned Swift plugin. |
| scripts/install-browser-host.py | Registers native messaging host and allowed origin on Mac/Windows for selected extension ID. |
| scripts/package-macos.sh | Builds Mac app/helper binaries, signs ad hoc or configured identity, creates/verifies DMG, optionally notarizes. Not run here. |
| scripts/package-windows.ps1 | Builds Rust and WinUI x64 output, copies helper binaries and invokes Inno Setup. Not run here. |
| scripts/__pycache__/check-v2-release.cpython-312.pyc | Tracked CPython cache artifact; not source logic and recommended for removal. |

## 9. Evidence and limitations of this review

This report describes behavior visible in the checked-out source and configuration on 2026-10-11. The checkout was on main at ee36a78f2b26ec371f6d4e9dcb9335106130e995. The local `origin/main` reference was two commits ahead; those commits were not included in this audit. The inventory and feature status must be refreshed against that newer source before using this document as a description of `origin/main`.

No build, unit test, suite, live provider call, local model launch, browser installation/pairing, macOS Accessibility action, microphone session, Windows device run, installer, signing, notarization, or release gate was exercised for this audit. In particular:

- A source path that returns success in its code is not proof that the real operating system or external provider behaved that way.
- Existing tests and CI definitions are described as source artifacts; they were not executed here.
- Release-gate and implementation-status documents identify pending device, local-model, process-isolation, race/fault-injection, voice, security, and distribution acceptance.
- Static “unused” findings are based on tracked-source/configuration references. Before deleting persistent schema or migration code, check supported upgrade paths and released clients/databases.

## 10. Suggested cleanup order

1. Correct canonical documentation first: README and product metadata should agree with v2 schema, actual pipe/socket paths, enabled feature contracts, and explicit production gaps.
2. Remove tracked Python bytecode and add an ignore rule.
3. Decide whether global shortcut and ONNX wake assets are abandoned. If so, remove source/assets and notices consistently; if not, wire them to an explicit reviewed runtime and test lifecycle.
4. Decide which persistence records are meant for audit/replay. Remove unused tables only through a database migration; implement event replay if required.
5. Remove or complete unused permission API, data_destinations, maximum_replans, provider roles, and latent action branches. Keep every enabled action behind a whole feature contract from schema through independent verification.
6. Stop packaging refusal-only helpers unless distribution compatibility requires them. Keep explicit errors/release gates for missing VM and signed privileged backend.
7. Keep historical v1 protocol and migration material only while there is a named compatibility/history reason; do not leave it as README's canonical contract.

The audit found meaningful simplification opportunities, but the largest “extra” areas are mostly intentional future-security/compatibility scaffolding rather than a second working agent. The immediate user-visible truth is simpler: Sage is a local native shell around an untrusted reasoning provider and a narrow, policy-controlled set of verified actions.
