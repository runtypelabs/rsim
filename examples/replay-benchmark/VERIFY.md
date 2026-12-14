# Verifying the replay benchmark

This is the verify-rsim feature page for the [replay fidelity and cost benchmark](README.md).

## Sub-features

Compare full execution with `rsim fork` continuations from 0%, 25%, 50%, 75% and 90% of turns frozen, on six synthetic
ten-turn tasks and 24 planted changes. Report missed regressions, false alarms, ranking, failure-category and interval
agreement, and measured tokens and cost. The offline run uses the mock model and synthetic prices only.

## How to get to it (user POV)

Build and run doctor with `scripts/control_rsim.py build` and `scripts/control_rsim.py doctor --json`.
[benchmark.json](benchmark.json) fixes the comparison and one JSON spec per task holds the scripted mock rules.

## Driving it with replay_benchmark.py

```sh
python3 -B -m unittest discover -s scripts -p replay_benchmark_test.py
scripts/replay_benchmark.py offline --json
scripts/replay_benchmark.py offline --task refund_eligibility --trials 8 --json
```

Expect `"ok": true`, `controls_ok: true` and, at the default 20 trials, 120 base, 480 full and 2,400 replay episodes
with none errored. Inspect the new `target/verify-rsim-replay-benchmark-*/` folder: `summary.json`, `summary.md`,
`records.jsonl`, `commands.jsonl`, each task's `spec.json` and `report.json`, and `manifest.json`.

Require:

- Every record has `live: false`. Replay records have `fork_mode: "counterfactual"` and scope `end_to_end` at zero
  frozen turns, `recorded_state` otherwise. Full and base records are `end_to_end`.
- At 0% frozen, every comparison reads `identical` and its tokens and cost equal full execution, with a retained
  prefix of zero.
- `refund_eligibility/json_summary` (late positive control) is a regression in full execution and at every position.
  `refund_eligibility/broad_policy_search` (early negative control) is a regression in full execution and at 0%, and
  is missed from 25% on. A failed control exits 1.
- `positions[].regressions` gives counts as well as rates; `recall` is null when full execution found no regression.
- Consumed tokens and `marginal_usd` fall as more turns are frozen, and `retained_prefix_usd` rises. Retained prefix
  cost (summed once per fork) is never part of `marginal_usd` or of the token counts. `total_usd` is base acquisition plus new work.
- Inspect joint `base_and_full_elapsed_ns`, per-position `elapsed_ns` and separate `episode_ms_sum`.
- `unavailable` lists `provider_caching`, `provider_latency` and `retained_prefix_tokens`, each with a reason.
- Two runs of the same inputs give the same records apart from `duration_ms` and the per-run episode identifiers.

The unit tests cover the statistics, the denominators, refused inputs (a non-mock spec offline, fewer than six
trials, a candidate that differs from the baseline in more than its prompt or model) and, against a loopback stub
that returns a fixed reply, the wiring and token accounting of the live path. Missing usage or a single reply without
one of the required positive token counts must stop the live benchmark before summary generation. On success, require
positive input/output counts and `null` cache counts in live benchmark records and totals.

## Gotchas

- The numbers describe the fixtures. Each candidate's effect was planted at a turn recorded in `benchmark.json`;
  recall at a position follows from that. Never quote them as a property of replay on a real agent.
- There is no pass threshold for fidelity. Exit 1 means a run failed, a record was inconsistent or a control did not
  hold, not that replay was inaccurate.
- `rsim run` exits 1 or 3 on these specs because the candidates regress; the harness accepts 0, 1 and 3 and refuses 2.
  `rsim fork` exits 1 for a continuation that fails its checks. For a subprocess failure, inspect `stderr_reason`
  in `commands.jsonl` and the matching error. Only recognized causes or troubleshooting hints are retained, not raw
  fork stderr. Even on abort, expect no `packs/` or `episodes.jsonl` unless `--keep-raw` was requested.
- Forked episodes report `model_calls` and `target_cost_usd` including the restored prefix. The harness reads `usage`
  and `cost_usd`, which hold only the fork's own work, and `fork.prefix_cost_usd` for the retained part.
- `scripts/control_rsim.py benchmark` is a different, live-only interface benchmark.
- `scripts/replay_benchmark.py live` is a separate permission from any other live action. It needs a local engine,
  `--provider`, `--model` and `--confirm-live`, permits 6-10 trials, refuses paid providers and reports cost as
  unavailable. Its request count is in the thousands; obtain approval for that volume and prefer `--task`. It has no
  planted controls. Never count an offline pass or the stub test as live evidence.
