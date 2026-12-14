#!/usr/bin/env python3
"""Screen two-turn mock policies, debug one suffix, then confirm a fixed family offline."""

import argparse
from collections import Counter
from contextlib import closing
import itertools
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile
import unicodedata

from control_rsim import BINARY, digest, require
from replay_benchmark import check_fork


def save(path, value):
    path.write_text(json.dumps(value, indent=2, allow_nan=False) + "\n")


def text(value):
    return isinstance(value, str) and value.strip() and "\x00" not in value


def identities(cases):
    require(isinstance(cases, list) and cases, "Need at least one source per partition")
    keys = set()
    for case in cases:
        require(set(case) == {"source", "label", "opening", "follow_up", "expect"}
                and all(map(text, case.values())), "Incomplete or unsupported case")
        for field in ("source", "opening"):
            canonical = " ".join(unicodedata.normalize("NFKC", case[field]).casefold().split())
            key = field + ":" + digest(canonical.encode())
            require(key not in keys, f"Within-partition overlap on {field}: {case['source']}")
            keys.add(key)
    return keys


def validate(plan):
    require(set(plan) == {"prompts", "rules", "development", "held_out", "keep", "trials",
                          "explore_calls", "confirm_calls"}, "Incomplete or unsupported design")
    for key in ("keep", "trials", "explore_calls", "confirm_calls"):
        require(type(plan[key]) is int and plan[key] >= 0, f"Invalid {key}")
    prompts = plan["prompts"]
    require("base" in prompts and 1 <= plan["keep"] < len(prompts) and plan["trials"] > 0,
            "Need base, enough candidates and a positive horizon")
    require(all(re.fullmatch(r"[a-z][a-z0-9_]*", name) and text(value) for name, value in prompts.items())
            and len(set(prompts.values())) == len(prompts), "Use simple lower-case IDs and distinct prompts")
    rules = plan["rules"]
    require(isinstance(rules, list) and rules, "Need mock reply rules")
    for rule in rules:
        require("reply" in rule and set(rule) <= {"system_contains", "user_contains", "reply"}
                and all(map(text, rule.values())), "Only literal reply rules are supported")
    dev, held = identities(plan["development"]), identities(plan["held_out"])
    require(dev.isdisjoint(held), "Development and confirmation overlap")
    return dev, held


def claim(folder, keys, stage, history):
    with closing(sqlite3.connect(history["path"])) as db, db:
        db.execute("BEGIN IMMEDIATE")
        db.execute("CREATE TABLE IF NOT EXISTS exposure (identity TEXT PRIMARY KEY, stage TEXT, attempt TEXT)")
        if stage == "screen":
            history["prior_claims"] = db.execute("SELECT COUNT(*) FROM exposure").fetchone()[0]
        history["prior_confirmations"] = [row[0] for row in db.execute(
            "SELECT DISTINCT attempt FROM exposure WHERE stage = 'confirm' ORDER BY attempt")]
        for key in sorted(keys):
            previous = db.execute("SELECT stage, attempt FROM exposure WHERE identity=?", (key,)).fetchone()
            if previous:
                require(previous[0] == stage == "screen", f"Source already exposed in {previous[1]} ({previous[0]})")
            else:
                db.execute("INSERT INTO exposure VALUES (?, ?, ?)", (key, stage, folder.name))


def specification(plan, stage, candidates):
    confirm = stage == "confirm"
    cases = plan["held_out" if confirm else "development"]
    return {
        "name": stage, "strategy": "full", "trials": plan["trials"] if confirm else 1,
        **({"decision": {}} if confirm else {}),
        "world": {"tools": []}, "wave_cache_warming": False,
        "llm": {"kind": "mock", "base_latency_ms": 0, "jitter_ms": 0, "rules": plan["rules"]},
        "variants": [{"id": name, "name": name, "model": "mock", "is_baseline": name == "base",
                      "system_prompt": plan["prompts"][name]} for name in ["base", *candidates]],
        "scenarios": [{"id": f"s{i}", "name": case["label"], "persona": "User", "goal": "Resolve request",
                       "opening_message": case["opening"], "follow_ups": [case["follow_up"]], "max_turns": 2,
                       "assertions": [{"kind": "reply_contains", "substring": case["expect"]}]}
                      for i, case in enumerate(cases)],
    }


def select(rows, keep):
    scores = Counter()
    for row in rows:
        if row["variant_id"] != "base":
            scores[row["variant_id"]] += row["grade"]["passed"]
    ranking = sorted(scores, key=lambda name: (-scores[name], name))
    return {"rule": "development passes descending, then ID ascending", "passes": scores,
            "ranking": ranking, "finalists": ranking[:keep]}


def usage(rows, fork=False):
    totals = {"episodes": len(rows), "calls": 0, "input_tokens": 0, "output_tokens": 0, "modeled_usd": 0}
    for row in rows:
        prefix = row["turns"][0]["llm_calls_after_turn"] if fork else 0
        totals["calls"] += row["model_calls"] - prefix
        for key in ("input_tokens", "output_tokens"):
            count = (row.get("usage") or {}).get(key)
            if count is None or totals[key] is None:
                totals[key] = None
            else:
                totals[key] += count
        totals["modeled_usd"] += row["cost_usd"]
    return totals


def run_native(folder, args, ledger, calls):
    fork = args[0] == "fork"
    cmd = [str(BINARY), *map(str, args)]
    ledger.update(planned_calls=calls, complete=False, input_tokens=None, output_tokens=None, calls=None)
    save(folder / "command.json", cmd)
    with (folder / "stderr").open("wb") as err, (folder / "stdout").open("wb") as out:
        done = subprocess.run(cmd, stderr=err, stdout=out, env={"PATH": os.environ["PATH"], "RSIM_OFFLINE": "1",
                                                             "RSIM_PRICING_SOURCE": "none"})
    ledger["exit"] = done.returncode
    rows = []
    try:
        if fork:
            rows.append(json.loads((folder / "stdout").read_text())["forked_episode"])
        else:
            with (folder / "episodes.jsonl").open() as stream:
                for line in stream:
                    rows.append(json.loads(line))
    finally:
        if rows:
            ledger.update(usage(rows, fork))
    report = None if fork else json.loads((folder / "report.json").read_text())
    return rows, report


def verify(spec, rows, report, ledger):
    arms = [v["id"] for v in spec["variants"]]
    cases = [s["id"] for s in spec["scenarios"]]
    cells = set(itertools.product(arms, cases, range(spec["trials"])))
    require(len(rows) == report["planned_episodes"] == report["completed_episodes"] == len(cells)
            and not report["cache_hits"] and not report["pruned_episodes"] and not report.get("budget_exhausted")
            and report["strategy"] == "full" and report["search_only"] is False
            and report["scope"]["end_to_end"] == len(cells), "Incomplete, reused or adaptive run")
    require([(v["variant_id"], v["is_baseline"]) for v in report["variants"]] ==
            [(arm, arm == "base") for arm in arms], "Wrong baseline or missing finalist")
    pairs = len(cases) * spec["trials"]
    for variant in report["variants"][1:]:
        observed = variant["evidence"]["observed"]
        require(observed["scheduled_pairs"] == observed["comparable_pairs"] == observed["fresh_pairs"] == pairs
                and observed["reused_pairs"] == 0 and observed["scope_pairs"]["end_to_end"] == pairs
                and observed["sources"]["total"] == len(cases), "Missing fresh paired evidence")
    for row in rows:
        cell = (row["variant_id"], row["scenario_id"], row["trial"])
        require(cell in cells and row["run_id"] == report["run_id"], f"Unexpected cell {cell}")
        cells.remove(cell)
        provenance = row.get("provenance") or {}
        require(row["cache_hit"] is False and not row.get("fork") and provenance.get("scope") == "end_to_end"
                and provenance["fixed_prefix_turns"] == 0 and provenance["evaluated_turns"] == 2
                and row["model_calls"] == len(row["turns"]) == 2 and not row["is_live_llm"],
                f"Missing fresh full trajectory: {cell}")
        require(not row["error"] and row["grade"]["status"] == "graded", f"Episode failed {cell}: {row['error']}")
    for key in ("input_tokens", "output_tokens"):
        require(ledger[key] is not None and report["total_" + key] == ledger[key], f"Inconsistent {key}")
    require(ledger["calls"] == ledger["planned_calls"], "Unexpected call count")
    ledger["complete"] = True


def full_run(folder, plan, stage, candidates, keys, result):
    spec = specification(plan, stage, candidates)
    out = folder / stage
    out.mkdir()
    save(out / "spec.json", spec)
    calls = 2 * len(spec["variants"]) * len(spec["scenarios"]) * spec["trials"]
    confirm = stage == "confirm"
    budget = "confirm_calls" if confirm else "explore_calls"
    required = calls if confirm else calls + 1
    result[budget] = {"required": required, "allowed": plan[budget]}
    require(plan[budget] >= required, f"Insufficient {budget}: need {required}")
    claim(folder, keys, stage, result["history"])
    ledger = result["work"][stage] = {}
    rows, report = run_native(out, ["run", out / "spec.json", "--no-cache", "--no-html", "--quiet",
                                   "--out-dir", out], ledger, calls)
    if confirm:
        result["native_release"] = report["release"]
    require(json.loads((out / "spec.json").read_text()) == spec, "Plan changed during execution")
    verify(spec, rows, report, ledger)
    if not confirm:
        candidates = report["variants"][1:]
        worse = any(v["verdict"] in ("WORSE", "REGRESSION FAIL") for v in candidates)
        critical = any((v.get("critical") or {}).get("failed", 0) for v in candidates)
        require(not report["release"]["requested"] and not critical and ledger["exit"] == int(worse),
                "Development run failed")
    return rows


def diagnose(folder, plan, rows, result):
    finalists = result["selection"]["finalists"]
    parent = min((row for row in rows if row["variant_id"] == "base"),
                 key=lambda row: (row["grade"]["passed"], row["scenario_id"]))
    case = parent["scenario_id"]
    pack = folder / "screen/packs" / f"base_{case}_t0.simpack.json"
    out = folder / "fork"
    out.mkdir()
    ledger = result["work"]["fork"] = {}
    prompt = plan["prompts"][finalists[0]]
    (suffix,), _ = run_native(out, ["fork", pack, "--turn", "1", f"--system-prompt={prompt}", "--json"], ledger, 1)
    check_fork(case, suffix, parent, 1, False)
    grade = suffix["grade"]
    require(grade["status"] == "graded" and isinstance(grade["passed"], bool)
            and ledger["exit"] == (0 if grade["passed"] else 1) and ledger["calls"] == 1,
            "Conditional replay failed")
    ledger.update(complete=True, candidate=finalists[0], scenario=case, passed=grade["passed"])
    full = [row for row in rows if row["variant_id"] == finalists[0] and row["scenario_id"] == case]
    cohort = usage([row for row in rows if row["variant_id"] in ["base", *finalists]])
    n = len(plan["development"])
    costs = {key: cohort[key] / n for key in ("calls", "input_tokens", "output_tokens")}
    result["advice"] = {
        "basis": f"Mean per matched family trial on {n} selected-policy development cases, assuming similar lengths",
        "new_source": dict(costs, sources_added=1), "repeat": dict(costs, sources_added=0),
        "matched_full": usage(full), "conditional": usage([suffix], fork=True),
        "within_source_variance": None,
        "guidance": "Prefer new sources for coverage; repeats of deterministic replies cannot measure model noise. "
                    "Compare suffix work only with the prefix already paid. Use full starts for policy effects.",
    }


def evaluate(plan, history):
    history.mkdir(parents=True, exist_ok=True)
    folder = Path(tempfile.mkdtemp(prefix="attempt-", dir=history)).resolve()
    database = (folder.parent / "exposure.sqlite").resolve()
    result = {"evidence": str(folder), "profile": "two-turn-mock", "work": {},
              "history": {"path": str(database), "existed": database.exists()},
              "usage_basis": "Reported mock counts only; generic rates, no bill. Incomplete work may be unobserved."}
    try:
        dev, held = validate(plan)
        save(folder / "input.json", plan)
        candidates = sorted(set(plan["prompts"]) - {"base"})
        rows = full_run(folder, plan, "screen", candidates, dev, result)
        result["selection"] = select(rows, plan["keep"])
        save(folder / "selection.json", result["selection"])
        diagnose(folder, plan, rows, result)
        full_run(folder, plan, "confirm", result["selection"]["finalists"], held, result)
        release = result["native_release"]
        status = release["status"]
        require(release["requested"] and release["method"] == "source-rule/v1"
                and (status != "approved" or release["supported"])
                and result["work"]["confirm"]["exit"] == {"approved": 0, "blocked": 1, "abstained": 3}[status],
                "Inconsistent release evidence")
        result.update(status=status, reason=release["reason"])
    except (OSError, ValueError, TypeError, LookupError, AttributeError, sqlite3.Error) as error:
        release = result.get("native_release")
        blocked = isinstance(release, dict) and release.get("status") == "blocked"
        result.update(status="blocked" if blocked else "abstained", reason=str(error))
    save(folder / "result.json", result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("plan", type=Path)
    parser.add_argument("--history", type=Path, required=True, help="Reuse one persistent local evidence directory")
    args = parser.parse_args()
    try:
        result = evaluate(json.loads(args.plan.read_text()), args.history)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2))
    return {"approved": 0, "blocked": 1, "abstained": 3}[result["status"]]


if __name__ == "__main__":
    sys.exit(main())
