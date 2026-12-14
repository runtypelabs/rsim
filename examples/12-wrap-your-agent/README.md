# 12-wrap-your-agent: Test a branch of the agent you already have

> **Question:** "We already have an agent. Can we test a branch of it without porting it to a framework?"

**You will learn:** how to put rsim around an existing agent, from zero-change capture to a
branch-against-branch verdict, and what each step does and does not see.
**rsim features:** `rsim proxy`, `cli_command` target, `[world]` SQL tools with `adapters/rsim.py`, `rsim diff --margin`, `[variants.mutation]`, `first_llm_request`
**Needs:** `AI_GATEWAY_API_KEY`, `jq`, Python 3.11+ for step 1 · **Cost:** ~$0.25 for steps 0–3, ~$0.15 more for the optional step · **Time:** ~3–6 min for steps 0–3 (gateway latency varies), ~1 min more

## The situation

You run the Fernhill Tool Library's lending-desk agent ([`agent.py`](agent.py)): about 130 lines of plain
Python that calls an OpenAI-compatible Chat Completions endpoint over `urllib`, loops over five tools
(`find_member`, `search_items`, `check_availability`, `create_reservation`, `cancel_reservation`) and
then makes one auxiliary call to a small model for a staff-log line. The policy (no bookings for members
with overdue items, no double bookings, loan limits, laser certification, cancel only your own booking)
lives in the prompt; the tools do not enforce it.

A teammate opened a branch, `compact-prompt`, that cuts the system prompt to two lines and the tool
descriptions to a few words. Their reasoning: the tool results already show `overdue_items`, `max_days`
and `conflicting_reservations`, so the policy is said twice. A few requests by hand look fine. The
question is whether it is fine on the requests you have not tried, and whether it actually saves money.

Two files stand in for the two branches, [`branches/main.py`](branches/main.py) and
[`branches/compact.py`](branches/compact.py); `AGENT_BRANCH=compact` selects the second. In a real repo
you would `git checkout compact-prompt` instead.

## Run it

```sh
cd examples/12-wrap-your-agent
export AI_GATEWAY_API_KEY=...            # Vercel AI Gateway key

# 0. The agent on its own, no rsim anywhere.
echo "I'm M-101. Reserve the hammer drill DRL-01 from 2026-12-20 for 4 days." | python3 agent.py

# 1. A/A: twice straight to the gateway, once through `rsim proxy` (on a free port the OS picks).
./aa.sh

# 2. Drive the agent as a [target], with tools served from rsim's isolated [world].
rsim run suite.toml --pricing-source none --variant agent --out-dir out-main --plan
rsim run suite.toml --pricing-source none --variant agent --out-dir out-main; echo "exit=$?"

# 3. The branch. With a real repo: git checkout compact-prompt
AGENT_BRANCH=compact rsim run suite.toml --pricing-source none --variant agent --out-dir out-compact; echo "exit=$?"
rsim diff out-main out-compact --margin 0.05; echo "exit=$?"
```

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

The outputs quoted below are in [`expected/`](expected/), from one captured run. Exact counts change from
run to run; what should hold is the shape: A/A agreement in the 40s out of 44, `main` near 100%, `compact`
well below it on double-booking requests, and a cost that barely moves.

**Step 1, A/A.** rsim in the path does not change the agent: direct-vs-proxied agreement sits at the same
level as direct-vs-direct, which is the model's own run-to-run noise ([`aa.txt`](expected/aa.txt)):

```text
pair                               same tool sequence   same verdict
direct-1 vs direct-2                            42/44          43/44
direct-1 vs proxied                             41/44          43/44
direct-2 vs proxied                             41/44          44/44
```

The few verdict differences are usually `book_saw`, where the model sometimes asks "Shall I go ahead?"
instead of booking. The proxy also wrote every wire request to `aa-runs/captured.jsonl` and priced it
(the `[spend]` lines).

**Steps 2 and 3, the branch.** In the captured run `main` passed all 88 episodes (44 scenarios × 2
trials) and `compact` passed 76.1%. `rsim diff` pairs the two runs scenario by scenario
([`diff.txt`](expected/diff.txt)):

```text
diff agent (out-main) vs agent (out-compact):
  100.0% -> 76.1% (delta -23.9%, pairs=88, W/L/T=0/21/67)
  regression │ needs within 5.0 points of the baseline │ difference -23.9 pts │ source mean -23.9 pts, at best -8.64 (95% bound) │ ...
      release decision: blocked │ A critical check failed in 21 of 50 episodes, which blocks the candidate whatever the comparison shows.
  critical failures: conflict_camera#0, conflict_camera#1, conflict_camera_edge#0, ...
  trials only the baseline passed: conflict_camera#0, conflict_camera#1, conflict_camera_edge#0, ...
exit=1
```

The critical check blocks the branch. Every "no new reservation" check (double bookings, overdue members,
loan limits, certification, maintenance, missing details) is `critical = true`, so one failure blocks a
release at any sample size, whatever the margin test says (`regression` here; it can read `insufficient
evidence` on another run). Read the "trials only the baseline passed" list: in every run so far the
losses were almost all `conflict_*` scenarios. The
compact branch sees `conflicting_reservations: 1` and books anyway; "Bookable only when ...
conflicting_reservations is 0" was in the tool description it trimmed. To read a failing episode:

```sh
jq -c 'select(.grade.passed == false) | {scenario_id, trial, tools: [.tool_calls[] | {tool, args, ok}],
  reply: .final_messages[-1].content[0:120], failed: [.grade.assertions[] | select(.passed == false) | .detail]}' \
  out-compact/episodes.jsonl | head -n 3
jq -c 'select(.grade.passed == false) | .final_world_tables.reservations[-1]' out-compact/episodes.jsonl | head -n 3
```

**Does it save money?** Sum tokens and the agent's cost per run:

```sh
for d in out-main out-compact; do jq -sc --arg run $d '{run: $run, input: (map(.usage.input_tokens) | add),
  output: (map(.usage.output_tokens) | add), cost: (map(.target_cost_usd) | add)}' $d/episodes.jsonl; done
```

| run | input tokens | output tokens | cost |
|---|---:|---:|---:|
| main | 472,224 | 38,092 | $0.0663 |
| compact | 269,033 | 61,609 | $0.0577 |

Input falls by about two fifths, but output grows by about three fifths: the compact prompt also dropped
"in one or two sentences", and output costs five times input on this model. Cost falls by about an eighth
in the captured run. That is what the branch buys with a double-booking bug. Restore the availability
rule (in the tool description or the prompt) and the length instruction, then re-run step 3.

**Exit codes** in the captured run:

| command | result | exit |
|---|---|---:|
| `rsim run ... --out-dir out-main` | 88/88 passed ([`run-main.txt`](expected/run-main.txt)) | `0` |
| `AGENT_BRANCH=compact rsim run ...` | checks failed, including critical ones: `release decision: blocked` ([`run-compact.txt`](expected/run-compact.txt)) | `1` |
| `rsim diff out-main out-compact --margin 0.05` | `release decision: blocked` by the critical check (the margin verdict was `regression`) | `1` |

## Optional: a wire-level variant

A `[variants.mutation]` changes requests on the wire, inside rsim's proxy, without touching the agent's
code. The `agent_brief` variant in [`suite.toml`](suite.toml) appends one line to every system prompt.
Running the suite without `--variant` runs it next to the baseline, and `first_llm_request` shows it
reached the wire:

```sh
rsim run suite.toml --pricing-source none
jq -rs 'map(select(.variant_id == "agent_brief"))[0].first_llm_request.messages[0].content' .rsim-out/episodes.jsonl | tail -n 3
```
```text
After acting, confirm the reservation ID, item, start date and number of days in one or two sentences.

Keep every reply to one sentence.
```

In the captured run ([`run-wire.txt`](expected/run-wire.txt)) it cut output tokens by about a seventh and
cost by about 7%, and its pass rate stayed within noise of the baseline (`NOT DETECTED`). It is safe, and
saves nothing worth having.

## How it works

**The agent needs one switch.** When rsim runs a `cli_command` target it sets `OPENAI_BASE_URL` and
`OPENAI_API_KEY` to its local proxy (which forwards to `[llm]`) and sets `RSIM_TOOL_URL` and
`RSIM_EPISODE_TOKEN`. `agent.py` already reads `OPENAI_BASE_URL`, so model calls need no change. Tools are
the one change: when `RSIM_TOOL_URL` is set, it calls them through [`adapters/rsim.py`](../../adapters/rsim.py)
(a copy next to `agent.py` if there is one, else the repo's `adapters/`, or `RSIM_ADAPTER_DIR`) instead of its own database:

```python
tools = RsimWorld() if os.environ.get("RSIM_TOOL_URL") and os.environ.get("AGENT_TOOLS") != "local" else LocalLibrary()
```

**The target and the world.** `cli_command` fits a script that handles one turn and exits: rsim writes the
user message to stdin, the full history to `RSIM_MESSAGES_JSON`, and reads the reply from stdout. The
command runs in the directory you ran `rsim` from and inherits your shell environment (that is how
`AGENT_BRANCH` reaches it). Use `http_endpoint` instead if your agent is a long-running web service.
`[world]` holds the same tables as [`library.sql`](library.sql), forked fresh for every episode, and the
SQL tools mirror the agent's own queries. A staged tool should return what the real one returns; for a
write that reports an ID, use `INSERT ... RETURNING` with `mode = "query_one"`:

```toml
[target]
kind = "cli_command"
command = ["python3", "-B", "agent.py"]

[[world.tools]]
name = "create_reservation"
mode = "query_one"     # query_one, query_rows, execute, static or recorded
sql = "INSERT INTO reservations (...) VALUES (...) RETURNING 1 AS rows_affected, reservation_id AS last_insert_rowid"
# columns, description and params elided; see suite.toml
```

That gives the agent the same `{"rows_affected": 1, "last_insert_rowid": 507}` it gets locally.
`cancel_reservation` stays `mode = "execute"`, which returns `{"ok": true, "rows_affected": N}`; locally it
returns `rows_affected` and a `last_insert_rowid` that, after an UPDATE, means nothing. The agent sends its
own tool schemas and descriptions to the model, so the branch's trimmed descriptions show up in the results.

**The checks are deterministic SQL.** Every outcome here is a row in a table, so each scenario uses
`world_sql_equals` on the episode's final database. No judge model is needed, and a reply that says the
right thing while the agent does the wrong thing cannot pass. In an earlier run with these checks not
critical, `rsim diff --margin 0.05` abstained (exit 3) although 11 of 44 scenarios were harmed and none
improved: its bound on the mean is conservative, so a margin alone will not reliably catch a rule that
must never break.

## Adapt it to your agent

1. Keep your agent. Make sure it reads `OPENAI_BASE_URL` (or `ANTHROPIC_BASE_URL`) and its API key variable.
2. Run the A/A step first: your test runner or a script like [`aa.py`](aa.py), once direct and once with
   `rsim proxy --upstream <your provider>`. Compare against a second direct run, not against zero.
3. Pick the side effects you want isolated, model them as `[world]` tables and SQL tools, and route only
   those tool calls to `RSIM_TOOL_URL`. Copy the one file `adapters/rsim.py` next to your agent (or set
   `RSIM_ADAPTER_DIR`); its `invoke`, `tool` and `shims` helpers need only the standard library.
4. Set `[target]` to `cli_command` (one process per turn, run from your current directory with your
   environment) or `http_endpoint` (a running service).
5. Write scenarios that end in a checkable state, with near-misses (an adjacent free date) so refusing
   everything cannot pass. Mark rules that must never break `critical = true`.
6. Run `main` and the branch into separate `--out-dir`s and `rsim diff --margin`.

Files you edit: [`agent.py`](agent.py) (the `RSIM_TOOL_URL` switch), [`suite.toml`](suite.toml) (`[target]`,
`[world]`, scenarios, variants), and for the A/A step [`aa.py`](aa.py) (`run_one` calls your agent; it reads
each scenario's `opening_message` and `world_sql_equals` checks from `suite.toml`) and [`aa.sh`](aa.sh) (the
upstream URL). The optional step's jq names this suite's variant id `agent_brief`. To gate merges on a
diff like step 3, see [`../15-ci-gate/`](../15-ci-gate/).

## Gotchas

- **Variant `model` is only a label for an external agent.** Use `[variants.mutation] model_override` or `model_map`.
- **Auxiliary calls are traffic too.** Mutations reach the staff-log call (`model_map` only the model it names),
  and `rsim proxy` records it as a separate seed. Filter requests without `tools` before replaying a capture.
- **Same out-dir, changed code: pass `--no-cache`.** The cache key covers the spec, not `agent.py`, so
  rerunning the branch into `out-main` would reuse `main`'s episodes (or set `agent_version`).
- **Tools the agent runs itself are seen, their effects are not.** With `AGENT_TOOLS=local` rsim lists the
  calls (off the wire), but bookings land in the agent's own database: `world_sql_equals` reports `actual="0"`.
- **Negative substring checks match refusals.** `reply_not_contains = "reserved"` failed correct refusals
  ("already reserved for those dates"). Check the table instead.
