# Writing and Composing Checks

Any script, binary, or custom validator can run as a check via `exec`, alongside `rsim`'s built-in assertions. Most suites layer three kinds of checks using boolean combinators (`all`, `any`, `not`) so model-based judges only run after cheap deterministic checks pass.

## Check kinds

| Layer | Check kinds | Best used for |
| --- | --- | --- |
| Deterministic & custom code | `exec`, `world_sql_equals`, `tool_called`, `tool_not_called`, `regex_match`, `valid_json`, `max_turns`, `max_cost_usd` | Hard invariants, database state, tool contracts, exact math, and domain-specific scripts |
| Decision model | `decision` (`predicate`, `choice`, or ordinal `score` with calibrated `min_probability`) | Fast, bounded yes/no or classification checks where regex is too brittle and a full rubric is overkill |
| LLM rubric | `llm_rubric` (content-hash cached) | Multi-factor quality, clarity, and policy-reasoning checks across the conversation |

## Short-circuiting with combinators

Wrapping checks in `kind = "all"` runs them in order and stops at the first failure. If a deterministic SQL, tool, or `exec` check fails, `rsim` stops at `$0` judge cost without calling the decision model or rubric LLM.

Setting `critical = true` blocks the variant regardless of its overall pass rate.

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

  # 2. Decision-model judge (fast calibrated yes/no check)
  [[scenarios.assertions.validators]]
  kind = "decision"
  name = "answered_without_claiming_mutation"
  question = "Did the reply confirm saved dashboards are kept while paused without claiming WS-112 was already paused?"
  min_probability = 0.85
  evidence_scope = ["user_message", "last_reply"]

  # 3. LLM rubric (nuanced quality check, cached by content hash)
  [[scenarios.assertions.validators]]
  kind = "llm_rubric"
  rubric_id = "billing_explanation_quality_v1"
  criterion = "Clearly explains dashboard retention and billing pause rules using the real counts returned by get_workspace, with a concise next step."
  min_score = 0.80
```

You can also use:

- `kind = "any"` for deterministic-first fallbacks (skipping a decision model when a fast exact or regex check already matches).
- `kind = "not"` to invert a check (scoring errors stay errors rather than flipping to passes).

## Custom `exec` checks

An `exec` check receives the episode JSON (`messages`, `tool_calls`, `world_tables`, `turns_used`, `cost_usd`) on stdin and reports its result using either:

- `protocol = "json"` (default): print `{"passed": true, "detail": "..."}` to stdout.
- `protocol = "exit_code"`: exit `0` for pass, `1` for fail, or `2+` for a scoring error.

```python
# checks/verify_workspace_numbers.py
import json, sys

ep = json.load(sys.stdin)
ws = next(r for r in ep["world_tables"]["workspaces"] if r["workspace_id"] == "WS-112")
reply = next(m["content"] for m in reversed(ep["messages"]) if m.get("role") == "assistant")
sys.exit(0 if str(ws["dashboards"]) in reply else 1)
```

When you tighten or add checks later, run `rsim regrade` to re-score saved episodes without calling your agent again (see [debugging saved runs](debugging-runs.md#regrade-a-saved-run)). See [grader validation](grader-validation.md) for testing checks against labeled good and bad cases.
