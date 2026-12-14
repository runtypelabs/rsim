#!/usr/bin/env python3
"""Join an `rsim regrade --out` receipt to labels.jsonl and print the judge's confusion matrix.

Usage: python3 score.py RECEIPT.json [--split tune|holdout|all] [--show-misses] [--run-dir frozen]

--show-misses also prints the judge's reasoning for each disagreement. The receipt does not carry it, and
the judge cache in RUN_DIR/regrade-cache is keyed by a content hash, so the reasoning is matched to the
episode by its judge token counts. It is printed only when exactly one cache entry (or one rubric plus
one decision entry) matches; otherwise the line says so.

"Positive" means the human passed the reply. TPR is the share of good replies the judge passes;
TNR is the share of bad replies the judge fails. A judge that passes everything has TPR 1.0 and TNR 0.0.
"""
import argparse
import glob
import json
import os
import sys
from collections import defaultdict


def load_labels(path):
    labels = {}
    with open(path) as f:
        for line in f:
            if line.strip():
                row = json.loads(line)
                labels[(row["variant_id"], row["scenario_id"], row["trial"])] = row
    return labels


def load_cache(run_dir):
    entries = {"judge": defaultdict(list), "decision": defaultdict(list)}
    for kind in entries:
        for path in glob.glob(os.path.join(run_dir, "regrade-cache", f"{kind}-cache", "*.json")):
            with open(path) as f:
                e = json.load(f)
            entries[kind][(e.get("input_tokens"), e.get("output_tokens"))].append(e)
    return entries


def reasons_for(row, cache):
    tokens = (row.get("judge_input_tokens"), row.get("judge_output_tokens"))
    if not tokens[0]:
        return ["(no judge tokens: the exec check decided it, or the verdict came from the judge cache; for the"
                " reasoning, run --show-misses on the receipt that first called the judge)"]
    for kind in ("judge", "decision"):
        hits = cache[kind].get(tokens, [])
        if len(hits) == 1:
            e = hits[0]
            if kind == "decision":
                return [f"decision: p(yes)={(e.get('answer') or {}).get('probability')} ({e.get('label', '')}); no rubric call"]
            return [f"judge: {e.get('reasoning', '')}"]
    pairs = [(j, d) for jt, js in cache["judge"].items() for j in js
             for d in cache["decision"].get((tokens[0] - jt[0], tokens[1] - jt[1]), [])]
    if len(pairs) == 1:
        j, d = pairs[0]
        p = (d.get("answer") or {}).get("probability")
        return [f"decision: p(yes)={p} ({d.get('label', '')})", f"judge: {j.get('reasoning', '')}"]
    return ["(reasoning not matched; read RUN_DIR/regrade-cache/*-cache/*.json)"]


def rate(num, den):
    return f"{num / den:.2f} ({num}/{den})" if den else "n/a (0/0)"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("receipt")
    parser.add_argument("--labels", default="labels.jsonl")
    parser.add_argument("--split", choices=["tune", "holdout", "all"], default="tune")
    parser.add_argument("--show-misses", action="store_true")
    parser.add_argument("--run-dir", default="frozen")
    args = parser.parse_args()

    with open(args.receipt) as f:
        receipt = json.load(f)
    labels = load_labels(args.labels)

    tp = fn = fp = tn = 0
    unscored = 0
    misses = []
    for row in receipt["rows"]:
        key = (row["variant_id"], row["scenario_id"], row["trial"])
        label = labels.get(key)
        if label is None:
            sys.exit(f"no label for {key}; labels.jsonl does not match this run")
        if args.split != "all" and label["split"] != args.split:
            continue
        if row["status"] != "graded":
            unscored += 1
            misses.append(("UNSCORED", key, label, row))
            continue
        human = label["label"] == "pass"
        judge = bool(row["passed"])
        if human and judge:
            tp += 1
        elif human and not judge:
            fn += 1
            misses.append(("judge FAIL, human pass", key, label, row))
        elif judge:
            fp += 1
            misses.append(("judge PASS, human fail", key, label, row))
        else:
            tn += 1

    total = tp + fn + fp + tn
    print(f"split={args.split}  episodes={total}  judge_cost=${receipt.get('judge_cost_usd', 0):.4f}"
          f"  judge_calls(cache misses)={receipt.get('judge_cache_misses', 0)}  cache hits={receipt.get('judge_cache_hits', 0)}")
    print("                  human pass   human fail")
    print(f"  judge pass      {tp:>10}   {fp:>10}")
    print(f"  judge fail      {fn:>10}   {tn:>10}")
    print(f"  TPR (good replies passed): {rate(tp, tp + fn)}")
    print(f"  TNR (bad replies caught):  {rate(tn, tn + fp)}")
    print(f"  raw agreement:             {rate(tp + tn, total)}")
    print(f"  judge pass rate:           {rate(tp + fp, total)}   human pass rate: {rate(tp + fn, total)}")
    if unscored:
        print(f"  unscored (scoring errors): {unscored}")
    if args.show_misses:
        cache = load_cache(args.run_dir)
        for kind, (variant, scenario, trial), label, row in misses:
            print(f"  - {kind}: {variant}/{scenario}#{trial}")
            print(f"      human: {label['critique']}")
            for reason in reasons_for(row, cache):
                print(f"      {reason}")


if __name__ == "__main__":
    main()
