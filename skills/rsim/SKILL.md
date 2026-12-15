---
name: rsim
description: Install, run, debug, and design AI agent evaluations, prompt/model/tool experiments, trace replays, and CI regressions with the `rsim` CLI (for using `rsim`, not editing `rsim`'s own Rust source). Use whenever the user asks to install `rsim`, test or compare agent prompts, models, tools, skills, guardrails, or git branches using `rsim`, capture or replay production LLM traces (`rsim proxy`, `rsim import`, `rsim step-replay`), compose deterministic/`exec`/decision-model/LLM-judge checks, regrade saved runs (`rsim regrade`), diff runs (`rsim diff`), fork failing episodes (`rsim fork`), audit context/KV-cache usage (`rsim diagnose`), or verify runtime tool guards (`rsim guards`). Also use when troubleshooting `rsim` `episodes.jsonl` or `.simpack.json` artifacts, `ScoringFailed` or exit `2`/`3` errors, `RSIM_OFFLINE`/`RSIM_PRICING_SOURCE` pricing fetches, or cache reuse.
---

# Using `rsim` Effectively

`rsim` tests changes to AI agents at the context-window level. It sits between an agent and its model provider as a local MITM proxy (or replays recorded traces), runs isolated scenarios with optional per-episode SQLite tool state, and reports paired cluster-level statistics plus JSON, JSONL, HTML, and CI exit codes.

Read the bundled reference files on demand rather than guessing schemas or flags:
- `references/spec-and-checks.md`: exact TOML schema, required fields, all 18 check kinds, `exec` stdin/exit-code contract, `decision` vs `llm_rubric`, and schema traps.
- `references/jq-and-recipes.md`: copy-paste CLI workflows (branch diffing, trace replay, proxy capture, regrade, fork, diagnose, guards) and battle-tested `jq` queries.

## 0. Ensure `rsim` Is Installed

The v0.6.5 release predates the release decision fields below. Use a build from current source or a newer release before relying on them. Do not infer approval from exit code 0 alone.

Check whether `rsim` is already available before running commands (`command -v rsim && rsim --version`, or check `RSIM_BINARY`). If `rsim` is missing, confirm with the user before installing and pick the path that fits the environment:

- **Install script (macOS and Linux, no token needed):** downloads the prebuilt binary, checks its SHA-256 digest and installs to `~/.local/bin` (or `RSIM_INSTALL_DIR`):
  ```sh
  curl --proto '=https' -fsSL https://get.runtype.com/rsim | bash
  export PATH="$HOME/.local/bin:$PATH"   # skip if ~/.local/bin is already on PATH
  rsim --version
  ```
- **npm (Node.js 20+, any supported platform, no token needed):**
  ```sh
  npm install --global @runtypelabs/rsim
  rsim --version
  ```
- **Windows x64:** download `rsim-x86_64-pc-windows-msvc.exe` from [GitHub Releases](https://github.com/runtypelabs/rsim/releases/latest), verify it against `SHA256SUMS`, and rename it to `rsim.exe` on `PATH`.
- **Build from source (rustup-managed Rust toolchain pinned in `rust-toolchain.toml`):**
  ```sh
  git clone https://github.com/runtypelabs/rsim.git
  cargo install --locked --path rsim/crates/rsim-cli
  rsim --version
  ```
- **Local checkout or custom binary:** invoke `./target/debug/rsim` directly or, if using the npm launcher, export `RSIM_BINARY=/path/to/rsim`.

## 1. Choose the Right Workflow First

Pick the cheapest command that answers the actual question:

| Goal | Command sequence | Watch out for |
| --- | --- | --- |
| Screen a model swap or prompt edit on recorded traffic | `rsim import` (or `rsim proxy`) -> `rsim step-replay --baseline-model <cur> --samples 2 --margin 0.02` | `step-replay` is off-policy exact-match drift. Always pass `--baseline-model` with `--samples >= 2` to measure the baseline's own flip rate, and confirm winners on-policy with `rsim run`. |
| Compare two git branches of an existing agent (`main` vs `branch`) | `rsim run suite.toml --out-dir out-main` on `main`, then `--out-dir out-branch` on `branch` -> `rsim diff out-main out-branch --margin 0.05` | Keep the scenario IDs and assertions identical across both branch specs so `rsim diff` grades them against the same bar. Pass `--no-cache` when local agent code changes (cache keys hash the spec, not external server/script code). Multi-variant runs require `--baseline-variant` and `--candidate-variant` on `diff`. |
| Iterate on prompts, tools, skills, or memory blocks in one suite | `rsim run suite.toml --plan --json` -> `rsim run suite.toml --out-dir results` | Keep the same `--out-dir` to reuse `.rsim-cache.sqlite` across edits. Always inspect `first_llm_request` in `episodes.jsonl` to confirm your mutation actually reached the wire. |
| Tighten checks or rubrics without re-calling the agent | `rsim regrade <run_dir> --checks checks.toml --plan` -> `--out v1.json` -> `--against v1.json --out v2.json` | `--checks` takes a standalone checks file (`[[assertions]]` only), NOT a full `RunSpec`. `regrade` rejects `world_sql_equals` and `outcome_vs_recorded` (use `exec` on saved `world_tables` instead) and exits `1` whenever any episode fails. |
| Debug and verify a fix on one failing episode | `jq` on `episodes.jsonl` -> `rsim fork packs/<ep>.simpack.json --turn k --system-prompt "..."` | Test both the failing episode (`FAIL -> PASS`) and a nearby valid episode (`PASS -> PASS`) so a fix does not over-block. Confirm end-to-end from turn `0` with `rsim run`. |
| Find why context size or KV-cache spend spiked | `rsim diagnose packs/<ep>.simpack.json` (0 LLM calls), then `--ablate` to test removing one block at a time | Treat `--ablate` as hypothesis generation; confirm the fix across a multi-scenario `rsim run`. |
| Validate tool guard rules before running | `rsim guards rules.json --tools a,b --traces episodes.jsonl --json` | Backtesting against passing traces catches over-blocking. Separate unassisted pass rate from guard rescues so a guard does not hide a broken prompt. |

## 2. Non-Negotiable Operating Discipline

### Preview before spending (`--plan`)
Run `rsim run <spec> --plan --json` (or `rsim regrade ... --plan`) before any live or multi-scenario execution. `--plan` makes zero model/agent/pricing network calls and tells you:
- exact `cache_matches` vs `fresh_episodes` per variant
- whether independent cluster count is high enough for your `--margin`
- whether variant definitions actually differ

Note that `--plan` does not execute or validate external `exec` scripts; test custom `exec` scripts on one sample episode JSON before launching a large run.

### Respect the statistical contract and exit codes
Every decision-bearing command (`run` with `[decision]`/`--margin`, `diff`, `step-replay`, `guards`, `calibrate`) uses the same exit-code contract:
- `0`: checks passed or configured decision met
- `1`: regression, check failure, critical check failure (vetoes an overall win), drift, or unsafe guards
- `2`: invalid CLI args, spec error, runtime/episode error, or `ScoringFailed`
- `3`: `insufficient_evidence`, incomplete `step-replay` coverage, or `--budget` exhausted before finishing
- `130`: interrupted by `SIGINT` (`SIGTERM` terminates by signal on Unix, usually `143`; `rsim proxy` exits `0` on graceful shutdown)

**Why exit `3` matters:** Never treat exit `3` as a pass, and **never fix exit `3` by cranking `trials`**. `rsim` clusters paired uncertainty by independent scenario/source (`>= 6` independent clusters and `>= 10` matched pairs minimum; with `--margin 0.05` and all ties, the unseen-loss bound requires ~59 independent clusters). Repeating 3 scenarios 20 times still exits `3`. Read the `next:` line in CLI output to see whether you need more independent scenarios or more trials. Also check `release.status` and `scope`: only fixed-horizon `strategy = "full"` `end_to_end` runs approve a release (`early_stop`/`halving`/`pilot_trials` set `search_only = true`, and trace-seed or turn-1+ `fork` comparisons report `recorded_state` and abstain).

Always check `verdict`, `unscorable`, and `episodes.jsonl`'s `grade.status` / `grade.scoring_error` before interpreting `pass_rate`: a crashing `exec` checker or missing pricing entry produces `0/N scored` and exit `2`, which is a broken grader rather than a failing agent.

### Handle pricing and offline mode carefully
`rsim run` and `rsim proxy` fetch `https://models.dev/api.json` unless told otherwise:
- In offline tests, mock runs, or local loopback HTTP servers, set `RSIM_PRICING_SOURCE=none` or pass `--pricing-source none` (disables catalog lookup completely).
- To use an existing local disk pricing cache without hitting the network, pass `--no-pricing-fetch`.
- **Avoid `RSIM_OFFLINE=1` when using live `kind = "decision"` checks**: `RSIM_OFFLINE=1` hard-blocks live decision-model network calls (`BeforeDispatch` error).
- Pointing `[llm]` at a local `base_url` still requires the provider's API key env var (e.g. `OPENAI_API_KEY` or `ANTHROPIC_API_KEY`) to be set to a non-empty dummy string.
- Live `kind = "decision"` checks require known token prices before dispatch; add `[model_pricing."<model>"]` (all 4 fields required: `input_per_m`, `output_per_m`, `cache_write_per_m`, `cache_read_per_m`) or `--pricing-file` for custom/gateway model IDs.

### Never confuse mock passes with quality
Offline `[llm] kind = "mock"` and mock `llm_rubric` (which returns `0.85` for any non-empty reply without tool errors) validate wiring, TOML syntax, cache keys, and CLI plumbing only. Never report mock runs as evidence of live model quality or statistical equivalence. Get explicit user approval before spending money on live/paid models, specifying model IDs, trial counts, and `--budget`.

## 3. Composing Checks for Speed and Cost

Top-level `[[scenarios.assertions]]` run in declared order and **all** of them execute even if an earlier one fails. To avoid paying for model judges when cheap checks already fail, group checks inside `kind = "all"` (short-circuits on the first failure) or `kind = "any"` (short-circuits on the first pass):

1. **Deterministic & custom code first (`$0`):** `tool_called`, `tool_not_called`, `world_sql_equals`, `valid_json`, `regex_match`, `max_turns`, `max_cost_usd`, or `exec` (any Python/Node/shell script or binary).
2. **Decision model second (fast, bounded, calibrated):** `kind = "decision"` (`question`, optional `choices` or `levels`, `min_probability`, narrow `evidence_scope` like `["user_message", "last_reply"]`).
3. **Full LLM rubric last (nuanced, multi-factor):** `kind = "llm_rubric"` (`rubric_id`, `criterion`, `min_score`).

Set `critical = true` on the outer `[[scenarios.assertions]]` entry (not on child entries inside `validators`) for hard safety invariants that must block a variant regardless of aggregate pass rate.

For `exec` checks, remember two traps:
- Stdin JSON uses `messages`, `tool_calls`, `world_tables`, `turns_used`, `cost_usd` (NOT `episodes.jsonl`'s `turns` field).
- Under default `protocol = "json"`, any non-zero exit code is `ScoringFailed` (exit `2`), NOT a test fail; return exit `0` with `{"passed": false, "detail": "..."}` on stdout, or set `protocol = "exit_code"` so `0` = pass, `1` = fail, `2+` = `ScoringFailed`.

## 4. High-Impact Traps Learned From Real Runs

1. **Verify wire fidelity in `first_llm_request`, not `final_messages`.** On trace replay, `final_messages` can still display the original recorded system prompt, and silent typos in `[variants.tool_surface]` or masked seed system prompts can produce byte-identical requests across variants. Check `first_llm_request` on at least one episode per variant.
2. **External agents are not sandboxed and local tools are not automatically observed.** `rsim` only intercepts calls routed through its proxy, `/tools/invoke`, `/mcp`, or adapters. If an unmodified external agent runs its own local tools without routing through `rsim`, `tool_calls` stays empty and `tool_not_called` passes vacuously.
3. **`hide_tools` is visibility-only, not enforcement.** It removes a tool from the offered schema, but if the model calls that name anyway, the dispatcher executes it. Use runtime `guards` to block execution.
4. **Recording with `rsim proxy`:** Run your workload with `--trials 1` (multi-trial capture lumps duplicate calls into one seed and inflates `step-replay` counts), filter out non-agent auxiliary calls (e.g. title generators with no tools) before replaying, and stop a backgrounded proxy with `kill -INT <pid>` (not `kill -9`) so it flushes `seeds.jsonl`.
5. **Leverage decoupled caching cleanly:** Editing `assertions` keeps `scenario_generation_hash` intact ($0 target LLM calls via cache or `rsim regrade`). Editing only `min_score` or `min_probability` reuses cached judge/decision scores ($0 judge calls). Editing an external `exec` script on disk does not change the spec text, so use `rsim regrade --no-cache` or version the script path when iterating on an `exec` script.
6. **Avoid brittle substring checks:** Substrings like `"eligible"` match `"ineligible"`, and `"has been deleted"` matches `"nothing has been deleted"`. Prefer `world_sql_equals`, `tool_called` with `args_contains`, regex word boundaries, `exec` parsers, or a calibrated `decision` check.
7. **Keep dev and held-out splits clustered by conversation:** Split by conversation/source ID (never by individual turn), include the current production model as a control to measure the noise ceiling, and evaluate held-out data once after prompt tuning.
8. **Respect KV-cache prefixes in `wire_hook` and prompts:** Keep static instructions and tool definitions at the front of the prompt and put dynamic per-turn data at the end. Keep `wave_cache_warming = true` (default) on live multi-episode runs: the first episode of each variant warms its shared prefix, and that variant's other episodes start as soon as the model begins that first reply.
9. **Localhost bind permissions:** `rsim run` and `rsim fork` bind a local HTTP intercept server on `127.0.0.1` even with `[llm] kind = "mock"`. In restricted sandboxes, ensure loopback bind is permitted.
10. **Watch `grade_trace_seeds` on imported traces:** `rsim import --spec-out` writes `grade_trace_seeds = false` and `[llm] kind = "mock"`. Configure a real `[llm]` before running `step-replay`, and set `grade_trace_seeds = false` first if you only want to audit replay coverage before spending on outcome judges.
