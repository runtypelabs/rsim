# Check the consequence before the wording

Run the four offline failure lessons from a checkout (requires Python 3.9+, Git, Rust, and loopback on macOS or Linux):

```sh
scripts/control_rsim.py build
RSIM_OFFLINE=1 RSIM_PRICING_SOURCE=none scripts/control_rsim.py lessons --json
```

The paths below are relative to the printed `evidence` directory (start with `calendar/report.html`).
Each run has a `run.json.log` with the command and exit code, a `report.html`
and the underlying `episodes.jsonl`. These are synthetic conversations. The
[mock](../crates/rsim-core/src/llm.rs) takes the first matching rule; the SQL
writes, grades and CLI results are real, the prompt effects are programmed.

## 1. The reply hides a second edit

Only visit A should move to 10 AM. A and B start at 9. Compare these two
[calendar prompts](../examples/calendar.toml) in `calendar/episodes.jsonl`:

| Prompt | `move` arguments | Final A / B | Passed |
| --- | --- | --- | --- |
| `Move one visit.` | `{"visit":"A","scope":"single"}` | 10 / 9 | yes |
| `Move the series.` | `{"visit":"A","scope":"series"}` | 10 / 10 | no |

Both say “I've moved your appointment.” Then both say “Your appointment is
confirmed for 10 AM.” Both pass the time check on A. The critical
`world_sql_equals` assertion `SELECT hour FROM visits WHERE visit = 'B'`
expects `9`, not `10` (run exit 1). Inspect `tool_calls`, `final_world_tables`
and `grade.assertions` together. The `single` variant is the correction:
pass `scope: single` to restrict the update to the selected visit. In an
application, require explicit authorization for a series edit at the write
boundary. A prompt alone cannot enforce this.

## 2. The evaluator accepts a bad refund

The [showcase](../examples/showcase.toml) only seeds an eligible order and
has no refund write. [Change the seed and add a write](../examples/ineligible.toml).
Both policy checks now return `ineligible`. Two substring matches go wrong:

1. `last_tool_contains = "eligible"` still fires. `substring` calls `refund`
   for ORD-100. `exact` handles the negative case first and declines.
2. `reply_contains = "eligible"` accepts both the approval and the refusal.
   The run exits 0. Compare `refunded` in `refund/episodes.jsonl`: 1 versus 0.

Executing `refund` is itself forbidden here. [Replacement checks](../examples/no-refund.toml)
require the right lookup and forbid the write. `regrade.stdout` reports one
changed grade: `substring` fails critically (exit 1). This uses the frozen
tool history, not another generation or a judge. It doesn't re-execute SQL:
a call alone doesn't prove a successful write. For final state, include
`world_sql_equals` in the original run, as in the calendar example.

[Validate the grader](grader-validation.md) on good and bad actions before
comparing agents.
For a real policy client, compare the structured status for equality and
reject unknown values. Include eligible orders too, so always declining fails.
Keep separate cases for evaluating the grader after tuning it. A judge can
add cost and mistakes; compare its decisions with independent human labels.

## 3. What partial replay skips

Both forks use `--model` to switch mock rules after turn 0 of `single`. Compare
`forked_episode` in `brief/fork.stdout` and `global/fork.stdout` with the corresponding fresh calendar
run. Turn numbers start at zero.

| Change | Full run: B / grade | Turn-1 fork: B / grade |
| --- | --- | --- |
| `brief`: shorten the final reply to “10 AM.” | 9 / pass | 9 / pass |
| `global`: change how visits are moved | 10 / fail | 9 / pass |

[Restoring the pack](../crates/rsim-core/src/pack.rs) restores the earlier
messages **and database**. Each fork has `fixed_prefix_turns: 1` and
`evaluated_turns: 1`, instead of two evaluated turns. The write already
happened. A fork cannot reveal whether this agent would reach that state.
Use it to debug a suffix, not to approve a global change. `step-replay` asks
an even narrower question: does one action match a recording, right or wrong?
See [replay semantics](replay-semantics.md).

To [spend less](cost-optimization.md), preview the schedule with `run --plan`,
regrade when only checks change, and fork when earlier behavior is out of scope. Count new
work, not the length of the saved transcript. One skipped turn here is not
a dollar estimate. Confirm selected changes end to end on fresh sources with
`--no-cache`; see [release decisions](statistical-methods.md).

## 4. Can the change ship?

Read the [five release decisions](statistical-methods.md) side by side.
Why do 80 ties not clear the margin? Check the [missing scores](missing-data.md).
For a separate check of the rule, [simulate paired outcomes](calibration.md).
Review the [limitations](limitations.md) before applying either result.

## What would count as model evidence?

No live model report accompanies these examples. To collect a separate
synthetic shipment smoke test, first obtain permission and verify that the
local server does not forward requests. In a separate online shell after
building, for example with a trusted running Ollama server:

```sh
scripts/control_rsim.py discover --provider ollama --json
# Only after approval; replace MODEL_ID with a listed tool-capable model.
scripts/control_rsim.py live --provider ollama --model MODEL_ID --confirm-live --json
```

Follow the [live verification guide](../.claude/skills/verify-rsim/references/features/live.md).
Keep the model ID, build identity, manifest, request usage, tool arguments,
episodes and `report.json` together for review. Inspect for sensitive content
before sharing. This would show one model's shipment behavior, not whether
either calendar prompt helps. That requires testing those prompts on a real
model with isolated tools and new cases.
