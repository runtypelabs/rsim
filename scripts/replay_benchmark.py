#!/usr/bin/env python3
"""Measure how well forked replays predict full agent runs, and what each costs (POSIX only).

Every episode comes from the built CLI: `rsim run` for full execution and `rsim fork` for a
continuation from a recorded baseline run. The comparison is fixed in the manifest before a run.
"""

import argparse
import collections
import concurrent.futures
import contextlib
import copy
import fractions
import http.client
import itertools
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

import control_rsim
from control_rsim import BINARY, ROOT, require
import live_rsim

MANIFEST = ROOT / "examples/replay-benchmark/benchmark.json"
# Intervention types and the fidelity each was expected to have before any measurement.
TYPES = {
    "final_output_formatting": "high",
    "final_decision_prompt": "high_when_isolated",
    "tool_argument_formatting": "context_dependent",
    "global_system_prompt": "uncertain",
    "model_replacement": "uncertain",
    "retrieval_change": "potentially_poor",
    "planning_strategy": "potentially_poor",
}
CONTROLS = ("late_positive", "early_negative")
FORKABLE = ("id", "name", "is_baseline", "system_prompt", "model")
Z_95 = 1.959963984540054
UNSCORED = ("error", "ungraded", "not_comparable", "scoring_failed")
LIVE_MAX_TRIALS = 10
LIMITS = {
    "offline": [
        "The agent is rsim's deterministic mock model following scripted rules with seeded coin flips. It is not a "
        "language model, so these results show how the harness and the fork mechanism behave, not how any real agent does.",
        "Where each change takes effect was planted by the fixture authors. Recall at a position follows from that "
        "placement and from the six tasks chosen; it is not an estimate for other tasks, agents or changes.",
        "Prices are synthetic and flat across cached and uncached input. Costs compare token volumes, not provider bills.",
        "Trials of one task differ only by the mock's seeded draws, and a fork reuses its parent's seed. Intervals and "
        "tests describe that noise for one task; they say nothing about variation between users or tasks.",
        "Where a change's effect involves no coin flip, every trial repeats one outcome. The verdict is right for that "
        "task, but its p-value and interval count repeats, not independent evidence.",
        "A regression is the predefined one-sided exact sign test at the manifest's alpha, per comparison and without "
        "multiplicity adjustment. No accuracy threshold for replay is implied.",
        "Forks start at user-turn boundaries of recorded baseline runs. Other replay modes (trace seeds, step replay) "
        "are not measured.",
    ],
    "live": [
        "One local model, a handful of trials and six synthetic tasks: differences of a few episodes are noise.",
        "Nothing is planted, so full execution is the only reference and it is itself a small sample.",
        "Model and simulator calls after a fork are resampled; provider-side state is not restored.",
        "A regression is the predefined one-sided exact sign test at the manifest's alpha, per comparison and without "
        "multiplicity adjustment. No accuracy threshold for replay is implied.",
    ],
}
UNAVAILABLE = {
    "offline": {
        "provider_caching": "No provider was called. The mock simulates a prompt cache per process, so its cached-token "
                            "counts reflect process boundaries; synthetic prices are flat so they cannot move cost.",
        "provider_latency": "The mock replies without delay. Durations are harness time only.",
        "retained_prefix_tokens": "A recorded run keeps cumulative cost per turn but not tokens per turn, so the tokens "
                                  "inside a frozen prefix are unknown. Its cost is reported; consumed tokens exclude it.",
    },
    "live": {
        "cost_usd": "Local inference has no provider price and no price was assumed. Input/output counts come from engine usage; durations are measured.",
        "provider_caching": "Episode counters cannot distinguish missing cache data from reported zeros.",
        "retained_prefix_tokens": "A recorded run keeps cumulative cost per turn but not tokens per turn, so the tokens "
                                  "inside a frozen prefix are unknown. Consumed tokens exclude it.",
    },
}


def wilson(passed, total):
    """Wilson 95% interval for a pass rate, the same formula as rsim's `stats::wilson_interval`."""
    if not total:
        return None
    rate, z2 = passed / total, Z_95 * Z_95
    denominator = 1 + z2 / total
    center = (rate + z2 / (2 * total)) / denominator
    half = Z_95 * math.sqrt((rate * (1 - rate) + z2 / (4 * total)) / total) / denominator
    return [round(max(0.0, center - half), 4), round(min(1.0, center + half), 4)]


def upper_tail(successes, total):
    """P(X >= successes) for X ~ Binomial(total, 1/2), exactly."""
    return sum(math.comb(total, k) for k in range(successes, total + 1)) / 2 ** total


def two_sided(first, second):
    """Exact two-sided sign test on discordant pair counts."""
    return min(1.0, 2 * upper_tail(max(first, second), first + second))


def frozen_turns(fraction, total_turns):
    return int(fractions.Fraction(str(fraction)) * total_turns)


def category(episode):
    """`pass`, `error`, an unscored status, or the label of the first failed check."""
    grade = episode["grade"]
    if episode.get("error"):
        return "error"
    if grade.get("status") != "graded":
        return grade.get("status") or "ungraded"
    if grade["passed"]:
        return "pass"
    return next((check["label"] for check in grade["assertions"] if not check["passed"]), "failed")


def record(arm, task, episode, priced, fraction=None, total_turns=None):
    """The compact row kept for one episode. `usage` and `cost_usd` hold only work this episode performed."""
    if episode["is_live_llm"]:
        control_rsim.verify_live_replay_usage(episode, f"{task}/{episode['variant_id']} {arm} trial {episode['trial']}")
    usage, fork = episode["usage"], episode.get("fork") or {}
    kind = category(episode)
    return {
        "arm": arm, "task": task, "variant": episode["variant_id"], "trial": episode["trial"], "fraction": fraction,
        "frozen_turns": fork.get("turn", 0), "total_turns": len(episode["turns"]) if total_turns is None else total_turns,
        "passed": kind == "pass", "category": kind, "errored": kind in UNSCORED,
        "input_tokens": usage["input_tokens"], "output_tokens": usage["output_tokens"],
        "cache_read_tokens": None if episode["is_live_llm"] else usage["cache_read_tokens"],
        "cache_write_tokens": None if episode["is_live_llm"] else usage["cache_write_tokens"],
        "cost_usd": episode["cost_usd"] if priced else None,
        "prefix_cost_usd": fork.get("prefix_cost_usd") if fork and priced else None,
        "duration_ms": episode["duration_ms"], "live": episode["is_live_llm"],
        "scope": (episode.get("provenance") or {}).get("scope"), "fork_mode": fork.get("mode"),
        "episode_id": episode["episode_id"], "base_episode_id": fork.get("base_episode_id"),
    }


def usd(rows, key="cost_usd"):
    values = [row[key] for row in rows]
    return None if any(value is None for value in values) else round(sum(values), 6)


def plus(*amounts):
    return None if any(amount is None for amount in amounts) else round(sum(amounts), 6)


def ratio(part, whole, digits=4):
    return round(part / whole, digits) if whole and part is not None else None


def tokens(rows):
    return {name: plus(*(row[name + "_tokens"] for row in rows)) for name in ("input", "output", "cache_read", "cache_write")}


def failures(rows):
    return dict(sorted(collections.Counter(row["category"] for row in rows if not row["passed"] and not row["errored"]).items()))


def modal(counts):
    return min(counts, key=lambda label: (-counts[label], label)) if counts else None


def compare(base, candidate, alpha):
    """Pair a candidate arm with the baseline by trial. A regression is the predefined one-sided exact sign test."""
    invalid = sorted({row["category"] for row in base + candidate if row["errored"]})
    if invalid:
        return {"trials": len(candidate), "passed": sum(row["passed"] for row in candidate),
                "errored": sum(row["errored"] for row in candidate), "reason": "unscored: " + ", ".join(invalid),
                "regression": None, "pass_rate": None, "effect": None, "interval": None, "p_regression": None}
    pairs = list(zip(base, candidate))
    losses = sum(before["passed"] and not after["passed"] for before, after in pairs)
    wins = sum(after["passed"] and not before["passed"] for before, after in pairs)
    passed, p_value = sum(row["passed"] for row in candidate), upper_tail(losses, losses + wins)
    return {
        "trials": len(candidate), "passed": passed, "errored": sum(row["errored"] for row in candidate),
        "pass_rate": ratio(passed, len(candidate)), "effect": round((passed - sum(row["passed"] for row in base)) / len(base), 4),
        "losses": losses, "wins": wins, "p_regression": p_value, "regression": losses > wins and p_value <= alpha,
        "interval": wilson(passed, len(candidate)),
    }


def gap(replay, full, alpha):
    """Replay estimate minus full-run estimate, paired by trial, with an exact test of whether they differ."""
    replay_only = sum(a["passed"] and not b["passed"] for a, b in zip(replay, full))
    full_only = sum(b["passed"] and not a["passed"] for a, b in zip(replay, full))
    p_value = two_sided(replay_only, full_only)
    reading = "identical" if replay_only + full_only == 0 else "systematic" if p_value <= alpha else "within_noise"
    return {"estimate": round((replay_only - full_only) / len(full), 4), "replay_only_pass": replay_only,
            "full_only_pass": full_only, "p_value": p_value, "reading": reading}


def analyze(manifest, records):
    """Apply the manifest's predefined comparison to a complete grid of records."""
    plan, mode = manifest["analysis"], manifest.get("mode", "offline")
    alpha, positions = plan["alpha"], plan["frozen_fractions"]
    grid = {}
    for row in records:
        key = (row["arm"], row["task"], row["variant"], row["fraction"])
        require(row["trial"] not in grid.setdefault(key, {}), f"Duplicate record: {key} trial {row['trial']}")
        grid[key][row["trial"]] = row

    def arm(key, trials=None):
        rows = grid.pop(key, None)
        require(rows and (trials is None or set(rows) == trials), f"Incomplete records: {key}")
        return [rows[trial] for trial in sorted(rows)]

    cells, base_rows = [], []
    for task in manifest["tasks"]:
        base = arm(("base", task["id"], task["baseline"], None))
        require(len(base) == plan["trials"], f"Incomplete baseline: {task['id']}")
        base_rows += base
        trials = {row["trial"] for row in base}
        for item in task["interventions"]:
            cell_key = task["id"], item["variant"]
            full = arm(("full", *cell_key, None), trials)
            full_usd = usd(full)
            cell = {"task": task["id"], "variant": item["variant"], "type": item["type"], "expected_fidelity": TYPES[item["type"]],
                    **{key: item[key] for key in ("control", "effect_turn") if key in item},
                    "baseline": {"trials": len(base), "passed": sum(row["passed"] for row in base)},
                    "full": {**compare(base, full, alpha), "failure_categories": failures(full), "cost_usd": full_usd,
                             "tokens": tokens(full), "episode_ms_sum": sum(row["duration_ms"] for row in full)},
                    "replay": []}
            for fraction in positions:
                rows = arm(("replay", *cell_key, fraction), trials)
                frozen = sorted({row["frozen_turns"] for row in rows})
                result, marginal = compare(base, rows, alpha), usd(rows)
                reason = cell["full"].get("reason") or result.get("reason")
                if reason:
                    result.update(reason=reason, regression=None, p_regression=None, interval=None)
                if mode == "offline" and fraction == 0:
                    keys = ("passed", "category", "input_tokens", "output_tokens", "cost_usd")
                    cell["zero_prefix_matches"] = not reason and all(
                        row["frozen_turns"] == row["prefix_cost_usd"] == 0 and all(row[k] == ref[k] for k in keys)
                        for row, ref in zip(rows, full))
                cell["replay"].append({
                    "fraction": fraction, "frozen_turns": frozen[0] if len(frozen) == 1 else None, **result,
                    "gap": None if reason else gap(rows, full, alpha),
                    "covers_full": None if reason else result["interval"][0] <= cell["full"]["pass_rate"] <= result["interval"][1],
                    "failure_categories": failures(rows),
                    # INVARIANT: marginal is work the forks performed; the retained prefix was paid for by the base run.
                    "cost": {"marginal_usd": marginal, "retained_prefix_usd": usd(rows, "prefix_cost_usd"),
                             "full_marginal_usd": full_usd, "marginal_ratio": ratio(marginal, full_usd),
                             "frozen_turn_fraction": ratio(sum(r["frozen_turns"] for r in rows), sum(r["total_turns"] for r in rows))},
                    "tokens": tokens(rows), "episode_ms_sum": sum(row["duration_ms"] for row in rows)})
            cells.append(cell)
    require(not grid, f"Unexpected records: {sorted(grid, key=str)[:3]}")
    require(cells, "No comparisons to analyze")

    base_usd, full_usd = usd(base_rows), plus(*(cell["full"]["cost_usd"] for cell in cells))
    totals = {
        "base_acquisition": {"episodes": len(base_rows), "usd": base_usd, "tokens": tokens(base_rows),
                             "episode_ms_sum": sum(row["duration_ms"] for row in base_rows)},
        "full": {"marginal_usd": full_usd, "total_usd": plus(base_usd, full_usd), "tokens": add_tokens(c["full"] for c in cells),
                 "episode_ms_sum": sum(cell["full"]["episode_ms_sum"] for cell in cells)},
        "replay": [],
    }
    summary_positions = []
    for index, fraction in enumerate(positions):
        entries = [(cell, cell["replay"][index]) for cell in cells]
        marginal = plus(*(entry["cost"]["marginal_usd"] for _, entry in entries))
        frozen = [entry["cost"]["frozen_turn_fraction"] for _, entry in entries]
        frozen = [value for value in frozen if value is not None]
        totals["replay"].append({
            "fraction": fraction, "marginal_usd": marginal,
            "retained_prefix_usd": plus(*(entry["cost"]["retained_prefix_usd"] for _, entry in entries)),
            "total_usd": plus(base_usd, marginal), "marginal_ratio": ratio(marginal, full_usd),
            "frozen_turn_fraction": ratio(sum(frozen), len(frozen)), "tokens": add_tokens(entry for _, entry in entries),
            "episode_ms_sum": sum(entry["episode_ms_sum"] for _, entry in entries)})
        summary_positions.append(position(fraction, entries, manifest["tasks"]))

    return {
        "benchmark": manifest["name"], "mode": mode, "labels": manifest["labels"], "analysis": plan,
        "episodes": {"base": len(base_rows), "full": sum(c["full"]["trials"] for c in cells),
                     "replay": sum(entry["trials"] for c in cells for entry in c["replay"]),
                     "errored": sum(row["errored"] for row in records)},
        "positions": summary_positions, "totals": totals, "by_type": by_type(cells, positions),
        "controls": controls(cells, mode), "cells": cells,
        "unavailable": [{"measure": measure, "reason": reason} for measure, reason in sorted(UNAVAILABLE[mode].items())],
        "limits": LIMITS[mode],
    }


def add_tokens(entries):
    counts = [entry["tokens"] for entry in entries]
    return {name: plus(*(row[name] for row in counts)) for name in ("input", "output", "cache_read", "cache_write")}


def flags(entries):
    """Split comparisons by who identified a regression. Full execution is the reference for the denominators."""
    names = {(True, True): "also_identified_by_replay", (True, False): "missed_by_replay",
             (False, True): "replay_only", (False, False): "neither"}
    groups = {name: [] for name in (*names.values(), "unscored")}
    for cell, entry in entries:
        pair = {"task": cell["task"], "variant": cell["variant"]}
        if entry["regression"] is None:
            groups["unscored"].append({**pair, "reason": entry["reason"]})
        else:
            groups[names[cell["full"]["regression"], entry["regression"]]].append(pair)
    return groups


def position(fraction, entries, tasks):
    groups = flags(entries)
    entries = [(cell, entry) for cell, entry in entries if entry["regression"] is not None]
    both, missed, alarms, neither = (len(groups[name]) for name in
                                     ("also_identified_by_replay", "missed_by_replay", "replay_only", "neither"))
    ranking = collections.Counter()
    for task in tasks:
        scored = [(cell["full"]["passed"], entry["passed"]) for cell, entry in entries if cell["task"] == task["id"]]
        for (full_a, replay_a), (full_b, replay_b) in itertools.combinations(scored, 2):
            if full_a == full_b:
                ranking["tied_in_full"] += 1
            elif replay_a == replay_b:
                ranking["tied_in_replay"] += 1
            else:
                ranking["concordant" if (full_a > full_b) == (replay_a > replay_b) else "discordant"] += 1
    pairs = ranking["concordant"] + ranking["discordant"] + ranking["tied_in_replay"]
    kinds = collections.Counter()
    for cell, entry in entries:
        if cell["full"]["failure_categories"]:
            seen = modal(entry["failure_categories"])
            kinds["replay_saw_no_failure" if seen is None else
                  "same" if seen == modal(cell["full"]["failure_categories"]) else "different"] += 1
    failed = sum(kinds.values())
    covered = sum(entry["covers_full"] for _, entry in entries)
    readings = collections.Counter(entry["gap"]["reading"] for _, entry in entries)
    return {
        "fraction": fraction,
        "regressions": {"identified_by_full": both + missed, "also_identified_by_replay": both, "missed_by_replay": missed,
                        "replay_only": alarms, "neither": neither, "recall": ratio(both, both + missed),
                        "false_reassurance": ratio(missed, missed + neither)},
        "unscored": groups["unscored"], "missed": groups["missed_by_replay"], "false_alarms": groups["replay_only"],
        "ranking": {"pairs": pairs, "concordant": ranking["concordant"], "discordant": ranking["discordant"],
                    "tied_in_replay": ranking["tied_in_replay"], "tied_in_full": ranking["tied_in_full"],
                    "agreement": ratio(ranking["concordant"], pairs)},
        "failure_categories": {"cells_with_full_failures": failed, "same": kinds["same"], "different": kinds["different"],
                               "replay_saw_no_failure": kinds["replay_saw_no_failure"], "agreement": ratio(kinds["same"], failed)},
        "coverage": {"covered": covered, "cells": len(entries), "rate": ratio(covered, len(entries))},
        "effect_gap": {name: readings[name] for name in ("identical", "within_noise", "systematic")},
    }


def by_type(cells, positions):
    rows = []
    for kind, expected in TYPES.items():
        members = [cell for cell in cells if cell["type"] == kind]
        if members:
            counts = []
            for index, fraction in enumerate(positions):
                groups = flags((cell, cell["replay"][index]) for cell in members)
                both, missed = len(groups["also_identified_by_replay"]), len(groups["missed_by_replay"])
                counts.append({"fraction": fraction, "identified_by_full": both + missed, "also_identified_by_replay": both,
                               "missed_by_replay": missed, "replay_only": len(groups["replay_only"]), "unscored": len(groups["unscored"])})
            rows.append({"type": kind, "expected_fidelity": expected, "cells": len(members), "positions": counts})
    return rows


def controls(cells, mode):
    """Planted checks that make the other results interpretable: replay must catch the late change and miss the early one."""
    if mode == "live":
        return {"ok": None, "checks": [], "failures": [], "reason": "No planted controls: effects are not known in advance."}
    checks = []
    problems = [f"{c['task']}/{c['variant']}: zero-prefix replay differs from full execution"
                for c in cells if not c.get("zero_prefix_matches")]
    for cell in (cell for cell in cells if "control" in cell):
        name = f"{cell['task']}/{cell['variant']}"
        expected = [(None, cell["full"], "identified")]
        if cell["control"] == "early_negative" and not any(
                entry["frozen_turns"] is not None and entry["frozen_turns"] > cell["effect_turn"] for entry in cell["replay"]):
            problems.append(f"{name}: no position freezes turn {cell['effect_turn']}, so the early control tests nothing")
        for entry in cell["replay"]:
            frozen = entry["frozen_turns"]
            late = cell["control"] == "early_negative" and (frozen is None or frozen > cell["effect_turn"])
            expected.append((entry["fraction"], entry, "missed" if late else "identified"))
        for fraction, entry, want in expected:
            seen = {True: "identified", False: "missed", None: "unscored"}[entry["regression"]]
            checks.append({"task": cell["task"], "variant": cell["variant"], "control": cell["control"], "fraction": fraction,
                           "expected": want, "observed": seen, "ok": seen == want})
            if seen != want:
                where = "full execution" if fraction is None else f"replay at {fraction:.0%} frozen"
                problems.append(f"{name} ({cell['control']}): {where} {seen} the planted regression, expected {want}")
    result = {"ok": not problems, "checks": checks, "failures": problems, "zero_prefix_cells": len(cells)}
    if not checks:
        result["reason"] = "Task subset excludes planted controls; only zero-prefix equivalence was checked."
    return result


def render(summary):
    """Markdown tables of a summary, with every rate next to its counts."""
    def pct(value):
        return "n/a" if value is None else f"{value:.0%}"

    def money(value):
        return "unavailable" if value is None else f"${value:.4f}"

    def elapsed(ns):
        return f"{ns / 1e9:.3f} s" if ns is not None else "unavailable"

    def table(header, rows):
        lines = ["| " + " | ".join(header) + " |", "|" + "---|" * len(header)]
        return lines + ["| " + " | ".join(str(value) for value in row) + " |" for row in rows] + [""]

    plan, totals, episodes = summary["analysis"], summary["totals"], summary["episodes"]
    out = [f"# Replay fidelity and cost: {summary['benchmark']}", "",
           f"Mode: {summary['mode']}. Model: {summary['labels']['model']}. Prices: {summary['labels']['prices']}.", "",
           f"{len(summary['cells'])} comparisons, {summary['cells'][0]['baseline']['trials']} trials each: "
           f"{episodes['base']} baseline runs, {episodes['full']} full candidate runs and {episodes['replay']} fork "
           f"continuations ({episodes['errored']} errored). A regression is a one-sided exact sign test at "
           f"alpha {plan['alpha']} against the baseline runs.", "",
           "## Regressions found by full execution that replay missed", ""]
    out += table(["Frozen", "Found by full", "Also found by replay", "Missed by replay", "Replay only", "Recall",
                  "False reassurance", "Missed comparisons"],
                 [[pct(p["fraction"]), p["regressions"]["identified_by_full"], p["regressions"]["also_identified_by_replay"],
                   p["regressions"]["missed_by_replay"], p["regressions"]["replay_only"], pct(p["regressions"]["recall"]),
                   pct(p["regressions"]["false_reassurance"]) + f" ({p['regressions']['missed_by_replay']}/"
                   f"{p['regressions']['missed_by_replay'] + p['regressions']['neither']})",
                   ", ".join(f"{m['task']}/{m['variant']}" for m in p["missed"]) or "none"] for p in summary["positions"]])
    out += [f"- {pct(p['fraction'])} frozen: excluded {item['task']}/{item['variant']} ({item['reason']})"
            for p in summary["positions"] for item in p["unscored"]]
    out += ["Recall is the share of full-run regressions replay also found. False reassurance is the share of comparisons "
            "replay did not flag in which full execution found a regression.", "", "## Agreement with full execution", ""]
    out += table(["Frozen", "Ranking pairs agreed", "Failure category agreed", "Interval covers full pass rate",
                  "Effect gap: identical / within noise / systematic"],
                 [[pct(p["fraction"]), f"{p['ranking']['concordant']}/{p['ranking']['pairs']}",
                   f"{p['failure_categories']['same']}/{p['failure_categories']['cells_with_full_failures']}",
                   f"{p['coverage']['covered']}/{p['coverage']['cells']}",
                   " / ".join(str(p["effect_gap"][name]) for name in ("identical", "within_noise", "systematic"))]
                  for p in summary["positions"]])
    base, full = totals["base_acquisition"], totals["full"]
    out += ["## Measured cost", "",
            f"Base acquisition (the {base['episodes']} recorded baseline runs both approaches need): {money(base['usd'])}, "
            f"{base['tokens']['input']} input and {base['tokens']['output']} output tokens, {base['episode_ms_sum']} summed episode ms.", "",
            f"Base and full candidates ran together: {elapsed(totals.get('base_and_full_elapsed_ns'))} wall time.", ""]
    out += table(["Approach", "New work", "Retained prefix (equivalent per fork, summed; not consumed)", "Total with base", "New work vs full",
                  "Turns frozen", "Input tokens", "Output tokens", "Sum of episode times", "Batch wall time"],
                 [["Full execution", money(full["marginal_usd"]), "n/a", money(full["total_usd"]), "100%", "0%",
                   full["tokens"]["input"], full["tokens"]["output"], f"{full['episode_ms_sum']} ms", "joint with base"]]
                 + [[f"Replay, {pct(row['fraction'])} frozen", money(row["marginal_usd"]), money(row["retained_prefix_usd"]),
                     money(row["total_usd"]), pct(row["marginal_ratio"]), pct(row["frozen_turn_fraction"]),
                     row["tokens"]["input"], row["tokens"]["output"], f"{row['episode_ms_sum']} ms", elapsed(row.get('elapsed_ns'))] for row in totals["replay"]])
    out += ["## By intervention type", ""]
    out += table(["Change", "Expected fidelity", "Comparisons"] + [f"{pct(f)} frozen" for f in plan["frozen_fractions"]],
                 [[row["type"], row["expected_fidelity"], row["cells"]]
                  + [f"{p['also_identified_by_replay']}/{p['identified_by_full']} found"
                     + (f", {p['replay_only']} replay only" if p["replay_only"] else "") for p in row["positions"]]
                  for row in summary["by_type"]])
    out += ["Each row reflects the turns at which these fixtures planted that kind of change, not a property of the kind.", "",
            "## Every comparison", "", "Passed trials, with `R` where a regression was identified.", ""]
    out += table(["Task", "Candidate", "Change", "Baseline", "Full"] + [pct(f) for f in plan["frozen_fractions"]],
                 [[c["task"], c["variant"] + (f" ({c['control']} control)" if "control" in c else ""), c["type"],
                   c["baseline"]["passed"]] + ["unscored" if arm["regression"] is None else f"{arm['passed']}{' R' if arm['regression'] else ''}" for arm in [c["full"], *c["replay"]]]
                  for c in summary["cells"]])
    verdict = {True: "held", False: "FAILED", None: "not applicable"}[summary["controls"]["ok"]]
    planted = collections.Counter((check["task"], check["variant"], check["control"], check["ok"])
                                  for check in summary["controls"]["checks"])
    out += [f"## Controls: {verdict}", ""]
    out += [f"- {task}/{variant} ({control}): {count} checks of full execution and the replay positions "
            f"{'came out as planted' if ok else 'did NOT come out as planted'}" for (task, variant, control, ok), count in planted.items()]
    out += [f"- {line}" for line in summary["controls"]["failures"]]
    out += [f"- {summary['controls']['reason']}"] if "reason" in summary["controls"] else []
    out += ["", "## Not measured", ""] + [f"- `{u['measure']}` unavailable: {u['reason']}" for u in summary["unavailable"]]
    out += [f"- `{item['variant']}` not run: {item['reason']}" for item in summary.get("not_run", [])]
    out += ["", "## Limits", ""] + [f"- {limit}" for limit in summary["limits"]]
    return "\n".join(out) + "\n"


def minimum_trials(alpha):
    # The smallest attainable two-sided p-value with n pairs is 2 / 2**n.
    return math.ceil(1 - math.log2(alpha))


def load_manifest(path):
    manifest = json.loads(Path(path).read_text())
    plan = manifest["analysis"]
    require(plan["frozen_fractions"] == sorted(set(plan["frozen_fractions"])) and all(0 <= f < 1 for f in plan["frozen_fractions"]),
            "Frozen fractions must be distinct, ascending and below 1")
    require(0 < plan["alpha"] < 1 and plan["trials"] >= minimum_trials(plan["alpha"]),
            "Manifest needs a valid alpha and enough trials for the two-sided test")
    kinds = []
    for task in manifest["tasks"]:
        for item in task["interventions"]:
            require(item["type"] in TYPES, f"Unknown intervention type: {item['type']}")
            require(item.get("control") in (None, *CONTROLS), f"Unknown control: {item.get('control')}")
            require((item.get("control") == "early_negative") == ("effect_turn" in item), "Only an early control names its turn")
            kinds.append(item.get("control"))
    require(all(control in kinds for control in CONTROLS), "Manifest needs a late positive and an early negative control")
    return manifest


def load_specs(manifest, folder):
    return {task["id"]: json.loads((Path(folder) / task["spec"]).read_text()) for task in manifest["tasks"]}


def preflight(manifest, specs, args):
    """Refuse a run before any process starts. Returns the trial count, worker count and selected tasks."""
    live = args.action == "live"
    known = [task["id"] for task in manifest["tasks"]]
    require(all(name in known for name in args.task), f"Unknown task. Choose from: {', '.join(known)}")
    if live:
        require(args.confirm_live and args.provider and args.model,
                "Choose --provider and --model, then authorize inference with --confirm-live")
        require(args.provider in live_rsim.PORTS, "The live replay benchmark supports local engines only")
        require(live_rsim.MODEL.fullmatch(args.model) and (not args.alt_model or live_rsim.MODEL.fullmatch(args.alt_model))
                and args.model != args.alt_model, "Use valid, distinct model IDs")
    minimum = minimum_trials(manifest["analysis"]["alpha"])
    trials = args.trials if args.trials is not None else (minimum if live else manifest["analysis"]["trials"])
    require(trials >= minimum, f"Use at least {minimum} trials for the two-sided test")
    require(not live or trials <= LIVE_MAX_TRIALS, f"Live runs permit at most {LIVE_MAX_TRIALS} trials")
    for task in manifest["tasks"]:
        spec = specs[task["id"]]
        variants = {variant["id"]: variant for variant in spec["variants"]}
        scenarios = [scenario for scenario in spec["scenarios"] if scenario["id"] == task["scenario"]]
        require(len(spec["scenarios"]) == len(scenarios) == 1, f"{task['id']}: expected exactly its one scenario")
        require(spec.get("llm", {}).get("kind") == "mock", f"{task['id']}: offline fixtures must use the mock model")
        require({variant["model"] for variant in spec["variants"]} <= set(spec.get("model_pricing", {})),
                f"{task['id']}: every mock model needs a synthetic price in the spec")
        require(set(variants) == {task["baseline"], *(item["variant"] for item in task["interventions"])},
                f"{task['id']}: manifest and spec list different variants")

        def fixed(variant):
            return {key: value for key, value in variant.items() if key not in FORKABLE}
        for item in task["interventions"]:
            require(fixed(variants[item["variant"]]) == fixed(variants[task["baseline"]]),
                    f"{task['id']}/{item['variant']}: a fork can change only the system prompt or model")
    return {"trials": trials, "jobs": 1 if live else max(1, args.jobs or min(8, os.cpu_count() or 1)),
            "tasks": list(dict.fromkeys(args.task)) or known}


def live_spec(spec, base_url, model, alt_model):
    """The same task against a real local model: no mock rules, no assumed prices."""
    spec = copy.deepcopy(spec)
    baseline = next(variant["model"] for variant in spec["variants"] if variant.get("is_baseline"))
    for variant in spec["variants"]:
        variant["model"] = model if variant["model"] == baseline else alt_model
    spec.update(llm={"kind": "open_ai", "base_url": base_url, "api_key_env": "RSIM_VERIFY_KEY"}, model_pricing={},
                concurrency=1, turn_timeout_secs=210, llm_timeout_secs=90)
    return spec


def fork_failure(stderr):
    """Only copy known causes, never arbitrary CLI output (which can include provider credentials)."""
    flag = re.match(rb"error: unexpected argument '(--[a-z][a-z0-9-]*)' found", stderr)
    if flag:
        return "unexpected argument " + flag[1].decode("ascii")
    stderr = stderr.lower()
    for cause in ("missing fork checkpoint", "cannot fork at turn", "read simpack", "parse simpack JSON",
                  "decode world_snapshot_hex", "fork cancelled unexpectedly", "permission denied", "address already in use",
                  "connection refused", "timed out", "too many open files", "no space left on device"):
        if cause.lower().encode() in stderr:
            return cause
    detail = "unrecognized stderr withheld" if stderr.strip() else "no stderr"
    return f"{detail}; check the command in commands.jsonl and the matching baseline recording (--keep-raw)"


def invoke(argv, env, append, fork_cell=None):
    started = time.perf_counter_ns()
    done = subprocess.run([str(BINARY), *argv], cwd=ROOT, env=env, stdin=subprocess.DEVNULL, capture_output=True)
    command = {"argv": ["rsim", *argv], "exit": done.returncode, "elapsed_ns": time.perf_counter_ns() - started}
    if fork_cell and (done.returncode not in (0, 1) or not done.stdout.strip()):
        command["stderr_reason"] = fork_failure(done.stderr)
    append("commands", command)
    if "stderr_reason" in command:
        raise ValueError(f"{fork_cell}: rsim fork failed (exit {done.returncode}): {command['stderr_reason']}")
    return done


def check_run(task, spec, report, episodes, trials, live):
    """A full run counts only if every planned episode ran fresh and end to end on the expected kind of model."""
    planned = len(spec["variants"]) * trials
    require(report["planned_episodes"] == report["completed_episodes"] == len(episodes) == planned,
            f"{task}: incomplete full run")
    require(report["strategy"] == "full" and report["search_only"] is False and report["pruned_episodes"] == 0
            and report["cache_hits"] == 0 and not report.get("budget_exhausted"), f"{task}: not a fresh fixed-horizon run")
    turns = spec["scenarios"][0]["max_turns"]
    for episode in episodes:
        cell = f"{task}/{episode['variant_id']} trial {episode['trial']}"
        require(episode["cache_hit"] is False and "fork" not in episode and episode["run_id"] == report["run_id"]
                and (episode.get("provenance") or {}).get("scope") == "end_to_end", f"{cell}: not a fresh end-to-end run")
        require(episode["is_live_llm"] is live, f"{cell}: ran on the wrong kind of model")
        require(live or (not episode.get("error") and len(episode["turns"]) == turns), f"{cell}: mock run did not finish")
    if not live:
        for row in report["variants"]:
            mine = sum(category(e) == "pass" for e in episodes if e["variant_id"] == row["variant_id"])
            require(row["observed"]["passed"] == mine, f"{task}/{row['variant_id']}: pass count differs from rsim's report")


def check_fork(cell, episode, parent, turn, live):
    """A continuation counts only if it resumed the right recording at the right turn and bills only its own work."""
    fork = episode.get("fork") or {}
    require(fork.get("base_episode_id") == parent["episode_id"] and fork.get("turn") == turn
            and fork.get("seed") == parent["execution_seed"] and episode["trial"] == parent["trial"], f"{cell}: fork did not resume the recorded run")
    require(fork["incremental_cost_usd"] == episode["cost_usd"]
            and (episode.get("provenance") or {}).get("scope") == ("recorded_state" if turn else "end_to_end"),
            f"{cell}: fork cost or scope is inconsistent")
    require(episode["is_live_llm"] is live, f"{cell}: ran on the wrong kind of model")
    require(live or (fork["mode"] == "counterfactual" and not fork["limitations"] and not episode.get("error")),
            f"{cell}: mock fork did not restore its recorded state: {fork.get('limitations')}")


def execute(manifest, specs, plan, folder, env, live=False, keep_raw=False):
    """Run every task in full, then fork each baseline run at each position for each candidate."""
    with contextlib.ExitStack() as cleanup:
        return execute_grid(manifest, specs, plan, folder, env, live, None if keep_raw else cleanup)


def remove_raw(folder):
    if (folder / "packs").exists():
        shutil.rmtree(folder / "packs")
    (folder / "episodes.jsonl").unlink(missing_ok=True)


def execute_grid(manifest, specs, plan, folder, env, live, cleanup):
    records, jobs = [], collections.defaultdict(list)
    lock = threading.Lock()

    def append(ledger, row):
        with lock, (folder / f"{ledger}.jsonl").open("a") as stream:
            stream.write(json.dumps(row) + "\n")
            if ledger == "records":
                records.append(row)

    started = time.perf_counter_ns()
    for task in (task for task in manifest["tasks"] if task["id"] in plan["tasks"]):
        name, spec, out = task["id"], specs[task["id"]], folder / task["id"]
        out.mkdir(parents=True)
        if cleanup is not None:
            cleanup.callback(remove_raw, out)
        (out / "spec.json").write_text(json.dumps(spec, indent=2))
        done = invoke(["run", str(out / "spec.json"), "--trials", str(plan["trials"]), "--strategy", "full", "--no-cache",
                       "--concurrency", "1", "--no-html", "--pricing-source", "none", "--quiet", "--out-dir", str(out)], env, append)
        (out / "run.stderr").write_bytes(done.stderr)
        variants = {variant["id"]: variant for variant in spec["variants"]}
        base = variants[task["baseline"]]
        episodes = []
        path = out / "episodes.jsonl"
        if path.exists():
            for line in path.read_text().splitlines():
                episode = json.loads(line)
                episodes.append(episode)
                arm = "base" if episode["variant_id"] == base["id"] else "full"
                append("records", record(arm, name, episode, not live))
        require(done.returncode in (0, 1, 3), f"{name}: rsim run failed. Inspect {out / 'run.stderr'}")
        report = json.loads((out / "report.json").read_text())
        check_run(name, spec, report, episodes, plan["trials"], live)
        for parent in (episode for episode in episodes if episode["variant_id"] == base["id"]):
            pack = out / "packs" / f"{base['id']}_{task['scenario']}_t{parent['trial']}.simpack.json"
            require(pack.is_file(), f"{name}: missing recorded baseline run {pack.name}")
            slim = {key: parent[key] for key in ("episode_id", "execution_seed", "trial")}
            for item, fraction in itertools.product(task["interventions"], manifest["analysis"]["frozen_fractions"]):
                jobs[fraction].append((name, variants[item["variant"]], base, fraction, len(parent["turns"]), slim, pack))

    plan["base_and_full_elapsed_ns"] = time.perf_counter_ns() - started

    def fork(job):
        name, variant, base, fraction, turns, parent, pack = job
        turn = frozen_turns(fraction, turns)
        argv = ["fork", str(pack), "--turn", str(turn), "--system-prompt", variant["system_prompt"], "--json"]
        argv += ["--model", variant["model"]] if variant["model"] != base["model"] else []
        cell = f"{name}/{variant['id']} trial {parent['trial']} at turn {turn}"
        done = invoke(argv, env, append, fork_cell=cell)
        episode = json.loads(done.stdout)["forked_episode"]
        append("records", record("replay", name, {**episode, "variant_id": variant["id"]}, not live, fraction, turns))
        check_fork(cell, episode, parent, turn, live)

    plan["replay_elapsed_ns"] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=plan["jobs"]) as pool:
        for fraction, batch in jobs.items():
            started = time.perf_counter_ns()
            list(pool.map(fork, batch))
            plan["replay_elapsed_ns"][fraction] = time.perf_counter_ns() - started
    # rsim writes episodes in completion order; a fixed order makes two runs of the same inputs comparable line by line.
    records.sort(key=lambda row: (plan["tasks"].index(row["task"]), ("base", "full", "replay").index(row["arm"]), row["variant"],
                                  row["fraction"] or 0, row["trial"]))
    return records


def selected(manifest, plan, drop=()):
    """The manifest restricted to the chosen tasks, without interventions that cannot run."""
    manifest = copy.deepcopy(manifest)
    manifest["tasks"] = [task for task in manifest["tasks"] if task["id"] in plan["tasks"]]
    for task in manifest["tasks"]:
        task["interventions"] = [item for item in task["interventions"] if item["type"] not in drop]
    return manifest


def finish(manifest, records, folder, plan):
    summary = analyze({**manifest, "analysis": {**manifest["analysis"], "trials": plan["trials"]}}, records)
    if summary["mode"] == "offline":
        control_rsim.verify_replay_costs(summary["totals"])
    summary["totals"]["base_and_full_elapsed_ns"] = plan["base_and_full_elapsed_ns"]
    for position in summary["totals"]["replay"]:
        position["elapsed_ns"] = plan["replay_elapsed_ns"][position["fraction"]]
    (folder / "records.jsonl").write_text("".join(json.dumps(row) + "\n" for row in records))
    (folder / "summary.json").write_text(json.dumps(summary, indent=2))
    (folder / "summary.md").write_text(render(summary))
    return summary


def environment(**extra):
    env = {"PATH": os.environ["PATH"], "RSIM_PRICING_SOURCE": "none", **extra}
    if "TMPDIR" in os.environ:
        env["TMPDIR"] = os.environ["TMPDIR"]
    return env


def run_offline(folder, trials=None, jobs=None, tasks=(), keep_raw=False):
    """The offline benchmark: mock model, synthetic prices, no network. Returns the summary and its records."""
    manifest = load_manifest(MANIFEST)
    specs = load_specs(manifest, MANIFEST.parent)
    args = argparse.Namespace(action="offline", trials=trials, jobs=jobs, task=list(tasks), confirm_live=False)
    plan = preflight(manifest, specs, args)
    manifest = selected(manifest, plan)
    records = execute(manifest, specs, plan, Path(folder), environment(RSIM_OFFLINE="1"), keep_raw=keep_raw)
    return finish(manifest, records, Path(folder), plan), records


def run_live(args, folder):
    """The same tasks against one local model. Opt-in, separate from the offline benchmark, tested only with a stub."""
    manifest = load_manifest(MANIFEST)
    specs = load_specs(manifest, MANIFEST.parent)
    plan = preflight(manifest, specs, args)
    port, key = live_rsim.endpoint(args.provider, args.use_omlx_key)
    offered = live_rsim.catalog(port, key).get("models", [])
    require(all(model in offered for model in (args.model, args.alt_model) if model),
            "Model not advertised; check the local engine and its credentials")
    drop = () if args.alt_model else ("model_replacement",)
    skipped = [{"variant": f"{task['id']}/{item['variant']}", "reason": "model replacement needs --alt-model"}
               for task in manifest["tasks"] if task["id"] in plan["tasks"] for item in task["interventions"] if item["type"] in drop]
    manifest = selected(manifest, plan, drop)
    for task in manifest["tasks"]:
        kept = {task["baseline"], *(item["variant"] for item in task["interventions"])}
        spec = live_spec(specs[task["id"]], f"http://127.0.0.1:{port}/v1", args.model, args.alt_model)
        spec["variants"] = [variant for variant in spec["variants"] if variant["id"] in kept]
        specs[task["id"]] = spec
        for item in task["interventions"]:
            item.pop("control", None)
            item.pop("effect_turn", None)
    manifest.update(mode="live", name=manifest["name"].replace("offline", "live"), labels={
        "model": f"{args.model} served by {args.provider} on loopback" + (f"; replacement {args.alt_model}" if args.alt_model else ""),
        "prices": "none assumed; cost is unavailable"})
    records = execute(manifest, specs, plan, folder, environment(RSIM_VERIFY_KEY=key or "local", NO_PROXY="*", RSIM_REQUIRE_CHAT_USAGE="1"),
                      live=True, keep_raw=args.keep_raw)
    summary = finish(manifest, records, folder, plan)
    summary["not_run"] = skipped
    (folder / "summary.json").write_text(json.dumps(summary, indent=2))
    (folder / "summary.md").write_text(render(summary))
    return summary


def headline(summary):
    return {"controls_ok": summary["controls"]["ok"], "episodes": summary["episodes"],
            "missed_regressions": [{"fraction": p["fraction"], "identified_by_full": p["regressions"]["identified_by_full"],
                                    "missed_by_replay": p["regressions"]["missed_by_replay"]} for p in summary["positions"]],
            "new_work_vs_full": [{"fraction": row["fraction"], "ratio": row["marginal_ratio"]} for row in summary["totals"]["replay"]]}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", choices=["offline", "live", "report"],
                        help="offline: mock model and synthetic prices; live: opt-in local model; report: print a saved summary")
    parser.add_argument("summary", nargs="?", help="summary.json to print (report only)")
    parser.add_argument("--trials", type=int, help="trials per variant and task (offline default from the manifest, live 6-10)")
    parser.add_argument("--jobs", type=int, help="concurrent fork processes (offline only; live runs one at a time)")
    parser.add_argument("--task", action="append", default=[], help="limit to a task ID; repeat for several")
    parser.add_argument("--keep-raw", action="store_true", help="keep recorded runs and full episode files in the evidence folder")
    parser.add_argument("--json", action="store_true", help="emit a machine-readable result")
    parser.add_argument("--provider", choices=[*live_rsim.PORTS, "open_ai"], help="local engine for live")
    parser.add_argument("--model", help="exact chat model ID for live")
    parser.add_argument("--alt-model", help="second model ID for the model replacement comparisons (live)")
    parser.add_argument("--use-omlx-key", action="store_true", help="use the configured oMLX key on its loopback port")
    parser.add_argument("--confirm-live", action="store_true", help="authorize inference for this invocation")
    args = parser.parse_args()
    if args.action == "report":
        if not args.summary:
            parser.error("report needs the path to a summary.json")
        print(render(json.loads(Path(args.summary).read_text())), end="")
        return 0
    if args.action == "offline" and (args.provider or args.model or args.alt_model or args.confirm_live or args.use_omlx_key):
        parser.error("offline takes no provider, model or live confirmation")
    result = {"action": "replay-benchmark-" + args.action, "ok": False}
    try:
        require(control_rsim.STAMP.exists() and BINARY.exists(), "Missing build. Run scripts/control_rsim.py build first.")
        result["identity"] = control_rsim.identity()
        control_rsim.check_identity(json.loads(control_rsim.STAMP.read_text()), result["identity"])
        folder = Path(tempfile.mkdtemp(prefix="verify-rsim-replay-benchmark-", dir=ROOT / "target"))
        result["evidence"] = str(folder)
        if args.action == "live":
            summary = run_live(args, folder)
        else:
            summary, _ = run_offline(folder, args.trials, args.jobs, args.task, args.keep_raw)
        control_rsim.check_identity(result["identity"], control_rsim.identity())
        result.update(headline(summary), summary=str(folder / "summary.json"))
        require(summary["controls"]["ok"] is not False, "Controls failed: " + "; ".join(summary["controls"]["failures"]))
        require(not summary["episodes"]["errored"], "Unscored episodes: see summary.json for the excluded comparisons")
        result["ok"] = True
    except (OSError, ValueError, LookupError, TypeError, AttributeError, subprocess.SubprocessError,
            http.client.HTTPException) as error:
        result["error"] = f"{error} Check the build and the evidence folder before retrying."
    if "evidence" in result:
        (Path(result["evidence"]) / "manifest.json").write_text(json.dumps(result, indent=2))
    print(json.dumps(result, indent=None if args.json else 2))
    if result["ok"] and not args.json:
        print(render(summary), file=sys.stderr)
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
