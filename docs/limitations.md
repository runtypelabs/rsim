# What a passing result leaves open

Use these questions before acting on a report.

| Question | What to check | Where to stop |
| --- | --- | --- |
| Did a model choose the action? | The [mock](../crates/rsim-core/src/llm.rs) follows rules. The synthetic examples exercise the harness and SQL. | No genuine model evaluation report accompanies these examples. The [optional smoke test](evaluation-design.md#what-would-count-as-model-evidence) is a separate task, not evidence for these prompts. |
| Could the agent reach this state? | Check [replay scope](replay-semantics.md) and the restored turns. | A recording fixes part of the history. Don't infer the probability of reaching it. |
| Did the right thing happen? | Compare [grader decisions](grader-validation.md) to known outcomes, including prohibited writes. | An observed call is not a committed write. A critical check can veto a known failure, not detect an untested one. |
| Do the cases represent deployment? | Examine source grouping, selection and [missing scores](missing-data.md). | The [release rule](statistical-methods.md) cannot establish independence or correct a biased sample. Don't select and confirm on the same cases. |
| Is the result precise enough? | Inspect the interval and abstentions, not just the sign of the delta. | A [calibration](calibration.md) pass doesn't promise power. Neither repeated trials nor [reuse](cost-optimization.md) create new sources. |

## Local does not mean isolated

The [dispatcher](../crates/rsim-core/src/intercept.rs) only sees routed calls.
An external agent can still reach its own clients. Use test credentials and
isolated services, and inspect commands and hooks before running them.
Providers can receive data and charge for requests. Keep traces, packs and
reports private: a provenance digest links content but does not anonymize it.
