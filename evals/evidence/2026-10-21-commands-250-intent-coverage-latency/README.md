# 250-command route coverage and latency

This run parses the headings in `Commands.txt` and evaluates all 250 numbered prompts: BASIC (100), MEDIUM (100), HARD (50), and COMBINED (250). It calls Sage's deterministic intent compiler and bounded direct-answer rules, then validates each proposed action against the enabled feature schema.

No model/API call, live desktop observation, or action execution was performed. `route_eval_latency_us` measures only the per-command route selection, direct-answer parsing, and action-schema validation inside the evaluator. It does not measure application launch, OS execution, approval, or end-to-end completion. The 500 ms metric is therefore a router latency result, not proof that an external operation completed within 500 ms.

The CSV files contain one row per command, including the route and its latency. Each section's JSON metrics report deterministic coverage and p50/p95/maximum route latency, plus the count and rate under 500 ms. `metrics.json` combines BASIC, MEDIUM, HARD, and COMBINED metrics.

Coverage is limited by registered capabilities. `full_intent_coverage_percent` counts schema-valid complete action proposals; `deterministic_resolution_percent` also includes local direct answers. Partial and unsupported prompts are not counted as resolved. These figures are not model accuracy or end-to-end success rates.
