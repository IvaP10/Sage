# Reviewed conversation lookup

`search_conversations` returns retained conversation IDs, titles, metadata digests and pin/archive flags. Each read requires an exact approval and independent storage verification. A result is untrusted reference data, not permission to edit a chat, read its messages or access files.

The planner declares `include_messages` explicitly:

- `false` searches a literal title fragment, preserving the earlier title-only behavior.
- `true` also matches message words through a local index. All query words must occur in one eligible message; a title-fragment match is still sufficient. Words are quoted, so FTS operators and column selectors cannot be supplied by the query. Message tokenization supports Unicode and preserves accents.

Neither option returns message text, summaries, snippets or message IDs. The result page and each entry reject unknown fields, so an executor cannot append unverified message content. The native review distinguishes the two scopes. Changing a title-only proposal to message matching invalidates its grant.

Search is limited to 256 input bytes, ten matches and 8 KiB per page. It queries retained records before pagination, including chats beyond the sidebar's 200-record limit. Multiple matching messages produce one conversation result. An optional archived filter applies to both matching paths. An empty query lists metadata; punctuation without searchable words does not match arbitrary messages.

Use `null` for the first cursor. Later cursors bind the exact query, archived filter and `include_messages` value and order by conversation ID. Each page reflects a fresh read, rather than a historical snapshot across concurrent edits. A changed query or scope requires a new first page. A partial page does not establish an exhaustive result. The active chat can itself match a query; callers must use the current conversation ID when distinguishing it from previous chats.

`update_conversation` changes only explicitly supplied title, pin and archive fields. It requires the exact ID and current metadata digest from inspection, shows the proposed change, rejects stale reviews and independently reads the result. Null fields preserve their existing values. Archiving requires unfinished work in that conversation to be stopped or completed. Messages and task records are retained.

## Storage and retention

Knowledge migration 20 creates `conversation_message_fts` inside the existing SQLCipher database and atomically backfills eligible retained messages. Insert, content edit, deletion and context-exclusion triggers maintain the index. Sources excluded by memory correction or forgetting are removed from message matching; the query independently filters the exclusion table as well. A normal historical record can remain inspectable while being excluded from future model search. The index does not change that retention boundary or grant access to a record.

The migration is idempotent, and index data survives encrypted-store reopen. Message deletion removes its index entry, including exclusion-table cascades. Removing an exclusion through an existing authorized retention path restores the surviving message's index entry; this search tool does not expose that operation.

The search feature is version 3 because new proposals must declare their scope. Old serialized task actions deserialize with `include_messages=false`. Existing workflow version checks still apply; a saved version does not silently adopt a different tool version. Old query cursors are not rewritten.

## Validation boundary

Storage and broker tests cover 205 matching chats, duplicate-message deduplication, archive filtering, Unicode matching, literal FTS input, cursor scope, exact grants, unknown-field rejection, retired sources, index migration and encrypted-store reopen. The scripted broker exercises both title and message lookup followed by exact reviewed rename/pin, including a stale update review. It does not establish real-model planning or native UI behavior. Those acceptance layers remain separate.

The actual 2B model was exercised through the source-matched native preview (`b91fe611`). It selected `search_conversations`, but twice supplied an empty cursor instead of the required JSON null. Core rejected the proposal before admitting any action, and the UI reported that preparation failed. This is a failed live-planning result; the scripted and storage checks do not override it. Task: `09d2a4a0-e985-4f30-9bd4-e57217705588`.
