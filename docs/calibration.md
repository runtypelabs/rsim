# Check the decision rule with simulated outcomes

From a built checkout, run:

```sh
RSIM_OFFLINE=1 RSIM_PRICING_SOURCE=none target/debug/rsim calibrate --replications 300 --json
```

The [simulation](../crates/rsim-core/src/calibration.rs) generates paired
pass/fail observations, not conversations. It feeds them into the
[source rule](statistical-methods.md#release-rule) with a margin. Keep
`config`, including the seed, with the per-regime counts.

* For identical arms, `false_rejection_rate` counts regressions divided by
  all replications. `power` here is the fraction meeting the margin.
* For loss at the margin, sparse regression, unequal source sizes,
  differential missingness and an adaptive pilot, `false_approval_rate`
  counts `decision_met` outcomes divided by all replications. The missingness
  case drops candidate scores preferentially on losses. The pilot chooses
  how many trials to use after seeing the first three.

Each rate under test must be at most `max_allowed_error`. With `R` replications
and error rate `α`, that's `max(α + 3√(α(1−α)/R), α + 0.025)`: three Monte
Carlo standard errors at the target rate, with at least 2.5 points of slack.
At `R = 300`, `α = 0.05` the limit is about 0.08775.

## Read the abstentions

With the default seed and five-point margin, all six pass (`all_passed`,
exit 0). Identical arms give 2 decisions met, 0 regressions and 298
insufficient. Each other regime gives 300 insufficient. Zero observed errors
can coexist with very little ability to decide. A failed regime (exit 1)
merits investigation with the same seed, not rerolling until it passes.

This checks specific simulated designs, not coverage for your population,
[grader accuracy](grader-validation.md) or the safety of adaptive selection.
