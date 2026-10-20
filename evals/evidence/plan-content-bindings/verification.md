# Verified read text as a plan input

## Implementation

Ordinary structured plans can now compose a later `write_file.content` from
literal parts and complete text results of earlier `read_file`/`fetch_public`
actions in the same plan. The existing literal string remains accepted. An
example payload is:

```json
{
  "path": "/selected-folder/report.md",
  "content": {
    "parts": [
      { "kind": "literal", "text": "# Report\n" },
      { "kind": "result_text", "action": 0 },
      { "kind": "literal", "text": "\n" },
      { "kind": "result_text", "action": 1 }
    ]
  },
  "overwrite": false
}
```

The enclosing action must declare both source indices in `depends_on`. Sources
must be earlier direct prerequisites. The independent Core parser replaces
array positions with fresh Core IDs and keeps native `Action::WriteFile`'s
closed string-only contract. The model supplies no artifact IDs, hashes,
authority, target identity or result verdict. Invalid source types, references,
unknown fields and incomplete recipes fail before plan admission.

`plan_bindings.rs` checks that every source is current, succeeded, belongs to
this task and has one exact confirmed result with the expected tool and data
scope/lineage. It loads the full retained artifact through
`read_artifact_for_task`, binding owner, digest, length, retention and expiry.
Bindings use the snapshot captured by each read. Shortened/redacted chat previews do not supply content. Incomplete extraction,
invalid UTF-8, lost sources and source ambiguity are refused. At most 32 parts
and one MiB of final text are accepted. Declared aggregate size, including
repeated references, is checked before loading each source. Artifact text is
concatenated literally; it cannot become a path, command, expression or template.

The existing bounded blocking lane performs materialization. A stable binding
records the recipe, source identities/digests/timestamps and final content hash
before ordinary file preparation and policy. After approval, Core re-materializes
from current results and requires the complete prepared proposal to remain
identical. Unresolved or substituted materialization is rejected by both the
compiler and prepared-action boundary. Existing scopes and policy still decide
when action approval is required; an overwrite requires exact approval. Normal
single-use dispatch and independent filesystem verification remain unchanged.
The write's result derives its data label from its inputs.

Skill capture clears materialized content and keeps the recipe. Review validates
template availability without returning executable code or a compiled action.
Each invocation remaps both dependencies and content-source IDs, reads current
inputs and passes through ordinary authority checks. Recovery admission can
validate the template; execution still has to materialize fresh inputs. The
native skill preview numbers steps in a valid dependency order and lists the
literal text and displayed source-step numbers in content order. Ordinary actions without bindings avoid the additional task clone,
artifact loads and blocking-lane dispatch.

## Functional evidence

The real Core fixture uses temporary files, actual file executors, SQLCipher
storage, exact approval, independent observation and the ordinary planner parser.
It exercises five scenarios: success, denial, artifact removal, artifact expiry,
and changed result lineage while approval is pending.

The success case reads two files, including a 9,000-character input whose chat
preview is truncated. It previews and writes the complete composed text, then
reads the result. There is one plan call and one final answer call, with no model
call between reads and write. It captures/reviews the skill through the actual
workflow command, changes the input, replays with new identities and approvals,
and verifies the changed report with zero additional model calls. A guarded Undo
then restores the preceding report. This proves call avoidance in the fixture;
it does not measure end-to-end latency or model-generated report quality.

Denied, removed, expired and changed-lineage inputs leave the original output
untouched. A definite pre-dispatch expiry can return to planning under the
existing repair policy; an unknown effect is not inferred or retried. The fixture
planner returns an answer on that repair turn, and the task stays partial.

Unit coverage includes fresh-ID mapping, missing/forward/negative references,
non-text sources, extra payload fields, size/part limits, complete UTF-8 artifact
use, instruction-like input staying literal, altered content seals, fourteen
invalid source/result/owner/label cases, binary input, repeated-source overflow,
missing artifacts, template ID rebinding and encrypted-store reopen. The
optional build checks complete canonical content recipes with one and 32 parts
through the same constrained prefix decoder and independent final Core parser.

Retained failed runs include an approval-enum constructor mistake, a workflow
fixture initially passing a workflow ID where a graph was expected, and the
review fixture initially using the knowledge command type. These test harness
errors were corrected. One assertion also incorrectly prohibited the existing
safe repair turn after definite pre-dispatch expiry; it now checks the correct
effect boundary. All failed logs remain alongside passing reruns externally.

## Acceptance limits

The planner is an in-process fixture, not a real model. No real provider, API key
or external service was used. The file flow runs through Core rather than the
native GUI. Public-fetch execution and real PDF/Office parsing are separately
implemented routes; this checkpoint's new end-to-end composition fixture uses
UTF-8 files. It does not qualify semantic summarization/comparison, structured
document editing, arbitrary scalar/path bindings, conditional ordinary plans,
unfamiliar-app behavior or general goal success.

A separate current-source Mac development package is generated under the
external QA directory. The existing app is not replaced while its native access
handoff is pending. Computer use reported the desktop locked, so the new package
has not been launched and the owned native-control fixture remains unqualified.
No OS permission switch or Keychain item was changed by this work. The complete
redesign and 22 release gates remain open. The manifest records exact source,
binary and external-artifact hashes and the validation totals.

## Final checks

- Default workspace/all-target tests: **732 passed, 0 failed, 53 ignored**.
- Optional Core (`qwen35-worker-generate,qwen35-evaluation`): **494 passed,
  0 failed, 9 ignored**. These suites overlap.
- Strict all-target workspace and optional Core Clippy pass.
- SDK 26.5/native SwiftPM development packaging and deep/strict ad-hoc signature
  verification pass. The separate final package has not been launched.
- Format, patch whitespace and repository checks pass. Release definitions are
  valid and **22 qualification gates remain unfinished**.

Final test/build sessions finished with exit zero; failed runs are retained. The final package follows
the last source/test change. Logs and binaries remain outside the source folder;
only this record and its manifest are stored in the checkout.
