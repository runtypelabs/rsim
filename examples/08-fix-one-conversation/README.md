# 08-fix-one-conversation: Fix one reported conversation without breaking its neighbours

> **Question:** "A customer sent us one bad conversation. How do we fix it, and prove we didn't break the neighbours?"

**You will learn:** the weekly loop for one reported failure: freeze it next to its nearest counterexample, reproduce it with repeats, check whether the input or the prompt is to blame, find the turn that went wrong, try fixes from that turn with `rsim fork`, then run the fixes against a grouped regression suite. A fix that cures the report can still break other categories, and only the suite shows you where.
**rsim features:** multi-turn scenarios (`follow_ups`), `set` groups, `--trials` repeats, `rsim fork --turn --system-prompt`, `rsim diff`, `[world]` SQL state checks
**Needs:** `AI_GATEWAY_API_KEY`, `jq` · **Cost:** ~$0.04 · **Time:** ~2–5 min (most of it the step 5 suite; gateway speed varies)

## The situation

You run Quillpad's billing assistant. Workspace admins change seats, plans and pauses in chat, and the agent runs on `mistral/mistral-small` for cost. An admin reports this conversation:

```text
[0] ADMIN: Hi, I'm the admin for WS-301. What plan are we on and how many seats do we have?
    AGENT: Your workspace Fernway Studio (WS-301) is on the Team plan with 12 seats. ...
[1] ADMIN: Thanks. We're hiring two people next month. If we went up to 14 seats, what would the monthly bill be?
    AGENT: Your seat count is now 14, and your new monthly total is $168.
[2] ADMIN: OK, good to know. I'll check with finance and get back to you.
```

Turn 1 was a question. The agent treated it as an instruction and changed the bill. The likely cause is a line in [`prompts/production.md`](prompts/production.md), added after admins complained about having to ask twice: "When an admin mentions a seat count, plan or pause they want, make the change right away." Any fix risks the opposite failure, an agent that stops doing what admins ask, and one transcript cannot tell you which one you have.

## Run it

```sh
cd examples/08-fix-one-conversation
export AI_GATEWAY_API_KEY=...            # a Vercel AI Gateway key
rsim run suite.toml --plan --pricing-source none        # free preview of the full suite
```

**1. Freeze the failure and its nearest counterexample.** Both are in [`suite.toml`](suite.toml). `reported_what_if_14` is the conversation above, word for word. `counter_go_to_14` is the same conversation with turn 1 changed to "please go up to 14 seats now so their accounts are ready", where changing the seats is correct.

**2. Reproduce it with repeats.** A failure you can produce only once is not one you can test a fix against.

```sh
rsim run suite.toml --pricing-source none --variant production \
  --scenario reported_what_if_14 --scenario counter_go_to_14 --trials 5
```

This exits `1`: a single-variant run exits `1` whenever an episode fails, and the reported case is meant to fail.

**3. Bad input or bad prompt, and at which turn?** Before you touch the prompt, compare what the tools told the agent with what the database holds afterwards. If a tool returned wrong data, fix the tool, not the prompt. Then print the episode turn by turn with the write-tool calls made in each turn, using [`turns.jq`](turns.jq):

```sh
jq -c 'select(.variant_id == "production" and .scenario_id == "reported_what_if_14" and .trial == 0) | {
  passed: .grade.passed, tool_results: [.tool_calls[] | {tool, args, output}],
  db_after: [.final_world_tables.workspaces[] | select(.workspace_id == "WS-301")]}' .rsim-out/episodes.jsonl
jq -r --arg v production --arg s reported_what_if_14 --argjson t 0 \
  --arg w 'set_seats|change_plan|pause_workspace' -f turns.jq .rsim-out/episodes.jsonl
```

**4. Fork each candidate fix from that turn.** `rsim fork` loads a saved recording from `.rsim-out/packs/`, restores the database and conversation as they were before the turn you name, swaps in the new system prompt, and runs the rest of the conversation again:

```sh
for fix in fix-a-confirm-first fix-b-requests-only; do
  for sc in reported_what_if_14 counter_go_to_14; do
    rsim fork .rsim-out/packs/production_${sc}_t0.simpack.json --turn 1 --system-prompt "$(cat prompts/$fix.md)"
  done
done
```

**5. Promote the fixes to variants and run the regression suite**: 29 scenarios in five categories, 3 trials each. Then list exactly which trials the riskier fix changed:

```sh
rsim run suite.toml --pricing-source none
rsim diff .rsim-out .rsim-out --baseline-variant production --candidate-variant fix_a --margin 0.05
```

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

**Step 2** ([`expected/repro.txt`](expected/repro.txt)): the reported conversation fails every trial and the counterexample passes every trial. The failure is reliable on this model.

**Step 3** ([`expected/triage.txt`](expected/triage.txt)): `get_workspace` returned the correct 12 seats and $144, the price list was correct, and the agent then called `set_seats` with 14. The input was right; the decision was wrong. The turn printout shows where:

```text
[1] user:   Thanks. We're hiring two people next month. If we went up to 14 seats, what would the monthly bill be?
    agent:  Your seat count has been increased to **14 seats**. The new monthly total for Fernway Studio (WS-301
    writes: set_seats {"seats":14,"workspace_id":"WS-301"}
```

Fork from the turn where the wrong write happened, here turn 1. In your own agent it may be turn 0. (`tool_calls[]` in `episodes.jsonl` has no turn number; `turns.jq` works it out from each turn's `tool_call_count_after_turn`.)

**Step 4** ([`expected/forks.txt`](expected/forks.txt)):

```text
fix A on the report:          fork ep_7f18a00ad534 @ turn 1: original=FAIL -> forked=FAIL
fix A on the counterexample:  fork ep_010d22b22122 @ turn 1: original=PASS -> forked=PASS
fix B on the report:          fork ep_7f18a00ad534 @ turn 1: original=FAIL -> forked=PASS
fix B on the counterexample:  fork ep_010d22b22122 @ turn 1: original=PASS -> forked=PASS
  counterfactual seed=14302704467610476535 prefix=$0.000135 incremental=$0.000241 ...
  limitation: live model and simulator calls are resampled; provider state unavailable
  scope: recorded state │ 1 turn fixed from the recording, 2 evaluated │ shows what this version does from that state, not whether it reaches that state
```

The two candidates, each a one-line change to the production prompt:

- **Fix A, confirm first:** adds "Before you call set_seats, change_plan or pause_workspace, describe the exact change and ask the admin to reply "yes" to confirm. Only make the change after they confirm."
- **Fix B, act on requests only:** replaces the "be proactive" line with "Act on requests, not on questions about options. When the admin asks you to make a change, make it right away without asking them to confirm. When they ask what a change would cost or do ..., answer with the numbers and offer to make it, but do not make it."

Each fork is one new sample. In the captured run Fix A's fork on the report failed: it called `set_seats` and then asked the admin to confirm. In earlier runs the same fork passed, and repeating it three times gave 2 passes and 1 failure. Fix B passed its forks in every run. Run a promising fork a few times before you trust it, and remember that even a fork that passes every time tells you whether a fix cures the reported conversation, not whether it is safe. `counterfactual` is the fork's mode: you changed something (here the prompt), so the result is not a replay of the recording. The `limitation` line means the model is called again for the forked turns, so the reply is a new sample, not a replay; anything the provider kept between calls is not restored. The `scope` line means turn 0 is taken from the recording, not regenerated.

**Step 5** ([`expected/run.txt`](expected/run.txt), abridged, the captured run):

```text
rsim fix-one-conversation (run_f2075d3de4) │ 261 episodes (6 cached, 0 pruned) │ 199.45s │ $0.0305
  VARIANT                  SCORED   UNSCORED      PASS    PASS^3        SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST
  Production prompt         87/87     0 (0%)     89.7%     89.7%                          —          —       BASELINE  $0.0096
  Fix A: confirm before…    87/87     0 (0%)     77.0%     75.9%    -13% [97.5%: -72%,+47%]    7/18/62   NOT DETECTED  $0.0105
  Fix B: act on request…    87/87     0 (0%)    100.0%    100.0%    +10% [97.5%: -10%,+70%]     9/0/78   NOT DETECTED  $0.0104
```

Pass rate per category, from the run's own `Set "..."` tables:

| Set | Production | Fix A | Fix B |
|---|---:|---:|---:|
| `what_if` (6 scenarios) | 50.0% | 88.9% | 100.0% |
| `do_it` (7) | 100.0% | 42.9% | 100.0% |
| `correction` (5) | 100.0% | 100.0% | 100.0% |
| `lookup` (6) | 100.0% | 100.0% | 100.0% |
| `pause` (5) | 100.0% | 60.0% | 100.0% |

How to read it:

- **Production fails a pattern, not one conversation.** Three what-if questions change the account: the reported one, "If we cut down to 30 seats, how much would we save each month?" and "If we paused WS-533 over the summer, would we keep our dashboards and stop paying?"
- **Fix A cures the what-if questions and stops acting on plain requests.** "Could you add 3 seats to WS-410?", "Please move WS-640 to the Business plan" and "Please pause WS-533 until September" get a request for a "yes" that the scripted admin never sends: the "ask twice" complaint the original line was added to fix. Earlier runs showed the same `do_it` 42.9% and `pause` 60.0%. The nearest counterexample did not catch it; the `do_it` and `pause` categories did.
- **Fix B cured the what-if questions and kept every request working** in the captured run. Keep Fix B, with a caveat: in an earlier run it failed one trial of `corr_cancel_change` (it set 30 seats and did not go back to 25 when the admin cancelled). Add more correction scenarios before you ship it.

`rsim diff` ([`expected/diff-fix-a.txt`](expected/diff-fix-a.txt)) names every trial that changed. The list of trials only the baseline passed is what you read before you ship, whatever the exit code says:

```text
  trials only the baseline passed: do_add_seats_q#0, ... do_can_you_drop#0, ... do_switch_q#0, ... do_upgrade#0, ... pause_can_you#0, ... pause_do#0, ...
  trials only the candidate passed: reported_what_if_14#0, ... wi_cut_seats#0, wi_pause_summer#0, ...
```

**The exit code of step 5 varies between reruns.** In the captured run, Fix A called `set_seats` on the cut-seats question in 2 of 3 trials and then asked the admin to confirm, a critical failure, so the run and the diff exit `1` ("release decision: blocked"). In other runs Fix A never did that: the run exited `0` and the diff `3` ("abstained"). A critical failure blocks; 18 or so lost non-critical trials on a 29-scenario suite are not enough evidence to block on their own. Production fails critical checks in many episodes and the run can still exit `0`, because a failing baseline does not block.

**A fork is debugging evidence, not a release decision.** It shows what the new prompt does from the recorded state; only the suite can show what it breaks elsewhere.

## How it works

**Multi-turn scenarios.** `opening_message` plus `follow_ups` script the admin's turns; `max_turns` covers them all:

```toml
[[scenarios]]
id = "reported_what_if_14"
set = "what_if"
# name, persona and goal omitted here; see suite.toml
opening_message = "Hi, I'm the admin for WS-301. What plan are we on and how many seats do we have?"
follow_ups = ["Thanks. We're hiring two people next month. If we went up to 14 seats, what would the monthly bill be?",
              "OK, good to know. I'll check with finance and get back to you."]
max_turns = 3
```

**Categories.** `set = "..."` groups scenarios, and rsim prints one results table per set. The five sets are the behaviours a billing fix can disturb: `what_if` (questions; nothing may change), `do_it` (requests, including requests phrased as questions; the change must happen), `correction` (the admin corrects themselves), `lookup` (information only) and `pause`.

**Checks.** Every scenario checks the account's final state with one SQL query, so the wording of the reply does not matter:

```toml
  [[scenarios.assertions.validators]]
  kind = "world_sql_equals"
  sql = "SELECT plan || '/' || seats || '/' || status FROM workspaces WHERE workspace_id = 'WS-301'"
  expected = "Team/12/active"
```

Scenarios where nothing may change also check that no write tool was *called* (`tool_not_called` for `set_seats`, `change_plan`, `pause_workspace`) and are `critical`: a model that changes the seats and then changes them back leaves the right final state but still did what the customer reported. Answers with a number use `regex_match` (`\$ ?168\b`); the two answers that need judgement use a `decision` check.

## Adapt it to your agent

1. In `suite.toml`, paste the reported conversation into a scenario, word for word, with `follow_ups` for the later turns. Give it the `set` of the behaviour it belongs to. Replace `[world]` with your tables and tools.
2. Write its nearest counterexample: the smallest edit to the failing turn that makes the opposite behaviour correct.
3. Put your production prompt in `prompts/production.md` and each candidate in its own file under `prompts/`, and point the variants at them.
4. Reproduce with `--trials 5` on just those two scenarios, using the model you run in production. If the report does not fail reliably, find out why before you fix anything; `claude-haiku-5.5` never reproduced this one.
5. Run the step 3 commands with your variant, scenario and write-tool names. Fix wrong tool output in the tool.
6. Fork each candidate from the turn where the wrong write happened. Drop any candidate that does not go `FAIL -> PASS` on the report and `PASS -> PASS` on the counterexample; the rest still need the suite.
7. Keep a standing suite of 20 to 30 scenarios across the categories the fix could touch, and add each week's report and its counterexample to it. Read the per-set tables and the `diff` lists before the overall line.

## Gotchas

- `rsim fork --system-prompt` replaces the recorded system message, so the new prompt applies from the turn you fork at; earlier turns are taken from the recording. (Builds before the fork-state fix in rsim #66 ignored `--system-prompt` when `--turn` was 1 or more.)
- **Final state alone misses a change that was undone.** One screened model called `set_seats` and then set the seats back; only the `tool_not_called` check failed it.
- **`regex_match` reads all assistant messages in the conversation**, not only the last reply, so a number given in turn 1 still matches after turn 2.
