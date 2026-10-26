# Sage: 84-capability implementation ledger

Updated 26 October 2026. This ledger follows the attached user specification. The active goal remains unfinished. It is not a release-readiness or universal-compatibility claim.

The implementation uses model proposals, observed targets and reusable typed primitives. No example application workflow is registered as a built-in skill. User workflows are captured from verified tasks, parameterized as data, reviewed, and expanded through the ordinary broker.

## Current changes

- `crates/sage-core/src/skills.rs`: parameter validation, version-bound instantiation, catalog retrieval, model tools, composition and previews.
- `workflows.rs`, `model.rs`, `context.rs`, `engine.rs`: draft/review/run integration, saved workflow inputs, current skill binding checks and calendar recurrence.
- `runtime.rs`, `storage.rs`, `ipc/dispatch.rs`, `ipc/server.rs`: global cancellation, admission fencing, independent priority signaling and durable scope stops.
- Native client: skill input/preview/composition controls, modifier-only assistant activation, optional animated companion, weekly schedules and global Stop.
- `conversation_control.rs`, `model_control.rs`: bounded title/connection metadata queries, version-bound changes, exact capabilities, transactional checks and independent storage readback. No model workflow is matched by example command text.
- `model.rs` and the constrained decoder: shared closed action envelopes keep the local worker schema under its existing 16 KiB bound; inline and expanded constraints remain equivalent. Schema operators are interpreted only in schema positions, preserving arbitrary property names and literal values.

## Verification boundary

- Baseline: 611 core tests passed, 10 ignored; native app built.
- Focused broker integration passed for capture → review → preview → parameterized file creation, plus denial without inherited file authority.
- Focused global Stop tests passed for active/queued runs and a saturated command/response queue.
- Management integration tests used scripted provider proposals against the actual broker and disposable encrypted stores: successful and stale conversation updates, denied model selection, durable selection, lease revocation and no credential loading. The worker decoder accepted the new tool shapes; its 26 grammar checks passed. Live natural-language provider quality and native management acceptance remain open.
- A source-matched isolated native preview completed capture → input editing → review → parameter preview → fresh read approval → independently verified replay on a second fixture file. The latest preview also showed Preview/Run disabled for a blank required input; deliberate empty text has a separate explicit control.
- Workspace tests: **916 passed, 0 failed, 55 ignored**. The optional Qwen evaluation/all-target pass also passed (**677 passed, 0 failed, 11 ignored**). Native smoke checks passed, including 57 browser contract tests; the native app builds and packages. XCTest is unavailable in this Command Line Tools installation.
- Workspace formatting has pre-existing differences outside this change. Strict workspace Clippy passed with warnings denied, and all-target/all-feature compilation passed. Existing lint repairs preserve serialized outcomes and command behavior. No two-Mac, arbitrary-model, full voice, general GUI, or release qualification is claimed.

## Capability coverage

“Bounded” means an integrated subset exists. “Foundation” means contracts/components exist without the complete requested product flow. “Added/Extended” identifies this change and still requires its stated acceptance. “Open” remains unimplemented.

| # | Capability | Status | Current boundary / remaining work |
|---|---|---|---|
| 1 | Native macOS Assistant | Bounded | Native SwiftUI/AppKit client and Rust broker; broad app compatibility remains open. |
| 2 | Sage Core — Central Intelligence | Bounded | Typed planning, policy, execution, observation and encrypted task journal. |
| 3 | AI Chat Interface | Bounded | Selected model and scoped conversation history; model quality remains an acceptance requirement. |
| 4 | Replaceable AI Models | Extended | Saved connections plus model-facing metadata inspection and reviewed selection by current revision/digest. Selection applies to future requests; live natural-language selection and model readiness remain unqualified. |
| 5 | Task Planning and Execution | Bounded | Up to 32 dependency-bound actions per run; general document classification and long goals remain open. |
| 6 | File Management | Bounded | Scoped read/search/write/copy/move/delete and Undo; date/content-aware organization and opening arbitrary documents remain open. |
| 7 | Application Launching | Bounded | Installed signed application discovery and launch; arbitrary application acceptance remains open. |
| 8 | Browser Integration | Bounded | Paired Chrome controls and verified tab navigation; general uploads, downloads and submissions remain open. |
| 9 | Web Information Retrieval | Bounded | Bounded public HTTPS fetch; current-information search and source quality need live acceptance. |
| 10 | Persistent Memory | Bounded | Encrypted scoped memories, preferences and conversation context; broad project recall remains open. |
| 11 | Memory Search and Management | Bounded | Memory review, search and lineage-aware forgetting. |
| 12 | Skill Capture | Added | Verified-task drafts, native input editing, typed parameters and exact review; native capture/review/replay was observed with fresh file authorization. |
| 13 | Workflow Composition | Added | Model-selected skill DAGs plus persistent ordered compositions with separate typed skill inputs. |
| 14 | Task Scheduling | Extended | Durable once/interval/folder/condition schedules plus weekly local-calendar recurrence; conversational schedule creation remains open. |
| 15 | Voice Input | Bounded | On-device speech input; playlist discovery and verified playback remain open. |
| 16 | Voice Activity Overlay | Bounded | Listening, processing and execution overlays; broad microphone acceptance remains open. |
| 17 | Permission System | Bounded | Prepared targets, exact approvals, single-use grants and resource scope checks. |
| 18 | Execution Verification | Bounded | Independent observation and typed verifiers for admitted actions. |
| 19 | Stop, Resume, and Recovery | Bounded | Stop, pause, bounded continuation and restart reconciliation. |
| 20 | Undo | Bounded | Guarded supported file inverses; irreversible changes remain explicitly unsupported. |
| 21 | Encrypted Local Storage | Bounded | SQLCipher conversations, task evidence, preferences and recovery data; full storage qualification remains open. |
| 22 | Conversation Management | Extended | UI history plus model-facing title search, rename, pin, archive and restore with exact record digests; search includes records beyond the sidebar limit. Message-content search and full deletion remain open. |
| 23 | Universal Application Discovery | Foundation | On-demand signed-app inspection and narrow reversible probes; unfamiliar-app exploration remains open. |
| 24 | Universal Capability Graph | Foundation | Evidence-bound application capability records; a universal installed-app capability graph remains open. |
| 25 | World Interface Model | Foundation | Typed observed systems and relations; general cross-application document transfer remains open. |
| 26 | Live World State Graph | Foundation | Fresh observation bindings and folder watches; a continuously maintained desktop graph remains open. |
| 27 | Semantic UI Understanding | Bounded | Semantic accessibility/DOM roles and labels; unlabeled visual semantics remain open. |
| 28 | Safe Exploration | Bounded | Passive discovery and explicit reversible-control probes; general safe exploration remains open. |
| 29 | Causal Learning | Foundation | Verified narrow probe/restoration evidence; general causal skill acquisition remains open. |
| 30 | Automatic UI Rediscovery | Bounded | Fresh semantic anchor revalidation for supported controllers; broad layout adaptation remains open. |
| 31 | Universal Screen Understanding | Bounded | Explicit foreground accessibility context and optional local OCR; general screen vision remains open. |
| 32 | Find Anything On-Screen | Bounded | Unique visible semantic-control lookup; arbitrary/offscreen element search remains open. |
| 33 | Highlight On-Screen Elements | Bounded | Short-lived highlights of uniquely resolved controls; arbitrary navigation/highlights remain open. |
| 34 | Universal Click and Type | Bounded | Prepared native/DOM controls, text and selected editing/window operations; universal GUI actions remain open. |
| 35 | Universal Dictation | Bounded | Focused-field on-device dictation with identity/value/cursor checks. |
| 36 | PDF and Document Navigation | Bounded | PDF/Office extraction and scoped text search; semantic viewer navigation/highlighting remains open. |
| 37 | Contextual Screen Assistance | Bounded | Explicit current references and optional OCR; diagrams/formulas need broader perception and validation. |
| 38 | Task Takeover | Foundation | Supported field entry exists; general partially completed form takeover remains open. |
| 39 | Work Alongside the User | Open | Continuous opt-in editor observation with non-interfering mistake guidance is not integrated. |
| 40 | Goal Compiler | Foundation | Bounded goals and action graphs; open-ended objective compilation remains open. |
| 41 | Strategy Search | Foundation | Typed procedure and scheduling strategy components; automatic PDF extraction strategy selection remains open. |
| 42 | Execution Compiler | Bounded | Closed action schemas, target preparation, contracts and compiler checks. |
| 43 | Parallel and DAG-Based Execution | Bounded | Dependency graphs and compatible read concurrency; general parallel workloads remain open. |
| 44 | Streaming Execution | Bounded | Validated streamed prefixes and procedure streaming; arbitrary streamed mutations remain open. |
| 45 | Live Corrective Execution | Bounded | Bounded same-provider repair with refreshed state; general unexpected-dialog recovery remains open. |
| 46 | Automatic Error Recovery | Bounded | Explicit error state, scoped retry and checkpoint reconciliation; general resource relocation remains open. |
| 47 | Outcome Verification | Bounded | Independent action outcomes; semantic verification of every requested final artifact remains open. |
| 48 | Behavioral Learning | Bounded | Opt-in learning from independently verified repeated runs; broad behavioral inference remains open. |
| 49 | Self-Evolving Skills | Extended | Reviewable revision drafts retain previous approved versions; automatic measured optimization remains open. |
| 50 | Automatic Skill Creation | Bounded | Repeated-run routine proposals and reviewed shared-prefix synthesis; general automatic parameter learning remains open. |
| 51 | Predictive Environment | Foundation | Reviewed context suggestions exist; automatic predictive preparation remains open. |
| 52 | Contextual Prediction | Bounded | Fresh-context suggestions from reviewed routine branches; general next-action prediction remains open. |
| 53 | Layered Autonomy | Bounded | Modes, expiring scopes and run budgets; delegated within-folder moves still require individual approvals. |
| 54 | Autonomous Delegation | Foundation | Goal-coordinator and specialist contracts; full autonomous literature-review delegation remains open. |
| 55 | Reality Forks | Extended | Concrete parameterized step previews execute no actions; isolated environment simulation remains open. |
| 56 | Continuous Learning Loop | Bounded | Verified samples, correction deltas and explicit review; a general continuous optimization loop remains open. |
| 57 | Device Mesh | Foundation | Signed LAN discovery and authenticated pairing UI; two-Mac live acceptance remains open. |
| 58 | Cross-Device Task Handoff | Foundation | Durable handoff, resource and owner-generation contracts; complete live transfer/resume remains open. |
| 59 | Distributed Compute Mesh | Foundation | Bounded peer-compute contracts and tests; real multi-Mac image processing remains open. |
| 60 | Dynamic Device Roles | Foundation | Host resource snapshots and local scheduling; automatic distributed role assignment remains open. |
| 61 | Application and Session Migration | Open | General document/browser/editor session reconstruction on another Mac is not integrated. |
| 62 | Unified Cross-Device Memory | Open | User-selected encrypted cross-Mac memory and skill synchronization is not integrated. |
| 63 | Sage-Owned Inference Runtime | Foundation | Optional first-party inference runtime/worker; an admitted usable local model remains open. |
| 64 | Native Model Loading | Foundation | Verified candidate package loading; product model loading and readiness UX remain open. |
| 65 | Custom Inference Scheduling | Foundation | Bounded task/read scheduling; interactive-priority inference scheduling remains open. |
| 66 | KV-Cache Management | Foundation | Candidate runtime KV-cache structures; qualified model-context reuse remains open. |
| 67 | Quantization Engine | Foundation | Quantized package and kernel code; complete user-facing quantization/variant selection remains open. |
| 68 | CPU/GPU Compute Kernels | Foundation | CPU/NEON and limited Metal kernels; full-model GPU acceleration remains open. |
| 69 | Local-First Intelligence | Bounded | Local processing paths exist; a loopback endpoint alone does not establish that its model stays offline. |
| 70 | Modular Model Orchestration | Foundation | Reasoning/vision provider roles; separately admitted specialist model orchestration remains open. |
| 71 | Universal Low-Level Control | Bounded | Authorized typed macOS primitives; arbitrary low-level execution and screenshot-to-Notes workflows remain open. |
| 72 | Hey Sage — Voice Activation | Bounded | Optional on-device wake listening; noise, power and real-device voice qualification remain open. |
| 73 | Global Assistant Shortcut — Command + Option | Added | Modifier tap state machine, key/mouse/extra-modifier rejection, native monitors and fallback shortcuts; live cross-app acceptance remains open. |
| 74 | Floating Sage Interface | Bounded | Nonactivating compact assistant overlay. |
| 75 | Desktop Companion / Pet | Added | Optional movable native animated companion; idle rendering and click-to-open were observed in an isolated signed preview. Other activity states and drag acceptance remain open. |
| 76 | Background Task Execution | Bounded | Scoped durable background runs; broad background organization remains open. |
| 77 | Compact Task and Activity Interface | Bounded | Native compact task progress and activity display. |
| 78 | Inline Permissions and Confirmations | Bounded | Exact inline decisions and task-bound confirmations. |
| 79 | Task History and Activity Timeline | Bounded | Encrypted action journal, history, verification facts and supported Undo controls. |
| 80 | Configurable Settings | Bounded | Model, memory, voice, permissions and automation settings; generic conversational settings control remains open. |
| 81 | Minimal Dark Interface | Bounded | Existing compact native dark interface retained. |
| 82 | Contextual Task Controls | Extended | Contextual native controls plus generic title-based rename/pin/archive/restore tools. Unfinished conversations cannot be archived; broad live-model acceptance and conversational deletion remain open. |
| 83 | Silent Execution for Simple Tasks | Bounded | Routine opening without redundant approval and plain terminal action results. |
| 84 | Global Stop Control | Added | Immediate global Stop, admission fencing, queued-command priority and durable scope stops; native Stop-all cancellation of a pending file-read approval was observed. Broader in-flight native effects remain open. |

## Next engineering work

1. Qualify remaining native companion activity/drag states, shortcut activation across applications and in-flight cancellation. Regression/lint checks and the native parameter capture/review/replay flow passed; the weekly picker and Stop-all cancellation of an unapproved read were also observed.
2. Extend model-facing control to remaining settings, memory changes and reviewable schedule drafts. Qualify the new saved-model/conversation tools with an actual configured reasoning model; scripted-provider broker tests are not model-quality proof.
3. Extend guarded filesystem/document/browser primitives to cover the specification’s currently unsupported effects and artifact outcomes.
4. Integrate and validate perception/discovery, scoped autonomy and outcome-driven recovery beyond the existing bounded controllers.
5. Complete peer handoff/synchronization and qualify the owned local inference runtime with actual models and hardware.

External prerequisites for final acceptance include a second authorized Mac, supported model artifacts and full Xcode/XCTest. Their absence does not justify treating the related features as complete.
