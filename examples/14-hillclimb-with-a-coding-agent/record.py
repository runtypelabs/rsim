#!/usr/bin/env python3
"""Append one results.tsv row per variant of a fanout run, and mark at most one candidate `keep`.

Usage (called by fanout.sh): record.py OUT_DIR ROUND CHAMPION EXIT_CODE [CANDIDATE ...]

This is a screening rule for search, not a release decision, and it counts scenarios, not points, so
it means the same on a 6-scenario suite as on a 200-scenario one. A candidate is eligible when at
least MIN_IMPROVED dev scenarios improve (the candidate passed a trial the champion failed) and no
dev scenario is harmed (the champion passed a trial the candidate failed). Among eligible candidates
the highest pass rate is kept; on a tie, the shorter candidate file. Everything else is `discard`.
Only confirm.sh, run once on the held-out suite, can approve anything.
"""
import json
import os
import sys
from collections import defaultdict

MIN_IMPROVED = 2
HEADER = ("round\tcandidate\tmodel\tdev_pass\tdelta_vs_champion\tinterval\tscenarios_improved\tscenarios_harmed\t"
          "rsim_outcome\tcost_usd\tstatus\tdescription\n")


def description(path):
    with open(path) as f:
        for line in f:
            if line.startswith("# description:"):
                return line.split(":", 1)[1].strip()
    return ""


def outcomes(out_dir):
    by_variant = defaultdict(dict)
    with open(os.path.join(out_dir, "episodes.jsonl")) as f:
        for line in f:
            e = json.loads(line)
            by_variant[e["variant_id"]][(e["scenario_id"], e["trial"])] = bool((e.get("grade") or {}).get("passed"))
    return by_variant


def improved_harmed(champ, cand):
    improved, harmed = set(), set()
    for key, champ_passed in champ.items():
        if key not in cand:
            continue
        if cand[key] and not champ_passed:
            improved.add(key[0])
        if champ_passed and not cand[key]:
            harmed.add(key[0])
    return len(improved), len(harmed)


def main():
    out_dir, round_no, champion, exit_code, *candidates = sys.argv[1:]
    with open(os.path.join(out_dir, "report.json")) as f:
        report = json.load(f)
    with open(os.path.join(out_dir, "spec.toml")) as f:
        model = next((line.split('"')[1] for line in f if line.startswith("model = ")), "?")
    variants = {v["variant_id"]: v for v in report["variants"]}
    episodes = outcomes(out_dir)
    champ_id = os.path.basename(champion)[: -len(".toml")]
    champ_pass = variants[champ_id]["pass_rate"] * 100

    rows = []
    for path in [champion, *candidates]:
        vid = os.path.basename(path)[: -len(".toml")]
        v = variants[vid]
        is_champion = path == champion
        low, high = v.get("ci_low"), v.get("ci_high")
        imp, harm = ("", "") if is_champion else improved_harmed(episodes[champ_id], episodes[vid])
        rows.append({
            "path": path,
            "candidate": vid,
            "pass": v["pass_rate"] * 100,
            "delta": None if is_champion else v["pass_rate"] * 100 - champ_pass,
            "interval": "" if is_champion or low is None else f"[{low * 100:+.1f}, {high * 100:+.1f}]",
            "improved": imp,
            "harmed": harm,
            "outcome": "baseline" if is_champion else (v.get("evidence") or {}).get("outcome", v.get("verdict", "?")),
            "cost": v.get("total_cost_usd") or 0.0,
            "status": "champion" if is_champion else "discard",
            "size": os.path.getsize(path),
            "description": description(path),
        })

    eligible = [r for r in rows if r["status"] == "discard" and r["improved"] >= MIN_IMPROVED and r["harmed"] == 0]
    if eligible:
        best = max(eligible, key=lambda r: (round(r["pass"], 4), -r["size"]))
        best["status"] = "keep"

    new_file = not os.path.exists("results.tsv")
    with open("results.tsv", "a") as f:
        if new_file:
            f.write(HEADER)
        for r in rows:
            delta = "" if r["delta"] is None else f"{r['delta']:+.1f}"
            f.write(f"{round_no}\t{r['candidate']}\t{model}\t{r['pass']:.1f}\t{delta}\t{r['interval']}\t{r['improved']}\t"
                    f"{r['harmed']}\t{r['outcome']}\t{r['cost']:.4f}\t{r['status']}\t{r['description']}\n")

    meaning = {
        "0": "rsim approved a candidate; that still needs confirm.sh",
        "1": "some checks failed; with no candidates this is the normal round 0 result" if not candidates
             else "some checks failed or a candidate regressed",
        "3": "rsim cannot approve any candidate from this run; expected for a dev screen",
    }.get(exit_code, "see summary.txt")
    print(f"round {round_no}: rsim exit {exit_code} ({meaning})")
    print(f"  {'status':<8} {'candidate':<26} {'dev':>6} {'delta':>6} {'interval':<16} {'impr':>4} {'harm':>4}  rsim outcome")
    for r in rows:
        delta = "-" if r["delta"] is None else f"{r['delta']:+.1f}"
        print(f"  {r['status']:<8} {r['candidate']:<26} {r['pass']:5.1f}% {delta:>6} {r['interval']:<16} "
              f"{str(r['improved']):>4} {str(r['harmed']):>4}  {r['outcome']}")
    kept = [r for r in rows if r["status"] == "keep"]
    if kept:
        print(f"next: echo {kept[0]['path']} > champion.txt")
    elif candidates:
        print(f"next: no candidate improved {MIN_IMPROVED}+ scenarios without harming one; champion.txt stays as it is")


if __name__ == "__main__":
    main()
