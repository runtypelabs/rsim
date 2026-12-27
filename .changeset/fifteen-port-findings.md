---
rsim: patch
---

Fix 15 bugs found while checking rsim against a second implementation.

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
