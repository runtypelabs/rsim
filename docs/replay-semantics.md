# Which parts of the episode were regenerated?

Start with the earliest action the change could affect. If it precedes the
point where you resume, replay can hide the very failure you want to detect.

* **Resume a conversation.** A [simpack](../crates/rsim-core/src/pack.rs)
  holds messages and world snapshots. In the [calendar forks](evaluation-design.md#3-what-partial-replay-skips),
  `--turn 1` restores the state after turn 0, then runs the confirmation.
  Compare `forked_episode.provenance` with `final_world_tables`: both forks
  start after A moved and B stayed at 9. That's useful for changing the
  confirmation. It cannot test whether `global` would also move B.
* **Run on a trace seed.** The agent chooses new actions, but recorded inputs
  can include the user turns and [tool answers](../crates/rsim-core/src/trace_replay.rs).
  Check `recorded_user_turns` and `recorded_tool_answers`. Don't assume a
  recorded answer describes the world after a different request.
* **Compare one action at a time.** [Step replay](../crates/rsim-core/src/step_replay.rs)
  starts from the history of each recorded model call, not the previous
  regenerated response. `step_agreement` measures drift. A match can repeat
  a mistake and a mismatch can correct one. Inspect validators separately.

## Check scope before combining results

[Provenance](../crates/rsim-core/src/scope.rs) distinguishes `recorded_state`
from `end_to_end`. A positive `fixed_prefix_turns` alone doesn't settle it:
[causal prefix reuse](cost-optimization.md) can preserve end-to-end scope.
`evaluated_turns` counts work by this version, not independent samples.

`observed.scope_pairs` uses the weaker scope in each comparable pair. Even
an incomplete pair with a recorded or unknown episode can withhold approval.
A conditional regression still matters. Reproduce it from turn 0 on fresh
scenarios to test reachability; don't use step agreement or a passing suffix
as a [release decision](statistical-methods.md).
