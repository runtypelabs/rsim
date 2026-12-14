<h1 align="center">rsim</h1>

<p align="center">
  Context-window testing and simulation for AI agents.
</p>

<p align="center">
  <a href="https://github.com/runtypelabs/rsim/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/runtypelabs/rsim/ci.yml?branch=main&label=CI" /></a>
  <a href="https://github.com/runtypelabs/rsim/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/runtypelabs/rsim" /></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg" /></a>
  <a href="https://deepwiki.com/runtypelabs/rsim"><img alt="Ask DeepWiki" src="https://img.shields.io/badge/ask-DeepWiki-2563eb?style=flat" /></a>
</p>

<p align="center">
  <a href="#commands">Commands</a> ·
  <a href="#install">Install</a> ·
  <a href="examples/README.md">Examples</a> ·
  <a href="docs/walkthroughs.md">Walkthroughs</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="https://github.com/runtypelabs/rsim/issues">Issues</a>
</p>

<p align="center">
  <img src="assets/demo.gif" alt="rsim catching a regression across 60 billing-agent scenarios, inspecting episodes.jsonl with jq, and verifying the fix with rsim fork" />
</p>

<p align="center">
  <em>Catching a silent workspace pause across 60 billing scenarios with <code>rsim run</code>, inspecting the failing SQLite diff with <code>jq</code>, and verifying the fix via <code>rsim fork</code>.</em>
</p>

## Commands

All 11 subcommands accept `--json` (JSON on stdout, diagnostics on stderr). Run `rsim <command> --help` for full flags.

| Command | Purpose |
| --- | --- |
| `run <SPEC>` | Run every scenario in a TOML spec and write results to `.rsim-out/` |
| `diff <BASE> <CAND>` | Compare two saved runs or `episodes.jsonl` files with matched confidence intervals |
| `regrade <RUN_DIR>` | Re-score a saved run with replacement `--checks` without calling the agent again |
| `fork <SIMPACK>` | Resume a `.simpack.json` recording from `--turn k` with a different prompt, model, message, or tool rules |
| `step-replay <SPEC>` | Re-send recorded model calls one at a time and measure where the agent picks a different next action |
| `diagnose <SIMPACK>` | Break down token use by prompt section, check prompt caching, and optionally run `--ablate` |
| `proxy` | Record live OpenAI and Anthropic traffic to JSONL (with optional `--budget-usd` and `--spec-out`) |
| `import <INPUTS>...` | Convert OpenTelemetry (OTLP) or Runtype JSON traces into recorded model calls and a draft spec |
| `guards <GUARDS>` | Check tool rules for deadlocks and unreachable tools, or test them against recorded `--traces` |
| `report <RUN_DIR>` | Rebuild static `report.html` from a saved run directory |
| `calibrate` | Validate decision error rates and power with simulated and exact checks ([details](docs/statistical-validation.md)) |

## Test changes to AI agents at the context window level

`rsim` connects directly to your agent harness as a MITM proxy interceptor to proxy, capture, or fake interactions with LLM providers, or replays historical traces (e.g. from production) in place of live traffic. It gives you a tight, expressive inner loop for iterating on prompts, tool definitions, skills, guardrails, memory blocks, and model choices on agents already in production, where small context changes can have unexpected effects.

Interactions can come from production traces, existing tests, or simulated users, so you can replay turns while changing variables, measure the effects, and know whether a change is actually working. Commands write plain JSON (`--json`), JSONL (`run`, `proxy`, `import`), standalone HTML reports (`run`, `report`), and CI exit codes—making `rsim` straightforward to compose into CI testing, prompt evaluation, and cost-efficient hillclimbing.

**Capture & replay**

- [MITM proxy & trace import](docs/integrating-an-agent.md): Record live OpenAI and Anthropic traffic with `rsim proxy`, or convert OpenTelemetry (OTLP) and Runtype trace exports with `rsim import`.
- [Step replay](docs/walkthroughs.md#1-replaying-recorded-turns-for-a-model-swap): Replay recorded turns against a candidate model or prompt to measure exact next-action drift before rollout.
- [Episode forking](docs/debugging-runs.md#fork-a-failed-episode-from-turn-k): Resume any `.simpack.json` recording from turn `k` against its saved SQLite snapshot to verify a fix in seconds.

**Checks & grading**

- [Layered checks](docs/checks.md): Short-circuit `decision` models and `llm_rubric` judges behind free deterministic SQL, tool, regex, and custom `exec` checks using `all`/`any`/`not` combinators.
- [Zero-rerun regrading](docs/debugging-runs.md#regrade-a-saved-run): Tighten checks or tune rubrics on saved runs with `rsim regrade` without calling your agent again.
- [Runtime guard checks](docs/debugging-runs.md#check-tool-rules-before-running): Statically verify tool guard rules for deadlocks and unreachable tools, or backtest them against recorded traces with `rsim guards`.

**Cost & context debugging**

- [Cache-aware scheduling](docs/cost-optimization.md): Reuse cached episodes and generations locally, prune losing variants or cap trials after a pilot wave, and schedule waves for prompt/KV-cache locality.
- [Context diagnostics](docs/debugging-runs.md#inspect-tokens-and-prompt-caching): Break down tokens by prompt section, lint for KV-cache prefix breaks, and ablate prompt blocks with `rsim diagnose --ablate`.
- [Composable artifacts](docs/debugging-runs.md#query-outputs-with-jq): Inspect `episodes.jsonl`, `report.json`, and single-file static `report.html` directly with `jq` or any script.

**Statistical release gates**

- [Paired diffs](docs/walkthroughs.md#2-capturing-two-agent-branches-through-the-mitm-proxy): Run the same suite against two git branches or variants and inspect exact paired wins, losses, and ties with `rsim diff`.
- [Conservative release rules](docs/ci-and-release-decisions.md): Gate CI on cluster-level finite-sample bounds (`source-rule/v1`), worst-case [missing-data bounds](docs/missing-data.md), and explicit abstentions instead of noisy raw deltas.
- [Built-in calibration](docs/statistical-validation.md): Check false-positive rates, coverage, and power curves directly with `rsim calibrate --suite`.

<details>
<summary><strong>What is this, a README for agents?</strong></summary>
<br/>

Install the bundled `rsim` skill into Claude Code, Codex, OpenCode, or Cursor:

```sh
npx skills add runtypelabs/rsim@rsim          # current project
npx skills add runtypelabs/rsim@rsim -g -y    # global, non-interactive
```

Read the machine-first docs directly in this repository instead of guessing schemas or flags:
- [`skills/rsim/SKILL.md`](skills/rsim/SKILL.md) — workflow selection, install check, and operating rules.
- [`skills/rsim/references/spec-and-checks.md`](skills/rsim/references/spec-and-checks.md) — exact TOML schema, all 18 check kinds, and `exec` contracts.
- [`skills/rsim/references/jq-and-recipes.md`](skills/rsim/references/jq-and-recipes.md) — copy-paste CLI workflows and `jq` queries.

Key conventions for automated runs:
- Always preview cost and cluster count first with `rsim run <spec> --plan --json` (zero network calls).
- Pass `--json` on any subcommand for machine-readable stdout (diagnostics go to stderr).
- Set `RSIM_PRICING_SOURCE=none` (or `RSIM_OFFLINE=1`) for offline/mock runs to skip pricing catalog fetches.
- For release gates, check `release.status == "approved"` in `report.json`—do not treat exit `0` without a requested decision as approval.

</details>

## Getting started

### Install

**npm (Node.js 20+, macOS / Linux / Windows):**

```sh
npm install --global @runtypelabs/rsim
rsim --version
```

Installs the native binary for macOS/Linux (`arm64` or `x64`) or Windows (`x64`) from the [public npm package](https://www.npmjs.com/package/@runtypelabs/rsim) with no account or token required. Set `RSIM_BINARY` to point at a local build instead.

**Install script (macOS and Linux):**

```sh
curl --proto '=https' -fsSL https://get.runtype.com/rsim | bash
export PATH="$HOME/.local/bin:$PATH"   # skip if ~/.local/bin is already on PATH
rsim --version
```

Installs the SHA-256 verified binary to `~/.local/bin` (override with `RSIM_INSTALL_DIR`). Pin a version via `https://get.runtype.com/rsim/<version>/install.sh` (includes `SHA256SUMS` and `SHA256SUMS.minisig`).

**Windows x64 binary:** Download `rsim-x86_64-pc-windows-msvc.exe` from [GitHub Releases](https://github.com/runtypelabs/rsim/releases/latest), verify against `SHA256SUMS`, and place it on `PATH` as `rsim.exe`.

**Build from source:** Requires the pinned Rust toolchain in [`rust-toolchain.toml`](rust-toolchain.toml) via `rustup`:

```sh
git clone https://github.com/runtypelabs/rsim.git
cd rsim
cargo install --locked --path crates/rsim-cli
rsim --version
```

### Run your first check offline

Run the [calendar example](examples/calendar.toml) with no checkout or API key (using `npx` with Node.js 20+, or `rsim` directly if installed):

```sh
curl -fsSLo calendar.toml https://raw.githubusercontent.com/runtypelabs/rsim/v0.7.0/examples/calendar.toml
npx --yes @runtypelabs/rsim run calendar.toml --pricing-source none --no-cache --out-dir target/calendar
```

Expect exit code `1`. Open `target/calendar/report.html` and compare **One appointment** with **Whole series**—both confirm 10 AM, but the second also moves next week's appointment, which a critical SQL check catches.

## Works with your stack

Adopt `rsim` incrementally: start by capturing traffic with zero code changes (`rsim proxy` / `rsim import`), point `[target]` at your existing agent when ready, and isolate only the side effects you want mocked in a per-episode SQLite `[world]`.

| LLM providers | Agent targets | Tools & trace inputs |
| --- | --- | --- |
| OpenAI (`open_ai`) | HTTP service (`http_endpoint`) | MCP (`/mcp`) & HTTP (`POST /tools/invoke`) |
| Anthropic (`anthropic`) | Local worker pool (`process_agent`) | Per-episode SQLite `[world]` |
| Google (`google`) | Subprocess (`cli_command`) | [Python & Node adapters](adapters/README.md) |
| Cloudflare AI (`cloudflare_ai`) | Built-in loop (`native_agent`) | `PATH` command shims & HTTP mocks |
| Scripted offline (`mock`) | Any runner via `rsim proxy` | OpenTelemetry (OTLP) & Runtype JSON traces |

```text
Agent ──(model calls)──▶ Local rsim proxy (capture / rewrite context) ──▶ Mock or live provider
  ├──(MCP / POST /tools/invoke)──▶ Local tool server ──▶ Fresh SQLite DB per episode
  ├──(mapped Python/Node/PATH)───▶ Local adapters ─────┘
  └──(unmapped calls)────────────▶ Real external tools and APIs (not sandboxed)
```

See [Integrating an existing agent](docs/integrating-an-agent.md) for per-episode credentials, headers, and the tool invocation protocol.

## CI exit codes & limitations

Preview planned episodes, cache reuse, and estimated spend before calling any provider:

```sh
rsim run suite.toml --plan
```

| Exit | Meaning |
| ---: | --- |
| `0` | Clean execution. With a requested decision (`[decision]`, `--margin`, or `diff`), all candidates were approved (`release.status == "approved"`). Without a decision: every graded episode passed (single-variant `run`), or no candidate regressed or failed a critical check (multi-variant `run`, even if baseline failed or evidence is inconclusive). |
| `1` | A check or critical check failed, pass rate dropped past `--margin`, a candidate regressed against baseline, tool rules are unsafe, or replay behavior changed. |
| `2` | Invalid arguments, spec error, runtime error, or scoring error. |
| `3` | Insufficient evidence, exploratory or conditional scope (`search_only` / `recorded_state` abstained), incomplete replay coverage, or `--budget` exhausted. Do not treat exit `3` as a pass. |
| `130` | Interrupted by `SIGINT` (`SIGTERM` exits with signal `SIGTERM`, typically `143`; `rsim proxy` exits `0` on graceful shutdown). |

See [CI and release decisions](docs/ci-and-release-decisions.md) for the four comparison layers, operational CI rules, missing-data handling, and confidence interval scope.

**Limitations** ([full checklist](docs/limitations.md)):

- **Not a sandbox.** Only calls routed through `rsim`'s proxy or `PATH` shims are intercepted; unmapped calls hit real external services—always use test credentials.
- **SQLite `[world]` is a test double.** It models the tables and rules your checks need, not Postgres extensions, background workers, or payment settlement.
- **Fault injection scope.** Covers `rate_limit429`, `error500`, `prompt_injection`, and `advance_clock`; write-committed-but-response-lost failures are not built in.
- **Local execution & sensitive outputs.** `cli_command`/`process_agent` targets, `exec` checks, and `wire_hook` scripts run locally, so review unfamiliar specs first. Keep `.rsim-out/`, `.simpack.json`, and `seeds.jsonl` out of source control.

## Learning more

- **[15 worked live-model examples](examples/README.md)** — runnable specs with real captured outputs covering model swaps, tool schemas, prompt pruning, judge tuning, simulated users, CI gates, and hillclimbing.
- **[CLI walkthroughs](docs/walkthroughs.md)** — annotated terminal sessions for `step-replay`, MITM branch diffs, stateful SQL tools (`dispatch.toml`), and small-run uncertainty (`showcase.toml`).
- **[Offline failure lessons](docs/evaluation-design.md)** — four scripted failure modes illustrating why wording checks miss silent mutations and partial replay hides earlier bugs.
- **[Replay benchmark](examples/replay-benchmark/README.md)** — synthetic benchmark comparing fork savings at each turn against which regressions partial replay misses.
- **Methodology** — [statistical methods](docs/statistical-methods.md), [grader validation](docs/grader-validation.md), [replay semantics](docs/replay-semantics.md), [missing data](docs/missing-data.md), [cost optimization](docs/cost-optimization.md), and [calibration](docs/calibration.md).

## Contributing

```sh
cargo xtask check        # fmt check, clippy (-D warnings), full workspace tests
```

See [CONTRIBUTING.md](CONTRIBUTING.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), and [SECURITY.md](SECURITY.md).

## Open-source & Runtype

`rsim` is available under the [MIT license](LICENSE) as a standalone local CLI with no account or hosted service required. It also powers the core of [Runtype](https://runtype.com)'s hosted simulation engine.
