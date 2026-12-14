# 05-tool-schema-ab: Will a better tool description fix wrong arguments?

> **Question:** "The agent keeps passing the wrong arguments. Will a better tool description or a different schema fix it?"

**You will learn:** how to A/B the tool definitions alone (same tasks, model and prompt) and count argument errors, retries, tokens and cost per variant, so you can see what a description change buys and what it costs.
**rsim features:** `[variants.tool_surface]` (`help_text_overrides`, `error_envelope_hint`), `[world]` SQL tools with trigger-based validation, `world_sql_equals`, `tool_called` with `args_contains`, `no_repeat_tool_call`, `rsim diagnose`
**Needs:** `AI_GATEWAY_API_KEY` · **Cost:** ~$0.26 · **Time:** ~7 to 10 min

## The situation

You run the room-booking assistant for Fernhill Commons. It has five tools: `find_rooms`, `list_bookings`, `book_room`, `move_booking` and `cancel_booking`. The tool definitions were generated from the booking API and say almost nothing ("Book a room."). The API is strict: `room` must be an id such as `HBR-204`, `start` must be `"YYYY-MM-DD HH:MM"`, `duration` is in minutes, `layout` must match the room's list exactly. When an argument is wrong it answers `invalid_argument` and nothing else. You have two fixes on the table: write proper descriptions, or keep the descriptions and make the errors tell the model how to fix the call. Transcripts show the agent flailing, but not which fix removes more errors or what each costs.

## Run it

```sh
cd examples/05-tool-schema-ab
export AI_GATEWAY_API_KEY=...            # Vercel AI Gateway key

rsim run suite.toml --plan --pricing-source none
rsim run suite.toml --pricing-source none

# Check that each variant's tool definitions reached the model (one line per variant).
jq -c '{variant_id, book_room: (.first_llm_request.tools[] | select(.function.name == "book_room") | .function.description[0:60])}' \
  .rsim-out/episodes.jsonl | sort -u

jq -rs -f metrics.jq .rsim-out/episodes.jsonl | column -t -s$'\t'
jq -rs -f errors.jq .rsim-out/episodes.jsonl | column -t

# Size of the tool definitions in one request, before and after.
for v in terse described; do
  rsim diagnose .rsim-out/packs/${v}_s01_saltmarsh_ushape_t0.simpack.json | grep -E '^diagnose|tool_schemas'
done
```

The run is 18 requests × 3 variants × 3 trials = 162 episodes on `openai/gpt-5-nano` and exits `0`. The wire check should print `Book a room.` for `terse` and `actionable_errors` and the long description for `described`; if two variants print the same text when they should differ, a tool name in the override is misspelled.

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

Abridged from [`expected/run.txt`](expected/run.txt):

```text
rsim room-booking-tool-schema-ab (run_a2285dc179) │ 162 episodes (0 cached, 0 pruned) │ 392.52s │ $0.2528
  VARIANT                  SCORED   UNSCORED      PASS    PASS^3        SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST
  Terse tools (baseline)    54/54     0 (0%)     24.1%      5.6%                          —          —       BASELINE  $0.1488
  Descriptive tool help     54/54     0 (0%)     88.9%     77.8%   +65% [97.5%: +21%,+100%]    35/0/19         BETTER  $0.0429
  Actionable error mess…    54/54     0 (0%)     51.9%     16.7%    +28% [97.5%: -9%,+100%]    20/5/29   NOT DETECTED  $0.0611
  ...
  advice: Review 'Descriptive tool help'. Advice alone is not release approval. ...
```

`metrics.jq` counts argument errors (tool results with `ok: false`; in this suite every one is the API rejecting an argument), and `errors.jq` says which argument was wrong ([`expected/metrics.txt`](expected/metrics.txt)):

```text
variant            passed  arg_errors  episodes_with_error  tool_calls/ep  input_tok/model_call  cost/ep
actionable_errors  28/54   43          41/54                3.7            424                   $0.00113
described          48/54   0           0/54                 3.1            651                   $0.0008
terse              13/54   225         40/54                6.9            489                   $0.00276

variant            room_not_an_id  start_format  duration_unit  layout_spelling  other
actionable_errors  35              3             24             5                0
described          0               0             0              0                0
terse              166             121           120            7                0
```

The `diagnose` loop prints `tool_schemas 329 tok` for `terse` and `621 tok` for `described` ([`expected/diagnose.txt`](expected/diagnose.txt)).

How to read it (numbers from the captured run; yours will differ):

- **Descriptive help removed all of the argument errors.** Because the agent stopped retrying, tool calls fell from about 7 to about 3 per request and cost per request fell to under a third. rsim labels it `BETTER`.
- **What the descriptions cost, two ways.** `rsim diagnose` estimates the tool definitions grew by about 290 tokens. The measured `input_tok/model_call` from the provider grew by about 160 (489 to 651), because the model also sent shorter conversations. The measured number is what you pay; use the estimate only to see where context goes.
- **Actionable errors removed most of the errors**, but nearly every episode still paid for one failed call first (`episodes_with_error` about the same as terse). Its real weakness is silent failure: `list_bookings` with a room name instead of an id returns an empty list, not an error, so no hint arrives. Every move and cancel trial failed on this variant, while the described variant passed most of them.
- The remaining failures on the described variant are mostly repeated identical lookups (`no_repeat_tool_call`), not arguments.

What you would do: ship the descriptions. Add actionable errors as well if you like, but not instead: they only help after a call has already failed, and only when the backend reports the mistake as an error.

The `Descriptive tool help` line reads `comparison only` and the run ends with `advice: Review ...`: the evidence is strong, but no release decision was requested, so rsim recommends a look rather than approving anything. `Actionable error messages` reads `insufficient evidence` and its `next:` line says how many scenarios to add. Pass `--margin` to ask for a decision.

Expect terse tools to fail most requests on `gpt-5-nano`, descriptions to bring argument errors to zero or near zero, and actionable errors to land in between. On a stronger model (change the three `model =` lines to `anthropic/claude-haiku-5.5`, already priced in the spec) expect the same direction with smaller gaps.

## How it works

**The backend is a `[world]` with SQLite triggers.** What each tool `mode` returns to the model is in the [World tools](../README.md#reading-rsim-output) table. The read tools here are `query_rows`; the write tools are `execute`, so a successful write returns only `{"ok": true, "rows_affected": 1}`. The triggers are the API's validation: when one raises, the model gets `{"ok": false, "tool": "book_room", "error": "tool execute error: invalid_argument"}`, a real failed call with an opaque message, and the outcome is real rows:

```toml
CREATE TRIGGER validate_booking BEFORE INSERT ON bookings
WHEN NOT EXISTS (SELECT 1 FROM rooms WHERE room_id = NEW.room)
  OR NEW.start NOT GLOB '[0-9][0-9][0-9][0-9]-[0-1][0-9]-[0-3][0-9] [0-2][0-9]:[0-5][0-9]'
  OR typeof(NEW.duration) != 'integer' OR NEW.duration % 15 != 0   -- more conditions in suite.toml
BEGIN SELECT RAISE(ABORT, 'invalid_argument'); END;
```

If your real tool validates and also returns data (a "create and return" or "quote" tool), use `mode = "query_one"` with `INSERT ... RETURNING`. The trigger still rejects bad arguments, and a good call returns the new row:

```toml
mode = "query_one"
sql = "INSERT INTO bookings (room, start, duration, layout, attendees) VALUES (:room, :start, :duration, :layout, :attendees) RETURNING booking_id, room, start"
```

**Variants change only the tool surface.** Same model, same `system_prompt`, same tools in `[world]`:

```toml
[[variants]]
id = "described"
# name, model and system_prompt as in suite.toml
[variants.tool_surface.help_text_overrides]
book_room = "Create a booking. room: room_id from find_rooms, e.g. \"HBR-204\" (not the room name). start: ..."

[[variants]]
id = "actionable_errors"
[variants.tool_surface]
error_envelope_hint = "The call was rejected because an argument is invalid. Check each one and retry: room must be a room_id ..."
```

`error_envelope_hint` adds a `recoveryHint` field to every failed tool result for that variant. It is one fixed string for all tools, which stands in for per-field error messages from your API. A misspelled tool name in `help_text_overrides` changes nothing and raises no error; the wire check catches it.

**Checks are deterministic.** Each request has a `world_sql_equals` on the final bookings (the outcome), a `tool_called` with `args_contains` for the exact call that should have been made, and `no_repeat_tool_call`. Argument errors are counted outside the pass/fail grade with `metrics.jq`, because a variant that errs and then recovers should pass but still be charged for the retries.

To read one failure, list its calls and what the tools answered, then its last reply and final rows:

```sh
jq 'select(.variant_id == "terse" and .scenario_id == "s01_saltmarsh_ushape" and .trial == 0)
  | {calls: [.tool_calls[] | {tool, args, ok, error}], reply: .final_messages[-1].content, bookings: .final_world_tables.bookings}' \
  .rsim-out/episodes.jsonl
```

## Adapt it to your agent

1. Copy your tools into `[[world.tools]]` in `suite.toml` with the descriptions you ship today, and seed the tables they read in `schema_sql` and `seed_sql`.
2. Put your API's validation rules into triggers (`RAISE(ABORT, '<your real error text>')`), so wrong arguments fail the way they do in production.
3. Write 15 to 40 requests in your users' words that exercise ids from lookups, dates, units and enums. Grade the final rows with `world_sql_equals`.
4. Write one variant per idea: `help_text_overrides` for descriptions, `error_envelope_hint` for error text. Set every variant's `model` and keep a `[model_pricing]` entry for it.
5. Run on the smallest model you would consider first; the differences are largest there.
6. `metrics.jq` needs no edit. In `errors.jq`, edit only the `checks` list: one `[column name, condition]` per argument rule, where the condition reads the rejected call's `args`. Each entry of `tool_calls` has `tool`, `args`, `ok`, `output` (what the model saw) and `error`.
7. Change the scenario id in the `rsim diagnose` loop to one of yours.

## Gotchas

- Avoid relative dates that people read two ways. "Next Tuesday" on a Monday produced both the 12th and the 19th; the two requests that used it now give the date.
- `tool_called` with `args_contains` also matches failed calls, so pair it with a state check.
- Set `max_identical_tool_repeats = 0` on the native target if you want a model stuck in a loop to be graded rather than ended with a `client_model_stall` error.
- `rsim diagnose` suggests `tool_surface.exclude`; the field is `hide_tools` (or `only_tools`).
- `[variants.tool_surface]` has no per-parameter description override. Put parameter formats in the tool description.
- If a run exits `2` on a provider error (one capture hit a provider content filter on two terse episodes), rerunning reuses the finished episodes, but those report zero tokens and `cost_usd` in `episodes.jsonl`. The pass/fail columns of `metrics.jq` stay right; for its token and cost columns, delete `.rsim-out` and run once more.
