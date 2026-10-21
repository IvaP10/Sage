# 250-command model-free intent coverage

This pass reads `Commands.txt`, parses its BASIC (100), MEDIUM (100), and HARD (50) headings, and evaluates each numbered request through Sage's deterministic intent compiler or bounded direct-answer rules. Compiled actions are checked against the registered action schema; direct answers are captured in the `response` column.

It makes no model/API calls, inspects no live app/page state, and executes no commands. The percentages are **deterministic route coverage**, not model accuracy or end-to-end task success. A full intent means only that the grammar produced a complete intent whose action shape passed schema validation; adapter availability, permissions, target context, approval, execution, and verification are not exercised. A direct answer is generated locally from the system clock or a bounded arithmetic expression. A partial route marks an intentionally incomplete operation (for example, opening a music app without playing a track).

`basic.csv`, `medium.csv`, and `hard.csv` contain command-level results by section. `combined.csv` contains all 250. Matching `*_metrics.json` files report each section and combined totals. `intent_coverage.rs` is the reusable model-free evaluator.

`full_intent_coverage_percent` counts only complete action proposals. `deterministic_resolution_percent` counts complete action proposals plus local direct answers; partial intents do not count as resolved. The direct clock responses are time-stamped at evaluation and should be treated as a snapshot.
