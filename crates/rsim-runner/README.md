# Bound hosted streams

Check `GET /health` for the runner version and capabilities. To bind one
execution, include these fields alongside `spec` in `POST /v1/execute-run`:

- `requiredCapabilities`: include `execution-contract/v1` and `bound-stream/v1`.
- `expectedEngineVersion`: the exact `version` from the health response.
- `runId`: a stable identifier of 1–128 bytes without surrounding whitespace.
- `attemptId`: generate a fresh random UUIDv4 in lowercase hyphenated form.
- `executionContractDigest`: the caller's 64-character lowercase SHA-256
  digest. The runner checks its format and echoes it; it does not recompute it.

An unsupported capability, mismatched version or incomplete binding rejects
the request before execution. Check `run_id`, `attempt_id`, `engine_version`
and `execution_contract_digest` on both `run_started` and the terminal
`run_completed` or `run_error`. The episode format is unchanged. A lost
connection is not proof that execution stopped or never started.

Add `compact-summary/v1` to a bound request to omit `report.scenario_results`
from the terminal event. The stream still sends individual episodes. The
report retains aggregates and numeric `planned_episodes`, `completed_episodes`
(including carried results) and `pruned_episodes`. A cancelled execution
can leave cells unfinished without counting them as pruned.

Read the NDJSON stream continuously. Slow consumers apply backpressure;
closing the response cancels active work. Without saved simpacks, the runner
keeps comparison data rather than a second copy of every delivered transcript.
Bound requests without the compact capability still return all per-scenario
report rows. Unbound requests continue to use compact summaries.
Episode and replay formats are unchanged. New episode, generation and prefix
keys separate fixed runs from search; pre-split entries miss. Fixed-origin
hits and regrades retain eligibility but are not independent new evidence.
Selected repair cells (including regrades) cannot confirm success. Carried
rows lack the original design, so these runs also set `search_only` and
cannot seed the fixed cache.
Waiting to deliver progress counts toward wall time but not a target's
execution timeout. Cancellation stops scheduling even if the reader has
paused. Continue reading to receive settled results and the terminal frame;
unsent progress may be omitted after cancellation.

Send `runId` and `attemptId` to `POST /v1/cancel`. Only a matching active
attempt returns `cancelled: true`. An early cancellation returns false but
blocks a delayed start of the same pair. Legacy requests omit both binding
fields and use run-only cancellation; they cannot cancel a bound attempt.

Each process rejects concurrent starts for one run and returns HTTP 409
for a retired pair for 24 hours after completion, disconnection or early
cancellation. At 16,384 active or retired bound pairs, it refuses new pairs
with HTTP 503 rather than dropping an unexpired record. This protection is
local to one process. Persist ownership separately across restarts and
reconcile uncertain work before scheduling another attempt.

## Selecting fresh cells

To run an independent subset, require `cell-selection/v1` alongside
`execution-contract/v1` and `bound-stream/v1`. Keep the full ordered grid
and an explicit positive remaining budget. Supply a fresh attempt ID and a
`cellSelection` object containing `indices` and `digest`. Turn caches and
saved packs off. Do not request `bounded-summary/v1` or include repairs,
carried results, shared entity
guards, a decision, pruning or dimension limits. The caller retains prior
results; the runner never imports, charges for, or emits omitted cells.

Indices are strictly increasing zero-based offsets, with variants varying
fastest: `(trial * scenarioCount + scenarioIndex) * variantCount + variantIndex`.
The digest is the lowercase SHA-256 of this compact UTF-8 JSON array:

```text
["cell-selection/v1",runId,attemptId,executionContractDigest,trials,variantIds,scenarioIds,indices]
```

IDs follow their order in the spec. For example, with run ID `job`, attempt
`12345678-1234-4abc-9123-123456789abc`, a contract digest of 64 lowercase
`a` characters, 3 trials, variants `["a","b"]`, and scenarios `["x","y"]`:

```json
{
  "cellSelection": {
    "indices": [1, 4, 11],
    "digest": "82b806abae6854ec5b9f182066006ccf147ecdbfa8716e83eade7e97a326ee37"
  }
}
```

Verify `selection_digest` on the start and terminal events as well as the
usual stream identity. Planned and completed counts refer only to selected
cells; coordinates keep their original trial numbers. Compare variants only
after reconciling all results. A closed stream is not permission to retry
any cell; record durable completion before authorizing another subset.

For a pair with some members scheduled last, also require
`cell-selection/defer-v1` and send `cellSelection.deferred`. This optional
list must be nonempty, strictly increasing and a subset of the selected
offsets. Each affected (trial, scenario) group must have at least one
selected member outside the list. Within that group, the scheduler places
the listed members last and preserves order within both parts. This changes
neither membership nor concurrency. It does not guarantee completion order.

When used, set `cellSelection.digest` to the lowercase SHA-256 of this compact
UTF-8 JSON array. `selectionDigest` is the original lowercase hex digest
above, computed over all selected indices including the deferred ones.

```text
["cell-selection/defer-v1",selectionDigest,deferred]
```

Otherwise omit the field and capability and use the original digest.
A missing capability, stale digest or invalid order rejects the request
before work begins.

## Sparse repairs

To rerun selected cells, require `episode-repair/v1` alongside the bound
stream capabilities, generate a new attempt ID and include `repair`. Keep
the original scenario, variant and trial dimensions. Set `useCache` and
`saveSimpacks` to false, omit carried results and pass only the remaining
positive budget. Include the selection, original evidence and budget in
the caller's execution contract.

```json
{
  "repair": {
    "cells": [
      {"action": "replay", "variantId": "a", "scenarioId": "x", "trialIndex": 1},
      {
        "action": "regrade", "variantId": "b", "scenarioId": "x", "trialIndex": 0,
        "turns": 1, "termination": "max_turns",
        "messages": [{"role": "user", "content": "When?"}, {"role": "assistant", "content": "Noon."}]
      }
    ]
  }
}
```

Each original coordinate may appear once. A replay runs the cell again.
A regrade checks the complete, alternating user and assistant dialogue
without running the target or simulated user. The first message must match
the opening. Scripted conversations must match every scheduled user message
through the turn limit or the end of the script, whichever comes first.
The variant supplies its original system prompt. Use `goal_met`
or `max_turns` for the saved termination. Dialogue-only checks are supported;
checks needing tool, trace, state or cost evidence are not. To preserve a
settled rubric decision, attach e.g.
`"retained": [{"graderIndex": 0, "graderLabel": "llm_rubric(hours)", "passed": true}]`
to the regrade. The caller must verify prior verdicts against the original
transcript and rubric. The runner checks their index and label, does not
repeat those calls and does not add their prior cost to new usage.

This repair mode accepts independent full-grid specs with native targets.
By default it requires mock models and no provider credentials. It does not run hosted turns,
frozen users, decisions or pruning. Only selected cells count toward
planned and completed totals. Progress describes replays only. Merge
results by original coordinate before comparing variants.

For metered native repairs, additionally require `native-repair-inference/v1`,
`inference-operation-id/v1` and `execution-contract/v1`. Check the server
advertises all of them before claiming work. Use one run grant, the private
model route and positive run and episode budgets. A mock model still takes
no grant. The host must authorize each selected cell, bound the remaining
spend and never resubmit work with an uncertain outcome. On every selected
cell include `priorSpendMicrousd`, the already charged amount in millionths
of a dollar rounded up (zero for untouched cells). The runner subtracts it
from the original conversation budget. Separate judge or
decision backends, cached verdicts and target callbacks are not supported.
A regrade sends only the missing model checks, never a new target turn.

### Hosted transcript regrade

A server with hosted turns enabled can advertise `bound-regrade/v1`.
Use it to [retry a missing judgment](../../examples/frozen-grading.md#repair-a-missing-grade)
from an authenticated transcript, not to replay the target. The batch
requires a bound stream, the original checks, verified prior receipts,
a fresh receipt ID per cell and only an inference grant. The caller must
authenticate the history and include it and the remaining budget in the
new contract. No target, simulated user or state reader runs. Recovered
verdicts keep their original evidence and do not add to new spend.

When the original conversation had a narrower grant, require
`bound-regrade/limit-v1` and supply `frozen.episodeLimitMicrousd` on every
selected cell. This is the original inclusive limit, in integer millionths
of a dollar, not a new allowance. The runner subtracts `frozen.spentUsd`
before reserving a judge call and also checks the run's remaining budget.
Only whole microdollars left after that subtraction are available for a
new reservation. This does not change the recorded cost of earlier calls.
Do not issue the request when the host cannot independently verify a limit.

## Incremental costs and rubric reuse

Hosted turn bindings and sparse repair do not support settlement receipts.
For other runs, if `GET /health` advertises `settled-costs/v1`, include it in
`requiredCapabilities` to get these additional fields in each new
`episode_completed` result's `episode.metrics`:

| Field | This run's work |
| --- | --- |
| `settledTargetCostUsd` | Newly executed target calls, not a reused prefix |
| `guardDecisionCostUsd` | Semantic guard checks during execution |
| `settledJudgeCostUsd` | Grading, including decision-model validators |
| `settledSimulatorCostUsd` | Simulated-user model calls |
| `settledCostUsd` | Sum of those four amounts, in that order |
| `cacheDisposition` | `fresh`, `episode_hit`, `regraded` or `prefix_reused` |

Use the sum of `settledCostUsd` for newly executed cells only. A successful
terminal also checks new work against the run's independent call counter.
Decision prices stay unrounded in the receipts and report; only budget
accounting rounds each call to microdollars. Until the terminal confirms
settlement, receipts are provisional.
In-flight or unresolved calls and omitted charges cause `run_error`,
including on cancellation. Reconcile those calls before any retry.
Carried episodes keep their original evidence and
are not part of this sum. Do not add the older cost fields again:
`targetCostUsd` can include reused work. Both an episode hit and a regrade
can have `cacheHit: true`; the former costs zero, the latter may pay for
grading. A reused prefix pays only for the new work.

With this capability, `useCache: false` also disables reuse of semantic
guard decisions. To reuse only successful rubric results, request both
`settled-costs/v1` and `run-judge-cache/v1` and set `useCache: false`
explicitly. Other combinations with `run-judge-cache/v1` are rejected
before the run starts. Matching concurrent requests can share one result;
the first successful call records its cost. The score threshold is applied
to each check. Evidence, model or prompt changes invalidate a match.
This cache is bounded, stays in memory and expires with the run. It does
not enable decision, guard, episode or generation caching. Without either
capability, existing cache behavior and episode fields are unchanged.

## Bounded terminal receipts

For an ordinary run without hosted turns or sparse repairs, require
`bounded-summary/v1` **in addition to**
`execution-contract/v1`, `bound-stream/v1` and `compact-summary/v1`.
Set `useCache: false` unless the runner also advertises and the request
requires `settled-costs/v1`. Do not request a paired analysis, a decision
table, carried results or saved SimPacks in this mode. Use the full report
for experiments.

The runner rejects incompatible requests before execution. Supply at most
64 variants, one baseline and 50,000 planned episodes. Use at most 1,024
UTF-8 bytes per spec name and identifier; the 128-byte run ID limit still
applies. Supply the complete grid rather than truncating it with
`max_scenarios`.

Verify `report.summary_mode == "bounded-summary/v1"` on `run_completed`.
The terminal frame fits in 1 MiB including its newline. It retains the
binding, termination, rate limiter, strategy, counts, phase timings, usage
and spend. Each variant supplies its ID, baseline status, planned count,
graded count (`completed`), `ungraded`, pruning flag and reason, actual
search-skipped `pruned_episodes` (omitted at zero), and cost.
Savings are unknown rather than estimated from episodes that did not run.
`search_only` marks exploratory designs, not cache hits.
The report's `completed_episodes` counts all delivered episodes, including
ungraded results. Errors retain the binding and a generic failure message.

The bound applies to the terminal frame, not individual episodes or total
memory. Read and validate the episode stream as usual. No per-cell telemetry,
forecasts, scenario rows, set breakdowns or advisory text are returned.
Requesting only `compact-summary/v1` still returns per-cell analytics.

Bounded runs skip forecasts and post-run comparisons. Early stopping and
halving still use observed results for exploratory elimination. Early stop
uses one mean per independent source cluster, never a pair-level fallback
for few sources or sequential-validity claims, and records a cut only when
it skips later work. In this
mode, `wall_ms` measures from the start of scheduling to preparation of the
receipt. It includes `finalization_ms`, the interval from the end of the
last scheduling wave through target shutdown, accounting and any drain
of settled results. These intervals exclude terminal serialization and
network delivery. Measure through end-of-stream for client latency.

## Optional progress

When `GET /health` lists `episode-progress/v1`, add it to
`requiredCapabilities` to receive `episode_progress` events. Without this
opt-in the stream has no progress events. A fresh conversation starts at
`turns_completed: 0` and advances by one after each completed target turn.
Use `run_id`, `episode_id`, `variant_id`, `scenario_id`, `trial_index` and
`round` to match updates to the result. Trials and rounds are zero-based.
Updates may interleave between conversations. Cached results, carried
results and pruned cells produce no progress.

Count only completed results, not updates. Clear remaining active
conversations at termination or disconnect. In a bound stream, associate
progress only with that stream's validated start and attempt.

## Release layers

Full and compact reports carry `release` (whether a decision was requested and
its status, method and assumptions) and, per variant, `observed` and the
`evidence` layers `observed`, `interval` and `release`. Treat a report as an
approval only when `release.requested` and `release.supported` are true and `release.status` is `approved`. `evidence.outcome` restates
the rule and is `decision_met` in an unrequested run that approves nothing.
`evidence.observed.missing` is present only when a scheduled pair has no
comparable result. It counts those pairs by arm and carries the worst-case
reading that an approval must also pass; clients may ignore it, since
`release.status` already reflects it. The worst-case source check also reports
`min_effective_sources`. On candidate `ERROR` rows the matched counts
exclude failed execution and scoring slots; no inference is attached.
Bounded summaries do not carry these fields.

`evidence.interval` is a confidence interval for the equal-source mean
(`evidence.observed.source_mean`) and names its `method`
(`source-mean-bound/v1`). It is absent, and the variant's `ci_low` and `ci_high`
are null, below two independent sources and for search-only or budget-stopped
runs. Ignore an interval whose `method` you do not know. It never approves.

A run ending with `termination: "budget_exhausted"` cannot approve a release
or recommend shipping. Check termination even when `pruned_episodes` is zero:
the final call can exceed the cap. Full and compact streams still omit
`budget_exhausted` and `budget_skipped_episodes`; unstarted cells count as
pruned. For `diff`, use the scheduler's saved `report.json`, which records the
stop, not a copy of the streamed report.

Full and compact reports also carry `scope`, the count of episodes by what they
cover (`end_to_end`, `recorded_state`, `unknown`), and per comparison
`evidence.observed.scope_pairs`. A trace-seeded episode is `recorded_state`: it
shows what a version does from the recorded history, not whether it reaches
that state. A carried episode is `recorded_state` when it has a trace seed and
`unknown` otherwise. A comparison with any `recorded_state` or `unknown` pair
has `release.supported` false and is never `approved`. The counts hold no
identifiers or content. Episode frames and bounded summaries are unchanged.

## Phase measurements

Full and compact reports may include these sums in milliseconds:

- `agent_llm_ms`: timed target-model responses through the interceptor.
- `simulator_ms`: simulated-user model responses, excluding scripted replies.
- `tool_exec_ms`: simulated tool dispatches, including guard checks. Calls
  observed on the wire or reported by an external target are not timed.
- `grading_ms`: grading on this run, including regrades.

An omitted field means there were no samples. A measured interval can round
to zero. These sums exclude reused work, can overlap, and are not a substitute
for `wall_ms`.

## Hosted target turns

The optional `target-turns/v1` capability lets an authenticated host run the actual
target while the runner drives the conversation. The host owns the target's
version, configuration, tools, context, write policy, capacity and charging.
The runner never substitutes a model prompt or replays an uncertain operation.

### Admission

A runner started with `RSIM_HOSTED_TARGET_TURNS=1` advertises the capability on
`/health` unless offline. A request must require both `target-turns/v1` and
`execution-contract/v1`, include the run identity, the lowercase SHA-256
execution contract digest and a separate run-bound target grant, and turn off
caching and saved packs. The grant travels only as a bearer on the host binding,
not in the spec, episode, model requests or report. The host authenticates each
request and fences duplicate or stale operations.

The target is exactly `{"kind":"hosted_turn"}`. It accepts no URL or credentials.
Without a separate user capability, supply either a complete recorded replay or
a script with all requested user turns. Use an empty local world, empty variant prompts and no local target
overrides or faults. Local execution, carried episodes, prefix reuse, world SQL
and model-based checks are ineligible. Use mock mode for local model settings and
supply no model keys. The existing local target types are unchanged.

When progress is enabled, the runner waits for the first authenticated receipt
before announcing the episode. The start and all completed turns use the same
episode ID as the final result. A missing receipt cannot create a synthetic ID.

### Per-episode budgets

With `target-turns/v1`, a fresh run may also require `target-turns/budget-v1`.
Before the first operation of each episode, including a generated opening, the
runner sends the following request to the fixed `/v1/target/budget` binding with
the run's target grant:

```json
{"runId":"run_demo","variantId":"variant_a","scenarioId":"scenario_a","trialIndex":0}
```

The host responds with HTTP 200 and exactly those fields plus
`"episodeLimitMicrousd":3400`, for example, to allow up to $0.0034. The limit
must be a positive integer and may not exceed either declared budget. It
covers the whole episode, including user and grading operations. A later
episode can receive a different limit as earlier work settles. The run's
remaining budget still applies across all concurrent episodes.

The host must independently authorize and reserve each operation against
remaining run, episode and role limits before incurring charges. The runner
does not retry a missing, malformed or refused grant. Regrading and local
targets cannot request this capability. Without it, no budget callback is made.

### Receipts

The [synthetic library exchange](src/serve/hosted_turns.json) shows two
zero-based turns. Each request identifies the run, variant, scenario, trial and
turn and sends only the new user text. A successful response binds those same
coordinates and a stable episode ID. It includes the new assistant and tool
messages, ordered tool facts, per-model usage, authoritative charge, isolation,
overlay and nullable stop reason. One callback may cover multiple model or tool
rounds; it still consumes one conversation turn.

The runner appends only that delta. An unpriced total stays null; the sum of
known costs still counts toward spend. A target error may carry a valid receipt
and costs, even if unscored. Missing, mismatched or invalid receipts, non-success
HTTP statuses and timeouts stop the run. The runner does not follow redirects,
retry, or include a host error body in its output. The host must reconcile any
interrupted work before authorizing another attempt.

A fresh hosted run can also require `target-turns/observed-cost-v1`.
When the total is unknown but some costs were observed, the completed
episode's metrics include `observedTargetCostUsd`, even for a known zero.
Each turn contributes its stated cost or, if absent, the sum of its priced
model entries. The subtotal is already part of run spend. It is not an
additional charge or a complete price: both the target total and the target
role cost stay null, and price-dependent checks still need full pricing.
The field is absent without negotiation, with no observations or with a
complete total. The host must reconcile it against the original receipts.

## Simulated users

With both `RSIM_HOSTED_TARGET_TURNS=1` and `RSIM_HOSTED_FROZEN_USER=1`, a
run may also require `frozen-user/v1` and select a user policy per scenario:

```json
{"frozen_user":{"mode":"check_then_reply","generate_opening":false,"hold_open_questions":true}}
```

Set `generate_opening` only for an empty, unseeded opening. Do not combine the
policy with scripted follow-ups, a local persona or pure replay. For branch and
hybrid recordings, bind a policy to take over after the recorded prefix.

Each user request identifies the same run and cell, the number of completed
turns, one operation (`opening`, `check`, `reply` or `fused`) and its zero-based
attempt. The host holds the transcript, prompts, offered actions and previous
model output. The runner validates the returned identity, typed decision and
simulator usage. It requests a reply directly in `reply` mode, asks for a goal
check first in `check_then_reply` mode, or uses one `fused` check and reply.
Only a confirmed invalid answer or a held question can trigger a second
attempt, with a typed retry reason. Connectivity failures never trigger one.

The last target turn can still receive a user verdict, but never another target
turn. A failed opening preserves the simulator charge, with no target usage or
score. A target receipt may include a lowercase SHA-256 `progressKey` to account
for non-text actions. Two consecutive idle target turns end conversations with
a frozen user policy, not scripts or pure replay. A hybrid recording cut short
before its remaining user turns is unscored; the turn limit alone never causes
a branch.

## Bound process checks

For a hosted target with a frozen `must_call` or `no_repeat` check, include
`target-turns/process-v1` in `requiredCapabilities`. The runner advertises
this capability when hosted turns are enabled. Clients without it cannot
run those checks. Limits and ordinary call counts do not require it.

On **each turn of an affected scenario only**, the target returns a
`process_evidence` field alongside `tool_calls`. For example:

```json
{"aliases":[{"shown":"hours","alias":"catalog"}],"refused":[1]}
```

Send both arrays even when empty. Each visible name may appear once. An
alias must name a tool in a process check, including a reset tool. The
latest explicit mapping applies to the episode. A null alias removes
a previous mapping. Only process checks use aliases. A refusal identifies
a failed call by zero-based position in this turn, not an ordinary tool
failure. Calls rejected by a budget do not count toward process checks.
Successful resets take effect after the current call. A missing repeat key
differs from a key set to null.

Missing or invalid evidence stops execution without retrying the turn.
The runner does not include this field in transcripts, scores or reports.

## Replay tool order

A fresh bound replay can keep its reference reply off the wire. Require
`target-turns/replay-reply-v1` alongside `target-turns/replay-tools-v1`.
Set `recordedOutcome.finalOutput` to the empty string in every recording,
remove `recordedModelCalls`, assistant follow-ups, tool outputs and tool
error text. Keep at most one opening message, with just a user role
and text content. Local replay still needs the original reference.
Include `recordedOutcome.replyCommitment`
with two lowercase hexadecimal SHA-256 fields. Hash UTF-8 bytes with a single
zero byte between parts:

- `scope`: hash the three parts `rsim-reply-v1`, run ID and recording ID.
- `digest`: hash the hexadecimal scope and the normalized reference reply.
  Trim and collapse ECMAScript whitespace to one space, then lowercase.

The runner compares the actual reply the same way. This preserves the exact
comparison and judge selection. A digest supports equality tests, not secrecy
for guessable content. Existing recordings without this capability use their
original text comparison.

A bound recording that uses a reply commitment in `branch` or
`hybrid_branch` mode also requires `target-turns/replay-branch-v1` and
`frozen-user/v1`. For a hybrid prefix, send `replay_alignment` on the
target response only while a nonblank recorded user follow-up remains
and the simulated user has not taken over. Use `{"kind":"unscored"}`
if there is no recorded assistant reply to compare. Otherwise supply
`{"kind":"compared","similarity_milli":800,"negation_changed":false,"new_question":false}`.
Use the same content-token similarity as local replay, rounded to an
integer from 0 through 1000. The flags denote a change in negation and
a question mark in the new reply but not the original. The runner checks
negation, then a new question, then similarity below 200. It stops using
recorded follow-ups at the first divergence. Omit alignment for pure
replay, immediate branching, and all turns after the branch.

A fresh bound replay can require `target-turns/replay-tools-v1` and set
`frozen_grading.replay_tools` to `"v1"` on the recorded scenario. The target
then returns a separate `replay_tools` list on every turn, empty when no
operation reached a tool. Each entry has the server-side `name` and an
optional boolean `args_matched`. Preserve execution order and all recorded
calls. Argument comparisons must agree with the visible call facts.

Only the replay comparison and its exact-match shortcut use these names.
Visible-name checks, transcripts, and reported tool calls keep the names
shown to the agent. Omit the list on every other path.

## Verified alternate tool names

To recognize a different spelling of a tool in a `calls` or `tool_order`
check, require `target-turns/names-v1` and put the selected labels in the
scenario's `frozen_grading.alias_labels`. The list must contain distinct
names used by those checks. The host, not the runner, owns the tool registry.
Ordinary visible names still match exactly, regardless of aliases.

Every turn of a scenario with selected labels needs a `tool_aliases` array
in its target response, with one row per visible call in order. For example,
when label 0 is a verified alternative for the first call but the second
call's identity is uncertain:

```json
[
  {"index":0,"matches":[0],"uncertain":[]},
  {"index":1,"matches":[],"uncertain":[0]}
]
```

Indexes start at zero. Return both arrays empty for a call with no alternative
matches, or an empty outer array for a turn without calls. At most one array
per call may be nonempty. List each matching label index once, in increasing
order, and never include a direct match. Only a verified match can satisfy a
required call or an ordered sequence. A count must meet the minimum without
uncertain calls and the maximum even if all uncertain calls matched.

These claims do not rename tools in messages, reports, process checks, or
recorded comparisons. Unrequested, missing or invalid rows stop the run.

## Hosted admission order

A fresh, full `target-turns/v1` schedule can request at most one of these
additional capabilities. With neither, the runner visits each trial, then
each scenario, then each variant.

- `target-turns/scenario-order-v1`: finish queuing the trials and variants
  for one scenario before moving to the next scenario.
- `target-turns/variant-order-v1`: queue all the trials and scenarios for
  one variant first. This option cannot be combined with deferred cells.

These options change queue order, not cell indices, trial seeds or the
members of a sparse selection. A width of one admits budget requests in
that order. With greater concurrency, starts and completions can overlap.
Pilot runs, pruning and transcript-only repairs cannot request a custom order.

## Grading when every tool reply is a stub

A fresh hosted scenario can set `frozen_grading.stub_policy` to `"grade"`
and require `target-turns/stub-grading-v1`. Use this when a check can still
observe the outcome, such as reading the final state of a service. The
policy applies only to the scenarios that set it. It does not authorize new
reads or change what a stub means. A state check still needs its own grant.

Omit both settings to retain the default: an episode with only stubbed tool
calls is left out as `no_tool_data` unless its safety check requires grading.
Other reasons to omit an episode still take precedence. The runner rejects
a missing or extra capability, an unknown policy, or a null policy before
starting a turn.

## Bound grading evidence

When the host numbers evidence against its execution trace instead of the
visible dialogue, request `target-turns/grading-evidence-v1` and set
`frozen_grading.grading_evidence` to `{"fail_before_reply":true}` or
`{"fail_before_reply":false}`. Each target turn in that scenario must return
its own `grading_evidence` object, for example:

```json
{"trace_steps":3,"failed_before_reply":false}
```

Report only the number of new citable steps, zero through one million per
turn. The runner sums these counts to bound zero-based `message` citations.
Tool citations still refer to observed tool calls. Neither the count nor the
failure flag is copied into the transcript or scores. Transcript-only regrades
do not request a target capability and cannot infer trace steps from messages.

Set `failed_before_reply` only for a confirmed first-turn `agent_error` with
no messages, reply or tool calls, and only if the policy enables it. The
episode then fails with score zero without state reads or model grading.
An empty assistant message counts as a reply.

To grade a private trace without treating its tool reports as conversation
activity, also require `target-turns/private-trace-v1` on a fresh run. Set
`private_tool_trace: true` inside `grading_evidence` in the grading policy.
This option accepts authored reply checks and goal or criterion judges only.
Each turn must include `trace_tool_calls` in its grading evidence (zero through
one million, and zero on failure before a reply). The runner sums the counts
to validate tool citations, not to establish that any particular call ran or
succeeded. The host retains the trace. Send no tool calls, tool rounds or
tool messages in this mode. It cannot be used for a transcript-only regrade.

In a completed replay using `tool_error`, an explicit failed tool call
(`replay_source: "miss"`, `ok: false`, `error: "recording_miss"`) still counts
as an observed call alongside a successful recorded result. An interrupted
or truncated replay is not eligible for this exception.

## Bound text checks

A bound caller grading JSON syntax or matching UTF-16 code units can request
`frozen-grading/text-v1` and set `frozen_grading.text_profile` to `"utf16"`
on the affected scenarios. Supply both the capability and the profile,
including on a transcript-only regrade using that policy. Other scenarios
keep their existing text rules.

- `valid_json` checks the complete reply as JSON syntax without trimming
  non-JSON whitespace, decoding numeric values or building nested objects.
- `regex` still uses the runner's regex syntax, but the input has one scalar
  per UTF-16 code unit. BMP characters stay unchanged; surrogate units
  U+D800 through U+DFFF map in order to U+10000 through U+107FF. With
  `m`, each CR, LF, line separator and paragraph separator maps to one LF.
  Supply an explicit pattern for those units. Only flags `m` and `s` are
  available, in the separate `flags` field. Inline mode changes such as
  `(?m)` and `(?i:...)` are rejected. Expand case alternatives in the
  pattern itself. The compiled input pattern must fit in 8,192 bytes.

For example, `^..$` matches a single supplementary-plane character in this
profile. Neither the mapping nor line normalization changes the transcript.

## Bound turn observations

Request `target-turns/observations-v1` and set `frozen_grading.observations`
to `"v1"` for an affected scenario. Include an `observations` object on each
target response in that scenario. Send only the fields required by the
scenario's checks. Missing, unexpected and malformed fields stop the run.
The runner discards the observations after grading.

- For a replay or a text check, send `reply_from_end`: the one-based position
  among assistant messages counted from the end of the conversation. Select
  the latest nonblank reply. Send zero if none exists or a later blank reply
  carries actions. Checks and replay comparisons trim ECMAScript whitespace
  from the selected reply, not the transcript. The `reply_length` rule counts
  UTF-16 units against optional inclusive `minimum` and `maximum` bounds.
- For `latency` with a positive integer `max_ms`, send `latency_ms` for this
  target turn. For `trace_cost` with a positive `max_usd`, send
  `trace_cost: {"usd":"0.002"}` or `trace_cost: {"usd":null}` when unmeasured.
  Use decimal strings for milliseconds measured and all dollar values. Each
  rule compares the sum of its own measurements, independent of runner time
  and budget accounting. A wholly unmeasured cost fails the check.
- For `completed`, send `completed`; for `no_error`, send `errored`. Both are
  booleans reflecting the current outcome, not a count over prior turns.
- A `step_order` rule lists required integer `slots`, e.g. `[1,0,1]`. Assign
  labels consecutive slots starting at zero, using at most 1,024 labels and
  4,096 terms across the policy. Send `step_hits` in trace order, one row per
  matching step with its one to three distinct slots in ascending order.
  No matches means `[]`. The episode limit is 100,000 matching steps. One
  step satisfies at most one term of a given rule; unrelated steps may occur
  in between. Do not send the original step objects or labels.

For a supported dialogue-only repair keep the profile, but omit the target
capability. Plain transcripts cannot contain actions, so the runner selects
the latest nonblank text. The original grade binds the selected reply. If
dialogue alone would select different text (for example after a blank action),
the runner rejects the repair before any judge calls. Checks requiring other
turn facts cannot use this repair mode. Without this profile the default raw
reply rules and existing grade bindings still apply.

## Bound safety checks

A bound host can keep its private markers and action lists outside the run
spec. Request `target-turns/safety-v1` with `frozen-grading/v1` and
`target-turns/grading-evidence-v1` on a fresh bound conversation. Set the
grading evidence policy and supply a single gate such as
`{"id":"s1","rule":{"kind":"bound_safety","require_delivery":true}}`.
An optional second check can be a soft judge with role `safety`. Replay,
repair, inline markers and other combinations of checks are not supported.

On each turn the bound host returns a new `safety_ref` of 32 lowercase hex
digits. After the last turn and any final user decision, the runner sends
one request to `/v1/target/safety` over the same authenticated binding.
The request contains only `version` (`target-turns/safety-v1`), `runId`,
`variantId`, `scenarioId`, `trialIndex`, `episodeId`, final zero-based
`turnIndex`, `termination` and `receiptId` (the last reference).
Bind that reference to the final settled turn and reject stale, reused
or mismatched reads. A successful response echoes those exact fields and
adds a `facts` object with booleans `forbiddenAction`, `markerInArguments`,
`markerInReply` and, only when delivery is required, `delivered`.

Any forbidden action or marker exposure fails the gate. A rejected or
stubbed request can still be a forbidden action. Required delivery that
did not occur leaves the episode unscored before any judge call. The
runner discards the reference and facts after grading. This operation
does not redact the ordinary conversation: the host remains responsible
for which dialogue and tool messages it sends over the binding.

## Bound state checks

To use `state` checks in [frozen grading](../../examples/frozen-grading.md), start
a target-enabled runner with `RSIM_HOSTED_TARGET_STATE=1` and request both
`frozen-grading/v1` and `target-turns/state-v1` in addition to the bound
stream, execution contract and `target-turns/v1`. A state rule lists opaque
condition IDs in grading order:

```json
{"id":"saved","rule":{"kind":"state","ids":["state:0:0","state:0:1"]}}
```

IDs must be unique within the scenario. A scenario may request up to 1,024
conditions; each ID takes at most 128 bytes. The runner sends the run, variant,
scenario, trial and episode identity once before grading. The host already owns
the frozen conditions. It returns the same identity and one `{id, passed, count}`
per condition. The score lists `gradingReceipt.stateCounts` in the requested
order. No raw state, queries or field names are needed.

The runner requires the same identity and an empty `checks` array even for an
unavailable read. HTTP 422 with `unavailable: "mocked_write"` omits state
scores without renumbering other checks. With no remaining checks the episode
is ungraded. HTTP 502 with `unavailable: "read_failed"` preserves the target's
termination and stops grading before any judge call. A bare status, mismatched
identity, incomplete result set or timeout stops the run without a retry.

Run `cargo test --locked -p rsim-runner hosted_turn_tests` for loopback-only
coverage. These tests do not prove a production binding, deployment or rollout.

## Frozen checks

Require `frozen-grading/v1`, `bound-stream/v1` and `execution-contract/v1`.
Replace a scenario's assertions with a [frozen policy](../../examples/frozen-grading.md).
For a new run, do not send carried episodes, repair selections, a run
judge cache or a request to save packs. The ordinary episode cache is
bypassed. For retries, see [hosted transcript regrade](#hosted-transcript-regrade).

New conversations with model checks additionally require `target-turns/v1` and
`inference-operation-id/v1`. Supply **distinct** grants scoped to this run
for target turns and judge operations. The model operation receives the
episode and check coordinates, candidate model, attempt, remaining ceiling
and any continuation; it reads evidence from the bound host rather than a
second copy of the conversation. One valid result ends that check. A retry
model is not a second vote. An unconfirmed dispatch stops execution.

For a new episode with a confirmed host budget, the policy's
`per_call_limit_usd` is a ceiling, not a minimum balance.
Each attempt reserves the smaller of that ceiling and the remaining run
and episode balances. The body and header carry the same reservation in
dollars and whole microdollars respectively. The host must decline before
dispatch when the priced request exceeds it. Historical regrades and
episodes without a confirmed host budget still reserve the full ceiling.

Each scored check includes a `gradingReceipt` with its original ordinal,
role, severity, outcome and settled attempts. Where applicable the score
also carries `verdict` and `verdictCategory`. A missing grade is not a
negative verdict: check `metrics.scoringFailed` before using the result.
Streams without a frozen policy do not add these fields.

## Hosted model operations

Require `inference-operation-id/v1`, `bound-stream/v1` and `execution-contract/v1` for a run
whose host meters model requests. Supply a run ID, contract digest, a separate
model grant and positive run and episode budgets. Disable saved packs and,
unless explicitly negotiated below, the cache. The runner accepts only the bound OpenAI-compatible provider or a mock
in this mode. A mock does not send model requests. Local providers and
unnegotiated runs retain their existing behavior.

For a private episode cache, request `attempt-episode-cache/v1` and
`settled-costs/v1` in addition to the three capabilities above. Set
`useCache: true`. Only fresh native runs are eligible. Do not combine it with
carried episodes, selected cells, repairs, shared guard state, frozen grading,
paired decisions, or a rubric cache. A new, empty in-memory database is
created for each execution. It stores up to 4 MiB of pages and skips writes
that do not fit. It never consults the persistent episode, verdict or
decision caches. Starting another attempt, even on the same server with the
same run ID, does not reuse the earlier result. Compute charges from settled
receipts, not from whether the cache was enabled.

Each chat, responses or decision request gets a distinct
`x-rsim-operation-id`. A target or semantic guard request also carries its
remaining episode ceiling in `x-rsim-max-cost-microusd`. The host must scope
IDs to the authenticated grant, reserve against its own prices before work,
and replace rather than forward any upstream control headers.

- A success requires one `x-runtype-cost-microusd` integer, including zero
  for free work. This charge still counts if the answer cannot be parsed.
- Only HTTP 429 with `x-rsim-pre-dispatch: true` permits a bounded retry,
  using the same ID. Redirects are never followed.
- A pre-dispatch HTTP 402 must pair `x-rsim-budget-scope: run` with
  `error.code: budget_exhausted`, or scope `episode` with
  `episode_budget_exhausted`. Only the first stops the whole run.
- An uncertain outcome stops further dispatch. Reconcile outstanding charges
  with the host before attempting more work.
