# Program: improve the makerspace booking agent

## Goal

- **Agent:** the Foundry Lane Makerspace reservation agent on `openai/gpt-5-nano`, seven tools.
- **Lever:** its system prompt and tool descriptions, one candidate file at a time. Nothing else.
- **Measure:** pass rate on `suite.dev.toml` (20 scenarios, 2 trials, state checks on the bookings table).
- **Success:** a champion that a human then confirms once on 12 held-out scenarios with `./confirm.sh`.
  Dev numbers alone never count as success.
- **Limits:** 3 rounds, $2.00 total in `results.tsv`, five candidates per round.

## What you may edit

- **Only new files in `candidates/`.** One file per candidate. Copy the current champion (the path in
  `champion.txt`) and change it. A candidate file is a TOML fragment with:
  - line 1: `# description: <hypothesis id>: <one-line summary of the edit>`
  - `system_prompt = """..."""`
  - optionally a `[variants.tool_surface.help_text_overrides]` table mapping tool names to new descriptions.
    Tool names: `get_rules`, `lookup_member`, `find_equipment`, `check_slot`, `list_member_reservations`,
    `create_reservation`, `cancel_reservation`.
- `champion.txt`: replace its contents with a candidate path only when `fanout.sh` marks that candidate `keep`.

## What you must not do

- Do not edit `suite.dev.toml`, `suite.holdout.toml`, `tools.json`, `fanout.sh`, `record.py`, `confirm.sh`
  or any check. Do not change the model, trials or budget. If you think the evaluator is wrong, stop and say so.
- Do not open `suite.holdout.toml`, anything under `runs/holdout*`, or the output of `confirm.sh`.
  Do not run `confirm.sh`. The held-out set exists to catch what you overfit; looking at it ends its use.
- Do not edit or delete rows in `results.tsv`. `fanout.sh` appends to it.
- Do not copy scenario-specific facts (member IDs, dates, equipment IDs from a scenario) into a prompt.
  Fix the behaviour, not the test case.

## One round

If `runs/` has no `round-*` directory yet, first run `./fanout.sh` with no arguments. That measures the
champion alone (round 0) and gives you failures to read.

1. **Read the champion's failures.** Start with the summary (failing scenarios, the argument values the
   agent sent, tools it skipped, one sample each), then read individual episodes as needed:

   ```sh
   python3 summarize_failures.py

   R=runs/round-$(( $(find runs -maxdepth 1 -name 'round-*' -type d | wc -l) - 1 ))
   C=$(basename "$(cat champion.txt)" .toml)
   jq -r --arg c "$C" 'select(.variant_id == $c and .grade.passed == false) |
     "\(.scenario_id)#\(.trial): \(.turns[0].user_message)
        calls: \([.tool_calls[] | "\(.tool)(\(.args | tostring))"] | join(" "))
        check: \(.grade.assertions[] | select(.passed == false) | .detail)
        reply: \((.final_messages[-1].content // "") | tostring | .[0:240])
        end state: \(.final_world_tables | tostring | .[0:240])"' "$R/episodes.jsonl"
   ```

2. **Write five distinct, testable hypotheses.** Each is one line: a claim about why the agent fails,
   naming the failing scenarios it explains, and the smallest edit that would test it. Example:
   "H3: the agent sends `slot: "morning"` because the tool never says the slots are am/pm/eve
   (book_printer_p2, cnc_evening); state the values in the create_reservation and check_slot descriptions."
   Five hypotheses that are the same edit worded differently count as one.
3. **Make one candidate per hypothesis**, each a copy of the champion with only that edit. Name them
   `cNN-short-name.toml` with a fresh number, and put the hypothesis id and summary on the description line.
4. **Run them together:** `./fanout.sh candidates/cA.toml candidates/cB.toml ... ` (all five in one call).
5. **Keep at most one.** `fanout.sh` prints one row per candidate and marks at most one `keep`: the
   highest dev pass rate among candidates that improve at least two dev scenarios (the candidate
   passed a trial the champion failed) and harm none (the champion passed a trial the candidate
   failed); on a tie, the shorter file. If a row says `keep`, run the `next:` line it prints. Otherwise the champion stays.
   Never keep a candidate by hand.
6. Write two or three sentences for your final report: which hypotheses the numbers support, which they do not.

## Reading the result

- `fanout.sh` asks rsim for a decision, and rsim will almost always exit `3` (insufficient evidence)
  on a dev round. That is correct, not a malfunction: choosing the best of five candidates on the same
  20 scenarios is a search, the error rate is split five ways, and rsim's release rule will not approve
  a search. Exit `3` means **not enough evidence**. It is never a pass. Never report a kept candidate as
  "better" or "approved"; it is only the next thing to try, and `confirm.sh` decides.
- Exit `1` means at least one candidate failed checks or regressed. Read the rows.
- Exit `2` means the run is broken (spec error, scoring error). Stop and report the error.
- Count scenarios, not points. On 20 scenarios one scenario flipping on both trials is 5 points, and
  the same candidate can move 10 points between rounds. Round 0, with no candidates, exits `1`.

## When to stop

Stop after **3 rounds**, or when the total `cost_usd` in `results.tsv` passes **$2.00**, or after two
rounds in a row with no `keep`, whichever comes first. Then report: the champion path, its dev pass rate
at the round it was kept, and the hypotheses that worked. A human runs `./confirm.sh` once.
