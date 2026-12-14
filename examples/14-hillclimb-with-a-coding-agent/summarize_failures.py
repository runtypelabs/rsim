#!/usr/bin/env python3
"""Summarise the champion's failing dev episodes for the coding agent, before it writes hypotheses.

Usage: python3 summarize_failures.py            # latest round, current champion
       python3 summarize_failures.py runs/round-2 c07-some-candidate
       TOOLS=my_tools.json python3 summarize_failures.py

Prints: pass rate, failing scenarios grouped by how often they fail, the values the agent sent for
each tool argument that takes few distinct values (wrong formats and enum values show up here), the
read-only tools failing episodes never called, and one sample per failing scenario. Tool names and
read-only flags come from tools.json (or $TOOLS), so it works unchanged on another agent's tools.
"""
import glob
import json
import os
import sys
from collections import Counter, defaultdict


def latest_round():
    rounds = sorted(glob.glob("runs/round-*"), key=lambda p: int(p.rsplit("-", 1)[1]))
    if not rounds:
        sys.exit("no runs/round-* directory yet; run ./fanout.sh first")
    return rounds[-1]


def main():
    round_dir = sys.argv[1] if len(sys.argv) > 1 else latest_round()
    with open("champion.txt") as f:
        default_variant = os.path.basename(f.read().strip())[: -len(".toml")]
    variant = sys.argv[2] if len(sys.argv) > 2 else default_variant

    episodes = []
    with open(os.path.join(round_dir, "episodes.jsonl")) as f:
        for line in f:
            e = json.loads(line)
            if e["variant_id"] == variant:
                episodes.append(e)
    if not episodes:
        sys.exit(f"no episodes for variant {variant} in {round_dir}")

    with open(os.environ.get("TOOLS", "tools.json")) as f:
        tools = json.load(f)
    read_only = [t["name"] for t in tools if t.get("read_only")]

    failing = [e for e in episodes if not (e.get("grade") or {}).get("passed")]
    errors = [e for e in episodes if e.get("error")]
    print(f"{variant} in {round_dir}: {len(episodes) - len(failing)}/{len(episodes)} passed, {len(errors)} execution errors")

    by_scenario = Counter(e["scenario_id"] for e in failing)
    print("\nFailing scenarios (failed trials / total trials):")
    trials = Counter(e["scenario_id"] for e in episodes)
    for sid, n in by_scenario.most_common():
        print(f"  {n}/{trials[sid]}  {sid}")

    arg_values = defaultdict(Counter)
    for e in episodes:
        for call in e.get("tool_calls") or []:
            for key, value in (call.get("args") or {}).items():
                arg_values[f"{call['tool']}.{key}"][str(value)] += 1
    print("\nArgument values sent, for arguments with at most 12 distinct values (all episodes of this variant):")
    for name, counts in sorted(arg_values.items()):
        if len(counts) <= 12:
            print(f"  {name}: " + ", ".join(f"{v!r} x{n}" for v, n in counts.most_common(8)))

    never = Counter()
    for e in failing:
        called = {c["tool"] for c in e.get("tool_calls") or []}
        for tool in read_only:
            if tool not in called:
                never[tool] += 1
    print("\nFailing episodes that never called (read-only tools in tools.json):")
    for tool, n in never.most_common():
        print(f"  {tool}: {n} of {len(failing)}")

    print("\nOne sample per failing scenario:")
    seen = set()
    for e in failing:
        if e["scenario_id"] in seen:
            continue
        seen.add(e["scenario_id"])
        calls = " ".join(f"{c['tool']}({json.dumps(c.get('args') or {}, sort_keys=True)})" for c in e.get("tool_calls") or [])
        detail = "; ".join(a.get("detail", "") for a in (e.get("grade") or {}).get("assertions", []) if not a.get("passed"))
        msgs = e.get("final_messages") or []
        last = msgs[-1].get("content") if msgs else ""
        reply = " ".join((last if isinstance(last, str) else json.dumps(last)).split())[:200]
        print(f"\n[{e['scenario_id']} #{e['trial']}] {e['turns'][0]['user_message'] if e.get('turns') else ''}")
        print(f"  calls: {calls or '(none)'}")
        print(f"  check: {detail}")
        print(f"  reply: {reply}")
        if e.get("error"):
            print(f"  error: {e['error']}")


if __name__ == "__main__":
    main()
