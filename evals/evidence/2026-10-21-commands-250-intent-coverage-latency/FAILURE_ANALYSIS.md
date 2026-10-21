# Failure analysis

## Coverage results

The evaluator parsed all section headings and all 250 numbered prompts: BASIC 100, MEDIUM 100, and HARD 50. Deterministic resolution was 39/100 BASIC (39%), 1/100 MEDIUM (1%), 0/50 HARD (0%), and 40/250 combined (16%). The combined total includes 37 complete action proposals and 3 direct answers. One more prompt compiled only a partial intent. No compiled action failed feature-schema validation.

The remaining 209 prompts have no complete deterministic route. This is primarily a capability gap in the registered tools, rather than malformed action arguments: the corpus asks Sage to control browser tabs, open folders, inspect or change macOS settings, control audio, use calendar/mail/chat apps, edit documents, and complete multi-app workflows, while the current tool set does not expose those operations. The command rows and exact route results are in `basic.csv`, `medium.csv`, `hard.csv`, and `combined.csv`.

## Latency

The route evaluator measured all 250 prompt-to-route decisions below 500 ms. BASIC p95 was 126 microseconds and its slowest route decision was 243 microseconds; combined p95 was 79 microseconds and the maximum was 243 microseconds. This measures deterministic routing and schema validation only. It does not measure a model request or the operating-system action itself.

## One-model diagnostic sample

Only command 018 was sent to the retained `qwen3.5:0.8b-q8_0` model. It asked to open the Downloads folder. The model produced a structurally valid answer with no actions, speculated that the folder or its authorization might be missing, and took 11,487 ms. The task failed: Sage has no open-user-folder capability, so this request fell through to inference instead of taking a fast, executable route. This is one diagnostic sample, not a 250-command model accuracy estimate.

The fix for this class is a brokered folder-opening capability with a typed, bounded target and a deterministic route. Choosing a different model does not add that capability. Existing per-command rows remain the source for further triage; additional model evaluations should use only the retained model and bounded batches.
