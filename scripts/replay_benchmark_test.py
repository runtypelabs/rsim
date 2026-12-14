import argparse
import copy
import http.server
import json
from pathlib import Path
import shutil
import tempfile
import threading
import unittest
from unittest import mock

import control_rsim
import live_rsim
import replay_benchmark as bench

FRACTIONS = [0, 0.5, 0.9]


def manifest():
    return {
        "name": "unit", "mode": "offline", "labels": {"model": "mock", "prices": "synthetic"},
        "analysis": {"frozen_fractions": FRACTIONS, "alpha": 0.05, "trials": 6},
        "tasks": [{"id": "task", "spec": "task.json", "scenario": "task", "baseline": "base", "interventions": [
            {"variant": "late", "type": "final_output_formatting", "control": "late_positive"},
            {"variant": "early", "type": "retrieval_change", "control": "early_negative", "effect_turn": 1},
            {"variant": "neutral", "type": "global_system_prompt"},
        ]}],
    }


def row(arm, variant, trial, passed, fraction=None, category=None, cost=1.0, prefix=None, tokens=(100, 10)):
    turns = 10
    frozen = bench.frozen_turns(fraction, turns) if fraction is not None else 0
    return {"arm": arm, "task": "task", "variant": variant, "trial": trial, "fraction": fraction,
            "frozen_turns": frozen, "total_turns": turns, "passed": passed,
            "category": "pass" if passed else (category or "check_a"), "errored": False,
            "input_tokens": tokens[0], "output_tokens": tokens[1], "cache_read_tokens": 0, "cache_write_tokens": 0,
            "cost_usd": cost, "prefix_cost_usd": prefix, "duration_ms": 5, "live": False}


def records(trials=6):
    """Late fails everywhere; early fails only when its turn is live; neutral always passes."""
    rows = []
    for trial in range(trials):
        rows.append(row("base", "base", trial, True))
        rows.append(row("full", "late", trial, False, category="check_late"))
        rows.append(row("full", "early", trial, False, category="check_early"))
        rows.append(row("full", "neutral", trial, True))
        for fraction in FRACTIONS:
            share = 1.0 - fraction
            costs = dict(cost=share, prefix=fraction, tokens=(int(100 * share), int(10 * share)))
            rows.append(row("replay", "late", trial, False, fraction, "check_late", **costs))
            rows.append(row("replay", "early", trial, fraction != 0, fraction, "check_early", **costs))
            rows.append(row("replay", "neutral", trial, True, fraction, **costs))
    return rows


class StatisticsTest(unittest.TestCase):
    def test_wilson_interval_matches_reference_values(self):
        low, high = bench.wilson(10, 20)
        self.assertAlmostEqual(low, 0.2993, places=4)
        self.assertAlmostEqual(high, 0.7007, places=4)
        low, high = bench.wilson(0, 20)
        self.assertEqual(low, 0.0)
        self.assertAlmostEqual(high, 0.1611, places=4)
        self.assertIsNone(bench.wilson(0, 0))

    def test_exact_tails(self):
        self.assertEqual(bench.upper_tail(5, 5), 1 / 32)
        self.assertEqual(bench.upper_tail(4, 4), 1 / 16)
        self.assertEqual(bench.upper_tail(0, 0), 1.0)
        self.assertAlmostEqual(bench.upper_tail(7, 8), 9 / 256)
        self.assertEqual(bench.two_sided(0, 0), 1.0)
        self.assertEqual(bench.two_sided(6, 0), 2 / 64)
        self.assertEqual(bench.two_sided(1, 1), 1.0)

    def test_five_unanimous_losses_are_the_smallest_identified_regression(self):
        base = [row("base", "base", t, True) for t in range(5)]
        lost = [row("full", "x", t, False) for t in range(5)]
        self.assertTrue(bench.compare(base, lost, 0.05)["regression"])
        self.assertFalse(bench.compare(base[:4], lost[:4], 0.05)["regression"])

    def test_a_win_and_a_loss_cancel_instead_of_counting_as_a_regression(self):
        base = [row("base", "base", t, t != 0) for t in range(6)]
        cand = [row("full", "x", t, t == 0) for t in range(6)]
        result = bench.compare(base, cand, 0.05)
        self.assertEqual((result["losses"], result["wins"]), (5, 1))
        self.assertAlmostEqual(result["p_regression"], 7 / 64)
        self.assertFalse(result["regression"])

    def test_frozen_turns_round_down_without_float_error(self):
        self.assertEqual([bench.frozen_turns(f, 10) for f in (0, 0.25, 0.5, 0.75, 0.9)], [0, 2, 5, 7, 9])
        self.assertEqual([bench.frozen_turns(f, 20) for f in (0, 0.25, 0.5, 0.75, 0.9)], [0, 5, 10, 15, 18])
        self.assertEqual(bench.frozen_turns(0.29, 100), 29)

    def test_failure_category_is_the_first_failed_check(self):
        grade = {"status": "graded", "passed": False, "assertions": [
            {"label": "a", "passed": True}, {"label": "b", "passed": False}, {"label": "c", "passed": False}]}
        self.assertEqual(bench.category({"grade": grade, "error": None}), "b")
        self.assertEqual(bench.category({"grade": {"status": "graded", "passed": True, "assertions": []}, "error": None}), "pass")
        self.assertEqual(bench.category({"grade": grade, "error": "turn timed out"}), "error")
        self.assertEqual(bench.category({"grade": {"status": "ungraded", "passed": False, "assertions": []}, "error": None}), "ungraded")

    def test_a_fork_record_keeps_only_its_own_work_and_names_the_retained_prefix(self):
        episode = {"variant_id": "x", "trial": 3, "episode_id": "ep_fork", "duration_ms": 7, "is_live_llm": False, "error": None,
                   "turns": [{}] * 10, "model_calls": 12, "target_cost_usd": 0.9, "cost_usd": 0.25,
                   "usage": {"input_tokens": 400, "output_tokens": 30, "cache_read_tokens": 100, "cache_write_tokens": 0},
                   "grade": {"status": "graded", "passed": True, "assertions": []}, "provenance": {"scope": "recorded_state"},
                   "fork": {"turn": 5, "mode": "counterfactual", "base_episode_id": "ep_base", "prefix_cost_usd": 0.6}}
        row = bench.record("replay", "task", episode, True, 0.5, 10)
        self.assertEqual((row["cost_usd"], row["prefix_cost_usd"], row["input_tokens"], row["output_tokens"]), (0.25, 0.6, 400, 30))
        self.assertEqual((row["frozen_turns"], row["total_turns"], row["passed"], row["errored"]), (5, 10, True, False))
        self.assertNotIn(0.9, row.values())
        self.assertNotIn(12, row.values())
        unpriced = bench.record("replay", "task", episode, False, 0.5, 10)
        self.assertIsNone(unpriced["cost_usd"])
        self.assertIsNone(unpriced["prefix_cost_usd"])
        episode["grade"] = {"status": "scoring_failed", "passed": False, "assertions": []}
        unscored = bench.record("replay", "task", episode, True, 0.5, 10)
        self.assertEqual((unscored["passed"], unscored["errored"], unscored["category"]), (False, True, "scoring_failed"))



class AnalysisTest(unittest.TestCase):
    def setUp(self):
        self.summary = bench.analyze(manifest(), records())
        self.positions = {p["fraction"]: p for p in self.summary["positions"]}

    def cell(self, variant, summary=None):
        return next(c for c in (summary or self.summary)["cells"] if c["variant"] == variant)

    def test_missed_regressions_use_full_execution_as_the_denominator(self):
        start, late = self.positions[0], self.positions[0.9]
        self.assertEqual(start["regressions"], {"identified_by_full": 2, "also_identified_by_replay": 2, "missed_by_replay": 0,
                                                "replay_only": 0, "neither": 1, "recall": 1.0, "false_reassurance": 0.0})
        self.assertEqual(late["regressions"], {"identified_by_full": 2, "also_identified_by_replay": 1, "missed_by_replay": 1,
                                               "replay_only": 0, "neither": 1, "recall": 0.5, "false_reassurance": 0.5})
        self.assertEqual(late["missed"], [{"task": "task", "variant": "early"}])

    def test_no_full_regressions_leaves_recall_undefined_not_perfect(self):
        rows = [r for r in records() if r["variant"] in ("base", "neutral")]
        plan = manifest()
        plan["tasks"][0]["interventions"] = plan["tasks"][0]["interventions"][2:]
        position = bench.analyze(plan, rows)["positions"][0]
        self.assertIsNone(position["regressions"]["recall"])
        self.assertEqual(position["regressions"]["false_reassurance"], 0.0)

    def test_replay_only_flag_is_counted_as_a_false_alarm_not_as_recall(self):
        rows = records()
        for r in rows:
            if r["arm"] == "replay" and r["variant"] == "neutral" and r["fraction"] == 0.5:
                r["passed"], r["category"] = False, "check_state"
        position = {p["fraction"]: p for p in bench.analyze(manifest(), rows)["positions"]}[0.5]
        self.assertEqual(position["regressions"]["replay_only"], 1)
        self.assertEqual(position["regressions"]["neither"], 0)
        self.assertEqual(position["false_alarms"], [{"task": "task", "variant": "neutral"}])

    def test_effect_gap_separates_identical_noise_and_systematic(self):
        early = self.cell("early")
        by = {r["fraction"]: r for r in early["replay"]}
        self.assertEqual(by[0]["gap"], {"estimate": 0.0, "replay_only_pass": 0, "full_only_pass": 0, "p_value": 1.0,
                                        "reading": "identical"})
        self.assertEqual(by[0.9]["gap"]["estimate"], 1.0)
        self.assertEqual(by[0.9]["gap"]["replay_only_pass"], 6)
        self.assertEqual(by[0.9]["gap"]["reading"], "systematic")
        rows = records()
        flipped = 0
        for r in rows:
            if r["arm"] == "replay" and r["variant"] == "neutral" and r["fraction"] == 0.5 and r["trial"] < 2:
                r["passed"], r["category"], flipped = False, "check_a", flipped + 1
        self.assertEqual(flipped, 2)
        noisy = {r["fraction"]: r for r in self.cell("neutral", bench.analyze(manifest(), rows))["replay"]}[0.5]
        self.assertEqual(noisy["gap"]["reading"], "within_noise")
        self.assertEqual(noisy["gap"]["estimate"], round(-2 / 6, 4))
        self.assertEqual(noisy["gap"]["p_value"], 0.5)

    def test_interval_coverage_targets_the_full_run_pass_rate(self):
        self.assertEqual(self.positions[0]["coverage"], {"covered": 3, "cells": 3, "rate": 1.0})
        self.assertEqual(self.positions[0.9]["coverage"], {"covered": 2, "cells": 3, "rate": round(2 / 3, 4)})
        late = {r["fraction"]: r for r in self.cell("early")["replay"]}[0.9]
        self.assertFalse(late["covers_full"])
        self.assertEqual(late["interval"][1], 1.0)

    def test_ranking_agreement_counts_pairs_ordered_by_full_execution(self):
        self.assertEqual(self.positions[0]["ranking"], {"pairs": 2, "concordant": 2, "discordant": 0, "tied_in_replay": 0,
                                                       "tied_in_full": 1, "agreement": 1.0})
        self.assertEqual(self.positions[0.9]["ranking"], {"pairs": 2, "concordant": 1, "discordant": 0, "tied_in_replay": 1,
                                                         "tied_in_full": 1, "agreement": 0.5})

    def test_failure_category_agreement_counts_absent_replay_failures(self):
        self.assertEqual(self.positions[0]["failure_categories"],
                         {"cells_with_full_failures": 2, "same": 2, "different": 0, "replay_saw_no_failure": 0, "agreement": 1.0})
        self.assertEqual(self.positions[0.9]["failure_categories"],
                         {"cells_with_full_failures": 2, "same": 1, "different": 0, "replay_saw_no_failure": 1, "agreement": 0.5})
        rows = records()
        for r in rows:
            if r["arm"] == "replay" and r["variant"] == "late" and r["fraction"] == 0.5:
                r["category"] = "check_other"
        position = {p["fraction"]: p for p in bench.analyze(manifest(), rows)["positions"]}[0.5]
        self.assertEqual(position["failure_categories"]["different"], 1)

    def test_retained_prefix_is_reported_but_never_added_to_new_work(self):
        half = {r["fraction"]: r for r in self.cell("late")["replay"]}[0.5]
        self.assertEqual(half["cost"], {"marginal_usd": 3.0, "retained_prefix_usd": 3.0, "full_marginal_usd": 6.0,
                                        "marginal_ratio": 0.5, "frozen_turn_fraction": 0.5})
        self.assertEqual(half["tokens"], {"input": 300, "output": 30, "cache_read": 0, "cache_write": 0})
        totals = {t["fraction"]: t for t in self.summary["totals"]["replay"]}
        full = self.summary["totals"]["full"]
        self.assertEqual(self.summary["totals"]["base_acquisition"]["usd"], 6.0)
        self.assertEqual(full["marginal_usd"], 18.0)
        self.assertEqual(full["total_usd"], 24.0)
        self.assertEqual(totals[0.5]["marginal_usd"], 9.0)
        self.assertEqual(totals[0.5]["retained_prefix_usd"], 9.0)
        self.assertEqual(totals[0.5]["total_usd"], 15.0)
        self.assertEqual(totals[0.5]["tokens"]["input"], 900)
        self.assertEqual(totals[0]["marginal_usd"], full["marginal_usd"])

    def test_failed_runs_stay_in_the_cost_and_count_as_not_passed(self):
        rows = records()
        for r in rows:
            if r["arm"] == "full" and r["variant"] == "neutral" and r["trial"] == 0:
                r.update(passed=False, category="error", errored=True, cost_usd=0.25)
        summary = bench.analyze(manifest(), rows)
        cell = self.cell("neutral", summary)
        self.assertEqual(cell["full"]["passed"], 5)
        self.assertEqual(cell["full"]["errored"], 1)
        self.assertEqual(cell["full"]["cost_usd"], 5.25)
        self.assertEqual(summary["episodes"]["errored"], 1)

    def test_unknown_prefix_cost_is_unavailable_not_zero(self):
        rows = records()
        next(r for r in rows if r["arm"] == "replay" and r["variant"] == "late" and r["fraction"] == 0.5)["prefix_cost_usd"] = None
        half = {r["fraction"]: r for r in self.cell("late", bench.analyze(manifest(), rows))["replay"]}[0.5]
        self.assertIsNone(half["cost"]["retained_prefix_usd"])
        self.assertEqual(half["cost"]["marginal_usd"], 3.0)

    def test_controls_pass_when_late_is_caught_and_early_is_missed(self):
        controls = self.summary["controls"]
        self.assertTrue(controls["ok"])
        observed = {(c["variant"], c["fraction"]): (c["expected"], c["observed"]) for c in controls["checks"]}
        self.assertEqual(observed[("late", 0.9)], ("identified", "identified"))
        self.assertEqual(observed[("early", 0)], ("identified", "identified"))
        self.assertEqual(observed[("early", 0.5)], ("missed", "missed"))

    def test_a_late_control_that_replay_misses_invalidates_the_run(self):
        rows = records()
        for r in rows:
            if r["arm"] == "replay" and r["variant"] == "late" and r["fraction"] == 0.9:
                r["passed"], r["category"] = True, "pass"
        controls = bench.analyze(manifest(), rows)["controls"]
        self.assertFalse(controls["ok"])
        self.assertIn("late", controls["failures"][0])

    def test_an_early_control_that_late_replay_catches_invalidates_the_run(self):
        rows = records()
        for r in rows:
            if r["arm"] == "replay" and r["variant"] == "early" and r["fraction"] == 0.9:
                r["passed"], r["category"] = False, "check_early"
        self.assertFalse(bench.analyze(manifest(), rows)["controls"]["ok"])

    def test_an_early_control_no_position_freezes_is_vacuous(self):
        plan = manifest()
        plan["tasks"][0]["interventions"][1]["effect_turn"] = 9
        rows = records()
        for r in rows:
            if r["arm"] == "replay" and r["variant"] == "early":
                r["passed"], r["category"] = False, "check_early"
        controls = bench.analyze(plan, rows)["controls"]
        self.assertFalse(controls["ok"])
        self.assertIn("no position freezes", controls["failures"][0])

    def test_by_type_reports_each_intervention_type_at_each_position(self):
        retrieval = next(t for t in self.summary["by_type"] if t["type"] == "retrieval_change")
        self.assertEqual(retrieval["expected_fidelity"], "potentially_poor")
        self.assertEqual([(p["fraction"], p["identified_by_full"], p["missed_by_replay"]) for p in retrieval["positions"]],
                         [(0, 1, 0), (0.5, 1, 1), (0.9, 1, 1)])

    def test_offline_summary_names_what_it_cannot_measure(self):
        measures = {u["measure"] for u in self.summary["unavailable"]}
        self.assertEqual(measures, {"provider_caching", "provider_latency", "retained_prefix_tokens"})
        self.assertTrue(all(u["reason"] for u in self.summary["unavailable"]))
        self.assertTrue(self.summary["limits"])

    def test_incomplete_or_duplicated_grids_are_rejected(self):
        rows = records()
        with self.assertRaisesRegex(ValueError, "Incomplete"):
            bench.analyze(manifest(), rows[:-1])
        with self.assertRaisesRegex(ValueError, "Duplicate"):
            bench.analyze(manifest(), rows + rows[-1:])
        with self.assertRaisesRegex(ValueError, "Incomplete"):
            bench.analyze(manifest(), [r for r in rows if not (r["arm"] == "base" and r["trial"] == 0)])

    def test_unscored_is_not_a_loss_or_a_negative_result(self):
        for arm, variant in [("full", "early"), ("base", "base"), ("replay", "early")]:
            rows = records()
            bad = next(r for r in reversed(rows) if r["arm"] == arm and r["variant"] == variant)
            bad.update(errored=True, category="scoring_failed", passed=False)
            summary = bench.analyze(manifest(), rows)
            cell = self.cell("early", summary)
            invalid = cell["replay"][-1] if arm == "replay" else cell["full"]
            self.assertIsNone(invalid["regression"])
            self.assertIn("scoring_failed", invalid["reason"])
            late = summary["positions"][-1]
            self.assertEqual(len(late["unscored"]), 3 if arm == "base" else 1)
            self.assertFalse(late["missed"])
            self.assertEqual(late["coverage"]["cells"], 3 - len(late["unscored"]))
            self.assertEqual(summary["totals"], self.summary["totals"])
            self.assertFalse(summary["controls"]["ok"])
            self.assertIn("unscored", bench.render(summary))

    def test_zero_prefix_control_checks_each_pair_not_just_totals(self):
        for field, value in [("passed", False), ("input_tokens", 101), ("prefix_cost_usd", 1), ("cost_usd", 2)]:
            rows = records()
            zero = [r for r in rows if r["fraction"] == 0 and r["variant"] == "neutral"]
            zero[0][field] = value
            if field == "input_tokens":
                zero[1][field] -= 1
            self.assertFalse(bench.analyze(manifest(), rows)["controls"]["ok"], field)

    def test_zero_turns_have_no_frozen_fraction(self):
        rows = records()
        for r in rows:
            r.update(total_turns=0, frozen_turns=0)
        summary = bench.analyze(dict(manifest(), mode="live"), rows)
        self.assertIsNone(summary["totals"]["replay"][0]["frozen_turn_fraction"])

    def test_pairing_ignores_record_order_but_not_an_absent_trial(self):
        rows = records()
        self.assertEqual(self.summary, bench.analyze(manifest(), rows[::2] + rows[1::2]))
        with self.assertRaisesRegex(ValueError, "Incomplete"):
            bench.analyze(manifest(), records(5))

    def test_controller_rejects_rebilling_the_prefix(self):
        control_rsim.verify_replay_costs(self.summary["totals"])
        self.summary["totals"]["replay"][1]["total_usd"] += 9
        with self.assertRaisesRegex(ValueError, "acquisition"):
            control_rsim.verify_replay_costs(self.summary["totals"])

    def test_report_tables_show_denominators(self):
        text = bench.render(self.summary)
        self.assertIn("| 90% | 2 | 1 | 1 | 0 | 50% | 50% (1/2) | task/early |", text)
        self.assertIn("Model: mock. Prices: synthetic.", text)
        self.assertIn("unavailable", text)


class PreflightTest(unittest.TestCase):
    def test_cli_argument_diagnostic_excludes_values(self):
        reason = bench.fork_failure(b"error: unexpected argument '--invalid-mode' found\nAuthorization: Bearer private")
        self.assertIn("--invalid-mode", reason)
        self.assertNotIn("private", reason)
        self.assertNotIn("private", bench.fork_failure(b"error: unexpected argument '--token=private' found"))

    def setUp(self):
        self.manifest = bench.load_manifest(bench.MANIFEST)
        self.specs = bench.load_specs(self.manifest, bench.MANIFEST.parent)

    def args(self, **changes):
        base = dict(action="offline", trials=None, jobs=1, task=[], confirm_live=False, provider=None, model=None,
                    alt_model=None, use_omlx_key=False)
        return argparse.Namespace(**{**base, **changes})

    def test_manifest_predefines_the_comparison(self):
        plan = self.manifest["analysis"]
        self.assertEqual(plan["frozen_fractions"], [0, 0.25, 0.5, 0.75, 0.9])
        self.assertEqual(plan["alpha"], 0.05)
        self.assertEqual({t["id"] for t in self.manifest["tasks"]},
                         {"refund_eligibility", "appointment_scheduling", "issue_filing", "support_escalation",
                          "multi_step_retrieval", "tool_retry_recovery"})
        kinds = {i["type"] for t in self.manifest["tasks"] for i in t["interventions"]}
        self.assertEqual(kinds, set(bench.TYPES))
        controls = [i["control"] for t in self.manifest["tasks"] for i in t["interventions"] if "control" in i]
        self.assertIn("late_positive", controls)
        self.assertIn("early_negative", controls)

    def test_offline_fixtures_are_mock_only_and_priced_synthetically(self):
        plan = bench.preflight(self.manifest, self.specs, self.args())
        self.assertEqual(plan["trials"], self.manifest["analysis"]["trials"])
        for spec in self.specs.values():
            self.assertEqual(spec["llm"]["kind"], "mock")
            models = {v["model"] for v in spec["variants"]}
            self.assertEqual(models - set(spec["model_pricing"]), set())

    def test_offline_refuses_a_live_provider_spec(self):
        specs = copy.deepcopy(self.specs)
        specs["refund_eligibility"]["llm"] = {"kind": "open_ai", "base_url": "http://127.0.0.1:9/v1"}
        with self.assertRaisesRegex(ValueError, "mock"):
            bench.preflight(self.manifest, specs, self.args())

    def test_live_needs_explicit_confirmation_provider_and_model(self):
        for changes in (dict(), dict(confirm_live=True), dict(confirm_live=True, provider="ollama"),
                        dict(provider="ollama", model="m")):
            with self.assertRaisesRegex(ValueError, "confirm-live"):
                bench.preflight(self.manifest, self.specs, self.args(action="live", **changes))

    def test_live_rejects_paid_providers_and_large_trial_counts(self):
        live = dict(action="live", confirm_live=True, model="m")
        with self.assertRaisesRegex(ValueError, "local"):
            bench.preflight(self.manifest, self.specs, self.args(provider="open_ai", **live))
        with self.assertRaisesRegex(ValueError, "trials"):
            bench.preflight(self.manifest, self.specs, self.args(provider="ollama", trials=11, **live))

    def test_minimum_resolves_the_two_sided_gap(self):
        live = self.args(action="live", confirm_live=True, provider="ollama", model="m")
        minimum = bench.preflight(self.manifest, self.specs, live)["trials"]
        self.assertEqual(minimum, 6)
        for trials in (4, minimum - 1):
            with self.assertRaisesRegex(ValueError, "at least 6"):
                bench.preflight(self.manifest, self.specs, self.args(trials=trials))
        summary = bench.analyze(manifest(), records(minimum))
        self.assertEqual(summary["positions"][-1]["effect_gap"]["systematic"], 1)

    def test_an_intervention_a_fork_cannot_apply_is_refused(self):
        specs = copy.deepcopy(self.specs)
        specs["refund_eligibility"]["variants"][1]["guards"] = [{"kind": "x"}]
        with self.assertRaisesRegex(ValueError, "system prompt or model"):
            bench.preflight(self.manifest, specs, self.args())

    def test_unknown_task_filter_is_refused(self):
        with self.assertRaisesRegex(ValueError, "Unknown task"):
            bench.preflight(self.manifest, self.specs, self.args(task=["nope"]))

    def test_live_specs_swap_the_mock_for_the_chosen_model(self):
        spec = bench.live_spec(self.specs["refund_eligibility"], "http://127.0.0.1:1/v1", "real-model", "other-model")
        self.assertEqual(spec["llm"], {"kind": "open_ai", "base_url": "http://127.0.0.1:1/v1", "api_key_env": "RSIM_VERIFY_KEY"})
        self.assertEqual({v["model"] for v in spec["variants"]}, {"real-model", "other-model"})
        self.assertEqual(spec["model_pricing"], {})
        self.assertNotIn("rules", json.dumps(spec["llm"]))


def built():
    try:
        control_rsim.check_identity(json.loads(control_rsim.STAMP.read_text()), control_rsim.identity())
        return True
    except (OSError, ValueError):
        return False


@unittest.skipUnless(built(), "needs scripts/control_rsim.py build for the current checkout")
class OfflineRunTest(unittest.TestCase):
    TRIALS = 8

    @classmethod
    def setUpClass(cls):
        cls.folder = Path(tempfile.mkdtemp(prefix="replay-benchmark-test-", dir=control_rsim.ROOT / "target"))
        cls.summary, cls.records = bench.run_offline(cls.folder / "all", trials=cls.TRIALS, jobs=4)
        cls.positions = {p["fraction"]: p for p in cls.summary["positions"]}

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.folder)

    def cell(self, task, variant):
        return next(c for c in self.summary["cells"] if (c["task"], c["variant"]) == (task, variant))

    def test_every_planned_episode_ran_on_the_mock_through_run_and_fork(self):
        cells = sum(len(t["interventions"]) for t in bench.load_manifest(bench.MANIFEST)["tasks"])
        self.assertEqual(cells, 24)
        self.assertEqual(self.summary["episodes"], {"base": 6 * self.TRIALS, "full": cells * self.TRIALS,
                                                    "replay": cells * 5 * self.TRIALS, "errored": 0})
        self.assertEqual(len(self.records), sum(v for k, v in self.summary["episodes"].items() if k != "errored"))
        self.assertFalse(any(r["live"] for r in self.records))
        self.assertEqual(self.summary["mode"], "offline")
        for r in self.records:
            if r["arm"] == "replay":
                self.assertEqual(r["scope"], "recorded_state" if r["frozen_turns"] else "end_to_end")
                self.assertEqual(r["fork_mode"], "counterfactual")
                self.assertEqual(r["total_turns"], 10)
            else:
                self.assertEqual(r["scope"], "end_to_end")

    def test_controls_hold_late_is_caught_and_early_is_missed(self):
        self.assertTrue(self.summary["controls"]["ok"], self.summary["controls"]["failures"])
        late = self.cell("refund_eligibility", "json_summary")
        self.assertTrue(late["full"]["regression"])
        self.assertTrue(all(r["regression"] for r in late["replay"]))
        early = self.cell("refund_eligibility", "broad_policy_search")
        self.assertTrue(early["full"]["regression"])
        self.assertEqual([r["regression"] for r in early["replay"]], [True, False, False, False, False])
        self.assertEqual([r["frozen_turns"] for r in early["replay"]], [0, 2, 5, 7, 9])

    def test_full_execution_regressions_missed_by_late_replay_are_counted(self):
        start, late = self.positions[0]["regressions"], self.positions[0.9]["regressions"]
        self.assertGreaterEqual(start["identified_by_full"], 8)
        self.assertEqual(start["missed_by_replay"], 0)
        self.assertEqual(start["recall"], 1.0)
        self.assertGreater(late["missed_by_replay"], 0)
        self.assertLess(late["recall"], 1.0)
        missed = [self.positions[f]["regressions"]["missed_by_replay"] for f in (0, 0.25, 0.5, 0.75, 0.9)]
        self.assertEqual(missed, sorted(missed))
        self.assertIn({"task": "refund_eligibility", "variant": "broad_policy_search"}, self.positions[0.9]["missed"])

    def test_replay_from_the_start_reproduces_full_execution_exactly(self):
        for cell in self.summary["cells"]:
            start = cell["replay"][0]
            self.assertEqual(start["gap"]["reading"], "identical", cell["variant"])
            self.assertEqual(start["passed"], cell["full"]["passed"], cell["variant"])
            self.assertEqual(start["cost"]["marginal_usd"], cell["full"]["cost_usd"], cell["variant"])
            self.assertEqual(start["cost"]["retained_prefix_usd"], 0.0)
            self.assertEqual(start["tokens"]["input"], cell["full"]["tokens"]["input"], cell["variant"])
            self.assertEqual(start["tokens"]["output"], cell["full"]["tokens"]["output"], cell["variant"])

    def test_consumed_tokens_and_cost_fall_as_more_turns_are_frozen(self):
        for cell in self.summary["cells"]:
            costs = [r["cost"]["marginal_usd"] for r in cell["replay"]]
            tokens = [r["tokens"]["input"] + r["tokens"]["output"] for r in cell["replay"]]
            kept = [r["cost"]["retained_prefix_usd"] for r in cell["replay"]]
            self.assertEqual(costs, sorted(costs, reverse=True), cell["variant"])
            self.assertEqual(tokens, sorted(tokens, reverse=True), cell["variant"])
            self.assertEqual(kept, sorted(kept), cell["variant"])
            self.assertGreater(costs[-1], 0)
        totals = self.summary["totals"]
        for row in totals["replay"]:
            self.assertAlmostEqual(row["total_usd"], totals["base_acquisition"]["usd"] + row["marginal_usd"], places=6)
            self.assertLessEqual(row["marginal_usd"], totals["full"]["marginal_usd"])

    def test_saving_is_measured_from_consumed_work_not_inferred_from_frozen_turns(self):
        totals = self.summary["totals"]
        self.assertEqual([r["frozen_turn_fraction"] for r in totals["replay"]], [0.0, 0.2, 0.5, 0.7, 0.9])
        for row in totals["replay"]:
            spent = sum(r["cost_usd"] for r in self.records if r["arm"] == "replay" and r["fraction"] == row["fraction"])
            self.assertAlmostEqual(row["marginal_usd"], spent, places=5)
            self.assertEqual(row["marginal_ratio"], round(row["marginal_usd"] / totals["full"]["marginal_usd"], 4))
            if row["fraction"]:
                self.assertNotEqual(row["marginal_ratio"], round(1 - row["frozen_turn_fraction"], 4))

    def test_a_format_change_that_breaks_frozen_state_is_a_replay_only_alarm(self):
        cell = self.cell("appointment_scheduling", "slug_references")
        self.assertFalse(cell["full"]["regression"])
        flags = {r["fraction"]: r["regression"] for r in cell["replay"]}
        self.assertEqual(flags, {0: False, 0.25: False, 0.5: False, 0.75: True, 0.9: False})
        self.assertIn({"task": "appointment_scheduling", "variant": "slug_references"}, self.positions[0.75]["false_alarms"])

    def test_a_benign_early_change_stays_within_noise_of_full_execution(self):
        cell = self.cell("appointment_scheduling", "conflict_check_first")
        readings = {r["gap"]["reading"] for r in cell["replay"]}
        self.assertFalse(cell["full"]["regression"])
        self.assertNotIn("systematic", readings)
        self.assertIn("within_noise", readings)

    def test_the_same_inputs_give_the_same_records(self):
        again, records = bench.run_offline(self.folder / "again", trials=6, jobs=2, tasks=["issue_filing", "issue_filing"])
        first, first_records = bench.run_offline(self.folder / "first", trials=6, jobs=3, tasks=["issue_filing"])
        self.assertIn("subset", again["controls"]["reason"])
        varies = ("duration_ms", "episode_id", "base_episode_id")
        stable = lambda rows: [{k: v for k, v in r.items() if k not in varies} for r in rows]
        self.assertEqual(stable(records), stable(first_records))
        self.assertEqual(again["positions"][2]["regressions"], first["positions"][2]["regressions"])

    def test_abort_keeps_commands_and_completed_episodes(self):
        folder = self.folder / "abort"
        original = bench.subprocess.run
        calls = []

        def fail_second_fork(argv, **kwargs):
            calls.append(argv[1])
            if len(calls) == 3:
                stderr = b"error: missing fork checkpoint at turn 2\nAuthorization: Bearer synthetic-secret"
                return bench.subprocess.CompletedProcess(argv, 2, b"", stderr)
            return original(argv, **kwargs)

        with mock.patch.object(bench.subprocess, "run", fail_second_fork), self.assertRaisesRegex(ValueError, "fork failed") as error:
            bench.run_offline(folder, trials=6, jobs=1, tasks=["refund_eligibility"])
        commands = [json.loads(line) for line in (folder / "commands.jsonl").read_text().splitlines()]
        rows = [json.loads(line) for line in (folder / "records.jsonl").read_text().splitlines()]
        self.assertEqual(len(commands), len(calls))
        self.assertEqual(commands[2]["exit"], 2)
        self.assertIn("missing fork checkpoint", commands[2].get("stderr_reason", ""))
        self.assertIn(commands[2]["stderr_reason"], str(error.exception))
        self.assertNotIn("synthetic-secret", str(error.exception))
        self.assertFalse(any(b"synthetic-secret" in path.read_bytes() for path in folder.rglob("*") if path.is_file()))
        self.assertEqual(len(rows), 30 + len(calls) - 2)
        self.assertFalse((folder / "summary.json").exists())
        self.assertFalse((folder / "refund_eligibility/packs").exists())
        self.assertFalse((folder / "refund_eligibility/episodes.jsonl").exists())

    def test_measured_batches_and_reuse_weighted_prefix(self):
        commands = [json.loads(l) for l in (self.folder / "all/commands.jsonl").read_text().splitlines()]
        self.assertTrue(all(c["elapsed_ns"] > 0 for c in commands))
        totals = self.summary["totals"]
        self.assertGreater(totals["base_and_full_elapsed_ns"], 0)
        for position in totals["replay"]:
            rows = [r for r in self.records if r["fraction"] == position["fraction"]]
            self.assertGreater(position["elapsed_ns"], 0)
            self.assertEqual(position["episode_ms_sum"], sum(r["duration_ms"] for r in rows))
            self.assertAlmostEqual(position["retained_prefix_usd"], sum(r["prefix_cost_usd"] for r in rows))
            self.assertTrue(all(abs(r["cost_usd"] * 1e6 - r["input_tokens"] - 4 * r["output_tokens"]) < 1e-6 for r in rows))

    def test_evidence_files_are_machine_readable(self):
        folder = self.folder / "all"
        rows = [json.loads(line) for line in (folder / "records.jsonl").read_text().splitlines()]
        self.assertEqual(rows, self.records)
        self.assertEqual(json.loads((folder / "summary.json").read_text()), json.loads(json.dumps(self.summary)))
        self.assertTrue((folder / "summary.md").read_text().startswith("# Replay fidelity"))
        self.assertFalse(list(folder.glob("*/packs")))


class StubEngine(http.server.BaseHTTPRequestHandler):
    """A loopback stand-in for a local engine: one fixed text reply and fixed usage. No model runs."""
    PROMPT, COMPLETION = 120, 8
    chats = 0

    def reply(self, body):
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.reply({"data": [{"id": "stub-model"}]})

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        type(self).chats += 1
        body = {"id": "stub", "object": "chat.completion", "model": "stub-model",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "Noted."}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": self.PROMPT, "completion_tokens": self.COMPLETION,
                          "total_tokens": self.PROMPT + self.COMPLETION}}
        if self.server.omit == "usage":
            del body["usage"]
        elif self.server.omit and self.chats == 2:
            del body["usage"][self.server.omit]
        self.reply(body)

    def log_message(self, *_):
        pass


@unittest.skipUnless(built(), "needs scripts/control_rsim.py build for the current checkout")
class LiveWiringTest(unittest.TestCase):
    """Drives the opt-in live path against a loopback stub. It checks the wiring and the accounting, not a model."""

    def run_stub(self, keep_raw, omit=None):
        StubEngine.chats = 0
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), StubEngine)
        server.omit = omit
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        folder = Path(tempfile.mkdtemp(prefix="replay-benchmark-test-", dir=control_rsim.ROOT / "target"))
        self.addCleanup(shutil.rmtree, folder)
        args = argparse.Namespace(action="live", trials=None, jobs=None, task=["issue_filing"], confirm_live=True, provider="ollama",
                                  model="stub-model", alt_model=None, use_omlx_key=False, keep_raw=keep_raw)
        with mock.patch.dict(live_rsim.PORTS, {"ollama": server.server_address[1]}):
            return folder, bench.run_live(args, folder)

    def test_live_rejects_missing_usage_even_on_one_reply_in_a_multi_turn_episode(self):
        for field in ("usage", "prompt_tokens", "completion_tokens"):
            with self.subTest(omit=field), self.assertRaisesRegex(ValueError, "usage"):
                self.run_stub(keep_raw=False, omit=field)

    def test_live_keep_raw_retains_packs_and_episodes(self):
        folder, summary = self.run_stub(keep_raw=True)
        task = folder / "issue_filing"
        expected = summary["episodes"]["base"] + summary["episodes"]["full"]
        with self.subTest(artifact="packs"):
            self.assertEqual(len(list((task / "packs").glob("*.simpack.json"))), expected)
        with self.subTest(artifact="episodes.jsonl"):
            episodes = task / "episodes.jsonl"
            self.assertTrue(episodes.is_file())
            self.assertEqual(len(episodes.read_text().splitlines()), expected)

    def test_live_path_reports_measured_tokens_and_no_invented_cost(self):
        folder, summary = self.run_stub(keep_raw=False)
        self.assertFalse((folder / "issue_filing/packs").exists())
        self.assertFalse((folder / "issue_filing/episodes.jsonl").exists())
        records = [json.loads(line) for line in (folder / "records.jsonl").read_text().splitlines()]
        self.assertEqual(summary["mode"], "live")
        self.assertEqual(summary["episodes"], {"base": 6, "full": 18, "replay": 90, "errored": 0})
        self.assertTrue(all(r["live"] and r["cost_usd"] is None and r["prefix_cost_usd"] is None for r in records))
        self.assertEqual(sum(r["input_tokens"] for r in records), StubEngine.PROMPT * StubEngine.chats)
        self.assertEqual(sum(r["output_tokens"] for r in records), StubEngine.COMPLETION * StubEngine.chats)
        self.assertGreater(StubEngine.chats, 0)
        self.assertTrue(all(r["cache_read_tokens"] is None and r["cache_write_tokens"] is None for r in records))
        for arm in [summary["totals"]["base_acquisition"], summary["totals"]["full"], *summary["totals"]["replay"]]:
            self.assertIsNone(arm["tokens"]["cache_read"])
            self.assertIsNone(arm["tokens"]["cache_write"])
        self.assertIsNone(summary["totals"]["full"]["total_usd"])
        self.assertIsNone(summary["totals"]["replay"][2]["marginal_ratio"])
        self.assertIn("cost_usd", {u["measure"] for u in summary["unavailable"]})
        self.assertIsNone(summary["controls"]["ok"])
        self.assertNotIn("model_replacement", {c["type"] for c in summary["cells"]})
        self.assertEqual([n["variant"] for n in summary["not_run"]], ["issue_filing/small_model"])
        self.assertIn("stub-model", summary["labels"]["model"])


if __name__ == "__main__":
    unittest.main()
