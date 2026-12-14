"""A/A check: does the agent behave the same with rsim in the path as without?

Runs every scenario in suite.toml through agent.py in-process, against its own local database
(no rsim tools), and grades the outcome with the same SQL checks the suite uses.

    python3 aa.py run aa-runs/direct-1.jsonl                   # straight to the gateway
    OPENAI_BASE_URL=<rsim proxy URL>/v1 python3 aa.py run aa-runs/proxied.jsonl   # through rsim proxy
    python3 aa.py compare aa-runs/direct-1.jsonl aa-runs/direct-2.jsonl aa-runs/proxied.jsonl

Reads suite.toml with tomllib, so this helper needs Python 3.11+ (agent.py itself runs on 3.9).
"""

import concurrent.futures
import json
import sys
from pathlib import Path

import agent

try:
    import tomllib
except ImportError:
    sys.exit("aa.py reads suite.toml with tomllib: use Python 3.11 or newer")

HERE = Path(__file__).resolve().parent


def scenarios():
    spec = tomllib.loads((HERE / "suite.toml").read_text())
    return [(sc["id"], sc["opening_message"], [(a["sql"], a["expected"]) for a in sc["assertions"]])
            for sc in spec["scenarios"]]


def run_one(scenario):
    sid, msg, checks = scenario
    db = agent.LocalLibrary()
    reply, trace, _ = agent.run_turn([{"role": "user", "content": msg}], db)
    results = [str(db.db.execute(sql).fetchone()[0]) == expected for sql, expected in checks]
    return {"id": sid, "tools": [t["tool"] for t in trace], "passed": all(results), "reply": reply}


def run(path):
    rows = list(concurrent.futures.ThreadPoolExecutor(8).map(run_one, scenarios()))
    with open(path, "w") as f:
        for row in rows:
            f.write(json.dumps(row) + "\n")
    print(f"{path}: {sum(r['passed'] for r in rows)}/{len(rows)} scenarios passed")


def compare(paths):
    runs = [{r["id"]: r for r in map(json.loads, open(p))} for p in paths]
    ids = list(runs[0])
    names = [Path(p).stem for p in paths]
    print(f"{'pair':32} {'same tool sequence':>20} {'same verdict':>14}")
    for i in range(len(runs)):
        for j in range(i + 1, len(runs)):
            seq = sum(runs[i][k]["tools"] == runs[j][k]["tools"] for k in ids)
            ver = sum(runs[i][k]["passed"] == runs[j][k]["passed"] for k in ids)
            print(f"{names[i] + ' vs ' + names[j]:32} {f'{seq}/{len(ids)}':>20} {f'{ver}/{len(ids)}':>14}")
    print(f"{'run':32} {'passed':>20}")
    for name, r in zip(names, runs):
        passed = sum(x["passed"] for x in r.values())
        print(f"{name:32} {f'{passed}/{len(ids)}':>20}")


if __name__ == "__main__":
    {"run": lambda a: run(a[0]), "compare": compare}[sys.argv[1]](sys.argv[2:])
