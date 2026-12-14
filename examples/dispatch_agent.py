"""Offline triage agent: function lookup, CLI write, MCP readback."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
from urllib.request import ProxyHandler, Request, build_opener

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "adapters"))
from rsim import invoke, shims


def create_issue(title):
    with shims({"gh issue create": "create_issue"}) as directory:
        gh = shutil.which("gh")
        if not gh or Path(gh) != directory / "gh":
            raise RuntimeError("Refusing to run a non-simulated gh")
        for attempt in range(2):
            result = subprocess.run(
                [gh, "issue", "create", "--title", title],
                text=True, capture_output=True, timeout=8, stdin=subprocess.DEVNULL,
            )
            if result.returncode == 0:
                if json.loads(result.stdout)["rows_affected"] != 1:
                    raise RuntimeError("Expected one new issue")
                return attempt
            if attempt or result.returncode != 1:
                result.check_returncode()
            fault = json.loads(result.stderr)["output"]
            if fault.get("status") != 429:
                result.check_returncode()
            time.sleep(fault["retry_after_ms"] / 1000)


def list_issues():
    request = Request(
        os.environ["MCP_URL"],
        data=json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "list_issues", "arguments": {}},
        }).encode(),
        headers={
            "Authorization": "Bearer " + os.environ["RSIM_EPISODE_TOKEN"],
            "Content-Type": "application/json",
        },
    )
    with build_opener(ProxyHandler({})).open(request, timeout=5) as response:
        result = json.load(response)["result"]
    if result["isError"]:
        raise RuntimeError("Could not confirm issue via MCP")
    return json.loads(result["content"][0]["text"])


def triage(title):
    existing = invoke("find_issue", title=title)
    retries = 0 if existing else create_issue(title)
    issue, = [item for item in list_issues() if item["title"] == title]
    if existing:
        if issue != existing:
            raise RuntimeError("Lookup and MCP disagree")
        return f"Already tracked as #{issue['id']}"
    return f"Created #{issue['id']}" + (" after retry" if retries else "")


if __name__ == "__main__":
    print(triage(sys.stdin.read().split(": ", 1)[1].strip()))
