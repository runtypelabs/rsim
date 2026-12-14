# 06-too-many-tools: Is the tool list itself making the agent worse?

> **Question:** "We keep adding tools. Is the tool list itself making the agent worse, and can a small model cope if we clean it up?"

**You will learn:** how to measure what a long, overlapping tool list costs a strong and a small model, and how much of the gap between them a cleaned-up list closes, without touching agent code.
**rsim features:** `[world]` SQL and static tools, `[variants.tool_surface]` (`hide_tools`, `help_text_overrides`, `only_tools`), `world_sql_equals`, `tool_called` with `args_contains`, `rsim diff --baseline-variant/--candidate-variant`, `rsim diagnose`
**Needs:** `AI_GATEWAY_API_KEY` · **Cost:** ~$0.23 · **Time:** ~3 min

## The situation

You run FieldCo's operations agent. It dispatches field-service work: assigns technicians, moves visits, reserves parts, closes jobs. Over two years it has grown to 56 tools. Twelve are the ones dispatch needs. The rest are a legacy lookup next to the current one, a generic `update_work_order` next to task-shaped tools, near-miss siblings (`add_comment` is customer-visible, `add_internal_note` is not; `order_parts` buys from a supplier, `reserve_part` takes depot stock for a job) and 26 tools from other teams. You want to know whether to prune, and whether a much cheaper model would be good enough on a pruned list. Spot checks do not answer that: the small model gets most tasks right, and the misses look like one-off slips.

## Run it

```sh
cd examples/06-too-many-tools
export AI_GATEWAY_API_KEY=...            # Vercel AI Gateway key

python3 make_suite.py > suite.toml       # optional: suite.toml and core_tools.json are committed
rsim run suite.toml --plan --pricing-source none
rsim run suite.toml --pricing-source none
jq -rs --slurpfile core core_tools.json -f metrics.jq .rsim-out/episodes.jsonl | column -t -s$'\t'

# Every failed episode with the tools it called, in order, counted.
jq -r 'select(.grade.passed | not)
  | [.variant_id, .scenario_id, ([.tool_calls[] | "\(.tool) \(.args | tostring)"] | join(" > "))]
  | @tsv' .rsim-out/episodes.jsonl | sort | uniq -c

rsim diff .rsim-out .rsim-out --baseline-variant small_full --candidate-variant small_consolidated
rsim diff .rsim-out .rsim-out --baseline-variant small_full --candidate-variant small_minimal
rsim diagnose .rsim-out/packs/small_full_t10_fetch_status_t0.simpack.json
```

`make_suite.py` writes `suite.toml` (to stdout) and `core_tools.json`, the twelve tool names `metrics.jq` treats as right. 18 tasks × 6 variants × 3 trials = 324 episodes. `rsim run` exits `0` (no release decision is requested); both `rsim diff` commands exit `3`, explained below.

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

Abridged from [`expected/run.txt`](expected/run.txt). "strong" is `anthropic/claude-haiku-5.5`, "small" is `mistral/mistral-small`:

```text
rsim fieldco-too-many-tools (run_8119a2625f) │ 324 episodes (0 cached, 0 pruned) │ 180.59s │ $0.2332
  VARIANT                  SCORED   UNSCORED      PASS    PASS^3        SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST
  strong: full list         54/54     0 (0%)    100.0%    100.0%                          —          —       BASELINE  $0.0874
  strong: consolidated      54/54     0 (0%)    100.0%    100.0%       +0% [99%: -28%,+28%]     0/0/54   NOT DETECTED  $0.0834
  strong: minimal only_…    54/54     0 (0%)    100.0%    100.0%       +0% [99%: -28%,+28%]     0/0/54   NOT DETECTED  $0.0319
  small: full list          54/54     0 (0%)     79.6%     77.8%     -20% [99%: -100%,+17%]    0/11/43   NOT DETECTED  $0.0125
  small: consolidated       54/54     0 (0%)     94.4%     94.4%       -6% [99%: -87%,+25%]     0/3/51   NOT DETECTED  $0.0118
  small: minimal only_t…    54/54     0 (0%)    100.0%    100.0%       +0% [99%: -28%,+28%]     0/0/54   NOT DETECTED  $0.0063
```

`metrics.jq` adds what the summary table does not show (abridged from [`expected/metrics.txt`](expected/metrics.txt)). A "wrong-tool call" is a call to any tool outside `core_tools.json`, read-only lookups such as `fetch_work_order` included:

```text
variant              tools_offered  passed  wrong_tool_calls  tasks_with_wrong_tool  tool_calls/task  input_tok/model_call  cost/success
small_consolidated   47             51/54   3/95              3/54                   1.8              3928                  $0.00023
small_full           56             43/54   19/104            19/54                  1.9              4172                  $0.00029
small_minimal        12             54/54   0/106             0/54                   2                1265                  $0.00012
strong_full          56             54/54   1/86              1/54                   1.6              5849                  $0.00162
strong_minimal       12             54/54   0/82              0/54                   1.5              1954                  $0.00059
```

The failure listing shows what each failed episode did ([`expected/failures.txt`](expected/failures.txt)):

```text
   3 small_consolidated	t06_order_from_depot	order_parts {"quantity":2,"sku":"CR-220"}
   3 small_full	t04_comment_for_team	add_comment {"comment":"Gate code changed to 4471.","work_order_id":"WO-4411"}
   3 small_full	t06_order_from_depot	order_parts {"quantity":2,"sku":"CR-220"}
   2 small_full	t07_mark_done	close_work_order {...} > complete_work_order {"work_order_id":"WO-4414"}
   3 small_full	t10_fetch_status	fetch_work_order {"id":"WO-4416"}
```

A failure that used only core tools would also appear here, for example a right tool with an invented id or a misspelled enum. Those are argument errors, not tool-choice errors, and `metrics.jq` does not count them as wrong-tool calls.

`rsim diagnose` on one small-model episode shows where the context goes ([`expected/diagnose.txt`](expected/diagnose.txt)): `tool_schemas 3421 tok (93.2%, 56 item(s))`.

How to read it (numbers from the captured run):

- **The strong model did not care.** It passed every trial on every list. Its one wrong-tool call was a harmless extra `fetch_work_order` after it had already used `get_work_order`. Pruning still cut its input from about 5,850 to 1,950 tokens per model call and its cost per success from $0.00162 to $0.00059.
- **The small model did.** On the full list it chose a wrong tool in 19 of 54 tasks and failed 11: `add_comment` for a staff-only note, `order_parts` instead of reserving depot stock, and `fetch_work_order` (no technician name) instead of `get_work_order`, each in all three trials, plus `complete_work_order` overwriting a closed status in two of three. The two captures before this one failed the same tasks; one of them also had a search miss.
- **Cleaning up closed most of the gap.** Removing duplicates and sharpening descriptions (47 tools) took the small model from 79.6% to 94.4%; the remaining miss was `order_parts` in every trial, which a sharper description did not fix. The minimal 12-tool list reached 100%.
- **On this run the small model on the minimal list cost about one fourteenth per success of the strong model on the full list ($0.00012 against $0.00162) at the same pass rate, but that is a direction from 18 tasks, not a proven result:** `rsim diff` abstains (below).
- **The tool list is 93% of the small model's context** on a one-step task. Here that mostly costs money; the errors come from overlap, not length (the consolidated list drops only 9 of 56 tools and about 6% of the input per call, but removed most of the wrong-tool calls).

Both `rsim diff` commands exit `3` (`release decision: abstained`, [`expected/diff.txt`](expected/diff.txt)). Their source-mean ranges still reach below zero (at worst about -20 and -17 points). The changes are concentrated: in the captured run only 2 (consolidated) and 3 (minimal) of 18 tasks (independent sources) improved on every trial against `small_full`, fewer than the sign test needs. The `next:` line says how many more distinct tasks would settle it. Treat this run as direction, then add tasks before you make it a release gate.

**Is the task ambiguous, or the list?** If the strong model on the full list picks the "wrong" tool on a task in every trial, suspect the task: its wording or its expected tool is probably arguable. Rewrite the task or accept both tools before you blame the list. In the captured run the strong model never chose a wrong tool instead of the right one, so every small-model miss is a tool-choice error against a task with one defensible answer.

## How it works

**The spec is generated.** [`make_suite.py`](make_suite.py) holds the tools as three lists (`CORE`, `OVERLAPPING`, `UNRELATED`), the cleanup (`HIDE_IN_CONSOLIDATED`, `SHARPER`) and the tasks, and prints [`suite.toml`](suite.toml). It asserts that every name in the cleanup lists exists, because rsim silently ignores a misspelled name in `hide_tools` or `help_text_overrides`. The overlapping tools are real SQL against the same tables, so using one has a real effect: `update_work_order` sets the technician but skips the dispatch record that `assign_technician` writes, and `schedule_visit` adds a second appointment instead of moving the first.

**Three lists without code changes.** All six variants share one `[world]`; only `tool_surface` differs. The consolidated variants set `hide_tools` and `help_text_overrides`, the minimal ones set `only_tools`:

```toml
[variants.tool_surface]                                   # small_consolidated
hide_tools = ["fetch_work_order", "wo_lookup", "update_work_order"]   # nine names in suite.toml
```

The `tools_offered` column in `metrics.jq` counts `.first_llm_request.tools`, so it confirms the lists reached the model (56, 47, 12). In this rsim build a model that calls a hidden tool anyway gets `{"error":"tool_unavailable"}`, and that refused call is not recorded in `tool_calls`, so neither `tool_called` nor `metrics.jq` sees it.

**Checks are deterministic.** Each task has a `tool_called` check with `args_contains` for the right tool and its key arguments, plus a `world_sql_equals` check on the outcome. The SQL is what catches the plausible-looking wrong tool: `add_comment` succeeds, but the note's `visibility` is `customer`, not `internal`. Read-only questions check the reply with `regex_match`. No judge is needed: "did the right row change" has one answer.

**Tasks are phrased the way staff talk.** Half are plain ("Assign WO-4412 to Luis Ferreira"). The other half use a verb that matches a wrong tool's name: "Order 2 compressor relays from the north depot for WO-4410", "Add a comment for the field team... the customer must not see this", "Mark WO-4414 as done". A careful reader of the tool list still has one right answer in every case.

To read one failure in full, look at its calls, its outcome and its last reply:

```sh
jq 'select(.variant_id == "small_full" and .scenario_id == "t04_comment_for_team" and .trial == 0)
  | {calls: [.tool_calls[] | {tool, args, ok}], notes: .final_world_tables.notes, reply: .final_messages[-1].content}' \
  .rsim-out/episodes.jsonl
```

## Adapt it to your agent

1. Replace the three tool lists in `make_suite.py` with your own tool names and descriptions as they are today. `CORE` is the list of tools your tasks should use; rerunning the script rewrites `core_tools.json`, so `metrics.jq` needs no edit. For tools whose effect your tasks never reach, a `static` tool with a plausible response is enough.
2. Replace `SCHEMA` and `SEED` with your tables, give the tools your tasks touch real SQL, and make overlapping tools behave the way they really differ (partial update, different visibility, different table).
3. Write 15 to 40 tasks in `TASKS` for one task family, half in your users' own wording. Grade with `tool_called` plus a `world_sql_equals` on the state that proves the job was done.
4. Set `HIDE_IN_CONSOLIDATED` and `SHARPER`. Keep the assertions in `make_suite.py` that check those names.
5. Put your production model in `STRONG` and the candidate in `SMALL`, with their `PRICING` entries. Keep the strong full list as the baseline so every row is compared with what you ship today.
6. Compare the small variants with each other using `rsim diff ... --baseline-variant small_full --candidate-variant ...`, and change the scenario id in the `rsim diagnose` pack path to one of your tasks.

## Gotchas

- The first sharper description for `find_technician` in this example said "ids like T-07". The small model then assigned `T-14` without looking anyone up, and the consolidated list scored worse than the full one. Read `.tool_calls` for the consolidated variant before you trust a rewrite.
- Several early near-miss failures were argument values, not tools (`"morning"` for `am`, `"High"` for `high`). They belong to [05-tool-schema-ab](../05-tool-schema-ab); here every enum parameter states its values so tool choice is the only thing that varies.
- `rsim diagnose` suggests `tool_surface.exclude`; the field is `hide_tools` (or `only_tools`).
- Some small models invent ids whatever the list. Run a one-trial pilot per model before you invest in a full suite.
