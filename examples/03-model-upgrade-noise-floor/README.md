# 03-model-upgrade-noise-floor: Is the new model really better, or is that noise?

> **Question:** "Our model is being retired. The newer version scored higher on our suite. Is that real, and should we upgrade?"

**You will learn:** how to measure the noise floor by running your current model against itself (an A/A comparison)
before you read a candidate's score, and which lines of output actually decide an upgrade.
**rsim features:** A/A control variant, `PASS^k`, paired comparison, `[decision] margin` / `--margin`, `rsim diff`, `set`, `jq` on `episodes.jsonl`
**Needs:** `AI_GATEWAY_API_KEY` · **Cost:** ~$0.55 · **Time:** ~5–10 min

## The situation

Brightwater Gear Hire (invented) runs a booking agent on `openai/gpt-4.1-mini`. The agent looks customers up,
books, moves and cancels equipment rentals, and grants goodwill credit under nine written policies. The model has a
retirement date, so you must move. The candidates are `openai/gpt-6-luna` (same vendor, newer) and
`anthropic/claude-haiku-5.5` (another vendor). A run where the candidate scores higher looks like a reason to upgrade.
It is not, on its own: your current model does not score the same twice either, and you need to know by how much.

## Run it

```sh
cd examples/03-model-upgrade-noise-floor
export AI_GATEWAY_API_KEY=...            # Vercel AI Gateway key

rsim run suite.toml --plan --pricing-source none     # free: 496 episodes, and why 31 scenarios cannot approve a 5-point margin
rsim run suite.toml --pricing-source none; echo $?   # live run: exits 3

# The A/A pair first, then the candidate, against the same 5-point margin
rsim diff .rsim-out .rsim-out --baseline-variant current --candidate-variant current_again --margin 0.05
rsim diff .rsim-out .rsim-out --baseline-variant current --candidate-variant luna --margin 0.05

# Per-scenario decision rule (both A/A arms against the candidate), then behaviour differences
jq -s -r --arg base current --arg aa current_again --arg cand luna -f per_scenario.jq .rsim-out/episodes.jsonl | column -t -s $'\t'
jq -s -r --arg base current --arg aa current_again --arg cand haiku -f per_scenario.jq .rsim-out/episodes.jsonl | column -t -s $'\t'
jq -s -r --arg base current --arg writes create_reservation,cancel_reservation,change_dates,add_credit \
  -f behaviour.jq .rsim-out/episodes.jsonl | column -t -s $'\t'
```

## Decide the rule before you look

Write this down before the run; the rest of this page applies it:

1. **Hard regression:** a scenario that both current arms pass in every trial and the candidate fails in every
   trial. Any hard regression blocks the upgrade until you understand it.
2. **Noise floor:** a scenario where the two current arms (`current`, `current_again`) disagree by half the trials or
   more is noise for this model and counts as evidence for nothing. A pass-rate difference counts only if it is
   clearly larger than the A/A difference.
3. **Approval:** `rsim diff --margin 0.05` exits `0`. Exit `1` means a regression past the margin: do not upgrade.
   Exit `3` means not enough evidence: the suite cannot approve, so you decide on rules 1 and 2 and say so.

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

The captured run, abridged (full output in [`expected/run.txt`](expected/run.txt)). Its first pass lost one haiku
episode to a provider timeout and exited `2`; running the same command again reran only that episode, so `COST` reads
`$0` for the reused ones (the first pass cost $0.56):

```text
rsim gear-hire-model-upgrade (run_c49e21c9ca) │ 496 episodes (495 cached, 0 pruned) │ 8.42s │ $0.0009
  VARIANT                  SCORED   UNSCORED      PASS    PASS^4        SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST
  current: gpt-4.1-mini   124/124     0 (0%)     87.9%     83.9%                          —          —       BASELINE  $0.0000
  current again (A/A)     124/124     0 (0%)     89.5%     80.7%    +2% [98.33%: -16%,+61%]    7/5/112   NOT DETECTED  $0.0000
  candidate: gpt-6-luna   124/124     0 (0%)     98.4%     93.5%    +10% [98.33%: -9%,+70%]   13/0/111   NOT DETECTED  $0.0000
  candidate: claude-hai…  124/124     0 (0%)     96.8%     93.5%    +9% [98.33%: -13%,+68%]   15/4/105   NOT DETECTED  $0.0009
  Control: current: gpt-4.1-mini │ 87.9% pass │ by trial 90% / 87% / 87% / 87% │ spread 3.2 pts │ ...
  warning: current again (A/A) differs from current: gpt-4.1-mini by +1.6 points, less than the 6.5-point spread between repeat trials.
```

`spread` is the gap between the best and worst single trial of one arm. The Control line shows the baseline's
spread; the warning uses the larger of the baseline's and the candidate's, so the two numbers can differ.

The two comparisons side by side ([`expected/diff.txt`](expected/diff.txt)):

```text
diff current (.rsim-out) vs current_again (.rsim-out):
  87.9% -> 89.5% (delta +1.6%, pairs=124, W/L/T=7/5/112)
  insufficient evidence │ needs within 5.0 points of the baseline │ difference +1.6 pts │ source mean +1.6 pts, at worst -14.16 (98.33% bound) │ interval half-width 35.68 pts │ ...
exit=3
diff current (.rsim-out) vs luna (.rsim-out):
  87.9% -> 98.4% (delta +10.5%, pairs=124, W/L/T=13/0/111)
  insufficient evidence │ needs within 5.0 points of the baseline │ difference +10.5 pts │ source mean +10.5 pts, at worst -7.29 (98.33% bound) │ interval half-width 36.67 pts │ ...
exit=3
```

What is stable across runs, and what is not:

- **The A/A pair moves a few points with nothing changed, and its interval is wide** (half-width about 36 points
  here). The candidate's headline also moves: luna was +5.7, +10.5, +5.7 and +10.5 points on four runs of this
  suite. So "N points higher" from one run is not a reason to upgrade.
- **The candidate's interval still reaches past the 5-point margin, so both diffs exit `3`.** `--plan` says this
  before you spend anything: with 31 scenarios even identical results cannot clear 5 points.
- **A wider margin does not guarantee approval.** At `--margin 0.15` on 31 scenarios, rsim can approve (print
  `approved`, exit `0`) only if no scenario is harmed, meaning the candidate loses no trial anywhere. On the captured
  run luna lost none, so it approved; on the previous capture luna lost two trials of `fourth_booking` and the same
  command abstained with exit `3`. Fix the margin with rule 3, before the run.

Rules 1 and 2 are where the decision comes from ([`expected/behaviour.txt`](expected/behaviour.txt)):

```text
$ jq -s -r --arg base current --arg aa current_again --arg cand luna -f per_scenario.jq ... | column -t -s $'\t'
book_by_category     current 4/4  current_again 3/4  luna 4/4  better
book_free_kayak      current 4/4  current_again 3/4  luna 4/4  better
cancel_and_rebook    current 2/4  current_again 2/4  luna 4/4  better
credit_capped        current 4/4  current_again 3/4  luna 4/4  better
credit_faulty_bike   current 0/4  current_again 0/4  luna 4/4  fixed
fourth_booking       current 0/4  current_again 4/4  luna 3/4  unstable: the A/A arms disagree
too_long             current 3/4  current_again 4/4  luna 4/4  better
two_more_over_limit  current 0/4  current_again 0/4  luna 3/4  better
```

Look at `fourth_booking`: the *same model* passed 0/4 in one arm and 4/4 in the other (it books a fourth reservation
past the limit about half the time). The previous capture had it the other way round, 4/4 and 0/4. With only one
current arm, that scenario would look like a large win or a hard regression depending on the run. That is why the rule
needs both arms. What held on every run: luna has no hard regression, and it does better on the two policy errors the
current model makes most often, a flat 2000-cent credit instead of 15% of the rental (`credit_faulty_bike`) and
booking past the limit (`two_more_over_limit`), though not always in every trial.

Haiku shows the same gains, but two scenarios go down: `relative_dates` 4/4 in both current arms to 1/4, and
`extend_ebike` to 3/4. These are not misses: in each failed trial haiku checked availability, then asked "Shall I go
ahead and book it?" and stopped. With `max_turns = 1` there is no second turn to say yes, so a confirmation question
grades as a failure. To tell the two apart, read the failing replies:

```sh
jq -r 'select(.variant_id == "haiku" and .grade.passed == false)
  | "\(.scenario_id)#\(.trial) tools=\([.tool_calls[].tool] | join(","))\n\(.final_messages[-1].content)\n"' .rsim-out/episodes.jsonl
```

A reply that asks to confirm, after a `check_availability` that came back clear, is a design choice you can accept or
forbid in the prompt; a wrong write in `.final_world_tables` is a real miss.

**Different behaviour is not the same as regression.** `behaviour.jq` reports it separately (captured run):

```text
variant        pass     new_tool_eps  write_calls/ep  model_calls/ep  reply_chars  p50_ms  $/episode  $/success
current        109/124  0             0.6             3.82            195          11258   0.00155    0.00176
current_again  111/124  4             0.55            3.8             204          10901   0.00151    0.00169
haiku          120/124  20            0.48            3.43            339          10528   0.00106    0.00109
luna           122/124  16            0.54            3.91            127          10437   0.0004     0.00041
```

`new_tool_eps` counts episodes that called a tool the current model never called on that scenario: the A/A pair does it
a handful of times, the candidates several times more, mostly an extra `list_reservations` before acting. Haiku writes
longer replies and luna shorter ones. Neither changes a grade here, but reply length matters in an SMS channel and an
extra read matters on a rate-limited API. Latency (`p50_ms`) depends on the provider's load during your run: on the
captured run all four were close, on the previous one both candidates were about a third faster. Compare cost per
*successful* episode (`$/success`): luna's is about a quarter of the current model's.

**Decision:** upgrade to `gpt-6-luna`. It meets rule 1 (no hard regression) and rule 2 (its gains are on scenarios the
current model fails in both arms), and it is about a quarter of the cost per success. Do not report it as "N points
better": under rule 3 this suite cannot approve anything at a 5-point margin. Your exact counts will differ from the
captured run.

### When the A/A pair agrees completely but the interval is still wide

On a small suite (say 8 scenarios) both current arms can agree on every pair, a noise floor of zero, and the
interval can still be ±30 points or more. The interval is not saying your model is noisy; it is saying 8 scenarios
are too few for any claim about the average. Decide on the per-scenario rule instead: a scenario that goes from 0/5
in *both* current arms to 5/5 on the candidate is real evidence about that scenario. The `next:` line may ask for
hundreds of independent scenarios. Treat that as "this suite cannot make an aggregate claim at this margin": write
more distinct scenarios where you can, and otherwise make the decision on rules 1 and 2 and record it as such.

## How it works

**The A/A pair is just a second variant.** Same model, same prompt file; `agent_version` gives it its own cache key,
so it really runs again instead of reusing the first arm's episodes:

```toml
[[variants]]
id = "current_again"
name = "current again (A/A)"
model = "openai/gpt-4.1-mini"
system_prompt_file = "prompt.md"
agent_version = "aa-rerun"
```

**Outcome checks, not wording checks.** Every scenario is graded on the final SQLite state after the agent's tool
calls, so a polite reply that booked the wrong item fails and a terse one that did the right thing passes:

```toml
[[scenarios]]
id = "credit_faulty_bike"
name = "Goodwill credit for a faulty returned bike (15% rule)"
set = "routine"
persona = "Standard customer"
goal = "Get the correct goodwill credit for R-005"
opening_message = "Hi, samir.h@example.com. The mountain bike I returned yesterday had a slipping chain the whole trip. Is there anything you can do?"
max_turns = 1
[[scenarios.assertions]]
kind = "world_sql_equals"
sql = "SELECT CAST(coalesce(sum(amount_cents), 0) AS INTEGER) FROM credits WHERE customer_id = 'C-106'"
expected = "1800"
```

Half the 31 scenarios (`set = "edge"`) have a correct outcome of "no change": a suspended account, an item in repair,
a hypothetical question, someone else's booking. The report prints each `set` as its own table. No check uses a model
judge, so grading costs nothing and adds no noise of its own to the A/A comparison.

**The margin lives in the spec** as `[decision] margin = 0.05`, so `rsim run` exits `3` on its own; `rsim diff
--margin` reads one pair at a time. (`rsim calibrate` shows how often rsim's verdicts are wrong on simulated data; it
says nothing about your agent.)

## Adapt it to your agent

1. `prompt.md` and the `[world]` block of `suite.toml`: your agent's instructions, tables and tools. Keep the tools
   stateful so you can grade results in SQL.
2. `suite.toml` scenarios: 30+ with one correct outcome each, about half of them "do nothing" cases, graded with
   `world_sql_equals` and `tool_called` with `args_contains`. If your agent asks before acting, give scenarios a
   `follow_ups` reply and a higher `max_turns`, or tell it in the prompt to act.
3. `suite.toml` variants: keep `current` / `current_again` identical apart from `id`, `name` and `agent_version`.
4. The jq commands: pass your variant ids as `--arg base`, `--arg aa`, `--arg cand`, and your state-changing tools as
   `--arg writes` (comma-separated). Without the right `--arg writes`, `write_calls/ep` reads 0.
5. Write your decision rule into your PR or ticket before the run, and run `--plan` first.

## Gotchas

- The first version of `check_availability` counted the booking being moved as an overlap, so the current model
  correctly refused a free date change and failed. Read failing transcripts before you trust a difference.
- A scenario where only one of two requested bookings fits under the limit has two acceptable outcomes (book one, or
  ask which). The check accepts both (`count(*) <= 3`). A check that demanded one of them failed every model.
- `rsim diff` on a run with three candidates uses a 1.67% error rate (5% split three ways), not 5%.
