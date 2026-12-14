# Statistical validation

This document says what rsim's statistical decisions claim, how the validation suite
checks each claim, and how to reproduce every number. The suite lives in
`crates/rsim-core/src/calibration/` and runs through `rsim calibrate --suite`.

The latest extended run is checked in as
[statistical-validation-report.md](statistical-validation-report.md).

## Commands

| Tier | When | Command |
|---|---|---|
| Exact and fast | Every change (part of `cargo xtask check`) | `cargo nextest run -p rsim-core -E 'test(/calibration::/)'` |
| Fast, through the CLI | Every change (part of `cargo xtask check`) | `cargo nextest run -p rsim -E 'test(/statistical_validation::/)'` |
| Fast, with a report | On demand | `rsim calibrate --suite fast --out target/validation` |
| Extended | Nightly and before a release | `rsim calibrate --suite extended --out target/validation` |
| Smoke | Unchanged six-regime check | `rsim calibrate` |

`--out DIR` writes `validation.json` (schema `rsim-statistical-validation/v1`) and
`validation.md` (tables of power, error and coverage by effect and sample size).
`--json` prints the same JSON. The exit code is 0 when every gating check passes and 1
otherwise. `--replications N` and `--seed S` override the defaults (fast 60, extended
5,000, seed 3390159015). To reproduce the checked-in Markdown, use the pinned toolchain and
lockfile on the same platform. No model, key or network is needed once crates are cached:

```sh
cargo build --locked --offline -p rsim --bin rsim
RSIM_OFFLINE=1 target/debug/rsim calibrate --suite extended --out target/extended
cmp target/extended/validation.md docs/statistical-validation-report.md
```

The report repeats the settings. Each cell has its own stream derived from seed and cell ID;
changing worker order does not change draws. RNG or floating-point behavior may differ across
platforms or dependency versions. The extended tier draws about four million samples.
Smaller `--replications` runs are for debugging, not equivalent evidence.

## What is claimed

rsim makes three separate claims. The suite tests each against its own null hypothesis
and never lets evidence for one stand in for another.

**Mean claim** (`decision.margin = m`, reported as `within_5pp` for `m = 0.05`). The
estimand is the equal-source mean `μ`: the average over independent sources of each
source's mean pass difference, candidate minus baseline. An approval is false when
`μ ≤ −m`. A regression is false when `μ ≥ −m`. The rule reads only counts of sources:
with enough sources that `(1 − m)^n ≤ tail` it approves when the binomial lower tail of
the number of harmed sources is at most the tail (harm incidence); with fewer it
approves when no source is harmed and `(1 − m)^n / 2^improved ≤ tail` (mean-loss
product). The product branch bounds the mean only. It makes no claim about how many
sources are harmed.

**Sign claim** (no margin, reported as `better`). A source is *improved* when every pair
improved and *harmed* when any pair regressed. An approval is false when sources are no
more likely to be improved than harmed, which holds whenever `μ ≤ 0`. A regression is
false when sources are no more likely to lose every pair than to win any.

**Precommitted family.** With `K` candidates fixed before the run, each uses the error
rate `0.05 / K`. The claim is about the family: the chance that *any* candidate is
falsely approved, and the chance that the run as a whole reports an approval it should
not. The family must be fixed in advance; the suite's `peeking` control shows what
choosing after seeing data costs.

| Quantity | Value |
|---|---|
| Family error rate | 0.05 |
| Tail per decision, sign claim | `0.05 / K / 2` |
| Tail per decision, mean claim | `0.05 / K` |
| Each side of the reported interval | full one-sided claim tail, split equally between the two bounding methods |
| `BETTER` / `WORSE` label, each | at most `0.05 / K` |
| Eligibility | at least 6 effective sources (Kish) and 10 pairs |
| Search pruning, all looks together | at most `1 / (20 K)` when `μ ≥ 0` |
| Pilot designs | each tail halved; never approve |

These are the production constants. The suite reads none of them from the production
code: `calibration/reference.rs` restates them and the rule with no import from the rest
of the crate, and the tests compare the two.

## Guarantees and stress tests

Every population is labelled as one or the other, in the code (`Guarantee`), in the JSON
and in the report.

A **fixed-design guarantee** is a population that meets the rule's assumptions:
independent sources, a design and family fixed before the run, every scheduled pair
scored. Here every error bound is gating. One failure fails the suite.

A **stress test** breaks an assumption on purpose. The suite reports what happens and
gates only what the engine promises anyway:

| Stress population | Broken assumption | Gated | Reported only |
|---|---|---|---|
| `hidden_failures` | 80% of candidate failures come back unscored | false approval | regression, coverage, labels |
| `adaptive_pilot` | a pilot picks the number of trials | no approval is ever issued | regression rate, cost |
| `early_stop_looks` | the search heuristic stops early | no approval; false pruning at most `1/(20K)` | regression rate, cost |
| `dependent_sources` | every three source labels repeat one draw | nothing | all rates, to show the inflation |

`dependent_sources` is expected to exceed the nominal rate. No procedure that reads only
source labels can detect copied sources; the report shows the size of the error so the
assumption is not taken on trust.

An adaptive design runs a number of trials that depends on the data, and the sign
claim's "every pair" and "any pair" depend on that number. The adaptive populations are
therefore judged against the mean only: a regression is false when `μ ≥ 0` (or `μ ≥ −m`),
which implies the sign null at any trial count.

Every rate that lands significantly beyond its bound without being gated is listed in
the report under "Reported, not gated".

## Three layers

### 1. Exact enumeration

For a small design the set of possible observations is finite. Fix `n` sources and a
short list of outcome patterns a source can show (for example win, tie, loss on each
trial). Every way to split `n` sources among the patterns is one table. The suite runs
the **production** path (`evidence::assess_scheduled`, the release status and the
reported interval) on every table, then gives each table its exact multinomial
probability under a population. The probability of a decision is a sum, with no
sampling error.

Each case reports, over a grid of populations on the simplex of pattern shares (step
0.01 for two patterns, 0.05 for three, 0.2 for six):

- the largest false approval and false regression probability, each of which must not
  exceed the tail;
- the largest probability that each side of the interval misses `μ`;
- the decision probability at named populations, beside the same number from the
  reference rule (sums of floating-point masses, accurate to about `1e-12`);
- whether production and the reference rule agree on every table, interval presence
  and both bounds (to `1e-9`); `not_issued` records probability mass without an
  interval at each named point (pruning has no interval);
- `decisions`, one letter per table in enumeration order (`A` approve, `R` regress,
  `-` abstain), so two runs or two implementations can be compared table by table.

A grid is a search, not a proof of the supremum. Boundaries may fall between grid points. The enumeration is exact only for populations built from the listed
patterns.

| Case | What it pins down |
|---|---|
| `sign/sources=6`, `=12`, `=24` | Sign claim at the eligibility floor and above; at 12 sources, power 0.8418 when 60% of sources improve and none is harmed |
| `sign/two-trials` | All six two-trial patterns, including sources that win one trial and lose the other |
| `margin/harm-incidence` | Binomial branch at 60 sources; false approval peaks at `0.95^60 = 0.0461` |
| `margin/mean-loss-product` | Product branch at 12 sources; with 10% harmed and 90% improved it approves with probability `0.9^12`, which is allowed because `μ > 0` |
| `duplication/500-pairs`, `/510-pairs` | See below |
| `rare-harm/sources=30`, `=60` | See below |
| `skewed-severity` | See below |
| `missing-loss` | See below |
| `pruning/single-look` | Search pruning at 8 sources: `1/256` for coin-flip sources, never above `1/20` when `μ ≥ 0` |

Five fixed datasets complete the layer: six clean wins approve alone and abstain in a
family of two; a candidate with 19 single losses and 100 wins in one source is not
pruned; six singleton sources beside one source of 50 pairs abstain (1.25 effective
sources); and the zero-failure bound equals `1 − 0.05^(1/n)` and is withdrawn after one
failure.

### 2. Fast seeded tests

The fast tier draws 60 seeded replications of every population at 12 and 60 sources and
three or four effects. It catches large mistakes, not subtle inflation. See the
`detectable` value per upper-bound check in JSON, not just the minimum over checks
in Markdown. At 60 replications the suite has little sensitivity near nominal rates.

### 3. Extended benchmarks

The extended tier runs the same checks at 12, 30, 60 and 120 sources, seven or eight
effects and 5,000 replications. This narrows the sampling uncertainty. It still
cannot exclude smaller departures or guarantee performance outside the grid.

Both Monte Carlo tiers call the production path for every replicate: the release rule
through `evidence::assess_scheduled` with the design contract from `Contract::for_run`,
the design veto, `comparison::run_release` for the whole-run status of a family, the
direction label, the paired cluster test, the pruning heuristic at each look and the
pilot's `trials_to_settle`. As in the scheduler, the pilot uses the unhalved planning
alpha before the final contract applies its adjustment. A seeded bridge test checks
the harness against `compare_variants_measured`, `apply_design_vetoes` and `run_release`
for every regime. It compares the observed panels at the selected stopping times;
it is not an end-to-end test of scheduling, caching or provider failures.

## Populations

Each population is generated at several sample sizes and true effects. The effect is
the equal-source mean unless noted.

| Population | Probes | Design |
|---|---|---|
| `independent_bernoulli` | basic correctness | independent arms, one pair per source |
| `correlated_pairs` | pairing efficiency | arms share 95% of their randomness |
| `repeated_trials` | pseudoreplication | five identical trials per source |
| `rare_catastrophe` | tail sensitivity | sources tie or, rarely, fail outright |
| `heterogeneous_sources` | population coverage | thirds of sources at the effect and 30 points either side |
| `unequal_sizes` | weighting, effective information | a fifth of sources hold six scenarios and gain |
| `hidden_failures` (stress) | selection bias | 80% of candidate failures unscored |
| `near_perfect_baseline` | boundary behaviour | baseline passes 99% |
| `many_candidates` | family-wise error | eight candidates share one baseline |
| `adaptive_pilot` (stress) | sequential validity | two-trial pilot of four |
| `early_stop_looks` (stress) | sequential validity | pruning after each of two looks |
| `stochastic_model` | trial allocation | three independent noisy trials per source |
| `deterministic_model` | degenerate variance | every trial repeats one fixed outcome |
| `dependent_sources` (stress) | broken independence | each draw copied to three sources |

## Metrics

Each JSON cell reports the nominal tail, truth, approval, regression and abstention,
plus mean episodes run and planned. A decision counts as error or power according to
the cell's null. `Rate` includes pointwise 95% Clopper–Pearson Monte Carlo limits,
not simultaneous bounds. Direction labels and paired conclusions are measured on
the first claim only; unmeasured fields are omitted, not zeros.

Coverage gives `issued` and `replications`. On each side `issued_and_miss` divides
misses by all replications; `miss_given_issued` divides by issued intervals only.
The latter and mean width are null if none were issued. For example, the default fast
`hidden_failures` within-margin row at 12 sources and −0.60 has two lower misses:
2/60 jointly, 2/57 among issued intervals. Neither is gated on stress rows.
Fixed designs gate the joint event and separately require zero nonissuance
(`interval_issued`). The exact layer also counts joint misses, not conditional rates.

In `many_candidates`, single-candidate decisions, intervals and labels refer to
candidate 0. Labels use 0.05/K, and the one-sided interval tail is 0.05/K for mean,
0.025/K for sign. There is no simultaneous coverage claim. `family_any_approved`
and `run_approved` measure family events across all candidates, with all nulls true
on family error rows. They do not test mixed nulls or post-selection.

## Monte Carlo policy

The retired check allowed `alpha + 0.025` regardless of replications, so a rule with
twice its nominal error could pass forever. That floor is gone from the smoke suite
(`monte_carlo_allowance` is now `alpha + 3` standard errors and shrinks with
replications), and the validation suites use the policy below.

**Acceptable inflation is zero.** A bound is a bound. The only allowance is for
sampling error, and it is explicit:

- **Error bounds.** A check fails when an exact one-sided binomial test rejects "true
  rate ≤ allowed rate" at the per-check level.
- **Usefulness.** Where the reference calculation gives a decision probability of at
  least 0.8, the production rate must not be significantly below 0.8. A procedure that
  never decides fails every one of these.
- **Agreement.** Where the reference calculation gives the exact decision probability
  (independent, complete, equally sized sources), the observed count must be consistent
  with it in a two-sided exact test. This catches a rule that is too conservative as
  well as one that is too liberal.
- **Simultaneous tests.** For one prespecified run, Bonferroni bounds the probability
  of rejecting any true null among counted tests by 0.001, assuming independent
  replications within each test. `policy.checks` counts every gating Monte Carlo
  cell test plus each Monte Carlo control's production rerun, even with overlapping
  samples. Each gets `policy.per_check_level = 0.001 / policy.checks`; agreement
  spends this once via a doubled smaller tail. Exact checks use no sampling budget.
  Ungated diagnostics, repeated suite runs and the probability of failing to detect
  an invalid control are outside this bound. This is not a bound on all suite failures.
- **Resolution.** For an upper-bound check `detectable` inverts the exact rejection
  count at 90% power. A value of 1 can also mean no count rejects, e.g. with very few
  draws. A passing test is not evidence of equivalence to the nominal rate.

## Counterexamples from the review

**Duplicated trials (500 against 510 pairs).** The retired interval switched methods at
500 pairs, and pooled-pair methods count every repeated trial as new evidence. Ten
sources with 50 or 51 identical trials each are the same ten observations.
`duplication/500-pairs` and `duplication/510-pairs` enumerate all 66 tables of each:
production makes the same decision on every table, and the false approval probability
for coin-flip sources is `11/1024 = 0.0107` in both. The `pooled_pairs` control approves
43% of the time on the same tables. `rsim run` shows the same end to end
(`statistical_validation::duplicating_trials_changes_no_release_decision_end_to_end`).

**Rare binary harm.** 6% of sources fail outright and the rest tie, so `μ = −0.06`,
beyond a five-point margin. With 30 sources production never approves. With 60 it
approves with probability `0.94^60 = 0.0244`. A normal-approximation interval sees no
variance on all-tie samples. Its worst null approval rate on the grid is about 21% at 30 sources (`wald_interval`
control).

**Skewed source severity.** The same mean loss of four points can come from 4% of
sources losing every pair or 8% losing one pair in two. Production approves the first
with probability `0.96^60 = 0.086` and the second with `0.92^60 = 0.0067`: the
harm-incidence rule answers to how many sources are harmed, and is correspondingly
conservative about mild, widespread harm. Past the margin (6% losing every pair) it
approves with probability 0.0244. The lower interval bound misses `μ` at most 0.8% of
the time on this grid; the `wald_interval` control misses 19%.

**Missing losses.** 100 sources tie, except that each loses with some probability and
every loss comes back unscored. Dropping unscored pairs (`complete_case` control)
can approve even when losses are common. Production counts each unscored pair as a loss and approves with
probability `P(Bin(100, 0.05) ≤ 1) = 0.0371` at the margin, and below `1e-8` when 20% of
sources lose.

**Clustered pruning.** Nineteen sources each lose one pair in a hundred and one source
wins all hundred. Counting harmed against improved sources would drop the candidate;
its pooled difference is +81 pairs. Production keeps it (`sign_count_pruning` control
drops it).

## Negative controls

A statistical test suite is only evidence if a wrong implementation fails it. Each
control is a known mistake run through the same harness. The suite fails if production
fails the named check or the control passes it.

| Control | The mistake | Must fail |
|---|---|---|
| `pooled_pairs` | every pair is its own source | false approval on duplicated and repeated trials |
| `wald_interval` | mean ± normal quantile × standard error | false approval under rare harm; lower-bound coverage under skew |
| `complete_case` | unscored pairs are dropped | false approval under missing losses and hidden failures |
| `unadjusted_family` | each of eight candidates tested at the single-candidate tail | family-wise false approval |
| `peeking` | stop at the first source count that approves | false approval |
| `sign_count_pruning` | prune on counts of harmed against improved sources | the clustered pruning dataset |
| `no_interval` | omit only the within-margin interval, keeping decisions | exact reference agreement and fixed-design issuance |
| `always_abstain` | never decide | power, in the exact layer and by Monte Carlo |

Monte Carlo controls run a fixed number of replications (60 to 2,400), independent of
`--replications`. A missed control fails the suite. Detection probabilities depend on
the alternative and sample size; the suite does not guarantee a detection rate.

## Inference paths

The suite lists every production path that turns data into a statistical statement and
names the checks that calibrate it. A path with a claim and no check fails the suite.

| Path | Status | Calibrated by |
|---|---|---|
| `release/sign-test` | guaranteed | exact sign cases, duplication cases, `false_approval` |
| `release/harm-incidence` | guaranteed | `margin/harm-incidence`, `rare-harm/sources=60`, `skewed-severity`, `rare_catastrophe` |
| `release/mean-loss-product` | guaranteed | `margin/mean-loss-product`, `rare-harm/sources=30`, `deterministic_model` |
| `release/regression` | guaranteed | `false_regression`, `regression_power`, exact cases |
| `release/eligibility` | guaranteed | uneven-sources dataset, `unequal_sizes` |
| `release/missing-results` | safeguard | `missing-loss`, `hidden_failures` |
| `release/family` | guaranteed | family datasets, `family_false_approval`, `run_false_approval` |
| `release/adaptive-veto` | safeguard | `adaptive_pilot`, `early_stop_looks` |
| `interval/source-mean-bound` | guaranteed | `interval_issued`, `coverage_low`, `coverage_high`, `skewed-severity` |
| `label/direction` | guaranteed | `label_false_better`, `label_false_worse` |
| `paired/cluster-sign-test` | guaranteed | `paired_false_difference` |
| `search/pruning` | guaranteed for one look; heuristic across looks | `pruning/single-look`, pruning dataset, `false_prune` |
| `critical/zero-event-bound` | guaranteed | zero-event dataset |
| `metrics/cluster-bootstrap` | descriptive | `metric_interval_miss` (reported, never gating) |
| `plan/normal-approximation` | not inference | plans a sample size; decides nothing |

## Reference calculations

`calibration/reference.rs` is written from the definitions and imports nothing from the
rest of the crate: binomial tails by a recurrence outward from the mode, Clopper–Pearson
bounds by bisection, the release rule, the eligibility test, the interval, the pruning
score, the zero-failure bound and multinomial enumeration. The tests check it against
closed forms worked by hand (`1/64`, `11/1024`, `0.95^59`, `0.841788`, and so on) and
against the production tails. The exact layer then requires production and the
reference to agree on every enumerated table.

## What the suite found, and what it does not show

- **The interval and the direction label describe scored pairs only.** In
  `missing-loss` the reported interval misses `μ` almost surely when the losses are
  the pairs that go unscored, and in `hidden_failures` the lower bound misses in up to
  62% of samples and the label reads `BETTER` in up to 98% of samples for a candidate
  that is not. The release rule is unaffected: it counts each unscored pair as a loss,
  and its false approval rate stays gated in both populations. `CHANGELOG.md` already
  states that the
  interval neither approves nor vetoes with missing results. The suite reports these
  rates without gating on them. This was measured on the functions `comparison` calls
  for a comparison that still has unscored pairs (a saved diff with rows missing, for
  example); a run with a scoring error reports `ERROR` and no interval. Read an
  interval or label beside a non-empty `observed.missing` as a description of the
  scored pairs.
- **The bootstrap interval for metric differences is descriptive.** At 12 sources its
  two-sided miss rate was measured at about twice its nominal 5%. It is reported and
  never gated, and nothing reads it for a decision.
- **The mean claim has little power against scattered noise.** The harm-incidence rule
  approves only when few sources show any loss. With independent noisy trials most
  sources show at least one, so the rule abstains even when the candidate is better on
  average. The curves for `stochastic_model` and `independent_bernoulli` show this.
  It is a cost of the rule, not an error, and the suite gates power only where the
  reference calculation says the rule should decide.
- **Fixed-design guarantees say nothing about broken assumptions.** The stress
  populations show the direction and rough size of the damage. They are not bounds.
- **A grid and a sample are not a proof.** The exact layer proves the bound for each
  enumerated table set and each grid point. The Monte Carlo tiers bound what they
  would have detected, and say so per check.
- **The pruning bound is checked per look and across the scheduled looks of the stress
  population.** It is a search heuristic and never feeds an approval.

## Changing the suite

A new inference path needs a row in `PATHS` (`calibration/benchmark.rs`) naming a check
that exists, or the suite fails. A new population is one entry in `REGIMES`
(`calibration/population.rs`); a new counterexample is one entry in `cases()`
(`calibration/exact.rs`). Do not widen a bound or a level to make a check pass: a
failing check is a finding about the rule, the reference, or the assumption that
separates a guarantee from a stress test.
