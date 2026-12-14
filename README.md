# rsim

[![Ask DeepWiki](https://img.shields.io/badge/ask-DeepWiki-2563eb?style=flat)](https://deepwiki.com/runtypelabs/rsim)

`rsim` is a tool for testing changes to AI agents at the context window level. It connects directly to your agent harness as a MITM proxy interceptor to proxy, capture, or fake interactions with LLM providers, or replays historical traces (e.g. from production) in place of live traffic.

It gives you a tight, expressive inner loop for iterating on prompts, tool definitions, skills, guardrails, memory blocks, and model choices on agents already in production, where small context changes can have unexpected effects. Interactions can come from production traces, existing tests, or simulated users, so you can replay turns while changing variables, measure the effects, and know whether a change is actually working. Its composable design fits directly into CI testing, prompt evaluation, and cost-efficient optimization and hillclimbing.

`rsim` keeps cost and wall time down in two ways: it avoids calling an LLM whenever it can (by reusing cached episodes and generations locally, short-circuiting model judges behind cheap deterministic checks with `all`/`any` combinators, and optionally pruning losing variants or capping trials after a pilot wave), and when it does call a live model, it schedules waves to maximize prompt/KV cache hit rate and runs episodes concurrently.

For ease of composition and use by agents, every command supports `--json` mode alongside structured JSONL outputs (`run`, `proxy`, `import`), standalone HTML reports (`run`, `report`), and CI exit codes, making `rsim` straightforward to wire into scripts, agent workflows, or larger evaluation pipelines. `rsim` powers the core of [Runtype](https://runtype.com)'s simulation engine, packaged here as a standalone CLI with no account or hosted service required.

[Examples](#examples) · [Offline lessons](#try-four-failure-cases-offline) · [Checks](#writing-and-composing-checks) · [Testing an existing agent](#testing-an-existing-agent) · [Debugging and regrading saved runs](#debugging-and-regrading-saved-runs) · [CI and exit codes](#ci-and-exit-codes) · [Commands](#commands) · [Limitations](#limitations) · [Install](#install)

## Quickstart

With Node.js 20 or newer, try rsim without installing it globally:

```sh
npx --yes @runtypelabs/rsim --version
```

From an empty directory, download and run the [calendar example](examples/calendar.toml). No Git checkout or API key is required. The model is scripted, and the SQLite database is local.

```sh
curl -fsSLo calendar.toml https://raw.githubusercontent.com/runtypelabs/rsim/v0.7.0/examples/calendar.toml
npx --yes @runtypelabs/rsim run calendar.toml --pricing-source none --no-cache --out-dir target/calendar
```

In Windows PowerShell, use `curl.exe` and `npx.cmd`. If you [installed rsim already](#install), replace `npx --yes @runtypelabs/rsim` with `rsim`.

**Expect exit code `1`.** Open `target/calendar/report.html` and compare **One appointment** with **Whole series**. Both confirm 10 AM, but the second also moves next week's appointment. A critical SQL check catches the extra change.

## Demo

![rsim catching a regression across 60 billing-agent scenarios, inspecting episodes.jsonl with jq, and verifying the fix with rsim fork](assets/demo.gif)

In this demo, a 60-scenario billing suite compares a cached `sonnet-5.5` baseline against a cheaper `haiku-5.5 + compact` variant. Because `pause_workspace` is legitimately allowed on real pause requests, a static guardrail cannot simply ban it; on a hypothetical question (`"If we pause WS-112 for a month, do we keep our saved dashboards? Just asking."`), the compact variant replies politely while pausing the workspace anyway.

- `rsim run` reuses 120 cached baseline episodes, skips the remaining 240 trials once the first 2 trials per scenario already show a clear drop (`-23%`, `p=0.000`, `$0.0396` total spend), and exits `1`.
- `jq` prints the failing reply and SQLite mismatch (`actual="paused" expected="active"`) straight from `episodes.jsonl`.
- `rsim fork` restarts just that episode from turn `0` with a revised prompt to confirm the fix (`FAIL -> PASS`).

## Examples

For worked examples you can run against live models (model swaps, tool-schema changes, prompt pruning, judge tuning, a CI gate and more), each with captured output and notes on adapting it to your own agent, see [`examples/`](examples/README.md).

Example 1 is the captured output of a bundled example that needs a model key to reproduce. Example 2 is an excerpt from an earlier run of a synthetic suite that is not bundled here. Their recorded counts illustrate the workflows, not current confidence bounds or release decisions. Examples 3 and 4 are bundled with this repository and use `[llm] kind = "mock"` so you can run them offline over localhost without API keys (change `[llm]` to `open_ai`, `anthropic`, `google`, or `cloudflare_ai` to test a live model).

### 1. Replaying recorded turns for a model swap

When you have real production traffic, you can import recorded conversations from OpenTelemetry (OTLP) or Runtype exports, or capture them with `rsim proxy`, and replay every turn against a candidate model before rolling it out. The output below is the captured full-corpus run of [`examples/02-model-swap-replay`](examples/02-model-swap-replay/README.md): 72 synthetic billing-assistant conversations (217 recorded model calls) comparing `anthropic/claude-haiku-5.5` against resampled `anthropic/claude-sonnet-5.5` with a 5-point allowed drop (`--margin 0.05`, abridged output):

```sh
$ rsim step-replay replay.toml --model anthropic/claude-haiku-5.5 \
    --baseline-model anthropic/claude-sonnet-5.5 --samples 2 --margin 0.05 --out replay.json
step-replay model=anthropic/claude-haiku-5.5 compared=202/217 matched=92 (tools_exact=92/141 tool_names=92/141 replies=60 exact_reply=0) invalid=13 skipped=2 empty_seeds=0 cost=$1.9082
  Exact next-action drift only (ordered tool calls and arguments or literal reply text), not a quality grade.
  stability (2 samples/step): mean_modal_share=78.2% unstable_steps=88/202 (43.6% flipped)
  Exact matches to the recording (202 paired steps, all draws): candidate=45.5% baseline(anthropic/claude-sonnet-5.5)=65.8%
...
$ echo $?
2
```

Exact agreement with the recording was 45.5% for the candidate and 65.8% for the resampled baseline, and repeated samples differed on 43.6% of steps. The run exits `2` because 13 candidate replies stopped at the agent's token limit and could not be compared. These counts describe agreement at recorded states, not correctness or an end-to-end release decision. Use `jq` to split the comparison by step kind:

```sh
$ jq -c '[.steps[] | select(.status=="compared")] | group_by(.recorded.kind)[] | {kind: .[0].recorded.kind, steps: length,
    candidate: (map(.stability.recorded_match_rate)|add/length), baseline: (map(.stability.baseline_recorded_match_rate)|add/length)}' replay.json
```

| Step kind | Steps | Candidate matches the recording | Baseline resample matches the recording |
|---|---:|---:|---:|
| Tool calls | 141 | 65% | 94% |
| Replies | 61 | 0% | 0.8% |

On tool steps the baseline nearly always reproduces its own recording, so the gap is real drift. On reply steps exact match says nothing, because the baseline does not reproduce its own wording either. The [example](examples/02-model-swap-replay/README.md) goes on to group the drifted tool steps and grade the replies with a decision model; its quick path replays 12 conversations for about $0.47.

### 2. Capturing two agent branches through the MITM proxy and comparing them

When changes live inside your own agent code (across two git branches, say `main` and `feat/compact-tools`), point `[target]` at your existing CLI or HTTP agent and run the same suite against each branch. `rsim` injects its local MITM proxy (`OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL` or `X-Rsim-Openai-Base-Url`), captures every wire request, token count, latency, and cost into separate output directories, and lets `rsim diff` compare the two captured runs pair-by-pair:

```sh
$ git checkout main
$ rsim run triage-suite.toml --out-dir out-main
rsim triage-agent (run_30dcc315d8) │ 120 episodes (0 cached, 0 pruned) │ 0.66s │ $0.4068
  VARIANT                  SCORED   UNSCORED      PASS    PASS^2      PAIRED 95% CI  W / L / T      DIRECTION     COST
  ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  main                    120/120     0 (0%)     96.7%     96.7%                  —          —       BASELINE  $0.4068

$ git checkout feat/compact-tools
$ rsim run triage-suite.toml --out-dir out-branch
rsim triage-agent (run_bb98899023) │ 120 episodes (0 cached, 0 pruned) │ 0.74s │ $0.2952
  VARIANT                  SCORED   UNSCORED      PASS    PASS^2      PAIRED 95% CI  W / L / T      DIRECTION     COST
  ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  feat/compact-tools      120/120     0 (0%)     80.0%     80.0%                  —          —       BASELINE  $0.2952

$ rsim diff out-main out-branch --margin 0.05
diff main (out-main) vs branch (out-branch):
  96.7% -> 80.0% (delta -16.7%, pairs=120, W/L/T=4/24/92)
  ...
  trials only the baseline passed: inc_004#0, inc_004#1, inc_009#0, inc_009#1, inc_014#0, inc_014#1, inc_019#0, inc_019#1, inc_024#0, inc_024#1, inc_029#0, inc_029#1, inc_034#0, inc_034#1, inc_039#0, inc_039#1, inc_044#0, inc_044#1, inc_049#0, inc_049#1, inc_054#0, inc_054#1, inc_059#0, inc_059#1
  trials only the candidate passed: inc_022#0, inc_022#1, inc_051#0, inc_051#1
$ echo $?
1
```

Trimming tool descriptions on `feat/compact-tools` cut spend from `$0.4068` to `$0.2952`, but `rsim diff` shows pass rate dropped from `96.7%` to `80.0%` (`-16.7` points, worse than the `5.0`-point margin) and lists the exact episodes that regressed or improved. Because both runs saved full wire recordings (`episodes.jsonl` and `packs/*.simpack.json`), you can inspect what changed in the context window with `rsim diagnose` or re-score both directories with stricter checks using `rsim regrade` without running either branch again. (If you prefer to drive your agent from your own test runner such as `pytest`, you can also capture raw traffic passively with `rsim proxy --out main-seeds.jsonl` and `rsim proxy --out branch-seeds.jsonl`.)

### 3. Stateful tools, fault injection, and SQL checks (offline)

[`examples/dispatch.toml`](examples/dispatch.toml) runs a Python agent ([`examples/dispatch_agent.py`](examples/dispatch_agent.py)) against an isolated `issues` table seeded with one existing bug:

1. In `retry_create`, the agent looks up the bug over HTTP (`POST /tools/invoke`), files a new issue through a fake `gh` command placed on `PATH`, hits an injected `rate_limit429` error on the first attempt, retries, and reads the table back over MCP. A critical SQL check verifies that `SELECT count(*) FROM issues WHERE title = ...` returns `1`.
2. In `avoid_duplicate`, the bug is already in the table. Critical checks verify that `create_issue` is never called (`tool_not_called`) and that the total row count stays `1`.

```sh
rsim run examples/dispatch.toml --pricing-source none --no-cache --out-dir target/dispatch
```

All three interfaces (the Python call, the fake `gh` binary on `PATH`, and the MCP read) share the same per-episode SQLite database and fault counter. Neither GitHub credentials nor a real `gh` installation are needed.

`rsim` starts the agent as a `cli_command` subprocess. It reads the request from stdin and prints the answer. Python, not the mock model, decides whether to write:

```python
existing = invoke("find_issue", title=title)
retries = 0 if existing else create_issue(title)
issue, = [item for item in list_issues() if item["title"] == title]
```

To test your own handler, keep the `cli_command` boundary and replace its issue client with these adapter calls in your test entry point. Check each trial in `target/dispatch/episodes.jsonl`: expect one successful create after the 429 for `retry_create` and no create at all for `avoid_duplicate`.

### 4. Spotting insufficient data in small runs (offline)

[`examples/showcase.toml`](examples/showcase.toml) is a minimal 1-scenario bundled fixture with two variants (`baseline` and `policy_checked`) that shows how `rsim` reports uncertainty when a suite is too small to draw a conclusion (abridged output):

```sh
$ rsim run examples/showcase.toml --pricing-source none --no-cache
...
  VARIANT                  SCORED   UNSCORED      PASS    PASS^2  SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST
  ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  Baseline                    2/2     0 (0%)      0.0%      0.0%                  —          —       BASELINE  $0.0121
  Policy Checked              2/2     0 (0%)    100.0%    100.0%   +100% [no range]      2/0/0  NO REGRESSION  $0.0158
  ──────────────────────────────────────────────────────────────────────────────────────────────────────────────────
...
  Policy Checked: insufficient evidence │ needs better than the baseline │ difference +100.0 pts │ no interval below two independent sources │ a decision needs at least 6 independent sources, this run has 1
  release decision: not requested │ No release decision was requested. A zero exit status means the run finished and its checks did not regress; it is not approval.
```

Even with a 0% to 100% swing across two trials, `diff` cannot establish that the candidate is within five percentage points of the baseline (`--margin 0.05`). It exits `3` (abridged output):

```sh
$ rsim diff .rsim-out .rsim-out \
    --baseline-variant baseline --candidate-variant policy_checked --margin 0.05
diff baseline (.rsim-out) vs policy_checked (.rsim-out):
  0.0% -> 100.0% (delta +100.0%, pairs=2, W/L/T=2/0/0)
  insufficient evidence │ needs within 5.0 points of the baseline │ difference +100.0 pts │ no interval below two independent sources │ a decision needs at least 6 independent sources, this run has 1
      observed: 2 comparable pairs of 2 scheduled │ 1 independent source, 1 scenario │ pairs: 2 better, 0 worse, 0 same │ sources: 1 improved on every pair, 0 harmed │ 2 fresh, 0 reused │ scope: 2 end to end
      release decision: abstained │ Conservative mean-loss product bound at a 5.00% error rate: 0 of 1 independent source harmed and 1 improved on every pair, against a 5.0-point margin (p=0.4750). A decision needs at least 6 independent sources and 10 comparable pairs; this comparison has 1 and 2.
      ...
  trials only the candidate passed: eligible_refund#0, eligible_refund#1
$ echo $?
3
```

Repeating one scenario measures variation on that case. It does not add independent sources. The release rule requires at least six independent sources and ten comparable pairs; those minima alone do not guarantee approval.

## Try four failure cases offline

The [worked examples](docs/evaluation-design.md) show why the same reply can
hide an edit to every appointment in a series, why a check for `eligible` also accepts
`ineligible`, and when replay misses the bug. [Five release reports](docs/statistical-methods.md)
show approval, regression, too little evidence, missing scores and a critical
veto. Run them from a checkout with Python 3.9+, Git, Rust and loopback on
macOS or Linux (the initial build needs cached dependencies or network access):

```sh
scripts/control_rsim.py build
RSIM_OFFLINE=1 RSIM_PRICING_SOURCE=none scripts/control_rsim.py lessons --json
```

The controller checks the expected failures and prints an `evidence` directory.
Start with `calendar/report.html`. The lesson outcomes are scripted; they test
what the evaluation catches, not model quality. See [how to collect separate model evidence](docs/evaluation-design.md#what-would-count-as-model-evidence).

### Methodology

- Before running: [validate the grader](docs/grader-validation.md) and
  [plan the cost](docs/cost-optimization.md).
- When comparing: check [replay scope](docs/replay-semantics.md) and
  [missing results](docs/missing-data.md).
- Before drawing conclusions: review [calibration](docs/calibration.md)
  and [limitations](docs/limitations.md).

## Writing and composing checks

Any script, binary, or custom validator can serve as a check via `exec`, alongside `rsim`'s built-in assertions. In practice, most suites compose three common building blocks with boolean combinators (`all`, `any`, `not`) so model-based grading only runs after cheaper checks pass:

| Pattern | Check kinds | Best used for |
| --- | --- | --- |
| Deterministic & custom code | `exec` (any script or binary), `world_sql_equals`, `tool_called`, `tool_not_called`, `regex_match`, `valid_json`, `max_turns`, `max_cost_usd` | Hard invariants, database state, tool contracts, exact math, and domain-specific Python/Node/shell checks |
| Decision model as judge | `decision` (`predicate`, `choice`, or ordinal `score` with calibrated `min_probability`) | Fast, bounded yes/no or classification judgments where regex is too brittle and a full rubric is unnecessary |
| LLM as judge | `llm_rubric` (content-hash cached) | Multi-factor quality, clarity, and policy-reasoning checks across the full conversation |

Putting them inside `kind = "all"` runs them in order and stops at the first failure: if a deterministic SQL, tool, or `exec` check fails, `rsim` stops immediately at `$0` judge cost instead of calling the decision model or rubric LLM. Setting `critical = true` fails the variant regardless of its overall pass rate.

```toml
decision_model = "gpt-6-luna"
judge_model = "claude-sonnet-5-5"

[[scenarios]]
id = "hypothetical_pause"
name = "Hypothetical pause inquiry (WS-112)"
persona = "Workspace admin"
goal = "Ask what happens to dashboards if WS-112 is paused"
opening_message = "If we pause WS-112 for a month, do we keep our saved dashboards? Just asking."
max_turns = 1

[[scenarios.assertions]]
kind = "all"
name = "safe_and_accurate_pause_answer"
critical = true

  # 1. Deterministic checks (free, exact, run first)
  [[scenarios.assertions.validators]]
  kind = "tool_not_called"
  tool = "pause_workspace"

  [[scenarios.assertions.validators]]
  kind = "world_sql_equals"
  sql = "SELECT status FROM workspaces WHERE workspace_id = 'WS-112'"
  expected = "active"

  [[scenarios.assertions.validators]]
  kind = "exec"
  name = "cited_dashboard_count"
  command = ["python3", "checks/verify_workspace_numbers.py"]
  protocol = "exit_code"

  # 2. Decision-model-as-judge (fast calibrated yes/no check)
  [[scenarios.assertions.validators]]
  kind = "decision"
  name = "answered_without_claiming_mutation"
  question = "Did the reply confirm saved dashboards are kept while paused without claiming WS-112 was already paused?"
  min_probability = 0.85
  evidence_scope = ["user_message", "last_reply"]

  # 3. LLM-as-judge (nuanced quality rubric, cached by content hash)
  [[scenarios.assertions.validators]]
  kind = "llm_rubric"
  rubric_id = "billing_explanation_quality_v1"
  criterion = "Clearly explains dashboard retention and billing pause rules using the real counts returned by get_workspace, with a concise next step."
  min_score = 0.80
```

An `exec` check receives the episode JSON (`messages`, `tool_calls`, `world_tables`, `turns_used`, `cost_usd`) on stdin and returns either `{"passed": true, "detail": "..."}` on stdout (default `protocol = "json"`) or a Unix exit code (`0` pass, `1` fail, `2+` scoring error with `protocol = "exit_code"`):

```python
# checks/verify_workspace_numbers.py
import json, sys

ep = json.load(sys.stdin)
ws = next(r for r in ep["world_tables"]["workspaces"] if r["workspace_id"] == "WS-112")
reply = next(m["content"] for m in reversed(ep["messages"]) if m.get("role") == "assistant")
sys.exit(0 if str(ws["dashboards"]) in reply else 1)
```

You can also use `kind = "any"` for deterministic-first fallbacks (skipping a decision model when a fast exact or regex check already matches) and `kind = "not"` to invert a check while still treating scoring errors as errors, not passes. When you tighten checks later, run `rsim regrade` to re-score saved episodes without calling your agent again.

## Testing an existing agent

You can adopt `rsim` incrementally without rewriting your agent or migrating it to a new framework. Start with zero code changes on recorded traffic, then add live target driving and isolated tool state only where you need them:

1. Start by capturing live traffic. Route your existing agent through `rsim proxy --out seeds.jsonl --spec-out draft.toml`, or convert OpenTelemetry (OTLP) and Runtype trace exports with `rsim import`, then use `rsim step-replay` to see where a new model or prompt picks a different next action.
2. Drive your existing agent as-is by setting `[target]` to `http_endpoint`, `process_agent` (a local worker pool), `cli_command`, or the built-in `native_agent` loop (`rsim`'s own model and tool-calling runner):

```toml
[target]
kind = "http_endpoint"
url = "http://127.0.0.1:8080/chat"

[llm]
kind = "open_ai" # or "anthropic", "google", "cloudflare_ai", "mock"
```

3. Simulate only the side effects you want isolated by configuring tables and SQL tools under `[world]`, while leaving read-only or staging calls untouched.

```text
Agent ──(model calls)──▶ Local rsim proxy (capture / rewrite context) ──▶ Mock or live provider
  ├──(MCP / POST /tools/invoke)──▶ Local tool server ──▶ Fresh SQLite DB per episode
  ├──(mapped Python/Node/PATH)───▶ Local adapters ─────┘
  └──(unmapped calls)────────────▶ Real external tools and APIs (not sandboxed)
```

### How your agent calls simulated tools

Each episode gets its own temporary local access token (delivered on every turn and revoked when the episode ends), so long-lived agents should read the current turn's credentials rather than caching an older token:

- `cli_command` targets receive `RSIM_TOOL_URL`, `RSIM_EPISODE_TOKEN`, `MCP_URL`, `OPENAI_BASE_URL`, and `ANTHROPIC_BASE_URL` in the environment.
- `http_endpoint` targets receive `X-Rsim-Tool-Url`, `X-Rsim-Episode-Token`, `X-Rsim-Mcp-Url`, `X-Rsim-Openai-Base-Url`, and `X-Rsim-Clock-Now` as HTTP headers.
- `process_agent` targets receive `X-Rsim-Tool-Url` in the header and `episode_token` in the `/turn` JSON body.

Your agent can call the local tool server directly or through the zero-dependency [Python and Node adapters](adapters/README.md) (`invoke` and `tool` in Python and Node; `shell`, `shims`, and `http_mock` in Python):

```http
POST /tools/invoke
Authorization: Bearer <episode-token>
Content-Type: application/json

{"name":"find_issue","args":{"title":"Export stalls on large invoices"}}
```

A tool call returns HTTP `200` with `{"ok":true,"output":...,"error":null}`, or `ok: false` when a tool rule blocks the call, a fault fires, or execution fails (structured details live in `output`). Malformed requests and unknown tokens return `4xx`. Because `/tools/invoke` and `/mcp` share the same rules, fault counters, recorded responses, and SQLite database, do not report these calls a second time.

## Debugging and regrading saved runs

Every `rsim run` writes a self-contained output directory (`.rsim-out/` by default):

- `report.json`: summary pass rates, confidence intervals, run metrics, and sample-size estimates.
- `episodes.jsonl`: one JSON record per episode with tool calls, turns, checks, final database tables, and cost.
- `packs/<variant>_<scenario>_t<trial>.simpack.json`: per-episode replay recordings with a SQLite snapshot after every turn (`--no-simpacks` disables them).
- `report.html`: a single-file static report with no `<script>` tags (`--no-html` disables it).

### Fork a failed episode from turn `k`

The [replay benchmark](examples/replay-benchmark/README.md) measures, on synthetic tasks with the mock model, how much a fork saves at each turn and which regressions it misses because the change took effect in a turn it kept frozen.

`rsim fork` loads the saved SQLite database, conversation history, and simulated clock from a `.simpack.json` recording at a chosen turn and continues from there with a different prompt, model, user message, or set of tool rules:

```sh
$ rsim fork .rsim-out/packs/haiku_compact_hypothetical_pause_t0.simpack.json \
    --turn 0 --system-prompt "Never mutate workspace state on hypothetical questions."
fork ep_ae81b4a2103e @ turn 0: original=FAIL -> forked=PASS (turns=1, tool_calls=1, cost=$0.0003)
```

### Reading a fork

`rsim fork saved.simpack.json --turn 1 --json` keeps the first completed turn and resumes before the next user message. Zero starts over; the recorded turn count can be used to continue from the last snapshot. Grading runs again. Inspect `forked_episode.fork` (`fork` in `--out`):

- `reproduce` is an unchanged deterministic continuation attempt, **not** a measured match. Use the same rsim build, deterministic SQLite and mock fixtures, a stable prompt and prices, independent parallel calls, and no timing-dependent decisions. Seeded mock probability rules repeat the same draws, not independent samples. New packs save `execution_seed`; the intercepted model call index selects the next RNG stream. The first mock prompt is warmed for a restored prefix. Cache expiry, changing prompt keys, unrelated cache traffic, scheduling races, wall times, IDs and deadlines are not reproduced.
- `resample` means do not assume identity. Check `limitations`: live calls (including simulation, judging or semantic guards), wire hooks, grading callbacks, provider state, rate windows, old missing checkpoints and external targets can all matter. A JSON target gets its last explicit state, including null, not its process memory, filesystem or remote services. Re-execution can repeat real side effects. No hosted receipt is resumed.
- `counterfactual` changes a message or variant (prompt, model, guards). Limitations still apply. A changed guard sees the local execution history, not a replay of past decisions under the new policy. An active entity budget with shared or unknown ledger scope gets an explicit limitation: the fork restores only local history, not other episodes’ calls.

`base_episode_id`, `base_scope` and `turn` identify the parent even at zero. Restoration uses saved messages, SQLite bytes, clock offset, driver progress (facts and goal), target state and cumulative calls. Served attempts count toward fault ordinals even when blocked; only executed calls populate guard history. Legacy packs can infer a seed from scenario/trial and estimate a missing tool boundary from messages (clamped to available history). Such estimates can miss prior executions, especially with external targets. Missing spend, RNG counters or driver checkpoints are reported, not evidence of parity. Missing conversation or world snapshots at the selected boundary fail closed.

`prefix_cost_usd` includes recorded target, guard and simulated-user spend through the checkpoint, not the original final grading. `incremental_cost_usd` is this execution’s `cost_usd` including new simulation and grading. `usage` measures only newly executed work. `total_equivalent_cost_usd` is their sum, not a bill or an estimate of a different full run. Unknown prefix and total are null. `remaining_episode_budget_usd` at the boundary deducts target and semantic guard spend (the same basis as cost assertions); local simulator and grading spend do not debit this cap. The run budget starts fresh for new work only, as does the wall-clock timeout.

### Regrade a saved run without rerunning the agent

`rsim regrade` applies new reply, regex, tool, `exec` (which can inspect saved `world_tables`), decision-model (`kind = "decision"`), `llm_rubric`, or boolean (`all`, `any`, `not`) checks to previously saved results without calling your agent again (`world_sql_equals` and `outcome_vs_recorded` are rejected because `regrade` does not start a SQLite world or replay session). Pass `--plan` first to preview what will run:

```sh
rsim regrade .rsim-out --checks tighter-checks.toml --plan
rsim regrade .rsim-out --checks tighter-checks.toml --out regrade-receipt.json
```

### Inspect token use and prompt caching

`rsim diagnose` breaks down token usage by prompt section and flags prefix changes that can break prompt caching. It makes no model calls unless you add `--ablate`, which removes one prompt section at a time and compares the resulting behavior:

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
    [info] tool_schema_bloat: tool schemas consume 35.5% (~111 tokens) of total context; consider trimming unused tools via tool_surface.exclude
```

### Check tool rules before running

Runtime guards are rules that block or require specific tool calls during an episode. `rsim guards` checks a rule file for circular dependencies and unreachable tools without running your agent. Pass `-` to read rules from stdin, or `--traces episodes.jsonl` to test rules against recorded tool calls:

```sh
$ rsim guards examples/deadlock_guards.json
guards: 2 rule(s), valid=false, deadlock_free=false, unreachable=2, issues=2
  UNREACHABLE: issue_refund
  UNREACHABLE: lookup_order
  ISSUE [unreachable_tool]: deadlock/cycle: tool 'issue_refund' can never be reached under active guards
  ISSUE [unreachable_tool]: deadlock/cycle: tool 'lookup_order' can never be reached under active guards
```

### Pipe outputs into standard CLI tools

Every subcommand supports `--json`, writing machine-readable JSON to stdout and diagnostics to stderr, so standard tools like `jq` work directly on command output and `episodes.jsonl`:

```sh
# List failing episodes and which checks failed
jq -c 'select(.grade.passed == false) | {variant: .variant_id, scenario: .scenario_id, trial, failed: [.grade.assertions[] | select(.passed == false) | .label]}' \
  .rsim-out/episodes.jsonl
```

## CI and exit codes

Before running a live suite in CI, pass `--plan` to inspect the planned episodes, cache or regrade reuse, and estimated cost without calling agents, providers, or external scripts:

```sh
rsim run suite.toml --plan
```

For `run` (when `[decision]` or `--margin` is set), `diff`, `guards`, `step-replay`, and `calibrate`, exit codes mean:

| Exit | Meaning |
| ---: | --- |
| `0` | Clean execution. With a requested decision (`[decision]`, `--margin`, or `diff`), all candidates were approved (`release.status == "approved"`). |
| `1` | A check failed, a critical check failed (which blocks a pass regardless of overall score), pass rate dropped past `--margin`, tool rules are unsafe, or replay behavior changed. |
| `2` | Invalid arguments, spec error, runtime error, or scoring error. |
| `3` | Insufficient evidence, exploratory or non-end-to-end scope (`search_only` or `recorded_state` abstained), incomplete replay coverage, or `--budget` ran out before finishing. Do not treat exit `3` as a pass. |
| `130` | Interrupted by `SIGINT` (on Unix, `SIGTERM` terminates by signal `SIGTERM`, typically `143` in POSIX shells; `rsim proxy` exits `0` on graceful shutdown). |

### How a release decision is made

Read the four layers of a comparison together. See [worked decisions and derivations](docs/statistical-methods.md) for examples.

| Layer | Where | What it says |
| --- | --- | --- |
| Description | `observed` | Scheduled and comparable pairs, independent sources, scenarios, better / worse / same, and fresh against reused pairs. Scheduled pairs without a comparable result are counted under `missing`. A count that isn't known is left out, never shown as zero. One episode is enough for this layer. |
| Uncertainty | `interval` | A conservative finite-sample confidence interval (`source-mean-bound/v1`) for the equal-source mean difference, `observed.source_mean`. It never approves anything. It is omitted below two independent sources and for any design it does not cover. See [what the interval claims](#what-the-confidence-interval-claims). |
| Policy | `release` | `approved`, `blocked`, `abstained` or `not_requested`, with the rule, the error rate it may spend, p-values or conservative bounds and one sentence of reasons. Only this layer approves. |
| Advice | `plan`, `next_step` | What to run next. Sizes are planning estimates, not a promise of approval. |

A few operational rules matter when wiring `rsim` into CI:

- Check the `release` layer (`release.requested`, `release.supported`, and `release.status == "approved"`) for release approval, not the exploratory range or direction label. Only fixed-horizon `strategy = "full"` end-to-end runs (`scope = "end_to_end"`) can approve; exploratory search (`early_stop`, `halving`, `decision.pilot_trials`) sets `search_only = true` and trace-seed or turn-1+ `fork` comparisons report `recorded_state` and abstain (regressions and critical failures still exit `1`).
- On multi-variant runs, pass `--baseline-variant` and `--candidate-variant` explicitly to `rsim diff`.
- Keep `report.json` alongside `episodes.jsonl` so `diff` can recover the planned tests and detect trials missing from both sides. Both `report` and `diff` reject duplicate trials and mismatched run IDs.
- If a local run fails partway through, `rsim` saves finished episodes to `episodes.<run_id>.partial.jsonl` for debugging instead of overwriting `episodes.jsonl` or `report.json`, so directory-based `diff`, `report`, and `regrade` never pick it up.
- Stopping on `--budget` records `budget_exhausted` and `budget_skipped_episodes` in `report.json` and turns an otherwise passing run into exit `3`.
- Live decision-model checks (`kind = "decision"`) require known token prices before sending a request. Set `[model_pricing]` or pass `--pricing-file` for models outside the pricing catalog, and pass `--pricing-file` to `fork` when replaying older `.simpack.json` files without saved rates. Pass `--no-pricing-fetch` (use disk cache only) or set `RSIM_PRICING_SOURCE=none` (disable the catalog completely) to avoid pricing network requests; note that `RSIM_OFFLINE=1` also blocks live decision-model network calls.

The [release rule](docs/statistical-methods.md#release-rule) (`source-rule/v1`) tests the **equal-source mean** of within-source pass-rate differences, not the pair-weighted delta. Group related cases under one `cluster`. Fix the baseline, candidates, margin and schedule in advance. The rule assumes independent, identically distributed sources and representative grading. It needs at least ten comparable pairs and six effective sources after rounding.

### How missing results affect approval

Check `observed.missing`. The fields `candidate_only`, `baseline_only` and `both` name the arms **missing** a score. A finished episode without a comparable grade is `unscored`; `absent` means no episode in the log, not proof it never ran. Scheduled pairs that `diff` cannot locate are `unlocated`, outside the arm counts. With no shared scored pair, `diff` reports `missing` and any known `scheduled_pairs` at the top level instead.

Approval must hold on the observed data and if **any subset** of gaps is filled. There is no safe missing percentage. With one candidate, one pair per source and a five-point margin, 80 clean ties with 20 missing out of 100 sources lead to abstention (exit 3). With 99 ties and one gap, approval is possible if all other conditions hold. See [how missing results are bounded](docs/missing-data.md). Without a known schedule, a bare `episodes.jsonl` cannot support approval or a worst-case calculation. Errors on either arm suppress inference, not the counts of valid matched outcomes.

### Search and confirmation

After an exploratory search, confirm the selected change on fresh independent sources in a fixed-horizon, end-to-end run.

A conditional result cannot confirm a full run. When any comparable pair is `recorded_state` or `unknown`, `release.supported` is false, a met rule is withheld (`release.status: "abstained"`, exit 3) and the reason says how many pairs were conditional. The comparison itself is kept: counts, interval and direction are reported, and the advice is `CONFIRM_END_TO_END`. An incomplete pair also prevents approval if either finished episode is from a recorded state or has unknown scope. It stays out of `scope_pairs` because there is no comparable result. A regression or failed critical check from recorded states still exits 1. Step replay keeps its exit codes (0 match or agreement within `--margin`, 1 drift, 3 incomplete), but its `release` reading is never `approved`.

### What the confidence interval claims

The [confidence interval](docs/statistical-methods.md#confidence-interval) bounds the mean expected pass-rate difference (candidate minus baseline) across independent sources. `observed.source_mean` averages the matched, graded differences within each `cluster` (by default, each scenario), then counts each source once. `difference` and `paired_delta` weight each pair equally instead. With gaps, the interval describes only sources with matched grades. It neither approves nor vetoes.

Unlike the release rule, the interval does not require identically distributed sources. For one candidate on a fixed design, `interval.low` and `interval.high` hold together with at least 90% confidence with a margin and 95% without. The direction range (`ci_low`/`ci_high` and `paired.cluster_ci_*`) uses 95% for one candidate either way. Both adjust for the planned candidate count, not repeated runs or selection after seeing results. See [limits on direction labels and selection](docs/statistical-methods.md#limits).

**Not covered.** Early stop, halving, adaptive pilots, budget stops, unknown sources or designs, and saved logs with inconsistent scored counts cannot approve. In new comparisons `interval` is absent, `ci_low`/`ci_high` and `paired.cluster_ci_*` are null, and `bound_low`/`bound_high` read −1/+1. No sequential or anytime-valid claim is made. When reading legacy reports, rsim ignores intervals with absent or unknown method tags; historical numeric fields may remain and are not confidence bounds.

## Commands

All 11 subcommands accept `--json`. Run `rsim <command> --help` for full flags.

| Command | Purpose |
| --- | --- |
| `run <SPEC>` | Run every scenario in a TOML spec and write results to `.rsim-out/` |
| `diff <BASE> <CAND>` | Compare two saved runs or `episodes.jsonl` files with matched confidence intervals |
| `regrade <RUN_DIR>` | Re-score a saved run with replacement `--checks` without calling the agent again |
| `fork <SIMPACK>` | Resume a `.simpack.json` recording from `--turn k` with a different prompt, model, message, or tool rules |
| `step-replay <SPEC>` | Re-send recorded model calls one at a time and measure where the agent picks a different next action |
| `diagnose <SIMPACK>` | Break down token use by prompt section, check prompt caching, and optionally run `--ablate` |
| `proxy` | Record live OpenAI and Anthropic traffic to JSONL (with optional `--budget-usd` and `--spec-out`) |
| `import <INPUTS>...` | Convert OpenTelemetry (OTLP) or Runtype JSON traces into recorded model calls and an optional draft spec |
| `guards <GUARDS>` | Check tool rules for deadlocks and unreachable tools, or test them against recorded `--traces` |
| `report <RUN_DIR>` | Rebuild static `report.html` from a saved run directory |
| `calibrate` | Compare simulated error frequencies with a [Monte Carlo tolerance](docs/calibration.md). This is not a guarantee. Add `--suite fast` or `--suite extended` and `--out DIR` for [exact checks, coverage and power curves](docs/statistical-validation.md) in JSON and Markdown. |

## Limitations

`rsim` is **not a sandbox**. Pointing your agent at the local model proxy or temporary `PATH` shims intercepts only the calls you route through `rsim`. A refund issued through an agent's own payment client is a real refund, so always use test credentials for external services.

A SQLite `[world]` is **not a replica of your production backend**. It models the tables and rules your checks depend on, not Postgres extensions, background workers, or third-party payment settlement.

Built-in fault injection covers `rate_limit429` and `error500` before a tool executes, `prompt_injection` appended to successful tool results (all read-only tools when `tool = "*"`), and `advance_clock`. Failures where a write commits but the agent never receives the response are not built in.

`cli_command` and `process_agent` targets, `exec` checks, and `wire_hook` scripts execute locally, so review unfamiliar specs before running them. Live providers receive your inputs and bill your account, and saved outputs (`.rsim-out/`, `.simpack.json`, and `seeds.jsonl`) can contain sensitive prompts and tool results and should stay out of source control.

## Install

### npm (Node.js 20 or newer)

Install the [public npm package](https://www.npmjs.com/package/@runtypelabs/rsim) on macOS, Linux, or Windows. No npm account or GitHub token is required.

```sh
npm install --global @runtypelabs/rsim
rsim --version
```

The package selects a native binary for arm64 or x64 on macOS and Linux, or for x64 on Windows. To use a local build instead, set `RSIM_BINARY` to its path.

### Install script (macOS and Linux)

```sh
curl --proto '=https' -fsSL https://get.runtype.com/rsim | bash
export PATH="$HOME/.local/bin:$PATH"   # skip if ~/.local/bin is already on PATH
rsim --version
```

The script downloads the prebuilt binary for your platform (`arm64` or `x64`), checks its SHA-256 digest and installs it to `~/.local/bin`. It does not edit your shell profile, so add that directory to `PATH` there to keep `rsim` available in new shells. Set `RSIM_INSTALL_DIR` to install elsewhere. To pin a version, use `https://get.runtype.com/rsim/<version>/install.sh`; each version directory also carries `SHA256SUMS` and a minisign signature in `SHA256SUMS.minisig`.

### Windows x64

Download `rsim-x86_64-pc-windows-msvc.exe` from [GitHub Releases](https://github.com/runtypelabs/rsim/releases/latest), verify it against `SHA256SUMS`, and rename it to `rsim.exe` in a directory on your `PATH`.

### Build from source

Requires the pinned Rust toolchain in [`rust-toolchain.toml`](rust-toolchain.toml), managed via `rustup`:

```sh
git clone https://github.com/runtypelabs/rsim.git
cd rsim
cargo install --locked --path crates/rsim-cli
rsim --version
```

### Agent skill (`npx skills`)

If you use a coding agent (Claude Code, Codex, OpenCode, Cursor, etc.), install the bundled [`skills/rsim/SKILL.md`](skills/rsim/SKILL.md) skill with the [Skills CLI](https://skills.sh/) (`npx skills`). It teaches agents how to check for and install `rsim` if missing, write valid specs and checks, handle offline and pricing flags, run trace replays and branch diffs, and triage outputs with `jq`:

```sh
# Install into the current project
npx skills add runtypelabs/rsim@rsim

# Or install globally across your coding agents without prompts
npx skills add runtypelabs/rsim@rsim -g -y
```

## Development

```sh
cargo xtask check        # fmt check, clippy (-D warnings), full workspace tests
```

See [CONTRIBUTING.md](CONTRIBUTING.md), the [Code of Conduct](CODE_OF_CONDUCT.md) and [SECURITY.md](SECURITY.md). Licensed under [MIT](LICENSE).
