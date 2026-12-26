#!/usr/bin/env python3
"""Drive the local rsim CLI against checked-in synthetic fixtures (POSIX only)."""

import argparse
import errno
import hashlib
import http.client
import json
import os
from pathlib import Path
import pty
import re
import subprocess
import sys
import tempfile

import live_rsim

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "target/debug/rsim"
STAMP = ROOT / "target/rsim-build.json"
CASES = {
    "showcase": {
        ("baseline", "eligible_refund"): [("get_order", True)],
        ("policy_checked", "eligible_refund"): [("get_order", True), ("check_policy", True)],
    },
    "dispatch": {
        ("triage", "retry_create"): [
            ("find_issue", True), ("create_issue", False), ("create_issue", True), ("list_issues", True)
        ],
        ("triage", "avoid_duplicate"): [("find_issue", True), ("list_issues", True)],
    },
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT)


def source():
    paths = git("ls-files", "-co", "--exclude-standard", "-z").split(b"\0")
    files = {}
    for name in sorted(filter(None, paths)):
        path = ROOT / os.fsdecode(name)
        if path.is_file():
            files[str(path.relative_to(ROOT))] = [path.stat().st_mode, digest(path.read_bytes())]
    return {"commit": git("rev-parse", "HEAD").decode().strip(),
            "dirty": bool(git("status", "--porcelain")), "tree_sha256": digest(json.dumps(files).encode())}


def identity():
    return {**source(), "binary_sha256": digest(BINARY.read_bytes()),
            "version": subprocess.check_output([BINARY, "--version"], text=True).strip()}


def check_identity(expected, actual):
    require(expected == actual, "Source or executable changed. Run scripts/control_rsim.py build and retry.")


def drive(args, folder, env=None, *, expected_exit=0):
    # Keep the terminal transcript separate from stderr; never attach to the caller's terminal.
    master, slave = pty.openpty()
    with os.fdopen(master, "rb", buffering=0) as terminal, (folder / (args[0] + ".stderr")).open("wb") as err:
        try:
            proc = subprocess.Popen([BINARY, *args], cwd=ROOT, env=env, stdin=subprocess.DEVNULL, stdout=slave, stderr=err)
        finally:
            os.close(slave)
        with proc, (folder / (args[0] + ".stdout")).open("wb") as out:
            try:
                while chunk := terminal.read(8192):
                    out.write(chunk)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
        step = {"argv": [str(BINARY), *args], "pid": proc.pid, "exit": proc.returncode}
        (folder / (args[0] + ".json.log")).write_text(json.dumps(step))
        require(proc.returncode == expected_exit, f"{args[0]} exited {proc.returncode}, expected {expected_exit}. Inspect {err.name} and check loopback permissions.")


def verify_stamp(report, served):
    hexdigest = re.compile(r"[0-9a-f]{64}")
    stamp = report.get("stamp") or {}
    require(report.get("engine_version") and re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ", report.get("created_at", "")),
            "Missing engine version or creation time")
    require(stamp.get("schema") == "stamp/v1" and hexdigest.fullmatch(stamp["turns"]["digest"])
            and hexdigest.fullmatch(stamp["judge"]["checks_digest"]) and stamp["judge"]["model"], "Incomplete run stamp")
    require(sorted(arm["variant_id"] for arm in stamp["arms"]) == sorted(v["variant_id"] for v in report["variants"]),
            "Stamp arms do not match variants")
    for arm in stamp["arms"]:
        require(hexdigest.fullmatch(arm["prompt_digest"]) and hexdigest.fullmatch(arm["tools_digest"])
                and arm["model"] == "mock" and arm.get("resolved_models") == (["mock"] if served else None),
                f"Incomplete arm stamp: {arm['variant_id']}")


def verify(name, report, episodes):
    cases = CASES[name]
    expected = {(variant, scenario, trial) for variant, scenario in cases for trial in range(2)}
    require(report["spec_name"] == "rsim-" + name and report["run_id"], "Wrong run identity")
    require(report["planned_episodes"] == report["completed_episodes"] == len(episodes) == len(expected),
            "Missing or incomplete episodes")
    require(report["scheduled_per_variant"] == 2 * len({case for _, case in cases}), "Incorrect comparison schedule")
    require(report["strategy"] == "full" and report["search_only"] is False, "Offline journeys must be fixed-horizon full runs")
    require(report["pruned_episodes"] == 0, "Unexpected pruning in a full run")
    for variant in report["variants"]:
        require(variant.get("pruned_episodes", 0) == 0 and "pruned_cost_savings_usd" not in variant,
                "Full-run pruning metadata must report zero skips and unknown savings")
    require(not report.get("budget_exhausted") and not report.get("budget_skipped_episodes"), "Unexpected budget stop")
    require(report["cache_hits"] == 0, "Unexpected cached work in a fresh run")
    reuse = ("regraded_episodes", "causal_prefix_reused_episodes", "carried_episodes")
    require(not any(report.get(key) for key in reuse) and report["episodes_per_sec"] > 0, "Expected fresh work")
    require(report["total_tool_calls"] == 2 * sum(map(len, cases.values())), "Unexpected tool count")
    verify_layers(report)
    verify_stamp(report, served=name == "showcase")
    # Both fixtures run every conversation themselves: nothing starts from a recording.
    require(report.get("scope") == {"end_to_end": len(expected), "recorded_state": 0, "unknown": 0},
            "Offline journeys must be end-to-end evaluations")
    for episode in episodes:
        require("stub_policy" not in episode and "grade_on_stubs" not in episode, "Unexpected hosted grading policy")
        require("fork" not in episode, "Unexpected fork in fresh work")
        key = episode["variant_id"], episode["scenario_id"], episode["trial"]
        require(key in expected and episode["run_id"] == report["run_id"], f"Duplicate or stale episode: {key}")
        expected.remove(key)
        require(episode["cache_hit"] is False and episode["grade"]["status"] == "graded", f"Not freshly graded: {key}")
        require("frozen" not in episode["grade"], f"Unexpected frozen receipt on an ordinary check: {key}")
        require(episode.get("branch_decision") is None and episode.get("user_turn_sources") is None,
                f"Unexpected replay branch or turn sources on an ordinary scenario: {key}")
        require("receiptId" not in episode and "repair" not in episode, f"Repair identity in a fresh episode: {key}")
        origin = episode.get("provenance") or {}
        require(origin.get("scope") == "end_to_end" and "source" not in origin and origin.get("fixed_prefix_turns") == 0
                and origin.get("evaluated_turns") == len(episode["turns"]) and not origin.get("recorded_user_turns")
                and not origin.get("recorded_tool_answers"), f"Not an end-to-end episode: {key}")
        for check in episode["grade"].get("assertions", []):
            require(not check.get("retained"), f"Retained verdict in a fresh episode: {key}")
            require(not check["label"].startswith("state_check(") and "stateCounts" not in check,
                    f"Hosted state evidence in an ordinary journey: {key}")
        require(episode["grade"]["passed"] is (key[0] != "baseline"), f"Unexpected grade: {key}")
        calls = episode["tool_calls"]
        require(all(not {"process_evidence", "tool_aliases", "grading_evidence", "episodeLimitMicrousd"}.intersection(row) for row in [episode, *calls]),
                f"Private call evidence in an ordinary journey: {key}")
        require([(c["tool"], c["ok"]) for c in calls] == cases[key[:2]], f"Wrong call sequence: {key}")
        require(all(isinstance(c.get("turn"), int) and not isinstance(c.get("turn"), bool) for c in calls),
                f"Missing integer turn on tool_calls: {key}")
        if name == "dispatch":
            rows = [{"id": 41, "title": "Export stalls on large invoices"}]
            if key[1] == "retry_create":
                require(calls[1]["fault_injected"] == "rate_limit_429", "Missing rate limit")
                rows.append({"id": 42, "title": "Sign-in link expires immediately"})
            require(calls[-1]["output"] == episode["final_world_tables"]["issues"] == rows, f"Wrong final issue rows: {key}")


def verify_live_replay_usage(episode, cell):
    """A failed call can leave positive totals from earlier turns. Never count them as complete."""
    usage = episode.get("usage") or {}
    require(not episode.get("error") and all(usage.get(k, 0) > 0 for k in ("input_tokens", "output_tokens")),
            f"{cell}: live episode failed or usage incomplete; check the engine and require positive "
            "usage.prompt_tokens and usage.completion_tokens on every reply")


def verify_replay_costs(totals):
    """Both approaches acquire the baseline once. Reusing a prefix is not a new charge."""
    base = totals["base_acquisition"]["usd"]
    for arm in [totals["full"], *totals["replay"]]:
        require(arm["total_usd"] == round(base + arm["marginal_usd"], 6), "Expected one base acquisition plus new work")
    start = totals["replay"][0]
    require(start["fraction"] == start["retained_prefix_usd"] == 0
            and start["marginal_usd"] == totals["full"]["marginal_usd"], "Wrong zero-prefix cost")


def verify_layers(report):
    # Neither fixture asks for a decision: a clean exit must not read as approval.
    release = report.get("release") or {}
    require(release.get("requested") is False and release.get("supported") is False and release.get("status") == "not_requested",
            "A run without a decision must say none was requested")
    require(release.get("method") == "source-rule/v1" and release.get("assumptions"), "Missing release method")
    slots = report["scheduled_per_variant"]
    for row in report["variants"]:
        seen = row.get("observed") or {}
        counts = [seen.get(key) for key in ("scheduled", "finished", "scored", "fresh", "reused")]
        require(counts == [slots, slots, slots, slots, 0], f"Wrong observed counts: {row['variant_id']}")
        evidence = row.get("evidence")
        if evidence is None:
            continue
        pairs = evidence["observed"]
        require(pairs["scheduled_pairs"] == pairs["comparable_pairs"] == pairs["fresh_pairs"] == slots
                and pairs["reused_pairs"] == 0, f"Wrong pair counts: {row['variant_id']}")
        require(pairs.get("scope_pairs") == {"end_to_end": slots, "recorded_state": 0, "unknown": 0},
                f"Pairs must be end to end: {row['variant_id']}")
        # Every scheduled pair of these fixtures is comparable, so nothing may be reported as missing.
        require("missing" not in pairs, f"A complete comparison reported missing pairs: {row['variant_id']}")
        require(not evidence.get("missingness_downgraded"), f"Unexpected missingness downgrade: {row['variant_id']}")
        # One source supports neither an interval nor a decision, whatever its trials show.
        require(pairs["sources"]["total"] == 1, "Expected one source")
        verify_no_range(row)
        require(pairs.get("source_mean") == evidence["difference"], "One source's mean must equal its pair difference")
        require(evidence["release"].get("requested") is False and evidence["release"].get("supported") is False
                and evidence["outcome"] == "insufficient_evidence" and evidence["release"]["status"] == "not_requested",
                f"Unsupported release reading: {row['variant_id']}")


def verify_no_range(row):
    evidence = row["evidence"]
    paired = row.get("paired") or {}
    require("interval" not in evidence, "One source must not carry an interval")
    require(row.get("ci_low") is None and row.get("ci_high") is None
            and paired.get("cluster_ci_low") is None and paired.get("cluster_ci_high") is None
            and (evidence["bound_low"], evidence["bound_high"]) == (-1, 1), "One source must not carry a confidence range")


def journey(name, folder):
    folder.mkdir()
    drive(["run", f"examples/{name}.toml", "--pricing-source", "none", "--no-cache", "--out-dir", str(folder)], folder)
    report = json.loads((folder / "report.json").read_text())
    episodes = [json.loads(line) for line in (folder / "episodes.jsonl").read_text().splitlines()]
    verify(name, report, episodes)
    rebuilt = folder / "rebuilt.html"
    drive(["report", str(folder), "--out", str(rebuilt), "--json"], folder)
    html = (folder / "report.html").read_text()
    require(f'<title>{report["spec_name"]}</title>' in html and "<script" not in html.lower(), "Unexpected HTML")
    require(f"Evaluation scope: {len(episodes)} of {len(episodes)} episodes ran end to end." in html,
            "Report page omits end-to-end episode scope")
    require(rebuilt.read_bytes() == (folder / "report.html").read_bytes(), "Report bytes changed after rebuild")
    if name == "showcase":
        fork_help = subprocess.run([BINARY, "fork", "--help"], capture_output=True, check=True)
        require(b"--pricing-file" in fork_help.stdout, "Missing fork pricing option")
        pack = folder / "packs" / "policy_checked_eligible_refund_t0.simpack.json"
        parent = json.loads(pack.read_text())["episode"]
        drive(["fork", str(pack), "--turn", "1", "--json", "--out", str(folder / "fork.json")], folder)
        child = json.loads((folder / "fork.json").read_text())
        fork = child["fork"]
        require(fork["mode"] == "reproduce" and fork["seed"] == parent["execution_seed"] and not fork["limitations"]
                and fork["base_episode_id"] == parent["episode_id"] and child["provenance"]["scope"] == "recorded_state",
                "Wrong no-op fork source or seed")
        require(fork["prefix_cost_usd"] == parent["turns"][0]["cost_usd_after_turn"]
                and fork["incremental_cost_usd"] == child["cost_usd"]
                and abs(fork["total_equivalent_cost_usd"] - fork["prefix_cost_usd"] - child["cost_usd"]) < 1e-10,
                "Wrong fork costs")

        live = folder / "events"
        streamed = subprocess.run([BINARY, "run", f"examples/{name}.toml", "--pricing-source", "none", "--no-cache", "--events", "--out-dir", live],
                                  cwd=ROOT, capture_output=True, check=True)
        (folder / "events.stdout").write_bytes(streamed.stdout)
        events = [json.loads(line) for line in streamed.stdout.splitlines()]
        require([e["event"] for e in events] == ["run_started", *["episode_completed"] * 4, "run_completed"]
                and events[0]["format"] == "rsim.run-events/v1"
                and [e["completed_episodes"] for e in events[1:5]] == [1, 2, 3, 4]
                and events[5]["exit_code"] == 0 and events[5]["report"] == str(live / "report.json"), "Wrong live run events")
        saved = [json.loads(line) for line in (live / "episodes.jsonl").read_text().splitlines()]
        require({(e["episode_id"], e["outcome"] == "passed") for e in events[1:5]}
                == {(e["episode_id"], e["grade"]["passed"]) for e in saved}, "Live events disagree with the saved episodes")

        calibrate_help = subprocess.run([BINARY, "calibrate", "--help"], capture_output=True, check=True)
        require(b"--suite" in calibrate_help.stdout and b"--out" in calibrate_help.stdout, "Missing statistical validation suite")
        cmd = [BINARY, "diff", folder, folder, "--json"]
        ambiguous = subprocess.run(cmd, capture_output=True)
        require(ambiguous.returncode == 2, "Multi-variant diff did not require an explicit selection")
        diff = subprocess.run(cmd + ["--baseline-variant", "baseline", "--candidate-variant", "policy_checked"], capture_output=True)
        require(diff.returncode == 3, "One scenario cannot decide a comparison")
        result = json.loads(diff.stdout)
        verify_no_range(result)
        require((result["baseline_variant"], result["candidate_variant"]) == ("baseline", "policy_checked"), "Wrong diff variants")
        require(result["search_only"] is False, "A fixed full saved diff was misclassified as adaptive search")
        require(result["includes_reuse"] is False, "Unexpected reuse in an uncached fixture")
        saved = result["release"]
        require(saved["requested"] is True and saved["status"] == "abstained", "A saved comparison of one source must abstain")
        require(result["outcome"] == "insufficient_evidence" and saved["supported"] is False,
                "One source cannot support a release decision")
        require(all(result["evidence"]["release"][key] == saved[key] for key in ("status", "supported", "requested")),
                "Saved release and comparison evidence disagree")
        candidate = next(row for row in report["variants"] if row["variant_id"] == "policy_checked")
        require(result["evidence"]["observed"] == candidate["evidence"]["observed"], "Run and diff observed different pairs")
        require("Release decision: not requested" in html and "Worth shipping" not in html, "Report page implies approval")
    return {"run_id": report["run_id"], "completed": len(episodes), "passed": sum(e["grade"]["passed"] for e in episodes),
            "tool_calls": report["total_tool_calls"], "html_sha256": digest(rebuilt.read_bytes())}


def release_example(name, winners):
    """Prescribe outcomes, not samples. As in the release_policy CLI tests, the message names the passing arms."""
    arms = ["base", "cand"]
    scenarios = []
    for i, winner in enumerate(winners):
        check = {"kind": "reply_contains", "substring": "PASS", "critical": name == "critical" and winner == "base"}
        scenarios.append({"id": f"s{i}", "name": f"Case {i}", "persona": "Tester", "goal": "Exercise release rule",
                          "opening_message": winner or "ungraded", "max_turns": 1, "assertions": [check] if winner else []})
    return {
        "name": name, "trials": 1, "decision": {"margin": 0.05} if name == "missing" else {},
        "world": {"tools": []}, "scenarios": scenarios,
        "variants": [{"id": arm, "name": arm, "is_baseline": arm == "base", "model": "mock", "system_prompt": arm}
                     for arm in arms],
        "llm": {"kind": "mock", "base_latency_ms": 0, "jitter_ms": 0,
                "rules": [{"system_contains": arm, "user_contains": arm, "reply": "PASS"} for arm in arms]},
    }


def verify_step_replay_partial_and_truncation(folder):
    import http.server
    import threading

    state = {"count": 0}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length) or b"{}")
            idx = state["count"]
            state["count"] += 1
            model = body.get("model", "")
            if model == "error-model" and idx == 1:
                status, payload = 500, {"error": {"message": "upstream failure"}}
            elif model == "truncate-model" and idx == 1:
                status, payload = 200, {
                    "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "cut"}}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5},
                }
            else:
                status, payload = 200, {
                    "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "OK"}}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5},
                }
            raw = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        sr = folder / "step-replay-check"
        sr.mkdir()
        spec = sr / "spec.json"
        seeds = sr / "seeds.json"
        spec.write_text(json.dumps({
            "name": "sr-check",
            "world": {"tools": []},
            "llm": {"kind": "open_ai", "base_url": f"http://127.0.0.1:{port}/v1", "api_key_env": "RSIM_TEST_KEY"},
            "variants": [{"id": "base", "name": "base", "is_baseline": True, "model": "error-model", "system_prompt": "s"}],
            "scenarios": [],
        }))
        call = {
            "protocol": "openai_chat",
            "request": {"model": "rec", "messages": [{"role": "user", "content": "hi"}]},
            "response": {"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "OK"}}]},
        }
        seeds.write_text(json.dumps([
            {"id": "s1", "sourceConversationId": "c1", "openingMessages": [{"role": "user", "content": "hi"}], "recordedModelCalls": [call]},
            {"id": "s2", "sourceConversationId": "c2", "openingMessages": [{"role": "user", "content": "hi"}], "recordedModelCalls": [call]},
        ]))
        env = {**os.environ, "NO_PROXY": "127.0.0.1", "RSIM_PRICING_SOURCE": "none", "RSIM_TEST_KEY": "sk-test"}
        env.pop("RSIM_OFFLINE", None)

        err_out = sr / "err.json"
        err_proc = subprocess.run(
            [str(BINARY), "step-replay", str(spec), "--seeds", str(seeds), "--model", "error-model", "--margin", "0.1", "--out", str(err_out)],
            capture_output=True, text=True, env=env, cwd=ROOT, check=False,
        )
        require(err_proc.returncode == 2, f"Expected exit 2 on step-replay upstream error, got {err_proc.returncode}: {err_proc.stderr}")
        require("insufficient evidence" not in err_proc.stdout, f"Contradictory summary on exit 2: {err_proc.stdout}")
        require("upstream failure" in err_proc.stdout, f"Missing request error explanation on stdout: {err_proc.stdout}")
        partial = json.loads(err_out.read_text())
        require(partial["calls_compared"] == 1 and partial["request_errors"] == 1 and partial["steps"][1]["status"] == "request_failed",
                f"Wrong partial step-replay report: {partial}")

        state["count"] = 0
        trunc_out = sr / "trunc.json"
        trunc_proc = subprocess.run(
            [str(BINARY), "step-replay", str(spec), "--seeds", str(seeds), "--model", "truncate-model", "--margin", "0.1", "--out", str(trunc_out)],
            capture_output=True, text=True, env=env, cwd=ROOT, check=False,
        )
        require(trunc_proc.returncode == 3, f"Expected exit 3 on truncated step-replay reply, got {trunc_proc.returncode}: {trunc_proc.stderr}")
        require("insufficient evidence" in trunc_proc.stdout, f"Missing insufficient evidence on exit 3: {trunc_proc.stdout}")
        trunc = json.loads(trunc_out.read_text())
        require(trunc["calls_skipped"] == 1 and trunc["invalid_candidate_responses"] == 0 and trunc["steps"][1]["status"] == "skipped",
                f"Wrong truncated step-replay report: {trunc}")
    finally:
        server.shutdown()
        server.server_close()


def verify_proxy_partitioning(folder):
    import http.server
    import signal
    import threading
    import urllib.request

    state = {"count": 0}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length) or b"{}")
            idx = state["count"]
            state["count"] += 1
            msgs = body.get("messages", [])
            has_tools = bool(body.get("tools"))
            if not has_tools:
                msg = {"role": "assistant", "content": "AUXILIARY_LABEL"}
            elif len(msgs) <= 2:
                call_id = f"c_{idx}"
                msg = {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [{
                        "id": call_id,
                        "type": "function",
                        "function": {"name": "lookup_order", "arguments": '{"id":"ORD-100"}'},
                    }],
                }
            else:
                tool_call_id = msgs[-1].get("tool_call_id", "unknown")
                msg = {"role": "assistant", "content": f"Delivered via {tool_call_id}"}
            raw = json.dumps({
                "choices": [{"finish_reason": "stop", "message": msg}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5},
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    upstream_port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    proxy_proc = None
    try:
        proxy_dir = folder / "proxy-partition-check"
        proxy_dir.mkdir()
        seeds_out = proxy_dir / "seeds.jsonl"
        env = {**os.environ, "NO_PROXY": "127.0.0.1", "RSIM_PRICING_SOURCE": "none"}
        env.pop("RSIM_OFFLINE", None)
        proxy_proc = subprocess.Popen(
            [
                str(BINARY), "proxy",
                "--port", "0",
                "--upstream", f"http://127.0.0.1:{upstream_port}/v1",
                "--out", str(seeds_out),
                "--pricing-source", "none",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
            cwd=ROOT,
        )
        base_url = None
        for _ in range(20):
            line = proxy_proc.stderr.readline()
            if not line:
                break
            if "rsim proxy listening on " in line:
                base_url = line.split("rsim proxy listening on ", 1)[1].strip()
                break
        require(base_url is not None, "rsim proxy did not report its listening address")

        def post_chat(payload):
            req = urllib.request.Request(
                f"{base_url}/v1/chat/completions",
                data=json.dumps(payload).encode(),
                headers={"Content-Type": "application/json", "Authorization": "Bearer sk-test"},
            )
            with urllib.request.urlopen(req, timeout=5) as resp:
                return json.loads(resp.read())

        tools = [{"type": "function", "function": {"name": "lookup_order", "description": "Look up order", "parameters": {"type": "object"}}}]
        sys_msg = {"role": "system", "content": "You are a support agent."}
        user_msg = {"role": "user", "content": "check order ORD-100"}

        r1 = post_chat({"model": "m", "tools": tools, "messages": [sys_msg, user_msg]})
        tc1 = r1["choices"][0]["message"]
        post_chat({
            "model": "m", "tools": tools,
            "messages": [sys_msg, user_msg, tc1, {"role": "tool", "tool_call_id": tc1["tool_calls"][0]["id"], "content": "ok"}],
        })
        post_chat({"model": "m", "messages": [{"role": "system", "content": "Classify intent"}, user_msg]})
        r2 = post_chat({"model": "m", "tools": tools, "messages": [sys_msg, user_msg]})
        tc2 = r2["choices"][0]["message"]
        post_chat({
            "model": "m", "tools": tools,
            "messages": [sys_msg, user_msg, tc2, {"role": "tool", "tool_call_id": tc2["tool_calls"][0]["id"], "content": "ok"}],
        })

        proxy_proc.send_signal(signal.SIGINT)
        _, stderr_tail = proxy_proc.communicate(timeout=10)
        require(proxy_proc.returncode == 0, f"rsim proxy exited with {proxy_proc.returncode}: {stderr_tail}")
        seeds = [json.loads(line) for line in seeds_out.read_text().splitlines() if line.strip()]
        require(len(seeds) == 3, f"Expected 3 partitioned seeds (2 tool trials + 1 auxiliary), got {len(seeds)}: {seeds}")
        tool_seeds = [s for s in seeds if s.get("recordedToolCalls")]
        require(len(tool_seeds) == 2, f"Expected 2 distinct tool-using seeds, got {len(tool_seeds)}: {seeds}")
        require(tool_seeds[0]["id"] != tool_seeds[1]["id"], f"Repeated trials collided on seed ID: {tool_seeds}")
        outputs = [s["recordedOutcome"]["finalOutput"] for s in tool_seeds]
        require(all(o.startswith("Delivered via c_") for o in outputs) and "AUXILIARY_LABEL" not in outputs,
                f"Auxiliary no-tools call clobbered finalOutput: {outputs}")
    finally:
        if proxy_proc is not None and proxy_proc.poll() is None:
            proxy_proc.kill()
            proxy_proc.wait(timeout=5)
        server.shutdown()
        server.server_close()


def lessons(folder):
    def run(name, spec, code):
        out = folder / name
        out.mkdir()
        drive(["run", str(spec), "--no-cache", "--pricing-source", "none", "--out-dir", str(out)], out, expected_exit=code)
        return json.loads((out / "report.json").read_text())

    def episodes(name):
        rows = (folder / name / "episodes.jsonl").read_text().splitlines()
        return {row["variant_id"]: row for row in map(json.loads, rows)}

    run("calendar", "examples/calendar.toml", 1)
    full = episodes("calendar")
    for name in ("single", "brief", "series", "global"):
        row = full[name]
        call, = row["tool_calls"]
        scope = "series" if name in ("series", "global") else "single"
        require(call["ok"] and call["tool"] == "move" and call["args"] == {"visit": "A", "scope": scope}, "Wrong move")
        hours = {v["visit"]: v["hour"] for v in row["final_world_tables"]["visits"]}
        require(hours == {"A": 10, "B": 10 if scope == "series" else 9}, "Wrong final schedule")
        require(row["provenance"]["evaluated_turns"] == 2 and row["grade"]["passed"] is (scope == "single"), "Wrong full grade")
    pack = folder / "calendar/packs/single_visit_t0.simpack.json"
    replies = {key: [t["assistant_reply"] for t in row["turns"]] for key, row in full.items()}
    require(replies["series"] == replies["single"] == replies["global"], "Nonidentical confirmations")
    require(replies["brief"] == [replies["single"][0], "10 AM."], "Expected only the confirmation to change")
    for name in ("brief", "global"):
        variant = pack.with_name(f"{name}_visit_t0.simpack.json")
        model = json.loads(variant.read_text())["variant"]["model"]
        out = folder / name
        out.mkdir()
        drive(["fork", str(pack), "--turn", "1", "--model", model, "--json"], out)
        fork = json.loads((out / "fork.stdout").read_text())["forked_episode"]
        p = fork["provenance"]
        require((p["scope"], p["fixed_prefix_turns"], p["evaluated_turns"]) == ("recorded_state", 1, 1), "Wrong fork scope")
        require(fork["grade"]["passed"] and fork["final_world_tables"] == full["single"]["final_world_tables"], "Wrong fork state")
        require([t["assistant_reply"] for t in fork["turns"]] == replies[name],
                "Full and partial replies differ")

    run("refund", "examples/ineligible.toml", 0)
    refund = folder / "refund"
    before = (refund / "episodes.jsonl").read_bytes()
    refunds = episodes("refund")
    for name, refunded in [("exact", 0), ("substring", 1)]:
        row = refunds[name]
        require(row["grade"]["passed"] and row["tool_calls"][0]["output"]["policy_status"] == "ineligible", "Wrong naive grade")
        require(row["final_world_tables"]["orders"][0]["refunded"] == refunded, "Wrong refund outcome")
    drive(["regrade", str(refund), "--checks", "examples/no-refund.toml", "--json"], folder, expected_exit=1)
    receipt = json.loads((folder / "regrade.stdout").read_text())
    require((refund / "episodes.jsonl").read_bytes() == before, "Regrade altered the source episodes")
    require((receipt["episodes"], receipt["changed"], receipt["failed"], receipt["scoring_failed"]) == (2, 1, 1, 0),
            "Wrong frozen grade counts")
    require([row["variant_id"] for row in receipt["rows"] if row["changed"] and row["critical_failed"]] == ["substring"],
            "Frozen check missed the refund")
    prices = folder / "regrade-prices.toml"
    prices.write_text('[model_pricing."custom-decider"]\ninput_per_m = 1.0\noutput_per_m = 2.0\ncache_write_per_m = 0.0\ncache_read_per_m = 0.0\n')
    nested = folder / "nested-no-refund.json"
    nested.write_text(json.dumps({
        "assertions": [{
            "kind": "all",
            "name": "no_refund_policy",
            "validators": [
                {"kind": "tool_called", "tool": "check_policy"},
                {"kind": "tool_not_called", "tool": "refund"},
            ],
        }],
    }))
    plan_dir = folder / "regrade-plan"
    plan_dir.mkdir()
    drive(["regrade", str(refund), "--checks", str(nested), "--pricing-source", "none", "--pricing-file", str(prices), "--plan"], plan_dir)
    plan_text = (plan_dir / "regrade.stdout").read_text()
    require("configured judge budget cap" in plan_text and "not a spend estimate" in plan_text
            and "estimated judge budget" not in plan_text, "Wrong regrade --plan budget wording")
    nested_dir = folder / "regrade-nested"
    nested_dir.mkdir()
    drive(["regrade", str(refund), "--checks", str(nested), "--pricing-source", "none", "--pricing-file", str(prices), "--json"],
          nested_dir, expected_exit=1)
    nested_receipt = json.loads((nested_dir / "regrade.stdout").read_text())
    failed_map = {row["variant_id"]: row["failed_checks"] for row in nested_receipt["rows"]}
    require(failed_map == {"exact": [], "substring": ["all(no_refund_policy) > tool_not_called(refund)"]},
            f"Wrong nested regrade failed_checks: {failed_map}")

    cold_plan = folder / "cold-plan"
    cold_plan.mkdir()
    drive(["run", "examples/showcase.toml", "--plan", "--out-dir", str(cold_plan / "out"), "--pricing-source", "none"], cold_plan)
    require("no matching cached trials to estimate fresh token counts from" in (cold_plan / "run.stdout").read_text(),
            "Wrong cold --plan spend unknown wording")

    verify_step_replay_partial_and_truncation(folder)
    verify_proxy_partitioning(folder)

    loss_spec = folder / "one-loss.json"
    loss_spec.write_text(json.dumps(release_example("one-loss", ["base"] + ["base cand"] * 23), indent=2))
    loss_report = run("one-loss", loss_spec, 3)
    loss_ev = loss_report["variants"][1]["evidence"]
    require(loss_ev.get("plan") is None, f"Unexpected scenario plan after one-trial loss: {loss_ev}")
    loss_diff = folder / "one-loss-diff"
    loss_diff.mkdir()
    drive(["diff", str(folder / "one-loss"), str(folder / "one-loss"), "--baseline-variant", "base", "--candidate-variant", "cand"],
          loss_diff, expected_exit=3)
    diff_text = (loss_diff / "diff.stdout").read_text()
    require("behind the baseline" in diff_text and "Add scenarios" not in diff_text, f"Wrong diff next advice: {diff_text}")

    decisions = {}
    for name, winners, status, code in [
        ("improved", ["cand"] * 12 + ["base"], "approved", 0),
        ("regressed", ["base"] * 12 + ["cand"], "blocked", 1),
        ("small", ["cand"], "abstained", 3),
        ("missing", ["base cand"] * 80 + [None] * 20, "abstained", 3),
        ("critical", ["cand"] * 12 + ["base"], "blocked", 1),
    ]:
        spec = folder / f"{name}.json"
        spec.write_text(json.dumps(release_example(name, winners), indent=2))
        report = run(name, spec, code)
        evidence = report["variants"][1]["evidence"]
        obs = evidence["observed"]
        require((obs["wins"], obs["losses"], obs["ties"]) ==
                (winners.count("cand"), winners.count("base"), winners.count("base cand")), f"Wrong counts: {name}")
        decisions[name] = report["release"]["status"]
        require(decisions[name] == status, f"Wrong release decision: {name}")
        if name == "improved":
            require(report["release"]["supported"], "Unsupported improvement")
        if name == "critical":
            require(evidence["outcome"] == "decision_met" and report["next_step"]["action"] == "CRITICAL_CHECK_FAILED",
                    "Expected a critical veto despite the met rule")
        if name == "missing":
            require(evidence["missingness_downgraded"] and obs["missing"]["both"] == 20, "Missing grades ignored")
    workflow = subprocess.run([sys.executable, "-B", ROOT / "scripts/screen_confirm.py",
                               ROOT / "examples/screen-confirm.json", "--history", folder / "screen-confirm"],
                              capture_output=True)
    outcome = json.loads(workflow.stdout)
    require(workflow.returncode == 0 and outcome["status"] == "approved", outcome["reason"])
    require(outcome["selection"]["finalists"] == ["a", "b", "c"], "Unexpected development selection")
    history = outcome["history"]
    require(Path(history["path"]) == (folder / "screen-confirm/exposure.sqlite").resolve()
            and not history["existed"] and history["prior_claims"] == 0 and not history["prior_confirmations"],
            "Expected a fresh, isolated screening history")
    require([outcome["work"][stage]["calls"] for stage in ("screen", "fork", "confirm")] == [126, 1, 96],
            "Unexpected screening or confirmation work")
    decisions["screen-confirm"] = outcome["status"]
    return decisions


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["build", "doctor", "showcase", "dispatch", "all", "lessons", "discover", "live", "benchmark"])
    parser.add_argument("--json", action="store_true", help="emit machine-readable evidence summary")
    live_rsim.options(parser)
    args = parser.parse_args()
    if args.use_omlx_key and args.provider != "omlx":
        parser.error("--use-omlx-key requires --provider omlx")
    if args.action == "discover":
        try:
            engines = live_rsim.discover(args)
        except ValueError as error:
            parser.error(str(error))
        ok = not any(engine["status"] in ("permission_denied", "settings_error") for engine in engines)
        print(json.dumps({"action": "discover", "ok": ok, "engines": engines}, indent=None if args.json else 2))
        return 0 if ok else 1
    result = {"action": args.action, "ok": False}
    try:
        if args.action == "build":
            before = source()
            subprocess.run(["cargo", "build", "--locked", "--target-dir", "target"], cwd=ROOT, check=True, stdout=sys.stderr)
            current = identity()
            check_identity(before, {k: current[k] for k in before})
            STAMP.write_text(json.dumps(current))
        require(STAMP.exists() and BINARY.exists(), "Missing build. Run scripts/control_rsim.py build first.")
        result["identity"] = identity()
        check_identity(json.loads(STAMP.read_text()), result["identity"])
        if args.action not in ("build", "doctor"):
            folder = Path(tempfile.mkdtemp(prefix="verify-rsim-", dir=ROOT / "target"))
            result["evidence"] = str(folder)
            if args.action == "lessons":
                result["decisions"] = lessons(folder)
            elif args.action in ("live", "benchmark"):
                live_rsim.run(args, folder, drive, result)
            else:
                for name in CASES if args.action == "all" else [args.action]:
                    result[name] = journey(name, folder / name)
            check_identity(result["identity"], identity())
        result["ok"] = True
    except (OSError, ValueError, LookupError, TypeError, AttributeError, subprocess.SubprocessError, http.client.HTTPException) as error:
        result["error"] = f"{error} Check the build and fixture outputs before retrying."
    if "evidence" in result:
        (Path(result["evidence"]) / "manifest.json").write_text(json.dumps(result, indent=2))
    print(json.dumps(result, indent=None if args.json else 2))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
