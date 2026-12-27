# Architecture

A map of the workspace for someone about to change it: which crate and module own
what, how a run flows through them, and the rules that hold across the code. It is a
map, not a specification. When it disagrees with the code, the code is right, so fix
this file in the same change.

## Crates

| Crate | Role |
|---|---|
| `crates/rsim-core` | The engine as a library. Everything below the CLI and the HTTP runner lives here. |
| `crates/rsim-cli` | The `rsim` binary (package name `rsim`): argument parsing, exit codes, terminal output. Integration tests are in `tests/`. |
| `crates/rsim-report` | Renders a finished run as one self-contained HTML file. Depends on `rsim-core` for data types only. |
| `crates/rsim-runner` | The hosted runner: an axum HTTP service that executes a run and streams NDJSON events. Its deployment is managed downstream. |

`rsim-cli` and `rsim-runner` are two front ends over the same `rsim_core::scheduler`
entry points. Neither contains simulation logic.

## How a run flows

1. **Spec.** `spec` parses a TOML or JSON `RunSpec`: variants, scenarios, the target,
   the simulated world, checks, and the decision the comparison must reach.
2. **Plan.** `plan` previews the run without starting a provider, judge, agent, hook
   or SQLite world. `forecast` estimates cost and latency from measured telemetry.
   `prefix_reuse` decides whether a cached episode prefix is still valid for a variant.
3. **Schedule.** `scheduler` runs episodes concurrently in paired-scenario waves,
   applies early stop or halving, stops when the run `budget` is spent, and
   aggregates the result.
4. **Episode.** `episode::run_episode` is the single turn loop for fresh runs and
   forks. Each turn drives the agent under test through `target`. The user side is
   scripted, model-driven (`sim_user`) or recorded (`recorded_turn`).
5. **Interception.** The target's model and tool traffic passes through
   `intercept`, which answers tool calls from the SQLite `world`, from recorded
   exchanges in `trace_replay`, or with planted faults, and enforces `guards`.
   `accept` takes its connections on a thread of its own, and `tool_order` runs the
   parallel tool calls of the built-in agent in the order the model listed them.
   `mutate` rewrites requests on the wire; `wire` and `sse` hold the protocol shapes
   for OpenAI Chat, OpenAI Responses and Anthropic Messages. `llm` is the model
   client, with `rate_limit` for provider limits and `pricing` for cost.
6. **Grading.** `grader` evaluates each check against the transcript and world state.
   Deterministic checks run in process; model-scored ones go through `judge`, and
   bounded predicates through `decision`.
7. **Comparison.** `stats` computes paired tests and intervals. `evidence` owns the
   reading of a comparison in four layers: what was observed, a confidence
   interval for the equal-source mean, the release rule and advice. `comparison` assembles the per-scenario
   and per-variant results and the run's release status. The CLI, the HTML report
   and `rsim diff` print those layers and decide nothing themselves. `scope` names
   what each episode covers (end to end, from a recorded state, step agreement or
   unknown) and identifies the recording by id and digest; `episode` builds that
   provenance once, and `comparison` counts it per pair. `stamp` records which
   versions the report is true of: full SHA-256 digests of each arm's prompt and
   tools, the checks and the scenarios, with the judge and model names.
8. **Record.** `pack` writes each episode as a `.simpack.json` flight recorder, which
   `fork`, `regrade`, `diagnose` and `step_replay` read back. `cache` stores reusable
   generations in SQLite.

## Other entry points in rsim-core

| Module | What it does |
|---|---|
| `proxy` | `rsim proxy`: a local relay that records real agent traffic as trace seeds, with an optional spend cap. |
| `import_seeds` | `rsim import`: converts OpenTelemetry or Runtype trace exports to trace seeds. |
| `step_replay` | `rsim step-replay`: checks next-action drift against recorded steps. |
| `regrade` | Re-evaluates a saved run against supplied checks. No target or world is started; the saved pack is data. Model-scored checks still call the judge provider. |
| `diagnose` | Context-window diagnostics over a simpack: per-box accounting, prefix stability, ablations. |
| `calibration` | Statistical validation of the decision rules: exact enumeration, seeded Monte Carlo populations, negative controls and an independent reference (`calibration::reference`). See [docs/statistical-validation.md](docs/statistical-validation.md). |

## Rules that hold everywhere

- **Exit codes are a contract.** `0` success, `1` a simulation or verification
  failure, `2` invalid usage or a runtime error, `3` insufficient evidence. They are
  documented at the top of `crates/rsim-cli/src/main.rs`.
- **The spec format, report JSON and CLI flags are public.** Change them
  compatibly, or call the break out in `CHANGELOG.md`.
- **Offline by default in tests.** The mock model, loopback sockets and temp
  directories are enough to run every test. Nothing in the test suite needs a key.
- **Fail closed.** A check that errors is not a pass, and a judge error is never
  cached. Grading code reports "could not score" as its own status.
- **Only the release rule approves.** `evidence::release` reads counts of
  iid sources with exact tests or a conservative product bound. The interval in `stats`
  (`bounded_mean_interval`: Hoeffding and product bounds over independent source means) is
  conservative but spends its error differently from the rule: no exit code,
  recommendation or report label may turn it into an approval. `evidence` withholds
  it for designs it does not cover, and reads back only intervals saved under the
  current method id. A new approving path needs a proof of its error rate next
  to the code, as `approval_p` has.
- **A conditional result is not a full run.** An episode that starts from a
  recorded history or restored state shows what a version does from that state,
  not whether it reaches it. `comparison` withholds approval when any episode
  in either arm is conditional or of unknown scope, even in an incomplete pair.
  Step agreement never approves. New
  replay, fork or continuation paths must set `scope::Provenance` where the
  episode is built, never in a printer.
- **A missing result never helps.** `evidence::assess_scheduled` rereads the rule
  with bounds on harm, improvement and effective sources across partial and
  full restorations. It can only withdraw approval. No status, share or reason
  makes a missing result ignorable; a design that cannot bound it abstains.
- **A poisoned lock is fatal for the run.** Shared episode state sits behind
  `std::sync::Mutex`; the engine panics on poisoning and does not report from state
  it cannot trust.
- **Previews are read-only.** `plan` and `regrade --plan` must not start a target,
  provider or world. An ordinary `regrade` never starts the target or world either,
  but model-scored checks do call the configured provider and spend budget.

## Known debt

- `rsim-core` is one crate of about 30,000 lines whose modules import each other
  freely. `spec`, the configuration data model, imports runtime modules (`llm`,
  `proxy`, `decision`, `guards`, `mutate`), so the data types cannot yet move to a leaf
  crate, and `rsim-report` compiles the whole engine to use a few structs.
- `target.rs` and `intercept.rs` are each well over 1,500 lines, and `spec.rs`,
  `grader.rs` and `llm.rs` over 1,300, with their unit tests inline.
