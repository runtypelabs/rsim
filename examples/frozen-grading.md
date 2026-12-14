# Frozen checks

A client can require `frozen-grading/v1` before running a scenario that must
preserve a particular set of checks and judge routes. Query `GET /health`
first. Send the capability in `requiredCapabilities` and put a
`frozen_grading` object on each applicable scenario instead of `assertions`.

```json
{
  "version": "frozen-grading/v1",
  "accepted_terminations": ["goal_met", "handoff"],
  "checks": [
    {"id": "reply", "rule": {"kind": "contains", "value": "delivered"}},
    {"id": "limits", "severity": "soft", "rule": {"kind": "limits", "max_turns": 3, "max_tokens": 2000}},
    {"id": "resolution", "rule": {
      "kind": "judge",
      "role": "goal",
      "routes": {
        "control": {"primary": "first", "retry": "backup"},
        "candidate": {"primary": "first", "retry": "backup"}
      },
      "per_call_limit_usd": 0.01
    }}
  ]
}
```

For model checks, also require `target-turns/v1`, `execution-contract/v1`,
`bound-stream/v1` and `inference-operation-id/v1`. The host supplies separate
run-scoped grants for the target and judge. Deterministic checks need only
the grading, execution contract and bound stream capabilities.
The host binds each check ID to its criterion and validates a single model
response per call. The policy contains neither credentials nor a callback URL.
The runner chooses the model and decides when to retry. These routes **do not**
mean that both models vote. To pin a model, set both names to that model.

- A valid verdict stops that check. An evidence lookup uses the primary
  again. A confirmed malformed answer or settled model failure uses the
  retry model. A second pair of attempts is possible only if the first
  pair produced no valid verdict; set `repeat_on_invalid` to `false` to
  stop after the first pair. Unknown outcomes are never retried.
- Set `role` to `criterion`, `goal`, `safety` or `outcome`. Only recorded
  outcomes accept `sample_rate` and `pass_on_equivalent`. The deterministic
  sample is shared by all variants of a seed. A selected exact reply
  with the same tool sequence needs no model call if all compared arguments
  match. Missing argument observations are not mismatches. Set
  `allow_changed_arguments: true` only for an outcome rule that explicitly
  compares the final reply and tool order rather than the arguments. This
  does not change tool matching, argument metrics or missing-recording checks.
- Deterministic checks run before judges. A soft miss lowers the score but
  does not decide the outcome. The termination contributes one check to the
  score and must pass. An unavailable gating grade is not a failed answer.
- Each score's `gradingReceipt` names its check, ordinal, severity, verdict,
  citations and settled attempts. The per-attempt usage already contributes
  to the episode totals; do not add it again. For a new execution, use fresh
  episodes without carried results, repairs or saved packs. The ordinary
  episode cache is bypassed in this mode.
- Judge calls need a compatible host. State checks require an additional
  [bound state reader](../crates/rsim-runner/README.md#bound-state-checks)
  and are not available on an unbound server.
- Hosted `must_call` and `no_repeat` checks require
  [bound process evidence](../crates/rsim-runner/README.md#bound-process-checks)
  to distinguish tool aliases and budget refusals.
- `calls` and `tool_order` use visible names. Recognizing alternative spellings
  requires [verified alternate tool names](../crates/rsim-runner/README.md#verified-alternate-tool-names).
- If a judge cites numbered trace steps rather than dialogue messages, use
  [bound grading evidence](../crates/rsim-runner/README.md#bound-grading-evidence).
  That policy can also fail an agent error before the first reply without
  invoking a judge.
- For JSON syntax checks or regular expressions prepared for UTF-16 units,
  see [bound text checks](../crates/rsim-runner/README.md#bound-text-checks).
- For meaningful reply selection, length, target latency, trace cost, completion,
  errors and ordered steps, see [bound turn observations](../crates/rsim-runner/README.md#bound-turn-observations).
- For an isolated safety gate using the host's final observations, see
  [bound safety checks](../crates/rsim-runner/README.md#bound-safety-checks).

Run `cargo test --locked -p rsim-core -p rsim-runner frozen_grading` to try
the offline cases, including the loopback judge and a streamed receipt.

### Repair a missing grade

For a hosted, dialogue-only regrade, set `action` to `regrade` and select the
original variant, scenario and trial in each entry of `repair.cells`. Send
the saved user and assistant messages, turn count and original termination:
`goal_met`, `gave_up`, `handoff`, `stalled`, `max_turns`, `deadline` or
`agent_error`. Include a closing user message if the user reached the goal
or gave up that way. It does not count as an extra target turn. A completed
replay needs the recording, not just dialogue. Assign a new, unique UUIDv4 `receiptId` to each
cell, distinct from the new stream attempt ID.

The cell's `frozen` object carries the original receipt's `binding` and
`facts` (tokens, elapsed milliseconds and cost), `spentUsd` for the entire
conversation including earlier grading, and `retained`, the settled model
receipts. Keep this history in trusted storage. The binding detects a changed
input; it is not an authentication mechanism. Do not retain failed attempts
or deterministic checks. The latter run again without model calls.

Use the same run ID, full frozen spec and remaining run budget. Require
`execution-contract/v1`, `bound-stream/v1`, `episode-repair/v1`,
`bound-regrade/v1`, `frozen-grading/v1` and `inference-operation-id/v1`.
The only credential is the run's inference grant. Do not request target
turns, a simulated user, state reads, caching, saved packs or carried cells.

At least one judge must still need a verdict. The remaining episode budget
accounts for prior spend. A repair emits only selected cells and charges
only for new work. Missing evidence, unsupported checks and stale receipts
reject the batch before any judge call.
