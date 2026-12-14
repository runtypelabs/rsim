# CLI Walkthroughs

These walkthroughs show what `rsim` output looks like across four common workflows: replaying recorded turns for a model swap, comparing two git branches through the MITM proxy, exercising stateful tools and fault injection offline, and reading uncertainty on small runs.

For 15 runnable live-model examples with real captured numbers, see [`examples/README.md`](../examples/README.md). For offline failure-case lessons, see [`docs/evaluation-design.md`](evaluation-design.md).

## Quick offline check (calendar)

Run [`examples/calendar.toml`](../examples/calendar.toml) with no API key:

```sh
rsim run examples/calendar.toml --pricing-source none --no-cache --out-dir target/calendar
```

Expect exit code `1`. In `target/calendar/report.html`, compare **One appointment** with **Whole series**: both confirm 10 AM, but the second also moves next week's appointment. A critical SQL check catches the extra edit.

## 1. Replaying recorded turns for a model swap

Import recorded conversations from OpenTelemetry (OTLP) or Runtype exports, or capture them with `rsim proxy`, then replay every turn against a candidate model before rolling it out.

The abridged output below comes from [`examples/02-model-swap-replay`](../examples/02-model-swap-replay/README.md): 72 synthetic billing-assistant conversations (217 recorded model calls) comparing `anthropic/claude-haiku-5.5` against resampled `anthropic/claude-sonnet-5.5` with a 5-point allowed drop (`--margin 0.05`):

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

Exact agreement with the recording was 45.5% for the candidate versus 65.8% for the resampled baseline, and repeated draws flipped on 43.6% of steps. The run exits `2` because 13 candidate replies hit the agent's token limit and could not be compared.

Split the comparison by step kind with `jq`:

```sh
$ jq -c '[.steps[] | select(.status=="compared")] | group_by(.recorded.kind)[] | {kind: .[0].recorded.kind, steps: length,
    candidate: (map(.stability.recorded_match_rate)|add/length), baseline: (map(.stability.baseline_recorded_match_rate)|add/length)}' replay.json
```

| Step kind | Steps | Candidate matches recording | Baseline resample matches recording |
| --- | ---: | ---: | ---: |
| Tool calls | 141 | 65% | 94% |
| Replies | 61 | 0% | 0.8% |

On tool calls, the baseline reproduces its own recording 94% of the time, so the drop to 65% is real drift. On replies, exact match is meaningless because the baseline rephrases its own answers too. See [`examples/02-model-swap-replay`](../examples/02-model-swap-replay/README.md) for grouping drifted tool steps and grading replies with a decision model (the quick path replays 12 conversations for ~$0.47).

## 2. Capturing two agent branches through the MITM proxy

When changes live in your own agent code across two git branches (`main` and `feat/compact-tools`), point `[target]` at your CLI or HTTP agent and run the same suite against each branch. `rsim` injects its local MITM proxy (`OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL` or `X-Rsim-Openai-Base-Url`), captures every wire request, token count, latency, and cost into separate output directories, and compares them pair-by-pair with `rsim diff` (excerpt from a synthetic 120-episode suite):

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

Trimming tool descriptions cut spend from `$0.4068` to `$0.2952`, but pass rate dropped from `96.7%` to `80.0%` (`-16.7` points, past the `5.0`-point margin), and `rsim diff` lists the exact trials that regressed. Because both runs saved full wire recordings (`episodes.jsonl` and `packs/*.simpack.json`), you can inspect context changes with `rsim diagnose` or re-score both directories with `rsim regrade` without running either branch again.

If you drive your agent from an existing test runner like `pytest`, capture traffic passively with `rsim proxy --out main-seeds.jsonl` and `rsim proxy --out branch-seeds.jsonl`.

## 3. Stateful tools, fault injection, and SQL checks (offline)

[`examples/dispatch.toml`](../examples/dispatch.toml) runs a Python agent ([`examples/dispatch_agent.py`](../examples/dispatch_agent.py)) against an isolated `issues` table seeded with one bug, using `[llm] kind = "mock"` (no API key or real `gh` installation required):

1. In `retry_create`, the agent looks up the bug over HTTP (`POST /tools/invoke`), files an issue through a fake `gh` binary on `PATH`, hits an injected `rate_limit429` error on the first attempt, retries, and reads the table back over MCP. A critical SQL check verifies `SELECT count(*) FROM issues WHERE title = ...` returns `1`.
2. In `avoid_duplicate`, the bug already exists. Critical checks verify `create_issue` is never called (`tool_not_called`) and the total row count stays `1`.

```sh
rsim run examples/dispatch.toml --pricing-source none --no-cache --out-dir target/dispatch
```

All three interfaces (Python HTTP call, fake `gh` shim on `PATH`, and MCP read) share one per-episode SQLite database and fault counter. `rsim` runs the agent as a `cli_command` subprocess reading from stdin and printing the answer:

```python
existing = invoke("find_issue", title=title)
retries = 0 if existing else create_issue(title)
issue, = [item for item in list_issues() if item["title"] == title]
```

Inspect `target/dispatch/episodes.jsonl` to confirm one successful create after the 429 for `retry_create` and zero creates for `avoid_duplicate`.

## 4. Spotting insufficient data in small runs (offline)

[`examples/showcase.toml`](../examples/showcase.toml) is a 1-scenario offline fixture with two variants (`baseline` and `policy_checked`) that demonstrates how `rsim` reports uncertainty when a suite is too small to decide:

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

Even with a 0% to 100% swing across two trials, asking `diff` whether the candidate stays within 5 percentage points of the baseline (`--margin 0.05`) exits `3` (abstained):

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

Repeating one scenario measures run-to-run variation on that single case; it does not add independent sources. Approval requires at least 6 independent sources and 10 comparable pairs (see [statistical methods](statistical-methods.md)).
