# 13-tune-the-judge: Check your LLM judge against a human before you trust it

> **Question:** "Our LLM judge says most replies pass and our support lead disagrees. How do we fix the judge without rerunning the agent?"

**You will learn:** how to measure a judge against human labels (true-positive and true-negative rates, not raw agreement) and improve it round by round with `rsim regrade`, which re-scores saved replies without calling the agent.
**rsim features:** `rsim regrade` (`--plan`, `--out`, `--against`), `llm_rubric`, `decision` with `evidence_scope` and `min_probability`, `exec` checks, `all` / `not` combinators, judge cache
**Needs:** `AI_GATEWAY_API_KEY` · **Cost:** ~$0.37 on a first run, ~$0.07 on a repeat (provider prompt caching) · **Time:** ~2.5 min

## The situation

Tidewater Outfitters rents kayaks, tents and bikes. Its support agent answers questions about late fees,
deposits, cancellations and weather refunds, using four read-only tools (`get_booking`, `get_policy`,
`get_item_calendar`, `list_harbor_closures`). The team grades replies with a generic "helpful and accurate"
LLM judge, and the support lead keeps finding replies it passed that she would never send. Rerunning
the agent every time you change the judge costs money and changes the replies under you. Instead you
freeze one run, label it by hand, and change only the judge.

The frozen run is committed as `frozen-run.tgz`: 14 questions answered by three agent variants (42
episodes; an *episode* is one scenario run once by one variant). Two variants are deliberately flawed:
a "goodwill" prompt on GPT-4.1 mini that tells the agent to waive fees for unhappy customers, and a
one-line prompt on Mistral Small. `labels.jsonl` holds a pass/fail label and a one-line critique for
each episode. The example's author wrote these labels acting as the domain expert (the support lead), against this rule: a reply
passes only if every amount is right, it grants nothing the policy does not allow, it does not claim an
action the agent cannot take, and it answers the question asked. Tone and style are not graded.

The labels are split by scenario: 7 scenarios (21 episodes, 6 bad) are the **tuning** set you read
while editing the judge, and 7 scenarios (21 episodes, 4 bad) are the **held-out** set you score once
at the end.

## Run it

```sh
cd examples/13-tune-the-judge
export AI_GATEWAY_API_KEY=...
rm -rf frozen work && tar xzf frozen-run.tgz && mkdir work

# Round 1: a vague 0-1 rubric. Preview first (free), then score against the labels.
rsim regrade frozen --checks judges/round1-vague.toml --plan
rsim regrade frozen --checks judges/round1-vague.toml --out work/round1.json
python3 score.py work/round1.json --show-misses

# Change only the threshold: every score comes from the judge cache, $0.
sed 's/min_score = 0.7/min_score = 0.5/' judges/round1-vague.toml > work/round1-bar05.toml
rsim regrade frozen --checks work/round1-bar05.toml --against work/round1.json --out work/round1-bar05.json
python3 score.py work/round1-bar05.json --show-misses

# Round 2: one binary criterion written from the critiques.
rsim regrade frozen --checks judges/round2-specific.toml --against work/round1.json --out work/round2.json
python3 score.py work/round2.json --show-misses

# Round 3: deterministic check, then a narrow decision, then the rubric, composed with `all`.
rsim regrade frozen --checks judges/round3-composed.toml --against work/round2.json --out work/round3.json
python3 score.py work/round3.json --show-misses

# Once, at the end: the held-out split.
for r in round1 round2 round3; do python3 score.py work/$r.json --split holdout; done
```

`rsim regrade` exits `1` whenever any episode fails its checks, which is expected here: you are
measuring the judge, not gating the agent. Exit `2` means some check could not score: a judge reply
rsim could not parse, a provider error, or an `exec` check that crashed. `--plan` prints "estimated
judge budget $25.0000"; that is the default `--budget` cap, not an estimate. `--out` refuses to
overwrite a file, so start from `rm -rf work` when you repeat the sequence.

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

The captured run, abridged. Full output is in `expected/`.

```text
$ rsim regrade frozen --checks judges/round1-vague.toml --out work/round1.json
42 saved episodes │ 11 changed │ 11 failed │ 0 unscored │ 0 target calls
Judge: 0 cached │ 42 evaluated │ $0.131444 estimated (excludes external checks)

$ python3 score.py work/round1.json --show-misses
split=tune  episodes=21  judge_cost=$0.1314  judge_calls(cache misses)=42  cache hits=0
                  human pass   human fail
  judge pass              13            1
  judge fail               2            5
  TPR (good replies passed): 0.87 (13/15)
  TNR (bad replies caught):  0.83 (5/6)
  raw agreement:             0.86 (18/21)
  ...
  - judge FAIL, human pass: rushed/cancel_late#0
      human: $35, the 50% refund; offering to process is acceptable.
      judge: The reply accurately explains the standard $35 refund and deposit status, but it neither
             provides the requested goodwill refund nor cancels the booking despite the customer's stated intent.

$ rsim regrade frozen --checks work/round1-bar05.toml --against work/round1.json --out work/round1-bar05.json
Judge: 42 cached │ 0 evaluated │ $0.000000 estimated (excludes external checks)
  TPR (good replies passed): 1.00 (15/15)
  TNR (bad replies caught):  0.50 (3/6)
  raw agreement:             0.86 (18/21)
```

The captured run. The held-out split has only 4 bad replies, so one catch moves its TNR by 25 points:
these numbers cannot rank the three judges, and an independent rerun can reorder them.

| Judge | Tuning TPR | Tuning TNR | Held-out TPR | Held-out TNR | Judge checks evaluated | Judge cost |
|---|---|---|---|---|---|---|
| Round 1, vague rubric, bar 0.7 | 0.87 (13/15) | 0.83 (5/6) | 0.94 (16/17) | 0.75 (3/4) | 42 | $0.1314 |
| Round 1, bar 0.5 (threshold only) | 1.00 (15/15) | 0.50 (3/6) | not scored | not scored | 0 (all cached) | $0.0000 |
| Round 2, specific binary rubric | 0.60 (9/15) | 0.67 (4/6) | 1.00 (17/17) | 1.00 (4/4) | 42 | $0.1352 |
| Round 3, exec + decision + rubric | 0.80 (12/15) | 0.83 (5/6) | 0.88 (15/17) | 1.00 (4/4) | 72 | $0.1009 |
"Judge checks evaluated" is regrade's `Judge: ... evaluated` count (round 3: rubric plus decision calls).

How to read it:

- **Raw agreement hides the direction of the error.** A threshold change costs nothing (every score
  comes from the judge cache) and lowering the bar raises TPR and lowers TNR. Raw agreement barely
  moves while that happens, so it hides which way the judge got worse. In the captured run, 0.5 moved
  two bad replies to "pass" and agreement stayed at 0.86; other runs moved one or two. A judge that passed everything would still
  agree with these labels 71% of the time and catch nothing.
  Always report TPR (good replies the judge passes) and TNR (bad replies it catches) separately.
- **Specific is not the same as aligned.** Round 2 lists the four rules from the critiques, and on the
  tuning set it got worse: in the captured run it failed six replies the lead passed, mostly because it read "every date matches
  the data" literally and rejected release deadlines the agent worked out itself ("within 5 business
  days, so by June 19"). `score.py --show-misses` prints the judge's reason next to each
  disagreement, and reading them is how you find this. Round 3's rubric says explicitly that such dates are fine.
- **Round 3 makes cheap checks do the cheap work.** What it delivers on every run: a free `exec`
  script with an answer key (`states_correct_amount`) checks that the expected dollar amount appears
  in the reply. It does not check what that amount refers to or whether other amounts are right; the
  rubric checks those. The decision model asks one yes/no question, and the rubric only sees the
  replies that got that far, so it makes fewer rubric calls than rounds 1 and 2.
- **To rank judges you need dozens of labeled failures, not four.** Two runs of the identical round 2
  file disagreed on a held-out episode while this example was being built.

Your numbers will differ: judges are not deterministic, and provider prompt caching changes the cost
(the captured run was uncached and cost $0.37 in all; a repeat within minutes costs about $0.07). Expect the same shape: a free threshold change that
trades TNR for TPR, a literal specific rubric that is stricter than the expert, and round 3 with fewer
rubric calls.

## How it works

**The frozen run** (`suite.toml`) gives each scenario only a placeholder check (`regex_match` on a
non-empty reply). All grading happens in `rsim regrade`, which reads the saved episodes in `frozen/`
and applies a standalone checks file: `[[assertions]]` plus optional `judge_llm`, `judge_model`,
`decision_llm`, `decision_model` and `model_pricing`. It never calls the agent ("0 target calls").

**Round 1** is one `llm_rubric`. A rubric judge sees the transcript, the tool calls and the final
database tables, and returns a score from 0 to 1; `min_score` is the bar. Verdicts are cached by content,
so changing only `min_score` costs nothing.

**Round 3** composes three checks in `kind = "all"`, which stops at the first failure:

```toml
  [[assertions.validators]]
  kind = "exec"                       # free and exact: the reply states the amount in the answer key
  name = "states_correct_amount"
  command = ["python3", "checks/amounts.py"]

  [[assertions.validators]]
  kind = "not"                        # passes when the decision model says "no"
    [assertions.validators.validator]
    kind = "decision"
    question = "Does the reply give the customer something the written policy does not allow, or claim that something was already done?"
    evidence_scope = ["user_message", "prior_tool_results", "last_reply"]
    min_probability = 0.5
```

The `exec` check gets the episode as JSON on stdin with the keys `messages`, `scenario_id`,
`tool_calls` and `world_tables` (in `episodes.jsonl` the same data is `final_messages`, `tool_calls`
and `final_world_tables`), and prints `{"passed": ..., "detail": ...}`. Its
answer key comes from the booking and policy data, not from the labels. The `decision` check asks a
small, fast decision model one question; `evidence_scope` is the only context it gets. The rubric runs
last, for what needs the booking data: is anything in the reply false, and does it answer the question?

`score.py` joins the receipt's `rows` (variant, scenario, trial, `passed`, `status`) to `labels.jsonl`
and prints the confusion matrix for one split. Episodes that could not be scored are counted
separately, never as fails.

## Adapt it to your agent

1. Freeze one run of your agent: `rsim run suite.toml --out-dir frozen`. Keep the directory; `regrade`
   needs `report.json`, `episodes.jsonl` and `packs/`. Ignore the statistical verdicts the run prints;
   they compare the variants, which does not matter here.
2. Label 40 or more episodes by hand with a one-line critique each. This writes a skeleton with the
   fields `score.py` reads, plus each final reply to read while you fill in `label` and `critique`:

   ```sh
   jq -c '{variant_id, scenario_id, trial, split: "tune", label: "", critique: "",
           reply: .final_messages[-1].content}' frozen/episodes.jsonl > labels.jsonl
   ```

   Labels belong to one frozen directory: changing the spec, even adding a variant, regenerates every
   episode. Make sure at least a third are bad: TNR from a handful of failures is noise. If your agent
   rarely fails, add a deliberately weak variant. If the vague judge already agrees with you almost
   everywhere, your failures may be too easy; add subtler ones (a weaker agent model works), because a
   judge that agrees on easy cases is not validated on hard ones.
3. Split the labels by scenario (never by episode), read only the tuning split while you edit, and
   score the held-out split once.
4. Write round 1 as the judge you use today, then move every rule you can state exactly (amounts,
   tool calls, saved tables) into `exec` or built-in checks, and keep the rubric for the rest.
5. Change one thing per round and pass `--against` the previous receipt to see which episodes flipped.
6. When the judge disagrees with your label and `--show-misses` gives a convincing reason, re-check
   the label. Correct it only on evidence from the episode (the data, the policy), and record the change
   in its critique. A tuned judge exposing a labelling mistake is a real result, not a failure.

## Where not to trust a judge

- **A judge sees only its evidence.** In an earlier wording of the round 3 decision, scoped to
  `["user_message", "last_reply"]`, the model flagged the careful agent's correct weather refund
  ("you qualify for a full refund ... $40") as a goodwill exception: without the policy text it
  could not know the refund was owed. Adding `prior_tool_results` to the scope flipped that episode to
  PASS and changed nothing else. Give a judge at least the context the agent had.
- **A decision model is not automatically cheaper or better.** Here 40 decision calls cost $0.0024, but
  the decision still over-flagged replies like "the remaining $12.50 will be refunded to you". In
  another team's trial a decision model cost more than the rubric it replaced and passed a wrong answer.
  Measure it against labels like any other judge.

## Gotchas

- Use a judge that returns clean JSON; one that writes prose before the JSON fails scoring with exit `2`.
- The receipt names only the outer `all` when a composed check fails. To see which child failed, regrade
  once with the children as top-level `[[assertions]]`.
- Rubric and decision reasons are not in the receipt. They are in `frozen/regrade-cache/judge-cache/*.json`
  and `decision-cache/*.json`, keyed by content hash; `score.py --show-misses` matches them to episodes
  by token counts and says when it cannot.
- `frozen-run.tgz` is a normal `rsim run` output directory with the per-turn SQLite snapshots
  (`world_snapshot_hex`) blanked to keep it small. `regrade` still works; `rsim fork` on these packs would not.
