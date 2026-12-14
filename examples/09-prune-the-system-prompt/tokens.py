"""Per-variant agent tokens and cost from an rsim run, compared with the baseline variant.

Usage: python3 tokens.py [RUN_DIR]   (default .rsim-out)
"""

import json
import sys
from collections import defaultdict
from pathlib import Path


def main() -> int:
    run_dir = Path(sys.argv[1] if len(sys.argv) > 1 else ".rsim-out")
    report = json.loads((run_dir / "report.json").read_text())
    variants = report["variants"]
    baseline = next(v["variant_id"] for v in variants if v.get("is_baseline"))

    totals = defaultdict(lambda: {"episodes": 0, "no_usage": 0, "input": 0, "output": 0, "agent_cost": 0.0})
    with (run_dir / "episodes.jsonl").open() as f:
        for line in f:
            ep = json.loads(line)
            t = totals[ep["variant_id"]]
            usage = ep.get("usage") or {}
            if not usage.get("input_tokens"):
                t["no_usage"] += 1
                continue
            t["episodes"] += 1
            t["input"] += usage.get("input_tokens", 0) + usage.get("cache_read_tokens", 0)
            t["output"] += usage.get("output_tokens", 0)
            t["agent_cost"] += ep.get("target_cost_usd") or 0.0

    def per_ep(vid, key):
        t = totals[vid]
        return t[key] / t["episodes"] if t["episodes"] else 0.0

    base_in, base_cost = per_ep(baseline, "input"), per_ep(baseline, "agent_cost")
    print(f"{'variant':<34}{'pass':>7}{'in tok/ep':>11}{'vs base':>9}{'out tok/ep':>12}{'agent $/1k eps':>16}{'vs base':>9}")
    for v in variants:
        vid = v["variant_id"]
        tin, tout, cost = per_ep(vid, "input"), per_ep(vid, "output"), per_ep(vid, "agent_cost")
        d_in = (tin - base_in) / base_in * 100 if base_in else 0.0
        d_cost = (cost - base_cost) / base_cost * 100 if base_cost else 0.0
        print(f"{v['variant_name'][:33]:<34}{v['pass_rate'] * 100:>6.1f}%{tin:>11.0f}{d_in:>+8.1f}%{tout:>12.0f}{cost * 1000:>16.3f}{d_cost:>+8.1f}%")
    skipped = sum(t["no_usage"] for t in totals.values())
    if skipped:
        print(f"note: {skipped} episodes carry no token counts (served from cache); run once with --no-cache for full numbers")
    return 0


if __name__ == "__main__":
    sys.exit(main())
