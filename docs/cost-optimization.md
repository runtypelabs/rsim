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

## Screen 20 prompts, confirm three

From a checkout on a POSIX system (Linux or macOS) with Python 3.9+ and SQLite support:

```sh
cargo build --locked
RSIM_OFFLINE=1 RSIM_PRICING_SOURCE=none python3 -B scripts/screen_confirm.py examples/screen-confirm.json --history target/screen-demo
```

This **synthetic positive control** exercises the real local `run` and `fork`
commands. It tests the procedure, not actual model quality. Use `target/` only
for disposable demos. For a project, keep one durable, private local history
across users, runs and restarts. Repeat the command: screening can repeat but
confirmation now abstains (exit 3). A new directory is **not** new evidence.

Use an absolute `--history` path. The same relative path from another working
directory can create a different database. In `result.json`, check `history.path`
and `history.existed` before interpreting the result. At screening,
`history.prior_claims` counts previously recorded fingerprints, not independent
sources. `history.prior_confirmations` lists earlier attempts that claimed
held-out cases, including interrupted attempts. Check their evidence before
drawing conclusions from a later run.

Copy [the input](../examples/screen-confirm.json) to try different policy
rules. This narrow profile accepts distinct prompts including `base`, ordered
literal mock reply rules, two scripted user messages and one `reply_contains`
check per case. No live inference, tools, arbitrary specs, adaptive sampling,
multiple cases per source or imported results. Use unique JSON keys and
stable lower-case policy IDs. Reserve representative independent cases before
tuning. Don't consult the held-out cases or tune on confirmation feedback.

Read `result.json` in the printed evidence directory alongside:

1. `input.json`, `screen/spec.json`, `screen/episodes.jsonl` and `selection.json`.
   Count development passes per challenger (one trial per source), sort by
   descending count then ascending ID and take `keep`. Here a–d tie on three
   passes and a/b/c advance. A complete development run can exit 1 because
   a challenger is worse than the baseline. That result informs the ranking;
   an execution error or critical failure stops the screen. Neither development
   scores nor the fork can authorize release.
2. `fork/stdout`. On a baseline failure if possible (lowest scenario ID to
   break ties), resume after turn one with the winner's prompt. This diagnoses
   a response **given the baseline prefix**. The winner might never reach it;
   the prefix itself may even satisfy a substring check. Agreement with a full
   trajectory doesn't establish correctness or predict full-run performance.
   A graded failure (`work.fork.passed: false`, fork exit 1) is diagnostic only:
   confirmation still runs. A replay error or missing grade stops the workflow.
3. `confirm/spec.json` fixes the whole family, graders, horizon and superiority
   decision before one uncached full run. Check `confirm/report.json` and
   `episodes.jsonl`: 48 fresh trajectories; each finalist wins 12 pairs.
   The native [source rule](statistical-methods.md) uses 0.025/3 per direction.
   Six wins and six ties would pass for **one** planned challenger but not
   three (1/64). Never drop challengers after looking. The workflow requires
   complete verified coverage as well as run-level approval (exit 0). Inspect
   native reasons even on refusal: blocked (1) includes regression; abstention
   (3) includes inconclusive or unverifiable work. No result means no approval.

### What to budget next

Allow model calls per attempt, not dollars. Exploration needs 21 × 3 × 2 plus
one suffix call; confirmation needs 4 × 12 × `trials` × 2. Each stage must fit
in full before launch. No borrowing or mid-run cutoff: one call per generated
turn by construction. Unexpected excess is detected afterwards, not prevented;
native budget stops can leave work incomplete. `work` sums reported episode
usage (incremental for the fork). For incomplete stages count only recovered
rows; missing measurements and unreported in-flight calls are unknown, not
free. Check stage commands, stderr and raw outputs after failures. Token counts
are mock usage, not provider measurements; USD uses generic modeled rates.
A single continuation may even cost more under cache pricing than a full run.

`advice` compares an extra matched family trial (eight calls here) with one on
a new independent source. Token projections assume similar case lengths and
use the selected policies' development mean, not a random sample. Prefer new
sources for coverage. Repeats can probe stochastic noise but add no sources;
this single-trial deterministic pilot can't estimate that variance. Compare
`conditional` with `matched_full` only for that one debugging case with the
prefix already paid. These observations neither predict power nor resize the plan.

### What local history protects

Assign `source` from stable origin, not a display label. The controller claims
both source and opening fingerprints (Unicode NFKC, case-folded, whitespace
collapsed) independently. Even distinct sources sharing an opening are refused.
The SQLite transaction records a whole partition before launching it, including
for competing processes; failed or interrupted launches still consume it.
Only development-to-development reuse is permitted. Keep `exposure.sqlite` and
the attempt directories on trusted local storage. This assumes a trusted build,
inputs and state, not tamper resistance. It can't identify forged origins,
paraphrases under new IDs, external exposure, correlated sources or lost history.
Neither a rename nor a cache miss establishes independence. Don't keep trying
new holdouts until one passes; the rule covers one fixed family, not that search.
