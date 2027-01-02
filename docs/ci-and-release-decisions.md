# CI and Release Decisions

Before running a live suite in CI, preview planned episodes, cache reuse, and estimated cost without calling agents, providers, or external scripts:

```sh
rsim run suite.toml --plan
```

## Exit codes

For `run` (when `[decision]` or `--margin` is set), `diff`, `guards`, `step-replay`, and `calibrate`:

| Exit | Meaning |
| ---: | --- |
| `0` | Clean execution. When a decision was requested (`[decision]`, `--margin`, or `diff`), all candidates were approved (`release.status == "approved"`). |
| `1` | A check or critical check failed, pass rate dropped past `--margin`, tool rules are unsafe, or replay behavior changed. |
| `2` | Invalid arguments, spec error, runtime error, or scoring error. |
| `3` | Insufficient evidence, exploratory or conditional scope (`search_only` or `recorded_state` abstained), incomplete replay coverage, or `--budget` exhausted. Do not treat exit `3` as a pass. |
| `130` | Interrupted by `SIGINT` (`SIGTERM` exits with signal `SIGTERM`, typically `143`; `rsim proxy` exits `0` on graceful shutdown). |

For `rsim run` **without** `[decision]` or `--margin` (same `2` / `3` / `130` rules apply):

| Mode | Exit `0` | Exit `1` |
| --- | --- | --- |
| Single variant | Every graded episode passed and no critical check failed (not approval). | Any graded episode or critical check failed. |
| Multiple variants | No candidate failed a critical check or regressed (`WORSE` / `PRUNED (WORSE)` / `REGRESSION FAIL`); inconclusive results and baseline failures still exit `0` (not approval). | Any candidate failed a critical check or regressed against the baseline. |

## Follow a run live

`rsim run --json` prints one report when the run ends. To show progress while it runs, use `--events` instead. It prints one JSON object per line to stdout and keeps messages for people on stderr:

```sh
$ rsim run examples/showcase.toml --pricing-source none --events
{"event":"run_started","format":"rsim.run-events/v1","spec_name":"rsim-showcase","planned_episodes":4,"variants":2,"scenarios":1,"trials":2}
{"event":"episode_completed","episode_id":"ep_24c44cec0a91","variant_id":"baseline","scenario_id":"eligible_refund","trial":0,"outcome":"failed","cost_usd":0.002841,"completed_episodes":1,"planned_episodes":4}
...
{"event":"run_completed","run_id":"run_737183a70e","exit_code":0,"release_status":"not_requested","next_action":"REGRESSION_PASSED_NEED_MORE_SCENARIOS","completed_episodes":4,"planned_episodes":4,"total_cost_usd":0.02787,"report":".rsim-out/report.json"}
```

| Event | When | Fields to know |
| --- | --- | --- |
| `run_started` | Once, first | `format` names the version of these events. `planned_episodes` counts every variant, scenario and trial after filters and caps. |
| `episode_completed` | Once per finished episode, including cached ones | `outcome` is `passed`, `failed`, `ungraded`, `not_comparable` or `error`. `trial` starts at 0, as in `episodes.jsonl`. |
| `variant_pruned` | When `early-stop` or `halving` drops a variant | `reason`. The run can then finish with fewer episodes than planned. |
| `budget_exhausted` | When the run reaches `--budget` | `spent_usd`, `budget_usd` |
| `run_completed` | Once, last | `exit_code` matches the process. `release_status` and `next_action` match `release.status` and `next_step.action` in the saved `report`, and are `null` when the report has none. |

- Treat a stream without `run_completed` as a run that did not finish. The exit code and stderr say why.
- Episodes finish in any order. Match them by `variant_id`, `scenario_id` and `trial`.
- Ignore events and fields you don't recognize. New ones can be added to `rsim.run-events/v1`; removing or changing one gets a new `format`.
- Events leave out transcripts. Read `episodes.jsonl` after `run_completed`.
- If the reader closes the stream, the run continues and saves its results. Stop the process to stop the run.
- `--events` can't be combined with `--json` or `--plan`.

## The four comparison layers

Read all four layers of a comparison together (see [statistical methods](statistical-methods.md) for derivations and worked examples):

| Layer | JSON path | What it reports |
| --- | --- | --- |
| Description | `observed` | Scheduled and comparable pairs, independent sources, scenarios, wins/losses/ties, fresh vs reused pairs, and `missing` counts. Unknown counts are omitted rather than zeroed. |
| Uncertainty | `interval` | Conservative finite-sample confidence interval (`source-mean-bound/v1`) for `observed.source_mean`. Descriptive only — never approves. Omitted below 2 independent sources or for unsupported designs. |
| Policy | `release` | `approved`, `blocked`, `abstained`, or `not_requested`, with the rule, error budget, p-values/bounds, and reasons. Only this layer approves. |
| Advice | `plan`, `next_step` | Planning estimate for what to run next (not a guarantee of approval). |

## Operational rules for CI

- **Gate on `release`, not direction labels.** Check `release.requested`, `release.supported`, and `release.status == "approved"`. Only fixed-horizon `strategy = "full"` end-to-end runs (`scope = "end_to_end"`) can approve. Exploratory search (`early_stop`, `halving`, `decision.pilot_trials`) sets `search_only = true`, and trace-seed or turn-1+ `fork` runs report `recorded_state` and abstain (regressions and critical failures still exit `1`).
- **Name variants explicitly on multi-variant runs.** Pass `--baseline-variant` and `--candidate-variant` to `rsim diff`.
- **Keep `report.json` beside `episodes.jsonl`.** `diff` needs `report.json` to recover the planned schedule and detect trials missing from both arms. Both `report` and `diff` reject duplicate trials and mismatched run IDs.
- **Partial runs do not clobber clean outputs.** A mid-run failure writes finished episodes to `episodes.<run_id>.partial.jsonl` instead of overwriting `episodes.jsonl` or `report.json`.
- **Budget stops abstain.** Hitting `--budget` records `budget_exhausted` and `budget_skipped_episodes` in `report.json` and turns an otherwise passing run into exit `3`.
- **Pricing and offline flags.** Live `decision` checks require known token prices before calling a provider. Define `[model_pricing]` or pass `--pricing-file` for custom models (and pass `--pricing-file` to `fork` for older `.simpack.json` files without saved rates). Use `--no-pricing-fetch` (disk cache only) or `RSIM_PRICING_SOURCE=none` (disable pricing catalog) to avoid network requests; `RSIM_OFFLINE=1` also blocks live decision-model calls.

## Release rule, missing data, and intervals

- **Release rule (`source-rule/v1`).** Tests the equal-source mean of within-source pass-rate differences (grouping related cases under a shared `cluster`), not the pair-weighted delta. Requires a fixed baseline, candidate set, margin, and schedule in advance, independent identically distributed sources, representative grading, and at least 10 comparable pairs across 6 effective sources. See [statistical methods](statistical-methods.md#release-rule).
- **Missing results.** Check `observed.missing` (`candidate_only`, `baseline_only`, `both`, `unlocated`, plus per-arm `unscored` and `absent`). Approval must hold on the observed data and under worst-case partial restoration of any subset of gaps — there is no safe missing percentage. Without a known schedule, a bare `episodes.jsonl` cannot approve. See [missing data](missing-data.md).
- **Search vs confirmation.** After an exploratory search, confirm the winner on fresh independent sources in a fixed-horizon, end-to-end run. Any pair with `recorded_state` or `unknown` scope withholds approval (`abstained`, exit `3`, advice `CONFIRM_END_TO_END`), while regressions and critical failures still exit `1`. See [replay semantics](replay-semantics.md).
- **Confidence interval (`source-mean-bound/v1`).** Bounds the mean expected pass-rate difference across independent sources without requiring identical distributions across sources. Holds with at least 90% confidence with a margin (95% without) for one candidate, adjusted for the planned candidate count — not for repeated runs or post-hoc selection. Omitted for adaptive, budget-stopped, unknown, or inconsistent designs (`ci_low`/`ci_high` null, `bound_low`/`bound_high` `-1`/`+1`). See [statistical methods](statistical-methods.md#confidence-interval) and [calibration](calibration.md).
