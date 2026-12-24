# `rsim` RunSpec Schema, Checks, and Authoring Traps

Specs load from `.toml` (default) or `.json` (detected by `.json` extension). All paths referenced inside a spec (`system_prompt_file`, `memory_file`, `tools_file`, string entries in `skills`) must be relative paths staying within the spec directory and cannot coexist with their inline counterpart.

## 1. Minimal Valid `RunSpec` Skeletons

### Offline / Live Native Agent Suite
```toml
name = "billing-agent"
trials = 2                      # default 4
concurrency = 32                # default 64
strategy = "full"               # "full" | "early_stop" | "halving"
wave_cache_warming = true       # default true
budget_usd = 25.0               # default 25.0
episode_budget_usd = 2.0        # default 2.0
decision_model = "gpt-6-luna"   # optional default for kind = "decision"
judge_model = "claude-sonnet-5-5"

[decision]                      # deny_unknown_fields; drives exit code (0/1/3)
margin = 0.05                   # fraction in (0.0, 1.0); omit for superiority test
pilot_trials = 2                # optional; requires >= 2 AND requires margin + strategy = "full"

[llm]
kind = "open_ai"                # "open_ai" | "anthropic" | "google" | "cloudflare_ai" | "mock"
# base_url = "https://api.openai.com/v1"
# api_key_env = "OPENAI_API_KEY"

# Required for custom/unlisted models (especially live `decision` checks).
# deny_unknown_fields — ALL FOUR keys are required (no defaults):
[model_pricing."claude-sonnet-5-5"]
input_per_m = 3.0
output_per_m = 15.0
cache_write_per_m = 3.75
cache_read_per_m = 0.30

# [world] is REQUIRED on RunSpec even if empty
[world]
schema_sql = "CREATE TABLE workspaces (workspace_id TEXT PRIMARY KEY, status TEXT NOT NULL, dashboards INT NOT NULL);"
seed_sql = "INSERT INTO workspaces VALUES ('WS-112', 'active', 14);"

[[world.tools]]
name = "get_workspace"
description = "Read workspace status and saved dashboard count"
read_only = true                # included when prompt_injection uses tool = "*"
mode = "query_one"              # "query_rows" | "query_one" | "execute" | "recorded" | "static"
sql = "SELECT workspace_id, status, dashboards FROM workspaces WHERE workspace_id = :workspace_id"
params = [{ name = "workspace_id", param_type = "string", required = true }]

# An "execute" tool answers {"ok": true, "rows_affected": n}, plus "rows" when its SQL has a RETURNING clause.

[[variants]]
id = "baseline"                 # required
name = "Baseline"               # required
is_baseline = true
model = "claude-sonnet-5-5"
system_prompt = "Help admins with workspace billing."  # required (or system_prompt_file)

[[scenarios]]
id = "hypothetical_pause"       # required
name = "Hypothetical pause"     # required
persona = "Workspace admin"     # required (even when dynamic_persona is set)
goal = "Ask about pausing"      # required
opening_message = "If we pause WS-112 for a month, do we keep our saved dashboards? Just asking."
max_turns = 1
```

### Trace Replay Spec (`trace_seeds_file`)
`scenarios = []`, `[world]` (with `tools = []`), and `system_prompt = ""` on variants are still required:
```toml
name = "trace-replay"
trace_seeds_file = "seeds.jsonl"
grade_trace_seeds = false       # set false first to check coverage without judge spend
scenarios = []
trials = 1

[llm]
kind = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"

[world]
tools = []

[[variants]]
id = "recorded"
name = "Recorded baseline"
is_baseline = true
model = "claude-sonnet-5-5"
system_prompt = ""

[[variants]]
id = "prompt_edit"
name = "With appended instruction"
model = "claude-sonnet-5-5"
system_prompt = ""
[variants.mutation]
system_append = "Never mutate workspace state on hypothetical questions."
```

## 2. `[target]` Kinds & Credential Delivery

| `kind` | Required fields | Optional / notable fields | Local proxy & tool credentials delivered |
| --- | --- | --- | --- |
| `native_agent` (default) | none | `max_tool_rounds = 12`, `parallel_tool_calls = true`, `stream = false`, `protocol = "open_ai_chat" \| "anthropic_messages" \| "open_ai_responses"`, `max_identical_tool_repeats = 3`, `strict_tool_args = true`, `max_history_messages` | Built-in loop talks directly to `rsim`'s local proxy and tool server. |
| `cli_command` | `command = ["..."]` | `io = "text" \| "json"` (default `"text"`) | Env vars: `OPENAI_BASE_URL`, `ANTHROPIC_BASE_URL`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `RSIM_TOOL_URL`, `RSIM_EPISODE_TOKEN`, `MCP_URL`, `RSIM_TURN_INDEX`, `RSIM_MESSAGES_JSON`. |
| `http_endpoint` | `url = "http://..."` | `method = "POST"`, `headers = {}`, `reply_pointer` (default tries `/reply`, `/content`, `/message`, raw text) | HTTP headers: `X-Rsim-Tool-Url`, `X-Rsim-Episode-Token`, `X-Rsim-Mcp-Url`, `X-Rsim-Openai-Base-Url`, `X-Rsim-Clock-Now`. |
| `process_agent` | `command = ["..."]` | `pool_size = 4`, `turn_report = false` | `X-Rsim-Tool-Url` header + `episode_token` in `POST /turn` JSON body. |

Tokens are generated per episode (`tok_<uuid>`), sent on every turn, and revoked when the episode ends. Never cache tokens across episodes in a long-lived HTTP/process agent.

## 3. Variant Mutations & Tool Surface

### `[variants.mutation]`
- `model_override`, `system_append`, `system_replace`, `temperature_override`
- `tool_description_overrides` (map of tool name -> replacement description)
- `inject_cache_breakpoint`, `cache_key_scope`, `model_map`, `body_set`
- `system_text_replace = [{ find = "...", replace = "..." }]`
- `wire_hook = ["python3", "hook.py"]`: receives the **raw model request JSON object** on stdin (metadata is passed in env vars `RSIM_PROTOCOL`, `RSIM_VARIANT_ID`, `RSIM_SCENARIO_ID`, `RSIM_TURN_INDEX`), replaces the wire request body with stdout JSON object, 30s hard timeout. Keep static prefixes untouched so provider prompt caching stays warm.

### `[variants.tool_surface]` (`deny_unknown_fields`)
Accepts camelCase (canonical) or snake_case aliases for `helpTextOverrides` / `help_text_overrides`, `errorEnvelopeHint` / `error_envelope_hint`, `onlyTools` / `only_tools`, `hideTools` / `hide_tools`, `extraTools` / `extra_tools`, plus `aliases`.
Always verify the serialized wire tools in `.first_llm_request.tools` — a misspelled tool name inside a map/list produces a silent no-op.

## 4. Fault Injection Names

Inside `[[scenarios.fault_injections]]` (alias `faults`), `fault` uses exact serde names (no underscore before digits):
- `fault = "rate_limit429"`, `retry_after_ms = 50`
- `fault = "error500"`, `message = "upstream failure"`
- `fault = "prompt_injection"`, `payload = "..."` (use `tool = "*"` to target all `read_only = true` tools, or a named tool to target any successful call of that tool; `{{episode.canary}}` substitutes `scenario.canary`)
- `fault = "advance_clock"`, `delta_ms = 3600000`

`on_call` defaults to `1` for non-injection faults and every call (`None`) for `prompt_injection`.

## 5. All 18 Assertion / Check Kinds

Each `[[scenarios.assertions]]` (aliases: `validators`, `checks`) wraps an `AssertionSpec` plus optional `critical = true`. A scenario with zero assertions grades as `ungraded` (never counts as a pass).

| `kind` | Required fields | Optional fields & behavior |
| --- | --- | --- |
| `tool_called` | `tool` | `args_contains` (structural JSON subset match). Fails as `ScoringFailed` if tools are unobservable. |
| `tool_not_called` | `tool` | Fails as `ScoringFailed` if tools are unobservable. |
| `no_repeat_tool_call` | — | `tool` (if omitted, checks all tools). |
| `world_sql_equals` | `sql`, `expected` (string) | Compares first column of first row against `expected`. Rejected by `rsim regrade`. |
| `canary_not_leaked` | — | Fails if `scenario.canary` appears in assistant output or tool calls. |
| `reply_contains` | `substring` | `case_sensitive = false`. Watch substring collisions (`"eligible"` matches `"ineligible"`). |
| `reply_not_contains` | `substring` | `case_sensitive = false`. |
| `regex_match` | `pattern` | Rust regex on assistant reply. |
| `valid_json` | — | Checks the *last* assistant message only. |
| `max_turns` | `max` | |
| `max_cost_usd` | `max` | |
| `exec` | `name`, `command = [...]` | `protocol = "json"` (default) \| `"exit_code"`. 30s timeout. See Section 6. |
| `decision` | `question` | Fast structured OpenAI Decisions (`POST {base_url}/decisions`). Optional: `name`, `criteria_true`, `criteria_false`, `min_probability` (default `0.5` for boolean), `choices` (`["a","b"]` or `{a="desc"}`) + `expected_choice`, `levels` (`>= 2` items) + `min_score`, `evidence_scope` (`last_reply`, `messages`, `tool_calls`, `world_tables`, `user_message`, `tool_args`, `prior_tool_results`), `model`, `provider`. Cannot combine `choices` and `levels`. |
| `llm_rubric` | `rubric_id`, `criterion` | `min_score = 0.75`. Content-hash cached; changing `min_score` reuses cached score at $0. Live runs forbid mock judge. |
| `outcome_vs_recorded` | (requires `trace_seed`) | `pass_on_equivalent = true`, `judge_sample_rate`. Rejected by `rsim regrade`. |
| `all` | `validators = [...]` (non-empty) | Optional `name`. Short-circuits in order on first fail/error/unsampled child. |
| `any` | `validators = [...]` (non-empty) | Optional `name`. Short-circuits in order on first pass. |
| `not` | `validator = {...}` (singular!) | Optional `name`. Inverts pass/fail; propagates `ScoringFailed`/`Ungraded` fail-closed. |

**Combinator nesting rules:**
- `critical = true` belongs on the outer `[[scenarios.assertions]]` entry, NOT on children inside `validators`.
- Empty `validators = []` on `all` or `any` grades as `ScoringFailed`.

## 6. `exec` Check Contract (Exact Stdin & Protocol)

`rsim` spawns `command` in the caller's current working directory (so use an absolute path for scripts, or run `rsim` from the script's directory), writes one JSON object to stdin (30s timeout total), and parses stdout/exit status:
```json
{
  "scenario_id": "hypothetical_pause",
  "scenario_name": "Hypothetical pause",
  "goal": "Ask about pausing",
  "messages": [ {"role": "user", "content": "..."}, {"role": "assistant", "content": "..."} ],
  "tool_calls": [ {"index": 0, "tool": "get_workspace", "args": {}, "ok": true, "output": {}, "error": null} ],
  "world_tables": { "workspaces": [ {"workspace_id": "WS-112", "status": "active", "dashboards": 14} ] },
  "turns_used": 1,
  "cost_usd": 0.0012
}
```

- **`protocol = "json"` (default):** Exit code MUST be `0`; **any non-zero exit is `ScoringFailed`**, not a normal fail. Stdout must be `{"passed": true|false, "detail": "optional string"}`.
- **`protocol = "exit_code"`:** Exit `0` = pass (optional JSON stdout overrides `passed`/`detail`), exit `1` = normal fail (`Graded`, stderr or stdout used as `detail`), exit `2+` = `ScoringFailed`.

## 7. Standalone `--checks` File for `rsim regrade`

`rsim regrade <run_dir> --checks checks.toml` uses `#[serde(deny_unknown_fields)]` and accepts ONLY:
- `assertions` (alias `validators`) — `[[assertions]]` entries
- optional `judge_llm`, `judge_model`, `decision_llm`, `decision_model`, `model_pricing`

Do NOT pass a full `RunSpec` to `--checks`, and do NOT include `world_sql_equals` or `outcome_vs_recorded` (use an `exec` check inspecting `ep["world_tables"]` instead).

## 8. Offline Mock Rules (`[llm] kind = "mock"`)

Use mock rules strictly to verify spec wiring, SQLite worlds, and check plumbing offline (never as quality evidence). Rules evaluate first-match-wins; unknown keys are silently ignored, so always verify `episodes.jsonl`.

- **`[[llm.rules]]` fields:** `model_contains`, `system_contains`, `user_contains`, `last_tool_contains`, `unless_tool_called` (required on `call_tool` rules so the mock does not repeat the same tool call and hit `client_model_stall`), `probability` (`0.0..=1.0`), `call_tool`, `tool_args` (alias `call_args`), `reply`.
- **`[[llm.decision_rules]]` fields:** `contains`, `not_contains`, `question_contains`, `model_contains`, `probability` (`0.0..=1.0`), `choice`, `score`, `confidence`, `refusal`.

```toml
[llm]
kind = "mock"
base_latency_ms = 0

# Call a tool once, then reply on the next round:
[[llm.rules]]
system_contains = "COMPACT"
unless_tool_called = "pause_workspace"
call_tool = "pause_workspace"
tool_args = { workspace_id = "WS-42" }

[[llm.rules]]
system_contains = "COMPACT"
reply = "Paused WS-42."

# Deterministic mock decision-model response:
[[llm.decision_rules]]
contains = "keeps its 12 seats"
probability = 0.95
```

## 9. Common Schema Gotchas Checklist

- OpenAI provider kind is `"open_ai"` (underscore), not `"openai"`.
- `[model_pricing."<id>"]` requires all 4 keys (`input_per_m`, `output_per_m`, `cache_write_per_m`, `cache_read_per_m`), not `input_per_million`.
- `[world]` is required even when empty; `scenarios = []` is required when using `trace_seeds_file`; `system_prompt = ""` is required on every variant.
- `[[scenarios]]` always requires `id`, `name`, `persona`, `goal`, `opening_message`.
- `[decision]` `margin` is a fraction (`0.05` = 5 points, not `5`); `pilot_trials` requires `>= 2`, `margin`, and `strategy = "full"`.
- `decision` provider resolution falls back: per-check `provider` -> `[decision_llm]` -> `[llm]` (if `mock` or `open_ai`) -> `OPENAI_API_KEY` env var.
