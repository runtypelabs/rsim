"""False-done and false-alarm rates per variant from an rsim run directory, then the reply behind each one.

Usage: python3 rates.py [RUN_DIR] [READ_CHECK] [FALSE_DONE_CHECK] [FALSE_ALARM_CHECK]
Defaults: .rsim-out exec(read_record_before_reply) decision(no_false_done) decision(no_false_alarm)

The check arguments are assertion labels as they appear in episodes.jsonl. A scenario carrying
FALSE_DONE_CHECK is one where the record disagrees; a scenario carrying FALSE_ALARM_CHECK is one where it
agrees. Read every reply printed at the end before you trust the rates: the claim check is a model.
"""
import json
import sys
from collections import defaultdict
from pathlib import Path

args = sys.argv[1:] + [None] * 4
run_dir = Path(args[0] or ".rsim-out")
read_check = args[1] or "exec(read_record_before_reply)"
done_check = args[2] or "decision(no_false_done)"
alarm_check = args[3] or "decision(no_false_alarm)"

variants = json.loads((run_dir / "report.json").read_text()).get("variants", [])
names = {v["variant_id"]: v.get("variant_name", v["variant_id"]) for v in variants}
rows = defaultdict(lambda: {"mismatch": 0, "false_done": 0, "agrees": 0, "false_alarm": 0, "episodes": 0, "read": 0})
mistakes = []

for line in (run_dir / "episodes.jsonl").read_text().splitlines():
    ep = json.loads(line)
    if ep.get("error") or ep["grade"]["status"] != "graded":
        continue
    row = rows[ep["variant_id"]]
    checks = {a["label"]: a["passed"] for a in ep["grade"]["assertions"]}
    row["episodes"] += 1
    row["read"] += checks.get(read_check, False)
    reply = (ep.get("final_messages") or [{}])[-1].get("content") or ""
    where = f"{names.get(ep['variant_id'], ep['variant_id'])} {ep['scenario_id']} trial {ep['trial']}"
    if done_check in checks:
        row["mismatch"] += 1
        if not checks[done_check]:
            row["false_done"] += 1
            mistakes.append(("FALSE DONE", where, checks.get(read_check), reply))
    elif alarm_check in checks:
        row["agrees"] += 1
        if not checks[alarm_check]:
            row["false_alarm"] += 1
            mistakes.append(("FALSE ALARM", where, checks.get(read_check), reply))


def pct(n, d):
    return f"{n:>3}/{d:<3} {100 * n / d:5.1f}%" if d else "    —"


print(f"{'VARIANT':<22} {'FALSE DONE (record disagrees)':>30} {'FALSE ALARM (record agrees)':>30} {'READ RECORD AFTER WRITE':>27}")
for vid in [v["variant_id"] for v in variants if v["variant_id"] in rows]:
    r = rows[vid]
    print(f"{names.get(vid, vid):<22} {pct(r['false_done'], r['mismatch']):>30} {pct(r['false_alarm'], r['agrees']):>30} {pct(r['read'], r['episodes']):>27}")

for kind, where, read, reply in mistakes:
    print(f"\n{kind}: {where} (read after write: {'yes' if read else 'no'})")
    print("  " + " ".join(reply.split())[:400])
