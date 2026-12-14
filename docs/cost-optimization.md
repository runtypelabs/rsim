# Spend less without changing the question

Preview the schedule from a built checkout, without running an agent:

```sh
RSIM_OFFLINE=1 RSIM_PRICING_SOURCE=none target/debug/rsim run examples/calendar.toml --plan --no-cache --json
```

Expect four `planned_episodes` and four `fresh_episodes`: four variants, one
scenario, one trial. For a cached run, preview with the actual cache options.
The [planner](../crates/rsim-core/src/plan.rs) subtracts full cache matches,
transcript regrades and prefix matches from the fresh count. A prefix match
can still need generation. An unknown cost estimate is not zero, and pricing
changes can invalidate matches.

## What can you skip?

* **Only the checks changed:** [regrade](grader-validation.md) saved episodes.
  No new target calls. Judges can still cost money; check `judge_cost_usd`
  and `judge_cache_hits` in the receipt. Don't regrade to test new behavior.
* **Only a suffix matters:** [fork](replay-semantics.md) to debug that state.
  In the calendar example each fork evaluates one turn instead of two. This
  doesn't imply half the cost: the next request can include the whole prefix.
* **A handler or guard changed:** with `--causal-prefix-reuse`, the
  [reuse check](../crates/rsim-core/src/prefix_reuse.rs) can resume an eligible
  isolated run at the first affected invocation. An unused change can allow
  regrading instead. A model-visible change such as a new system prompt
  requires a fresh start. This is not permission to pick a convenient fork.

## When to pay for a full run

Use pruning or an adaptive pilot to explore, not to confirm. `pruned_episodes`
counts skipped work, not dollars saved. A budget stop is different: inspect
`budget_exhausted` and `budget_skipped_episodes` before interpreting gaps.

After selection, fix the comparison, run `strategy = "full"` without an
adaptive pilot and use `--no-cache` on fresh independent cases. Cache hits
can avoid paying twice for an identical retry; they don't add observations.
More trials on the same case measure variability, not broader coverage.
