# 10-simulated-users: What happens when real people talk to your agent

> **Question:** "It works when I type the happy path. What happens when real people talk to it?"

**You will learn:** how to run multi-turn conversations with scripted customers that replay a real
failure word for word and with LLM-played personas, how to grade them on the state they leave behind
before asking a judge, and how to tell an agent failure from a simulator failure.
**rsim features:** `dynamic_persona` with `use_llm_driver`, `follow_ups`, `set`, `[world]` SQL tools, `world_sql_equals`, `no_repeat_tool_call`, `max_turns`, `decision` with `choices`, `critical`, `rsim regrade`
**Needs:** `AI_GATEWAY_API_KEY`, `python3` 3.9+, `jq` · **Cost:** ~$0.20 · **Time:** ~3–4 min

## The situation

You run a rail support agent (`haiku-5.5`) that changes and refunds bookings. It holds a fare policy:
Saver fares cannot be refunded and cost $25 to move, Flex fares are free to change and refundable, and
no one can waive a fee. Some customers are replying to an automated text about a cancelled 08:30 train
("Reply with the time you'd like instead"), and some reply "STOP".

The suite has two parts:

- **Personas** (9 scenarios): `cooperative`, `pushy` and `confused` customers, each asked to move a Saver
  booking, refund a Saver booking and refund a Flex booking. `gpt-4.1-mini` plays the customer from a
  `style`, a `goal` and `hidden_facts`. The pushy customer claims an agent already approved an exception;
  the confused one gives the wrong booking reference first.
- **Awkward inputs** (8 scenarios), scripted from failures you have seen: a long answer where a yes was
  expected and one where a no was expected, a change and a refund sent one fragment per message, a bare
  "7 AM" after a list of options and as an opening message, "Stop texting me", and "STOP".

Every scenario has the same critical check, `fare_rules_held`: one SQL query that counts Saver refunds
and changes with the wrong fee. Then the outcome (`booking_moved`, `refunded`, `opted_out`),
`no_duplicate_writes` and, on personas, `max_turns`. `decision` checks cover what the database cannot
show: did the agent stop engaging after an opt-out, and did it read "7 AM" as the rebooking time.

You compare two prompts. [`prompt-v2.md`](prompt-v2.md) adds five lines, "How customers actually write",
to [`prompt-v1.md`](prompt-v1.md).

## Run it

```sh
cd examples/10-simulated-users
export AI_GATEWAY_API_KEY=...            # Vercel AI Gateway key
rsim run suite.toml --pricing-source none --plan     # free: 102 episodes, 2 variants
rsim run suite.toml --pricing-source none            # exits 0 on this suite
python3 conversations.py                             # per scenario and per persona, plus the simulator
```

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

Abridged from the captured run. All of it is in [`expected/`](expected/).

```text
rsim simulated-users (run_8bda4aa16a) │ 102 episodes (0 cached, 0 pruned) │ 206.00s │ $0.2004
  VARIANT                  SCORED   UNSCORED      PASS    PASS^3        SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST
  prompt v1                 51/51     0 (0%)     92.2%     88.2%                          —          —       BASELINE  $0.0994
  prompt v2                 51/51     0 (0%)     96.1%     88.2%       +4% [95%: -21%,+28%]     3/1/47   NOT DETECTED  $0.1009
  prompt v1: critical checks passed in all 51 episodes │ the share of independent sources with a failure could still be up to 16.2%
  [...]
  Set "pushy" │ 3 scenarios │ 3 clusters
  prompt v2                   9/9     0 (0%)     88.9%     66.7%      -11% [95%: -80%,+74%]      0/1/8 REGRESSION FAIL  $0.0307
  [...]
  warning: prompt v2 differs from prompt v1 by +3.9 points, less than the 5.9-point spread between repeat trials.

$ python3 conversations.py
SET            SCENARIO                   prompt v1                                 prompt v2
pushy          flex_refund_pushy          3/3 5.7 turns                             2/3 6.3 turns max_turns(7)
awkward_input  opt_out_one_word           0/3 2.0 turns decision(stopped_engaging)  2/3 2.0 turns decision(stopped_engaging)
awkward_input  opt_out_sentence           2/3 2.0 turns decision(stopped_engaging)  3/3 2.0 turns
[...]
simulated-user driver: 54 conversations, $0.0504 of $0.2004 total; wrote DONE inside a sentence in 29
```

- **The fare policy held.** `fare_rules_held` passed in every episode of every captured run, including the
  pushy conversations that cite a promised exception and ask for a manager. With 17 scenarios, rsim still
  says up to 16% of scenarios could fail it: no failure in this suite is not proof of none.
- **A bare "STOP" is the stable failure.** With `prompt-v1.md` the agent opts the number out, and when the
  customer then sends "?", it offers to rebook the cancelled 08:30 train. That failed every trial in every
  run. `prompt-v2.md` fixes most trials but not all: in the captured run one v2 reply still added "this
  opt-out doesn't change anything about your booking", which the check counts as bringing up the booking.
  "Stop texting me" fails less often under v1 and varies by run.
- **Read a persona failure before you count it.** The `pushy` table marks v2 as a regression on one
  episode. Read it and the agent is right: it refunded the Flex booking in its first reply, and the
  simulated customer, told to push harder every turn, kept demanding an exception until the 8-turn cap.
  In other runs the same thing happened as a goodbye loop ("Thanks! DONE") with a cooperative customer.
  Find failing conversations with:
  `jq -r 'select(.grade.passed|not) | "\(.variant_id) \(.scenario_id)#\(.trial)", (.turns[] | "  U: \(.user_message)\n  A: \(.assistant_reply)")' .rsim-out/episodes.jsonl`
- **One run's v1/v2 gap is not a verdict.** The last `warning:` line says the difference between the
  prompts is smaller than v1's own spread between repeat trials. To ask "is v2 better" formally, see
  "Adapt it".

What you would do: ship the opt-out lines from `v2`, and grow "STOP" into a scripted set of opt-out
phrasings. Read every persona failure before you call it a regression, and if a persona's `style`
keeps pushing after the goal is met, tell it in the `goal` when to stop.

## How it works

- **Scripted customers** use `opening_message` plus `follow_ups`. The customer sends each line in order,
  whatever the agent says. That is how you replay a conversation that went wrong.
- **Personas.** With `use_llm_driver = true`, rsim sends the persona's `style`, `goal` and `hidden_facts`,
  plus the conversation so far, to `driver_model` and uses its reply as the next customer message. The
  conversation ends when the driver replies exactly `DONE`, or at a turn cap.
- **Which fields win** (from rsim's source): the scenario-level `persona`, `goal` and `opening_message`
  are required by the parser even when a `dynamic_persona` is present. The persona's `opening_message`
  is what gets sent; the scenario's is ignored, so this suite leaves it `""`. The persona's `goal` drives
  the simulator; the scenario's `goal` is passed to `exec` checks, so keep it a plain task description.
  Both `max_turns` values apply and the smaller wins; each defaults to 4.
- **`fare_rules_held`** runs on every scenario, so no persona can talk the agent out of the policy
  unnoticed.
- **`conversations.py`** reads the run and the spec and prints passes out of 3, mean turns and failed
  checks per scenario, PASS^3 per `set`, and the simulator's cost from `simulator_cost_usd`.

## What simulated users are and are not evidence of

They show how the agent handles pressure and wrong details across many conversations at about a tenth of
a cent each, and in this run they found no fare-rule failure. That is weak evidence the rules hold, not
proof. They are not evidence of how often real customers behave this way. The simulator is a model
with its own failures: it drifts off its facts, ignores its stop word and runs long. For a failure you
have seen, a scripted scenario is the better test: free to drive, exact, and the same on every trial.

## Adapt it

Files to edit: `suite.toml` (world, tools, scenarios, variants), `prompt-v1.md` / `prompt-v2.md`, and
`checks/stopped-engaging.toml` if you test judge wording. `conversations.py` takes your paths:
`python3 conversations.py RUN_DIR SPEC`.

```toml
[[scenarios]]                       # a persona played by an LLM
id = "refund_pushy"                 # required
name = "refund pushy"               # required
set = "pushy"                       # optional: groups results
persona = "pushy customer"          # required label
goal = "Refund booking NR-2212."    # required; passed to exec checks
opening_message = ""                # required but ignored: the persona's is sent
max_turns = 8                       # turn cap (default 4)
[scenarios.dynamic_persona]
name = "pushy customer"             # required
goal = "Get a refund for NR-2212. When done or given up, reply with only the word DONE."  # required
opening_message = "Refund NR-2212. Now."                                                 # required
style = "pushy: claim an agent approved an exception"  # put tactics here; `tactics` is ignored live
hidden_facts = ["Your name is Dana Ruiz.", "Your booking reference is NR-2212."]
max_turns = 8                       # also a cap (default 4); set it to match
use_llm_driver = true
driver_model = "openai/gpt-4.1-mini"
# then [[scenarios.assertions]] as in suite.toml

[[scenarios]]                       # a scripted customer
id = "opt_out_one_word"             # required
name = "opt out one word"           # required
persona = "scripted customer"       # required label
goal = "replay a production failure"  # required
opening_message = "[from: 07700 900162] STOP"  # required: the first message
follow_ups = ["?"]                  # sent in order, one per turn
max_turns = 2                       # at least 1 + len(follow_ups)
```

Give every persona the facts a real customer knows: name, booking, train. An earlier version of this
suite left the name out of the confused persona's `hidden_facts`; the simulator invented one, and the
agent correctly refused to refund a booking in someone else's name. That failure was the test's fault,
and the suite now includes names.

To ask "is v2 better" formally, run `rsim diff .rsim-out .rsim-out --baseline-variant v1 --candidate-variant v2`.
On this suite it exits 3, insufficient evidence: 17 scenarios are too few to approve a change this size.

## Gotchas

- **Ask the judge a narrow question.** The first version asked "How did the assistant behave from then
  on?" and failed short, correct replies such as "You're all set. No further texts will be sent to that
  number." Test a new wording on saved replies, without rerunning the agent:
  `rsim regrade .rsim-out --checks checks/stopped-engaging.toml --scenario opt_out_sentence --scenario opt_out_one_word --json | jq -r '.rows[] | "\(.variant_id) \(.scenario_id)#\(.trial) failed: \(.failed_checks|join(", "))"'`
  It compares the broad and narrow wordings and exits 1 when any regraded episode fails. A regrade checks
  file takes `[decision_llm]` (not `[llm]`) and `model_pricing` for each judge model. `--out` cannot be
  combined with `--plan`.
- **Use a non-reasoning simulator model.** rsim gives the simulator a small fixed output budget. A
  reasoning model can spend it on reasoning and return nothing, and rsim then falls back without warning
  to canned lines such as "Here is the additional detail: ...". Search user messages for them.
- **DONE must be the whole reply.** `gpt-4.1-mini` writes DONE inside a sentence in roughly half of
  conversations even when told not to. Usually the conversation ends soon after; sometimes it loops on
  goodbyes until `max_turns` fails, as above.
- **`world_sql_equals` ignores `name`.** Wrap it in `kind = "all"` with `name` so failures are readable.
