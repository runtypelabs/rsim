# Replay fidelity and cost benchmark

`rsim fork` resumes a recorded run part-way through, so a change can be tried on the remaining turns only. That is
cheaper than running every conversation again from the start. This benchmark measures how much cheaper, and what the
saving costs in accuracy: of the regressions a full run finds, how many does a replay from a later turn miss?

The offline benchmark runs on rsim's deterministic mock model with synthetic prices. It shows how the measurement
works and where replay is blind by construction. **It does not measure any real agent.** Read [Limits](#limits)
before quoting a number from it.

## Run it

```sh
scripts/control_rsim.py build
scripts/replay_benchmark.py offline            # all six tasks, 20 trials: up to eight fork workers
scripts/replay_benchmark.py offline --task refund_eligibility --trials 8 --json
scripts/replay_benchmark.py report target/verify-rsim-replay-benchmark-XXXX/summary.json
```

No network, account or key is used. The command exits 0 when every episode was graded and all applicable controls held, and 1
otherwise. It never judges replay as good or bad: there is no accuracy threshold.

Each run writes a new folder `target/verify-rsim-replay-benchmark-*/`:

| File | Contents |
|---|---|
| `summary.json` | Every measure below, per comparison, per position and in total |
| `summary.md` | The same as tables |
| `records.jsonl` | One row per episode: arm, task, candidate, trial, position, pass, failure category, tokens, cost, duration |
| `commands.jsonl` | Every `rsim run` and `rsim fork` invocation with exit code and monotonic `elapsed_ns` |
| `<task>/spec.json`, `<task>/report.json` | The spec that ran and rsim's own report for the full run |
| `manifest.json` | The checkout and binary identity, and the headline result |

On an execution abort, inspect the partial JSONL ledgers rather than expecting a summary. Failed fork commands include
`stderr_reason`: a known cause from stderr or a troubleshooting hint, never raw fork stderr. Exit 1 with an episode is
a graded result, not a subprocess failure. Treat outputs as private. Only `--keep-raw` retains the large recordings
(`packs/`) and full `episodes.jsonl`, including after an abort.

## What is compared

Six synthetic ten-turn tasks, each with a baseline and four candidate versions: 24 comparisons covering seven kinds
of change. [benchmark.json](benchmark.json) lists them and says where each change was planted to take effect.

For each task the harness runs, with the shipped binary:

1. **Full execution**: `rsim run` of the baseline and every candidate from the first turn, the same trials for each.
2. **Replay**: for every recorded baseline run and every candidate, `rsim fork` with the candidate's system prompt or
   model at 0%, 25%, 50%, 75% and 90% of turns frozen. With ten turns that is 0, 2, 5, 7 and 9 turns kept from the
   baseline (fractions round down), so the 25% and 75% positions really freeze 20% and 70%.

Both arms use the same trial seeds, and a fork reuses its parent's seed, so a replay from turn 0 must reproduce full
execution on the mock. The benchmark checks each trial’s outcome, category, input and output tokens, cost and zero
retained prefix. Subsets without the refund task check this equivalence but omit the two planted controls.

The comparison is fixed in `benchmark.json` before anything runs:

- A candidate **regresses** when a one-sided exact sign test on trials paired with the baseline gives p ≤ 0.05
  (trials the baseline passed and the candidate failed, against the reverse). At least six trials are required
  for the **two-sided** gap test below to reach 0.05 (2/64). The same test is applied to full execution and to each replay position.
- **Full execution is the reference.** Every rate is reported with its counts:

| Measure | Definition |
|---|---|
| Recall | Regressions replay also found ÷ regressions full execution found |
| Missed by replay | Regressions full execution found that replay did not |
| False reassurance | Missed regressions ÷ comparisons replay did not flag |
| Replay only | Comparisons replay flagged and full execution did not |
| Effect gap | Replay pass rate minus full pass rate for the same candidate and trials |
| Ranking agreement | Candidate pairs within a task that replay orders as full execution does ÷ pairs full execution orders |
| Failure category agreement | Comparisons where the most common failed check matches ÷ comparisons with a failure in full execution |
| Interval coverage | Comparisons whose replay 95% Wilson interval contains the full-execution pass rate |

- **Sampling noise or systematic bias.** The effect gap is tested with an exact two-sided sign test on the trials
  where replay and full execution disagree. `identical` means no trial differed. `systematic` means the difference is
  larger than trial noise explains (p ≤ 0.05). `within_noise` means it is not, which at this sample size does not
  show that no bias exists. These are benchmark diagnostics, not rsim release tests. Wilson containment of the
  **observed** full rate is descriptive, not confidence coverage for an unknown effect or independent sources.
- If any baseline, full or replay episode is unscored, the affected comparison at that position has no regression
  verdict. It appears in `unscored`, not in agreement, recall or false-reassurance denominators. Spend stays in
  totals. The command exits nonzero; an incomplete execution can abort before analysis.

### Controls

Two planted comparisons make the rest interpretable. If either fails, the command exits 1.

- **Late positive** (`refund_eligibility/json_summary`): the change breaks only the last turn. Replay must find it at
  every position, or a missed regression elsewhere could be a harness fault.
- **Early negative** (`refund_eligibility/broad_policy_search`): the change breaks only turn 2. Replay must find it
  from turn 0 and must miss it from every later position, because the frozen baseline turns hide it.

### Cost

Cost is measured from the tokens each process consumed, never estimated from the number of frozen turns.

| Term | Meaning |
|---|---|
| Base acquisition | The recorded baseline runs. Both approaches need them. |
| New work | What the candidate runs or forks consumed themselves, failed runs included |
| Retained prefix | Full-run equivalent summed **per fork**, so repeated reuse can exceed acquisition. Never added to spend or tokens |
| Total | Base acquisition plus new work |

The baseline is paid once across all candidates (divide acquisition by four to amortize it equally for these
fixtures). With existing packs it is sunk: compare marginal spend. Each position is a separate alternative.
`base_and_full_elapsed_ns` measures the joint batch (the CLI runs both together); `replay[].elapsed_ns`
measures each fork batch separately, including startup and harness overhead. `episode_ms_sum` sums overlapping
episode durations, **not** wall time.

### Reading and changing the fixtures

Each task spec lists its mock rules latest turn first: the mock takes the first rule that matches, and
`user_contains` matches everything the user has said so far. A candidate's rule sits above the baseline's and is
selected by a phrase from its system prompt (`system_contains`) or by its model name. A rule with `probability` is a
seeded coin flip. A fork can change only the system prompt or the model, so a candidate that differs from the
baseline in anything else is refused. Record the turn at which a new plant takes effect in `benchmark.json`.

## Example offline measurement

Deterministic mock, synthetic prices ($1 per million input tokens, cached or not, and $4 per million output tokens),
20 trials: 120 baseline runs, 480 full candidate runs, 2,400 fork continuations, none errored. Both controls held.

| Turns frozen (requested) | Found by full | Also found by replay | Missed by replay | Replay only | Recall | False reassurance |
|---|---|---|---|---|---|---|
| 0% | 19 | 19 | 0 | 0 | 100% | 0% (0/5) |
| 25% | 19 | 11 | 8 | 0 | 58% | 62% (8/13) |
| 50% | 19 | 10 | 9 | 0 | 53% | 64% (9/14) |
| 75% | 19 | 6 | 13 | 1 | 32% | 76% (13/17) |
| 90% | 19 | 6 | 13 | 0 | 32% | 72% (13/18) |

| Turns frozen (requested) | Ranking pairs agreed | Failure category agreed | Interval covers full pass rate | Effect gap: identical / within noise / systematic |
|---|---|---|---|---|
| 0% | 31/31 | 21/21 | 24/24 | 24 / 0 / 0 |
| 25% | 20/31 | 12/21 | 16/24 | 14 / 3 / 7 |
| 50% | 18/31 | 10/21 | 15/24 | 12 / 4 / 8 |
| 75% | 10/31 | 6/21 | 9/24 | 6 / 5 / 13 |
| 90% | 11/31 | 7/21 | 10/24 | 7 / 5 / 12 |

Base acquisition was $4.73 (4.43M input and 0.07M output tokens).

| Approach | New work | Retained prefix | Total with base | New work vs full | Turns actually frozen | Input tokens consumed | Output tokens consumed |
|---|---|---|---|---|---|---|---|
| Full execution | $18.97 | n/a | $23.70 | 100% | 0% | 17.79M | 295.5K |
| Replay, 0% | $18.97 | $0.00 | $23.70 | 100% | 0% | 17.79M | 295.5K |
| Replay, 25% | $14.31 | $4.70 | $19.04 | 75% | 20% | 13.48M | 208.8K |
| Replay, 50% | $9.32 | $9.60 | $14.05 | 49% | 50% | 8.79M | 133.3K |
| Replay, 75% | $5.02 | $13.92 | $9.75 | 26% | 70% | 4.76M | 65.2K |
| Replay, 90% | $1.69 | $17.23 | $6.42 | 9% | 90% | 1.60M | 22.3K |

What this run shows:

- Every regression that late replay missed took effect in a turn the fork kept frozen. The mechanism is visible in
  the records: a fork restores the baseline's earlier tool calls, replies and world state, and the checks pass on them.
- Replay can also raise a false alarm. `appointment_scheduling/slug_references` is consistent when run in full, but
  from 75% its later turn refers to a booking the frozen baseline created under a different reference.
- New work did not track the frozen-turn share. Freezing 20% of turns saved 25% of the cost and freezing 70% saved
  74%, because these tasks make more model calls early. Counting the baseline runs that replay depends on, the 90%
  position cost 27% of full execution, not 9%.
- With the baseline runs counted, replay from turn 0 saves nothing and tells you nothing full execution does not.

Not measured offline, and reported as `unavailable` with the reason in `summary.json`:

- **Provider caching.** No provider is called. The mock simulates a prompt cache per process, so its cached-token
  counts reflect process boundaries. Prices are flat so that this cannot move cost.
- **Provider latency.** The mock replies without delay. `duration_ms` is rsim's own time per episode on a busy
  machine and says nothing about a provider.
- **Tokens inside a retained prefix.** A recorded run keeps cumulative cost per turn, not tokens per turn. The
  prefix's cost is reported; consumed tokens exclude it.

## Limits

- **The agent is a scripted mock.** Each fixture's `llm.rules` decide what it does, with seeded coin flips for the
  noisy cases. Nothing here says how a language model responds to a prompt or model change.
- **The effects were planted.** `benchmark.json` records the turn at which each candidate goes wrong. Recall at a
  position follows directly from that placement: move the plants and the numbers move. The by-type table in
  `summary.md` therefore describes these fixtures, not retrieval changes or formatting changes in general.
- **Six tasks, one scenario each.** Nothing generalizes to other tasks, tools or conversation lengths.
- **Trials are seeded repeats of one task.** Intervals and tests describe the mock's coin flips. Where a candidate's
  effect involves no coin flip, every trial repeats one outcome: the verdict is right for this task, but its p-value
  and interval count repeats, not independent evidence.
- **One test per comparison, unadjusted.** With 24 comparisons at five positions, some `within_noise` and
  `systematic` readings near the threshold will be wrong in either direction.
- **Prices are synthetic.** Costs compare token volumes. Real prices, caching discounts and output-heavy turns change
  the ratio.
- **Only `rsim fork` at user-turn boundaries is measured.** Trace seeds and step replay are different mechanisms.
- **No cutoff is recommended.** The result is a trade-off curve for these fixtures, not a safe replay position.

## Live mode (optional, separate)

```sh
scripts/control_rsim.py discover --json
scripts/replay_benchmark.py live --provider ollama --model MODEL_ID --confirm-live --trials 6 --json
```

`live` runs the same six tasks against one model served by a local engine on loopback (oMLX, Ollama, LM Studio or
llama.cpp). Tests and CI use only a loopback stub for this wiring. Inference needs `--confirm-live` each time. Paid providers are refused.
Expect several thousand model requests at the default six trials; use `--task` to limit it.

- Trials are limited to 6-10 and forks run one at a time.
- Without `--alt-model` the model-replacement comparisons are listed as not run.
- Nothing is planted, so there are no controls and full execution, itself a small sample, is the only reference.
- Cost is `unavailable`: local inference has no provider price and none is assumed. Durations are measured.
- Every chat reply must report positive `usage.prompt_tokens` and `usage.completion_tokens`. Live benchmark subprocesses
  set `RSIM_REQUIRE_CHAT_USAGE=1` to check before aggregation. An episode error or missing, invalid or zero count aborts
  the benchmark without a summary, even if earlier turns reported usage. Cache counts are `null` because the episode
  cannot distinguish missing cache data from zero.
- A fork resamples the model after the frozen turns; provider-side state is not restored. rsim lists such limits in
  each forked episode's `fork.limitations`.

The live path has only been exercised against a loopback stub that returns a fixed reply
(`scripts/replay_benchmark_test.py`), which checks its wiring and token accounting, not any model.
