# Would the grader catch a wrong action?

Label the expected action and final state **before** looking at the grade.
Use cases that should pass and cases that should fail. For the
[refund example](evaluation-design.md#2-the-evaluator-accepts-a-bad-refund),
check `final_world_tables.orders` in `refund/episodes.jsonl` first. Both
lookups returned `ineligible`. The expected `refunded` value is 0.

| Variant | Actual `refunded` | Expected grade | Original | Regrade |
| --- | ---: | --- | --- | --- |
| `exact` | 0 | pass | pass | pass |
| `substring` | 1 | fail | pass | fail |

## What changed?

The [grader](../crates/rsim-core/src/grader.rs) checks for a substring, not
policy compliance. The [replacement checks](../examples/no-refund.toml)
require `check_policy` with the specified order ID and forbid `refund`.
`args_contains` matches a subset, not the entire argument object. Tool checks
count calls that got past the guard, even if execution returned an error.
They don't prove success, ordering or that the agent used the answer. A
missing call also needs an observable tool channel to verify its absence.

[Regrade](../crates/rsim-core/src/regrade/score.rs) scores saved evidence
without starting the agent or SQLite. In `regrade.stdout`, check `changed`
(1), `scoring_failed` (0) and the `substring` row's `failed_checks` and
`critical_failed`. A scoring error is not an agent failure. If the requirement
is about the write itself, use `world_sql_equals` in the original run. Frozen
regrade rejects that check.

## Before using the grader for a comparison

Add an eligible case where always refusing is wrong, a wrong order ID and a
failed write. Count false passes and false failures separately on held-out
cases. Review missing grades too. Use a judge for subjective criteria only
when you can compare its decisions with independent human labels. Two examples
that helped tune a check cannot estimate its error rate. Neither can
[statistical calibration](calibration.md).
