"""Requires cargo build --locked. No existing history, network or provider keys."""

from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from control_rsim import ROOT
import screen_confirm as sc


class Screening(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=ROOT / "target")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.plan = json.loads((ROOT / "examples/screen-confirm.json").read_text())

    def evaluate(self):
        return sc.evaluate(self.plan, self.root)

    def test_failed_diagnostic_fork_does_not_veto_confirmation(self):
        self.plan["rules"] = [
            dict(user_contains="Please review", reply="Closed."),
            dict(system_contains="Escalate", user_contains="I need help:", reply="A specialist will follow up."),
            dict(reply="Closed."),
        ]
        result = self.evaluate()
        self.assertEqual(result["status"], "approved", result["reason"])
        fork = result["work"]["fork"]
        self.assertEqual(fork["exit"], 1)
        self.assertTrue(fork["complete"])
        self.assertIs(fork["passed"], False)
        self.assertEqual(result["selection"]["finalists"], ["a", "b", "c"])
        self.assertEqual(result["work"]["confirm"]["episodes"], 48)

    def test_invalid_diagnostic_fork_stops_before_confirmation(self):
        native = sc.run_native

        def damaged(folder, args, ledger, calls):
            rows, report = native(folder, args, ledger, calls)
            if args[0] == "fork":
                rows[0]["grade"]["status"] = "ungraded"
            return rows, report

        with patch.object(sc, "run_native", damaged):
            result = self.evaluate()
        self.assertEqual(result["status"], "abstained")
        self.assertNotIn("confirm", result["work"])

    def test_selection_and_positive_control(self):
        result = self.evaluate()
        self.assertEqual(result["status"], "approved", result.get("reason"))
        self.assertEqual(result["selection"]["finalists"], ["a", "b", "c"])
        self.assertEqual(len(result["selection"]["ranking"]), 20)
        folder = Path(result["evidence"])
        rows = [json.loads(line) for line in (folder / "screen/episodes.jsonl").read_text().splitlines()]
        self.assertEqual(sc.select(list(reversed(rows)), 3), result["selection"])
        self.assertEqual(result["work"]["screen"]["calls"], 126)
        self.assertEqual(result["work"]["fork"]["calls"], 1)
        self.assertEqual(result["work"]["confirm"]["calls"], 96)
        self.assertEqual(result["advice"]["new_source"]["calls"], 8)
        self.assertEqual(result["advice"]["repeat"]["sources_added"], 0)
        report = json.loads((folder / "confirm/report.json").read_text())
        self.assertEqual(report["scope"]["end_to_end"], 48)
        for key in ("input_tokens", "output_tokens"):
            self.assertGreater(result["work"]["confirm"][key], 0)
            self.assertEqual(result["work"]["confirm"][key], report["total_" + key])

    def test_six_wins_six_ties_only_pass_with_one_finalist(self):
        for case in self.plan["held_out"][6:]:
            case["expect"] = "no match"
        for k, status in [(3, "abstained"), (1, "approved")]:
            self.plan["keep"] = k
            result = sc.evaluate(self.plan, self.root / str(k))
            self.assertEqual(result["status"], status, result["reason"])
            report = json.loads((Path(result["evidence"]) / "confirm/report.json").read_text())
            decision = report["variants"][1]["evidence"]["release"]
            self.assertAlmostEqual(decision["error_rate"], .025 / k)
            self.assertAlmostEqual(decision["approve_p"], 1 / 64)

    def test_worse_development_arm_does_not_stop_selection(self):
        self.plan["development"] = [dict(self.plan["development"][0], source=f"dev-{i}",
                                         opening=f"development inquiry {i}", label=f"dev {i}",
                                         follow_up="Please review this development case.") for i in range(12)]
        self.plan["rules"].insert(0, dict(system_contains="Close tickets", user_contains="development", reply="specialist"))
        self.plan["explore_calls"] = 505
        result = self.evaluate()
        self.assertEqual(result["work"]["screen"]["exit"], 1)
        self.assertEqual(result["status"], "approved", result["reason"])
        self.assertEqual(result["selection"]["finalists"], ["a", "b", "c"])

    def test_marginal_development_loss_is_ranked_but_mixed_holdout_cannot_approve(self):
        self.plan["prompts"] = {key: self.plan["prompts"][key] for key in ("base", "a", "b", "c")}
        self.plan["rules"][:0] = [
            dict(user_contains="missing parcel", reply="specialist"),
            dict(user_contains="late shipment", reply="specialist"),
            dict(user_contains="broken seal", system_contains="Close", reply="specialist"),
            dict(system_contains="template c", reply="Closed."),
        ]
        result = self.evaluate()
        self.assertEqual(result["work"]["screen"]["exit"], 1)
        self.assertEqual(result["selection"]["finalists"], ["a", "b", "c"])
        self.assertEqual(result["status"], "abstained")
        self.assertEqual(result["work"]["confirm"]["exit"], 3)

    def test_history_scope_and_prior_attempts(self):
        plan = self.root / "plan.json"

        def run(cwd, history):
            plan.write_text(json.dumps(self.plan))
            done = subprocess.run([sys.executable, sc.__file__, plan, "--history", history],
                                  cwd=cwd, capture_output=True, check=True)
            return json.loads(done.stdout)["history"]

        first = run(self.root, "records")
        self.assertFalse(first["existed"])
        self.assertEqual(first["path"], str((self.root / "records/exposure.sqlite").resolve()))
        self.assertEqual(first["prior_claims"], 0)
        self.assertEqual(first["prior_confirmations"], [])
        for case in self.plan["held_out"]:
            case.update(source="new-" + case["source"], opening="new " + case["opening"])
        second = run(self.root, "records")
        self.assertTrue(second["existed"])
        self.assertEqual(second["prior_claims"], 30)
        self.assertEqual(len(second["prior_confirmations"]), 1)
        other = self.root / "other"
        other.mkdir()
        third = run(other, "records")
        self.assertFalse(third["existed"])
        self.assertNotEqual(first["path"], third["path"])
        self.assertEqual(third["prior_confirmations"], [])

    def test_regression_survives_selection(self):
        for case in self.plan["held_out"]:
            case["expect"] = "closed"
        result = self.evaluate()
        self.assertEqual(result["status"], "blocked", result["reason"])
        self.assertEqual(result["work"]["confirm"]["exit"], 1)

    def test_repeated_trials_and_alternate_ranking(self):
        self.plan.update(trials=2, confirm_calls=192)
        prompts = self.plan["prompts"]
        prompts["a"], prompts["t"] = prompts["t"], prompts["a"]
        result = self.evaluate()
        self.assertEqual(result["selection"]["finalists"], ["b", "c", "d"])
        self.assertEqual(result["status"], "approved", result["reason"])
        report = json.loads((Path(result["evidence"]) / "confirm/report.json").read_text())
        observed = report["variants"][1]["evidence"]["observed"]
        self.assertEqual(observed["sources"]["total"], 12)
        self.assertEqual(observed["fresh_pairs"], 24)

    def test_screen_exposure_survives_shortfall_and_source_rename(self):
        self.plan["confirm_calls"] = 0
        self.assertEqual(self.evaluate()["status"], "abstained")
        case = self.plan["development"].pop()
        case["source"] = "renamed"
        self.plan["held_out"][0] = case
        self.plan["confirm_calls"] = 96
        result = self.evaluate()
        self.assertIn("exposed", result["reason"])
        self.assertNotIn("confirm", result["work"])

    def test_no_borrowing(self):
        self.plan.update(explore_calls=500, confirm_calls=95)
        result = self.evaluate()
        self.assertEqual(result["status"], "abstained")
        self.assertIn("confirm_calls", result["reason"])
        self.assertNotIn("confirm", result["work"])
        self.plan.update(explore_calls=126, confirm_calls=500)
        result = self.evaluate()
        self.assertIn("explore_calls", result["reason"])
        self.assertNotIn("confirm", result["work"])

    def test_alias_or_same_source_blocks(self):
        dev = self.plan["development"][0]
        case = self.plan["held_out"][0]
        original = case.copy()
        for key in ("source", "opening"):
            case.update(original)
            case[key] = "  " + dev[key].upper()
            result = self.evaluate()
            self.assertIn("overlap", result["reason"])
            self.assertFalse(result["work"])

    def test_simultaneous_owners_then_restart(self):
        plan = self.root / "input.json"
        plan.write_text(json.dumps(self.plan))

        def invoke(_):
            done = subprocess.run([sys.executable, sc.__file__, plan, "--history", self.root], capture_output=True)
            return json.loads(done.stdout)["status"]

        with ThreadPoolExecutor(2) as pool:
            self.assertCountEqual(pool.map(invoke, range(2)), ["approved", "abstained"])
        for case in self.plan["held_out"]:
            case.update(source="new-" + case["source"], label="alias")
        plan.write_text(json.dumps(self.plan))
        self.assertEqual(invoke(0), "abstained")

    def test_veto_missing_finalist_reuse_and_unknown_provenance(self):
        original = sc.run_native
        for fault in ("missing", "cache", "scope", "error", "pairs", "spec"):
            def damaged(*args):
                rows, report = original(*args)
                if report and report["release"]["requested"]:
                    if fault == "missing":
                        report["variants"].pop()
                    elif fault == "cache":
                        rows[0]["cache_hit"] = True
                    elif fault == "scope":
                        rows[0].pop("provenance")
                    elif fault == "pairs":
                        report["variants"][1]["evidence"]["observed"]["reused_pairs"] = 1
                    elif fault == "spec":
                        (args[0] / "spec.json").write_text("{}")
                    else:
                        rows[0]["error"] = "failed"
                return rows, report

            with patch.object(sc, "run_native", damaged):
                result = sc.evaluate(self.plan, self.root / fault)
            self.assertNotEqual(result["status"], "approved", fault)
            self.assertEqual(result["native_release"]["status"], "approved")

    def test_unknown_tokens_are_not_free(self):
        row = {"usage": {"output_tokens": 10}, "model_calls": 2, "cost_usd": .002}
        usage = sc.usage([row])
        self.assertIsNone(usage["input_tokens"])
        self.assertEqual(usage["calls"], 2)
        self.assertEqual(usage["output_tokens"], 10)

    def test_partial_failure_consumes_holdout_and_tracks_known_usage(self):
        run = subprocess.run

        def fail(cmd, **kwargs):
            done = run(cmd, **kwargs)
            if cmd[1] == "run" and "confirm" in str(cmd[2]).split("/"):
                episodes = Path(cmd[2]).parent / "episodes.jsonl"
                episodes.write_text(episodes.read_text().splitlines()[0] + "\n")
                done.returncode = 2
            return done

        with patch.object(sc.subprocess, "run", fail):
            result = self.evaluate()
        self.assertNotEqual(result["status"], "approved")
        self.assertEqual(result["work"]["confirm"]["calls"], 2)
        self.assertFalse(result["work"]["confirm"]["complete"])
        self.assertIn("exposed", self.evaluate()["reason"])
