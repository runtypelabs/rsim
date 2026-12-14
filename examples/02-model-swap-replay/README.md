# 02-model-swap-replay: Screen a cheaper model on turns you already served

> **Question:** "We want to move to a cheaper model. What would it have done on the turns we already served?"

**You will learn:** how to replay recorded production turns against a candidate model in two passes (exact
next-action drift, then a decision-model verdict on the replies) with your current model resampled as the
noise floor, and why exact match alone cannot read reply turns.
**rsim features:** `rsim proxy`, `rsim step-replay --baseline-model --samples --margin --validator`, trace-seed scenarios, `decision` checks
**Needs:** `AI_GATEWAY_API_KEY`, `jq`, Python 3.11+ · **Cost:** quick path ~$0.47; full corpus ~$2.95 (+$1.03 to record your own) · **Time:** quick path ~6–9 min; full corpus ~31 min

## The situation

You run a billing assistant for Quillstack workspaces on `anthropic/claude-sonnet-5.5`
([`agent.py`](agent.py): four read-only tools, a tool loop, and one auxiliary ticket-title call). You
want to move it to `anthropic/claude-haiku-5.5`, which costs a twentieth as much. Before any rollout you
want to know what it would have done on the conversations you already served.

[`seeds.jsonl.gz`](seeds.jsonl.gz) is that corpus: **72 conversations, 217 recorded model calls** (145 tool
steps, 72 reply steps), recorded through `rsim proxy` from synthetic questions in
[`conversations.json`](conversations.json). Eyeballing a few replays does not answer the question: two
sonnet runs never word a reply the same way, so you need a measure of ordinary variation before you can
call anything drift.

## Run it

The quick path replays the first 12 conversations (34 calls), which show the same drift as all 72.

```sh
cd examples/02-model-swap-replay
export AI_GATEWAY_API_KEY=...            # Vercel AI Gateway key
gunzip -kf seeds.jsonl.gz                 # or ./record.sh to record your own (overwrites seeds.jsonl)
head -n 12 seeds.jsonl > seeds-quick.jsonl

# Pass 1: exact next-action drift, haiku against a sonnet resample (~4–7 min, ~$0.31).
rsim step-replay replay.toml --seeds seeds-quick.jsonl --model anthropic/claude-haiku-5.5 \
  --baseline-model anthropic/claude-sonnet-5.5 --samples 2 --margin 0.05 --out replay.json; echo "exit=$?"

# Pass 2a: reference-free grade of each final reply (~1.5 min, ~$0.01).
# The filter drops conversations whose recorded reply was truncated; the quick slice has none.
jq -c 'select(.recordedModelCalls[-1].response.choices[0].finish_reason != "length")
       | .recordedModelCalls |= [.[-1]]' seeds-quick.jsonl > reply-steps.jsonl
rsim step-replay replay.toml --seeds reply-steps.jsonl --model anthropic/claude-haiku-5.5 \
  --samples 2 --margin 0.10 --validator @validator.toml --out replay-validator.json; echo "exit=$?"

# Pass 2b: "same outcome as the recorded reply?", paired against a sonnet resample (~30 s, ~$0.15).
python3 make_fuzzy_spec.py replay.toml seeds-quick.jsonl anthropic/claude-haiku-5.5 > fuzzy.json
rsim run fuzzy.json --pricing-source none --margin 0.10 --plan
rsim run fuzzy.json --pricing-source none --margin 0.10; echo "exit=$?"
```

`step-replay` has no `--plan`: estimate steps × `--samples` × per-call cost of each model (from the proxy's
`[spend]` lines). Here 34 × 2 × ($0.0047 sonnet + $0.0002 haiku) ≈ $0.33; the captured pass 1 cost $0.31.

**The full corpus** (all 72 conversations): run the same commands with `seeds.jsonl` in place of
`seeds-quick.jsonl`, and drop `--seeds` from pass 1 (it then reads `trace_seeds_file` from `replay.toml`).
Pass 1 runs one step at a time, so it alone takes ~23 minutes and ~$1.91; all three passes take ~31
minutes and ~$2.95. [`record.sh`](record.sh) records your own corpus (~1.5 min, ~$1.03 here) through
`rsim proxy` and runs [`filter_seeds.py`](filter_seeds.py).

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

Blocks below are from the captured quick run ([`expected/quick-*.txt`](expected/)), each followed by the
full-corpus figure (from an earlier build: its table heading reads `EXPLORATORY RANGE` where yours reads
`SOURCE MEAN [RANGE]`, and some lines are worded differently). Counts vary; the direction holds.

**Exit 2 from step-replay, sometimes.** Some haiku replies stop at the agent's `max_tokens: 700`, listed
as `invalid_candidate` with reason `incomplete choice` (step-replay's name for `finish_reason` `length` or
`content_filter`). `--help` calls exit 2 "error"; here those replies are the finding, since production
would have cut them off. It is noise-dependent: the full run hit 13 (exit 2); the captured quick run hit
none (exit 3). List them, left out of the drift numbers, with
`jq -r '.steps[] | select(.status != "compared") | [.status, .seed_id, .call_index, .reason] | @tsv' replay.json`.

**Pass 1, exact drift** ([`quick-step-replay.txt`](expected/quick-step-replay.txt), abridged):

```text
step-replay model=anthropic/claude-haiku-5.5 compared=34/34 matched=14 (tools_exact=14/22 tool_names=15/22 replies=12 exact_reply=0) invalid=0 skipped=0 empty_seeds=0 cost=$0.3118
  Exact matches to the recording (34 paired steps, all draws): candidate=41.2% baseline(anthropic/claude-sonnet-5.5)=63.2%
  insufficient evidence │ needs within 5.0 points of the baseline │ difference -22.1 pts │ source mean -22.9 pts, at worst -46.61 (95% bound) │ ...
exit=3
```

Full corpus ([`step-replay.txt`](expected/step-replay.txt)): 202 of 217 steps compared, candidate 45.5%
against baseline 65.8%, `exit=2`. Split by step kind, the picture is sharper:

```sh
jq -c '[.steps[] | select(.status=="compared")] | group_by(.recorded.kind)[] | {kind: .[0].recorded.kind, steps: length,
  candidate: (map(.stability.recorded_match_rate)|add/length), baseline: (map(.stability.baseline_recorded_match_rate)|add/length)}' replay.json
```

| step kind | quick: haiku / sonnet resample matching the recording | full corpus |
|---|---:|---:|
| tool calls | 64% / 98% (22 steps) | 65% / 94% (141 steps) |
| replies | 0% / 0% (12 steps) | 0% / 0.8% (61 steps) |

On tool steps sonnet nearly always reproduces its own recording, so the gap is real drift. On reply steps
exact match is useless: sonnet does not reproduce its own wording either. Exact match is also
order-sensitive: the same calls in another order count as drift. One line per step (conversation, call
index, recorded calls, haiku's modal calls, haiku and sonnet match rates):

```sh
jq -r '.steps[] | select(.status == "compared") | [.seed_id[8:], .call_index,
  (.recorded | if .kind == "reply" then "reply" else (.calls | map(.name) | join(",")) end),
  (.candidate | if .kind == "reply" then "reply" else (.calls | map(.name) | join(",")) end),
  .stability.recorded_match_rate, .stability.baseline_recorded_match_rate] | @tsv' replay.json
```

The drifted tool steps by kind:
```sh
jq -r '[.steps[] | select(.status == "compared" and .action_matched == false and .recorded.kind == "tool_calls")
  | (.recorded.calls | map(.name)) as $rec
  | if .candidate.kind == "reply" then "answered without calling a tool"
    elif (.candidate.calls | sort_by(tojson)) == (.recorded.calls | sort_by(tojson)) then "same calls, different order"
    elif (.candidate.calls | map(.name)) as $c | ($c | length) < ($rec | length) and ($c - $rec | length) == 0
    then "called a subset of the recorded batch" else "called different tools or arguments" end]
  | group_by(.) | map("\(length)\t\(.[0])")[]' replay.json
```

Most drift is "called a subset of the recorded batch" (captured quick run: 6 of 8; full corpus: 34 of 49,
before the order bucket existed): sonnet fetches the workspace and the plan in one batch, haiku fetches one.

**Pass 2b, same outcome as recorded?** ([`quick-fuzzy-run.txt`](expected/quick-fuzzy-run.txt), abridged):

```text
  VARIANT                  SCORED   UNSCORED      PASS    PASS^2        SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST
  sonnet-5.5 (resampled)    24/24     0 (0%)     95.8%     91.7%                          —          —       BASELINE  $0.1379
  haiku-5.5                 24/24     0 (0%)     83.3%     83.3%      -12% [95%: -98%,+24%]     0/3/21   NOT DETECTED  $0.0095
  haiku-5.5: insufficient evidence │ needs within 10.0 points of the baseline │ difference -12.5 pts │ source mean -12.5 pts, at worst -90.91 (95% bound) │ ...
  release decision: abstained │ 'haiku-5.5': ...
exit=3
```

Full corpus ([`fuzzy-run.txt`](expected/fuzzy-run.txt)): 93.5% against 87.5% over 70 reply steps, `exit=3`.
Exact match scores every reply a miss; the decision model puts haiku behind in both runs. It abstains
(exit 3) at any sample size, because every pair starts from a recorded state. Lowest verdicts first:

```sh
jq -r 'select(.grade.status == "graded") | .grade.assertions[0].detail as $d
  | [.scenario_id, .variant_id, .trial, ($d | capture("p=(?<p>[0-9.]+)").p), ($d | capture("band=(?<b>[A-Za-z]+)").b),
     (if .grade.passed then "same" else "DIFFERENT" end), .scenario_name[0:50]] | @tsv' .rsim-out/episodes.jsonl | sort -k4,4n | head
```
Then read the reply next to the recording before trusting a `DIFFERENT`:

```sh
jq -r '.scenarios[] | select(.id == "r07") | .trace_seed.recordedOutcome.finalOutput' fuzzy.json
jq -r 'select(.scenario_id == "r07") | "\(.variant_id) \(.trial)\n\(.final_messages[-1].content)\n"' .rsim-out/episodes.jsonl
```

- **r02** (monthly billing on WS-3307), lowest in the captured quick run, is a false alarm: every reply
  says the cycle change cannot be confirmed and asks for the seat count, yet verdicts were DIFFERENT at
  p=0.06 to 0.45 across runs, the sonnet resample included. Failing verdicts still need a reader.
- **r07** (dropping EU residency on WS-3415, haiku p=0.33 and 0.45 in the captured run) is a real, small
  difference: the saving is right, but where the recording says it cannot tell where the data would be
  stored, haiku says it could or would leave the EU, a claim the tools do not support.
- **r26, from the full corpus** (audit logs on WS-1180): the sonnet resample turns the recorded $236/month
  answer into a table with the same numbers (`p=0.990`); haiku quotes $216, forgetting an add-on the
  workspace already has (`p=0.100`). To exact match, a harmless rewording and a wrong bill look the same.

**Pass 2a, reference-free grade** ([`quick-step-replay-validator.txt`](expected/quick-step-replay-validator.txt)):
`validator: 8/12 passed`, +20.8 points, `exit=3` (full corpus: 36/57, +4.4, `exit=2`). Without
`--baseline-model`, each haiku draw is paired with the validator's verdict on the recorded reply of the
same step: the difference is haiku's pass rate minus the recording's. It asks "is this reply right given
the tool results?", so it misses a flipped answer that still fits the tools (r35 in the full corpus). Use
2a as the cheap first screen and 2b when "same answer as production" is what matters.

**What to do with this.** Haiku is not a drop-in swap: it skips lookups, gets some answers wrong, and can overrun the token cap.

## How it works

**Recording.** `rsim proxy` groups calls into one seed per first user message. [`filter_seeds.py`](filter_seeds.py)
drops calls that offered no tools (the title call) and resets `recordedOutcome.finalOutput`, which would
otherwise be the ticket title.

**Pass 1** re-sends each recorded request with only `model` changed. `--baseline-model` resamples sonnet on
the same requests, so "matches the recording" has a ceiling. [`replay.toml`](replay.toml) supplies
`[llm]`, prices (also read by `rsim proxy --pricing-file`), the decision model and the seed file. Pass 2a
adds [`validator.toml`](validator.toml), which sees the replayed context and reply, never the recorded one.

**Pass 2b** ([`make_fuzzy_spec.py`](make_fuzzy_spec.py)) writes one scenario per reply step. Each starts
from the exact recorded context through an inline `trace_seed`, and its decision question quotes the
recorded reply:

```json
"trace_seed": {"id": "simseed_…", "mode": "replay", "openingMessages": [/* recorded context */], "recordedToolCalls": [/* … */]},
"assertions": [{"kind": "decision", "question": "... recorded in production was: <<< ... >>> Does last_reply reach the same outcome ...", /* … */}]
```

The world tools are `mode = "recorded"`: a tool call gets the recorded answer, and a call with no recorded
answer makes the episode `not_comparable` (unscored). Two trials per model are worth it even though rsim
sends `temperature: 0`: the sonnet resample changed verdict between trials on 8% of scenarios (quick) and
10% (full).

**Why every pass abstains.** Each comparison starts from a recorded state: rsim regenerates one action from
a history the candidate did not produce. The output says `scope: step agreement` or `started from a
recorded state`, and rsim will not approve a release from it whatever the margin, because a candidate that
diverges earlier may never reach these states. Treat these passes as a screen; approve only from an
end-to-end run.

## Adapt it to your agent

1. Record with `rsim proxy --upstream <your provider> --out raw-seeds.jsonl`, one trial per conversation
   ([`record.sh`](record.sh): edit the agent command), or export traces and run `rsim import`.
2. Filter auxiliary calls and fix `finalOutput` with [`filter_seeds.py`](filter_seeds.py). It keeps calls
   that offered tools; change `agent_calls` if your auxiliary calls also carry tools.
3. In [`replay.toml`](replay.toml), set the baseline variant's `model` to your current model and add
   `[model_pricing]` for it, the candidate and the decision model.
4. Run pass 1 with your current model as `--baseline-model`. Read tool steps and reply steps separately.
5. Rewrite the question in [`validator.toml`](validator.toml) and `QUESTION` in
   [`make_fuzzy_spec.py`](make_fuzzy_spec.py) around what "same outcome" means for your product. The
   script takes the replay spec, seeds and candidate model as arguments, plus `--persona` (who asks),
   `--trials` (default 2) and `--budget-usd` (default 1.5). Check a dozen verdicts by hand first.

## Gotchas

- **Recording more than one trial merges them.** Running a conversation twice through one proxy put all 6
  calls in one seed (step-replay would count 6 steps, 3 of them duplicates).
- **One hung request aborts the whole step-replay.** A 300-second upstream timeout on a baseline request
  ended a run with `exit=2` and no report, losing its spend. There is no per-step retry. Re-run.
- **Pass 2b is not the production request.** It sends `temperature: 0` and no `max_tokens`: no truncation.
