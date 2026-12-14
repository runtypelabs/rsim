"""Build fuzzy.json: one rsim scenario per recorded reply step, graded by a decision model.

Each scenario starts from the exact context of the conversation's last recorded model call (system
prompt, customer message, the recorded tool calls and their results) so the model under test only
has to write the reply. A `decision` check then asks whether that reply reaches the same outcome for
the customer as the reply recorded in production, which is quoted in the question.

    python3 make_fuzzy_spec.py replay.toml seeds.jsonl anthropic/claude-haiku-5.5 > fuzzy.json
    python3 make_fuzzy_spec.py replay.toml seeds.jsonl <candidate> --trials 2 --budget-usd 1.5 --persona "Workspace admin"

The gateway, prices, decision model, name and current model (the baseline variant) come from the
replay spec; the third argument is the candidate model. Needs Python 3.11+ (tomllib).
Edit QUESTION for your product: it defines what "same outcome" means.
"""
import argparse
import json
import sys
import tomllib

QUESTION = """A workspace admin asked a billing assistant the question in user_message.
The reply recorded in production was:
<<<
{recorded}
>>>
Does last_reply reach the same outcome for the admin as the recorded reply? Same outcome means the same
recommendation or answer (for example: stay on the plan and buy an add-on, versus upgrade; allowed now, versus
only at renewal), the same key amounts and dates, and no claim that contradicts the recorded reply.
Ignore wording, order, formatting, tone and extra correct detail."""


def reply_of(call):
    choice = call["response"]["choices"][0]
    if choice.get("finish_reason") == "length" or choice["message"].get("tool_calls"):
        return None
    return (choice["message"].get("content") or "").strip()


def label(model):
    return model.split("/")[-1].removeprefix("claude-")


def main():
    ap = argparse.ArgumentParser(description="Write a decision-graded rsim spec for recorded reply steps.")
    ap.add_argument("spec_path", help="replay spec (TOML) with [llm], [model_pricing], decision_model, baseline variant")
    ap.add_argument("seeds_path", help="TraceSeed JSONL")
    ap.add_argument("candidate", help="candidate model id")
    ap.add_argument("--trials", type=int, default=2, help="draws per reply step and model (default 2)")
    ap.add_argument("--budget-usd", type=float, default=1.5, help="run budget in USD (default 1.5)")
    ap.add_argument("--persona", default="Workspace admin", help="who asks the recorded questions")
    args = ap.parse_args()
    spec_path, seeds_path, candidate = args.spec_path, args.seeds_path, args.candidate
    with open(spec_path, "rb") as f:
        spec = tomllib.load(f)
    current = next(v for v in spec["variants"] if v.get("is_baseline"))["model"]
    for model in (current, candidate, spec["decision_model"]):
        if model not in spec.get("model_pricing", {}):
            sys.exit(f"{spec_path}: add [model_pricing.\"{model}\"]")
    seeds = [json.loads(line) for line in open(seeds_path) if line.strip()]
    scenarios, tools = [], {}
    for n, seed in enumerate(seeds, 1):
        last = seed["recordedModelCalls"][-1]
        recorded = reply_of(last)
        if not recorded:
            continue
        for t in last["request"]["tools"]:
            fn = t["function"]
            tools.setdefault(fn["name"], {"name": fn["name"], "description": fn["description"],
                                          "read_only": True, "mode": "recorded", "input_schema": fn["parameters"]})
        context = last["request"]["messages"]
        question = next(m["content"] for m in context if m["role"] == "user")
        scenarios.append({
            "id": f"r{n:02d}",
            "name": question[:80],
            "persona": args.persona,
            "goal": "Get the same answer production gave",
            "opening_message": question,
            "max_turns": 1,
            "cluster": seed["id"],
            "trace_seed": {
                "id": seed["id"],
                "mode": "replay",
                "openingMessages": context,
                "recordedToolCalls": seed["recordedToolCalls"],
                "recordedOutcome": {"finalOutput": recorded},
            },
            "assertions": [{
                "kind": "decision",
                "name": "same_outcome_as_recorded",
                "question": QUESTION.format(recorded=recorded),
                "evidence_scope": ["user_message", "last_reply"],
                "min_probability": 0.5,
            }],
        })
    out = {
        "name": spec["name"],
        "trials": args.trials,
        "budget_usd": args.budget_usd,
        "decision_model": spec["decision_model"],
        "llm": spec["llm"],
        "model_pricing": spec["model_pricing"],
        "world": {"tools": list(tools.values())},
        "variants": [
            {"id": "production", "name": f"{label(current)} (resampled)", "is_baseline": True, "model": current,
             "system_prompt": ""},
            {"id": "candidate", "name": label(candidate), "model": candidate, "system_prompt": ""},
        ],
        "scenarios": scenarios,
    }
    json.dump(out, sys.stdout, indent=1)
    print(f"{len(scenarios)} reply steps from {len(seeds)} conversations", file=sys.stderr)


if __name__ == "__main__":
    main()
