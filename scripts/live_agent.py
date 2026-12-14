"""One synthetic support turn, with real model decisions and only simulated tools."""

import http.client
import json
import os
import shlex
from pathlib import Path
import subprocess
import sys
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "adapters"))
from rsim import invoke, shims


def post(url, payload):
    endpoint = urlsplit(url)
    if endpoint.hostname != "127.0.0.1":
        raise ValueError("Expected the local rsim proxy")
    conn = http.client.HTTPConnection(endpoint.hostname, endpoint.port, timeout=100)
    try:
        conn.request("POST", endpoint.path, json.dumps(payload), {
            "Authorization": "Bearer " + os.environ["RSIM_EPISODE_TOKEN"],
            "Content-Type": "application/json",
        })
        response = conn.getresponse()
        if response.status != 200:
            raise RuntimeError(f"rsim proxy returned HTTP {response.status}")
        return json.load(response)
    finally:
        conn.close()


def execute(interface, name, args):
    if interface == "cli":
        if name != "run_command" or set(args) != {"command"}:
            raise ValueError("Expected run_command")
        words = shlex.split(args["command"])
        if len(words) != 4 or words[:3] != ["orders", "track", "--order-id"]:
            raise ValueError("Expected orders track --order-id ID")
        with shims({"orders track": "track_order"}) as directory:
            return json.loads(subprocess.check_output(
                [directory / "orders", *words[1:]], stdin=subprocess.DEVNULL, text=True, timeout=10))
    if name != "track_order" or set(args) != {"order_id"} or not isinstance(args["order_id"], str):
        raise ValueError("Expected track_order with an order_id")
    if interface == "function":
        return invoke(name, **args)
    if interface == "mcp":
        result = post(os.environ["MCP_URL"], {
            "jsonrpc": "2.0", "method": "tools/call", "id": 1,
            "params": {"name": name, "arguments": args},
        })["result"]
        if result.get("isError"):
            raise ValueError("MCP tool failed")
        return json.loads(result["content"][0]["text"])
    raise ValueError("Unknown interface")


def turn(req):
    interface = req["variant_id"].split("_")[0]
    messages = [{"role": "system", "content": req["system_prompt"]}, req["messages"][-1]]
    tool = {"type": "function", "function": {
        "name": "track_order", "description": "Look up the shipment tracking code by order ID.",
        "parameters": {"type": "object", "properties": {"order_id": {"type": "string"}}, "required": ["order_id"]},
    }}
    if interface == "cli":
        tool["function"] = {
            "name": "run_command", "description": "Look up tracking via: orders track --order-id ID",
            "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]},
        }
    log = Path(sys.argv[1]) / f"{req['variant_id']}-{req['trial']}.jsonl"
    for step in range(2):
        body = {"model": req["model"], "messages": messages, "max_tokens": 512}
        if step == 0:
            body["tools"] = [tool]
        if len(json.dumps(body)) > 8192:
            raise ValueError("Smoke request exceeds the input allowance")
        response = post(req["openai_base_url"] + "/chat/completions", body)
        message = response["choices"][0]["message"]
        with log.open("a") as stream:
            print(json.dumps({"request": body, "tool_calls": message.get("tool_calls", []),
                              "usage": response.get("usage")}), file=stream)
        if not message.get("tool_calls"):
            return message.get("content") or ""
        if step:
            raise ValueError("Unexpected second tool call")
        call, = message["tool_calls"]
        fn = call["function"]
        result = execute(interface, fn["name"], json.loads(fn["arguments"]))
        messages.extend([{"role": "assistant", "content": message.get("content"), "tool_calls": [call]},
                         {"role": "tool", "tool_call_id": call["id"], "content": json.dumps(result)}])


if __name__ == "__main__":
    os.environ.pop("RSIM_VERIFY_KEY", None)
    print(json.dumps({"reply": turn(json.load(sys.stdin))}))
