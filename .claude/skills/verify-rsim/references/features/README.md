# Verification feature map

Use [launch and doctor](../../SKILL.md) first. From the checkout root,
`scripts/control_rsim.py all --json` drives both seeded examples and both
report rebuilds. Require a new run ID per fixture, two uncached trials per
case, graded episodes and matching persisted outputs.

Inspect the phase totals in each `report.json`. Expect `grading_ms` and
`tool_exec_ms` in both examples, `agent_llm_ms` only for showcase and no
`simulator_ms` for these scripted users. Zero is valid for a short measured
phase. An omitted field means no samples; don't add overlapping durations
to estimate wall time.

`all` also checks the [release layers](report.md#release-layers): what was
observed, that no scheduled pair is reported missing, that no decision was
requested, and that one source carries neither an interval nor an approval. It also checks the
[evaluation scope](report.md#evaluation-scope): every episode and pair in
these fixtures is end to end, and every `tool_calls[]` entry in `episodes.jsonl`
carries a zero-based integer `turn` (legacy saved records without `turn` default to `0`).

- [Compare refund agents](showcase.md)
- [Dispatch issue tools](dispatch.md)
- [Rebuild static reports](report.md)

Run `scripts/replay_benchmark.py offline --json` separately for the
[replay fidelity benchmark](../../../../../examples/replay-benchmark/VERIFY.md).
The controller checks that zero-prefix cost matches full execution and each
alternative charges baseline acquisition once. Require `controls_ok: true`,
including both planted controls when running the full grid. On a fork process
failure, check `commands.jsonl` for `stderr_reason`, not raw stderr. The
loopback tests for the separate live path require positive prompt and
completion counts on every reply; missing usage aborts the benchmark and
cache counts are unavailable (`null`) even on success.

Separately, run `RSIM_OFFLINE=1 RSIM_PRICING_SOURCE=none scripts/control_rsim.py lessons --json`
for the [worked examples](../../../../../docs/evaluation-design.md). Expect
`ok: true`, including the intentional nonzero exits. Check `calendar/episodes.jsonl`
for B moving only under `series` and `global` (critical failure); both turn-1 forks keep
B unchanged. Both `refund` replies pass before `regrade.stdout` identifies
only `substring` as a new critical failure. Compare the [release table](../../../../../docs/statistical-methods.md)
with each generated spec, `run.json.log` and `report.json`. The 20 missing
pairs are ungraded on both arms. These mocks do not establish model quality.

`lessons` also checks [screening and confirmation](../../../../../docs/cost-optimization.md#screen-20-prompts-confirm-three).
Inspect `screen-confirm/attempt-*/result.json`: finalists a/b/c, 126 screen calls,
one incremental fork call, 96 confirmation calls and `approved`. Check 48 fresh
end-to-end episodes in `confirm/report.json`. Each lesson starts with its own
`history.path`, `existed: false`, zero prior claims and no prior confirmations.
Run `python3 -B -m unittest discover
-s scripts -p screen_confirm_test.py` after the build for the exposure race,
family threshold, refusal and partial-work controls. Each test uses isolated history.

The statistical decisions have their own offline suite, described in
[docs/statistical-validation.md](../../../../../docs/statistical-validation.md).
`all` checks that `rsim calibrate --help` offers `--suite` and `--out`. Run
`cargo nextest run -p rsim-core -E 'test(/calibration::/)'` for the exact and
fast tiers and `cargo nextest run -p rsim -E 'test(/statistical_validation::/)'`
for the CLI. Expect `rsim calibrate --suite fast --out <dir>` to exit 0, write
`validation.json` and `validation.md`, report every negative control as
caught and reproduce the same numbers for the same `--seed`. A failed check is
a finding; never widen a bound to pass it.

The hosted runner has a separate loopback-only contract test:
`cargo test --locked -p rsim-runner hosted_turn_tests`. The [library fixture](../../../../../crates/rsim-runner/src/serve/hosted_turns.json)
checks two turns, a recorded answer followed by a missing recording, three model
calls and a total target cost of $0.0035. The second turn must not be graded or
retried. Also check a disabled capability, a mismatched receipt, cancellation,
deadline expiry and an unpriced model. The same command covers the optional
`frozen-user/v1` policy. Check that a generated opening, a rejected reply,
its correction and two goal checks count as five user operations but only two
target turns. A malformed opening twice produces zero target turns, no target
charge and no score. The fixture does not need a live binding.

For a hosted refusal before dispatch, check that the other active trial still
delivers its result before the terminal error. A missing receipt without the
explicit refusal marker must still stop the run immediately.

Run `cargo test --locked -p rsim-core -p rsim-runner attempt_episode_cache`
to exercise attempt-local storage, including rejected unmetered combinations,
a full database and two attempts on one warm server. Both attempts must report
fresh work and independent charges with no persistent episode database.

Run `cargo test --locked -p rsim-runner requested_order` for the optional
scenario-first and variant-first queues. With width one, compare the ordered
budget requests, turn requests and results with all eight cells or the
selected subset. Duplicate order settings must fail before a callback.

For `target-turns/stub-grading-v1`, run `cargo test --locked -p rsim-runner
stub_policy`. Verify that only an opted-in scenario grades an entirely
stubbed dialogue, retains the stub flag and can still fail its state check.
A text-only policy makes no state request. An extra or missing capability
must not contact the target. Neither ordinary example exports this policy.

For `target-turns/state-v1`, the loopback host answers in reverse order. Verify
the score still shows counts `[2, 4]`. Mocked writes omit only state checks;
unreadable state blocks all grading. Run `cargo test --locked -p rsim-core
unreadable_state` to check that even a judge listed first incurs no call.

For `target-turns/process-v1`, `hosted_turn_tests::process` checks that a
visible tool can satisfy a required call by alias, while the alias and budget
refusal ordinals stay out of the stream. A missing or invalid frame must stop
the run without a second target call.

For `target-turns/names-v1`, `hosted_turn_tests::names` checks direct names,
per-call alias identity, ordered matches, and uncertain upper bounds. Verify
that neither alias claims nor alternate names appear in the stream.

For `target-turns/budget-v1`, run `cargo test --locked -p rsim-runner hosted_turn_tests::budget`
and `cargo test --locked -p rsim-runner generated_opening_is_inside`. Reject a
stale or oversized grant before starting a turn. Confirm simulator and
target calls consume the same per-episode allowance.

For `target-turns/grading-evidence-v1`, `hosted_turn_tests::grading` covers
first-reply failures, completed mixed replays and rejected evidence frames.
Run `cargo test --locked -p rsim-core bound_citations` to check message
indices against trace counts and the no-trace regrade case.

For `frozen-grading/text-v1`, `hosted_turn_tests::grading` verifies explicit
negotiation and unchanged transcripts. Run `cargo test --locked -p rsim-core
frozen_grading::text` for deep JSON, surrogate units and line separators.

For `target-turns/observations-v1`, run `cargo test --locked -p rsim-runner
hosted_turn_tests::observations`. Verify negotiation before dispatch, ordered
steps across turns, missing and extra observations, and unchanged transcripts.

For `target-turns/safety-v1`, run `cargo test --locked -p rsim-runner
hosted_turn_tests::safety`. Verify one final read, missing delivery before
first-reply failure, stubbed actions, rejected receipts, and no extra fields
in the result.

For [hosted model operations](../../../../../crates/rsim-runner/README.md#hosted-model-operations),
run `cargo test --locked -p rsim-runner inference_operation_identity` and
`cargo test --locked -p rsim-core --lib inference::`. Loopback fixtures cover
per-operation IDs, scoped budget refusals, exact costs and unresolved outcomes.
Never use live credentials for these checks.

For selective replay and dialogue regrading, run
`cargo test --locked -p rsim-runner repair_tests`. Verify that trial
indices survive selection, a regrade never runs the target and unselected
cells are absent rather than pruned. Reject duplicate selections and
incomplete dialogue before running a cell.

For a separate authorized run, see [real inference and benchmarks](live.md).
The offline journeys do not prove live providers, hosted execution, interactive
browser layout, or correctness of arbitrary external commands.

Separately, `cargo test --locked -p rsim-runner` checks the
[hosted stream protocol](../../../../../crates/rsim-runner/README.md) offline.
Use `cargo test --locked -p rsim-runner serve::tests::settled` for
incremental cost receipts. A carried or fully cached result adds nothing
to the run total. A regrade adds only its new grading cost. Repeated
identical rubric inputs can share one successful result in a run, never
across isolated runs. `cargo test --locked -p rsim-core --lib judge::run_cache`
uses a local fixture to check single charging and unresolved outcomes.

Expect bound identities at both stream edges, attempt-specific cancellation,
replay refusal and a compact halving report with eight planned episodes,
six completed and two pruned. With progress enabled, expect six distinct
starts matching the completed episodes, not eight. Legacy streams send no
progress updates. An unread response must pause delivery and
release the active run on disconnect. Run
`cargo test --locked -p rsim-core --test compact_stream` to check report
evidence, cache hits, carried guard counts and replay snapshots against
the synthetic refund fixture. This does not exercise a deployed service.

Use `cargo test --locked -p rsim-runner bounded:: -- --nocapture` to inspect
the serialized sizes of synthetic 48,000- and 50,000-cell reports. Each
fixture expands a single mock report, not a timed workload. The original
compact frame exceeds 16 MiB; the opt-in bounded receipt stays under 8 KiB
for these fixtures. The maximum escaped identifier check uses a separate
64-variant run and checks the 1 MiB terminal limit.

The bounded and original compact modes must agree on the early-stop
fixture: 27 delivered episodes, including three ungraded, and nine pruned.
The eliminated variant reports nine actual skipped episodes, a search-only
cluster score covering eight independent sources, and no savings
estimate. It must not claim anytime validity. Run
`cargo nextest run -p rsim-core -E 'test(pruning_)'` for few-source,
correlated-null, look scaling and cluster-mean checks, and
`cargo nextest run -p rsim -E 'test(/scheduler_regressions::/) or test(/paired_report::/)'`
for final-wave, actual-skip, adaptive-selection and saved-diff isolation.
The same suites check fixed retries with 20 hits, generation regrades and
prefix reuse, and require search-to-full cache misses.
The bounded receipt includes `finalization_ms` within `wall_ms`. Use
`cargo test --locked -p rsim-core --test compact_stream` to check bounded
fresh and cached tallies without building the discarded analytical rows.

For [frozen checks](../../../../../examples/frozen-grading.md), also run
`cargo test --locked -p rsim-core -p rsim-runner frozen_grading`. The synthetic
gateway checks the requested models, usage, evidence and retry token; the
runner checks capability refusal and an ordered, non-gating failure. These
tests do not send requests to a model provider. Run
`cargo test --locked -p rsim-runner frozen_judge_grant` to check rejection of
missing, shared and wrong-run grants before a target turn. Both ordinary
controller journeys must omit frozen grade data.

Use `cargo test --locked -p rsim-runner deferred` for the optional
[within-pair order](../../../../../crates/rsim-runner/README.md#selecting-fresh-cells).
Expect the same selected coordinates and total cost as the control.
With one slot, cancelling a pending companion must not request a budget
for the deferred member.

Use `cargo test --locked -p rsim-core a_recorded_reply` and
`cargo test --locked -p rsim-runner replay_reply_commitments` to verify
a reply comparison without sending the recorded answer. Require the
matching run and seed, the negotiated capability, and no captured
responses. A different normalized reply must not count as an exact match.
Use `cargo test --locked -p rsim local_replay_refuses` to verify that local
replay rejects commitments for both inline recordings and seed files.

Run `cargo test --locked -p rsim-runner private_replay` for committed
branching: no stored assistant replies, no follow-up before validated
alignment, and one transition from recorded to simulated messages. Compare
the threshold cases at 199 and 200 thousandths, question and negation
precedence, and recorded versus simulated turn counts.

Use `cargo test --locked -p rsim-core changed_replay_arguments` to verify
that a known argument mismatch requests a verdict unless the outcome policy
explicitly compares only the reply and the order of tools.

For sparse repairs, run `cargo test --locked -p rsim-runner repair_tests`
and `cargo test --locked -p rsim-core repair::bound_tests`. Verify that an
altered transcript, charge history or prior verdict fails before the
loopback gateway receives a request. Only unresolved checks use the new
receipt ID. Neither ordinary controller journey should report retained
verdicts or repair identities.

### Fork evidence

`all` forks showcase's first policy_checked trial after turn one. Inspect `showcase/fork.json`, `fork.json.log`, `fork.stdout` and `fork.stderr`. Expect `recorded_state`, parent episode ID, matching seed, mode `reproduce`, and prefix plus incremental cost equal to total equivalent cost. Fresh episodes must not have a `fork` report. `cargo test --locked -p rsim --test it episode_continuation` checks every boundary including zero and the end for scripted retries, writes, guard blocks, clock shifts, persona facts and a synthetic external target with concurrent loopback calls. External continuations are `resample` even when the explicit state matches. Tests cover cache and spend across all three native protocols, loopback parallel tool rounds, wire-only versus served guard history, live-provider limitations using local stubs, persona and judge cost scope, shared ledgers and legacy packs. A missing conversation checkpoint exits 2, not a successful fresh start.
