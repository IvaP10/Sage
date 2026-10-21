# 250-command coverage after standard-folder routing

This run parsed the BASIC (100), MEDIUM (100), and HARD (50) headings in `Commands.txt`, evaluated all 250 prompts through Sage's deterministic intent compiler or bounded direct-answer rules, and checked each proposed action against the registered feature schema.

No model/API call, live desktop observation, or action execution was performed. `route_eval_latency_us` measures route selection, direct-answer parsing, and action-schema validation inside this evaluator. It does not measure Finder opening the folder, other operating-system execution, approval, or end-to-end completion.

The evaluator writes a row for every command in each section CSV and in `combined.csv`. Section and combined JSON files report complete routes, partial routes, direct answers, unsupported prompts, schema errors, and route latency percentiles. `metrics.json` contains BASIC, MEDIUM, HARD, and COMBINED totals.

Compared with the preceding model-free pass, the new typed `open_user_folder` capability and reusable folder-name grammar add complete routes for Downloads, Documents, and Trash/Recycle Bin. Deterministic coverage is still limited to the tools currently registered; these figures are not model accuracy or end-to-end task success.
