# Worked examples

Each numbered directory answers one question that a team iterating on an agent actually asks, with a
spec you can run, the output of a real run, and notes on adapting it to your own agent. The agents,
companies and data are invented. The numbers are not: every result quoted in a README came from
running that example against live models.

| | Question | You use | Cost | Time |
|---|---|---|---:|---:|
| | **Start here** | | | |
| [01](01-where-does-the-rule-go/) | The agent broke a policy. Where should the rule go: prompt, memory, skill, tool description or a runtime guard? | variants, `guards`, `critical` checks | $0.13 | 1 min |
| | **Changing the model** | | | |
| [02](02-model-swap-replay/) | What would a cheaper model have done on the turns we already served? | `proxy`, `step-replay`, `decision` checks | $0.47 to $2.95 | 6 to 31 min |
| [03](03-model-upgrade-noise-floor/) | The new model scores a few points higher. Is that real, or run-to-run noise? | A/A variants, `diff --margin` | $0.55 | 5 to 10 min |
| [04](04-cheaper-model-hard-rules/) | Can a cheaper model run this agent without breaking rules that must never break? | `critical` checks, `all` / `not`, `decision` | $2.00 | 6 min |
| | **Changing the tools** | | | |
| [05](05-tool-schema-ab/) | The model keeps sending bad arguments. Better tool descriptions, or better error messages? | `tool_surface`, `diagnose` | $0.26 | 7 to 10 min |
| [06](06-too-many-tools/) | Does a long, overlapping tool list make the agent pick the wrong tool? | `only_tools`, `hide_tools` | $0.23 | 3 min |
| | **Changing the prompt and the output** | | | |
| [07](07-structured-output-validator/) | The JSON parses, but is it valid for this account? | `exec` checks, `world_tables` | $0.65 | 4 min |
| [08](08-fix-one-conversation/) | A customer reported one bad conversation. Does the fix cure it without breaking the rest? | `fork`, `diff` | $0.04 | 2 to 5 min |
| [09](09-prune-the-system-prompt/) | The prompt has grown to twenty sections. Which can go? | `diagnose --ablate`, `skills` | $0.37 | 4 to 6 min |
| | **Hard situations** | | | |
| [10](10-simulated-users/) | Which kinds of customer break the agent: pushy, confused, or one-word replies? | `dynamic_persona`, `follow_ups` | $0.20 | 3 to 4 min |
| [11](11-verify-before-claiming/) | The agent says "done" when the record says otherwise. How often, and does one paragraph fix it? | `exec` and `decision` checks | $0.20 | 4 to 5 min |
| | **Working with what you already have** | | | |
| [12](12-wrap-your-agent/) | We already have an agent. Can we test a branch of it without porting it to a framework? | `cli_command` target, `proxy`, `diff` | $0.25 to $0.40 | 4 to 7 min |
| [13](13-tune-the-judge/) | The LLM judge and our support lead disagree. How do we fix the judge without rerunning the agent? | `regrade`, `llm_rubric` | $0.37 | 3 min |
| [14](14-hillclimb-with-a-coding-agent/) | Can a coding agent improve the prompt against a dev set, and is the gain real? | multi-variant search, held-out set | $0.30 to $0.45 a round | 3 to 6 min a round |
| [15](15-ci-gate/) | How do we block a pull request that makes the agent worse? | `[decision]`, exit codes, cache | $0.11 | 2 min |

Costs and times are what one full pass through the README measured; yours will differ a little.

## Before you run one

1. **Install rsim** ([Install](../README.md#install)), or from a checkout: `cargo build` and put
   `target/debug` on your `PATH`. Check with `rsim --version`.
2. **Set a key.** The examples call live models through the [Vercel AI Gateway](https://vercel.com/ai-gateway),
   so one key covers every provider they use, including the judge and the decision model:

   ```sh
   export AI_GATEWAY_API_KEY=...
   ```

   To use a provider directly instead, change the `[llm]` block and the model names in the spec; nothing
   else depends on the gateway. Each spec declares its own prices in `[model_pricing]`, which is why the
   commands pass `--pricing-source none`.
3. **Run commands from the example's directory**, and run `--plan` first. It lists the episodes and checks
   a run would make without calling a model.

Every example keeps its captured output in `expected/`. Models are not deterministic, so compare the shape
of your result (which variant is ahead, which scenarios fail, the exit code) and not the digits.

## Reading rsim output

The examples lean on the same handful of terms. They are defined here once.

**The summary table.** One row per variant.

| Column | Meaning |
|---|---|
| `SCORED` / `UNSCORED` | Episodes that were graded, and episodes that were not (errors, or nothing comparable to grade). |
| `PASS` | Share of scored episodes in which every check passed. |
| `PASS^3` | Share of scenarios that passed in all 3 trials (`PASS^k` for `k` trials). It is lower than `PASS` whenever the agent is inconsistent. |
| `SOURCE MEAN [RANGE]` | The mean, over scenarios, of the pass-rate difference from the baseline, with a conservative range around it. It describes the data; it never approves a release. |
| `W / L / T` | Trials the candidate won, lost and tied against the same scenario and trial of the baseline. |
| `DIRECTION` | See below. |

**`DIRECTION`** compares the candidate with the baseline at zero difference. It does not use your margin.

| Label | Meaning |
|---|---|
| `BASELINE` | The variant the others are compared with. |
| `BETTER` / `WORSE` | The whole range is above or below zero, or scenarios moved one way often enough to pass a sign test. |
| `NOT DETECTED` | Neither of those: no difference was detected. That is not the same as "no difference". |
| `INSUFFICIENT` | Fewer than 6 independent sources or 10 paired trials, so no direction is attempted. |
| `NO REGRESSION` / `REGRESSION FAIL` | Also below that floor, when every trial that moved went the same way: only wins, or only losses. |

**Independent sources.** A scenario is one source of evidence. Extra trials of a scenario measure how
consistent the agent is on it; they do not add sources. Scenarios that share a `cluster` count as one.
This is why a suite of 8 scenarios at 5 trials each still reads "insufficient evidence", and why the
`next:` line asks for more scenarios, not more trials.

Two different minimums appear in the output. Six sources and ten paired trials is the floor for any
decision at all. The larger figure that `--plan` prints ("need 29 independent scenarios") is what an
approval at your margin needs: when `k` sources all tie, the share that could still fail is up to
`1 - 0.05^(1/k)`, the "unseen loss bound". That is 31 points at 8 sources, 8.9 at 32, and it first drops
under a 10-point margin at 29.

**The release decision.** You ask for one with `--margin` (or `[decision] margin` in the spec) on
`rsim run`, or by running `rsim diff`. A margin of `0.05` asks: "is the candidate at most 5 points worse
than the baseline?"

| Line | Meaning | Exit |
|---|---|---:|
| `release decision: approved` | The evidence rules out a loss larger than the margin. | `0` |
| `release decision: blocked` | A candidate failed a critical check, or the loss is beyond the margin. | `1` |
| `release decision: abstained` | Insufficient evidence either way. Also the best possible result when the run stopped on its budget, or when the comparison replays recorded turns instead of running the agent end to end. Never treat this as a pass. | `3` |
| `release decision: not requested` | No margin was given. The run reports a comparison only. | see below |

**Exit codes of `rsim run` when no decision was requested.**

| Run | Exit `1` when | Otherwise |
|---|---|---|
| One variant | any episode failed a check | `0` |
| Several variants | a candidate failed a critical check, or a candidate's direction is `WORSE` or `REGRESSION FAIL` | `0` |

A failing baseline does not change the exit code of a multi-variant run: the baseline is what candidates
are compared with. Any run exits `2` if an episode errored or a check could not be scored, and `3` if the
budget ran out first. `rsim step-replay` uses `0` match, `1` drift, `2` error, `3` incomplete coverage.

**`spend unknown` in `--plan`.** The plan estimates spend from earlier trials of the same cases in the
local cache. On a first run there are none, so it prints `spend unknown` even when every model has a
price. The cap that applies is `budget_usd` in the spec.

**Check details.** A failed check prints what it needed after what it got:

| Detail | Read it as |
|---|---|
| `p=0.000>=0.80` | A `decision` check needed probability 0.80 or more and got 0.000. |
| `score=0.60>=0.70` | An `llm_rubric` check needed 0.70 or more and the judge gave 0.60. |
| `negated tool_called(...) (was pass)` | Inside `not`: the inner check passed, so the `not` failed. |
| `band=Act`, `Review`, `Low` | How confident the decision model was. Read the `Review` and `Low` verdicts yourself before relying on them. |

**Looking at a failure.** `.rsim-out/report.html` shows every episode. From the shell:

```sh
# Failed episodes and the checks that failed them.
jq -r 'select(.grade.passed | not)
  | [.variant_id, .scenario_id, .trial, ([.grade.assertions[] | select(.passed | not) | .detail] | join("; "))]
  | @tsv' .rsim-out/episodes.jsonl

# One episode: the tool calls it made, and its last reply.
jq -r 'select(.scenario_id == "SCENARIO" and .trial == 0)
  | (.tool_calls[] | "\(.tool) \(.args | tostring) ok=\(.ok)"), .final_messages[-1].content' .rsim-out/episodes.jsonl
```

Each line of `episodes.jsonl` also carries `final_world_tables` (the database when the episode ended) and
`first_llm_request` (what was actually sent to the model). An `exec` check receives the same episode on
stdin with the keys `messages`, `tool_calls` and `world_tables`.

**World tools.** A `[[world.tools]]` entry runs SQL against a database that is created fresh for every
episode. What the model gets back depends on `mode`:

| `mode` | The model receives |
|---|---|
| `query_one` | The first row as an object, or `null`. |
| `query_rows` | A list of rows. |
| `execute` | `{"ok": true, "rows_affected": N}` for an `INSERT`, `UPDATE` or `DELETE`. |
| `static` | A fixed response from the spec. |
| `recorded` | The response recorded in a trace seed. |

A tool that writes and must also return something (a quote, a new id) is a `query_one` with
`INSERT ... RETURNING`; [05](05-tool-schema-ab/) shows one. A SQL error, including one raised by a
trigger that rejects a bad argument, comes back as `{"ok": false, "error": "..."}`.

## Offline fixtures

The files directly in this directory (`showcase.toml`, `dispatch.toml` and its agent, `calendar.toml`,
`ineligible.toml`, `no-refund.toml`, the guard files and the replay seeds) are small fixtures that the
top-level README, the pages under [`docs/`](../docs/evaluation-design.md) and the test suite use. They run
offline with the mock model and need no key:

```sh
rsim run examples/showcase.toml --pricing-source none
```

Their outcomes are scripted, so they show what an evaluation catches, not how a model behaves. The
numbered examples above are where a model makes the choices. For the reasoning behind the release
decision, see [statistical methods](../docs/statistical-methods.md).
