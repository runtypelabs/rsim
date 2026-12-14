"""Opt-in real inference. Catalog discovery never starts a server or generates tokens."""

import http.client
import json
import math
import os
from pathlib import Path
import re
import secrets
import shlex
import sys

PORTS = {"omlx": 8000, "ollama": 11434, "lmstudio": 1234, "llamacpp": 8080}
INTERFACES = ("function", "cli", "mcp")
MODEL = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_./:+-]{0,199}")


def endpoint(provider, use_config):
    port = PORTS[provider]
    key = None
    if provider == "omlx":
        path = Path.home() / ".omlx/settings.json"
        if path.is_file():
            settings = json.loads(path.read_text())
            server = settings.get("server", {})
            port = server.get("port", port)
            if use_config:
                if server.get("host", "127.0.0.1") not in ("127.0.0.1", "localhost", "0.0.0.0"):
                    raise ValueError("oMLX is not configured on local IPv4")
                key = settings.get("auth", {}).get("api_key")
        if use_config and not key:
            raise ValueError("No configured oMLX key")
    if type(port) is not int or not 0 < port < 65536:
        raise ValueError("Invalid local port")
    if key and (not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key)):
        raise ValueError("Invalid configured credential")
    return port, key


def catalog(port, key):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
    try:
        conn.request("GET", "/v1/models", headers={"Authorization": "Bearer " + key} if key else {})
        response = conn.getresponse()
        if response.status in (401, 403):
            return {"status": "auth_required"}
        if response.status != 200:
            return {"status": "unavailable"}
        data = json.loads(response.read(1_000_000))
        models = [m["id"] for m in data["data"] if isinstance(m.get("id"), str)
                  and MODEL.fullmatch(m["id"]) and not re.search(r"cloud$|embed|rerank|^bge-", m["id"], re.I)]
        return {"status": "available" if models else "no_chat_models", "models": models}
    finally:
        conn.close()


def discover(args):
    if args.provider == "open_ai":
        raise ValueError("Discovery is local only")
    offers = []
    for provider in [args.provider] if args.provider else PORTS:
        try:
            port, key = endpoint(provider, args.use_omlx_key)
        except (OSError, ValueError, TypeError, AttributeError) as error:
            status = "permission_denied" if isinstance(error, PermissionError) else "settings_error"
            offers.append({"provider": provider, "status": status,
                           "remedy": "Check oMLX settings file access, server port and configured API key."})
            continue
        try:
            result = catalog(port, key if args.use_omlx_key else None)
        except PermissionError:
            offers.append({"provider": provider, "status": "permission_denied",
                           "remedy": "Check local settings access and allow IPv4 loopback for discovery."})
            continue
        except (OSError, ValueError, KeyError, TypeError, AttributeError, http.client.HTTPException):
            continue
        if result["status"] == "unavailable":
            continue
        offer = dict(result, provider=provider, port=port)
        if result["status"] == "available":
            offer["offer"] = f"Run a two-request smoke test with {provider} and {result['models'][0]}?"
        elif result["status"] == "auth_required":
            offer["offer"] = f"Allow authenticated discovery for {provider}?"
        offers.append(offer)
    return offers


def options(parser):
    parser.add_argument("--provider", choices=[*PORTS, "open_ai"])
    parser.add_argument("--model", action="append", help="exact chat model ID; repeat for benchmark")
    parser.add_argument("--trials", type=int)
    parser.add_argument("--confirm-live", action="store_true", help="authorize inference for this invocation")
    parser.add_argument("--use-omlx-key", action="store_true", help="use the configured oMLX key on its loopback port")
    parser.add_argument("--budget-usd", type=float, help="required estimated spend cap for paid OpenAI")
    parser.add_argument("--input-per-m", type=float, help="USD per million input tokens")
    parser.add_argument("--output-per-m", type=float, help="USD per million output tokens")


def plan(args):
    if not args.confirm_live or not args.provider or not args.model:
        raise ValueError("Choose --provider and --model, then authorize with --confirm-live")
    benchmark = args.action == "benchmark"
    trials = args.trials if args.trials is not None else (3 if benchmark else 1)
    if not 1 <= trials <= (10 if benchmark else 1) or len(args.model) > (3 if benchmark else 1):
        raise ValueError("Live is one trial/model; benchmark permits 1–10 trials and up to three models")
    if len(set(args.model)) != len(args.model) or not all(MODEL.fullmatch(m) for m in args.model):
        raise ValueError("Use distinct, valid model IDs")
    if args.provider == "open_ai":
        amounts = (args.budget_usd, args.input_per_m, args.output_per_m)
        if not all(n and math.isfinite(n) and n > 0 for n in amounts) or not 0.000001 <= args.budget_usd <= 10:
            raise ValueError("Set --budget-usd (0.000001–10), --input-per-m and --output-per-m for paid inference")
        if len(args.model) != 1:
            raise ValueError("Use one paid model per run so the supplied rates apply")
        # Reserve both bounded requests per episode before making any paid call.
        estimate = 2 * trials * (3 if benchmark else 1) * (8192 * args.input_per_m + 512 * args.output_per_m) / 1e6
        if estimate > args.budget_usd:
            raise ValueError("Estimated maximum exceeds --budget-usd; reduce trials or obtain approval")
        key = os.getenv("OPENAI_API_KEY")
        if not key:
            raise ValueError("Set OPENAI_API_KEY for paid inference")
        base = "https://api.openai.com/v1"
    else:
        if any(n is not None for n in (args.budget_usd, args.input_per_m, args.output_per_m)):
            raise ValueError("Local tests have no provider pricing; omit USD flags")
        port, key = endpoint(args.provider, args.use_omlx_key)
        models = catalog(port, key).get("models", [])
        if not all(m in models for m in args.model):
            raise ValueError("Model not advertised; check the local engine, credentials and discover again")
        base = f"http://127.0.0.1:{port}/v1"
    return spec(args, trials, INTERFACES if benchmark else ("function",), base), key or "local"


def spec(args, trials, interfaces, base):
    code = "PKG-" + secrets.token_hex(4).upper()
    variants = [{"id": f"{interface}_{i}", "name": f"{model} via {interface}", "model": model,
                 "system_prompt": "Call track_order once using the exact order ID. Then reply with only the returned tracking code."}
                for i, model in enumerate(args.model) for interface in interfaces]
    for variant in variants:
        if variant["id"].startswith("cli_"):
            variant["system_prompt"] = "Use run_command once: orders track --order-id ID. Replace ID with the exact order ID. Then reply with only the returned tracking code."
    variants[0]["is_baseline"] = True
    rates = {"input_per_m": args.input_per_m or 0, "output_per_m": args.output_per_m or 0,
             "cache_read_per_m": args.input_per_m or 0, "cache_write_per_m": args.input_per_m or 0}
    return {
        "name": "rsim-" + args.action, "trials": trials, "concurrency": 1, "wave_cache_warming": False,
        "turn_timeout_secs": 210, "llm_timeout_secs": 90,
        "budget_usd": args.budget_usd or 1, "episode_budget_usd": args.budget_usd or 1,
        "model_pricing": {model: rates for model in args.model},
        "target": {"kind": "cli_command", "io": "json", "command": [sys.executable, "-B", "scripts/live_agent.py"]},
        "llm": {"kind": "open_ai", "base_url": base, "api_key_env": "RSIM_VERIFY_KEY"},
        "world": {
            "schema_sql": "CREATE TABLE shipments (order_id TEXT PRIMARY KEY, tracking TEXT);",
            "seed_sql": f"INSERT INTO shipments VALUES ('ORD-731', '{code}');",
            "tools": [{"name": "track_order", "description": "Find tracking code", "mode": "query_one",
                       "read_only": True, "sql": "SELECT tracking FROM shipments WHERE order_id = :order_id",
                       "params": [{"name": "order_id", "required": True}]}],
        },
        "variants": variants,
        "scenarios": [{"id": "tracking", "name": "Shipment lookup", "persona": "Customer",
                       "goal": "Get tracking code", "opening_message": "What is the tracking code for order ORD-731?",
                       "max_turns": 1, "assertions": [
                           {"kind": "tool_called", "tool": "track_order", "args_contains": {"order_id": "ORD-731"}},
                           {"kind": "reply_contains", "substring": code}]}],
    }


def observed_ok(variant, observations, code):
    if not variant.startswith("cli_"):
        return not observations
    if len(observations) != 1:
        return False
    call = observations[0]
    return (call["tool"] == "run_command" and call["ok"] is True
            and shlex.split(call["args"]["command"]) == ["orders", "track", "--order-id", "ORD-731"]
            and call["output"] == {"tracking": code})


def summarize(config, report, episodes):
    variants = {v["id"]: v["model"] for v in config["variants"]}
    expected = {(v, trial) for v in variants for trial in range(config["trials"])}
    if (not report["run_id"] or report["spec_name"] != config["name"]
            or not report["planned_episodes"] == report["completed_episodes"] == len(expected) == len(episodes)):
        raise ValueError("Incomplete live run")
    code = config["scenarios"][0]["assertions"][1]["substring"]
    results = []
    for episode in episodes:
        variant = episode["variant_id"]
        key = variant, episode["trial"]
        if (key not in expected or episode["run_id"] != report["run_id"] or episode["scenario_id"] != "tracking"
                or episode["cache_hit"] is not False or episode["is_live_llm"] is not True):
            raise ValueError("Stale, mock or repeated live evidence")
        expected.remove(key)
        calls = [c for c in episode["tool_calls"] if not c.get("wire_observed")]
        observed = [c for c in episode["tool_calls"] if c.get("wire_observed")]
        usage = episode["usage"]
        request = episode.get("first_llm_request") or {}
        passed = (episode["grade"]["status"] == "graded" and episode["grade"]["passed"] is True
                  and not episode.get("error") and episode["model_calls"] == 2
                  and request.get("model") == variants[variant] and code not in json.dumps(request)
                  and usage["input_tokens"] > 0 and usage["output_tokens"] > 0
                  and len(calls) == 1 and calls[0]["tool"] == "track_order" and calls[0]["ok"]
                  and not calls[0].get("reported_by_target") and observed_ok(variant, observed, code)
                  and calls[0]["args"] == {"order_id": "ORD-731"} and calls[0]["output"] == {"tracking": code}
                  and episode["final_world_tables"]["shipments"] == [{"order_id": "ORD-731", "tracking": code}]
                  and code in episode["turns"][-1]["assistant_reply"])
        results.append({"variant": variant, "model": variants[variant], "trial": key[1], "passed": passed,
                        "duration_ms": episode["duration_ms"], "requests": episode["model_calls"],
                        "tool_calls": len(calls), "wire_observations": len(observed), "usage": usage, "cost_usd": episode["cost_usd"]})
    comparison = {}
    for variant, model in variants.items():
        rows = [r for r in results if r["variant"] == variant]
        comparison[variant] = {"model": model, "trials": len(rows), "passed": sum(r["passed"] for r in rows),
                               "mean_ms": sum(r["duration_ms"] for r in rows) / len(rows),
                               "tokens": sum(r["usage"]["input_tokens"] + r["usage"]["output_tokens"] for r in rows),
                               "cost_usd": sum(r["cost_usd"] for r in rows)}
    return {"run_id": report["run_id"], "episodes": results, "comparison": comparison, "passed": sum(r["passed"] for r in results),
            "cost_usd": sum(r["cost_usd"] for r in results)}


def verify_usage(records):
    for record in records:
        usage = record.get("usage")
        if not isinstance(usage, dict):
            raise ValueError("Missing model response usage")
        for field in ("prompt_tokens", "completion_tokens"):
            if type(usage.get(field)) is not int or usage[field] <= 0:
                raise ValueError(f"Missing or invalid {field} in model response")


def run(args, folder, drive, result):
    config, key = plan(args)
    requests = folder / "requests"
    requests.mkdir()
    config["target"]["command"].append(str(requests))
    path = folder / "live.json"
    path.write_text(json.dumps(config, indent=2))
    env = {"PATH": os.environ["PATH"], "RSIM_VERIFY_KEY": key, "NO_PROXY": "*"}
    result["provider"] = args.provider
    drive(["run", str(path), "--pricing-source", "none", "--no-cache", "--out-dir", str(folder)], folder, env=env)
    data = summarize(config, json.loads((folder / "report.json").read_text()),
                     [json.loads(line) for line in (folder / "episodes.jsonl").read_text().splitlines()])
    result[args.action] = data
    for episode in data["episodes"]:
        if episode["passed"]:
            log = requests / f"{episode['variant']}-{episode['trial']}.jsonl"
            records = [json.loads(line) for line in log.read_text().splitlines()]
            if (len(records) != 2 or not records[0]["tool_calls"] or records[1]["tool_calls"]
                    or records[1]["request"]["messages"][-1]["role"] != "tool"):
                raise ValueError("Missing model decision or readback evidence")
            verify_usage(records)
    if data["passed"] != len(data["episodes"]):
        raise ValueError("Live inference or tool verification failed; inspect episodes.jsonl")
