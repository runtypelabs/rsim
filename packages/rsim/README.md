# rsim

Compare agent changes on your own scenarios. Give `rsim` the variants, checks, and budget. Preview the work, run both versions, then inspect the differences and the evidence behind them. No Runtype account required.

## Try a prompt edit without a key

Install the package in a new directory with `pnpm add @runtypelabs/rsim`. Copy its [playbooks](playbooks/) into that directory:

```sh
cp -R node_modules/@runtypelabs/rsim/playbooks .
```

The examples below use `rsim` on your PATH. For a project install, replace `rsim` with `pnpm exec rsim`. Run commands from the directory **containing** `playbooks/`.

In [plans.toml](playbooks/plans.toml), the original agent recommends Pro but omits the reason. The candidate must explain why Basic won't work for audit logs without pushing a CSV user to upgrade.

```sh
rsim run playbooks/plans.toml --variant base --variant prompt --margin 0.05 --out-dir results --pricing-source none --plan
rsim run playbooks/plans.toml --variant base --variant prompt --margin 0.05 --out-dir results --pricing-source none
```

The preview makes no provider calls and runs no agents or hooks. It shows eight episodes: two scenarios, two variants, and two trials per cell. A budget is a limit, not a price estimate. Tool calls and retries can change what a run costs.

Expect **exit 3** from the second command, not a broken run. The mock improves from 50% to 100% on these two examples. Two cases can't establish that the candidate loses at most five percentage points on other conversations.

Open `results/report.html` to inspect the comparison. For automation, append `--json` to either command. To follow the second one live, append `--events` instead: it prints one JSON object per line as [episodes finish](https://github.com/runtypelabs/rsim/blob/main/docs/ci-and-release-decisions.md#follow-a-run-live). The run also saves `report.json` and one record per episode in `episodes.jsonl`. Rebuild the page with `rsim report results`.

All bundled examples use `kind = "mock"`. The first matching rule supplies the reply or tool call. Without a match, the mock tries each available tool once. These runs test your setup, **not** a real model. They need a local loopback socket but no API keys. Any token prices or costs shown are simulated. `--pricing-source none` disables remote price lookup; it does not disable live models.

## Compare saved results or repeat a test

```sh
rsim diff results results --baseline-variant base --candidate-variant prompt --margin 0.05 --json
rsim run playbooks/plans.toml --variant base --variant prompt --trials 4 --margin 0.05 --out-dir results --pricing-source none
```

The first command compares two variants from the same directory without new model calls. For two different runs, replace the second `results` with the candidate directory. Specify both variant IDs. Keep scenario IDs, inputs, and checks aligned. A pair must share a scenario ID and trial number.

The second command requests four trials per case. Both commands still exit 3. Eligible runs reuse completed episodes in the same output directory. Append `--plan --json` before the second run to check `cache_matches` and `fresh_episodes` (eight each here). A reused result is **not** a new draw. Changing the total run budget preserves completed trials. Changing the per-episode limit can change the answer, so it invalidates them. Use `--no-cache` for fresh episodes or separate directories to keep both reports. Use `--scenario audit` for one case or `--max-scenarios 20` to cap the input, not to draw a representative sample.

Read `estimated_fresh_cost_usd` as an estimate for new episodes, before early stopping. It uses the average price of matching cached trials. If any fresh case lacks a priced example, expect `null`, not a zero-dollar quote. When the price catalog needs a refresh, previewed matches can change at execution. Use `--no-pricing-fetch` on both commands to hold prices fixed.

### Choose the decision before running

- To test a cheaper model, set `--margin 0.05` for an acceptable pass-rate loss of five percentage points. The equivalent spec is `[decision]` with `margin = 0.05`. Add `pilot_trials = 2` there for exploratory sizing before deciding how many more to run within the configured limit. A pilot cannot confirm the decision; remove it for a fixed-horizon confirmation run.
- To require improvement, use an empty `[decision]` table without a margin. Put tables at the end of the TOML file, after all fields of the preceding table.
- Set `critical = true` on a check when one candidate failure must block the change. The audit case forbids a false claim even if other answers improve.

Use the full strategy with at least two variants for a decision. Fixed-horizon full runs are the only confirmation path. Multi-variant early stop, halving and adaptive pilots set `search_only = true`; their successful statistical outcomes are withheld in both `run` and saved `diff`, and exploratory winners receive `RERUN_FULL_TO_CONFIRM`. Regressions and critical failures still fail. For each candidate, inspect `evidence.outcome` and `critical.failed` (when present) under `variants` in the report. Use the exit code for the overall result of `run` with a decision or `diff`:

| Exit | Meaning                                                        |
| ---- | -------------------------------------------------------------- |
| 0    | The evidence meets the decision.                               |
| 1    | Regression beyond the allowed loss or a failed critical check. |
| 2    | Invalid input, execution error or scoring error.               |
| 3    | Insufficient evidence. Don't count it as a pass.               |

The `DIRECTION` column (`verdict` in JSON) describes the observed change relative to zero, **not** the decision. A measurable loss can be within tolerance. A single critical failure can also block a candidate with a higher pass rate. Without a decision, `run` can exit 0 for an inconclusive comparison. For example, a single new failure can trip the default regression check (exit 1) while the statistical comparison is still inconclusive (exit 3). Use a decision for CI. A failed target or grader exits 2 even without a decision. If `diff --json` returns `paired_episodes: 0`, ignore the numeric rates and delta. There is no paired comparison. A one-variant run checks that variant rather than comparing it.

More **trials** measure how often the same case flips. More **scenarios** cover different situations. Give related scenarios the same `cluster` string to count them as one independent source. Two scenarios from one source run twice are two trials, not four. If a pilot stops at two trials, `PASS^2` counts the share of fully scored cases that passed both. The suggested next run assumes the same average number of cases per independent source. Check the exact new cases with `--plan`. The two-sided interval describes direction. With a margin, the decision uses a one-sided bound and accounts for the number of candidates. A directional difference can be acceptable under your chosen tolerance.

After search, preselect the candidate, baseline, margin and horizon. Use fresh independent data with `--no-cache`, `strategy = "full"` and no adaptive pilot. An identical fixed CI retry can use the cache without losing eligibility. Fixed-origin hits, transcript regrades and prefix reuse are not independent new evidence. Search and fixed runs use separate cache keys; old mixed entries miss.

Keep both original reports for `diff`. It sets `includes_reuse` if either run reused data. Detached episodes, legacy hits without design provenance and carried rows of unknown origin cannot confirm, but can still show regressions. A single-variant run has no candidates to eliminate and stays fixed-horizon.

Early stop uses a search-only cluster-mean score with a threshold scaled by original candidates and planned looks, not an anytime-valid test. Repeats count only within their source. There is no pair-level fallback or final-wave cut. Whole-run variants report a `prune_reason` and nonzero `pruned_episodes` for actual search skips, excluding pilot and budget skips. Saved cost is unknown.

## Run the other playbooks

### Model swap, skill split, and memory

```sh
rsim run playbooks/plans.toml --variant base --variant small --out-dir model --pricing-source none
rsim run playbooks/plans.toml --variant combined --variant split --out-dir skills --pricing-source none
rsim run playbooks/plans.toml --variant base --variant memory --out-dir memory --pricing-source none
```

The two models have the same pass rate, but the smaller mock falsely states that Basic includes audit logs. That fails a critical check (exit 1). With `jq`, find the blocking assertions:

```sh
jq -c 'select(.variant_id == "small") | {scenario_id,trial,checks:[.grade.assertions[] | select(.critical and (.passed | not))]}' model/episodes.jsonl
```

The split skills and the memory block each supply the policy text. Edit the `skills` array to add or remove a skill. For separate files, use `skills = ["audit.md", "export.md"]`, `memory_file = "policy.md"`, or `system_prompt_file = "base.txt"` instead of inline values. Place files under the spec directory.

These skills and memory blocks are **injected text**. Testing actual skill discovery, retrieval, or memory writes requires running a harness that performs those operations.

### Tool addition, removal, and description changes

```sh
rsim run playbooks/tools.toml --variant base --variant added --out-dir tools --pricing-source none
rsim run playbooks/tools.toml --variant added --variant renamed --out-dir description --pricing-source none
```

[tools.toml](playbooks/tools.toml) defines two lookups. The baseline hides `features` with `[variants.tool_surface]` and `hide_tools = ["features"]`. The second exposes both. The third changes the description with `helpTextOverrides`. To test removal, start with both visible and hide one in the candidate. Change `is_baseline` when changing the reference variant. The mock checks which tools are available, not the persuasiveness of their descriptions.

Both description variants pass the tool-call check, not a test of the final answer. rsim rejects calls to hidden tools it serves, even if the model requests one by name. It cannot disable tools that your external agent runs itself. Verify the actual descriptions sent in the first request of each variant with `jq`:

```sh
jq -c 'select(.trial == 0) | {variant_id, tools: [.first_llm_request.tools[].function | {name,description}]}' description/episodes.jsonl
```

### Guard a write and branch from a failure

```sh
rsim run playbooks/refunds.toml --out-dir refunds --pricing-source none
rsim guards playbooks/window.json --tools lookup,refund --traces refunds/episodes.jsonl
rsim fork refunds/packs/base_expired_t0.simpack.json --turn 0 --guards playbooks/window.json --out forked.json
```

[refunds.toml](playbooks/refunds.toml) checks saved order status, not just the reply. The [guard](playbooks/window.json) blocks a 31-day refund while allowing a 29-day refund. Check both. Passing after a block doesn't mean the model would comply on its own.

The fork restarts at the first user turn (index 0) with the added guard. Expect the expired case to change from failure to pass. One successful fork doesn't prove a general improvement. A fork from turn 1 or later is reported with `scope: recorded_state`: it shows what the changed version does from the restored state, not whether it would reach that state. To change another input, use `--message`, `--system-prompt`, or `--model`.

### Import a synthetic trace

```sh
rsim import playbooks/trace.json --out imported.jsonl --spec-out imported.toml --json
rsim run imported.toml --plan --json
rsim run imported.toml --pricing-source none --out-dir imported
```

The [OpenTelemetry example](playbooks/trace.json) exports one seed. The generated spec uses a mock model and leaves replies ungraded. The last command verifies wiring, not answer quality. Inspect `grade`, `first_llm_request`, and `replay_coverage` in `imported/episodes.jsonl`. Use `grade_trace_seeds = true` with a live judge to compare outcomes against a recorded reply. Check that the recording contains the necessary context and a trustworthy reference answer.

`import` accepts OpenTelemetry JSON with `resourceSpans` or Runtype JSON with `root.entry`. To record a model request and response, use `proxy` instead of passing a plain messages array to `import`. If a recording already includes system instructions, use `system_replace` or `system_append` under `[variants.mutation]` in a `run`. Verify the change in `first_llm_request`. A variant's `system_prompt` alone need not replace recorded instructions.

### Check drift at a recorded decision

```sh
rsim step-replay playbooks/plans.toml --seeds playbooks/seeds.json --model mock-small --baseline-model mock-large --samples 5 --json
```

The two models give opposite recommendations for the [same recorded request](playbooks/seeds.json). You can also pass `--seeds imported.jsonl` from the import example. A seed is already in replay format; don't pass it to `import`.

Both models are stable. The candidate's exact match rate is 0 and the baseline's is 1. This tests **drift**, not quality. `step-replay` tests a model change, not a prompt edit. Tools don't run, and later steps always receive the recorded history. Exit 0 means the most frequent actions matched, 1 means drift, 3 means incomplete evidence, and 2 means an error. The report says `scope: "step_agreement"`: agreement with the recording is not correctness. Use `run` and outcome checks to assess consequences.

### Supply a grader

```sh
rsim run playbooks/judge.toml --out-dir grading --pricing-source none
```

[judge.toml](playbooks/judge.toml) uses both a literal assertion and an `llm_rubric`. Inspect the assertion details in `grading/episodes.jsonl`. The offline judge uses a heuristic and does **not** evaluate your criterion's meaning. To use a live OpenAI-compatible judge, set the top-level `judge_model` to your model ID and replace `[judge_llm]` with:

```toml
[judge_llm]
kind = "open_ai"
api_key_env = "JUDGE_API_KEY"
```

Set the key in your environment. For a different endpoint, also set `base_url` in `[judge_llm]`.

### Change the grader without rerunning the agent

Save two replies to the same audit question. Keep the default `packs/` directory. A run made with `--no-simpacks` can't be regraded.

```sh
rsim run playbooks/plans.toml --variant base --variant prompt --scenario audit --trials 1 --out-dir answers --pricing-source none
rsim regrade answers --checks playbooks/regrade.toml --plan
rsim regrade answers --checks playbooks/regrade.toml --out first.json
```

The [mock rubric](playbooks/regrade.toml) replaces the original checks. It passes both replies, even “Choose Pro.” Require the reason with a literal check, then compare the two graders on the same replies:

```sh
cp playbooks/regrade.toml stricter.toml
cat >> stricter.toml <<'TOML'

[[assertions]]
kind = "reply_contains"
substring = "Basic excludes audit logs"
TOML
rsim regrade answers --checks stricter.toml --against first.json --out second.json
```

Expect **exit 1**. Only `base` changes from pass to fail. The `prompt` reply still passes. The answers stayed fixed. The stricter grader caught an omission the first grader missed.

Check the single change and two reused judgments with `jq`:

```sh
jq '{changed, judge_cache_hits, variants: [.rows[] | select(.changed) | .variant_id]}' second.json
```

- Without `--against`, rsim compares the new grades to the original run. Use `--variant` and `--scenario` to narrow the selection. Compare receipts for the same saved episodes.
- A row's `score` is the fraction of checks that passed, not the raw judge score. Raising a threshold can turn 1.0 into 0.0 without another model call. An explicit `max_turns` check can pass or fail even when the original replay lacked outcome grading.
- To run an external check here, put its `kind = "exec"`, `name`, and `command` in a top-level `[[assertions]]` table. The checks digest covers the command arguments, not the contents of the program. Version your program separately.
- The terminal lists changed grades and scoring errors. Use `--json` for all rows. Each `--out` receipt needs a new filename outside the run directory. Exit 0 means all selected episodes passed or the preview succeeded. Exit 2 means the command or a check couldn't run.
- Use a TOML or JSON checks file with top-level `assertions`. For `llm_rubric`, set both `judge_model` and `judge_llm` explicitly. A live judge receives saved messages, tool calls, and final table data. Keep packs, receipts, and the local judge cache private. Use `--no-cache` to skip reading and writing cached judgments.
- `--plan` calls no providers or programs. Regrading runs only the checks you supply, including any `exec` commands. Inspect them first.

### Run composable validators, decision models, and exit-code hooks

```sh
rsim run playbooks/validators.toml --out-dir validators --pricing-source none
rsim diagnose validators/packs/updated_damaged_refund_t0.simpack.json --ablate
```

[validators.toml](playbooks/validators.toml) shows the unified `[[scenarios.validators]]` format (aliased with `assertions`), combining `all`/`any`/`not` short-circuit combinators, `tool_called` with `args_contains` subset matching, native `kind = "decision"` checks, SQL state checks, and `kind = "exec"` hooks with `protocol = "exit_code"` (exit `0` = pass, `1` = fail, `2+` = scoring error).

Editing validators, rubrics, scripts, or `[decision_llm]` reuses cached episode generations in `--out-dir` and regrades only the validator pipeline at zero target-model cost. Check `regrade_matches` with `--plan --json` before re-running.

Decision-model validators inherit OpenAI or mock credentials from `[llm]` by default. To route decision checks to an explicit OpenAI Decisions endpoint (`POST {base_url}/decisions`) or mock rules, set top-level `[decision_llm]` and `decision_model` or override `provider`/`model` on an individual validator.

`step-replay` also accepts `--validator <json|toml|@file>` and `--margin <fraction>` to grade each replayed step semantically and exit `0` (decision met), `1` (regression), `2` (error), or `3` (insufficient evidence). The exit code reports step agreement only; the report's `release` reading is never `approved`, and a trace-seed `run` with a decision exits 3 rather than approving from recorded states.

`rsim diagnose <simpack>` inspects context-window bytes and estimated tokens per box (`system`, `skills`, `memory`, `tool_schemas`, `user_messages`, `assistant_messages`, `tool_outputs`), lints KV-cache prefix stability (volatile timestamps/UUIDs and non-append-only history), and with `--ablate` runs single-step leave-one-out block ablations plus a positional recency probe.

### Run an external check hook

To try an external check with Python 3, start with the unmodified offline [judge.toml](playbooks/judge.toml). Run these commands from the directory **containing** `playbooks/`. The command path is relative to the working directory, not the spec.

```sh
cp playbooks/judge.toml custom.toml
cat >> custom.toml <<'TOML'

[[scenarios.assertions]]
kind = "exec"
name = "explains-upgrade"
command = ["python3", "playbooks/reason.py"]
TOML
rsim run custom.toml --pricing-source none --out-dir custom
```

[reason.py](playbooks/reason.py) reads the last assistant message, not the system instructions. It checks for a literal phrase. External programs manage their own credentials and spend.

The program receives one JSON object on stdin with `scenario_id`, `scenario_name`, `goal`, `messages`, `tool_calls`, `world_tables`, `turns_used`, and `cost_usd`. There is no `turns` array. For text replies, read `content` from the last entry in `messages` whose `role` is `assistant`.

Write only the result object to stdout, for example `{"passed": false, "detail": "Reason missing"}`. Exit 0 even when `passed` is false, or set `protocol = "exit_code"` to use exit `0` pass / `1` fail / `2+` error. Keep diagnostics on stderr.

## Use your own agent or model

**Live runs can spend money and send prompts to providers.** Inspect specifications, packs, and executable hooks before using them. Keep saved traffic, reports, and packs private.

- To replace a mock, replace the entire `[llm]` table, including rules, with `[llm]` and `kind = "open_ai"` or `kind = "anthropic"`. Set `OPENAI_API_KEY` or `ANTHROPIC_API_KEY` and replace every selected variant's `model` with a supported ID. Preview with `--plan` before running. Use `--budget` in USD and `--concurrency` to limit work.
- To import your own trace exports, run `rsim import traces/*.json --out seeds.jsonl --spec-out sim.toml`. Inspect the generated spec and add your checks. An ungraded episode is not a pass. A missing recorded tool answer can make an episode incomparable.
- To capture an agent, run `rsim proxy --out seeds.jsonl --spec-out sim.toml`. In a second shell, point the agent at `OPENAI_BASE_URL=http://127.0.0.1:8899/v1` or `ANTHROPIC_BASE_URL=http://127.0.0.1:8899`. Stop the proxy with Ctrl-C to save. Your agent still runs its own tools with real side effects.
- Use `rsim <command> --help` for options. The npm launcher forwards input, output, exit codes, and termination signals. Set `RSIM_BINARY` to use a different binary. Keep optional dependencies enabled to install the native binary for macOS or Linux (ARM64 and x64) or Windows (x64).
