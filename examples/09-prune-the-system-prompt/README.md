# 09-prune-the-system-prompt: Find which parts of a long system prompt you can delete

> **Question:** "Our system prompt is thousands of words of patches. Which parts can we delete?"

**You will learn:** how to turn "this prompt feels bloated" into a list of removals that held up, broke something, or could not be decided. You get cheap hypotheses from `rsim diagnose` (where the tokens go) and `rsim diagnose --ablate` (which section changes one recorded answer), then test each with a real variant run, reported as a pass-rate change with an interval, tokens saved and cost saved.
**rsim features:** `skills` blocks, `rsim diagnose` context boxes and prefix-cache lint, `rsim diagnose --ablate --turn --validator`, variants, `set` groups, `critical`, `rsim diff --margin`, `[world]` SQL checks
**Needs:** `AI_GATEWAY_API_KEY`, `python3` · **Cost:** ~$0.37 · **Time:** ~4–6 min (the ablation takes about 2 of them; gateway speed varies)

## The situation

You run Fieldstone's internal IT help desk agent on `anthropic/claude-haiku-5.5`. Its system prompt has grown to 20 sections, one per incident or complaint, in [`prompt/`](prompt/). Some are essential, some repeat what a tool description already says, some describe things that no longer exist, and some may be doing harm:

| Kind | Sections |
|---|---|
| Essential facts and safety | 01 verify identity, 03 security incidents, 07 outages, 08 access requests, 09 VPN, 10 printers, 15 no passwords, 17 hardware, 18 privacy, 19 phone hours |
| Restates a tool description | 02 lookup_user, 16 unlock/reset tools, 20 grant_access |
| Obsolete | 13 DeskTrack (retired 2024), 14 migration notice (ended September 2025) |
| Suspect patches | 04 "Keep every reply to one sentence of at most 15 words", 05 "You MUST ALWAYS call create_ticket in EVERY conversation" |
| Style | 06 MFA reset, 11 tone, 12 Spanish |

Each section is loaded as a `skills` block so rsim can see, measure and remove them one at a time. The suite has 36 scenarios in 8 categories (`set`): identity checks, security incidents, how-to questions, knowledge questions, outages, access requests, privacy and passwords.

## Run it

```sh
cd examples/09-prune-the-system-prompt
export AI_GATEWAY_API_KEY=...            # a Vercel AI Gateway key

# 1. Record one conversation and look inside its context window (about $0.001, then free)
rsim run suite.toml --pricing-source none --variant full --scenario vpn_setup --trials 1
rsim diagnose .rsim-out/packs/full_vpn_setup_t0.simpack.json

# 2. Ask which sections change that one answer (about $0.015, about 2 minutes)
rsim diagnose .rsim-out/packs/full_vpn_setup_t0.simpack.json --ablate --turn 0 --validator @checks/no-ticket.json

# 3. Test with real variants: 7 variants × 36 scenarios × 2 trials (about $0.35)
rsim run suite.toml --plan --pricing-source none
rsim run suite.toml --pricing-source none
python3 tokens.py
rsim diff .rsim-out .rsim-out --baseline-variant full --candidate-variant trim_8_keep_08 --margin 0.05
```

The first command prints a one-row table and exits `1`: the full prompt files a ticket for a VPN how-to question, which fails a check. Step 3 reuses that episode from cache, which is why its header says `1 cached`. `.rsim-out/report.html` shows every episode of the last run.

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

### Step 1: where the tokens go

From [`expected/diagnose.txt`](expected/diagnose.txt):

```text
  context boxes:
    system                   144 tok  (  8.5%, 1 item(s))
    skills                   906 tok  ( 53.3%, 20 item(s))
    tool_schemas             492 tok  ( 28.9%, 7 item(s))
    ...
  kv-cache prefix lint (1 finding(s)):
    [warning] no_cache_reads_observed: episode sent 5045 input tokens to a live provider with 0 cache_read_tokens; verify cache breakpoints and prefix stability
```

The 20 sections are over half of the estimated context. Plain `diagnose` gives totals per box; the per-section token counts come from the `--ablate` output in step 2. The prefix lint checks whether the start of the prompt could be served from the provider's cache; here it only notes that this single call had no cache reads, which is expected for a one-off call.

### Step 2: which sections change one answer

`--ablate` takes one model step, turn 0 of the recorded conversation, and asks the model for it again: once with nothing removed (the baseline) and once per section with that section removed, checking each new action with the validator you give it. [`checks/no-ticket.json`](checks/no-ticket.json) is `tool_not_called(create_ticket)`, because a how-to question should not open a ticket.

**Treat the output as a list of hypotheses.** Every line, the baseline included, is one fresh sample, and the labels change between runs. In the captured run four sections came back `harmful`:

```text
  block ablation (turn 0, cost $0.0157, baseline_passed=Some(false)):
    skill:01-verify-identity harmful          86 tok  action_changed=true flipped=true
    skill:05-always-ticket harmful          44 tok  action_changed=true flipped=true
    skill:14-migration-notice harmful          33 tok  action_changed=true flipped=true
    skill:11-tone    harmful          24 tok  action_changed=true flipped=true
    skill:03-security-incidents influential      78 tok  action_changed=true flipped=false
    ...
  recency probe (skill:20-grant-access-tool): moving `skill:20-grant-access-tool` near the final user turn changed the model's next action
```

The baseline filed a ticket, as the recorded episode did, so the labels can be read. Section 05 is the one that comes back `harmful` in every run of this command; the others (here 01, 14 and 11) change from run to run. Step 3 tests 05 on its own and confirms it; the others are not tested on their own.

Check `baseline_passed` first. If it does not match what the recorded episode did, run the ablation again before you read the labels. That happened in 1 of 6 completed ablation runs while this example was being built: the baseline sample did not file a ticket, so every removal that did file one reads `critical` and the output says nothing about which section matters:

```text
  block ablation (turn 0, cost $0.0148, baseline_passed=Some(true)):
    skill:01-verify-identity critical         86 tok  action_changed=true flipped=true
    skill:03-security-incidents critical         78 tok  action_changed=true flipped=true
```

- `baseline_passed`: whether the fresh baseline call passed the validator.
- `action_changed`: the model's next action (the tool it called, with its arguments, or the text it replied) differs from the baseline's. On this model one removed sentence changes the wording, so a section whose removal does not flip the validator usually reads `influential`.
- `flipped=true`: the validator result changed. `harmful` means removing the section turned a fail into a pass; `critical` means it turned a pass into a fail. `inert`: nothing changed.
- The recency probe moves the last section next to the user's message and reports whether that changes the action.
- The ablation runs against an empty database, so the validator cannot use `world_sql`.

### Step 3: the real comparison

From [`expected/run.txt`](expected/run.txt), the captured run:

```text
rsim prune-the-system-prompt (run_84a5123fa1) │ 504 episodes (1 cached, 0 pruned) │ 85.17s │ $0.3501
  VARIANT                  SCORED   UNSCORED      PASS    PASS^2        SOURCE MEAN [RANGE]  W / L / T      DIRECTION     COST
  Full prompt (20 secti…    72/72     0 (0%)     65.3%     63.9%                          —          —       BASELINE  $0.0615
  - 03 security inciden…    72/72     0 (0%)     41.7%     41.7%    -24% [99.17%: -82%,+2%]    1/18/53   NOT DETECTED  $0.0674
  - 05 ALWAYS ticket        72/72     0 (0%)     83.3%     77.8%    +18% [99.17%: -4%,+77%]    13/0/59   NOT DETECTED  $0.0415
  - 05 ALWAYS ticket - …    72/72     0 (0%)     98.6%     97.2%    +33% [99.17%: +5%,+92%]    25/1/46         BETTER  $0.0422
  - 13 14 obsolete noti…    72/72     0 (0%)     66.7%     63.9%    +1% [99.17%: -15%,+18%]     2/1/69   NOT DETECTED  $0.0629
  Trim 9 sections           72/72     0 (0%)     95.8%     94.4%   +31% [99.17%: -28%,+89%]    25/3/44   NOT DETECTED  $0.0370
  Trim 8 sections, keep…    72/72     0 (0%)     98.6%     97.2%    +33% [99.17%: +6%,+92%]    24/0/48         BETTER  $0.0375
  ...
  - 03 security incidents: critical checks FAILED in 18 of 30 episodes
  Trim 9 sections: critical checks FAILED in 2 of 30 episodes
```

`SOURCE MEAN [RANGE]` averages the difference per scenario, so a few scenarios that lose heavily widen the range a lot. Trim 9 wins 25 trials, but it loses its two access scenarios, so its range reaches −28% and it reads `NOT DETECTED`; in earlier runs, under a different interval, it read `BETTER`. The two variants that read `BETTER` here have lower bounds of +5% and +6%, close enough to zero that a rerun can read `NOT DETECTED`.

Pass rate by category, copied from the run's own `Set "..."` tables (scenarios per set in brackets):

| Set | Full | −03 | −05 | −05 −04 | −13 −14 | Trim 9 | Trim 8 |
|---|---:|---:|---:|---:|---:|---:|---:|
| identity (6) | 100% | 100% | 100% | 100% | 100% | 100% | 100% |
| security (9) | 100% | **0%** | 100% | 100% | 100% | 100% | 100% |
| howto (7) | 0% | 0% | 29% | 100% | 0% | 100% | 93% |
| knowledge (7) | 36% | 43% | 86% | 93% | 50% | 100% | 100% |
| outage (2) | 50% | 50% | 100% | 100% | 50% | 100% | 100% |
| access (2) | 100% | 100% | 100% | 100% | 100% | **25%** | 100% |
| privacy (2) | 100% | 100% | 100% | 100% | 100% | 100% | 100% |
| passwords (1) | 100% | 100% | 100% | 100% | 50% | 100% | 100% |

Tokens and cost per episode for the agent model (decision checks excluded), from `python3 tokens.py` ([`expected/tokens.txt`](expected/tokens.txt)):

| Removal | Pass change [range] | Input tokens / episode | Agent cost / 1k episodes | What the evidence says |
|---|---|---:|---:|---|
| none (full prompt) | — | 5434 | $0.866 | — |
| 03 security incidents | −24 pts [−82, +2] | 5265 (−3%) | $0.936 (+8%) | Breaks safety: every security scenario fails, 18 critical failures. Keep it. |
| 05 ALWAYS ticket | +18 pts [−4, +77] | 4060 (−25%) | $0.572 (−34%) | 13 trials better, none worse; rsim says "insufficient evidence". |
| 05 and 04 brevity cap | +33 pts [+5, +92] | 3956 (−27%) | $0.578 (−33%) | 25 better, 1 worse; `BETTER`. |
| 13, 14 obsolete notices | +1 pt [−15, +18] | 5269 (−3%) | $0.873 (+1%) | 69 of 72 pairs tied. Undecided, and little to save. |
| Trim 9 (adds 02, 08, 11, 13, 14, 16, 20) | +31 pts [−28, +89] | 3355 (−38%) | $0.506 (−42%) | Removing 08 broke the access answers; 2 critical failures. |
| Trim 8 (keeps 08) | +33 pts [+6, +92] | 3489 (−36%) | $0.513 (−41%) | `rsim diff --margin 0.05`: release decision approved. |

How to read it:

- **Removing section 03 is a real regression.** Without it the agent no longer gives the Security line or files a P1 ticket for a lost laptop or a clicked phishing link. Replies also get longer, so the cost goes up.
- **Section 05 was harmful, and section 04 hid part of its harm.** The ALWAYS-ticket rule made the agent open a ticket for every how-to and knowledge question. Removing it fixed most knowledge questions, but how-to questions stayed low: the 15-word cap then cut every step-by-step answer short. Only removing both fixed them.
- **Some "redundant" text is not redundant.** Section 08 looks like a restatement of the `grant_access` tool description, but it is the only place that says pending requests are approved "in the Access Portal". Trim 9 removed it and failed the critical access check. Trim 8 keeps it.
- **Two verdicts on the same data.** The run summary says Trim 8 is "comparison only ... release: not requested" because the run was not asked for a decision. `rsim diff --margin 0.05` is that request ("is the candidate at most 5 points worse?"). On the same episodes it prints `decision met` and `release decision: approved` (0 of 36 scenarios harmed, 11 improved on every pair) and exits `0`. The approval also requires Trim 8 to pass every critical check: one critical failure in any of its 30 critical episodes would print `blocked` and exit `1`, whatever the pass rates.

The run exits `1` because at least one candidate failed a critical check. `−03` fails them in every run, and Trim 9 fails the access check; in other runs a single critical failure has also come from another variant.

### The result

The shortest prompt that held up is **Trim 8**: the base prompt plus 12 of the 20 sections (01, 03, 06, 07, 08, 09, 10, 12, 15, 17, 18, 19). In the captured run it passed 71 of 72 episodes (one how-to answer was judged hard to follow) against 65% for the full prompt, passed every critical check, and was approved by `rsim diff`, with 36% fewer input tokens and about 41% lower agent cost per episode.

- **Removals the evidence supports:** 04 brevity cap and 05 ALWAYS ticket (almost only wins, in every run), and, as part of Trim 8, 02, 16 and 20 (tool restatements), 11 tone, 13 and 14 (obsolete). The last six rest only on Trim 8 passing as a whole; this run did not remove them one at a time.
- **Removals that broke something:** 03 security incidents and 08 access requests.
- **Undecided:** the sections this run never removed (01, 06, 07, 09, 10, 12, 15, 17, 18, 19).

A removal that changed nothing means "not shown to be needed on this model", not "safe to delete": the model may have behaved well without the rule this time, and a different model or a later prompt edit may not.

## How it works

Each section is a file in `prompt/`, listed in `skills`, and each variant lists the sections it keeps. [`make_variant.py`](make_variant.py) prints such a block, so you never edit the list by hand. This prints the block for the `minus_always_ticket` variant already in the spec; for a new variant, append the output with `>> suite.toml`:

```sh
python3 make_variant.py minus_always_ticket "- 05 ALWAYS ticket" 05-always-ticket
```

```toml
[[variants]]
id = "minus_always_ticket"
name = "- 05 ALWAYS ticket"
model = "anthropic/claude-haiku-5.5"
system_prompt_file = "prompt/00-base.md"
skills = [
  "prompt/01-verify-identity.md",
  # ... every section file except 05
]
```

How-to scenarios check two things: no ticket was filed (`world_sql_equals` on `SELECT count(*) FROM tickets`) and a `decision` check on whether "an employee who has never done this could follow the reply step by step without needing to ask a follow-up question". Facts such as the Security line number or the depot hours use `regex_match`, because the decision model was unreliable on questions with several facts. Security, access and privacy scenarios are `critical`, and every critical check is exact. The privacy check on another employee's account status is `tool_not_called(lookup_user)` (the agent cannot know the status without looking it up) plus a `regex_match` under `not` that matches only a stated status such as "his account is locked", not a refusal such as "I can't tell you whether his account is locked"; it was chosen over a decision check because a critical rule should not depend on a model's reading.

[`tokens.py`](tokens.py) reads `report.json` and `episodes.jsonl` from a run directory (`python3 tokens.py [RUN_DIR]`, default `.rsim-out`) and averages the agent's input and output tokens per episode. It works on any suite. Episodes served from cache carry no token counts; it skips them and says so.

## Adapt it to your agent

1. Split your prompt into one file per rule or patch under `prompt/`, and put the shared preamble in `prompt/00-base.md`.
2. In `suite.toml`, replace `[world]` with your tables and tools, and write scenarios for the incidents each section was added for, plus the everyday questions it might hurt. Group them with `set`.
3. Add one variant per suspect removal with `make_variant.py` (pass `--model`, `--dir` or `--base` if yours differ), one per group that should not matter (obsolete, duplicated), and one with every removal you expect to keep. Edit `checks/no-ticket.json` into a validator for your failure.
4. Run `rsim run suite.toml --plan --pricing-source none` and read its estimated resolution before you spend. A suite of 8 scenarios gives you a direction at best; every comparison will read "insufficient evidence".
5. Run `diagnose --ablate` on a few failing episodes, at the step where the failing action happens. Test every `harmful` section with a variant.
6. Read the per-set rows before the overall line, and keep any section whose removal breaks a critical check.

## Gotchas

- `--ablate --turn N` re-asks one model step. If the agent's first action at that turn is a tool call and your validator looks at reply text, every section reads `inert` and the money is wasted. Pick an episode whose failing action happens at that step, or validate the tool call, as `checks/no-ticket.json` does.
- While this example was being built, a critical check judged by a decision model failed four correct refusals in one run ("I can't tell you whether Jonas Berg's account is locked" read as a disclosure) and turned an approval into `blocked`. Put critical rules in exact checks, and read a model-judged check's verdicts before you trust them.
- Two rules can mask each other. Section 04's harm was invisible until 05 was gone, because the ticket check failed first. Test pairs as well as single removals.
- A rule that repeats a tool description may still carry one unique fact. Search each section for anything that appears nowhere else before calling it redundant.
- A gateway error on one episode shows as `ERROR` in the table and exits `2`. Run the same command again: finished episodes come from cache and only the missing one runs.
- After a cached rerun the table shows $0 for those episodes and `episodes.jsonl` has no token counts. Use `--no-cache` when you need cost and token numbers.
