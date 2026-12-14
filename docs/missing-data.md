# What could the missing pairs change?

Open `missing/report.json` from the [release examples](statistical-methods.md).
In `variants[1].evidence.observed`, 80 of 100 scheduled pairs are comparable.
The remaining 20 scenarios have no checks on either arm. `missing.both` is
20 and each arm has 20 `unscored`, not 20 failures.

## Locate the gap

* `candidate_only`, `baseline_only` and `both` name the sides **missing** a
  score. For each arm, `unscored` means a finished episode without a comparable
  grade; `absent` means no episode in the log. Check `unscorable`,
  `pruned_episodes` and `budget_skipped_episodes` for context.
* Keep both `report.json` files for `diff`. It uses the union of located
  (scenario, trial) slots and at least the larger saved schedule when both
  counts are known. Any shortfall is `unlocated`, outside the arm counts.
  Without a shared scored pair, look for `missing` and, if known,
  `scheduled_pairs` at the top level. An unknown schedule cannot approve.

## Why 80 clean ties abstain

With a five-point margin and one candidate, the observed harm-incidence
p-value is `0.95^80 ≈ 0.0165`, below 0.05. But a missing pair could hide a
loss unless the baseline failed or the candidate passed. Here all 20 gaps
could hide losses. `missing.worst_case.approve_p` is the probability of at
most 20 harms in 100 draws at 5%, nearly 1. `missingness_downgraded` is true.

The [approval check](../crates/rsim-core/src/evidence.rs) bounds **partial**
restorations too. A source with any gap loses all-wins credit. Each unlocated
slot can remove one improvement and add one harm, up to the located source
count. For incidence, include observed and potentially harmed sources but
omit wholly unobserved, necessarily harmless ones: restoring those could
artificially dilute the harm rate. So the bound need not use `worst_case.total`
as its denominator. The product test uses the observed source count, cannot
approve with possible harm and accounts for a possible switch to incidence.

The [effective source floor](../crates/rsim-core/src/stats.rs) divides the
observed pair count squared by the sum of squared full source sizes, adding
unlocated slots to the largest source. Here `80²/100 = 64`, enough for the
size check but not a remedy for the possible losses.

There is no safe missing percentage. Investigate why grades are missing.
The [bound](../crates/rsim-cli/tests/missing_results.rs) assumes trustworthy
schedules and labels. It cannot recover unrecorded critical failures, fix
selection bias or turn execution and scoring errors into usable results.
