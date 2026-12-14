# 14-hillclimb-with-a-coding-agent: Let a coding agent improve the prompt, then check the gain on held-out data

> **Question:** "Can a coding agent improve our agent's prompt and tool descriptions against a dev set, and can we tell afterwards whether the gain is real?"

**You will learn:** how to set up a loop with a locked evaluator, one editable surface and a fixed budget per experiment; why five candidates belong in one multi-variant run, and why that run cannot approve anything; how a held-out set the loop never sees, checked once, tells you whether the gain is real; and why a fix for a weak model needs a control run on a strong one.
**rsim features:** multi-variant runs, `tool_surface.help_text_overrides`, `world_sql_equals`, `[decision]`, `--budget`, the shared episode cache, `--no-cache`, `release.status`, exit codes 0/1/2/3
**Needs:** `AI_GATEWAY_API_KEY`, `jq`, `python3`, a coding agent (Claude Code, Codex or similar) · **Cost:** ~$0.04 for round 0, ~$0.30–0.45 per round, ~$0.11 for `confirm.sh` · **Time:** 3–6 min per round

## The situation

A makerspace reservation agent books, moves and cancels machine time. It has seven tools whose
descriptions are one word each ("Check.", "Reserve.") and a one-line prompt. On `openai/gpt-5-nano`
it passes about a third of the dev suite. You want a coding agent to improve it, and you want to know
afterwards whether the improvement is real or fitted to the dev scenarios.

| Locked (the evaluator) | Editable by the loop | Never seen by the loop |
|---|---|---|
| `suite.dev.toml` (20 scenarios, 2 trials), `tools.json`, `fanout.sh`, `record.py`, `summarize_failures.py` | new files in `candidates/`, `champion.txt` | `suite.holdout.toml` (12 scenarios), `confirm.sh`, `runs/holdout-*` |

Every check is a `world_sql_equals` check on the reservations table: was the right booking created,
moved or cancelled, and nothing else? There is no LLM judge for the loop to learn to please.
`program.md` is the one instruction file for the coding agent: the goal, what it may edit, what it
must not touch, the steps of a round, and when to stop. `logged-run/` holds the run made for this
example: its candidates, `results.tsv`, `champion.txt` and the confirmation output.

## Run it

From this directory, measure the baseline (round 0):

```sh
export AI_GATEWAY_API_KEY=...
./fanout.sh
python3 summarize_failures.py
```

Then start your coding agent here with one instruction:

```text
Follow program.md. Use RSIM=rsim. Report when you stop.
```

Each round it reads the failures, writes five `candidates/cNN-*.toml` files, runs them together with
`./fanout.sh candidates/cA.toml ...`, and copies a `keep` into `champion.txt`. When it stops, you (not
the agent) run the held-out check once:

```sh
./confirm.sh
```

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

Round 0 has no candidates and no decision, so rsim exits 1 (checks failed); on the current build it
measured the baseline at 32.5% (35.0% in the logged run, which ran on an older build and before the
`two_slots_one_day` check was tightened to require one morning and one afternoon booking). From round 1 on, every
round exits 3 (not enough evidence), which is correct for a search. `logged-run/results.tsv`, abridged:

```text
round  candidate           dev_pass  delta   scenarios improved/harmed  status
0      c00-baseline        35.0                                         champion
1      c01-slot-values     62.5      +27.5   10/4                       discard
1      c02-read-rules      75.0      +40.0   11/0                       keep
1      c05-act-dont-ask    72.5      +37.5   11/3                       discard
2      c02-read-rules      77.5                                         champion
2      c06-kind-values     92.5      +15.0   5/0                        keep
3      c06-kind-values     82.5                                         champion
3      c13-create-warns    92.5      +10.0   4/1                        discard
3      c15-no-rules-call   40.0      -42.5   0/12                       discard
```

In the logged run, "call `get_rules` first" and "list the exact `kind` values" were kept; round 3
kept nothing, and c15 (drop the `get_rules` line) showed that the round 1 change matters. Every
interval in the file crosses zero. The same champion, c06, scored 92.5% in the round that kept it and
82.5% one round later on the same scenarios: that is selection plus noise.

`./confirm.sh` was run once for the logged run (`logged-run/confirm-first.txt`) and again on the
current rsim build to check the script (`logged-run/confirm-rerun.txt`). In your loop, run it once.
The rerun:

```text
== weak (openai/gpt-5-nano) plan: 12 scenarios × 2 trials │ unseen loss bound if all pairs tie: 26.46 pts; ...
   baseline: 37% pass (9/24)
   champion: 83% pass (20/24)
   release: abstained: 'champion': Exact sign test at a 2.50% error rate: 3 of 12 independent sources
   improved on every pair against 0 harmed (p=0.1250). ...
   exit 3: NOT ENOUGH EVIDENCE: this is not a pass; the held-out set cannot confirm the gain
== strong (anthropic/claude-haiku-5.5) plan: 12 scenarios × 2 trials is too small for equal outcomes to
   clear a 10.0-pt margin (unseen loss bound 22.09 pts; need 29 independent scenarios and at least 10 pairs, ...)
   baseline: 54% pass (13/24)
   champion: 100% pass (24/24)
   release: approved: Every candidate met the source rule and no critical check failed.
```

On the weak model every confirmation showed a large held-out gain (20/24 against 9/24 here, 23/24
against 10/24 in the logged run) that 12 scenarios could not confirm. A superiority claim at 12
scenarios needs most scenarios to improve on both trials; 3 of 12 gave p=0.125 here, and even 5 of 12
(p=0.031, in an earlier rerun) missed the 0.025 threshold. Exit 3 on a 12-scenario held-out set is the normal result. To confirm the gain, add
held-out scenarios and run `confirm.sh` again on the same champion. Both runs use fresh episodes
(`--no-cache`, "24 fresh, 0 reused"), because reused or adaptively chosen data cannot confirm anything.

The strong control asks a non-inferiority question (no more than 10 points worse). Its plan line and
its approval are both true: 12 scenarios that all *tie* could not clear the margin, but scenarios that
*improve* count as evidence too, and in both captured draws enough improved (5 of 12 here) with none
harmed. Treat
that approval as one possible draw; an independent rerun of the same check abstained (one scenario harmed).

## How it works

**One multi-variant run per round.** `fanout.sh` writes one spec with the champion as the baseline
plus every candidate, and runs it once under one `--budget`. The champion's episodes come from the
shared cache when they can, and a round that dies to a provider error reruns only the episodes that
errored. rsim splits the release error rate across the five candidates, because picking the best of
five on the same 20 scenarios is a search, so it approves none of them. rsim also warns "Reused
fixed-horizon data are not independent new evidence": cached champion episodes are fine for
screening, but they cannot confirm anything, which is why `confirm.sh` uses `--no-cache`.

**The keep rule is a screening rule.** `record.py` keeps the candidate with the highest dev pass rate
among those that improve at least two scenarios (passed a trial the champion failed) and harm none
(failed a trial the champion passed); the shorter file wins a tie. It counts scenarios, not points, so
it means the same on a 6-scenario suite. It decides what to try next, not whether the change is
better: only the held-out run can say that.

**The control run.** Prompt fixes for a weak model often restate what a strong model already does,
and sometimes get in its way. `confirm.sh` runs the same two prompts on `claude-haiku-5.5` to check.

## Adapt it to your agent

Edit these, or the scripts run but print wrong or empty results:

- `suite.dev.toml` and `suite.holdout.toml`: your world, scenarios and checks. Make the held-out set
  cover case types the dev set does not, not just more of the same.
- `tools.json`: your tools. World tool `mode` is `query_one`, `query_rows`, `execute`, `static` or
  `recorded` (see the legend). `summarize_failures.py` reads tool names and read-only flags from it
  (or from `$TOOLS`).
- `candidates/c00-baseline.toml`: your current prompt and descriptions; `confirm.sh` reads its path from
  `BASELINE`.
- `program.md`: the goal section and the tool list. `fanout.sh` takes `MODEL` and `BUDGET` (default
  0.60); `confirm.sh` takes `MODEL`, `STRONG` and `BUDGET` (default 1.00).

Size the held-out suite first. Below 6 independent held-out scenarios and 10 comparable pairs,
`confirm.sh` can only exit 3; `confirm.sh` prints rsim's plan line before it spends anything.

Read why the baseline passes before you start. One adaptation of this loop to a room-service agent had
a 50% baseline that was hollow: its "refuse" scenarios passed only because the agent could not find
anything to order. Candidates that fixed discovery then failed them, and the champion fell from 100%
on dev to 50% on held-out because no dev scenario covered "order the allowed part, refuse the rest".

## Gotchas

- **Small dev slices swing.** One scenario flipping on both trials moves a 20-scenario pass rate 5
  points, and c06 moved 10 between two runs of the same prompt.
- **A fix can help the weak model and hurt the strong one.** It did not happen in the logged run;
  that is why the control exists.
- **Selection effects.** Each round keeps the best of five on the same dev data, so the kept number is
  biased upward.
- **Provider timeouts break a round.** The first attempt at round 2 in the logged run exited 2 after
  ten minutes: 15 of 240 episodes hit an upstream `llm_timeout` after 300 seconds. `fanout.sh` records
  nothing on exit 2. Deleting `runs/round-2` and rerunning reused the 225 finished episodes and cost
  $0.04. The failed attempt ($0.43) is not in `results.tsv`.
- **Stuck tool loops.** The suites set `max_identical_tool_repeats = 0`, so an episode where a small
  model repeats one tool call ends at `max_tool_rounds` and fails its check; otherwise rsim stops it
  with `client_model_stall` and the run exits 2.
- **A promoted champion is rerun.** In `results.tsv`, c06 cost $0.0735 as a round 2 candidate and
  $0.0712 again as the round 3 champion: its candidate episodes were not reused as baseline episodes.
