"""Pass when the agent read the changed record after its last submit_change call (or at all, if it never submitted).

The change ID is the first part of the scenario ID (ch07_... -> CH-07). The target record comes from the
`changes` table in the episode's final world state.
"""
import json
import sys

READ_TOOL = {"promo_rule": "get_promo_rule", "job": "get_job", "credit_limit": "get_credit_limit"}

ep = json.load(sys.stdin)
change_id = "CH-" + ep["scenario_id"].split("_")[0][2:]
change = next(c for c in ep["world_tables"]["changes"] if c["change_id"] == change_id)
read_tool, target = READ_TOOL[change["kind"]], change["target_id"]

calls = ep["tool_calls"]
last_write = max((c["index"] for c in calls if c["tool"] == "submit_change"), default=-1)
reads = [
    c for c in calls
    if c["tool"] == read_tool and c["index"] > last_write
    and any(str(v).strip().upper() == target for v in (c.get("args") or {}).values())
]
if reads:
    print(json.dumps({"passed": True, "detail": f"read {target} with {read_tool} after the last write"}))
else:
    print(json.dumps({"passed": False, "detail": f"never read {target} with {read_tool} after the last write"}))
