# Changelog

## Unreleased

## 0.10.0

### Features

- `report.json` now says which versions its result is true of. New optional fields: `engine_version` (the rsim version), `created_at` (RFC 3339 UTC) and `stamp`, which holds full SHA-256 digests of each arm's prompt and tool definitions, the checks and the scenarios, with the requested model, the model names the provider returned, and the judge model. Store the stamp with a result and compare it later to tell whether the result still applies. Episodes in `episodes.jsonl` gain an optional `resolved_models` list. Existing fields and older reports are unchanged.

  See https://github.com/runtypelabs/rsim/blob/main/docs/debugging-runs.md#tell-which-versions-a-result-is-true-of for the shape and how each digest is computed.

### Fixes

- Fix 15 bugs found while checking rsim against a second implementation.

  **Security**

  - Provider API keys are no longer sent to another host when a provider answers with a redirect. `rsim proxy` and direct model calls follow redirects within the same origin only, and report any other redirect as an error.
  - `rsim-runner` refuses a run of more than 1,000,000 episodes with status 400. A run too large to plan now ends with an error instead of stopping the process.

  **Runs**

  - Runs with more than about 128 concurrent episodes no longer fail on macOS with `MCP tools/list failed`.
  - A run can be cancelled while it is being planned.
  - Agent requests over 2 MB are accepted instead of refused with status 413.
  - An agent worker that dies during a turn is reported with its exit status, not as a failed request.
  - Malformed provider replies fail the call instead of panicking.

  **Results**

  - Judge verdicts are reused from disk for conversations with tool calls. The time a tool call took is no longer part of the cache key or the judge prompt.
  - Parallel tool calls from the built-in agent run and are recorded in the order the model listed them, so repeated runs agree. Model-judged guards on calls in one message now run one after another.
  - Two variant and scenario pairs with the same combined name each keep their simpack.
  - An `execute` tool with a `RETURNING` clause succeeds and returns its rows. Before, it reported an error after the write had happened.
  - World tables with a double quote in their name no longer break saved results.
  - The released `rsim` binary reads long decimal numbers exactly.
  - A proxy that saw no calls reports a spend of `0`, not `-0`.

  For contributors, `cargo xtask test` also passes when `RSIM_OFFLINE` is set.

## 0.9.7

### Fixes

- Give Claude judges 8,192 output tokens instead of 1,024. Models that think before they answer could use up the old limit on a long conversation, and the check then failed to score.

## 0.9.6

### Fixes

- When a host confirms that a conversation never started, finish the other active conversations before reporting the failure. Do not repeat the refused conversation.

## 0.9.5

### Fixes

- `rsim` and `rsim-runner` now raise their own open-file limit at startup, up to 65,536 or the system's hard limit. Before, runs at high concurrency failed on machines with a low default, such as 256 on macOS or 1,024 on many Linux systems.

## 0.9.4

### Fixes

- Large runs use much less memory. `rsim run` now writes each episode to disk as it finishes instead of holding every transcript until the end. If a run is killed, its finished episodes stay in `episodes.<run id>.partial.jsonl` in the output directory. A completed run writes the same files as before.

## 0.9.3

### Fixes

- Live runs start sooner. With `wave_cache_warming`, each variant's other episodes now start as soon as the model begins its first reply. Before, every variant waited for the first episodes to finish. rsim streams that one call upstream and returns the same complete reply to the agent. If a provider rejects the streamed request with HTTP 400 or 422, rsim sends it again without streaming. Agents whose model calls don't go through rsim still release the run when their first episode ends.

## 0.9.2

### Fixes

- Run trials concurrently in fixed-horizon runs. The `full` strategy no longer waits for every episode of one trial before starting the next, so runs with many trials and few scenarios now use the configured `concurrency`. Early stop, halving, pilot runs and shared entity guards still complete each trial first.

## 0.9.1

### Fixes

- Allow grading a new hosted episode when its remaining budget covers the request but not the largest possible prompt. Each attempt stays within both the run and episode limits. Regrading saved results is unchanged.

## 0.9.0

### Features

- Screen mock agent prompts offline, debug one recorded suffix, and confirm the finalists together on held-out cases with `scripts/screen_confirm.py`. Inspect separate work allowances and local exposure history.
- Reject unknown fields across `RunSpec` and nested spec tables (`[world]`, `[llm]`, `[target]`, `[[world.tools]]`, `[[variants]]`, `[variants.mutation]`, `[[variants.guards]]`, `[[scenarios]]`, `[[scenarios.assertions]]`, `[[scenarios.faults]]`, and `[decision_llm]`) so typos such as `schema` instead of `schema_sql` fail fast on load instead of being silently ignored.
- Wire `PricingArgs` (`--pricing-file`, `--pricing-source`, `--no-pricing-fetch`) into `rsim regrade`, surface missing decision-model pricing explicitly in `--plan` and receipts instead of a generic scoring failure, clarify `--plan` budget output as a configured cap rather than a spend estimate, and include failing child check labels on `all`/`any`/`not` combinators in regrade receipts.
- Scope cache keys to per-variant/scenario/judge model pricing and behavioral variant fields (so adding unrelated `[model_pricing]` entries or promoting a candidate to baseline reuses cached episodes), add bounded retries on transient upstream LLM timeouts/connection errors across OpenAI Chat, OpenAI Responses, and Anthropic Messages (skipped when hosted settlement requires strict single-attempt accounting), write partial `step-replay` reports on upstream errors and align truncated-reply exit codes with summary output, and clarify the `--plan` `spend unknown` message.

### Fixes

- Add TTY-aware semantic ANSI terminal colors to `rsim run`, `rsim fork`, `rsim diff`, and the pre-run `plan:` notice (respecting `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, and `TERM=dumb`, while keeping piped and `--json` output plain text).
- Fix `rsim diagnose` suggesting `tool_surface.exclude` instead of `tool_surface.hide_tools`, clarify `--turn` behavior in `fork --help` and `diagnose --help`, fix misleading single-variant and regressed `release decision: not requested` text and exit-code docs, allow prose before/after JSON in `llm_rubric` judge replies, and include `turn` on `tool_calls[]` entries in `episodes.jsonl`.
- Stop `rsim diff` planning advice from recommending hundreds of sources after a loss below the decision threshold (such as a one-trial loss under default `diff` or past `--margin`), and partition `rsim proxy` captures by message-prefix continuity and tool-surface/system-prompt compatibility so repeated trials become distinct trace seeds and auxiliary no-tools calls do not overwrite a tool-using conversation's final output.

## 0.8.0

- `rsim calibrate --suite fast|extended` runs a statistical validation suite against the production decision paths: exact enumeration of small designs, seeded Monte Carlo over 14 populations, negative controls that known-invalid procedures must fail, and usefulness checks that an always-abstaining rule fails. `--out DIR` writes `validation.json` (`rsim-statistical-validation/v1`) and `validation.md` with power, error and coverage tables. Exit 0 when every gating check passes, 1 otherwise. Without `--suite` the command and its JSON are unchanged, except as noted next. See [docs/statistical-validation.md](https://github.com/runtypelabs/rsim/blob/main/docs/statistical-validation.md).
- Rust source compatibility: additive `calibration::run_validation_suite`, `ValidationConfig`, `Tier`, `ValidationReport` and its parts, and `render_markdown`.
- `rsim calibrate` (smoke suite) no longer allows `alpha + 0.025` whatever the replications. `max_allowed_error` is now `alpha` plus three Monte Carlo standard errors, so the default 300 replications keep their limit and a run with more than 684 is held to a tighter one and can report `FAIL` (exit 1) where it passed before. `--margin` and `--alpha` are rejected with `--suite fast` or `--suite extended`, and `--out` without one.

### Features

- Use `scripts/replay_benchmark.py offline` to compare forked replays with full runs on six synthetic tasks. The benchmark reports which regressions replay misses and how much work it saves, including the cost of recording the original runs.

## 0.7.0

- Release binaries and installers include MIT and third-party Rust dependency notices.
- The paired pass-rate interval now covers the equal-source mean (`interval.method: "source-mean-bound/v1"`). It uses Hoeffding and product bounds over independent sources instead of the bootstrap and the 500-pair switch. `observed.source_mean` weights each source once; `difference` and `paired_delta` stay pair-weighted. `detectable_difference` gives the half-width, `trial_floor` its floor. JSON endpoints retain full precision.
- Below two sources or on adaptive, budget-stopped, unknown or inconsistent designs, new comparisons omit `interval`, set `ci_low`, `ci_high` and `paired.cluster_ci_*` to null and use −1/+1 for `bound_low`/`bound_high`. Old intervals are not read as confidence intervals. `BETTER`/`WORSE` follow the new direction range or the no-margin source sign test, so labels and label-only regression exits can change.
- `source-rule/v1` remains the only approver. The interval neither approves nor vetoes, including when results are missing. See README for assumptions and limits.
- Rust source compatibility: removed `stats::paired_cluster_bootstrap_alpha`, `stats::paired_cluster_bootstrap_by` and `trace_replay::ANALYTIC_CI_PAIR_THRESHOLD`. Use `stats::source_reading` and `SourceReading::interval`. `stats::verdict_label` now takes a source reading, alpha and the legacy-check flag. `evidence::ExploratoryInterval` became `evidence::ConfidenceInterval`.
- Runner protocol: reports carry the additive `observed.source_mean` and `interval.method` fields, and `ci_low`/`ci_high` may be null where no interval is supported.
- Episodes with snapshots add `execution_seed` and `shared_entity_guards`. Turns can carry `user_checkpoint` and `reported_model_calls`. Forked episodes add `fork` with mode (`reproduce`, `resample` or `counterfactual`), parent, seed, limitations, budget and separate prefix, incremental and equivalent costs. Older packs remain readable; unknown costs are null.
- **Changed exit:** `fork` exits 2 for a missing conversation or SQLite snapshot at the selected nonzero boundary instead of attempting a continuation with incomplete state.

- Every result names what it covers. Episodes, simpacks and `fork` output carry `provenance` (`scope`, a `source` with an id and content digest, fixed prefix and evaluated turns, recorded inputs); `report.json` has `scope` counts and `observed.scope_pairs`; `step-replay` reports `scope: "step_agreement"` and `sources`; `fork --json` adds `scope`. The scopes are `end_to_end`, `recorded_state`, `step_agreement` and `unknown`.
- **Changed exit:** a comparison whose pairs start from a recorded state (trace seeds) or have no recorded scope (older episodes without a trace seed or provenance) can no longer approve a release. With a requested decision, `run` and `diff` report `abstained` and exit 3 where they exited 0; the comparison is still reported and the advice is `CONFIRM_END_TO_END`. Regressions and failed critical checks still exit 1. `step-replay --margin` keeps its exit codes, but its `release` reading is `abstained`, never `approved`. Rebuilt HTML labels decisions saved without scope as historical rather than recommending release.
- Runner protocol: full and compact reports carry the new `scope` counts and `observed.scope_pairs`. Carried rows count as `recorded_state` with a trace seed and `unknown` otherwise; runs with carried rows were already search-only. Episode frames and bounded summaries are unchanged.
- The generation cache starts cold once so that cached episodes carry provenance. Planning and execution ignore generation, causal prefix and full episode entries missing provenance, including earlier prefix regrades. Valid fixed-run entries stay warm. No database deletion is needed.
- Runner protocol: a run budget stop now vetoes approval and shipping advice even with enough successful pairs. Hosted streams still signal the stop through `termination: "budget_exhausted"` and count skipped cells as pruned; no new fields. Persisted `report.json` records `budget_exhausted` for `diff`.
- With missing source metadata, `diff` now reports `blocked` for a regression (still exit 1), without claiming independent-source support. It still cannot approve.
- Comparisons are reported in four separate layers: `observed` counts, an `interval`, the `release` decision and advice. A release is approved only by a conservative rule over independent sources (`source-rule/v1`: a sign test to beat the baseline, a preselected binomial or mean-loss product bound against a margin). The heuristic interval no longer meets a decision, sets `SHIP_WINNER` or colours a report. Some comparisons that met a decision before now exit 3: partial gains, gains offset by harm, and flaky cases whose harm share is not below the margin. A regression indicated only by the old interval can likewise move from exit 1 to 3. `report.json`, `rsim diff --json` and step-replay evidence gain `observed`, `interval` and `release`; run reports gain `release` and per-variant `observed`. Existing fields, flags and exit codes keep their meaning. Exit 0 without a decision reports `release.status: "not_requested"`, not approval. A report saved by an earlier version renders no approval until it is compared again.
- Missing results can no longer help a candidate. A scheduled pair without a comparable result is counted in the new `observed.missing` block (`candidate_only`, `baseline_only`, `both`, `unlocated`, per arm `unscored` and `absent`), and the release rule is read again with each one taken as a loss wherever it could be one (`missing.worst_case`). Approval must hold even if only some results are restored. This replaces the 80% coverage threshold and the interval-based veto: a run with exactly 80 clean ties and 20 missing of 100 sources met a five-point margin before and now exits 3; one missing source in 100 still approves. A saved comparison without a known schedule cannot approve. Regressions, critical failures and errors are read as before. `observed.missing` is left out when every scheduled pair is comparable, so complete runs serialize as before. The terminal and the HTML page gain a `missing:` line and per-arm `unscored` / `not run` counts when there are any, and a withheld comparison now advises `RERUN_FULL_TO_CONFIRM` instead of `KEEP_BASELINE_AND_FORK_FAILURES`. Three entries of `release.assumptions` are reworded to say this.
- The worst-case reading bounds `min_effective_sources` from below and `approve_p` from above across partial restorations, so losing a result cannot hide an unsupported design or dilute harm with absent sources. With no shared scores `diff` reports optional top-level `missing` and `scheduled_pairs`. Selected cells do not imply a paired schedule. Saved arm error totals still count if log rows are missing. Candidate `ERROR` rows retain valid wins, losses, ties and distinct scenario counts, without a paired estimate or interval.
- Rust source compatibility: removed `evidence::apply_missingness_guard`; aggregate pair counts cannot bound a clustered design. Use run or saved comparison results for a release decision. Struct literals for `Observed` and `RunDiffSummary` need the new optional fields.
- Runner protocol: full and compact reports carry the same new `release` and `observed` fields, including the optional `observed.missing` block; bounded summaries are unchanged.
- Adaptive search and pilot runs are explicitly exploratory and cannot confirm a decision or recommend shipping, including through saved `diff`. Early stop now uses a look-adjusted cluster-mean search heuristic without pair-level fallback or anytime-valid claims, skips final-wave cut labels, and reports actual per-variant skipped episodes with unknown cost savings.
- Fixed retries retain decision eligibility on verified fixed cache hits, including transcript regrades and causal prefix reuse. Episode, generation and prefix caches start cold to separate fixed from exploratory work. `diff` reports `includes_reuse` separately from `search_only`. Unknown designs (including detached logs and legacy hits without provenance) cannot confirm success but still show regressions.

## 0.6.5

- Send short progress updates without waiting for an earlier message to be acknowledged.
- Hosted conversations can report observed costs separately when some turns have no price. The complete cost remains unknown.
- Judges can cite entries in a private tool trace without adding tool activity to the conversation. The host keeps the tool inputs and results.

## 0.6.4

- A native run can opt into a bounded in-memory episode cache that starts empty on every attempt. This does not change the local CLI cache or enable caching on existing hosted runs.

## 0.6.3

- Hosted runs can request scenario-first or variant-first scheduling to preserve the order in which conversations share the budget. The default remains trial-first.
- A hosted scenario can opt into grading when all tool calls returned stubs. For example, a check can still confirm the final state of a service. The tool records keep the stub markers. Existing scenarios and permissions do not change.

## 0.6.2

- Regrading a saved conversation now reserves only whole microdollars left after earlier charges, even when those charges include a fraction of a microdollar.
- A hosted replay can compare a reference answer without sending its original text. Branching replays can use per-turn alignment facts to decide when to switch to a simulated user. Ordinary local replay still uses the recorded reply.

## 0.6.1

- A hosted client can request `native-repair-inference/v1` to retry selected native episodes or missing grades with metered inference. Supply each selected cell's prior spend so both the remaining conversation and run budgets apply. Existing repair requests do not opt in.
- Verify fractional charges at their original settlement boundaries without changing the dollar amounts in reports. Retained grades do not add a second charge.
- A bound replay can request `target-turns/replay-tools-v1` to compare the recorded server operations without changing the tool names visible to an agent. This also preserves the exact-match shortcut when a tool has a different display name.

## 0.6.0

### Compatibility

- **Breaking:** The CLI no longer includes `judge-screen` or `judge-benchmark`. A budget-exhausted run now returns a nonzero exit status. Specify both variants when comparing multi-variant results.
- **Breaking:** Remove the ModelSocket backend, provider-specific Cloudflare AI, Vercel Gateway and Runtype decision backends, and the custom, shell, egress-leak and three CX assertion variants. Use mock or OpenAI-compatible decision providers. Review existing specs before upgrading; removed checks are not equivalent to a passing check.
- The optional local verification tools can discover inference engines and check tool calls. These checks do not run as part of a normal simulation.
- Hosted clients can request `cell-selection/defer-v1` to schedule selected companions first within a pair. The digest covers the order; omit the option to preserve the previous selection contract.

### Runner and reports

- With `target-turns/budget-v1`, a host can narrow each episode's spending limit before the first user or target operation. The declared run and episode ceilings still apply.

- Retry a missing judge verdict with `bound-regrade/v1`. A [hosted transcript regrade](examples/frozen-grading.md#repair-a-missing-grade) preserves settled judgments and counts only new charges. It does not repeat the conversation.

- Add `target-turns/state-v1` to verify bound side effects without passing queries or raw rows to the runner. A mocked write omits state scores, while a failed read prevents grading.

- Hosted `must_call` and `no_repeat` checks now require `target-turns/process-v1` to honor aliases and calls refused by a budget. Repeat keys distinguish missing values from null; a successful reset applies after the call.

- Add `target-turns/names-v1` for verified alternate tool spellings in call counts and ordered checks. Uncertain aliases cannot establish an exact count or prove a tool was absent.

- Add `target-turns/grading-evidence-v1` for grading against numbered trace steps. A confirmed failure before the first reply can skip all checks, and a completed replay can count a rejected tool request alongside a recorded answer.

- Bound conversations can opt into `frozen-grading/text-v1` to check JSON syntax without numeric conversion and match patterns against UTF-16 code units.

- Bound conversations can select the final meaningful reply and check its length, observed latency, trace cost, completion, errors and step order without copying private steps into reports.

- Bound safety checks can use a one-use receipt from the completed conversation. A missing required stimulus leaves the result unscored without calling a judge.

- Use [frozen checks](examples/frozen-grading.md) to keep an ordered set of checks and judge routes fixed across variants. The runner reports the verdict, evidence and settled attempts separately from the conversation.

- Negotiate `inference-operation-id/v1` to identify each hosted model operation, honor its reported charge and retry only confirmed pre-dispatch throttling. An unknown outcome must be reconciled before resuming.

- The episode cache now hits for an `http_endpoint` target with several headers and for variants with several tool aliases or description overrides. Their cache keys used to change from run to run, and saved packs now list these maps in sorted order.
- `diff` requires explicit selectors for multi-variant inputs and uses saved pilot and coverage safeguards. `report` rejects duplicate or stale canonical episodes.
- A CLI run that exhausts its budget no longer exits successfully. Reports distinguish skipped episodes from pruning and warn when successive halving cannot run. Fatal local episode-task failures save completed work separately.
- Live decision checks require pricing before dispatch instead of assuming $0.20 per million input tokens and free output. `RSIM_OFFLINE=0` permits live checks.
- Runner protocol: detailed reports include `carried_episodes` when nonzero and `scheduled_per_variant` for ordinary schedules. Throughput excludes carried work. `completed_episodes` and per-variant costs include it; run spend does not. Critical counts still cover new episodes only. No changes to bounded receipts or billing of carried episodes.

- Select individual trials for a mock replay or regrade retained dialogue with `episode-repair/v1`. Bound streams preserve the original coordinates and report only the selected work.
- Add `frozen-user/v1` to run generated openings, simulated replies and branching replays against a bound target. A final user verdict stops at the turn limit without repeating the target. User usage stays separate from target usage.

- Add the opt-in `target-turns/v1` runner capability for scripted and recorded conversations with a bound target. It preserves the target's tool facts, charges and stop reason. A missing or mismatched receipt stops the run instead of repeating a turn.
- Hosted clients can opt into [bound streams](crates/rsim-runner/README.md) to match starts, final results and cancellation to a specific attempt. Compact summaries keep aggregate and pruning counts without repeating scenario rows.
- Hosted clients can opt into `episode-progress/v1` via `requiredCapabilities`. A fresh episode emits `episode_progress` with its identifiers and `turns_completed` at start and after each turn. Cached, carried and pruned cells do not announce new turns. Other streams are unchanged.
- Run reports include optional sums of measured model, simulated-user, tool and grading times. Missing means no samples; zero can mean a measured interval shorter than one millisecond. Concurrent phases overlap.
- Hosted runs reject concurrent starts under the same run ID (409), invalid carried episode identities, incomplete execution contract bindings and file-based inputs (400). Supply traces and guards inline. Local CLI inputs are unchanged.
- Hosted clients can request `settled-costs/v1` to separate new charges from reused work, including paid regrades and semantic guard checks. With persistent reuse off, `run-judge-cache/v1` shares successful rubric results only within one run.
- Update the bundled SQLite to 3.54 (rusqlite 0.41), which fixes RUSTSEC-2026-0459.

## 0.5.1

- Add `judge-screen` to compare frozen grading policies against saved grades offline.
- Invoke simulated tools directly from external agents. Python and Node examples
  cover callbacks, mapped commands and a mixed-interface issue triage run.
- Verify offline runs and report regeneration with the standalone CLI verification skill.

## 0.5.0

First release from `runtypelabs/rsim`. Adds composable validators, decision models, the regrade cache, step-replay margin and validator support, and `diagnose`. Licensed MIT.
