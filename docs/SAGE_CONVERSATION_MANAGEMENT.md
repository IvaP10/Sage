# Conversation lookup and opening

`search_conversations` returns retained conversation IDs, titles, metadata digests and pin/archive flags. Each read requires an exact approval and independent storage verification. A result is untrusted reference data, not permission to edit a chat, read its messages or access files.

The planner declares `include_messages` explicitly:

- `false` searches a literal title fragment, preserving the earlier title-only behavior.
- `true` also matches message words through a local index. All query words must occur in one eligible message; a title-fragment match is still sufficient. Words are quoted, so FTS operators and column selectors cannot be supplied by the query. Message tokenization supports Unicode and preserves accents.

The matching scope is independent of the requested output: asking to display chat titles does not imply a title-only search. A search including messages already includes title matches; a separate title-only pass for the same query is unnecessary.

Neither option returns message text, summaries, snippets or message IDs. The result page and each entry reject unknown fields, so an executor cannot append unverified message content. The native review distinguishes the two scopes. Changing a title-only proposal to message matching invalidates its grant.

Search is limited to 256 input bytes, ten matches and 8 KiB per page. It queries retained records before pagination, including chats beyond the sidebar's 200-record limit. Multiple matching messages produce one conversation result. An optional archived filter applies to both matching paths. An empty query lists metadata; punctuation without searchable words does not match arbitrary messages.

Use `null` for the first cursor. Later cursors bind the exact query, archived filter and `include_messages` value and order by conversation ID. Each page reflects a fresh read, rather than a historical snapshot across concurrent edits. A changed query or scope requires a new first page. A partial page does not establish an exhaustive result. The active chat can itself match a query; callers must use the current conversation ID when distinguishing it from previous chats.

`update_conversation` changes only explicitly supplied title, pin and archive fields. It requires the exact ID and current metadata digest from inspection, shows the proposed change, rejects stale reviews and independently reads the result. Null fields preserve their existing values. Archiving requires unfinished work in that conversation to be stopped or completed. Messages and task records are retained.

## Opening a matching conversation

`open_conversation` takes an exact conversation ID and current metadata digest from lookup. It is offered only when the authenticated macOS client negotiates `conversation_navigation_v1`. Opening a local conversation is a reversible view change and does not add another approval after the separately reviewed history search.

Preparation binds the current native view revision and a short-lived navigation identity. The client refuses navigation over a draft, active voice input, submission or unfinished dialog. Core rechecks metadata and that same native identity immediately before dispatch. The consumed grant names only that conversation, the requesting task/action and the exact native session. It grants no file access or general application control.

Core sends a private snapshot of the latest 100 whole messages directly to the native client, bounded to 512 KiB. An oversized view fails explicitly. Archived chats and chats with no retained task are supported, including records outside the sidebar limit. Message bodies do not enter proposal metadata, model results or the requesting task's conversation context. Opening does not move that task into the displayed chat or change the target's archive/pin state.

Success requires the selected conversation, its loaded data, a new rendered view revision and a visible main window. A separate observation must agree with the execution receipt and a fresh storage snapshot. Changed drafts, navigation, metadata, messages, sessions, replayed grants or an unrendered/hidden view cannot satisfy that check. The result contains only opaque identities, digests and visibility/render facts.

History refresh replies now echo both request and conversation IDs, including empty results. The client accepts only the currently pending pair, so a delayed reply cannot replace a different chat or a newer visit to the same chat. Native history rendering no longer depends on finding a loaded task for the selected conversation.

Literal “open …” wording first receives a native installed-application lookup. A confirmed missing app lets the configured planner interpret the original request as another kind of object, including a conversation. This decision precedes task effects and also applies to previews, voice prefixes and corrections. It uses installed metadata rather than conversation keywords or example-command exceptions. Ambiguous names, incomplete scans, signature and connection failures remain errors. A fresh native result also controls the provider and broker semantic guards, so they do not reclassify a confirmed non-app target as an application.

## Explicit title and topic requests

An explicit request to find a previous conversation about a topic or open a conversation by its title can prepare the exact history query before model inference. The user supplies the query and any archive filter. Topic lookup includes eligible message words. Quoted titles select exact title matches from the reviewed search. A plural request such as finding chats with a given title lists their verified metadata.

Each planning turn offers one operation with its arguments bound, and the selected model proposes the call. The user reviews the history search, and Core checks it against fresh storage before excluding the requesting chat from the results. Opening requires one eligible match on a complete page. If more matches remain, Sage lists the verified candidates on that page and asks for a narrower reference.

The opening depends on the verified search in the same task. Core rechecks the search before preparing the view and after refreshing the native view binding. A changed search or newly matching chat stops the opening. The existing native opening checks still verify the loaded view and leave the requesting task in its original conversation. A successful response names the verified title.

## Storage and retention

Knowledge migration 20 creates `conversation_message_fts` inside the existing SQLCipher database and atomically backfills eligible retained messages. Insert, content edit, deletion and context-exclusion triggers maintain the index. Sources excluded by memory correction or forgetting are removed from message matching; the query independently filters the exclusion table as well. A normal historical record can remain inspectable while being excluded from future model search. The index does not change that retention boundary or grant access to a record.

The migration is idempotent, and index data survives encrypted-store reopen. Message deletion removes its index entry, including exclusion-table cascades. Removing an exclusion through an existing authorized retention path restores the surviving message's index entry; this search tool does not expose that operation.

The search feature is version 3 because new proposals must declare their scope. Old serialized task actions deserialize with `include_messages=false`. Existing workflow version checks still apply; a saved version does not silently adopt a different tool version. Old query cursors are not rewritten.

## Validation boundary

Storage and broker tests cover 205 matching chats, duplicate-message deduplication, archive filtering, Unicode matching, literal FTS input, cursor scope, exact grants, unknown-field rejection, retired sources, index migration and encrypted-store reopen. The scripted broker exercises both title and message lookup followed by exact reviewed rename/pin, including a stale update review. It does not establish real-model planning or native UI behavior. Those acceptance layers remain separate.

Navigation checks cover archived/taskless and empty chats, the 100-message/512-KiB bounds, metadata changes, exact grants and session negotiation, receipt substitution, changed content between dispatch and observation, and absence of history bodies from model context/results. The scripted broker exercises search followed by opening, with changed-view and false-render failures. The Swift state smoke checks draft and revision fences, replay/expiry, actual loaded-data comparison, render/visibility gates, bounded pending navigation and correlation across repeated visits. On the source-matched `bd99b949` native package, a separate scripted provider completed reviewed search → archived/taskless opening and empty/taskless opening. The visible title and retained messages (or empty view) matched independent broker readback; both requesting tasks remained in their original conversations. Adding an unsent draft while the scripted proposal was held caused the opening to fail before navigation, and the draft remained visible. The trace contained none of the displayed historical message bodies. Normal Quit exited each preview and its idle Core.

The actual 2B model was exercised through the source-matched native preview (`b91fe611`). It selected `search_conversations`, but twice supplied an empty cursor instead of the required JSON null. Core rejected the proposal before admitting any action, and the UI reported that preparation failed. This is a failed live-planning result; the scripted and storage checks do not override it. Task: `09d2a4a0-e985-4f30-9bd4-e57217705588`.

The local provider uses a closed argument-response schema built from the exact offered definitions, as supported by [Ollama structured outputs](https://docs.ollama.com/capabilities/structured-outputs). It preserves nullable cursor semantics and original Core validation instead of accepting blank cursors. Later schema selections require at least one unloaded definition; retained loaded operations remain callable, and the original metadata budget and broker checks remain in force. The permitted names come from offered schemas, not untrusted catalog text. Provider and broker regressions cover these boundaries.

On source `bf50a5de`, an actual-2B title-only request completed one independently confirmed search, returned the real fixture title, excluded its distractor and produced the final answer. Task: `b8e7823c-e864-4e70-9198-439ab7d9f055`. This is one passing backend run, not reliable general completion or native UI qualification. Its paired message-content request proposed a title-only read before a message search; the exact-scope fixture denied that first read, so no operation executed.

The subsequent scope clarification (`e6e004dd`) did not establish acceptance. The message request again proposed both scopes and was denied before execution (`9e9fbbf4-5d29-4764-99db-25307f65b60c`). The title request repeated the same read 16 times, each independently confirmed, and never returned a final answer before the 150-second fixture timeout. The harness explicitly cancelled and settled that task (`7dc5b88e-f021-4c48-b7ea-7df5864ebd37`). These are failed whole-request results. Earlier traces, the passing intermediate run and the latest failures are retained separately. No proposal was rewritten, no provider fallback was used, and native acceptance of this later codec remains open.

On the same `bd99b949` package, actual-2B native planning still failed. The ordinary search/open request invented an opening ID/digest without a lookup (`dd5c1e0f-9632-4406-a74b-65ca9775971f`); Core rejected it before dispatch. Supplying the exact fixture ID/digest led to two unrelated confirmed searches and then an invalid proposal (`07dc4492-8d65-4281-9e17-7b14c5d8277f`). A separate native request, “Open the archived planning discussion,” took the previous literal app-launch path and failed application discovery (`6b80f895-d548-43c5-baa5-0e19bec08af8`).

On `0c457196`, the same wording reached the configured planner. In the scripted native run (`0485e185-5661-4135-8ba3-bb6270286540`), one exact search review led to the archived conversation and its visible messages. Independent readback confirmed the opening. The Calculator check (`f8bb89fa-f988-4b7a-8ee1-f0eb76f7c7e6`) used the signed app path and independent observation without a planner call or extra review. In the actual-2B run (`1e0d5693-41dc-4498-bb67-a92f7167193a`), the model searched for `open_planning_discussion`, found no matches and asked for an internal ID. The model repeated the question after receiving the human-readable title. Stop settled the run with no confirmed conversation opening.

On `2214757e`, the selected 2B completed the reviewed title and topic requests twice each in isolated profiles. Each run used one exact history review, and Core verified a simulated native opening. The title lookup ignored an unarchived decoy. The topic lookup found a differently titled conversation through one eligible message and excluded the requesting chat. Scripted checks also covered exact-title listing, ambiguous matches and a new match created during native preparation. The last two cases stopped before dispatch. The Swift navigation state check and the source-matched signed development package passed. A live macOS view remains unverified for this checkpoint.
