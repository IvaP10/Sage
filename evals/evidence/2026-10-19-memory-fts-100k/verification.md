# Scoped FTS5 memory retrieval at 100,000 records

## Change

Task-context FTS5 searches now include an opaque token for the active
conversation scope and a shared token for unscoped semantic and preference
records. SQLite intersects the tokens with the user's lexical query before
ranking. The existing SQL scope predicate remains in place as a second check.
Schema migration 19 rebuilds existing FTS rows and installs scope-aware
insert/update/delete and subject triggers. Moving an existing memory to another
scope updates the indexed token.

## Measurement

The opt-in benchmark uses Sage's encrypted `LocalStore`, creates 100,000
synthetic records in one transaction, and puts 1,000 episodic records in the
requested scope. It warms and measures 12 repeated searches for `project`,
using the same limit of eight records as task context. The old query performs
FTS ranking before the row-level scope filter and materializes IDs only. The new
query adds the scope token before ranking and decodes full records, making this
a conservative comparison. Each returned row is checked against the exact
requested scope.

The saved run measured:

| Query | p50 | nearest-rank p95 |
| --- | ---: | ---: |
| Scope filtering after rank, ID-only | 209.144 ms | 210.900 ms |
| Indexed scope token, full records | 15.175 ms | 15.324 ms |

The nearest-rank p95 uses 64 observations. The measured p95 speedup was 13.8×.
This is a synthetic, warm, lexical component benchmark; it
does not measure cold startup, embeddings, relevance quality, a user's live
database, or end-to-end task latency.

## Checks

- `./scripts/with-build-cache.sh cargo test --workspace --locked`: 757 passed,
  0 failed, 54 ignored across 33 result suites.
- `./scripts/with-build-cache.sh cargo clippy --workspace --all-targets --locked
  -- -D warnings`: passed.
- The ignored 100,000-record benchmark passed independently.
- `cargo fmt --all -- --check`, `git diff --check`,
  `./scripts/check-repository.sh`, and `python3 scripts/check-v2-release.py`
  passed. The release-gate definitions are valid; all 22 qualification gates
  remain unfinished.

## Remaining retrieval work

The benchmark closes only a scoped lexical lookup performance check. Local
embedding generation, hybrid relevance evaluation, tokenizer-aware context
budgets, cold real-store timing, and evidence for 100,000 user memories remain
open. The release gate stays pending.
