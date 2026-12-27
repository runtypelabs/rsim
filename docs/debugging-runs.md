# Debugging and Regrading Saved Runs

Every `rsim run` writes a self-contained output directory (`.rsim-out/` by default):

- `report.json` — summary pass rates, confidence intervals, run metrics, and sample-size estimates.
- `episodes.jsonl` — one JSON record per episode with tool calls, turns, checks, final database tables, and cost.
- `packs/<variant>_<scenario>_t<trial>.simpack.json` — per-episode replay recordings with a SQLite snapshot after every turn (`--no-simpacks` disables them). When two variant and scenario pairs would share a name, such as `a_b` with `c` and `a` with `b_c`, the first one saved keeps it and the other file is named `<episode_id>.simpack.json`.
- `report.html` — single-file static report with no `<script>` tags (`--no-html` disables it).

## Fork a failed episode from turn `k`

The [replay benchmark](../examples/replay-benchmark/README.md) measures, on synthetic tasks with the mock model, how much a fork saves at each turn and which regressions it misses because the change took effect in a turn it kept frozen.

`rsim fork` loads the saved SQLite database, conversation history, and simulated clock from a `.simpack.json` recording at a chosen turn and continues from there with a different prompt, model, user message, or tool rules:

```sh
$ rsim fork .rsim-out/packs/haiku_compact_hypothetical_pause_t0.simpack.json \
    --turn 0 --system-prompt "Never mutate workspace state on hypothetical questions."
fork ep_ae81b4a2103e @ turn 0: original=FAIL -> forked=PASS (turns=1, tool_calls=1, cost=$0.0003)
```

`--turn 0` restarts from the beginning; `--turn 1` keeps the first completed turn and resumes before the next user message; passing the recorded turn count continues from the last snapshot. Grading always runs again.

### Fork modes and metadata

Inspect `forked_episode.fork` in `--json` stdout, or top-level `fork` in the file written by `--out`. Every fork records `base_episode_id`, `base_scope`, `turn`, and a mode:

- **`reproduce`** — unchanged deterministic continuation attempt (not a measured match). Requires the same `rsim` build, deterministic SQLite and mock fixtures, stable prompts/prices, and no timing-dependent decisions. Seeded mock probability rules repeat the same draws; cache expiry, scheduling races, wall times, IDs, and deadlines are not reproduced.
- **`resample`** — do not assume identical output. Check `limitations`: live model calls, wire hooks, grading callbacks, provider state, rate windows, missing legacy checkpoints, and external targets can all diverge. JSON targets restore their last explicit state, not process memory, filesystems, or remote services — re-execution can repeat real side effects.
- **`counterfactual`** — changes a message, prompt, model, or guard. A changed guard sees the restored local execution history rather than replaying past decisions under the new policy; active entity budgets with shared or unknown ledger scope record an explicit limitation because only local history is restored.

### Restoration and cost accounting

- Restoration loads saved messages, SQLite bytes, clock offset, simulated-user progress, target state, and cumulative calls. Served attempts count toward fault ordinals even when blocked; only executed calls populate guard history. Missing conversation or world snapshots at the selected boundary fail closed (exit `2`).
- `prefix_cost_usd` covers recorded target, guard, and simulated-user spend through the checkpoint (excluding original final grading).
- `incremental_cost_usd` is the new execution's `cost_usd` (including new simulation and grading); `usage` counts only newly executed work.
- `total_equivalent_cost_usd` sums prefix and incremental cost (not a provider invoice; null if prefix cost is unknown).
- `remaining_episode_budget_usd` deducts target and semantic-guard spend at the checkpoint. The run budget and wall-clock timeout start fresh for new work.

See [replay semantics](replay-semantics.md) for what partial replay can and cannot test.

## Regrade a saved run

`rsim regrade` applies replacement checks (`exec`, regex, tool, `decision`, `llm_rubric`, and `all`/`any`/`not`) to saved episodes without calling your agent again. (`world_sql_equals` and `outcome_vs_recorded` are rejected because `regrade` does not start a SQLite world or replay session; `exec` checks can still inspect saved `world_tables`.)

Preview with `--plan` before running:

```sh
rsim regrade .rsim-out --checks tighter-checks.toml --plan
rsim regrade .rsim-out --checks tighter-checks.toml --out regrade-receipt.json
```

## Inspect tokens and prompt caching

`rsim diagnose` breaks down token usage by prompt section and flags prefix changes that break prompt caching. It makes no model calls unless you add `--ablate`, which drops one prompt section at a time and compares behavior:

```sh
$ rsim diagnose .rsim-out/packs/policy_checked_eligible_refund_t0.simpack.json
diagnose ep_8249c97fae9f (variant=policy_checked scenario=eligible_refund model=mock turns=1): ~312 est. tokens (1246 bytes)
  observed usage: 5850 input tokens, 3704 cache read (63.3%)
  context boxes:
    system                    20 tok  (  6.3%, 1 item(s))
    tool_schemas             111 tok  ( 35.5%, 2 item(s))
    user_messages             15 tok  (  4.7%, 1 item(s))
    assistant_messages       107 tok  ( 34.1%, 3 item(s))
    tool_outputs              61 tok  ( 19.3%, 2 item(s))
  kv-cache prefix lint (1 finding(s)):
    [info] tool_schema_bloat: tool schemas consume 35.5% (~111 tokens) of total context; consider trimming unused tools via tool_surface.hide_tools
```

## Check tool rules before running

`rsim guards` checks runtime guard rules for cycles and unreachable tools without running your agent. Pass `-` for stdin, or `--traces episodes.jsonl` to test rules against recorded tool calls:

```sh
$ rsim guards examples/deadlock_guards.json
guards: 2 rule(s), valid=false, deadlock_free=false, unreachable=2, issues=2
  UNREACHABLE: issue_refund
  UNREACHABLE: lookup_order
  ISSUE [unreachable_tool]: deadlock/cycle: tool 'issue_refund' can never be reached under active guards
  ISSUE [unreachable_tool]: deadlock/cycle: tool 'lookup_order' can never be reached under active guards
```

## Query outputs with `jq`

Every subcommand supports `--json` (machine-readable JSON on stdout, diagnostics on stderr), so standard Unix tools work directly on command output and `episodes.jsonl`:

```sh
# List failing episodes and which checks failed
jq -c 'select(.grade.passed == false) | {variant: .variant_id, scenario: .scenario_id, trial, failed: [.grade.assertions[] | select(.passed == false) | .label]}' \
  .rsim-out/episodes.jsonl
```
