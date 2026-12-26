# Compare refund agents

## Sub-features

Compare two mock prompts against the same eligible order and check policy use.

## How to get to it (user POV)

`rsim run examples/showcase.toml --pricing-source none`

## Driving it with control_rsim.py

Run `scripts/control_rsim.py showcase --json`. In the showcase evidence,
expect four completed episodes and six tool calls. Both baseline trials look up
ORD-100 only and fail. Both policy_checked trials also call check_policy and pass.

The same journey repeats the run with `--events`. Expect six JSON lines:
`run_started`, four `episode_completed` with counts 1 to 4, then `run_completed`
with exit code 0 and the path of the saved report. The outcomes match
`episodes.jsonl`. Other cases are in `crates/rsim-cli/tests/run_events.rs`.

## Gotchas

Exit 0 alone is not a pass-rate claim. One order is not statistical evidence
that a real prompt is safer. The run prints `release decision: not requested`
and the candidate line reads `no interval below two independent sources`:
the two trials are described (2 better, 0 worse, 1 independent source, 2
fresh), nothing is inferred from them and nothing is approved.
