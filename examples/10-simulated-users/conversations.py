"""Per-scenario results from an rsim run: passes out of k trials, mean turns, and which checks failed.

Usage: python3 conversations.py [RUN_DIR] [SPEC]     (defaults: .rsim-out suite.toml)

Sets come from the `set = "..."` lines of SPEC, in the order they first appear. PASS^k for a set is the
share of its scenarios that passed on every trial. The last line is about the simulated user, not the
agent: what the LLM driver cost, and how often it wrote DONE inside a sentence instead of on its own.
"""
import json
import re
import sys
from collections import defaultdict
from pathlib import Path

run_dir = Path(sys.argv[1] if len(sys.argv) > 1 else ".rsim-out")
spec = Path(sys.argv[2] if len(sys.argv) > 2 else "suite.toml")
names = {v["variant_id"]: v["variant_name"] for v in json.loads((run_dir / "report.json").read_text())["variants"]}
episodes = [json.loads(line) for line in (run_dir / "episodes.jsonl").read_text().splitlines()]

scenario_set, current = {}, None
for line in spec.read_text().splitlines():
    if line.strip() == "[[scenarios]]":
        current = None
    elif m := re.match(r'id = "(.+)"', line):
        current = current or m.group(1)
    elif (m := re.match(r'set = "(.+)"', line)) and current:
        scenario_set[current] = m.group(1)
order = list(dict.fromkeys(scenario_set.values()))
seen = {e["scenario_id"] for e in episodes}
if any(s not in scenario_set for s in seen):
    order.append("(no set)")
    scenario_set.update({s: "(no set)" for s in seen if s not in scenario_set})

by = defaultdict(list)
for ep in episodes:
    by[(ep["variant_id"], ep["scenario_id"])].append(ep)

W = 44
print(f"{'SET':<15}{'SCENARIO':<26}" + "".join(f"{names[v]:>{W}}" for v in names))
summary = defaultdict(lambda: [0, 0])
for set_name in order:
    for sid in sorted(s for s, n in scenario_set.items() if n == set_name and s in seen):
        cells = []
        for v in names:
            eps = by[(v, sid)]
            passed = sum(e["grade"]["passed"] for e in eps)
            turns = sum(len(e["turns"]) for e in eps) / max(len(eps), 1)
            failed = sorted({a["label"] for e in eps for a in e["grade"]["assertions"] if not a["passed"]})
            summary[(v, set_name)][0] += bool(eps) and passed == len(eps)
            summary[(v, set_name)][1] += 1
            cells.append(f"{f'{passed}/{len(eps)} {turns:.1f} turns' + (' ' + ','.join(failed) if failed else ''):>{W}}")
        print(f"{set_name:<15}{sid:<26}" + "".join(cells))

print()
print(f"{'SET':<15}" + "".join(f"{names[v] + ' PASS^k':>{W}}" for v in names))
for set_name in order:
    print(f"{set_name:<15}" + "".join(f"{'%d/%d' % tuple(summary[(v, set_name)]):>{W}}" for v in names))

driven = [e for e in episodes if e.get("simulator_cost_usd", 0) > 0]
run_on = [e for e in driven if any("DONE" in t["user_message"] and t["user_message"].strip() != "DONE" for t in e["turns"])]
print()
print(f"simulated-user driver: {len(driven)} conversations, ${sum(e['simulator_cost_usd'] for e in driven):.4f}"
      f" of ${sum(e['cost_usd'] for e in episodes):.4f} total; wrote DONE inside a sentence in {len(run_on)}")
