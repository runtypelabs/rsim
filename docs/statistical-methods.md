# Read a release decision, not just the delta

From a checkout, run:

```sh
scripts/control_rsim.py build
RSIM_OFFLINE=1 RSIM_PRICING_SOURCE=none scripts/control_rsim.py lessons --json
```

For each row, inspect `<name>.json` (input), `<name>/report.json` and
`<name>/run.json.log` in the evidence directory. Like the [CLI tests](../crates/rsim-cli/tests/release_policy.rs),
the [generator](../scripts/control_rsim.py) names the passing arms in each
message. One pair per scenario exercises the arithmetic. These scripted
outcomes are **not** an independent sample of customer behavior.

| Name | Candidate wins / losses / ties | `release.status` | Exit | Why |
| --- | --- | --- | ---: | --- |
| `improved` | 12 / 1 / 0 | `approved` | 0 | Supported superiority |
| `regressed` | 1 / 12 / 0 | `blocked` | 1 | Reverse test detects harm |
| `small` | 1 / 0 / 0 | `abstained` | 3 | One source; no interval |
| `missing` | 0 / 0 / 80 | `abstained` | 3 | 20 more pairs ungraded; five-point margin |
| `critical` | 12 / 1 / 0 | `blocked` | 1 | Same as `improved`, but the one loss is critical |

Compare `variants[1].evidence` with the **whole run's** `release`. In
`critical`, the test still says `decision_met`, but `next_step.action` is
`CRITICAL_CHECK_FAILED`. Require `requested: true`, `supported: true`
and `status: "approved"` on the run, not just a favorable test.

## What counts as a source?

Match graded outcomes by (scenario, trial). Subtract baseline pass (0 or 1)
from candidate pass. Average within each `cluster` (by default, scenario) to
get a source difference `d` in [−1, 1]. `observed.source_mean` averages these
`n` differences equally. The pair-weighted `difference` can disagree when
sources have different sizes. Repeating trials cannot add independent sources.

Fix the baseline, candidates, cases, trials and acceptable loss before running.
For `k` candidates the per-direction error rate `a` is `0.05/k` with a margin,
half that without one. An adaptive pilot halves it again but remains exploratory.
The test requires at least ten pairs and six effective sources after rounding. For
source sizes `s`, the effective count is `(Σs)² / Σ(s²)`. This guards against
one source dominating the data. The tests below use `n`, not that count.

## Release rule

[Source-rule/v1](../crates/rsim-core/src/evidence.rs) assumes independent,
identically distributed sources and representative grading. Code each source
as `x = +1` for all wins, `−1` for any loss, `0` otherwise. Thus `x ≤ d`.
Let `W` count all-win sources and `H` count sources with any loss.

* **Superiority.** Under `E[d] ≤ 0`, `E[x] ≤ 0`, so improvement is no more
  likely than harm. Conditional on `W + H`, use the exact upper tail at `W`
  of a fair binomial with that many trials. In `improved`, at least 12 wins
  in 13 gives `(13 + 1)/8192 ≈ 0.001709`, below 0.025. Reverse the arms for
  regression (all losses versus any win), as in `regressed`.
* **Margin `m` between 0 and 1.** Test against `E[d] ≤ −m`. If
  `(1−m)^n ≤ a`, use the probability of at most `H` harms in `n` binomial
  draws at rate `m`. This is conservative because the probability of any loss
  within a source bounds its expected loss from above. At five points and
  `a = 0.05`, zero harms in 59 sources suffice; 58 do not.
* **Otherwise**, even zero harms couldn't pass that incidence test. Use only
  the product bound. Under the same null, independence gives
  `E[∏(1+x)] ≤ (1−m)^n`. Any harm makes the product zero. With no harms it
  equals `2^W`, so Markov's inequality gives `(1−m)^n / 2^W` as a tail bound.
  This tests mean loss, not incidence. The choice depends on `n`, `m` and `a`,
  never the observed wins or losses. Approval requires the selected
  p-value or upper bound to be at most `a`.

For margin regression, always use the reversed product. Under `E[d] ≥ −m`,
the reversed code is at most `−d`, so the numerator becomes `(1+m)^n`.
Require no gains and `(1+m)^n / 2^(all-loss sources) ≤ a`. If neither test
meets its threshold, abstain. [Missing data](missing-data.md) can also
withhold approval: the `missing` example fails the partial-restoration check.

## Confidence interval

[Source-mean-bound/v1](../crates/rsim-core/src/stats.rs) targets the average
`μ` of the expected source differences. It needs at least two independent
sources but not identical distributions or independent trials within sources.
For sample mean `D`, split each side's error rate `a` equally between:

* **Hoeffding:** for range width 2 the one-sided tail at distance `h` is at
  most `exp(−n h²/2)`. Set this to `a/2` to get `h = √(2 ln(2/a)/n)`.
* **Product:** independence and the arithmetic–geometric mean inequality give
  `E[∏(1 ± d)] ≤ (1 ± μ)^n`. By Markov, each observed product exceeds its
  corresponding upper bound times `2/a` with probability at most `a/2`.
  Invert for `μ` using `P± = ((a/2) ∏(1 ± d))^(1/n)`.

Take `low = max(D−h, P+−1)` and `high = min(D+h, 1−P−)`. A union bound
covers choosing the tighter endpoints: at least `1−a` per side, `1−2a`
together. One candidate gives 90% together with a margin, 95% without.
Dividing by `k` protects the planned candidate family at those joint levels.

With 59 ties at `a = 0.05`, the interval is about ±6.1 points even though
the rule meets a five-point margin. Conversely, partial gains can lift the
interval without earning any all-wins credit. The interval neither approves
nor vetoes. With gaps it describes only sources with matched grades.

## Limits

* `BETTER` and `WORSE` require six sources and ten pairs, then the direction
  range (`ci_low`/`ci_high`, two-sided `1−0.05/k`) excluding zero or the
  corresponding superiority test. Each route spends `0.025/k` per direction,
  so the union bound is `0.05/k` per wrong direction under the rule's assumptions.
  These labels are screens. Metric bootstraps and set breakdowns are exploratory.
* Neither method corrects for peeking, informative selection or choosing a
  comparison after seeing results. Use fresh independent end-to-end data
  after search, not a [replayed suffix](replay-semantics.md). The
  [calibration exercise](calibration.md) tests simulated cases, not power
  or validity on your data.
