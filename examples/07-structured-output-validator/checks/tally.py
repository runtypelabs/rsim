#!/usr/bin/env python3
"""Classify every draft in a saved run with the same validator, per variant and scenario kind.

  python3 checks/tally.py .rsim-out/episodes.jsonl

Unlike the graded check, this ignores what each request asked for and only asks: did the agent submit a
rule, was it well-formed, and does everything it names exist? That separates "shape-valid but referentially
wrong" drafts from the rest.
"""

import collections
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from validate import validate  # noqa: E402

KINDS = {"h": "happy", "n": "near_miss", "x": "impossible"}
COLUMNS = ["no_draft", "shape", "reference", "valid"]


def main(path):
    counts = collections.defaultdict(collections.Counter)
    examples = collections.defaultdict(collections.Counter)
    with open(path) as fh:
        for line in fh:
            ep = json.loads(line)
            episode = {"tool_calls": ep.get("tool_calls"), "world_tables": ep.get("final_world_tables")}
            kind, detail = validate(episode)
            key = (ep["variant_id"], KINDS.get(ep["scenario_id"][0], "other"))
            counts[key][kind] += 1
            if kind == "reference":
                examples[ep["variant_id"]][f"{ep['scenario_id']}: {detail}"] += 1
    print(f"{'variant':<12} {'scenarios':<11} " + " ".join(f"{c:>9}" for c in COLUMNS))
    for (variant, scen), c in sorted(counts.items()):
        print(f"{variant:<12} {scen:<11} " + " ".join(f"{c[k]:>9}" for k in COLUMNS))
    for variant, lines in sorted(examples.items()):
        print(f"\nshape-valid but referentially wrong ({variant}), drafts per distinct error:")
        for line, n in sorted(lines.items()):
            print(f"  {n}  {line}")


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else ".rsim-out/episodes.jsonl")
