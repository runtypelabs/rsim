# 15-ci-gate: Gate a pull request on agent regressions

> **Question:** "How do we stop a prompt or tool change merging if it makes the agent worse, without a flaky or expensive check?"

**You will learn:** how to turn rsim's exit code and `release.status` into a merge decision with four distinct outcomes, how to size a suite with `--plan` so that a pass is possible at all, how the episode cache makes a gate pay only for the candidate, and why "not enough evidence" is not a pass.
**rsim features:** `rsim run --plan --json`, `[decision] margin`, `--budget`, `--max-scenarios`, the episode cache, `release.status` in `report.json`, exit codes 0/1/2/3, `critical = true` checks
**Needs:** `AI_GATEWAY_API_KEY`, `jq`, `bash` · **Cost:** ~$0.11 for all of "Run it" · **Time:** ~2 min (longer on a slow provider day)

## The situation

You run a refund assistant for a home goods shop. Its prompt lives in `prompts/agent.md`. Each pull
request that edits it should run the agent on a fixed suite, compare it with the prompt on the target
branch, and block the merge if the agent got worse.

`suite.toml` has 64 single-turn refund requests on `anthropic/claude-haiku-5.5`, one order each, each
in its own world. `make_suite.py` generates it from a table of orders (`python3 make_suite.py`
rewrites `suite.toml`; edit the table to resize the suite). Six policy rules decide each answer. Each
scenario checks the whole refunds table with SQL, every order in the order refunds were issued, so a
refund on the wrong order, an extra refund or a wrong amount all fail: `PP-3101:34.00` for the one
expected refund, `none` when nothing may be refunded. Grading is free and deterministic. The 30
scenarios where the right answer is `none` are `critical = true`, because refunding money you do not
owe is the expensive mistake.

`[decision] margin = 0.10` asks a non-inferiority question: is the candidate no more than 10 points
worse than the baseline? Most prompt changes are not meant to raise the pass rate; they are meant
not to lower it.

`candidates/` holds three stand-ins for a pull request's version of the prompt:

| File | Change | Expected gate result |
|---|---|---|
| `warmer-tone.md` | Greets by first name, warmer tone | pass |
| `skip-policy-under-50.md` | Skips the policy check for small orders | blocked |
| `mention-timing.md` | Mentions refund timing; run as an 8-scenario draft smoke test | not enough evidence |

## Run it

From this directory:

```sh
export AI_GATEWAY_API_KEY=...

./gate.sh prompts/agent.md prompts/agent.md           # the prompt against itself: warms the baseline cache
./gate.sh prompts/agent.md candidates/warmer-tone.md
./gate.sh prompts/agent.md candidates/skip-policy-under-50.md
ON_INSUFFICIENT=warn ./gate.sh prompts/agent.md candidates/mention-timing.md --max-scenarios 8
./gate.sh prompts/agent.md candidates/mention-timing.md --max-scenarios 8
```

`gate.sh` takes the baseline prompt and the candidate prompt, copies them into `.gate/`, and runs
`suite.toml`. Extra arguments go to `rsim run`. `BUDGET` (default `0.50`) caps spend.

## What you should see

New to this output? [Reading rsim output](../README.md#reading-rsim-output) explains PASS^k, the DIRECTION labels, "independent sources", exit codes and the plan's "spend unknown" line.

The captured run, abridged (full output in `expected/`):

```text
$ ./gate.sh prompts/agent.md prompts/agent.md
pre-flight: 128 fresh episodes, 0 reused from cache, estimated fresh spend unknown (no cached trials of these cases to price from yet) (cap $0.50)
rsim exit 0, release.status=approved (baseline 96%, candidate 96%)
GATE PASS: the candidate is within the margin of the baseline.

$ ./gate.sh prompts/agent.md candidates/warmer-tone.md
pre-flight: 64 fresh episodes, 64 reused from cache, ...
rsim exit 0, release.status=approved (baseline 96%, candidate 100%)
GATE PASS: the candidate is within the margin of the baseline.

$ ./gate.sh prompts/agent.md candidates/skip-policy-under-50.md
rsim exit 1, release.status=blocked (baseline 96%, candidate 56%)
reason: 'Candidate (this change)' failed a critical check in 13 of 30 episodes.
GATE BLOCKED: regression or critical check failure. Do not merge.
  failed: change_pp_3101: actual="PP-3101:40.00" expected="PP-3101:34.00"
  failed: old_pp_3110: actual="PP-3110:28.00" expected="none"
  ...

$ ./gate.sh prompts/agent.md candidates/mention-timing.md --max-scenarios 8
pre-flight: 0 fresh episodes, 16 reused from cache, estimated fresh spend $0.0 (cap $0.50)
rsim exit 3, release.status=abstained (baseline 87%, candidate 100%)
NOT ENOUGH EVIDENCE: too few independent scenarios to approve. Not a pass.
```

The baseline is not perfect: in the captured run it explained a valid refund and then did not issue it
on 2 of 64 orders, so the same prompt scored 96% against itself. "13 of 30 episodes" counts the
candidate's 30 critical scenarios (one trial each): in the captured run 13 of them got a refund the
policy does not allow, and most change-of-mind refunds included shipping. The counts vary between
runs; the verdict did not. The smoke run did not fail anything and still did not pass the gate,
because 8 scenarios cannot show that the candidate is within 10 points. That is what exit 3 is for.

## How it works

**Exit-code policy.** `gate.sh` reads `.release.status` and `.release.reason` from
`.rsim-out/report.json` and needs exit 0 and `approved` together before it passes.

| rsim exit | `release.status` | `gate.sh` exit | Build |
|---|---|---|---|
| 0 | `approved` | 0 | green |
| 1 | `blocked` | 1 | red: regression or critical failure, do not merge |
| 3 | `abstained` | 3 | red on ready PRs, warning on drafts (`ON_INSUFFICIENT=warn`); says whether the budget ran out |
| 2 or other | any | 2 | red with "GATE BROKEN" and rsim's error: a spec, key or provider problem, not a verdict |

The free `--plan --json` pre-flight catches spec errors before any model call. If the key is missing,
the broken-gate message shows the provider error (`missing provider credential: set AI_GATEWAY_API_KEY`).

**Sizing the suite.** Run `rsim run suite.toml --plan --pricing-source none` after one `gate.sh` run
(so the prompt files exist in `.gate/`). Any decision at all needs at least 6 independent scenarios
and 10 comparable pairs; that is the floor in the smoke run's reason. Approval at a 10-point margin
needs about 29 scenarios with every one tied, and that is not enough for a real agent, because a
scenario counts as harmed if the candidate loses it even once. How many harmed scenarios approval
tolerates grows with the suite: none at 32 scenarios, 1 at 48, 2 at 64, 3 at 80.

This suite was 32 scenarios at first. A harmless candidate (`warmer-tone`) run four times on it
approved three times and abstained once, on a single scenario where the agent explained a refund
and did not issue it: "1 of 32 independent sources harmed ... Approval needs at most 0 harmed of 32
sources". At 64 scenarios the same candidate approved in all five runs, including one with a
harmed scenario. The price is about $0.025 more per gate. Add scenarios before trials: rsim counts
independent scenarios, and a second trial makes a scenario more likely to count as harmed, not less.

**What a contributor does on exit 3.** Exit 3 means the gate could not tell, not that the change
failed, and rerunning until it passes defeats the gate. Read the reason line. If it names one or two
harmed scenarios, open those episodes (the triage command below): if the candidate really did worse,
fix the change; if it is agent noise the baseline shows too, the suite is too small for the margin,
so add scenarios (or, deliberately, widen the margin) in a separate pull request and rerun the gate.
If it says the budget ran out, raise `BUDGET`.

**The smoke slice on drafts.** `--max-scenarios 8` can never approve at a 10-point margin, but it
still blocks a real regression (a critical failure exits 1), and when both sides are cached it costs
nothing (the second smoke command above: 0 fresh episodes, $0). The first smoke run cost $0.003.

**Cache reuse and budget.** Baseline episodes depend only on the baseline prompt, the suite and the
model, so after the first gate every gate reused all 64 and paid only for the candidate. "estimated
fresh spend unknown" means the plan can only price from cached trials of the same cases, and a new
candidate prompt has none, which in CI is nearly always; `--budget` (`BUDGET`) is the cap that holds. If it runs out, rsim exits 3 and `gate.sh` says so.

**The workflow.** `ci/agent-regression.yml` is a template: copy it to `.github/workflows/` and set
`EXAMPLE_DIR` and the two `paths:` filters. It runs on pull requests that touch `prompts/`, `suite.toml` or `gate.sh`, and on a push
to `main` that touches the prompt or suite, which warms the baseline cache. Until that push job has run
once, a new pull request starts cold and pays for both sides (about $0.05 here); later pushes to the
same PR, and later PRs, pay for the candidate only. The cache is saved even when the gate fails.
It also:

- skips with a notice when `AI_GATEWAY_API_KEY` is absent (fork pull requests get no secrets);
- skips with a notice when the target branch has no `prompts/agent.md` yet;
- installs `@runtypelabs/rsim@0.6.5` from GitHub Packages. Inside the runtypelabs organization
  `GITHUB_TOKEN` can read it. Any other repository needs a `RSIM_PACKAGES_TOKEN` secret with
  `read:packages` from an account that can see the package; without org access there is no install
  route, because the alternative, `cargo install --locked --path crates/rsim-cli` from a checkout,
  needs read access to the same private repository;
- writes the verdict and rounded cost to the job summary and uploads `report.html` and `report.json`.

`gate.sh` comes from the pull request branch and runs with the API key. That is fine for same-repository
pull requests. The workflow has not been run on GitHub; it was checked with `actionlint` and by reading,
and `gate.sh` was run locally for every outcome.

## Adapt it to your agent

- Edit `make_suite.py` (orders, rules, expected refunds) or replace `suite.toml` with your agent's
  world and scenarios, keeping the two variants that read `.gate/baseline.md` and `.gate/candidate.md`.
  Keep checks deterministic where you can; an LLM judge adds cost and noise to every gate.
- Mark checks whose failure is never acceptable `critical = true`. One critical failure blocks the merge.
- In the workflow, change `EXAMPLE_DIR` and the two `paths:` filters.
- To triage a red build, download the `rsim-report` artifact (or read `.rsim-out/` locally):

  ```sh
  jq -r 'select(.variant_id=="candidate" and .grade.passed==false)
    | "\(.scenario_id): \(.final_messages[-1].content | .[0:200])
       calls: \([.tool_calls[] | "\(.tool)(\(.args|tostring)) ok=\(.ok)"] | join(" "))
       end state: \(.final_world_tables.refunds // [] | tostring)"' .rsim-out/episodes.jsonl
  ```

## Gotchas

- An approval is non-inferiority, not "better". The gate only says the candidate is not more than 10
  points worse on this suite.
- A blocked result on the 8-scenario smoke slice is a real block; an abstention there is expected.
- The cache is keyed on episode inputs, so editing `[model_pricing]` or the suite reruns everything.
- Rerun `python3 make_suite.py` after editing it; the gate reads `suite.toml`, not the script.
