# Sage redesign implementation status and codebase guide

**Assessment date:** 19 October 2026  
**Source baseline:** current local working tree in `/Users/ivanpadeliya/Desktop/Sage`, including pre-existing edits present during this review.  
**Specification reviewed:** `/Users/ivanpadeliya/.codex/attachments/fd715dd5-43be-4f2d-a511-1a0982bcd2fb/pasted-text-1.txt` (1,005 lines, sections 1–14).  
**Platform scope:** macOS only. Windows implementation and packaging were removed after the specification was written, following the later macOS-only direction.

This document answers two questions: which parts of the redesign specification have code behind them, and what the current codebase does. It compares the specification with the current local source, not with an older commit or remote branch. The specification's “Current implementation” paragraphs describe an earlier snapshot and are not all current.

## Executive assessment

Sage has a substantial constrained desktop-agent implementation: a Rust broker, authenticated macOS client connection, task/action journal, per-action policy and grants, independent verification, local file operations, selected macOS Accessibility actions, a paired Chrome extension, explicit screen context with optional local OCR, voice and focused-field dictation, local memory/history, reviewed routines, schedules, setup, and experimental device/model subsystems.

That is still a small, controlled subset of the specification's intended general assistant. The most advanced areas—general visual understanding, arbitrary native/browser automation, full document editing, safe shell/code execution, automatically generalized skills, proactive behavior, Reality Fork, a product-ready local model, and integrated cross-device execution—are absent or experimental. The local Qwen runtime code does **not** mean Sage currently has a usable local reasoning model.

The specification has 73 numbered feature/phase subsections. None is complete at the full breadth described there; many have a real but deliberately narrower source path. The current [release-gate file](../evals/release-gates.json) lists **22 pending gates out of 22**, so source presence and component tests should not be read as full product or release acceptance.

The current model-callable registry contains **24 typed actions**. This is considerably broader than the specification's older seven-action description, but it is not universal computer control. A registry entry is still subject to current platform, adapter, policy, scope, approval, and fresh verification checks.

### Status labels used below

- **Implemented subset** — an integrated source path exists for the bounded behavior described; the broader specification or live acceptance remains open.
- **Partial** — some direct behavior exists, but important parts of the stated requirement are missing.
- **Foundation only** — types, protocols, algorithms, or prototype code exist, but the requested end-to-end product feature is not integrated or qualified.
- **Not implemented** — no supported product path exists in the current source.
- **Scope changed** — the specification asks for more than the active macOS-only scope; Windows is intentionally not being implemented.

“Implemented subset” describes source behavior, not universal compatibility or release qualification. Evidence layers such as source inspection, unit tests, a build, live provider use, Accessibility permission, browser acceptance, signed distribution, and real task quality remain separate.

## Specification-by-specification status

### 2. Core architecture and execution system

| Spec | Status | What exists and what remains |
|---|---|---|
| 2.1 Core engine redesign | Partial | `sage-core` has distinct modules for tasks, context, policy, execution, observation, storage, workflows, and device/model work. Most broker responsibilities remain in one Core process; the proposed full subsystem isolation and complete runtime reorganization are not finished. |
| 2.2 Unified action/capability registry | Implemented subset | A closed schema registry advertises 24 current actions with executor/effect/verifier metadata and checks them again in the compiler. It does not expose every capability in the spec; absent operations stay unavailable even if an enum, adapter method, or prototype exists. |
| 2.3 Multi-step planning | Partial, substantial core | Ordinary plans can contain up to 32 actions with validated dependencies. The scheduler can overlap compatible reads and keeps mutations/approval-gated actions serial. Conditional plans, general outcome reasoning, all example document workflows, and full repair options are not complete. |
| 2.4 Model orchestration | Partial | Users can select a saved OpenAI Responses-compatible connection or a startup provider; each external turn requires approval for the exact payload and destination. There is no cost/latency/privacy-aware routing or silent fallback. First-party local generation is not selected by product startup. |
| 2.5 Native execution and isolation | Partial | Authenticated IPC, one-use grants, a browser relay, a sandboxed document parser, and a separately packaged inference worker exist. The ordinary Core is not split into independent security services; general shell/VM/privileged execution is unavailable, and local inference isolation is not release-qualified. |

### 3. Desktop interface and human interaction

| Spec | Status | What exists and what remains |
|---|---|---|
| 3.1 Global keyboard shortcut | Implemented subset | The macOS app registers global shortcuts with fallback/conflict handling and routes activation into the same task model. Installed-app, background, and real cross-application acceptance remain distinct from source/build checks. |
| 3.2 “Hey Sage” wake phrase | Partial | Optional, off-by-default macOS wake listening uses Apple's Speech facilities and requests on-device recognition; voice requests follow the ordinary task path. Noise, power, false activation, device variation, and broad voice acceptance are not established. Historical evidence refers to older ONNX wake assets, but no such assets or ONNX wake dependency are present in the current checkout. |
| 3.3 Floating companion | Implemented subset | A nonactivating companion accepts text/voice input and can show selected-task progress and Stop. It is not yet the complete always-available contextual assistant with suggestions and all task views described in the spec. |
| 3.4 Universal voice dictation | Partial, substantial source | A global dictation shortcut and optional field microphone use local speech recognition and a bounded Accessibility focus binding; insertion rechecks field identity, content, selection, and focus. Unsupported/protected fields are excluded. Live microphone and real-app insertion acceptance remain open, so “universal” is too broad. |
| 3.5 Spoken responses | Implemented subset | macOS speech output supports voice preferences, sentence streaming, and stopping speech. This does not establish natural conversational turn-taking, interruption quality, device coverage, or speech quality across environments. |
| 3.6 Guide/Assist/Autonomous modes | Partial | Core owns the selected mode; Guide filters to read-only tools plus user questions. Assist and Autonomous keep the same scope, approvals, policy, and verification; Autonomous changes request framing rather than adding broad delegated-goal capability. |
| 3.7 Human-in-control operation | Partial | Stop/Hold/correction paths, task visibility, bounded read concurrency, foreground ownership for Sage's native mutations, and effect-conflict fencing exist. A general desktop ownership window that detects user input and pauses/resumes all shared mouse/keyboard activity is not implemented. |

### 4. Screen awareness, context, and visual interaction

| Spec | Status | What exists and what remains |
|---|---|---|
| 4.1 Native screen/app understanding | Partial | Foreground context is requested only for explicit references. macOS can return bounded Accessibility controls and selected/current-resource context; Chrome can return bounded paired-page observations. There is no continuous, cross-platform environment snapshot. |
| 4.2 Visual perception engine | Partial, narrow | An opt-in macOS path captures one eligible foreground window and runs local OCR. There is no general visual detector, multimodal screen model, unlabeled-icon interpretation, canvas understanding, or visual fallback for arbitrary apps. |
| 4.3 Unified environment representation | Foundation/partial | `world_model.rs` stores bounded, typed, source-bound observations and candidate capabilities for constrained Mac/browser cases. It is not the continuously maintained screen/OS/browser/files/device environment graph described in the spec. |
| 4.4 Semantic element grounding | Partial | Native and DOM actions bind exact accessible role/label targets and refresh their identity before dispatch. Limited ancestry/fingerprint data supports learned controls. General visual, spatial, cursor, and cross-application grounding is absent. |
| 4.5 Highlighting and pointing | Implemented subset | A short-lived overlay can highlight one uniquely matched visible native Accessibility or paired-page control and recheck it while shown. It does not draw the full annotation set or navigate/scroll to arbitrary offscreen targets. |
| 4.6 PDF/document understanding | Partial, with scanned-PDF OCR | A bounded worker extracts embedded PDF/Office text; a sandboxed local Vision helper OCRs PDF pages with no embedded text and returns normalized page regions. Reads and folder-search matches preserve those locations. Formula/math structure, figures/charts, rich document structure, OCR accuracy qualification, and source-region highlighting/navigation in arbitrary viewers remain open. |
| 4.7 Search across workspace | Partial | Sage has bounded filename/text/PDF/Office search in one authorized folder and local conversation/memory retrieval. It does not index every open application, all local files, screen history, and app content into one permission-aware workspace search. |
| 4.8 Contextual recall | Partial | Bounded conversation context, selected memories, and fresh explicit current-page/screen references can support some “this/that” requests. There is no broad recent-activity/document navigation history across applications. |

### 5. Computer control and application automation

| Spec | Status | What exists and what remains |
|---|---|---|
| 5.1 Complete native UI automation | Partial | Sage can open a signed app, activate a prepared button/menu/tab with a visibility result, set a checkbox/switch, type into a supported focused field, and set a reversibly learned slider/toggle. General coordinates, arbitrary keyboard shortcuts, native scrolling, broad window manipulation, and complete live acceptance are absent. |
| 5.2 Complete browser automation | Partial | A user pairs one Chrome tab; supported operations include same-origin navigation/link following, bounded scroll, selected control changes, safe text entry, native dropdown selection, and prepared activation with fresh readback. Form submission, upload/download, arbitrary tabs/selectors, and broad page automation are not available. Live Chrome acceptance is a release gate. |
| 5.3 Filesystem management | Implemented subset | Scoped bounded read/list/search/write/create/copy/compare/move/delete operations exist, with prepared file identity checks and guarded Undo for supported changes. This is not a general file organizer or complete metadata-preserving filesystem manager. |
| 5.4 Structured document creation/editing | Partial, narrow | Sage can write bounded text files, bind verified earlier read/fetch text into a later file, and stream-copy files. It does not edit Word/Excel/PowerPoint structures while preserving formatting, formulas, tables, or unrelated content. |
| 5.5 Safe code/command execution | Not implemented | General shell and model-generated code execution are not enabled. Refusal/fail-closed paths exist; the current worker sandboxes are for narrow document/model tasks, not an authorized project shell. |
| 5.6 Generalized workflow execution | Partial | Typed action graphs, semantic selectors, reviewed routines, current-target preparation, and verification are shared across supported actions. The universal API/accessibility/visual discovery mechanism for unfamiliar applications does not exist. |

### 6. Memory, learning, and skills

| Spec | Status | What exists and what remains |
|---|---|---|
| 6.1 Advanced memory architecture | Partial | Local conversations, bounded summaries/working memory, finite preferences, FTS retrieval, and task-owned artifacts exist. There is no general embedding/vector memory architecture or complete unified episodic/semantic/procedural system. |
| 6.2 Behavioral learning | Partial | An opt-in narrow learning path can use distinct independently requested, successful, verified low-risk examples and exact normalized request matching. It does not infer broad habits or contextual preferences from general behavior. |
| 6.3 Automatic skill discovery | Partial | Core can capture/review eligible action graphs and learn narrow repeated routines. Result-bound literal file content can be parameterized for a limited case. It does not infer arbitrary variables, conditions, essential steps, or transferable procedures. |
| 6.4 Skill evolution | Not implemented | No measured search over alternative procedures, automatic performance-based replacement, version comparison, or validated skill rollback system is present. |
| 6.5 Universal discovery/use engine | Foundation only | The world-model and reversible probe path can inspect bounded visible semantic controls and learn exact slider/toggle primitives. It does not explore unfamiliar apps/sites/APIs/devices generally or build a reusable universal capability graph. |
| 6.6 Capability/environment memory | Partial | Some app/browser facts are bound to signed app identity, origin, document/interface fingerprint, time, and freshness. Broad application-version-aware, document, API, and physical-device capability memory is missing. |
| 6.7 Reviewable knowledge and skills | Partial | Settings expose memory/workflow controls; reviewed controller drafts and routine/skill review exist. The full user-facing inspector/editor for every learned preference, capability, skill version, and provenance record is incomplete. |

### 7. Autonomous intelligence and task management

| Spec | Status | What exists and what remains |
|---|---|---|
| 7.1 Goal-based autonomous execution | Partial | The general task runner handles bounded action graphs; a typed goal builder/run path covers a narrow set of exact reversible learned app controls. Open-ended goal decomposition, success criteria, and autonomous recovery are not complete. |
| 7.2 Specialist agents | Foundation only | Separate document and inference workers perform narrow isolated jobs. They are not collaborative planner/retrieval/grounding/execution specialist agents. Goal-coordinator contracts exist, but model-created delegation and live specialist execution are not integrated. |
| 7.3 Resource-aware scheduling | Partial | Core has bounded concurrent reads, resource/effect ownership, blocking lanes, host memory/CPU snapshots, and local model memory admission. Independent contract-scoped file reads now use a per-wave host-memory sample to select a two- or four-read limit, retaining two slots for progress if an observation stalls. It does not schedule all workloads by priorities, GPU/CPU/memory pressure, device capacity, and immediate-user responsiveness. |
| 7.4 Background tasks and monitoring | Partial | Durable schedules support bounded time/interval/folder/condition triggers with explicit scopes, expiry, and run limits. Full event monitoring, notifications, sleep/lock behavior, and release acceptance remain open. |
| 7.5 Proactive assistance | Not implemented | No general always-on activity interpretation or unsolicited recurring-error suggestions are enabled. Schedules and task-context suggestions are not equivalent to proactive assistance. |
| 7.6 Reality Fork | Not implemented | There is no isolated clone/simulation that tests alternative UI or code-change sequences before committing them. Atomic file staging and rollback records are safety mechanisms, not a reality-fork environment. |

### 8. Predictive environments and device intelligence

| Spec | Status | What exists and what remains |
|---|---|---|
| 8.1 Predictive environment engine | Not implemented | No activity-based prediction or predefined/learned multi-device environment configuration is available. A bounded UI world model is not this feature. |
| 8.2 Universal device discovery | Partial, narrow | Sage has signed private-LAN peer discovery and bounded read-only UPnP-AV renderer/media metadata observations. Discovery does not grant control; universal device protocols, capability execution, Matter, and physical-device qualification are absent. |
| 8.3 Distributed Sage control plane | Foundation only | `sage-peer` and Core contain QR identity pairing, encrypted channels, leases, discovery, and bounded compute/task contracts. A complete live multi-device capability control plane is not integrated. |
| 8.4 Cross-device handoff | Foundation only | Durable task checkpoint, owner-generation, inbox/outbox and encrypted framing contracts exist. Product-level transfer, destination resource reauthorization, and resume are still open. |
| 8.5 Temporary device/resource leasing | Foundation only | Signed task/resource/expiry/quota lease primitives and bounded in-process peer compute samples exist. No production CPU/GPU/memory device leasing or general remote execution path is integrated. |

### 9. Performance and low-level runtime

| Spec | Status | What exists and what remains |
|---|---|---|
| 9.1 RAM/VRAM management | Partial | Host memory/CPU snapshots and bounded admission exist for document and candidate inference work. Scoped file-read concurrency also adapts to available host memory. There is no single live memory budget for models, OCR, documents, context, GPU memory, and all tasks. |
| 9.2 Local model runtime | Foundation only | Sage has a substantial optional Qwen3.5 tokenizer/decoder, package verification, constrained generation, worker protocol, and CPU/Metal kernels. No checkpoint is loaded/admitted, default startup selects no local model, and quality/device/product integration are open. |
| 9.3 CPU/GPU scheduling | Partial/foundation | First-party scalar, AArch64 NEON, x86 AVX2-source, and limited Metal Q4 kernels exist with synthetic measurements. Broad workload scheduling and full model GPU inference are absent; some hardware routes lack hardware acceptance. |
| 9.4 Caching/incremental processing | Partial | Bounded document extraction reuse, signature-validation caching, bounded history/context, and some incremental audits exist. Embedding, general result, screen, and full model artifact caches are not complete. |
| 9.5 First-party runtime development | Partial | Sage owns parts of inference math, tokenizer, kernels, package/protocol boundaries, storage and scheduling. This is not a completed replacement of infrastructure, and much of the inference work is evaluation-only. |
| 9.6 End-to-end latency optimization | Partial | Component timings include browser launch/signature and identity lookup. The read-only `task_latency_report` now derives persisted stage durations for task start, first model response, plan generation, approval wait, adapter dispatch, observation, and verified outcome. Browser tab verification batches role/children and selected-state Accessibility reads to reduce IPC round trips, with bounded single-attribute fallbacks. User activation, context acquisition, target grounding, and native UI rendering are not measured in that report, so a complete user-activation-to-rendered-result path is not established. |

### 10. Security, permissions, and reliability

| Spec | Status | What exists and what remains |
|---|---|---|
| 10.1 Adaptive permissions | Implemented subset | Run scopes, exact action previews/approval, per-action expiring one-use grants, target/session binding, OS permission checks, and adapter negotiation protect the current action set. They do not cover absent device, shell, broad UI, or structured submission capabilities. |
| 10.2 Privacy-aware context | Partial, substantial | Screen OCR is explicit and off by default; app exclusions suppress relevant context; remote turns require exact payload/destination approval; local data uses SQLCipher with private local file keys. Full retention/backup/forget consistency and every future context source are not finished. |
| 10.3 Independent verification | Implemented subset | Current file, app, browser, and question actions bind expected outcomes and use fresh operation-specific observation. This does not establish external transactions or verification for operations not supported by the registry. |
| 10.4 Undo/recovery | Partial, substantial core | Journaled cancellation, interruption, reconciliation, known-no-effect repair, guarded file rollback/Undo, and uncertain outcomes exist. Not every effect is re-observable or reversible; native/browser external effects may require user review. |
| 10.5 Untrusted content/prompt injection | Implemented baseline, broader evaluation partial | Model output is schema-validated and has no authority; files/pages/OCR/memory are treated as untrusted data; policy and capability issuance stay in Core. Full adversarial robustness across all future connectors and real-world attack testing is not established. |
| 10.6 Failure handling | Partial, substantial core | Durable request idempotency, Stop/Hold, bounded workers, cancellation generations, journaling, stale-target checks, late-receipt reconciliation, restart recovery, and uncertain state exist. Final OS-effect settlement and crash/browser/native acceptance remain open. |

### 11. Frontend, usability, and product experience

| Spec | Status | What exists and what remains |
|---|---|---|
| 11.1 macOS and Windows clients | Scope changed | The active app is macOS SwiftUI/AppKit. Windows clients, packaging, CI, and runtime branches were removed under the later macOS-only instruction; no Windows implementation is being pursued. |
| 11.2 Contextual UI | Partial | Main chat/history, task progress, notifications, menus, companion, setup, approvals and settings exist. There is no complete automatically adapting task-graph/complex-autonomy presentation. |
| 11.3 Task visibility/control | Implemented subset | The UI presents task and action states, timeline events, approval/questions, Stop, Resume/Retry, partial and uncertain states. Full installed-client and end-to-end qualification remains gated. |
| 11.4 Onboarding/capability setup | Implemented subset | Guided setup covers model, voice, Accessibility/app, browser observations, and selected-folder checks with bounded freshness/cancellation. It cannot make unavailable features operational or grant permissions silently. |
| 11.5 Packaging/distribution | Partial | macOS build/package/signature checks and worker packaging exist. Signed release identity, notarization/update/reproducibility/uninstall lifecycle and distribution acceptance are not complete; the release gate is pending. |

### 12. Testing, benchmarking, validation, and cleanup

| Spec | Status | What exists and what remains |
|---|---|---|
| 12.1 Feature-level testing | Partial | The repository contains substantial Rust/Swift/JS unit and contract tests plus focused smoke scripts. Coverage is not complete for every registered action, permission state, supported app/site, and OS race. |
| 12.2 End-to-end desktop testing | Partial | Evidence records include packaged Core/file/document flows and some native UI inspection. Live Chrome action, permission-enabled native control/dictation, unfamiliar-app coverage, and broad installed workflows remain pending. |
| 12.3 Performance benchmarks | Partial | Component and synthetic kernel measurements exist. They are not end-to-end product latency or cross-device memory/CPU/GPU acceptance. |
| 12.4 Generalization evaluation | Not implemented | No benchmark suite establishes task success on held-out unfamiliar applications or transfers learned behavior across them. |
| 12.5 Security/recovery testing | Partial | Protocol fixtures, worker denial probes, file races, cancellation, target replacement, and recovery tests exist. Comprehensive adversarial and real-OS crash/effect validation remains open. |
| 12.6 Source cleanup/consolidation | Partial | Windows implementation was removed, active architecture docs consolidated, repository guards added, and many stale paths retired. Historical records/assets and broader module consolidation remain; cleanup must retain compatibility and migration evidence. |

### 13. Recommended development phases

| Phase | Status | Assessment |
|---|---|---|
| 13.1 Stabilize existing core | Partial | The authority path, task journal, cancellation, file effects, setup, and storage have advanced substantially, but all 22 release gates remain pending. |
| 13.2 Interactive desktop companion | Partial | macOS shortcut, companion, local voice, speech output, field dictation, explicit context, and highlighting have source implementations. General visual perception and live interaction acceptance remain open. |
| 13.3 General-purpose computer use | Partial | Several narrow native/browser/file actions work through a common authority flow; broad native/browser control and safe code execution are not present. |
| 13.4 Memory, skills, autonomy | Partial/foundation | Bounded memory, reviewed workflows, schedules, a limited goal builder, and learning exist; general skill induction/evolution and autonomous goal reasoning do not. |
| 13.5 Application/environment discovery | Foundation only | World-model evidence and exact reversible control experiments exist, not universal discovery or evaluated generalization. |
| 13.6 Predictive/distributed intelligence | Foundation only | Peer protocols, discovery and local inference components exist; production cross-device handoff, resource use, predictive environments, and Reality Fork do not. |

### 14. Architectural principle

The supported action routes follow the intended chain: user intent → scoped context → typed proposal → resource preparation → policy/approval → one-use grant → execution → fresh observation → verification → durable task state. This is a real architectural strength in the current constrained feature set. The system is not yet a domain-independent assistant that can discover and operate arbitrary environments, and code for a proposal or protocol is not evidence that the corresponding capability is active.

## What current code does

### The ordinary request path

1. `Sage.app` presents the native UI and supervises the Rust Core process. The app and Core communicate over authenticated, versioned protobuf IPC.
2. The UI submits a typed request with a conversation identity and only the selected resource scopes. Core validates and durably accepts it, then creates a bounded run contract.
3. A small local intent compiler handles supported literal commands without model inference. Otherwise Core prepares bounded, redacted context and uses the explicitly selected provider. With model use disabled/unconfigured, unsupported semantic tasks cannot be answered by a local Qwen model.
4. Core validates the returned answer/action graph against the current closed feature registry. It resolves files/apps/browser documents, binds expected outcomes, checks mode/scope/policy, requests any required approval, and rechecks state before dispatch.
5. The capability broker issues one-use authority for the exact executor/resource. Core journals dispatch before execution.
6. An operation-specific observer gathers fresh evidence. The verifier accepts only the expected postcondition. Results, tool artifacts, events, and audit state are committed; the next ready graph step or planning turn receives verified results.
7. Known no-effect failures may enter a bounded repair path. If an operation may have happened but evidence is missing or stale, the task becomes partial/uncertain and dependent actions stop. Recovery re-observes only outcomes for which an independent check exists; it does not blindly repeat external effects.

For visual diagrams of this route and the individual app, browser, screen, file, voice, and recovery paths, see [SAGE_WORKFLOW_GUIDE.md](SAGE_WORKFLOW_GUIDE.md).

### Current model-callable action registry

The exact source of truth is [`features.rs`](../crates/sage-core/src/features.rs). The following are registered action types; actual availability depends on adapter readiness, macOS, interaction mode, scope, and target.

| Group | Registered actions | Main bound/result |
|---|---|---|
| Files and public data | `read_file`, `list_directory`, `search_files`, `write_file`, `copy_file`, `compare_files`, `move_file`, `delete_file`, `create_folder`, `fetch_public` | Bounded paths/bytes/results; pinned file identities; exact content hashes, directory/search evidence, source/destination checks, and guarded delete Undo. Public fetch is constrained HTTPS with a 1 MiB ceiling; it does not submit credentials. |
| macOS apps | `open_application`, `open_browser_tab`, `activate_application_control`, `type_text`, `set_application_toggle`, `set_application_control` | Signed app identity; app activation; one prepared semantic control and expected visibility change; exact approved focused-field text; Boolean checkbox/switch; or an exact reversibly learned slider/toggle. No arbitrary coordinates or general keyboard/window control. |
| Paired browser | `navigate_url`, `follow_browser_link`, `scroll_browser_page`, `activate_browser_control`, `set_browser_control`, `fill_browser_field`, `select_browser_option` | One active paired Chrome document; same-origin and semantic target constraints; fresh URL, scroll, value, field digest, selected-option digest, or visibility readback. No general form submission, upload, or download. |
| User interaction | `ask_user` | An authenticated UI answer to a journaled question; does not issue an operating-system or browser grant. |

A separate Mac UI path also exposes selected workflows not listed as ordinary model tools: guided setup checks, model connection settings, local history/memory controls, workflow/routine review, a typed goal builder for a narrow reversible-control subset, file stream copy, and QR peer pairing/discovery. Each feature negotiates specific protocol capabilities and retains its own limits; their presence does not make them general agent abilities.

## What the repository's major code areas do

### macOS application — `apps/macos`

| Files | Role |
|---|---|
| `SageApp.swift`, `MainView.swift`, `AppModel.swift` | App/window/menu lifecycle, chat and history, task submission, progress, approvals/questions, and UI state. The companion and File-menu entry points route through `AppModel`. |
| `CoreSupervisor.swift`, `SageCoreClient.swift`, `NativeAuthentication.swift`, `OrderedFrameWriter.swift`, `AdapterOperations.swift` | Start/reconnect Core, authenticate native IPC, serialize frames, send typed commands, and serve Core's narrowly defined native adapter requests. |
| `PlatformAdapter.swift`, `SignedApplicationIdentity.swift`, `SignedBundleValidationCache.swift` | macOS Accessibility observations/actions, signed bundle/process identity, launch, browser-tab opening, and target checks. They do not expose arbitrary mouse/keyboard control. |
| `NativeControlActivation.swift`, `NativeTextEntryPreparation.swift`, `AccessibilityDictationTarget.swift`, `DictationField*.swift` | Short-lived target bindings for native control activation, focused field insertion, and optional field-microphone placement/eligibility. |
| `ScreenTextOCR.swift`, `ScreenObservationExclusionPolicy.swift` | Explicit opt-in local OCR for one eligible foreground window and per-app observation exclusions. |
| `VoiceInputController.swift`, `LocalWakeWordDetector.swift`, `VoiceReflex.swift`, `SpeechOutputController.swift`, `ResponseSentenceBuffer.swift` | Local-first macOS speech input/wake path, Stop/Hold/correction recognition, spoken replies, and sentence-boundary streaming. |
| `CompanionOverlayController.swift`, `OverlayWindowController.swift`, `GlobalShortcutController.swift`, `SageMenuBarPanel.swift`, `SageNotificationView.swift` | Floating/notification surfaces, global activation, and bounded menu-bar workflows such as discovery and control review. |
| `SetupView.swift`, `SetupCoordinator.swift`, `SetupCheckState.swift`, `SetupSubmissionOutbox.swift`, `AccessibilityPermissionRequest.swift` | First-run/settings checks, cancellation/freshness, permission request state, and replay-safe setup submission handling. |
| `ModelConnectionsSettings.swift`, `MemorySettingsView.swift`, `SettingsView.swift`, `ProtectedHistoryAccess.swift` | Provider selection, memory/history and permission preferences, screen context controls, interaction modes, and protected local history loading. |
| `GoalBuilderView.swift`, `ControllerReviewView.swift`, `FileStreamCopyView.swift`, `PeerQRScanner.swift` | Narrow goal/controller review, file stream-copy UI, and QR device-pairing surface. |
| `TaskPresentation.swift`, `TaskTimelineCache.swift`, `PresentationRefreshCoordinator.swift`, `SageClientError.swift` | Render and refresh task/status/timeline projections and user-visible errors. `Generated/` contains protocol bindings, not independent product logic. |

### Rust `sage-core` — central task broker

Most policy and task authority currently resides in this one process. `src/lib.rs` forbids unsafe Rust in Core and exports the main modules.

| Module family | Main files | What it owns |
|---|---|---|
| Process startup/configuration | `main.rs`, `config.rs`, `development_profile.rs` | Core startup, directories, IPC secret/bootstrap, explicit provider startup selection, scheduler start, and development profile checks. Default product startup does not select a local Qwen model. |
| IPC and native protocol | `ipc/{auth,codec,dispatch,server,writer}.rs`, `commands.rs`, `events.rs`, `proto/sage/ipc/v2/sage.proto` | Client/browser roles, challenge/session authentication, ordered bounded frames, negotiated capabilities, request dispatch, and typed responses/events. |
| Tasks and truth | `engine.rs`, `domain/{action,task,completion,provenance}.rs`, `transitions.rs`, `finalization.rs`, `reconciliation.rs`, `runtime.rs`, `receipts.rs` | Request acceptance, action graphs, status transitions, ownership/cancellation, verified/partial/answered/uncertain outcomes, corrections, receipt projection, and deterministic finalization. |
| Planning and feature discovery | `intent.rs`, `model.rs`, `openai_provider.rs`, `model_configuration.rs`, `qwen_prompt.rs`, `features.rs`, `compiler.rs`, `setup.rs` | Bounded local command parsing; provider traits/config; OpenAI Responses connection; action schemas; tool descriptors; model-response validation; and setup check paths. |
| Scope and authority | `contracts.rs`, `resources.rs`, `preparation.rs`, `policy.rs`, `authorization.rs`, `capability.rs`, `application_target.rs`, `browser_target.rs`, `effect_ownership.rs` | Run scope/expiry/budgets, canonical resource and target resolution, risk decisions, exact approvals, one-use grants, signed app/browser identity, and per-resource/foreground conflict fencing. |
| Execution and evidence | `execution/{native,files,directory,search,io,bridge}.rs`, `network.rs`, `observation.rs`, `verification.rs`, `document_worker_process.rs` | Bounded local file/network operations, platform/browser adapter dispatch, document-worker launch, receipts, independent observation, and typed expected-result verification. |
| Context, persistence, and privacy | `context.rs`, `knowledge.rs`, `storage.rs`, `vault.rs`, `secrets.rs`, `file_secret_store.rs`, `redaction.rs`, `document_cache.rs`, `plan_bindings.rs`, `journal.rs`, `audit.rs` | SQLCipher task/history/artifact storage; local file-based secrets/keys; context and memory selection; redaction/data labels; bounded extraction cache; verified-result-to-file-content bindings; and durable effect/audit records. |
| Workflows and learning | `workflows.rs`, `learning.rs`, `procedure_stream.rs`, `agency.rs`, `goal_coordinator.rs`, `scheduling.rs`, `undo.rs`, `interaction_mode.rs` | Durable schedules, reviewed routines/controllers, constrained procedure/stream contracts, goal-coordination contracts, bounded task scheduling, mode restrictions, and guarded supported file rollback. Many generalized workflow/delegation features remain partial or not integrated. |
| Environment and peer features | `world_model.rs`, `peer_compute.rs`, `peer_discovery.rs`, `peer_identity.rs`, `task_handoff.rs` | Bounded learned app/browser facts and reversible probe evidence, peer identity/discovery, limited compute adapters, and task checkpoint/handoff contracts. These do not amount to a general device control plane. |
| Local inference adapters | `inference_worker_process.rs`, optional `inference_worker_provider.rs`, `inference_lane.rs`, `qwen35_loader.rs`, `qwen_prompt.rs` | Restricted helper supervision and optional feature-gated candidate loading/generation adapters. The default product build and provider selection do not use an admitted local model. |

### Other Rust workspace crates

| Crate | What its code does | Product boundary today |
|---|---|---|
| `sage-protocol` | Shared protocol/build support for generated Rust and Swift protobuf bindings. | Defines wire contracts, not user-visible authority by itself. |
| `sage-browser-worker` | Chrome native-messaging host and authenticated relay between extension and Core. | Relays only negotiated bounded browser operations; does not become the policy owner. |
| `sage-document-worker`, `SageDocumentOCR`, `SagePDFOCRWorker` | Separate bounded PDF/Office extraction and macOS PDF OCR helpers. | Embedded text and scanned-page OCR are local; OCR output is untrusted, page bounded, and location tagged. Figures/charts, formula structure, and viewer navigation/highlighting are not provided. |
| `sage-worker-fd` | Bounded read-only regular-file descriptor handoff to a child worker. | Restricts which file handles are inherited; not a general worker sandbox. |
| `sage-inference-protocol` | Closed versioned Core/worker messages for package verification/load/generation. | Protocol carries no general host authority; generation is feature-gated. |
| `sage-inference-worker` | Separate inference worker executable and restricted request handling. | No admitted checkpoint/default provider; model-load/generation capabilities are opt-in. |
| `sage-model-package` | Verifies pinned signed model package manifests and artifact identity. | No production trust root/package selected in default startup. |
| `sage-qwen-tokenizer` | Sage-owned tokenizer for a pinned Qwen vocabulary/layout. | Evaluation runtime component, not an independent chat model. |
| `sage-inference-math` | Scalar reference tensor math, bounded KV/recurrent inference state, and conversion helpers. | Numerical foundation; not a complete provider by itself. |
| `sage-kernels` | Validated architecture-specific CPU kernels, including measured ARM SIMD and limited x86 routes. | Evaluation/performance components; hardware coverage varies. |
| `sage-metal` | Narrow first-party Metal compute boundary for bounded inference kernels. | Limited Q4 operations, not a full GPU runtime. |
| `sage-qwen35-runtime` | Qwen3.5 text/vision execution, candidate loading, and inference memory checks. | Optional evaluation infrastructure; no product-admitted checkpoint or quality qualification. |
| `sage-constrained-generation` | Constrains local generation to bounded JSON/schema prefixes and previews. | Only used through optional local inference integration. |
| `sage-host-memory` | Low-overhead macOS host memory/CPU snapshots. | Supplies measurements; does not own a global workload scheduler. |
| `sage-peer` | Pairing transcripts, identity and confirmation, encrypted frames, replay controls, leases, and task-transfer/compute message primitives. | Many primitives have local tests; physical LAN and product execution/handoff remain open. |
| `sage-upnp-av` | Bounded passive UPnP-AV renderer discovery and description parsing. | Produces untrusted read-only device candidates; no playback/device mutation control. |

### Browser, protocol, and supporting repository content

- `integrations/browser/manifest.json` and `background.js` implement the Chrome extension side of pairing, page identity, bounded DOM operations, and readback. `background.test.mjs` and fixture pages exercise extension contracts; they do not prove a user's installed Chrome/native-messaging setup.
- `proto/sage/ipc/v2/sage.proto` is the cross-language command/event contract. Swift generated code is under `apps/macos/Sources/SageMac/Generated/`; Rust bindings/build setup are in `sage-protocol`/Core.
- `scripts/` contains macOS packaging, repository-scope checks, source/native smoke checks, setup/permission/voice/browser probes, and benchmark helpers. A script is evidence only for the specific contract it executes.
- `evals/evidence/` stores dated verification records, logs, manifests, hashes, and measurements. `evals/release-gates.json` currently has 22 pending release gates, including native macOS, live browser, model, recovery, memory/privacy, performance, signed distribution, update trust, and supply chain.
- Historical audit/evidence files mention ONNX wake assets from an earlier checkout. No `assets/wake/` directory or active ONNX wake dependency is present in this checkout; the current detector uses Apple's on-device Speech API.
- `docs/architecture.md` is the canonical current architecture map. `docs/v3/implementation-ledger.md` records changes/evidence and the remaining qualification. `docs/SAGE_CODEBASE_FUNCTIONALITY_AND_FILE_AUDIT.md` is an older 11 October historical snapshot; do not use it as today's implementation inventory.

## How much is usable now?

The most concrete source-backed surface is the constrained Mac task loop plus the 24 registered operations and adjacent native UI paths. Useful real slices include local file reading/search/mutation, exact browser/app launch, limited prepared Accessibility and paired-page interactions, explicit screen text/OCR, speech input/output, focused-field dictation, local history, reviewed routines, and bounded schedules.

The system still cannot satisfy the redesign's end goal of general-purpose visual desktop control, arbitrary document editing, safe project-shell execution, universal application discovery, proactive autonomous assistance, general skill evolution, or production distributed execution. The local model stack and peer/device contracts are significant engineering work, but remain infrastructure/evaluation features rather than a qualified everyday agent capability.

This assessment did not run tests or rebuild the app. It read the requested specification, current source maps/feature registry, the implementation ledger, and current release-gate inventory. Existing logs in the repository may record focused tests/builds and component demonstrations; those do not close the 22 pending release gates or establish broad app/browser/provider behavior.
