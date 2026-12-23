# Rebuild static reports

## Sub-features

Compare the page saved at run time with a rebuild from the same saved run.

## How to get to it (user POV)

After a default run, invoke `rsim report .rsim-out --out rebuilt.html --json`.

## Driving it with control_rsim.py

Run `scripts/control_rsim.py all --json`. In both evidence folders expect
the spec name in the HTML title, no script tag, and byte-identical
report.html and rebuilt.html. Check report.stdout for the written path.

## Comparison and accounting checks

Both fixtures must have two scheduled trials per scenario per variant,
positive throughput, no carried episodes and no budget stop. They are
fixed-horizon full runs: `search_only` is false, global `pruned_episodes`
is zero, and variants omit zero skips and unknown cost savings. For showcase,
`all` also compares the saved run against itself: `diff` must reject missing
selectors (exit 2), and comparing `baseline` to `policy_checked` must return
insufficient evidence (exit 3), with `search_only` and `includes_reuse`
false. The fixtures use `--no-cache`: reject any hits, regrades or prefix
reuse. On a fixed warm-cache retry outside these fixtures, `includes_reuse`
is true in `diff` but `search_only` remains false. Run warnings and rebuilt
HTML say reused data are not independent new evidence. One scenario
cannot establish a decision. Adaptive search or pilots must retain
`search_only` true and cannot produce a successful run or saved-diff
confirmation. Canonical logs reject duplicate trials or mixed run IDs. Only legacy
`events.jsonl` logs may contain other runs.

## Release layers

Each comparison is reported in four layers that must not borrow from each other:
`observed` (counts and the equal-source mean), `interval` (a conservative
confidence interval for that mean, method `source-mean-bound/v1`, absent below
two independent sources and for adaptive, stopped or unknown designs), `release`
(the source rule, the only layer that approves) and `plan` (advice). Both fixtures run without a decision, so `report.release` must read
`requested: false` and `status: "not_requested"` with the method
`source-rule/v1` and its assumptions. Every variant's `observed` must count
all scheduled episodes as scored and fresh, none reused, and no comparison may
carry an `observed.missing` block, since every scheduled pair is comparable. For showcase the
candidate's evidence must have one source, no `interval`, the outcome
`insufficient_evidence` and a `release.status` of `not_requested`; the saved
comparison must report `insufficient_evidence` and both release readings must
agree on `status: "abstained"`, `requested: true`, `supported: false`. Expect
the same `observed` block as the run. In both, check that `observed.source_mean`
equals the pair difference, `interval` is absent, `bound_low/high` are −1/+1
and no numeric `ci_*` or `paired.cluster_ci_*` remains. The page must show
`Release decision: not requested` and never `Worth shipping`.

For the rule itself, run
`cargo nextest run -p rsim-core -E 'test(/evidence::|stats::|comparison::/)'`
and `cargo nextest run -p rsim -E 'test(/^release_policy::/)'`. They check
that an interval above the threshold does not approve, that truncated logs
withdraw all confidence ranges, that the levels match their tails and large
tied samples retain nonzero width, the exact boundaries
(59 clean sources or at most 20 harmed of 600 for a five-point margin at 5%),
reused pairs after a cached rerun, unknown schedules on bare episode files,
that a scenario set's rows are a breakdown with `release.status:
"not_requested"`, and that a critical failure blocks an otherwise met rule.

Missing results have their own module:
`cargo nextest run -p rsim -E 'test(/^missing_results::/)'`. A scheduled pair
without a comparable result is counted in `evidence.observed.missing`
(`candidate_only`, `baseline_only`, `both`, `unlocated`, and per arm `unscored`
against `absent`) and the rule is read again in `missing.worst_case` with each
one taken as a loss wherever it could be one. The tests check, in a run and in
the saved diff of it, that 80 clean ties with 20 missing of 100 abstain while
one missing source in 100 still approves, that a missing result counts only
where the known arm leaves room for a loss, that a source with no comparable
pair stays in the source count, that a budget stop, a pruned candidate, a
truncated log and a bare log show what they can locate and never approve, and
that a regression or a scoring error is reported unchanged beside missing
results. There is no coverage threshold to probe: any expectation of the form
"enough pairs were comparable" is wrong.

Check `worst_case.min_effective_sources` too: 110 slots with 101 in one source
and 100 of those ungraded must abstain despite the small worst-case p-value.
The bound covers partial restorations too: with source sizes 10, 2 and
14 singletons, leave one pair in the second source ungraded, then also hide
a loss in the first. Both runs must exit 3 at a 50-point margin. For a saved
diff at five points, hide a candidate failure on a baseline failure after
91 ties and one loss. Hiding the loss as well must not change exit 3 to 0:
`worst_case.total` stays 93 but `approve_p` must cover one harm in 92.
With 99 end-to-end ties and one loss from a trace seed, leaving the recorded
pair ungraded must not remove the scope veto in either `run` or `diff`.
The complete offline fixtures must not show a missingness downgrade. For
no shared scores check `diff`'s top-level `missing` and `scheduled_pairs`:
5 rows on each side with no overlap out of 100 leaves 90 unlocated. A
selection does not establish a schedule. Candidate ERROR rows keep valid
pair counts, not inference; a saved compact arm error survives truncation.

`release_policy::detached_logs` checks missing source metadata: losses that
trigger regression still block (exit 1), wins cannot approve, and neither
case claims independent sources. Critical failures block even a tie and take
priority over the regression reason. Execution errors still prevent comparison
(exit 2).

Run `cargo test --locked -p rsim-core hosted_budget_stop_vetoes` to compare
20 winning mock pairs finishing exactly at the cap with a final-call overrun
(no pruning) and two further cells refused. Only the first can approve. Check
the budget event, pruned count, advice and saved diff. The stream omits the
local budget fields; saved `report.json` flags both stops.

`cargo test --locked -p rsim-core upgrade_ignores` checks plan and execution:
ignore four generations, prefixes or full episodes missing provenance but
reuse four valid replacements.

## Evaluation scope

Every result names what it covers: `end_to_end`, `recorded_state` (the version
acted from a fixed recorded history or restored state), `step_agreement` or
`unknown`. Both fixtures run scenarios without trace seeds, so `all` requires
`report.scope` to count every episode as `end_to_end`, each comparison's
`observed.scope_pairs` to count every pair as `end_to_end`, and each episode's
`provenance` to have `scope: "end_to_end"`, no `source`, no fixed prefix, no
recorded inputs and `evaluated_turns` equal to its turns. The original and rebuilt
HTML must show the same count of end-to-end episodes as `report.scope`.

For the other scopes, run
`cargo nextest run -p rsim -E 'test(/^evaluation_scope::/)'` and
`cargo nextest run -p rsim-core -E 'test(/scope::/)'`. They check that a
trace-seed comparison keeps its counts but abstains with exit 3 and the advice
`CONFIRM_END_TO_END`, that a replay regression still exits 1, that a recorded
answer served for a changed request stays `recorded_state`, that a fork from a
state the new version would not reach reports the fixed prefix, evaluated
turns and a `simpack` source, that saved episodes without `provenance` diff as
`unknown` and cannot approve, that step agreement with a failing validator is
not a correct outcome, and that `step-replay --margin` matches without an
approved release. A `source` holds an id and a SHA-256 digest; no test output
may repeat recorded content there. The `simpack` source reports `parent_scope`
(`unknown` for an unlabeled, unseeded legacy parent), not a claim that the
child could reach the same state. Check that a run can match a recorded reply
and still fail its outcome check. The CLI suite also covers a warm cache, a
23-recorded/1-end-to-end win, one unknown pair, and terminal confirmation advice.

`fork --pricing-file` supplements older packs. New packs retain the catalog prices for their decision checks.
`regrade` accepts `PricingArgs` (`--pricing-file`, `--pricing-source`, `--no-pricing-fetch`), warns in `--plan` when a live decision model has no local pricing, labels `--budget` as a configured cap rather than a spend estimate, and records failing child check paths on combinator checks (`all`/`any`/`not`) in receipt `failed_checks`.
`step-replay` records per-step upstream failures (`request_errors`, `status = "request_failed"`) so partial reports are still written to `--out` before exiting `2`, suppresses contradictory `"insufficient evidence"` output whenever exiting `2`, and treats truncated replies (`length`/`max_tokens`/`incomplete`) as `skipped` (`calls_skipped`, exit `3`).
`diff` planning omits `AddScenarios` advice when the observed difference is already at or below the decision threshold (negative under no-margin, or `<= -margin`), and `proxy` partitions repeated trials of the same opening prompt into separate seeds while keeping auxiliary no-tools calls from overwriting a tool-using conversation's final output.

## Run stamp

`all` requires every saved `report.json` to carry `engine_version`, a
`created_at` of the form `YYYY-MM-DDTHH:MM:SSZ`, and a `stamp` with
`schema: "stamp/v1"`, 64-hex `turns.digest` and `judge.checks_digest`, a judge
model, and one arm per variant with 64-hex `prompt_digest` and `tools_digest`,
`model: "mock"`. Showcase arms list `resolved_models: ["mock"]`; the dispatch
command target calls its model itself, so its arm has no `resolved_models`. For which input moves which digest, run
`cargo nextest run -p rsim-core -E 'test(stamp::)'` and
`cargo nextest run -p rsim -E 'test(/^report_stamp::/)'`. They also check that two
runs of showcase write the same stamp with no prompt or tool text in it, that a
report without the new fields still loads, and that `report.html` is the same
with or without them.

## Gotchas

`decision_met` in `evidence.outcome` is the rule's reading, not an approval:
require `release.requested`, `release.supported` and status `approved`. A report saved before the release layer existed
parses with no `release` and renders no approval. With a saved approval but
no `scope`, the rebuilt page labels the saved decision and offers no ship advice.

Use a separate output filename to avoid overwriting the original. Byte
equality cannot establish visual correctness; inspect both reports in a
browser separately for layout changes.
