import unittest

from control_rsim import check_identity, verify


class EvidenceTest(unittest.TestCase):
    def setUp(self):
        arm = dict(scheduled=2, finished=2, scored=2, passed=0, independent_sources=1, scenarios=1, fresh=2, reused=0)
        pairs = dict(scheduled_pairs=2, comparable_pairs=2, wins=2, losses=0, ties=0, scenarios=1, fresh_pairs=2,
                     reused_pairs=0, source_mean=1.0, sources=dict(total=1, any_loss=0, all_wins=1, any_win=1, all_losses=0),
                     scope_pairs=dict(end_to_end=2, recorded_state=0, unknown=0))
        digest = "ab" * 32
        stamp = dict(schema="stamp/v1", turns=dict(digest=digest, scenarios=1, trials=2),
                     judge=dict(model="simulated-judge", prompt_version="v", checks_digest=digest, checks=1),
                     arms=[dict(variant_id=variant, is_baseline=variant == "baseline", model="mock", resolved_models=["mock"],
                                prompt_digest=digest, tools_digest=digest) for variant in ("baseline", "policy_checked")])
        self.report = dict(spec_name="rsim-showcase", run_id="r", planned_episodes=4,
                           engine_version="0.0.0", created_at="2026-01-01T00:00:00Z", stamp=stamp,
                           completed_episodes=4, cache_hits=0, scheduled_per_variant=2, episodes_per_sec=4.0, total_tool_calls=6,
                           strategy="full", search_only=False, pruned_episodes=0,
                           scope=dict(end_to_end=4, recorded_state=0, unknown=0),
                           release=dict(requested=False, supported=False, status="not_requested",
                                        method="source-rule/v1", assumptions=["independent sources"]),
                           variants=[dict(pruned=False, variant_id="baseline", is_baseline=True, observed=arm),
                                     dict(pruned=False, variant_id="policy_checked", is_baseline=False, observed=dict(arm, passed=2),
                                          evidence=dict(outcome="insufficient_evidence", observed=pairs, difference=1.0,
                                                        bound_low=-1.0, bound_high=1.0,
                                                        release=dict(requested=False, supported=False, status="not_requested")))])
        self.episodes = [
            dict(variant_id=variant, scenario_id="eligible_refund", trial=trial, run_id="r",
                 cache_hit=False, grade=dict(status="graded", passed=variant == "policy_checked"), turns=[{}],
                 provenance=dict(scope="end_to_end", fixed_prefix_turns=0, evaluated_turns=1, recorded_user_turns=0,
                                 recorded_tool_answers=0),
                 tool_calls=[dict(tool=name, ok=True, turn=0) for name in tools])
            for variant, tools in [("baseline", ["get_order"]), ("policy_checked", ["get_order", "check_policy"])]
            for trial in range(2)
        ]

    def test_fresh_episode_has_no_fork_cost_claim(self):
        self.episodes[0]["fork"] = {"mode": "reproduce"}
        with self.assertRaisesRegex(ValueError, "fork"):
            verify("showcase", self.report, self.episodes)

    def test_expected_split(self):
        verify("showcase", self.report, self.episodes)

    def test_ordinary_journey_rejects_cached_totals(self):
        self.report["cache_hits"] = 1
        with self.assertRaisesRegex(ValueError, "cached work"):
            verify("showcase", self.report, self.episodes)

    def test_adaptive_or_invented_pruning_savings_are_rejected(self):
        for field, value in [("strategy", "early_stop"), ("search_only", True), ("pruned_episodes", 1)]:
            with self.assertRaises(ValueError):
                verify("showcase", {**self.report, field: value}, self.episodes)
        bad = dict(self.report)
        bad["variants"] = [dict(pruned_episodes=0, pruned_cost_savings_usd=1.25) for _ in range(2)]
        with self.assertRaisesRegex(ValueError, "unknown savings"):
            verify("showcase", bad, self.episodes)

    def test_uncached_fixture_rejects_reuse_even_in_a_fixed_run(self):
        for field in ["cache_hits", "regraded_episodes", "causal_prefix_reused_episodes", "carried_episodes"]:
            with self.assertRaises(ValueError):
                verify("showcase", {**self.report, field: 1}, self.episodes)

    def test_missing_result(self):
        with self.assertRaisesRegex(ValueError, "Missing"):
            verify("showcase", self.report, self.episodes[:-1])

    def test_duplicate_trial(self):
        self.episodes[0]["trial"] = 1
        with self.assertRaisesRegex(ValueError, "Duplicate"):
            verify("showcase", self.report, self.episodes)

    def test_stale_episode(self):
        self.episodes[0]["run_id"] = "other"
        with self.assertRaisesRegex(ValueError, "stale"):
            verify("showcase", self.report, self.episodes)

    def test_incomplete_grade(self):
        self.episodes[0]["grade"]["status"] = "scoring_failed"
        with self.assertRaisesRegex(ValueError, "graded"):
            verify("showcase", self.report, self.episodes)

    def test_ordinary_journey_omits_call_evidence(self):
        for row in [self.episodes[0], self.episodes[0]["tool_calls"][0]]:
            for field in ["process_evidence", "tool_aliases", "grading_evidence", "episodeLimitMicrousd"]:
                with self.subTest(field=field):
                    row[field] = []
                    with self.assertRaisesRegex(ValueError, "Private call evidence"):
                        verify("showcase", self.report, self.episodes)
                    del row[field]

    def test_ordinary_journey_rejects_repair_evidence(self):
        self.episodes[0]["receiptId"] = "repair"
        with self.assertRaisesRegex(ValueError, "Repair identity"):
            verify("showcase", self.report, self.episodes)
        del self.episodes[0]["receiptId"]
        self.episodes[0]["grade"]["assertions"] = [{"label": "check", "retained": True}]
        with self.assertRaisesRegex(ValueError, "Retained verdict"):
            verify("showcase", self.report, self.episodes)

    def test_ordinary_journey_has_no_frozen_evidence(self):
        self.episodes[0]["grade"]["frozen"] = {"receipts": []}
        with self.assertRaisesRegex(ValueError, "frozen receipt"):
            verify("showcase", self.report, self.episodes)

    def test_ordinary_journey_never_claims_hosted_state(self):
        self.episodes[0]["grade"]["assertions"] = [{"label": "state_check(0)", "stateCounts": [1]}]
        with self.assertRaisesRegex(ValueError, "Hosted state evidence"):
            verify("showcase", self.report, self.episodes)

    def test_clean_exit_is_not_approval(self):
        self.report["release"]["status"] = "approved"
        with self.assertRaisesRegex(ValueError, "none was requested"):
            verify("showcase", self.report, self.episodes)

    def test_one_source_carries_no_interval_or_decision(self):
        evidence = self.report["variants"][1]["evidence"]
        evidence["interval"] = dict(low=0.2, high=1.0, nominal_confidence=0.95, method="source-mean-bound/v1")
        with self.assertRaisesRegex(ValueError, "interval"):
            verify("showcase", self.report, self.episodes)
        del evidence["interval"]
        evidence["outcome"] = "decision_met"
        with self.assertRaisesRegex(ValueError, "Unsupported release"):
            verify("showcase", self.report, self.episodes)

    def test_a_recorded_or_unlabelled_start_is_not_end_to_end(self):
        with self.assertRaisesRegex(ValueError, "end-to-end evaluations"):
            verify("showcase", {**self.report, "scope": dict(end_to_end=3, recorded_state=1, unknown=0)}, self.episodes)
        conditional = dict(scope="recorded_state", source=dict(kind="trace_seed", id="seed", digest="sha256:0"),
                           fixed_prefix_turns=0, evaluated_turns=1, recorded_user_turns=1, recorded_tool_answers=0)
        for provenance in [conditional, None, dict(self.episodes[0]["provenance"], fixed_prefix_turns=1)]:
            episodes = [dict(self.episodes[0], provenance=provenance), *self.episodes[1:]]
            with self.assertRaisesRegex(ValueError, "Not an end-to-end episode"):
                verify("showcase", self.report, episodes)
        self.report["variants"][1]["evidence"]["observed"]["scope_pairs"] = dict(end_to_end=0, recorded_state=0, unknown=2)
        with self.assertRaisesRegex(ValueError, "Pairs must be end to end"):
            verify("showcase", self.report, self.episodes)

    def test_complete_fixture_reports_no_missing_pairs(self):
        gaps = dict(unscored=0, absent=1)
        self.report["variants"][1]["evidence"]["observed"]["missing"] = dict(
            candidate_only=0, baseline_only=0, both=1, unlocated=0, baseline=gaps, candidate=gaps)
        with self.assertRaisesRegex(ValueError, "missing pairs"):
            verify("showcase", self.report, self.episodes)

    def test_complete_fixture_cannot_be_downgraded_for_missing_results(self):
        self.report["variants"][1]["evidence"]["missingness_downgraded"] = True
        with self.assertRaisesRegex(ValueError, "missingness downgrade"):
            verify("showcase", self.report, self.episodes)

    def test_one_source_carries_no_confidence_range_and_reports_its_mean(self):
        candidate = self.report["variants"][1]
        candidate["ci_low"] = 0.2
        with self.assertRaisesRegex(ValueError, "confidence range"):
            verify("showcase", self.report, self.episodes)
        candidate["ci_low"] = None
        candidate["paired"] = {"cluster_ci_high": 0.3}
        with self.assertRaisesRegex(ValueError, "confidence range"):
            verify("showcase", self.report, self.episodes)
        candidate["paired"]["cluster_ci_high"] = None
        candidate["evidence"]["bound_low"] = 0.2
        with self.assertRaisesRegex(ValueError, "confidence range"):
            verify("showcase", self.report, self.episodes)
        candidate["evidence"]["bound_low"] = -1.0
        verify("showcase", self.report, self.episodes)
        del candidate["evidence"]["observed"]["source_mean"]
        with self.assertRaisesRegex(ValueError, "pair difference"):
            verify("showcase", self.report, self.episodes)

    def test_reused_work_is_not_fresh(self):
        self.report["variants"][0]["observed"].update(fresh=1, reused=1)
        with self.assertRaisesRegex(ValueError, "observed counts"):
            verify("showcase", self.report, self.episodes)

    def test_stale_build(self):
        stamp = dict(commit="same", binary_sha256="old", tree_sha256="old")
        for field in ("tree_sha256", "binary_sha256"):
            with self.assertRaisesRegex(ValueError, "changed"):
                check_identity(stamp, {**stamp, field: "new"})


class LiveEvidenceTest(unittest.TestCase):
    def setUp(self):
        import argparse
        import live_rsim
        self.live = live_rsim
        parser = argparse.ArgumentParser()
        live_rsim.options(parser)
        self.args = parser.parse_args(["--provider", "omlx", "--model", "synthetic"])
        self.args.action = "live"
        self.config = live_rsim.spec(self.args, 1, ["function"], "http://127.0.0.1:1/v1")
        self.report = dict(spec_name="rsim-live", run_id="r", planned_episodes=1, completed_episodes=1)
        code = self.config["scenarios"][0]["assertions"][1]["substring"]
        self.episode = dict(run_id="r", variant_id="function_0", scenario_id="tracking", trial=0, cache_hit=False,
                            is_live_llm=True, model_calls=2, first_llm_request={"model": "synthetic"},
                            usage=dict(input_tokens=20, output_tokens=10), duration_ms=1, cost_usd=0,
                            turns=[dict(assistant_reply=code)], grade=dict(status="graded", passed=True),
                            final_world_tables={"shipments": [dict(order_id="ORD-731", tracking=code)]},
                            tool_calls=[dict(tool="track_order", ok=True, args=dict(order_id="ORD-731"),
                                             output=dict(tracking=code))])

    def test_real_execution_and_hidden_result_required(self):
        def passed(**overrides):
            return self.live.summarize(self.config, self.report, [dict(self.episode, **overrides)])["passed"]
        self.assertEqual(passed(), 1)
        self.assertEqual(passed(model_calls=1), 0)
        self.assertEqual(passed(tool_calls=self.episode["tool_calls"] * 2), 0)
        self.assertEqual(passed(tool_calls=[dict(self.episode["tool_calls"][0], wire_observed=True)]), 0)
        self.assertEqual(passed(first_llm_request=dict(model="synthetic", leaked=self.episode["turns"])), 0)
        self.assertEqual(passed(usage=dict(input_tokens=0, output_tokens=0)), 0)
        for bad in [dict(is_live_llm=False), dict(cache_hit=True), dict(run_id="other")]:
            with self.assertRaises(ValueError):
                passed(**bad)

    def test_command_observation_is_not_an_execution(self):
        code = self.episode["turns"][0]["assistant_reply"]
        observation = dict(tool="run_command", ok=True, args=dict(command="orders track --order-id ORD-731"),
                           output=dict(tracking=code), wire_observed=True)
        self.config["variants"][0]["id"] = self.episode["variant_id"] = "cli_0"
        self.episode["tool_calls"].append(observation)
        def summary():
            return self.live.summarize(self.config, self.report, [self.episode])
        self.assertEqual(summary()["passed"], 1)
        self.assertEqual(summary()["episodes"][0]["tool_calls"], 1)
        observation["args"]["command"] = "orders track --order-id WRONG"
        self.assertEqual(summary()["passed"], 0)

    def test_consent_and_bounds_before_network(self):
        from unittest.mock import patch
        with patch("live_rsim.catalog", side_effect=AssertionError("unexpected inference probe")):
            with self.assertRaises(ValueError):
                self.live.plan(self.args)
            self.args.confirm_live = True
            self.args.trials = 11
            with self.assertRaises(ValueError):
                self.live.plan(self.args)
            self.args.provider = "open_ai"
            self.args.trials = 1
            for cap in [None, float("inf"), 0.000001, 11]:
                self.args.budget_usd = cap
                self.args.input_per_m = self.args.output_per_m = 1
                with self.assertRaises(ValueError):
                    self.live.plan(self.args)

    def test_discovery_no_credentials_or_inference(self):
        from unittest.mock import patch
        with patch("live_rsim.endpoint", return_value=(8000, "private")), patch("live_rsim.http.client.HTTPConnection") as client:
            response = client.return_value.getresponse.return_value
            response.status = 200
            response.read.return_value = b'{"data":[{"id":"local"},{"id":"a:cloud"},{"id":"bad;id"}]}'
            offer, = self.live.discover(self.args)
            client.assert_called_once_with("127.0.0.1", 8000, timeout=2)
            client.return_value.request.assert_called_once_with("GET", "/v1/models", headers={})
            self.assertEqual(offer["models"], ["local"])
            self.assertNotIn("private", str(offer))
            response.status = 401
            self.assertEqual(self.live.discover(self.args)[0]["status"], "auth_required")
            response.status = 302
            self.assertEqual(self.live.discover(self.args), [])

    def test_denied_loopback_is_not_an_empty_catalog(self):
        from unittest.mock import patch
        with patch("live_rsim.endpoint", return_value=(8000, None)), patch("live_rsim.catalog", side_effect=PermissionError):
            offer, = self.live.discover(self.args)
            self.assertEqual(offer["status"], "permission_denied")
            self.assertIn("loopback", offer["remedy"])

    def test_each_response_requires_usage(self):
        valid = {"usage": {"prompt_tokens": 100, "completion_tokens": 20}}
        self.live.verify_usage([valid, valid])
        for invalid in [{}, {"usage": None}, {"usage": {"prompt_tokens": 4}},
                        {"usage": {"prompt_tokens": 0, "completion_tokens": 1}}]:
            for records in ([invalid, valid], [valid, invalid]):
                with self.assertRaises(ValueError):
                    self.live.verify_usage(records)

    def test_bad_settings_are_distinct_from_stopped_engine(self):
        from unittest.mock import patch
        self.args.use_omlx_key = True
        with patch("live_rsim.endpoint", side_effect=ValueError("private")):
            error, = self.live.discover(self.args)
            self.assertEqual(error["status"], "settings_error")
            self.assertNotIn("private", str(error))
        with patch("live_rsim.endpoint", return_value=(8000, "key")), patch("live_rsim.catalog", side_effect=ConnectionRefusedError):
            self.assertEqual(self.live.discover(self.args), [])
