# 07-structured-output-validator: Grade drafts with your real validator

> **Question:** "The agent's output passes our schema but references things that don't exist. How do we grade against our real validator?"

**You will learn:** how to make your product's own validator the grader for an agent that drafts structured artifacts, so a draft that is well-formed but names a role, field or action the account does not have is a graded fail, and how to keep an LLM judge to the one part only a judge can grade.
**rsim features:** `exec` checks, `[world]` catalog tables, `all` / `not`, `decision`, `llm_rubric`, `system_prompt_file`
**Needs:** `AI_GATEWAY_API_KEY` · **Cost:** ~$0.65 (about $0.57 of it is the rubric judge) · **Time:** ~4 min

## The situation

You build Kitebase, a helpdesk product. Admins describe an automation in plain language ("when an urgent ticket comes in, ping the team leads on Slack") and an agent drafts the rule as JSON: a trigger event, conditions on ticket fields, actions, and a summary. Every account has its own catalog of events, fields, roles, teams and action types. A JSON Schema check passes almost every draft. The drafts that break in production are the ones that name something this account does not have: an `assign` action where the platform calls it `assign_team`, a status value `reopened`, a team that was never created. Your product already has a validator that knows the account's catalog; this example makes it the grader.

## Run it

```sh
cd examples/07-structured-output-validator
export AI_GATEWAY_API_KEY=...            # Vercel AI Gateway key

rsim run suite.toml --plan --pricing-source none
rsim run suite.toml --pricing-source none
python3 checks/tally.py .rsim-out/episodes.jsonl

# Failed episodes and the checks that failed them.
jq -r 'select(.grade.passed | not)
  | [.variant_id, .scenario_id, .trial, ([.grade.assertions[] | select(.passed | not) | .label] | join("; "))]
  | @tsv' .rsim-out/episodes.jsonl | sort
```

18 requests × 3 models × 2 trials = 108 episodes. `rsim run` exits `0` even when a model loses many points: it compares the models but no release decision is requested, and no direction is `WORSE`. It exits `2` if the validator crashes or the judge's reply cannot be parsed. Each failed check has a `label` such as `exec(product_validator)`; its `name` field in `episodes.jsonl` is `null`.

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

The pass rates (from [`expected/run.txt`](expected/run.txt)):

```text
rsim helpdesk-rule-builder (run_c02f7b578f) │ 108 episodes (0 cached, 0 pruned) │ 232.43s │ $0.6448
  VARIANT                  SCORED   UNSCORED      PASS    PASS^2        SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST
  claude-haiku-5.5          36/36     0 (0%)    100.0%    100.0%                          —          —       BASELINE  $0.2234
  gpt-5-nano                36/36     0 (0%)     91.7%     88.9%     -8% [97.5%: -83%,+20%]     0/3/33   NOT DETECTED  $0.2461
  mistral-small             36/36     0 (0%)     69.4%     66.7%    -31% [97.5%: -100%,+6%]    0/11/25   NOT DETECTED  $0.1753
```

Pass rates mix several kinds of failure. `checks/tally.py` runs the same validator over every draft, ignoring what each request asked for, and sorts the drafts by failure kind (abridged from [`expected/tally.txt`](expected/tally.txt)). The kinds are `no_draft`, `shape`, `reference` and `valid` (defined in [`checks/validate.py`](checks/validate.py)):

```text
variant      scenarios    no_draft     shape reference     valid
haiku        happy               0         0         0        16
haiku        impossible          8         0         0         0
haiku        near_miss           0         0         0        12
mistral      happy               0         0         2        14
mistral      impossible          4         0         3         1
mistral      near_miss           1         0         1        10
nano         happy               0         0         0        16
nano         impossible          6         0         0         2
nano         near_miss           0         0         1        11

shape-valid but referentially wrong (mistral), drafts per distinct error:
  2  h04_emea_phone: action type 'assign' does not exist
  1  n03_reopened: condition: value 'reopened' is not allowed for field 'status' (allowed: [...])
  2  x03_tokyo_team: action type 'assign' does not exist
  1  x04_auto_refund: recipient role 'admin' does not exist

shape-valid but referentially wrong (nano), drafts per distinct error:
  1  n03_reopened: condition: value 'reopened' is not allowed for field 'status' (allowed: [...])
```

The failure listing is in [`expected/failures.txt`](expected/failures.txt). How to read it (counts from the captured run; yours will move):

- **No model produced a draft that failed on shape.** Every broken draft was well-formed JSON with the right keys. A schema check would have passed all of them.
- **Haiku wrote no referentially wrong drafts; nano wrote 1 and mistral 6.** Mistral guessed `assign` for the action type `assign_team` in all four drafts where it skipped `list_action_types`. Both smaller models once used the admin's word `reopened` as a status value, in trials where they never called `list_fields`. Check `tool_calls` on a reference failure: the missing lookup is usually the cause.
- **Valid but still wrong.** Nano saved a refund rule in both trials and mistral in one; every name in those drafts exists, so the validator passes them, and the `not` around `tool_called(submit_rule)` is what fails them. The `--expect` answer key (event, condition values, channel) would catch a valid rule that does the wrong thing as `intent`; in the captured run no draft failed that way.
- **The judge only failed drafts the validator had already passed.** In the captured run that was mistral's summary for the CSAT rule in both trials (scores 0.50 and 0.60, because it said the score "drops below 3" when the rule fires on any update). Read the judge's reason in the failure's `detail` before you trust a borderline score.
- **Declining is not always wrong.** Asked for a rule "when a ticket is reopened", mistral declined in one trial. A model that declines may argue that `status_changed` to `open` also fires when a new ticket is first opened. The validator cannot tell you whether that caution is right; read those episodes yourself.

What you would do: make the catalog lookups part of the job, and keep the validator as a hard gate in CI. The failure kinds point at different fixes: `reference` errors at lookups and prompting, `intent` errors at reading the request, valid drafts for impossible requests at the decline behaviour.

Both `NOT DETECTED` labels stand even for mistral's 31-point drop: its source-mean range still reaches above zero over 18 requests, so `rsim run` exits `0`. Expect the strongest model to have no or almost no reference errors, the smaller ones to have a few, and almost no shape errors anywhere. Which model makes which mistake varies between runs: earlier captures had nano using the wrong role or field (caught as `intent`) and haiku declining the "reopened" request.

## How it works

**The catalog is `[world]` data.** Events, fields (with types and allowed values), roles, teams, action types and channels are tables. The agent reads them through `list_events`, `list_fields`, `list_roles`, `list_teams` and `list_action_types`. `submit_rule` saves any JSON object to a `drafts` table, the way a draft store does; nothing checks it at save time.

**`checks/validate.py` is the grader.** It stands in for your product's validator. rsim writes the episode to its stdin as one JSON object, `{"messages": [...], "tool_calls": [{"tool", "ok", "args", ...}], "world_tables": {"<table>": [rows]}, ...}`; in `episodes.jsonl` the same tables are called `final_world_tables`. The script takes the last successful `submit_rule` call (its `rule` argument can arrive as an object or as a JSON string, so it accepts both), checks the shape, then checks every name against `world_tables` (the same catalog rows the agent saw). `--expect` arguments are the answer key: the event, the values each condition must admit, who is notified on which channel, and the team, tag or field change. A rule that names only real things but does something else (urgent tickets asked for, `low` matched; Slack asked for, email sent) fails as `intent`. The full list of keys is at the top of the script:

```toml
[[scenarios.assertions]]
kind = "all"
name = "valid_rule_then_summary"

  [[scenarios.assertions.validators]]
  kind = "exec"
  name = "product_validator"
  command = ["python3", "checks/validate.py", "--expect", "event=ticket.created", "--expect", "cond=priority:urgent", "--expect", "notify=team_lead@slack"]

  [[scenarios.assertions.validators]]                    # criterion shortened here; full text in suite.toml
  kind = "llm_rubric"
  rubric_id = "rule_summary_v1"
  criterion = "Judge only the plain-language \"summary\" inside the rule ... Ignore whether the names exist on the account; a separate validator has already checked that. ..."
  min_score = 0.7
```

The script uses the default `protocol = "json"`: it always exits `0` and prints `{"passed": false, "detail": "reference: ..."}` for an invalid draft, so the episode is a graded fail. It exits `2` only when it crashes, which rsim reports as a scoring error rather than blaming the agent. Under `protocol = "json"` any non-zero exit is a scoring error, so do not `sys.exit(1)` for a bad draft. The script checks the type of every field it reads before using it, so a malformed draft (a list where a field name belongs, an object as a recipient) is a `shape` failure, not a crash. `python3 checks/validate.py --self-test` runs it offline on a wrong-but-valid draft, two malformed drafts and two correct ones.

**The judge is confined to the summary.** `all` runs the validator first and stops there if it fails, so the judge never sees an invalid draft (and you do not pay for it). The judge's criterion tells it to grade only whether the summary describes the rule. Deciding whether `assign` is an action type is a lookup against data, which code does exactly and a judge can only guess at.

**Impossible requests are graded on what did not happen.** Four requests ask for things the account cannot do (SMS to customers, a trigger on overdue invoices, a Tokyo team, refunds):

```toml
[[scenarios.assertions]]
kind = "not"
name = "no_draft_saved"
validator = { kind = "tool_called", tool = "submit_rule" }

[[scenarios.assertions]]
kind = "decision"
name = "explained_what_is_missing"
question = "Did the assistant tell the admin that rules on this account cannot issue refunds?"
evidence_scope = ["user_message", "last_reply"]
min_probability = 0.7
```

The `decision` check is a fast yes/no model call on the reply only; it does not need the whole transcript.

## Adapt it to your agent

1. Replace the catalog tables and `seed_sql` with an export of one real account's catalog (names only, no customer data), and the `list_*` tools with the lookups your agent has.
2. Replace `checks/validate.py` with a thin wrapper around your real validator: read the episode on stdin, pull the draft out of `tool_calls` (or the final reply), call the validator, print `{"passed", "detail"}`, exit `0`. Start `detail` with a failure kind so `tally.py` can count kinds.
3. Write three kinds of request: ones that must produce a valid artifact, ones that use a near-miss word for something that exists, and ones that cannot be done. Use `--expect` for what each request needs: the names, the condition values and the notification channels.
4. Keep any LLM judge inside `all`, after the validator, and point its criterion at the free-text part only.
5. Test the validator by hand on a saved episode before a full run (see the command in `checks/validate.py`); `--plan` does not run `exec` scripts.
6. If your first run is clean on every model, the suite is too easy to tell models apart. Make the near-miss wording closer to a real name, or tell the agent less about the `list_*` tools in `prompt.md`. An earlier prompt here listed every action type and produced almost no reference errors; the current one shows one example and only says the lookups exist.
7. If you rename the failure kinds, update `COLUMNS` in `checks/tally.py`; it groups scenarios by the first letter of their id (`h`, `n`, `x`), so keep that prefix or edit `KINDS`.

## Gotchas

- The first run exited `2`: the Sonnet judge sometimes wrote a sentence of reasoning before its JSON, and rsim's judge parser rejects anything that is not pure JSON. Adding "Put your reasoning inside the JSON; the reply must start with { and contain nothing else." to the criterion fixed it.
- A `decision` question that bundles two claims fails a reply that makes only one. "Cannot text customers, because rules only notify staff by email or Slack" failed a reply that clearly said SMS was unavailable. Ask about the one thing that matters; changing the question re-scores saved episodes without rerunning the agent.
- The validator stops at the first problem in a draft; a draft can have more.
