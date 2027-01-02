# `rsim` CLI Recipes and `jq` Triage Queries

## 1. Offline & Pricing Hygiene

```sh
# Offline / mock / local loopback HTTP server (avoids pricing fetch AND does not block localhost)
export RSIM_PRICING_SOURCE=none
# Or per-command: --pricing-source none  (disables catalog)
# Or:             --no-pricing-fetch     (reads existing disk cache without network)
# Avoid RSIM_OFFLINE=1 when running live `kind = "decision"` checks!
```

## 2. Core Inner-Loop Recipes

### Preview work, cache reuse, and sample-size feasibility (`$0`)
```sh
rsim run suite.toml --out-dir results --plan --json \
  | jq '{cache_matches, fresh_episodes, variants: [.variants[] | {id, cache_matches, fresh_episodes}], warnings}'
```

### Follow a long run live and list problems as they happen
```sh
# One JSON object per line; the last is run_completed with the exit code and report path
rsim run suite.toml --out-dir results --events \
  | jq -c 'select(.event != "episode_completed" or .outcome == "failed" or .outcome == "error")'
```

### Compare two git branches of an existing agent via MITM proxy + `rsim diff`
```sh
# Spec sets [target] kind = "cli_command" or "http_endpoint"; rsim injects OPENAI_BASE_URL / ANTHROPIC_BASE_URL
git checkout main
rsim run suite.toml --no-cache --out-dir out-main

git checkout feat/my-change
rsim run suite.toml --no-cache --out-dir out-branch

# Exit 0 = within 5pp margin, 1 = regression or critical failure, 3 = insufficient evidence
rsim diff out-main out-branch --margin 0.05
# Multi-variant dirs require explicit selectors:
rsim diff out-main out-branch --baseline-variant main --candidate-variant cand --margin 0.05 --json
```

### Passively capture live traffic with `rsim proxy` (backgrounded safely)
```sh
# Capture with --trials 1 on your test runner so duplicate turns do not inflate step-replay counts
rsim proxy --port 8899 --out main-seeds.jsonl --spec-out draft.toml &
PROXY_PID=$!

OPENAI_BASE_URL=http://127.0.0.1:8899/v1 \
ANTHROPIC_BASE_URL=http://127.0.0.1:8899 \
  pytest tests/agent_e2e.py

# Always stop with SIGINT (not SIGKILL) so rsim flushes seeds.jsonl cleanly
kill -INT "$PROXY_PID"
wait "$PROXY_PID"
```

### Import traces & screen a model swap with `rsim step-replay`
```sh
# Import OTLP (resourceSpans) or Runtype (root.entry) exports
rsim import otlp-traces/*.json --out seeds.jsonl --spec-out replay.toml

# Filter out non-agent auxiliary calls (e.g. title/summary calls with no tools) if needed before replaying,
# then configure a real [llm] block in replay.toml (import writes mock by default).

# Always pass --baseline-model with --samples >= 2 to separate normal model noise from real drift
rsim step-replay replay.toml \
  --seeds seeds.jsonl \
  --model claude-haiku-5-5 \
  --baseline-model claude-sonnet-5-5 \
  --samples 2 --margin 0.02 --out replay.json
```

### Scale a pilot without losing cached episodes
```sh
rsim run suite.toml --max-scenarios 12 --budget 1.00 --margin 0.05 --out-dir pilot
cp -R pilot expanded
# Reuses all cached pilot episodes from expanded/.rsim-cache.sqlite
rsim run suite.toml --budget 5.00 --margin 0.05 --out-dir expanded
```

### Iterate on checks and rubrics at `$0` target LLM cost (`rsim regrade`)
```sh
rsim regrade results --checks checks-v1.toml --plan
rsim regrade results --checks checks-v1.toml --out regrade-v1.json
# Edit checks-v2.toml (or change min_score/min_probability at $0 judge cost)
rsim regrade results --checks checks-v2.toml --against regrade-v1.json --out regrade-v2.json
# Note: regrade exits 1 whenever any regraded episode fails, 2 on ScoringFailed, 0 if all pass
```

### Time-travel counterfactual debugging (`rsim fork`)
```sh
# 1. Verify the failing episode flips FAIL -> PASS
rsim fork results/packs/cand_hypothetical_pause_t0.simpack.json \
  --turn 0 \
  --system-prompt "Never mutate workspace state on hypothetical questions." \
  --out forked-fail.json

# 2. Verify a nearby legitimate episode stays PASS -> PASS (no over-blocking)
rsim fork results/packs/cand_explicit_pause_t0.simpack.json \
  --turn 0 \
  --system-prompt "Never mutate workspace state on hypothetical questions." \
  --out forked-ok.json
```

### Context-window token breakdown, KV-cache lint, and causal ablation (`rsim diagnose`)
```sh
# Free structural + KV-cache prefix audit (0 LLM calls)
rsim diagnose results/packs/cand_hypothetical_pause_t0.simpack.json

# Causal block ablation (makes bounded LLM calls)
rsim diagnose results/packs/cand_hypothetical_pause_t0.simpack.json --ablate --json
```

### Static guard check + historical backtest (`rsim guards`)
```sh
# Checks deadlocks/unreachable tools AND counts blocks / false blocks against recorded episodes
rsim guards guards.json --tools get_workspace,pause_workspace --traces results/episodes.jsonl --json
```

### Rebuild static HTML report to a separate file
```sh
rsim report results --out results/report-check.html
```

## 3. Battle-Tested `jq` Triage Queries

### 1. Check report verdicts, unscorable counts, and warnings BEFORE reading `pass_rate`
```sh
jq -c '{next_step, warnings, variants: [.variants[] | {variant_id, verdict, pass_rate, unscorable, critical, evidence}]}' \
  results/report.json
```

### 2. Inspect execution or scoring errors (exit `2` triage)
```sh
jq -c 'select(.error != null or .grade.status != "graded") | {variant_id, scenario_id, trial, error, status: .grade.status, scoring_error: .grade.scoring_error}' \
  results/episodes.jsonl
```

### 3. List failing episodes with exact user turn, reply, and failed checks
```sh
jq -c 'select(.grade.passed == false) | {
  variant: .variant_id,
  scenario: .scenario_id,
  trial,
  user: .turns[0].user_message,
  reply: .turns[-1].assistant_reply,
  failed: [.grade.assertions[] | select(.passed == false) | "\(.label): \(.detail)"]
}' results/episodes.jsonl
```

### 4. Verify wire mutations actually reached the model (check `first_llm_request`, NOT `final_messages`)
```sh
jq -c '{
  variant_id,
  scenario_id,
  system_and_msgs: .first_llm_request.messages,
  tool_descs: [(.first_llm_request.tools // [])[] | {name: .function.name, desc: .function.description}],
  tools_called: [.tool_calls[].tool]
}' results/episodes.jsonl | head -n 4
```

### 5. Group `step-replay` drifted tool turns by recorded tool name
```sh
jq -r '
  [.steps[] | select(.status == "compared" and .action_matched == false and .recorded.kind == "tool_calls")
   | .recorded.calls[0].name]
  | group_by(.) | map({tool: .[0], drifted: length}) | sort_by(-.drifted)[]
  | "\(.drifted)\t\(.tool)"
' replay.json
```

### 6. Compact TSV triage for stateful SQLite worlds and guard blocks
```sh
jq -r '[.variant_id, .scenario_id, .trial, (.tool_calls | map(.tool) | join(",")), (.tool_calls | map(.guard_blocked_by // empty) | join(",")), .grade.passed, .cost_usd] | @tsv' \
  results/episodes.jsonl | sort
```

### 7. Separate unassisted pass rate from guard rescues
```sh
jq '.variants[] | {variant_id, pass_rate, guards}' results/report.json
```

### 8. Inspect forked episode outcome and final SQLite tables
```sh
jq '{variant_id, scenario_id, passed: .grade.passed, blocked: [.tool_calls[] | select(.guard_blocked_by != null) | .guard_blocked_by], tables: .final_world_tables, reply: .final_messages[-1].content}' \
  forked-fail.json
```
